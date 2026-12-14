#!/usr/bin/env python3
"""Qualify shared hosted state, quotas, retention and events with real processes.

Two production executables share one private POSIX state directory and an S3
namespace. A disposable HTTPS gateway routes requests to either replica without
changing the public origin. Moto models storage operations and version deletion,
not presigned signature enforcement, which has a separate real-provider gate.
Fault injection is entirely in the disposable storage/webhook providers.
"""
from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import copy
import fcntl
import hashlib
import http.client
import http.server
import importlib.util
import json
import logging
from pathlib import Path
import re
import secrets
import socket
import ssl
import tempfile
import threading
import time
import urllib.parse
import uuid

import boto3
from botocore.config import Config as BotoConfig
from botocore.exceptions import ClientError


ROOT = Path(__file__).resolve().parent.parent
TENANT_PATH = "/Artifacts/tenants/"
ROUTE_HEADER = "X-Qualification-Replica"


def helpers():
    spec = importlib.util.spec_from_file_location(
        "hosted_process_fixtures", ROOT / "scripts/qualify-hosted-process.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def eventually(action, message, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = action()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(message)


class Endpoint:
    """A client view of one replica behind the same disposable HTTPS origin."""

    def __init__(self, fixture, name, directory, backend_port, module):
        self.fixture, self.name, self.directory = fixture, name, directory
        self.backend_port, self.module = backend_port, module
        directory.mkdir(mode=0o700)

    def __getattr__(self, name):
        return getattr(self.fixture, name)

    def request(self, method, path, token=None, body=b"", headers=None):
        supplied = {**(headers or {}), ROUTE_HEADER: self.name}
        return self.fixture.request(method, path, token, body, supplied)

    def rpc(self, token, method, params):
        return self.module.Fixture.rpc(self, token, method, params)

    def tool(self, token, name, arguments, error=False):
        return self.module.Fixture.tool(self, token, name, arguments, error)


def install_replica_routing(fixture, ports, module):
    base = fixture.server.RequestHandlerClass

    class Handler(base):
        def handle_request(self):
            if self.path in ("/jwks", "/issue", "/v1/metrics") or self.path.startswith("/platform/"):
                return super().handle_request()
            replica = self.headers.get(ROUTE_HEADER, "a")
            if replica not in ports:
                self.respond(400, b"{}")
                return
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            connection = http.client.HTTPConnection("127.0.0.1", ports[replica], timeout=20)
            try:
                connection.request(self.command, self.path, body=body, headers={
                    key: value for key, value in self.headers.items()
                    if key.lower() not in module.HOP_HEADERS and key.lower() != ROUTE_HEADER.lower()
                })
                response = connection.getresponse()
                self.respond(response.status, response.read(), dict(response.getheaders()))
            except (OSError, http.client.HTTPException):
                self.respond(502, b"{}")
            finally:
                connection.close()

        do_GET = do_POST = do_PUT = do_HEAD = do_DELETE = handle_request

    fixture.server.RequestHandlerClass = Handler


class Webhook:
    def __init__(self, fixture, directory):
        self.secret = secrets.token_urlsafe(32)
        self.secret_file = directory / "webhook-token"
        self.secret_file.write_text(self.secret)
        self.secret_file.chmod(0o600)
        self.records = []
        self.lock = threading.Lock()
        self.failures = {}
        self.errors = []
        webhook = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                body = self.rfile.read(length)
                if self.path != "/published" or length > 8192:
                    webhook.errors.append("webhook endpoint or size contract violated")
                    self.send_error(400)
                    return
                if self.headers.get("Authorization") != "Bearer " + webhook.secret:
                    webhook.errors.append("webhook authorization missing or incorrect")
                    self.send_error(401)
                    return
                payload = json.loads(body)
                event_id = payload.get("event_id")
                key = self.headers.get("Idempotency-Key")
                if key != event_id:
                    webhook.errors.append("webhook idempotency header disagrees with event ID")
                path = payload.get("object", {}).get("path")
                with webhook.lock:
                    failures = webhook.failures.get(path, 0)
                    status = 500 if failures else 204
                    if failures > 0:
                        webhook.failures[path] -= 1
                    webhook.records.append({"payload": payload, "idempotency_key": key,
                                            "status": status})
                self.send_response(status)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(fixture.directory / "server.pem", fixture.directory / "server.key")
        self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
        self.endpoint = f"https://localhost:{self.server.server_port}/published"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def for_path(self, path):
        with self.lock:
            return [copy.deepcopy(row) for row in self.records if row["payload"]["object"]["path"] == path]

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def controlled_storage(module):
    class Storage(module.S3Fixture):
        def __init__(self):
            super().__init__()
            self.hold_key = None
            self.published = threading.Event()
            self.release = threading.Event()
            self.block_delete_prefix = None
            self.hold_head_key = None
            self.head_started = threading.Event()
            self.head_repeated = threading.Event()
            self.head_lock = threading.Lock()
            self.head_release = threading.Event()
            self.head_timed_out = threading.Event()
            self.hold_get_key = None
            self.get_started = threading.Event()
            self.get_release = threading.Event()
            self.get_timed_out = threading.Event()
            self.concurrent_requests = False
            self.backend_lock = threading.Lock()

        def start(self, concurrent=False):
            if not concurrent:
                return super().start()
            assert self.server is None, "S3 fixture is already running"
            self.concurrent_requests = True
            # The delayed request must not block unrelated fixture operations.
            # Actual Moto dispatch remains serialized below, preserving its
            # conditional-publication semantics even with threaded HTTP input.
            self.server = module.make_server(self.host, self.port, self.dispatch, threaded=True,
                                             request_handler=module.MotoRequestHandler)
            self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
            self.thread.start()

        def dispatch_backend(self, environ, start_response):
            if not self.concurrent_requests:
                return super().dispatch(environ, start_response)
            captured = {}

            def intercept(status, headers, exc_info=None):
                captured.update(status=status, headers=headers, exc_info=exc_info)

            with self.backend_lock:
                response = super().dispatch(environ, intercept)
                try:
                    chunks = list(response)
                finally:
                    if hasattr(response, "close"):
                        response.close()
            start_response(captured["status"], captured["headers"], captured["exc_info"])
            return chunks

        def dispatch(self, environ, start_response):
            path = environ.get("PATH_INFO", "")
            method = environ["REQUEST_METHOD"]
            if method == "GET" and self.hold_get_key and path.endswith("/" + self.hold_get_key):
                self.get_started.set()
                if not self.get_release.wait(timeout=45):
                    self.get_timed_out.set()
                    start_response("503 Service Unavailable", [("Content-Length", "0")])
                    return [b""]
            if method == "HEAD" and self.hold_head_key and path.endswith("/" + self.hold_head_key):
                with self.head_lock:
                    if self.head_started.is_set():
                        self.head_repeated.set()
                    self.head_started.set()
                if not self.head_release.wait(timeout=45):
                    self.head_timed_out.set()
                start_response("503 Service Unavailable", [("Content-Length", "0")])
                return [b""]
            if method == "DELETE" and self.block_delete_prefix and self.block_delete_prefix in path:
                payload = b"<Error><Code>ServiceUnavailable</Code></Error>"
                start_response("503 Service Unavailable", [("Content-Type", "application/xml"),
                                                            ("Content-Length", str(len(payload)))])
                return [payload]
            query = urllib.parse.parse_qs(environ.get("QUERY_STRING", ""), keep_blank_values=True)
            publication = (method == "PUT" and "uploadId" not in query) or (
                method == "POST" and "uploadId" in query
            )
            if not (self.hold_key and path.endswith("/" + self.hold_key) and publication):
                return self.dispatch_backend(environ, start_response)
            captured = {}

            def intercept(status, headers, exc_info=None):
                captured.update(status=status, headers=headers, exc_info=exc_info)

            response = self.dispatch_backend(environ, intercept)
            try:
                chunks = list(response)
            finally:
                if hasattr(response, "close"):
                    response.close()
            if int(captured["status"].split(" ", 1)[0]) in (200, 201, 204):
                self.published.set()
                assert self.release.wait(timeout=30), "publication fault injection was not released"
            start_response(captured["status"], captured["headers"], captured["exc_info"])
            return chunks

    return Storage()


class Cluster:
    def __init__(self, args, directory, module, limits=None):
        self.args, self.directory, self.module = args, directory, module
        self.fixture = module.Fixture(directory)
        self.ports = {name: module.free_port() for name in ("a", "b", "c")}
        install_replica_routing(self.fixture, self.ports, module)
        self.state = directory / "shared-state"
        self.state.mkdir(mode=0o700)
        self.storage = controlled_storage(module)
        self.storage.start()
        self.webhook = Webhook(self.fixture, directory)
        self.client = boto3.client(
            "s3", endpoint_url=f"http://127.0.0.1:{self.storage.port}", region_name="us-east-1",
            aws_access_key_id="synthetic-access-key", aws_secret_access_key=module.S3_SECRET,
            config=BotoConfig(retries={"max_attempts": 0}, connect_timeout=2, read_timeout=5),
        )
        self.bucket = "shared-qualification-" + uuid.uuid4().hex
        self.client.create_bucket(Bucket=self.bucket)
        self.client.put_bucket_versioning(Bucket=self.bucket, VersioningConfiguration={"Status": "Enabled"})
        self.config = json.loads((ROOT / "deploy/hosted/example-s3.json").read_text())
        self.config.update({"public_url": self.fixture.origin, "allow_non_loopback": False})
        record = self.config["storages"][0]["record"]
        record["config"] = {"bucket": self.bucket, "region": "us-east-1",
                            "endpoint": f"http://127.0.0.1:{self.storage.port}"}
        record["mcp_policy"]["rules"] = [record["mcp_policy"]["rules"][0]]
        record["mcp_policy"]["rules"][0].update({"id": "platform-tenants", "prefix": "tenants"})
        self.config["storages"][0]["credentials"] = {
            "accessKeyId": {"kind": "env", "name": "INFIMOUNT_QUALIFY_ACCESS_KEY"},
            "secretAccessKey": {"kind": "env", "name": "INFIMOUNT_QUALIFY_SECRET_KEY"},
        }
        issuer = self.fixture.origin + "/identity"
        self.config["auth"].update({"issuer": issuer, "audience": self.fixture.origin + "/mcp",
                                    "jwks_url": self.fixture.origin + "/jwks"})
        self.config["grants"] = [{"issuer": issuer, "subject": "platform-service", "tenant": "platform",
                                  "client_id": "platform-gateway", "storage_id": record["id"],
                                  "prefix": "tenants", "read": True, "create": True, "download": True}]
        self.config["grants"].append({**self.config["grants"][0], "subject": "platform-peer"})
        self.config["audit"] = {"acting_for_clients": [{"issuer": issuer, "subject": "platform-service",
                                "tenant": "platform", "client_id": "platform-gateway"}]}
        self.config["limits"].update({
            "json_bytes": 4096, "inline_bytes": 1024, "transfer_bytes": 4096,
            "staging_bytes": 65536, "principal_staging_bytes": 65536,
            "chunk_bytes": 256, "global_concurrency": 8, "principal_concurrency": 4,
            "max_grants": 8, "max_grants_per_principal": 3,
            "grant_ttl_seconds": 120, "request_timeout_seconds": 15,
        })
        self.config["limits"].update(limits or {})
        self.config["state"] = {
            "mode": "shared_filesystem", "root": str(self.state),
            "quotas": [{"storage_id": record["id"], "prefix": "tenants/" + tenant,
                        "max_bytes": size, "max_objects": count} for tenant, size, count in (
                            ("bytes", 8, 10), ("objects", 1024, 1), ("race", 6, 1), ("retention", 5, 1)
                        )],
            "retention": [{"storage_id": record["id"], "prefix_pattern": "tenants/retention/runs/*",
                           "seconds": 4}],
        }
        self.config["events"] = {
            "mode": "webhook", "endpoint": self.webhook.endpoint,
            "bearer_token": {"kind": "file", "path": str(self.webhook.secret_file)},
            "interval_seconds": 1, "max_attempts": 3, "retry_seconds": 1, "timeout_milliseconds": 500,
        }
        self.endpoints, self.services = {}, {}
        for name in ("a", "b"):
            self.add_replica(name)
        self.token = self.fixture.token("platform-service", tenant_id="platform", client_id="platform-gateway",
                                        exp=int(time.time()) + 1800)
        self.peer_token = self.fixture.token("platform-peer", tenant_id="platform", client_id="platform-gateway",
                                             exp=int(time.time()) + 1800)

    def add_replica(self, name, config=None):
        endpoint = Endpoint(self.fixture, name, self.directory / ("replica-" + name), self.ports[name], self.module)
        settings = copy.deepcopy(config or self.config)
        settings["listen"] = f"127.0.0.1:{self.ports[name]}"
        self.endpoints[name] = endpoint
        self.services[name] = self.module.Service(self.args, endpoint, settings, self.directory)

    def start(self, names=("a", "b")):
        for name in names:
            self.services[name].start()

    def stop(self, names=("a", "b"), kill=False):
        def stop(name):
            service = self.services[name]
            if kill and service.process is not None and service.process.poll() is None:
                service.process.kill()
            service.stop()
        with ThreadPoolExecutor(max_workers=len(names)) as pool:
            list(pool.map(stop, names))

    def manifest(self):
        return json.loads((self.state / "state.json").read_text())

    def objects(self, prefix):
        return [row for row in self.manifest()["objects"].values() if row["path"].startswith(prefix)]

    def events(self, path):
        return [row for row in self.manifest()["events"].values() if row["payload"]["object"]["path"] == path]

    def tool(self, replica, name, arguments, error=False):
        return self.endpoints[replica].tool(self.token, name, arguments, error)

    def upload(self, replica, path, content, attribution=None):
        arguments = {"path": TENANT_PATH + path, "size": len(content), "sha256": self.module.sha(content),
                     "mode": "proxy"}
        if attribution:
            arguments["acting_for"] = attribution
        return self.tool(replica, "create_upload", arguments)

    def put(self, replica, grant, content):
        status, _, body = self.endpoints[replica].request("PUT", grant["url"], self.token, content,
                                                        {"Content-Type": "application/octet-stream"})
        assert status == 200, f"shared upload returned HTTP {status}"
        result = json.loads(body)
        assert result["state"] == "ready" and result["received_bytes"] == len(content)
        return result

    def complete(self, replica, grant):
        return self.tool(replica, "complete_upload", {"id": grant["upload_id"]})

    def write(self, replica, path, content):
        return self.tool(replica, "write_file", {"path": TENANT_PATH + path,
                                                "content": base64.b64encode(content).decode(), "encoding": "base64"})

    def read_backend(self, key, version=None):
        result = self.client.get_object(Bucket=self.bucket, Key=key,
                                       **({"VersionId": version} if version else {}))
        try:
            return result["Body"].read()
        finally:
            result["Body"].close()

    def version_absent(self, key, version):
        try:
            self.read_backend(key, version)
            return False
        except ClientError as error:
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 404
            return True

    def close(self):
        self.storage.release.set()
        self.storage.head_release.set()
        self.storage.get_release.set()
        self.stop(tuple(self.services))
        self.webhook.close()
        self.fixture.close()
        self.storage.stop()


def validate_receipt(receipt, content):
    assert receipt["written_bytes"] == len(content)
    assert receipt["sha256"] == hashlib.sha256(content).hexdigest()


def paging(cluster, report):
    for number in range(5):
        cluster.write("a", f"general/paging/file-{number}.txt", str(number).encode())
    first = cluster.tool("a", "list_dir", {"path": TENANT_PATH + "general/paging", "limit": 2})
    assert first["next_cursor"], "paging fixture did not produce a continuation cursor"
    peer = cluster.endpoints["b"]
    peer.tool(cluster.peer_token, "list_dir", {"path": TENANT_PATH + "general/paging", "limit": 5})
    denied = peer.tool(cluster.peer_token, "list_dir", {
        "path": TENANT_PATH + "general/paging", "limit": 2, "cursor": first["next_cursor"]
    }, error=True)
    assert denied == {"error": "not_found"}, "shared cursor was not bound to its original principal"
    cluster.stop(("b",))
    cluster.start(("b",))
    entries = list(first["entries"])
    cursor = first["next_cursor"]
    while cursor:
        page = cluster.tool("b", "list_dir", {"path": TENANT_PATH + "general/paging", "limit": 2,
                                                "cursor": cursor})
        entries.extend(page["entries"])
        cursor = page["next_cursor"]
    assert len(entries) == 5 and len({json.dumps(item, sort_keys=True) for item in entries}) == 5
    report.append("owner-bound paging cursor issued by A survives B's restart and continues without duplicates or omissions")


def cross_replica(cluster, report):
    peer = cluster.endpoints["b"]
    content = b"ready-stage-survives-a-rolling-restart"
    grant = cluster.upload("a", "general/rolling.bin", content, "rolling-owner")
    cluster.put("b", grant, content)
    cluster.stop(("a",))
    cluster.start(("a",))
    cluster.stop(("b",))
    cluster.start(("b",))
    barrier = threading.Barrier(2, timeout=5)

    def complete(replica):
        barrier.wait()
        return cluster.complete(replica, grant)

    with ThreadPoolExecutor(max_workers=2) as pool:
        receipts = list(pool.map(complete, ("a", "b")))
    for receipt in receipts:
        validate_receipt(receipt, content)
    validate_receipt(cluster.complete("b", grant), content)
    denied = cluster.tool("a", "complete_upload", {
        "id": grant["upload_id"], "acting_for": "rejected-shared-relabel-never-log"
    }, error=True)
    assert denied == {"error": "invalid_request"}, "idempotent receipt lost its immutable attribution"
    denied = peer.tool(cluster.peer_token, "complete_upload", {"id": grant["upload_id"]}, error=True)
    assert denied == {"error": "not_found"}, "another principal could obtain a publication receipt"
    key = "tenants/general/rolling.bin"
    assert cluster.read_backend(key) == content
    versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
    assert len([item for item in versions if item["Key"] == key]) == 1, "duplicate completion published twice"
    assert len(cluster.events(key)) == 1 and grant["upload_id"] in cluster.manifest()["receipts"]
    assert grant["upload_id"] not in cluster.manifest()["reservations"]
    report.append("cross-replica upload survives rolling restart and concurrent completion returns one durable publication")

    downloads = [cluster.tool("a" if number % 2 == 0 else "b", "create_download", {
        "path": TENANT_PATH + "general/rolling.bin", "mode": "proxy"
    }) for number in range(3)]
    for replica in ("a", "b"):
        denied = cluster.tool(replica, "create_download", {"path": TENANT_PATH + "general/rolling.bin",
                                                          "mode": "proxy"}, error=True)
        assert denied == {"error": "limit_exceeded"}, "replicas did not share the principal grant budget"
    for number, download in enumerate(downloads):
        endpoint = cluster.endpoints["b" if number % 2 == 0 else "a"]
        assert endpoint.request("GET", download["url"], cluster.peer_token)[0] == 404
        status, _, body = endpoint.request("GET", download["url"], cluster.token)
        assert status == 200 and body == content
        # A consumed grant can briefly remain claimed while its body cleanup
        # acquires the shared lock. Neither terminal response may replay bytes.
        assert endpoint.request("GET", download["url"], cluster.token)[0] in (404, 409)
    ids = {download["download_id"] for download in downloads}
    eventually(lambda: not ids.intersection(cluster.manifest()["reservations"]),
               "completed download bodies retained shared reservations", timeout=5)
    replacement = cluster.upload("b", "general/no-download-quota-leak.bin", b"x")
    cluster.tool("a", "abort_upload", {"id": replacement["upload_id"]})
    report.append("download redemption and single-use behavior cross replicas under one global principal grant budget")


def quotas(cluster, report):
    for tenant, original, attempted in (("bytes", b"12345678", b"x"), ("objects", b"", b"")):
        cluster.write("a", tenant + "/first.bin", original)
        before = {path.name for path in (cluster.state / "staging").iterdir()}
        denied = cluster.tool("b", "create_upload", {"path": TENANT_PATH + tenant + "/denied.bin",
                              "size": len(attempted), "sha256": cluster.module.sha(attempted), "mode": "proxy"}, error=True)
        assert denied == {"error": "limit_exceeded"}
        denied = cluster.endpoints["a"].tool(cluster.peer_token, "create_upload", {
            "path": TENANT_PATH + tenant + "/peer-denied.bin", "size": len(attempted),
            "sha256": cluster.module.sha(attempted), "mode": "proxy",
        }, error=True)
        assert denied == {"error": "limit_exceeded"}, "changing service principal bypassed a tenant-prefix quota"
        after = {path.name for path in (cluster.state / "staging").iterdir()}
        assert after.issubset(before), "committed quota was checked after creating a stage"
        assert not any(row["path"].endswith(("/denied.bin", "/peer-denied.bin"))
                       for row in cluster.manifest()["reservations"].values())
    report.append("tenant-prefix committed byte and object quotas hold across replicas and principals before stage creation")

    barrier = threading.Barrier(2, timeout=5)

    def reserve(replica):
        barrier.wait()
        response = cluster.endpoints[replica].rpc(cluster.token, "tools/call", {
            "name": "create_upload", "arguments": {"path": TENANT_PATH + f"race/{replica}.bin", "size": 6,
            "sha256": cluster.module.sha(b"123456"), "mode": "proxy", "acting_for": "race-" + replica},
        })
        assert "error" not in response, "concurrent quota test failed outside the tool contract"
        return replica, response["result"]

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(reserve, ("a", "b")))
    success = [(name, value["structuredContent"]) for name, value in results if not value.get("isError", False)]
    failure = [value["structuredContent"] for _, value in results if value.get("isError", False)]
    assert len(success) == 1 and failure == [{"error": "limit_exceeded"}], "concurrent quota admission overcommitted"
    owner, grant = success[0]
    other = "b" if owner == "a" else "a"
    cluster.tool(other, "abort_upload", {"id": grant["upload_id"]})
    grant = cluster.upload(other, "race/replacement.bin", b"123456")
    cluster.put(owner, grant, b"123456")
    cluster.complete(other, grant)
    assert len(cluster.objects("tenants/race/")) == 1
    report.append("concurrent replicas reserve quota atomically, attribution cannot bypass it, and abort releases capacity")


def interrupted_upload(cluster, report):
    content = bytes(range(256)) * 8
    grant = cluster.upload("a", "general/interrupted-upload.bin", content, "interrupted-owner")
    cluster.stop(("a",))
    cluster.start(("a",))
    # The HTTPS fixture buffers requests before proxying. Exercise a real
    # partial body directly at the authenticated backend listener, with its
    # configured Host authority, as the existing disconnect qualification does.
    connection = http.client.HTTPConnection("127.0.0.1", cluster.ports["b"], timeout=5)
    try:
        connection.putrequest("PUT", urllib.parse.urlsplit(grant["url"]).path, skip_host=True)
        connection.putheader("Host", urllib.parse.urlsplit(cluster.fixture.origin).netloc)
        connection.putheader("Authorization", "Bearer " + cluster.token)
        connection.putheader("Content-Type", "application/octet-stream")
        connection.putheader("Content-Length", str(len(content)))
        connection.endheaders()
        connection.send(content[:512])
        stage = cluster.state / "staging" / grant["upload_id"]
        eventually(lambda: stage.exists() and stage.stat().st_size == 512,
                   "receiver did not persist the partial upload before the crash", timeout=5)
        assert cluster.manifest()["grants"][grant["upload_id"]]["data"]["status"] == "uploading"
        cluster.stop(("b",), kill=True)
    finally:
        connection.close()
    cluster.start(("b",))
    cluster.put("a", grant, content)
    validate_receipt(cluster.complete("b", grant), content)
    assert cluster.read_backend("tenants/general/interrupted-upload.bin") == content
    assert grant["upload_id"] not in cluster.manifest()["reservations"]
    report.append("created and partially received uploads survive replica replacement, retry from byte zero and release their reservation")


def unrelated_progress(cluster, label):
    started = time.monotonic()
    assert cluster.endpoints["b"].request("GET", "/health/ready")[0] == 200, \
        "an unrelated transfer made the other replica unready"
    probe = cluster.upload("b", f"general/{label}-progress.bin", b"x")
    cluster.tool("b", "abort_upload", {"id": probe["upload_id"]})
    assert time.monotonic() - started < 4, "unrelated metadata waited for a transfer's global lock"


def slow_upload_isolation(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-slow-upload-") as temporary:
        cluster = Cluster(args, Path(temporary), module, limits={
            "request_timeout_seconds": 30, "max_grants_per_principal": 2,
        })
        connection = None
        try:
            cluster.start()
            content = bytes(range(256)) * 8
            grant = cluster.upload("a", "general/slow-upload.bin", content)
            identifier = grant["upload_id"]
            connection = http.client.HTTPConnection("127.0.0.1", cluster.ports["a"], timeout=15)
            connection.putrequest("PUT", urllib.parse.urlsplit(grant["url"]).path, skip_host=True)
            connection.putheader("Host", urllib.parse.urlsplit(cluster.fixture.origin).netloc)
            connection.putheader("Authorization", "Bearer " + cluster.token)
            connection.putheader("Content-Type", "application/octet-stream")
            connection.putheader("Content-Length", str(len(content)))
            connection.endheaders()
            connection.send(content[:512])
            stage = cluster.state / "staging" / identifier
            eventually(lambda: stage.exists() and stage.stat().st_size == 512,
                       "slow upload never acquired and wrote its stage", timeout=5)
            time.sleep(5.5)
            unrelated_progress(cluster, "slow-upload")
            assert cluster.tool("b", "abort_upload", {"id": identifier}, error=True) == {"error": "conflict"}
            assert cluster.endpoints["b"].request("PUT", grant["url"], cluster.token, content,
                                                 {"Content-Type": "application/octet-stream"})[0] == 409
            probe = cluster.upload("b", "general/slow-upload-second-slot.bin", b"x")
            assert cluster.tool("b", "create_upload", {
                "path": TENANT_PATH + "general/slow-upload-over-budget.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy",
            }, error=True) == {"error": "limit_exceeded"}, "active upload released its quota early"
            cluster.tool("b", "abort_upload", {"id": probe["upload_id"]})
            assert cluster.manifest()["reservations"][identifier]["size_bytes"] == len(content)
            assert stage.read_bytes() == content[:512], "competing operation modified a live stage"
            connection.send(content[512:])
            response = connection.getresponse()
            assert response.status == 200 and json.loads(response.read())["state"] == "ready"
            connection.close()
            connection = None
            validate_receipt(cluster.complete("b", grant), content)
            assert cluster.read_backend("tenants/general/slow-upload.bin") == content
            report.append("a partial upload stalled beyond the five-second lock timeout preserves its stage and quota while another replica stays ready and serves unrelated metadata")
        finally:
            if connection is not None:
                connection.close()
            cluster.close()


def stalled_transfer_reads(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-stalled-transfer-") as temporary:
        cluster = Cluster(args, Path(temporary), module, limits={"request_timeout_seconds": 30})
        try:
            cluster.storage.stop()
            cluster.storage.start(concurrent=True)
            cluster.start()
            content = b"provider-get-must-not-own-the-manifest"
            key = "tenants/general/stalled-get.bin"
            grant = cluster.upload("a", key.removeprefix("tenants/"), content)
            cluster.put("a", grant, content)
            for operation in ("completion", "download"):
                cluster.storage.hold_get_key = key
                cluster.storage.get_started.clear()
                cluster.storage.get_release.clear()
                cluster.storage.get_timed_out.clear()
                with ThreadPoolExecutor(max_workers=1) as pool:
                    if operation == "completion":
                        pending = pool.submit(cluster.complete, "a", grant)
                    else:
                        pending = pool.submit(cluster.tool, "a", "create_download", {
                            "path": TENANT_PATH + key.removeprefix("tenants/"), "mode": "proxy",
                        })
                    try:
                        assert cluster.storage.get_started.wait(timeout=5), \
                            f"{operation} did not reach provider GET fault injection"
                        time.sleep(5.5)
                        unrelated_progress(cluster, operation)
                        assert not pending.done() and not cluster.storage.get_timed_out.is_set(), \
                            "provider wait ended before proving metadata availability"
                        if operation == "completion":
                            assert cluster.manifest()["reservations"][grant["upload_id"]]["phase"] == "publishing"
                        else:
                            assert any(row["kind"] == "download" and row["data"]["status"] == "preparing"
                                       for row in cluster.manifest()["grants"].values())
                    finally:
                        cluster.storage.hold_get_key = None
                        cluster.storage.get_release.set()
                    result = pending.result(timeout=10)
                if operation == "completion":
                    validate_receipt(result, content)
                    assert cluster.read_backend(key) == content
                else:
                    status, _, body = cluster.endpoints["b"].request("GET", result["url"], cluster.token)
                    assert status == 200 and body == content
            report.append("stalled provider reads during publication rehash and download preparation leave unrelated metadata and readiness available, then deliver exact bytes after release")
        finally:
            cluster.close()


def crash_recovery(cluster, report):
    content = b"published-before-lost-provider-response"
    key = "tenants/general/crash-recovery.bin"
    grant = cluster.upload("a", "general/crash-recovery.bin", content, "crash-owner")
    cluster.put("b", grant, content)
    cluster.storage.hold_key = key
    cluster.storage.published.clear()
    cluster.storage.release.clear()
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(cluster.complete, "a", grant)
        assert cluster.storage.published.wait(timeout=15), "provider never reached injected post-publication fault"
        document = cluster.manifest()
        assert document["reservations"][grant["upload_id"]]["phase"] == "publishing"
        assert grant["upload_id"] not in document["receipts"], "fault occurred after the receipt was committed"
        cluster.stop(("a",), kill=True)
        cluster.storage.hold_key = None
        cluster.storage.release.set()
        try:
            pending.result(timeout=10)
        except (AssertionError, OSError, http.client.HTTPException):
            pass
        else:
            raise AssertionError("killed owner unexpectedly returned a successful completion")
    cluster.start(("a",))
    receipt = cluster.complete("b", grant)
    validate_receipt(receipt, content)
    validate_receipt(cluster.complete("a", grant), content)
    assert cluster.read_backend(key) == content
    versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
    assert len([item for item in versions if item["Key"] == key]) == 1
    assert len(cluster.events(key)) == 1
    assert grant["upload_id"] in cluster.manifest()["receipts"]
    assert grant["upload_id"] not in cluster.manifest()["reservations"]
    report.append("SIGKILL after backend publication reconciles one object, receipt and event without releasing uncertain quota")


def denied_transfer_audit(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-denied-audit-") as temporary:
        cluster = Cluster(args, Path(temporary), module)
        try:
            cluster.start()
            content = b"denied-transfer-content-never-log"
            path = TENANT_PATH + "audit-denials/private-object.bin"
            attribution = "owned-denied-transfer"
            grant = cluster.upload("a", "audit-denials/private-object.bin", content, attribution)
            read_only = cluster.fixture.token(
                "platform-service", tenant_id="platform", client_id="platform-gateway",
                scope="infimount:read", exp=int(time.time()) + 1800,
            )
            endpoint = cluster.endpoints["a"]
            status, _, body = endpoint.request("PUT", grant["url"], read_only, content)
            assert status == 403 and json.loads(body) == {"error": "forbidden"}
            status, _, body = endpoint.request("PUT", grant["url"], cluster.peer_token, content)
            assert status == 404 and json.loads(body) == {"error": "not_found"}
            assert cluster.tool("a", "complete_upload", {"id": grant["upload_id"]}, error=True) \
                == {"error": "conflict"}, "completion before PUT changed its error contract"

            stage = cluster.state / "staging" / grant["upload_id"]
            with stage.open("a+b") as held:
                stage.chmod(0o600)
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                status, _, body = endpoint.request("PUT", grant["url"], cluster.token, content)
                assert status == 409 and json.loads(body) == {"error": "conflict"}
            cluster.put("a", grant, content)
            with stage.open("r+b") as held:
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                assert cluster.tool("a", "complete_upload", {"id": grant["upload_id"]}, error=True) \
                    == {"error": "conflict"}, "busy completion did not return its bounded conflict"

            # MCP rejects missing create scope before transfer lookup. Its
            # outer audit must not inherit a grant's attribution at that point.
            assert endpoint.tool(read_only, "complete_upload", {"id": grant["upload_id"]}, error=True) \
                == {"error": "forbidden"}
            assert endpoint.tool(cluster.peer_token, "complete_upload", {"id": grant["upload_id"]}, error=True) \
                == {"error": "not_found"}
            validate_receipt(cluster.complete("a", grant), content)
            cluster.stop()

            logs = "\n".join(service.log.read_text() for service in cluster.services.values())
            audit = [json.loads(row["fields"]["event"]) for line in logs.splitlines() if line.strip()
                     if (row := json.loads(line)).get("target") == "infimount_hosted::audit"]
            path_hash = module.sha(path.encode())
            for operation, errors in (("artifact_upload", ["forbidden", "conflict"]),
                                      ("artifact_commit", ["conflict", "conflict"])):
                rows = [row for row in audit if row["operation"] == operation]
                assert len(rows) == len(errors) + 1, \
                    "an owned transfer attempt missed its audit or emitted duplicate events while waiting"
                assert [row["error_code"] for row in rows] == errors + [None], \
                    "denied transfer audit replaced the actual error with a cancellation fallback"
                for row in rows:
                    assert row["issuer"] == cluster.config["auth"]["issuer"]
                    assert row["subject"] == "platform-service" and row["tenant"] == "platform"
                    assert row["client_id"] == "platform-gateway" and row["acting_for"] == attribution
                    assert row["path_sha256"] == path_hash
                    expected = ("allowed", len(content)) if row["error_code"] is None else ("denied", 0)
                    assert (row["decision"], row["bytes"]) == expected
            unowned = [row for row in audit if row["operation"] == "complete_upload"
                       and row["error_code"] in ("forbidden", "not_found")]
            assert len(unowned) == 2
            assert all(row["acting_for"] is None and row["path_sha256"] is None
                       and row["decision"] == "denied" and row["bytes"] == 0 for row in unowned), \
                "a scope or ownership denial inherited private transfer metadata"
            for secret in (cluster.token, cluster.peer_token, read_only, cluster.webhook.secret,
                           module.S3_SECRET, grant["upload_id"], path, content.decode()):
                assert secret not in logs, "denied transfer audit disclosed private request data"
            report.append("owned denied uploads and completions emit exactly one correctly classified, attributed audit event, while scope and ownership denials disclose no transfer metadata")
        finally:
            cluster.close()


def audit_policy_restart(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-audit-policy-") as temporary:
        cluster = Cluster(args, Path(temporary), module, limits={"max_grants_per_principal": 8})
        try:
            cluster.start()
            content = b"stored-audit-attribution-is-not-authority"
            ready = cluster.upload("a", "audit/ready.bin", content, "audit-ready")
            cluster.put("b", ready, content)
            aborting = cluster.upload("b", "audit/abort.bin", b"abort", "audit-abort")
            cluster.put("a", aborting, b"abort")
            inherited_abort = cluster.upload("a", "audit/abort-inherited.bin", b"abort", "audit-abort-inherited")
            cluster.write("a", "audit/download.bin", content)
            download = cluster.tool("b", "create_download", {
                "path": TENANT_PATH + "audit/download.bin", "mode": "proxy", "acting_for": "audit-download",
            })
            recovering = cluster.upload("a", "audit/recovery.bin", content, "audit-recovery")
            cluster.put("b", recovering, content)
            fingerprint = cluster.manifest()["fingerprint"]
            cluster.stop(("b",))
            cluster.storage.hold_key = "tenants/audit/recovery.bin"
            with ThreadPoolExecutor(max_workers=1) as pool:
                pending = pool.submit(cluster.complete, "a", recovering)
                try:
                    assert cluster.storage.published.wait(timeout=10), "audit recovery fixture never published"
                    assert cluster.manifest()["reservations"][recovering["upload_id"]]["phase"] == "publishing"
                    cluster.stop(("a",), kill=True)
                finally:
                    cluster.storage.hold_key = None
                    cluster.storage.release.set()
                try:
                    pending.result(timeout=10)
                except (AssertionError, OSError, http.client.HTTPException):
                    pass
                else:
                    raise AssertionError("killed attributed publisher unexpectedly completed")
            cluster.config["audit"]["acting_for_clients"] = []
            for service in cluster.services.values():
                service.config["audit"]["acting_for_clients"] = []
            cluster.start()
            assert cluster.manifest()["fingerprint"] == fingerprint, "audit-only change altered stored authority"
            validate_receipt(cluster.tool("b", "complete_upload", {
                "id": ready["upload_id"], "acting_for": "audit-ready",
            }), content)
            validate_receipt(cluster.complete("b", ready), content)
            rejected = "new-attribution-after-removal"
            read_only = cluster.fixture.token(
                "platform-service", tenant_id="platform", client_id="platform-gateway",
                scope="infimount:read", exp=int(time.time()) + 1800,
            )
            for operation, grant, attribution in (
                ("complete_upload", ready, "audit-ready"),
                ("abort_upload", aborting, "audit-abort"),
            ):
                arguments = {"id": grant["upload_id"], "acting_for": attribution}
                assert cluster.endpoints["b"].tool(cluster.peer_token, operation, arguments, error=True) \
                    == {"error": "not_found"}, "repeated attribution bypassed grant ownership"
                assert cluster.endpoints["a"].tool(read_only, operation, arguments, error=True) \
                    == {"error": "forbidden"}, "repeated attribution bypassed current scopes"
                assert cluster.tool("a", operation, {**arguments, "acting_for": rejected}, error=True) \
                    == {"error": "invalid_request"}, "allowlist removal allowed relabeling an owned grant"
                assert cluster.tool("a", operation, {**arguments, "acting_for": None}, error=True) \
                    == {"error": "invalid_request"}, "lifecycle attribution skipped syntax validation"
            assert cluster.tool("a", "abort_upload", {
                "id": aborting["upload_id"], "acting_for": "audit-abort",
            })["state"] == "aborted"
            assert cluster.tool("b", "abort_upload", {"id": inherited_abort["upload_id"]})["state"] == "aborted"
            unattributed = cluster.upload("a", "audit/unattributed.bin", b"none")
            for operation in ("complete_upload", "abort_upload"):
                assert cluster.tool("b", operation, {
                    "id": unattributed["upload_id"], "acting_for": rejected,
                }, error=True) == {"error": "invalid_request"}, "lifecycle call added attribution to an unlabelled grant"
            assert cluster.tool("a", "abort_upload", {"id": unattributed["upload_id"]})["state"] == "aborted"
            status, _, body = cluster.endpoints["a"].request("GET", download["url"], cluster.token)
            assert status == 200 and body == content
            eventually(lambda: recovering["upload_id"] in cluster.manifest()["receipts"],
                       "audit allowlist change blocked an accepted publication's background recovery", timeout=10)
            validate_receipt(cluster.tool("a", "complete_upload", {
                "id": recovering["upload_id"], "acting_for": "audit-recovery",
            }), content)
            assert cluster.read_backend("tenants/audit/recovery.bin") == content
            assert cluster.read_backend("tenants/audit/ready.bin") == content
            assert cluster.tool("b", "stat_path", {
                "path": TENANT_PATH + "audit/ready.bin", "acting_for": rejected,
            }, error=True) == {"error": "forbidden"}
            assert cluster.tool("b", "create_upload", {
                "path": TENANT_PATH + "audit/new-assertion.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy", "acting_for": rejected,
            }, error=True) == {"error": "forbidden"}, "a lifecycle repeat exception admitted a new assertion"
            cluster.stop()
            logs = "\n".join(service.log.read_text() for service in cluster.services.values())
            audit = [json.loads(row["fields"]["event"]) for line in logs.splitlines() if line.strip()
                     if (row := json.loads(line)).get("target") == "infimount_hosted::audit"]
            for operation, attribution in (("artifact_commit", "audit-ready"), ("artifact_abort", "audit-abort"),
                                           ("artifact_abort", "audit-abort-inherited"),
                                           ("artifact_download", "audit-download"), ("artifact_recovery", "audit-recovery")):
                assert any(row["operation"] == operation and row["acting_for"] == attribution
                           and row["decision"] == "allowed" for row in audit), \
                    f"stored attribution was lost from {operation} after policy change"
            denied_lifecycle = [row for row in audit if row["operation"] in ("complete_upload", "abort_upload")
                                and row["error_code"] in ("forbidden", "not_found")]
            assert len(denied_lifecycle) == 4
            assert all(row["acting_for"] is None and row["path_sha256"] is None
                       for row in denied_lifecycle), "an unowned or out-of-scope repeat disclosed stored attribution"
            for secret in (cluster.token, cluster.peer_token, read_only, cluster.webhook.secret, module.S3_SECRET, rejected):
                assert secret not in logs, "audit policy regression fixture leaked rejected input or a credential"
            report.append("removing the audit allowlist across restart preserves inherited or exactly repeated lifecycle attribution, download and accepted-intent recovery, while rejecting new assertions, relabeling, wrong owners and missing scopes")
        finally:
            cluster.close()


def retention(cluster, report):
    path = "retention/runs/run-1/output.bin"
    key = "tenants/" + path
    cluster.storage.block_delete_prefix = "/tenants/retention/"
    cluster.write("a", path, b"12345")
    obj = cluster.objects(key)[0]
    assert obj["version"] and obj["expires_at"], "retention object omitted its exact version or deadline"
    version = obj["version"]
    assert cluster.read_backend(key, version) == b"12345"
    eventually(lambda: time.time() >= obj["expires_at"], "retention deadline did not arrive", timeout=8)
    for replica in ("a", "b"):
        denied = cluster.tool(replica, "stat_path", {"path": TENANT_PATH + path}, error=True)
        assert denied == {"error": "not_found"}, "expired object remained logically readable"
    page = cluster.tool("b", "list_dir", {"path": TENANT_PATH + "retention/runs/run-1"})
    assert not page["entries"], "expired object remained in logical listing"
    assert cluster.read_backend(key, version) == b"12345", "outage fixture failed to preserve physical bytes"
    denied = cluster.tool("b", "create_upload", {"path": TENANT_PATH + "retention/runs/run-2/next.bin",
                          "size": 5, "sha256": cluster.module.sha(b"67890"), "mode": "proxy"}, error=True)
    assert denied == {"error": "limit_exceeded"}, "unconfirmed deletion released committed quota"
    cluster.storage.block_delete_prefix = None
    eventually(lambda: cluster.version_absent(key, version), "retention did not delete the exact object version", timeout=20)
    eventually(lambda: not cluster.objects(key), "retention deletion did not release committed accounting", timeout=10)
    cluster.write("a", "retention/runs/run-2/next.bin", b"67890")
    report.append("retention denies expired reads before physical cleanup, preserves quota during outage and deletes the exact S3 version")


def events(cluster, report):
    retry_path = "tenants/events/retry.bin"
    cluster.webhook.failures[retry_path] = 1
    cluster.write("a", "events/retry.bin", b"retry")
    first = eventually(lambda: cluster.webhook.for_path(retry_path), "webhook first attempt did not arrive")
    event_id = first[0]["payload"]["event_id"]
    eventually(lambda: (rows := cluster.events(retry_path)) and rows[0]["attempts"] >= 1
               and rows[0]["lease_id"] is None, "failed webhook attempt was not durably recorded")
    cluster.stop(kill=True)
    cluster.start()
    delivered = eventually(lambda: (rows := cluster.events(retry_path)) and rows[0]["delivered_at"] is not None,
                            "webhook retry did not survive process replacement")
    assert delivered
    rows = cluster.webhook.for_path(retry_path)
    assert len(rows) == 2 and [row["status"] for row in rows] == [500, 204]
    assert {row["payload"]["event_id"] for row in rows} == {event_id}
    assert all(row["idempotency_key"] == event_id for row in rows)
    report.append("webhook retry after HTTP 500 and replica replacement retains one durable event ID")

    exhausted_path = "tenants/events/exhausted.bin"
    cluster.webhook.failures[exhausted_path] = -1
    cluster.write("b", "events/exhausted.bin", b"exhausted")
    eventually(lambda: (rows := cluster.events(exhausted_path)) and rows[0]["failed_at"] is not None,
               "webhook retry budget did not become terminal", timeout=15)
    rows = cluster.webhook.for_path(exhausted_path)
    assert len(rows) == 3 and all(row["status"] == 500 for row in rows)
    assert len({row["payload"]["event_id"] for row in rows}) == 1
    cluster.stop(kill=True)
    cluster.start()
    time.sleep(3)
    assert len(cluster.webhook.for_path(exhausted_path)) == 3, "restart reset the webhook retry budget"
    assert cluster.events(exhausted_path)[0]["attempts"] == 3
    assert not cluster.webhook.errors
    for row in cluster.webhook.records:
        payload = row["payload"]
        assert set(payload) == {"schema_version", "event_id", "event_type", "published_at", "object"}
        assert payload["schema_version"] == 1 and payload["event_type"] == "artifact.published"
        assert set(payload["object"]) == {"storage_id", "path", "size_bytes", "sha256"}
    report.append("webhook attempts are bounded across restart, exhausted events remain durable and payloads contain no URLs or credentials")


def expected_startup_failure(cluster, name):
    try:
        cluster.start((name,))
    except AssertionError:
        eventually(lambda: cluster.services[name].process.poll() is not None,
                   "invalid state/configuration left a running service", timeout=5)
    else:
        raise AssertionError("invalid state/configuration started a serving replica")
    finally:
        cluster.stop((name,))


def fail_closed(cluster, report):
    modified = copy.deepcopy(cluster.config)
    modified["state"]["quotas"][0]["max_bytes"] += 1
    original = cluster.manifest()["fingerprint"]
    cluster.add_replica("c", modified)
    expected_startup_failure(cluster, "c")
    assert cluster.manifest()["fingerprint"] == original
    cluster.tool("a", "stat_path", {"path": TENANT_PATH + "general/rolling.bin"})
    report.append("a rolling replica with different quota configuration fails closed without replacing shared policy")

    cluster.stop()
    manifest = cluster.state / "state.json"
    manifest.write_text("{corrupt-state")
    expected_startup_failure(cluster, "a")
    assert manifest.read_text() == "{corrupt-state", "corrupt manifest was silently reset"
    assert cluster.read_backend("tenants/general/rolling.bin") == b"ready-stage-survives-a-rolling-restart"
    report.append("corrupt durable state prevents startup without resetting usage or deleting published data")


def bootstrap(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-bootstrap-") as temporary:
        cluster = Cluster(args, Path(temporary), module)
        try:
            cluster.client.put_object(Bucket=cluster.bucket, Key="tenants/unmanaged/existing.bin", Body=b"existing")
            expected_startup_failure(cluster, "a")
            assert cluster.read_backend("tenants/unmanaged/existing.bin") == b"existing"
            report.append("fresh shared accounting rejects a pre-existing namespace instead of assuming zero committed usage")
        finally:
            cluster.close()


def killed_download(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-stream-") as temporary:
        cluster = Cluster(args, Path(temporary), module, limits={
            "transfer_bytes": 8 * 1024 * 1024,
            "principal_staging_bytes": 32 * 1024 * 1024,
            "staging_bytes": 32 * 1024 * 1024,
            "max_grants_per_principal": 1,
        })
        connection = None
        try:
            cluster.start()
            content = bytes(range(256)) * (8 * 1024 * 4)
            upload = cluster.upload("a", "general/stream-crash.bin", content)
            cluster.put("b", upload, content)
            validate_receipt(cluster.complete("a", upload), content)
            download = cluster.tool("a", "create_download", {
                "path": TENANT_PATH + "general/stream-crash.bin", "mode": "proxy"
            })
            connection = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            connection.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024)
            connection.settimeout(5)
            connection.connect(("127.0.0.1", cluster.ports["b"]))
            path = urllib.parse.urlsplit(download["url"]).path
            authority = urllib.parse.urlsplit(cluster.fixture.origin).netloc
            connection.sendall((f"GET {path} HTTP/1.1\r\nHost: {authority}\r\n"
                                f"Authorization: Bearer {cluster.token}\r\nConnection: close\r\n\r\n").encode())

            def claimed():
                row = cluster.manifest()["grants"].get(download["download_id"])
                return row and row["data"]["status"] == "claimed"

            eventually(claimed, "stream did not reach its durable claimed state", timeout=5)
            stage = cluster.state / "staging" / download["download_id"]
            with stage.open("rb") as active:
                try:
                    fcntl.flock(active, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise AssertionError("fixture did not hold an active download body before SIGKILL")
            denied = cluster.tool("a", "create_upload", {
                "path": TENANT_PATH + "general/stream-budget-probe.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy"
            }, error=True)
            assert denied == {"error": "limit_exceeded"}, "active stream released its shared reservation early"
            deadline = time.monotonic() + 8
            cluster.stop(("b",), kill=True)
            connection.close()
            connection = None
            cluster.start(("b",))

            def reserve_after_crash():
                response = cluster.endpoints["a"].rpc(cluster.token, "tools/call", {
                    "name": "create_upload", "arguments": {
                        "path": TENANT_PATH + "general/stream-budget-recovered.bin", "size": 1,
                        "sha256": module.sha(b"x"), "mode": "proxy",
                    },
                })
                assert "error" not in response
                result = response["result"]
                if result.get("isError", False):
                    assert result["structuredContent"] == {"error": "limit_exceeded"}
                    return None
                return result["structuredContent"]

            replacement = eventually(reserve_after_crash, "killed streaming replica leaked its shared quota",
                                     timeout=max(0, deadline - time.monotonic()))
            assert time.time() < download["expires_at_unix_seconds"], "TTL expiry masked stream-crash recovery"
            cluster.tool("b", "abort_upload", {"id": replacement["upload_id"]})
            assert download["download_id"] not in cluster.manifest()["reservations"]
            assert not stage.exists()
            report.append("a live blocked download retains quota, while SIGKILL releases its abandoned claim promptly before TTL")
        finally:
            if connection:
                connection.close()
            cluster.close()


def maintenance_isolation(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-maintenance-") as temporary:
        cluster = Cluster(args, Path(temporary), module)
        try:
            cluster.start()
            content = b"intent"
            conflict = cluster.upload("a", "race/conflict.bin", content)
            cluster.put("b", conflict, content)
            cluster.client.put_object(Bucket=cluster.bucket, Key="tenants/race/conflict.bin", Body=b"sentinel")
            denied = cluster.tool("a", "complete_upload", {"id": conflict["upload_id"]}, error=True)
            assert denied == {"error": "conflict"}
            abandoned = cluster.tool("a", "create_upload", {
                "path": TENANT_PATH + "general/expired-behind-conflict.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy", "ttl_seconds": 2,
            })
            cluster.put("b", abandoned, b"x")
            cluster.write("a", "retention/runs/isolation/artifact.bin", b"abc")
            retained = cluster.objects("tenants/retention/runs/isolation/")[0]

            def unrelated_cleanup_finished():
                return (abandoned["upload_id"] not in cluster.manifest()["reservations"]
                        and not (cluster.state / "staging" / abandoned["upload_id"]).exists()
                        and not cluster.objects("tenants/retention/runs/isolation/")
                        and cluster.version_absent(retained["path"], retained["version"]))

            eventually(unrelated_cleanup_finished,
                       "publication conflict blocked unrelated local cleanup or exact-version retention", timeout=10)
            state = cluster.manifest()
            pending = state["reservations"][conflict["upload_id"]]
            assert pending["phase"] == "publishing" and pending["size_bytes"] == len(content)
            assert pending["sha256"] == module.sha(content)
            assert conflict["upload_id"] not in state["receipts"]
            assert (cluster.state / "staging" / conflict["upload_id"]).exists()
            assert cluster.read_backend("tenants/race/conflict.bin") == b"sentinel"
            assert not cluster.events("tenants/race/conflict.bin")
            denied = cluster.tool("b", "create_upload", {
                "path": TENANT_PATH + "race/quota-probe.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy",
            }, error=True)
            assert denied == {"error": "limit_exceeded"}, "uncertain publication released its quota"
            eventually(lambda: cluster.endpoints["a"].request("GET", "/health/ready")[0] == 503,
                       "unresolved maintenance failure was hidden from readiness", timeout=5)
            # Leave UUID-shaped invalid entries in the stage directory. Their
            # errors must not stop independent publication or retention work.
            cluster.write("a", "retention/runs/stray-stage/artifact.bin", b"def")
            stray_retained = cluster.objects("tenants/retention/runs/stray-stage/")[0]
            bad_directory = cluster.state / "staging" / str(uuid.uuid4())
            bad_directory.mkdir(mode=0o700)
            sentinel = cluster.directory / "stage-symlink-sentinel"
            sentinel.write_bytes(b"do-not-touch")
            bad_symlink = cluster.state / "staging" / str(uuid.uuid4())
            bad_symlink.symlink_to(sentinel)
            # The normal configuration uses proxy delivery. This is an expired
            # zero-byte retention probe in the production private-key format.
            assert cluster.config.get("delivery", {}).get("mode", "proxy") == "proxy"
            probe_key = f".infimount-hosted-staging/{1:020d}/{uuid.uuid4()}"
            probe_version = cluster.client.put_object(Bucket=cluster.bucket, Key=probe_key, Body=b"")["VersionId"]
            conflict_key = "tenants/race/conflict.bin"
            conflict_version = cluster.client.head_object(Bucket=cluster.bucket, Key=conflict_key)["VersionId"]
            cluster.client.delete_object(Bucket=cluster.bucket, Key=conflict_key, VersionId=conflict_version)

            def isolated_work_finished():
                return (conflict["upload_id"] in cluster.manifest()["receipts"]
                        and not cluster.objects("tenants/retention/runs/stray-stage/")
                        and cluster.version_absent(stray_retained["path"], stray_retained["version"])
                        and cluster.version_absent(probe_key, probe_version))

            eventually(isolated_work_finished,
                       "stray stage entry blocked publication recovery, retention or proxy-mode probe cleanup", timeout=15)
            assert cluster.read_backend(conflict_key) == content
            assert bad_directory.is_dir() and bad_symlink.is_symlink()
            assert sentinel.read_bytes() == b"do-not-touch", "cleanup followed an invalid stage symlink"
            assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 503, \
                "invalid stage entries stopped surfacing a maintenance failure"
            report.append("conflicts and stray staging directories or symlinks do not stop independent publication recovery, exact-version retention or expired retention-probe cleanup with proxy delivery")
        finally:
            cluster.close()


def stalled_maintenance(args, module, report):
    with tempfile.TemporaryDirectory(prefix="infimount-shared-stalled-maintenance-") as temporary:
        cluster = Cluster(args, Path(temporary), module, limits={"request_timeout_seconds": 9})
        try:
            def available_tool(replica, name, arguments, error=False):
                def attempt():
                    response = cluster.endpoints[replica].rpc(cluster.token, "tools/call", {
                        "name": name, "arguments": arguments,
                    })
                    assert "error" not in response, "quota probe failed outside the tool contract"
                    result = response["result"]
                    value = result["structuredContent"]
                    if result.get("isError", False) and value == {"error": "unavailable"}:
                        return None
                    assert result.get("isError", False) == error, \
                        "quota probe returned an unexpected result after retention cleanup"
                    return value

                # Maintenance and HTTP requests share one bounded POSIX lock.
                # A contending request may legitimately return unavailable.
                return eventually(attempt, "quota probe remained unavailable under stalled maintenance", timeout=12)

            cluster.storage.stop()
            cluster.storage.start(concurrent=True)
            # Keep the retained object charged until a recovery HEAD is
            # observably stalled, even if setup crosses its expiry deadline.
            cluster.storage.block_delete_prefix = "/tenants/retention/"
            cluster.start()
            retained_key = "tenants/retention/runs/stalled-maintenance/artifact.bin"
            cluster.write("a", retained_key.removeprefix("tenants/"), b"12345")
            retained = cluster.objects(retained_key)[0]
            assert retained["version"] and retained["expires_at"]
            replacement = {"path": TENANT_PATH + "retention/runs/after-stall/next.bin", "size": 5,
                           "sha256": module.sha(b"67890"), "mode": "proxy"}
            assert cluster.tool("b", "create_upload", replacement, error=True) == {"error": "limit_exceeded"}

            content = b"intent"
            conflict_key = "tenants/race/stalled-recovery.bin"
            conflict = cluster.upload("a", conflict_key.removeprefix("tenants/"), content)
            cluster.put("b", conflict, content)
            # One maintenance worker must both survive the stalled recovery and
            # clean up unrelated retention. Its readiness is process-local.
            # Stop the setup peer before introducing the publication conflict.
            cluster.stop(("b",))
            cluster.client.put_object(Bucket=cluster.bucket, Key=conflict_key, Body=b"sentinel")
            assert cluster.tool("a", "complete_upload", {"id": conflict["upload_id"]},
                                error=True) == {"error": "conflict"}
            cluster.storage.hold_head_key = conflict_key
            assert cluster.storage.head_started.wait(timeout=5), "maintenance never issued the stalled reconciliation HEAD"
            cluster.storage.block_delete_prefix = None

            def unrelated_retention_finished():
                return (not cluster.objects(retained_key)
                        and cluster.version_absent(retained_key, retained["version"]))

            eventually(unrelated_retention_finished,
                       "stalled reconciliation starved unrelated exact-version retention and committed quota release",
                       timeout=12)
            assert not cluster.storage.head_release.is_set() and not cluster.storage.head_timed_out.is_set(), \
                "fixture released its stalled provider response before maintenance made progress"
            state = cluster.manifest()
            pending = state["reservations"][conflict["upload_id"]]
            assert pending["phase"] == "publishing" and pending["size_bytes"] == len(content)
            assert pending["sha256"] == module.sha(content)
            assert conflict["upload_id"] not in state["receipts"]
            assert (cluster.state / "staging" / conflict["upload_id"]).exists()
            assert cluster.read_backend(conflict_key) == b"sentinel"
            assert not cluster.events(conflict_key)
            # A second held HEAD from the sole worker proves its previous
            # maintenance turn timed out and recorded an unhealthy result.
            # Observe that boundary before consulting the readiness cache.
            assert cluster.storage.head_repeated.wait(timeout=5), \
                "maintenance did not retry after its stalled reconciliation deadline"
            eventually(lambda: cluster.endpoints["a"].request("GET", "/health/ready")[0] == 503,
                       "timed-out maintenance did not make readiness unhealthy", timeout=5)
            assert not cluster.storage.head_timed_out.is_set(), "fixture timeout masked maintenance isolation"

            # The decisive cleanup/charging assertions above run while the
            # provider is still stalled. Healthy request availability is not
            # promised during an unhealthy, serialized maintenance workload.
            # Release only the artificial latency before probing usable quota.
            # The conflicting destination remains unchanged and unresolved.
            cluster.storage.hold_head_key = None
            cluster.storage.head_release.set()
            recovered = available_tool("a", "create_upload", replacement)
            assert recovered["upload_id"] in cluster.manifest()["reservations"], \
                "unrelated retained prefix did not regain usable quota"
            available_tool("a", "abort_upload", {"id": recovered["upload_id"]})
            denied = available_tool("a", "create_upload", {
                "path": TENANT_PATH + "race/stalled-quota-probe.bin", "size": 1,
                "sha256": module.sha(b"x"), "mode": "proxy",
            }, error=True)
            assert denied == {"error": "limit_exceeded"}, "timed-out publication released uncertain quota"
            eventually(lambda: cluster.endpoints["a"].request("GET", "/health/ready")[0] == 503,
                       "unresolved publication conflict became healthy after provider latency cleared", timeout=5)
            assert conflict["upload_id"] in cluster.manifest()["reservations"]
            report.append("one maintenance worker's stalled reconciliation permits unrelated exact-version retention and quota release, preserves uncertain charging and unhealthy readiness, and recovered quota is reusable after provider latency clears")
        finally:
            cluster.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    args.image = None
    module = helpers()
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    report = []
    with tempfile.TemporaryDirectory(prefix="infimount-shared-") as temporary:
        cluster = Cluster(args, Path(temporary), module)
        try:
            cluster.start()
            for scenario in (paging, cross_replica, quotas, interrupted_upload, crash_recovery, retention, events, fail_closed):
                before = len(report)
                scenario(cluster, report)
                for line in report[before:]:
                    print("PASS " + line, flush=True)
            logs = "\n".join(service.log.read_text() for service in cluster.services.values() if service.log.exists())
            for secret in [cluster.token, cluster.peer_token, cluster.webhook.secret, module.S3_SECRET,
                           "rejected-shared-relabel-never-log"]:
                assert secret not in logs, "shared-process fixture secret escaped into logs"
        except BaseException:
            for service in cluster.services.values():
                if service.log.exists():
                    log = service.log.read_text(errors="replace")
                    for secret in [cluster.token, cluster.peer_token, cluster.webhook.secret, module.S3_SECRET]:
                        log = log.replace(secret, "[redacted]")
                    log = re.sub(r"eyJ[A-Za-z0-9_.-]+", "[redacted JWT]", log)
                    print(log[-5000:])
            raise
        finally:
            cluster.close()
    bootstrap(args, module, report)
    print("PASS " + report[-1], flush=True)
    killed_download(args, module, report)
    print("PASS " + report[-1], flush=True)
    maintenance_isolation(args, module, report)
    print("PASS " + report[-1], flush=True)
    stalled_maintenance(args, module, report)
    print("PASS " + report[-1], flush=True)
    for scenario in (slow_upload_isolation, stalled_transfer_reads, denied_transfer_audit, audit_policy_restart):
        scenario(args, module, report)
        print("PASS " + report[-1], flush=True)
    evidence = {"target": "two production-binary processes", "passed": report,
                "fixture_scope": "shared POSIX filesystem, localhost private-CA HTTPS gateway and webhook, versioned Moto S3; no presigned signature or distributed filesystem qualification"}
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"Shared process acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
