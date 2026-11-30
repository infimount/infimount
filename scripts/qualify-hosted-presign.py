#!/usr/bin/env python3
"""Qualify hosted presigned transfers against a real, pinned Silo executable.

This is a provider conformance run, not a Moto signature simulation. The service,
private-CA issuer, S3 server, credentials and objects are disposable. TLS checks
remain enabled. The executable is supplied explicitly, verified by SHA-256, and
is never downloaded by the runtime service. Silo is a maintained MinIO fork
whose pinned release rejects unsigned x-amz-* request headers.
"""
from __future__ import annotations

import argparse
import base64
import contextlib
import hashlib
import http.client
import http.server
import importlib.util
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid
import xml.etree.ElementTree as ElementTree

import boto3
from botocore.config import Config
from botocore.exceptions import ClientError


ROOT = Path(__file__).resolve().parent.parent
PROVIDER_SHA256 = "6d1a049d7d0ba547d9ab9901718e3d3adb6013268a03b39337a70b03e99d9714"
PROVIDER_ARCHIVE_SHA256 = "378adce81515d31d48d8ac9b79effc62980e964c470fb06cc3ee8984786c2f4d"
PROVIDER_RELEASE = "RELEASE.2026-11-12T00-00-00Z"
PROVIDER_SOURCE = "44e848fedf8cec3d8c0da4b1aa8422390a2b7a8b"
STAGING_PREFIX = ".infimount-hosted-staging/"
spec = importlib.util.spec_from_file_location("hosted_process_fixture", ROOT / "scripts/qualify-hosted-process.py")
process = importlib.util.module_from_spec(spec)
spec.loader.exec_module(process)


class Evidence(list):
    def append(self, message):
        # Emit only these fixed scenario descriptions. A later failure should
        # preserve the completed evidence without exposing requests or URLs.
        super().append(message)
        print("PASS " + message, flush=True)


class PublicationGate:
    """Preserve S3 signature authority and valid framing, with one publication hook."""

    def __init__(self, minio, fixture):
        self.lock = threading.Lock()
        self.hook = None
        self.triggered = threading.Event()
        self.operation = None
        self.errors = []
        gate = self
        maximum = 32 * 1024 * 1024

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def body(self):
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    # Preserve the chunk framing and trailers. Re-encoding a
                    # signed or checksum-bearing request would change the test.
                    encoded = bytearray()
                    for _ in range(16384):
                        line = self.rfile.readline(8193)
                        if len(line) > 8192 or not line.endswith(b"\r\n"):
                            raise ValueError("invalid fixture chunk framing")
                        size = int(line.split(b";", 1)[0], 16)
                        if size < 0 or len(encoded) + len(line) + size + 2 > maximum:
                            raise ValueError("fixture body exceeds bound")
                        encoded.extend(line)
                        if size == 0:
                            for _ in range(128):
                                trailer = self.rfile.readline(8193)
                                if len(trailer) > 8192 or not trailer.endswith(b"\r\n"):
                                    raise ValueError("invalid fixture trailer framing")
                                encoded.extend(trailer)
                                if len(encoded) > maximum:
                                    raise ValueError("fixture trailers exceed bound")
                                if trailer == b"\r\n":
                                    return bytes(encoded)
                            raise ValueError("fixture trailer count exceeds bound")
                        chunk = self.rfile.read(size + 2)
                        if len(chunk) != size + 2 or not chunk.endswith(b"\r\n"):
                            raise ValueError("incomplete fixture chunk")
                        encoded.extend(chunk)
                    raise ValueError("fixture chunk count exceeds bound")
                # An absent length defines no HTTP body here. Do not infer or
                # add a length to repair that negative test. The provider still
                # receives the missing signed header and must reject it. This
                # proves header enforcement, not forwarding of malformed bytes.
                length = int(self.headers.get("Content-Length", 0))
                if not 0 <= length <= maximum:
                    raise ValueError("fixture body exceeds bound")
                body = self.rfile.read(length)
                if len(body) != length:
                    raise ValueError("incomplete fixture body")
                return body

            def handle_request(self):
                self.connection.settimeout(15)
                upstream = http.client.HTTPSConnection("localhost", minio.port,
                                                       context=fixture.context, timeout=15)
                try:
                    gate.before_publication(self.command, self.path)
                    body = self.body()
                    # In particular retain Host, Authorization, signed headers,
                    # raw query and body framing. The real provider validates
                    # the signature against the original forwarding authority.
                    upstream.putrequest(self.command, self.path, skip_host=True, skip_accept_encoding=True)
                    for name, value in self.headers.items():
                        upstream.putheader(name, value)
                    upstream.endheaders(body if body else None)
                    response = upstream.getresponse()
                    payload = response.read(maximum + 1)
                    if len(payload) > maximum:
                        raise ValueError("fixture response exceeds bound")
                    self.send_response_only(response.status)
                    for name, value in response.getheaders():
                        if name.lower() not in process.HOP_HEADERS and name.lower() != "content-length":
                            self.send_header(name, value)
                    length = response.getheader("Content-Length", "0") if self.command == "HEAD" else str(len(payload))
                    self.send_header("Content-Length", length)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if self.command != "HEAD":
                        self.wfile.write(payload)
                except Exception as error:
                    gate.errors.append(type(error).__name__)
                    self.send_response_only(502)
                    self.send_header("Content-Length", "0")
                    self.send_header("Connection", "close")
                    self.end_headers()
                finally:
                    upstream.close()
                    self.close_connection = True

            do_GET = do_POST = do_PUT = do_HEAD = do_DELETE = handle_request

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(fixture.directory / "server.pem", fixture.directory / "server.key")
        self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
        self.endpoint = f"https://localhost:{self.server.server_port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def arm(self, bucket, destination, hook):
        with self.lock:
            assert self.hook is None and not self.triggered.is_set(), "publication gate already used"
            self.hook = ("/" + bucket + "/" + destination, hook)

    def before_publication(self, method, path):
        parsed = urllib.parse.urlsplit(path)
        query = urllib.parse.parse_qs(parsed.query)
        operation = ("put_object" if method == "PUT" and "uploadId" not in query
                     else "complete_multipart_upload" if method == "POST" and "uploadId" in query else None)
        with self.lock:
            if not self.hook or urllib.parse.unquote(parsed.path) != self.hook[0] or operation is None:
                return
            _, hook = self.hook
            self.hook = None
        hook()
        self.operation = operation
        self.triggered.set()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        assert not self.thread.is_alive(), "publication gate did not stop"


class Provider:
    def __init__(self, binary: Path, fixture):
        self.gate = None
        self.directory = fixture.directory / "minio"
        self.directory.mkdir()
        self.data = self.directory / "data"
        self.data.mkdir()
        certs = self.directory / "certs"
        certs.mkdir()
        shutil.copyfile(fixture.directory / "server.pem", certs / "public.crt")
        shutil.copyfile(fixture.directory / "server.key", certs / "private.key")
        (certs / "private.key").chmod(0o600)
        self.port = process.free_port()
        self.endpoint = f"https://localhost:{self.port}"
        self.context = fixture.context
        environment = os.environ.copy()
        environment.update(MINIO_ROOT_USER="synthetic-access-key", MINIO_ROOT_PASSWORD=process.S3_SECRET,
                           MINIO_BROWSER="off", MINIO_UPDATE="off", MINIO_REGION_NAME="us-east-1")
        self.output = (self.directory / "server.log").open("wb")
        self.child = subprocess.Popen([str(binary.resolve()), "--certs-dir", str(certs), "server",
                                       "--address", f"127.0.0.1:{self.port}", str(self.data)],
                                      env=environment, stdout=self.output, stderr=subprocess.STDOUT)
        self.client = boto3.client("s3", endpoint_url=self.endpoint, region_name="us-east-1",
                                  aws_access_key_id="synthetic-access-key", aws_secret_access_key=process.S3_SECRET,
                                  verify=str(fixture.ca), config=Config(signature_version="s3v4",
                                  retries={"max_attempts": 0}, connect_timeout=5, read_timeout=15))
        try:
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                if self.child.poll() is not None:
                    raise AssertionError("disposable S3 provider exited during startup")
                try:
                    self.client.list_buckets()
                    break
                except Exception as error:
                    # Startup errors are not emitted because HTTP errors can
                    # embed signed URLs. The bounded deadline reports only type.
                    self.startup_error = type(error).__name__
                    time.sleep(0.1)
            else:
                raise AssertionError("disposable S3 provider did not become ready")
            self.bucket = "hosted-presign-" + uuid.uuid4().hex
            self.client.create_bucket(Bucket=self.bucket)
            self.client.put_bucket_versioning(Bucket=self.bucket, VersioningConfiguration={"Status": "Enabled"})
            self.gate = PublicationGate(self, fixture)
            self.endpoint = self.gate.endpoint
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.gate:
            self.gate.close()
            self.gate = None
        if self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=5)
        self.output.close()

    def request(self, method, url, body=b"", headers=None):
        parsed = urllib.parse.urlsplit(url)
        assert f"{parsed.scheme}://{parsed.netloc}" == self.endpoint, "transfer escaped configured S3 origin"
        headers = headers or {}
        assert not any(name.lower() == "authorization" for name in headers), "OAuth leaked to S3"
        connection = http.client.HTTPSConnection("localhost", parsed.port, context=self.context, timeout=15)
        try:
            # Construct headers manually so missing Content-Length negative tests
            # cannot be silently repaired by a high-level HTTP client.
            connection.putrequest(method, parsed.path + ("?" + parsed.query if parsed.query else ""),
                                  skip_accept_encoding=True)
            for name, value in headers.items():
                connection.putheader(name, str(value))
            connection.endheaders(body if body else None)
            response = connection.getresponse()
            return response.status, {k.lower(): v for k, v in response.getheaders()}, response.read()
        finally:
            connection.close()

    def head(self, path):
        try:
            return self.client.head_object(Bucket=self.bucket, Key=path.removeprefix("/Artifacts/"))
        except ClientError as error:
            if error.response["ResponseMetadata"]["HTTPStatusCode"] == 404:
                return None
            raise AssertionError("provider HEAD failed unexpectedly") from None


def tool(fixture, token, name, arguments, *, error=None):
    response = fixture.rpc(token, "tools/call", {"name": name, "arguments": arguments})
    result = response.get("result", {})
    failed = "error" in response or result.get("isError", False)
    value = result.get("structuredContent", response.get("error"))
    if error is None:
        assert not failed, f"{name} failed unexpectedly"
    else:
        assert failed and value == {"error": error}, f"{name} did not return expected {error}"
    return value


def assert_signed_header_refusal(response, label):
    status, _, rejection = response
    try:
        code = ElementTree.fromstring(rejection).findtext("Code")
    except ElementTree.ParseError:
        code = None
    # The pinned provider's ErrUnsignedHeaders is specifically HTTP400 with
    # AccessDenied. Do not accept an unrelated failure or print bearer material.
    assert status == 400 and code == "AccessDenied", (
        f"{label} did not produce the provider's signed-header refusal (HTTP {status})")


def wait_until(action, message, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if action():
            return
        time.sleep(0.1)
    raise AssertionError(message)


def make_config(fixture, minio, directory):
    config = json.loads((ROOT / "deploy/hosted/example-s3.json").read_text())
    config.update(public_url=fixture.origin, listen=f"127.0.0.1:{fixture.backend_port}", allow_non_loopback=False)
    config["auth"].update(issuer=fixture.origin + "/identity", audience=fixture.origin + "/mcp",
                          jwks_url=fixture.origin + "/jwks", jwks_cache_seconds=30, jwks_refresh_min_seconds=5)
    for grant in config["grants"]:
        grant["issuer"] = fixture.origin + "/identity"
    config["storages"][0]["record"]["config"].update(endpoint=minio.endpoint, bucket=minio.bucket)
    config["storages"][0]["credentials"] = {
        "accessKeyId": {"kind": "env", "name": "INFIMOUNT_QUALIFY_ACCESS_KEY"},
        "secretAccessKey": {"kind": "env", "name": "INFIMOUNT_QUALIFY_SECRET_KEY"}}
    config["limits"].update(inline_bytes=1024 * 1024, json_bytes=2 * 1024 * 1024,
                              transfer_bytes=16 * 1024 * 1024, principal_staging_bytes=128 * 1024 * 1024,
                              staging_bytes=128 * 1024 * 1024, max_grants_per_principal=64,
                              grant_ttl_seconds=30)
    state = directory / "state"
    state.mkdir(mode=0o700)
    config["state"] = {"mode": "shared_filesystem", "root": str(state), "quotas": [
        {"storage_id": "hosted-artifacts", "prefix": "tenants/alpha", "max_bytes": 256 * 1024 * 1024,
         "max_objects": 256},
        {"storage_id": "hosted-artifacts", "prefix": "tenants/beta", "max_bytes": 256 * 1024 * 1024,
         "max_objects": 256}], "retention": [
        {"storage_id": "hosted-artifacts", "prefix_pattern": "tenants/alpha/users/alice/retained", "seconds": 6}]}
    config["delivery"] = {"mode": "presigned", "max_ttl_seconds": 30, "uploads": True,
                           "provider_qualified": True}
    config["audit"] = {"acting_for_clients": [{"issuer": fixture.origin + "/identity", "subject": "alice",
                         "tenant": "alpha", "client_id": "artifact-agent"}]}
    return config


def exercise(args, report):
    with tempfile.TemporaryDirectory(prefix="infimount-presign-") as temporary:
        directory = Path(temporary)
        fixture = process.Fixture(directory)
        minio = service = None
        issued_urls = []
        try:
            minio = Provider(args.provider_binary, fixture)
            config = make_config(fixture, minio, directory)
            service = process.Service(args, fixture, config, directory)
            service.start()
            token = fixture.token()
            root = process.ALICE

            def call(name, arguments, **kwargs):
                arguments = {**arguments, "acting_for": "presign-qualification"}
                value = tool(fixture, token, name, arguments, **kwargs)
                if isinstance(value, dict) and isinstance(value.get("url"), str):
                    issued_urls.append(value["url"])
                return value

            def create_upload(label, data, ttl=15, **extra):
                path = root + "/" + label + "-" + uuid.uuid4().hex
                grant = call("create_upload", {"path": path, "size": len(data), "sha256": process.sha(data),
                                               "ttl_seconds": ttl, **extra})
                assert grant["method"] == "PUT" and grant["requires_authorization"] is False
                assert grant["headers"]["content-length"] == str(len(data))
                assert grant["headers"]["if-none-match"] == "*"
                assert grant["headers"]["x-amz-checksum-sha256"] == base64.b64encode(hashlib.sha256(data).digest()).decode()
                parsed = urllib.parse.urlsplit(grant["url"])
                key = urllib.parse.unquote(parsed.path).removeprefix("/" + minio.bucket + "/")
                assert key.startswith(STAGING_PREFIX) and key != path.removeprefix("/Artifacts/")
                return path, grant, key

            # Prove real provider controls independently of hosted completion.
            control = "provider-controls/" + uuid.uuid4().hex
            minio.client.put_object(Bucket=minio.bucket, Key=control, Body=b"good", IfNoneMatch="*")
            try:
                minio.client.put_object(Bucket=minio.bucket, Key=control, Body=b"evil", IfNoneMatch="*")
            except ClientError as error:
                assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 412
            else:
                raise AssertionError("provider ignored create-only precondition")
            try:
                minio.client.put_object(Bucket=minio.bucket, Key=control + "-checksum", Body=b"bad",
                                        ChecksumSHA256=base64.b64encode(hashlib.sha256(b"good").digest()).decode())
            except ClientError as error:
                assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 400
            else:
                raise AssertionError("provider ignored SHA-256 checksum")
            report.append("real Silo: atomic If-None-Match and SHA-256 negative controls over private-CA TLS")

            payload = b"<html><script>never render this inline</script></html>\x00\xff"
            path = root + "/active.html"
            call("write_file", {"path": path, "content": base64.b64encode(payload).decode(),
                                "encoding": "base64", "content_type": "text/html"})
            link = call("create_download", {"path": path, "ttl_seconds": 15})
            assert link["delivery"] == "presigned" and link["requires_authorization"] is False
            assert link["single_use"] is False and not link["headers"]
            query = urllib.parse.parse_qs(urllib.parse.urlsplit(link["url"]).query)
            version = query["versionId"][0]
            assert version != "null"
            for _ in range(2):
                status, headers, body = minio.request("GET", link["url"])
                assert status == 200 and body == payload
                assert headers["content-type"] == "application/octet-stream"
                assert headers["content-disposition"] == "attachment"
                assert "no-store" in headers["cache-control"]
            for field, value in (("response-content-disposition", "inline"),
                                 ("response-content-type", "text/html"),
                                 ("versionId", "null")):
                parsed = urllib.parse.urlsplit(link["url"])
                tampered = [(name, value if name == field else original)
                            for name, original in urllib.parse.parse_qsl(parsed.query)]
                changed = urllib.parse.urlunsplit(parsed._replace(query=urllib.parse.urlencode(tampered)))
                assert minio.request("GET", changed)[0] == 403, "GET binding was not signed: " + field
            # A version-bound URL intentionally remains attached to the old
            # bytes after an operator overwrite or ordinary delete marker.
            key = path.removeprefix("/Artifacts/")
            minio.client.put_object(Bucket=minio.bucket, Key=key, Body=b"replacement")
            assert minio.request("GET", link["url"])[2] == payload
            minio.client.delete_object(Bucket=minio.bucket, Key=key)
            assert minio.request("GET", link["url"])[2] == payload
            minio.client.delete_object(Bucket=minio.bucket, Key=key, VersionId=version)
            assert minio.request("GET", link["url"])[0] == 404
            report.append("GET: exact-version reusable bearer, forced attachment/octet-stream, overwrite/delete-marker semantics and exact-version revocation")

            path = root + "/expiry.svg"
            call("write_file", {"path": path, "content": "<svg/>", "content_type": "image/svg+xml"})
            link = call("create_download", {"path": path, "ttl_seconds": 2})
            assert minio.request("GET", link["url"])[0] == 200
            wait_until(lambda: minio.request("GET", link["url"])[0] == 403,
                       "presigned GET remained valid after expiry", timeout=5)
            call("create_download", {"path": path, "ttl_seconds": 901}, error="invalid_request")
            proxy = call("create_download", {"path": path, "mode": "proxy"})
            assert proxy["delivery"] == "proxy" and proxy["requires_authorization"] is True
            assert fixture.request("GET", proxy["url"], token)[2] == b"<svg/>"
            report.append("GET: enforced short TTL, oversized TTL refusal and explicitly selectable authenticated proxy")

            data = b"sandbox-output\x00\xff\n"
            path, grant, stage_key = create_upload("valid", data)
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 200
            assert minio.head(path) is None, "unverified stage appeared in published namespace"
            unsigned_stage = urllib.parse.urlunsplit(urllib.parse.urlsplit(grant["url"])._replace(query=""))
            assert minio.request("GET", unsigned_stage)[0] == 403, "stage allowed anonymous reads"
            assert minio.request("PUT", unsigned_stage, data,
                                 {"content-length": str(len(data))})[0] == 403, "stage allowed unsigned writes"
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 412
            result = call("complete_upload", {"id": grant["upload_id"]})
            assert result["sha256"] == process.sha(data) and result["written_bytes"] == len(data)
            assert base64.b64decode(call("read_file", {"path": path})["content"]) == data
            again = call("complete_upload", {"id": grant["upload_id"]})
            assert again["sha256"] == result["sha256"] and again["written_bytes"] == len(data)
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 412
            assert minio.client.head_object(Bucket=minio.bucket, Key=stage_key)["ContentLength"] == len(data)
            report.append("PUT: private stage, exact bytes/hash, create-only publication, idempotent completion and replay refusal before and after completion")

            verified = b"verified-private-local-source\x00\xff"
            substituted = b"x" * len(verified)
            path, grant, stage_key = create_upload("after-verification", verified)
            assert minio.request("PUT", grant["url"], verified, grant["headers"])[0] == 200
            original_version = minio.client.head_object(Bucket=minio.bucket, Key=stage_key)["VersionId"]

            def mutate_verified_source():
                # Publishing is fsynced only after exact bytes/hash have been
                # verified into a private stage. This hook runs immediately
                # before the provider receives the final PUT or multipart
                # completion, so replacement is deterministic, not a timer race.
                document = json.loads((Path(config["state"]["root"]) / "state.json").read_text())
                reservation = document["reservations"][grant["upload_id"]]
                assert reservation["phase"] == "publishing"
                assert reservation["sha256"] == process.sha(verified)
                assert reservation["size_bytes"] == len(verified)
                replacement = minio.client.put_object(Bucket=minio.bucket, Key=stage_key, Body=substituted)
                assert replacement["VersionId"] != original_version

            minio.gate.arm(minio.bucket, path.removeprefix("/Artifacts/"), mutate_verified_source)
            result = call("complete_upload", {"id": grant["upload_id"]})
            assert minio.gate.triggered.is_set(), "publication did not pass the mutation gate"
            assert minio.gate.operation in ("put_object", "complete_multipart_upload")
            assert not minio.gate.errors, "provider forwarding or deterministic mutation failed"
            assert result["sha256"] == process.sha(verified) and result["written_bytes"] == len(verified)
            assert base64.b64decode(call("read_file", {"path": path})["content"]) == verified
            changed = minio.client.get_object(Bucket=minio.bucket, Key=stage_key)
            with contextlib.closing(changed["Body"]):
                assert changed["Body"].read() == substituted
            report.append("publication: remote source replaced after verified import and before provider publication, final artifact retains the verified original bytes")

            variants = ("wrong-length", "wrong-checksum-body", "wrong-checksum-header", "wrong-path",
                        "missing-checksum", "missing-create-only", "missing-length", "missing-content-type")
            for variant in variants:
                path, grant, _ = create_upload(variant, data)
                headers, body, url = dict(grant["headers"]), data, grant["url"]
                if variant == "wrong-length":
                    body = data[:-1]
                    headers["content-length"] = str(len(body))
                elif variant == "wrong-checksum-body":
                    body = b"x" * len(data)
                elif variant == "wrong-checksum-header":
                    headers["x-amz-checksum-sha256"] = base64.b64encode(hashlib.sha256(b"wrong").digest()).decode()
                elif variant == "wrong-path":
                    parsed = urllib.parse.urlsplit(url)
                    url = urllib.parse.urlunsplit(parsed._replace(path=parsed.path + "-tampered"))
                else:
                    headers.pop({"missing-checksum": "x-amz-checksum-sha256", "missing-create-only": "if-none-match",
                                 "missing-length": "content-length", "missing-content-type": "content-type"}[variant])
                assert minio.request("PUT", url, body, headers)[0] in (400, 403, 411), variant + " reached storage"
                assert minio.head(path) is None, variant + " published destination bytes"
                call("abort_upload", {"id": grant["upload_id"]})
                assert minio.request("PUT", grant["url"], data, grant["headers"])[0] in (403, 412)

            # These extra headers must be rejected by the actual provider, not
            # by the forwarding fixture. Old upstream MinIO could reinterpret
            # a signed PUT as CopyObject and read a source outside caller grants.
            private_key = "provider-private/" + uuid.uuid4().hex
            private_bytes = b"private source outside the caller's artifact grants"
            private_version = minio.client.put_object(Bucket=minio.bucket, Key=private_key,
                                                       Body=private_bytes)["VersionId"]
            private_url = minio.endpoint + "/" + minio.bucket + "/" + private_key
            assert minio.request("GET", private_url)[0] == 403, "control source was not private"
            for name, value in (("x-amz-copy-source", "/" + minio.bucket + "/" + private_key),
                                ("x-amz-meta-qualification", "unsigned-metadata"),
                                ("x-amz-tagging", "qualification=unsigned")):
                path, grant, stage_key = create_upload("unsigned-header", data)
                headers = {**grant["headers"], name: value}
                assert_signed_header_refusal(minio.request("PUT", grant["url"], data, headers), name)
                versions = minio.client.list_object_versions(Bucket=minio.bucket, Prefix=stage_key)
                assert not versions.get("Versions") and not versions.get("DeleteMarkers"), (
                    "unsigned header created a private stage version")
                assert minio.head(path) is None, "unsigned header published destination bytes"
                source = minio.client.get_object(Bucket=minio.bucket, Key=private_key)
                with contextlib.closing(source["Body"]):
                    assert source["VersionId"] == private_version and source["Body"].read() == private_bytes
                call("abort_upload", {"id": grant["upload_id"]})
            report.append("PUT: signed field tampering, missing headers, corrupt bodies and unsigned copy-source/metadata/tagging are refused, source and destination stay unchanged, abort seals capability")

            path, grant, _ = create_upload("destination-race", data)
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 200
            minio.client.put_object(Bucket=minio.bucket, Key=path.removeprefix("/Artifacts/"), Body=b"sentinel")
            call("complete_upload", {"id": grant["upload_id"]}, error="conflict")
            conflict_id = grant["upload_id"]

            def assert_conflict_reservation_held():
                document = json.loads((Path(config["state"]["root"]) / "state.json").read_text())
                reservation = document["reservations"].get(conflict_id)
                assert reservation is not None, "uncertain publication released its quota reservation"
                assert reservation["phase"] == "publishing" and reservation["kind"] == "upload"
                assert reservation["size_bytes"] == len(data) and reservation["sha256"] == process.sha(data)
                assert conflict_id not in document["receipts"], "conflicting bytes produced a success receipt"

            assert_conflict_reservation_held()
            response = minio.client.get_object(Bucket=minio.bucket, Key=path.removeprefix("/Artifacts/"))
            with contextlib.closing(response["Body"]):
                assert response["Body"].read() == b"sentinel"
            path, grant, stage_key = create_upload("corrupt-stage", data)
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 200
            # A privileged fixture changes the stage directly, bypassing the
            # signed capability. Completion must independently verify bytes.
            minio.client.put_object(Bucket=minio.bucket, Key=stage_key, Body=b"x" * len(data))
            call("complete_upload", {"id": grant["upload_id"]}, error="invalid_request")
            assert minio.head(path) is None
            report.append("completion: concurrent destination creation preserves sentinel, independent hash verification rejects privileged stage mutation")

            path, grant, stage_key = create_upload("abandoned", data, ttl=2)
            assert minio.request("PUT", grant["url"], data, grant["headers"])[0] == 200
            wait_until(lambda: minio.request("PUT", grant["url"], data, grant["headers"])[0] == 403,
                       "expired upload capability still accepted", timeout=5)

            def no_stage_versions():
                listing = minio.client.list_object_versions(Bucket=minio.bucket, Prefix=stage_key)
                return not listing.get("Versions") and not listing.get("DeleteMarkers")

            wait_until(no_stage_versions, "abandoned stage versions were not reclaimed", timeout=10)
            assert minio.head(path) is None
            minio.client.put_object(Bucket=minio.bucket, Key=stage_key, Body=data)
            wait_until(no_stage_versions, "late stage recreation escaped periodic cleanup", timeout=10)
            assert_conflict_reservation_held()
            report.append("cleanup: expired URL rejected, abandoned and late stages reclaimed despite a conflicting publication, uncertain quota reservation preserved")

            path = root + "/retained/report.bin"
            call("write_file", {"path": path, "content": "retained"})
            link = call("create_download", {"path": path, "ttl_seconds": 30})
            assert link["delivery"] == "presigned" and minio.request("GET", link["url"])[0] == 200
            version = urllib.parse.parse_qs(urllib.parse.urlsplit(link["url"]).query)["versionId"][0]

            def exact_version_gone():
                try:
                    minio.client.head_object(Bucket=minio.bucket, Key=path.removeprefix("/Artifacts/"), VersionId=version)
                    return False
                except ClientError as error:
                    return error.response["ResponseMetadata"]["HTTPStatusCode"] == 404

            wait_until(exact_version_gone, "retention left the published version readable", timeout=15)
            assert minio.request("GET", link["url"])[0] in (403, 404)
            call("stat_path", {"path": path}, error="not_found")
            report.append("retention: logical expiry, exact-version physical deletion and outstanding bearer denial")

            # Version-suspended objects have a mutable 'null' version. URL-only
            # mode must relay, while the explicit programmatic mode signs ETag.
            minio.client.put_bucket_versioning(Bucket=minio.bucket, VersioningConfiguration={"Status": "Suspended"})
            path = root + "/etag-only.bin"
            call("write_file", {"path": path, "content": "etag-original"})
            proxy = call("create_download", {"path": path})
            assert proxy["delivery"] == "proxy" and proxy["requires_authorization"] is True
            assert fixture.request("GET", proxy["url"], token)[2] == b"etag-original"
            conditional = call("create_download", {"path": path, "mode": "presigned_headers"})
            assert conditional["headers"]["if-match"]
            assert minio.request("GET", conditional["url"], headers=conditional["headers"])[2] == b"etag-original"
            assert_signed_header_refusal(minio.request("GET", conditional["url"]), "missing If-Match")
            minio.client.put_object(Bucket=minio.bucket, Key=path.removeprefix("/Artifacts/"), Body=b"etag-replacement")
            assert minio.request("GET", conditional["url"], headers=conditional["headers"])[0] == 412
            report.append("ETag: null versions never become URL-only capabilities, browser fallback remains proxy, required If-Match is signed and changed objects fail")

            service.stop()
            logs = service.log.read_text()
            assert "X-Amz-Signature" not in logs and "X-Amz-Credential" not in logs, "signature material reached logs"
            for secret in (*fixture.tokens, process.S3_SECRET, *issued_urls):
                assert secret not in logs, "credential or bearer URL reached service logs"
            audit = [json.loads(row["fields"]["event"]) for line in logs.splitlines()
                     if (row := json.loads(line)).get("target") == "infimount_hosted::audit"]
            assert any(row.get("acting_for") == "presign-qualification" for row in audit), "trusted attribution missing"
            issuances = [row for row in audit if row.get("ttl_seconds") is not None]
            assert issuances and all(0 < row["ttl_seconds"] <= 30 for row in issuances), "bounded issuance TTL missing"
            assert all(row["subject"] == "alice" and row["tenant"] == "alpha" and
                       row["acting_for"] == "presign-qualification" for row in issuances), "issuance attribution changed"
            assert not minio.gate.errors, "provider forwarding fixture reported transport failures"
            report.append("audit: verified principal attribution retained, URLs/signatures/OAuth/S3 secrets excluded")
        except BaseException:
            # Do not dump response objects or provider logs containing capabilities.
            if service and service.log.exists():
                for line in service.log.read_text(errors="replace").splitlines()[-20:]:
                    if not line.startswith("{") and "http" not in line and "token" not in line.lower():
                        print(line[:300], flush=True)
            raise
        finally:
            if service:
                service.stop()
            if minio:
                minio.close()
            fixture.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--provider-binary", required=True, type=Path)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    args.image = None
    with args.provider_binary.open("rb") as binary:
        assert hashlib.file_digest(binary, "sha256").hexdigest() == PROVIDER_SHA256, "provider checksum differs from pinned release"
    report = Evidence()
    exercise(args, report)
    evidence = {"target": "production-binary", "provider": "Silo", "provider_repository": "pgsty/silo",
                "provider_release": PROVIDER_RELEASE, "provider_source_commit": PROVIDER_SOURCE,
                "provider_release_archive_sha256": PROVIDER_ARCHIVE_SHA256,
                "provider_sha256": PROVIDER_SHA256, "tls": "private-ca-verified", "passed": report,
                "external_cloud_credentials": False}
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"Presigned provider acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
