#!/usr/bin/env python3
"""Qualify portable workspaces with two production processes and real PostgreSQL.

Replicas have independent disposable runtime roots. The default suite exercises
both a shared local managed-file root and versioned Moto S3. It proves protocol
ordering, cross-process races and crash recovery, not a real NFS server's crash
durability or an S3 vendor's conditional-write implementation. Those deployment
properties require their own provider qualification. No mocked SQL or skip path
is used. The PostgreSQL role must be able to create disposable databases.
"""
from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import copy
import http.client
import importlib.util
import json
import logging
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "hosted_workspace_fixtures", ROOT / "scripts/qualify-hosted-workspace.py"
)
WORKSPACE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(WORKSPACE)
SHARED, PROCESS, SQLITE = WORKSPACE.SHARED, WORKSPACE.PROCESS, WORKSPACE.SQLITE
DEFAULT_TOKEN = WORKSPACE.DEFAULT_TOKEN


def record(report, backend, message):
    value = f"{backend}: {message}"
    report.append(value)
    print("PASS " + value, flush=True)


class Cluster(WORKSPACE.Cluster):
    def __init__(self, args, directory, admin_url, backend):
        super().__init__(args, directory, admin_url=admin_url)
        self.backend = backend
        self.external_content = backend == "file" and args.content_root is not None
        self.provider_root = (
            args.content_root.resolve() / ("infimount-replicated-" + uuid.uuid4().hex)
            if self.external_content else directory / "shared-content"
        )
        self.provider_root.mkdir(mode=0o700)
        self.config["replication"] = {"deployment_id": str(uuid.uuid4())}
        self.config["events"] = {"mode": "disabled"}
        self.config["delivery"] = {"mode": "proxy"}
        self.config["state"]["quotas"] = []
        self.config["state"]["retention"] = []
        self.config["limits"].update(grant_ttl_seconds=120, request_timeout_seconds=15)
        for delegate in self.config["workspace"]["delegates"]:
            delegate.update(library_read=True, library_write=True)
        if backend == "file":
            storage = self.config["storages"][0]
            storage["record"].update(backend="local", config={"root": str(self.provider_root)})
            storage["credentials"] = {}
            storage["dedicated_local"] = True
        else:
            # A paused provider response must leave other provider requests
            # runnable. The fixture serializes actual Moto mutations so its
            # conditional-create primitive stays atomic.
            self.storage.stop()
            self.storage.start(concurrent=True)
        self.runtime_roots = {}
        self.endpoints = {name: service.fixture for name, service in self.services.items()}
        for name, service in self.services.items():
            runtime = directory / ("runtime-" + name)
            runtime.mkdir(mode=0o700)
            self.runtime_roots[name] = runtime
            listener = service.config["listen"]
            service.config = copy.deepcopy(self.config)
            service.config["listen"] = listener
            service.config["state"]["root"] = str(runtime)
        self.config["state"]["root"] = str(self.runtime_roots["a"])
        self.state = self.runtime_roots["a"]

    def start(self, names=("a", "b")):
        return SHARED.Cluster.start(self, names)

    def stop(self, names=("a", "b"), kill=False):
        return SHARED.Cluster.stop(self, names, kill)

    def close(self):
        try:
            super().close()
        finally:
            if self.external_content:
                shutil.rmtree(self.provider_root)

    def initialize(self, *, success=True):
        path = self.directory / "initialize.json"
        settings = copy.deepcopy(self.config)
        settings["listen"] = self.services["a"].config["listen"]
        path.write_text(json.dumps(settings))
        path.chmod(0o600)
        environment = os.environ.copy()
        environment.update(
            SSL_CERT_FILE=str(self.fixture.ca),
            AWS_EC2_METADATA_DISABLED="true",
            INFIMOUNT_QUALIFY_ACCESS_KEY="synthetic-access-key",
            INFIMOUNT_QUALIFY_SECRET_KEY=PROCESS.S3_SECRET,
        )
        result = subprocess.run(
            [str(Path(self.args.binary).resolve()), "init-state", "--config", str(path)],
            capture_output=True, text=True, env=environment, timeout=60,
        )
        output = result.stdout + result.stderr
        for secret in SQLITE.secrets(self):
            assert secret not in output, "initialization exposed a fixture credential"
        assert (result.returncode == 0) == success, \
            "explicit initialization returned an unexpected status: " + result.stderr[-1200:]

    def raw(self, payload, *, token=DEFAULT_TOKEN, replica="a"):
        if token is DEFAULT_TOKEN:
            token = self.token
        status, _, body = self.endpoints[replica].request(
            "POST", "/workspace", token, PROCESS.compact(payload),
            {"Content-Type": "application/json"},
        )
        try:
            response = json.loads(body)
        except ValueError as error:
            raise AssertionError(f"workspace returned non-JSON HTTP {status}") from error
        assert isinstance(response, dict)
        return status, response

    def call(self, scope, operation, *, replica="a", token=DEFAULT_TOKEN,
             expected=200, error=None, **fields):
        status, response = self.raw(
            {"operation": operation, "scope": scope, **fields}, token=token, replica=replica,
        )
        statuses = {expected} if isinstance(expected, int) else set(expected)
        assert status in statuses, f"{operation}: expected {sorted(statuses)}, got {status}: {response}"
        if error is not None:
            codes = {error} if isinstance(error, str) else set(error)
            assert response.get("error") in codes, f"{operation}: unexpected error {response}"
        return response

    def put_workspace(self, grant, content, *, replica="a", token=DEFAULT_TOKEN, expected=200):
        if token is DEFAULT_TOKEN:
            token = self.token
        status, _, body = self.endpoints[replica].request(
            "PUT", grant["url"], token, content, {"Content-Type": "application/octet-stream"},
        )
        statuses = {expected} if isinstance(expected, int) else set(expected)
        assert status in statuses, f"workspace PUT returned HTTP {status}: {body!r}"
        response = json.loads(body)
        if status == 200:
            assert response["state"] == "ready" and response["received_bytes"] == len(content)
        return response

    def read_workspace(self, scope, path, revision=None, *, replica="a", token=DEFAULT_TOKEN):
        data = bytearray()
        while True:
            response = self.call(
                scope, "read", replica=replica, path=path,
                offset=len(data), length=257, revision=revision, token=token,
            )
            revision = revision or response["revision"]
            assert response["revision"] == revision
            part = base64.b64decode(response["content"], validate=True)
            data.extend(part)
            if response["next_offset"] is None:
                assert len(data) == response["size_bytes"]
                assert WORKSPACE.digest(data) == response["sha256"]
                return bytes(data)
            assert part and response["next_offset"] == len(data)

    def provider_bytes(self, key):
        if self.backend == "file":
            return (self.provider_root / key).read_bytes()
        return self.read_backend(key)

    def assert_fenced(self, key):
        assert self.provider_bytes(key) == b"", "terminal revision has no live zero-byte fence"
        if self.backend == "s3":
            versions = self.client.list_object_versions(Bucket=self.bucket, Prefix=key)
            assert not [row for row in versions.get("DeleteMarkers", []) if row["Key"] == key], \
                "an S3 delete marker cannot fence late conditional creation"
            assert all(row["Size"] == 0 for row in versions.get("Versions", []) if row["Key"] == key), \
                "quota was released while an older nonempty version still existed"

    def reset_runtime(self, name):
        assert self.services[name].process is None
        shutil.rmtree(self.runtime_roots[name])
        self.runtime_roots[name].mkdir(mode=0o700)

    def library_scope(self, user="alice"):
        return {"kind": "user_library", "user_issuer": self.user_issuer,
                "tenant": "customer-a", "user_subject": user}

    def expire_grant(self, grant_id):
        # Fault injection changes both halves in one metadata transaction. It
        # models an elapsed grant deadline, without shortening request timeouts.
        identifier = SQLITE.PG.literal(grant_id)
        expired = int(time.time()) - 1
        self.postgres.run(
            "BEGIN; SELECT singleton FROM infimount_state.metadata WHERE singleton FOR UPDATE; "
            f"UPDATE infimount_state.grants SET payload=jsonb_set(payload,'{{expires_at}}','{expired}'::jsonb) WHERE id={identifier}; "
            f"UPDATE infimount_state.reservations SET payload=jsonb_set(payload,'{{expires_at}}','{expired}'::jsonb) WHERE id={identifier}; COMMIT;"
        )

    def expire_object(self, revision):
        self.postgres.run(
            "BEGIN; SELECT singleton FROM infimount_state.metadata WHERE singleton FOR UPDATE; "
            "UPDATE infimount_state.objects SET payload=jsonb_set(payload,'{expires_at}',"
            f"'{int(time.time()) - 1}'::jsonb) WHERE payload->>'path' LIKE "
            + SQLITE.PG.literal("%/" + revision) + "; COMMIT;"
        )


def bootstrap(cluster, report):
    SHARED.expected_startup_failure(cluster, "a")
    assert cluster.postgres.run("SELECT to_regnamespace('infimount_state') IS NULL") == "t", \
        "serve silently created a new empty ledger"
    cluster.initialize()
    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(lambda name: cluster.start((name,)), ("a", "b")))
    assert cluster.services["a"].process.pid != cluster.services["b"].process.pid
    assert cluster.runtime_roots["a"] != cluster.runtime_roots["b"]
    for name in ("a", "b"):
        assert not (cluster.runtime_roots[name] / "postgres-state.json").exists()
        assert cluster.endpoints[name].request("GET", "/health/ready")[0] == 200
    record(report, cluster.backend, "explicit database bootstrap and two simultaneous replicas with independent disposable roots")


def cross_pod_crash(cluster, report):
    scope, path = cluster.scope(), "cross-pod/persistent.bin"
    content = b"acknowledged provider bytes survive complete loss of pod scratch" * 5
    grant, _ = cluster.upload(scope, path, content, replica="a")
    key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
    cluster.put_workspace(grant, content, replica="b")
    assert cluster.provider_bytes(key) == content
    assert cluster.manifest()["grants"][grant["upload_id"]]["data"]["status"] == "ready"
    assert not list((cluster.runtime_roots["b"] / "staging").iterdir()), \
        "Ready still depended on a local named stage"
    cluster.stop(("b",), kill=True)
    cluster.reset_runtime("b")
    receipt = cluster.complete_workspace(scope, grant, replica="a")
    cluster.start(("b",))
    assert cluster.complete_workspace(scope, grant, replica="b") == receipt
    assert cluster.read_workspace(scope, path, replica="b") == content
    cluster.stop(kill=True)
    for name in ("a", "b"):
        cluster.reset_runtime(name)
    cluster.start()
    assert cluster.read_workspace(scope, path, replica="a") == content
    assert cluster.read_workspace(scope, path, replica="b") == content
    cluster.test_contents.append(content)
    record(report, cluster.backend, "PUT on B survives SIGKILL and scratch loss, completes on A, and survives loss of both runtime roots")


def racing_completions(cluster, report):
    scope = cluster.scope()
    content = b"one publication across two simultaneous completing processes"
    grant, _ = cluster.upload(scope, "races/same-grant.txt", content)
    cluster.put_workspace(grant, content, replica="b")
    barrier = threading.Barrier(2, timeout=5)

    def complete(replica):
        barrier.wait()
        return cluster.complete_workspace(scope, grant, replica=replica)

    with ThreadPoolExecutor(max_workers=2) as pool:
        receipts = list(pool.map(complete, ("a", "b")))
    assert receipts[0] == receipts[1], "one grant completed to two different outcomes"
    document = cluster.manifest()
    assert grant["upload_id"] not in document["reservations"]
    assert grant["upload_id"] in document["receipts"]
    assert len([row for row in document["objects"].values()
                if row["publication_id"] == grant["upload_id"]]) == 1

    original, _, _ = cluster.write_workspace(scope, "races/head.txt", b"original")
    writes = []
    for replica, data in (("a", b"writer-a"), ("b", b"writer-b")):
        pending, _ = cluster.upload(scope, "races/head.txt", data, original["revision"], replica=replica)
        cluster.put_workspace(pending, data, replica=replica)
        writes.append((replica, pending, data))
    barrier = threading.Barrier(2, timeout=5)

    def compete(attempt):
        replica, pending, data = attempt
        barrier.wait()
        status, response = cluster.raw({"operation": "complete_upload", "scope": scope,
                                        "upload_id": pending["upload_id"]}, replica=replica)
        return status, response, data

    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(compete, writes))
    assert sorted(item[0] for item in outcomes) == [200, 409]
    winner = next(item for item in outcomes if item[0] == 200)
    assert cluster.read_workspace(scope, "races/head.txt", replica="a") == winner[2]
    assert cluster.read_workspace(scope, "races/head.txt", replica="b") == winner[2]
    record(report, cluster.backend, "two-process duplicate completion is idempotent and competing head CAS has exactly one winner")


def transfer_validation(cluster, report):
    scope, path, content = cluster.scope(), "validation/content.bin", b"verified bytes"
    grant, _ = cluster.upload(scope, path, content, replica="a")
    read_only = cluster.token_for(scope=WORKSPACE.READ_SCOPE)
    cluster.put_workspace(grant, content, replica="b", token=read_only, expected=403)
    cluster.put_workspace(grant, content, replica="b", token=cluster.peer_token, expected=404)
    cluster.put_workspace(grant, b"x" * len(content), replica="a", expected=409)
    cluster.complete_workspace(scope, grant, replica="b", expected=409, error="conflict")
    cluster.put_workspace(grant, content + b"extra", replica="b", expected=413)
    cluster.complete_workspace(scope, grant, replica="a", expected=409, error="conflict")
    cluster.put_workspace(grant, content, replica="b")
    cluster.complete_workspace(scope, grant, replica="a")
    assert cluster.read_workspace(scope, path, replica="b") == content
    logs = "\n".join(service.log.read_text(errors="replace") for service in cluster.services.values())
    audits = []
    for line in logs.splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue  # The deliberately refused startup also writes a plain error.
        if row.get("target") == "infimount_hosted::audit":
            audits.append(json.loads(row["fields"]["event"]))
    assert any(row["operation"] == "artifact_upload" and row["error_code"] == "forbidden"
               and row["decision"] == "denied" for row in audits), \
        "owned denied portable PUT lost its actual audit result"
    record(report, cluster.backend, "proxy uploads enforce exact content, owner and current write authority, audit denials, and remain safely retryable")


def delayed_put(cluster, grant, *, content=b"", replica="a"):
    connection = http.client.HTTPConnection("127.0.0.1", cluster.ports[replica], timeout=10)
    connection.putrequest("PUT", urllib.parse.urlsplit(grant["url"]).path, skip_host=True)
    connection.putheader("Host", urllib.parse.urlsplit(cluster.fixture.origin).netloc)
    connection.putheader("Authorization", "Bearer " + cluster.token)
    connection.putheader("Content-Type", "application/octet-stream")
    connection.putheader("Transfer-Encoding", "chunked")
    connection.endheaders()
    if content:
        connection.send(f"{len(content):x}\r\n".encode() + content + b"\r\n")
    SHARED.eventually(
        lambda: cluster.manifest()["grants"][grant["upload_id"]]["data"]["status"] == "uploading",
        "streaming request did not enter its durable upload generation", timeout=5,
    )
    return connection


def terminal_late_writers(cluster, report):
    scope = cluster.scope()
    for content in (b"late bytes must never resurrect retired quota", b""):
        suffix = "empty" if not content else "nonempty"
        path = "terminal/" + suffix
        grant, arguments = cluster.upload(scope, path, content)
        before = cluster.manifest()
        key = before["reservations"][grant["upload_id"]]["path"]
        old_revision = before["grants"][grant["upload_id"]]["data"]["workspace"]["mutation"]["revision"]
        connection = delayed_put(cluster, grant, content=content)
        try:
            for replica in ("a", "b"):
                assert cluster.endpoints[replica].request("GET", "/health/ready")[0] == 200
            cluster.call(scope, "abort_upload", upload_id=grant["upload_id"], replica="b")
            cluster.assert_fenced(key)
            assert grant["upload_id"] not in cluster.manifest()["reservations"]
            # Reusing a caller operation ID must create a new server revision.
            replacement = cluster.call(scope, "create_upload", replica="b", **arguments)
            current = cluster.manifest()["grants"][grant["upload_id"]]["data"]
            assert current["workspace"]["mutation"]["revision"] != old_revision
            connection.send(b"0\r\n\r\n")
            response = connection.getresponse()
            body = json.loads(response.read())
            assert response.status in (404, 409), f"late terminal PUT succeeded: {response.status}: {body}"
            current = cluster.manifest()["grants"][grant["upload_id"]]["data"]
            assert current["status"] == "created" and current["identity"] is None
            cluster.complete_workspace(scope, replacement, replica="b", expected=409, error="conflict")
            cluster.put_workspace(replacement, content, replica="b")
            cluster.complete_workspace(scope, replacement, replica="a")
            assert cluster.read_workspace(scope, path, replica="b") == content
            cluster.assert_fenced(key)
        finally:
            connection.close()
    record(report, cluster.backend, "abort fences late nonempty and empty PUTs, and stale generations cannot reactivate a reused operation ID")


def completion_abort_race(cluster, report):
    scope = cluster.scope()
    for number in range(3):
        path = f"races/abort-{number}.txt"
        data = b"completion and abort must have one serialized outcome"
        grant, _ = cluster.upload(scope, path, data)
        cluster.put_workspace(grant, data, replica="b")
        key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
        barrier = threading.Barrier(2, timeout=5)

        def action(item):
            replica, operation = item
            barrier.wait()
            return cluster.raw({"operation": operation, "scope": scope,
                                "upload_id": grant["upload_id"]}, replica=replica)

        with ThreadPoolExecutor(max_workers=2) as pool:
            completed, aborted = list(pool.map(action, (("a", "complete_upload"), ("b", "abort_upload"))))
        assert (completed[0] == 200) != (aborted[0] == 200), "complete and abort both won or both failed"
        assert completed[0] in (200, 404, 409) and aborted[0] in (200, 404, 409)
        if completed[0] == 200:
            assert cluster.read_workspace(scope, path, replica="b") == data
        else:
            cluster.assert_fenced(key)
            assert cluster.stat(scope, path, replica="a")["exists"] is False
        assert grant["upload_id"] not in cluster.manifest()["reservations"]
    record(report, cluster.backend, "complete versus abort races never expose a retired revision or release committed accounting")


def expiry_and_retirement(cluster, report):
    scope = cluster.scope()
    grant, _ = cluster.upload(scope, "expiry/uncommitted.txt", b"uncommitted bytes")
    cluster.put_workspace(grant, b"uncommitted bytes", replica="b")
    key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
    cluster.expire_grant(grant["upload_id"])
    SHARED.eventually(lambda: grant["upload_id"] not in cluster.manifest()["reservations"],
                      "expired Ready reservation was not fenced and released")
    cluster.assert_fenced(key)
    assert cluster.stat(scope, "expiry/uncommitted.txt", replica="a")["exists"] is False

    receipt, grant, _ = cluster.write_workspace(scope, "retirement/deleted.txt", b"retired content")
    object_record = cluster.object_for(receipt["revision"])
    cluster.delete_workspace(scope, "retirement/deleted.txt", receipt["revision"], replica="b")
    cluster.expire_object(receipt["revision"])
    SHARED.eventually(
        lambda: not any(row["publication_id"] == grant["upload_id"]
                        for row in cluster.manifest()["objects"].values()),
        "deleted committed revision was not fenced and released",
    )
    cluster.assert_fenced(object_record["path"])
    assert cluster.stat(scope, "retirement/deleted.txt", replica="a")["exists"] is False
    totals = cluster.manifest()["accounting"]["totals"]
    assert totals["reservation_count"] == 0 and totals["reserved_bytes"] == 0
    record(report, cluster.backend, "expired uploads and deleted publications retain quota until a permanent provider fence exists")


def user_library(cluster, report):
    scope, file_id = cluster.library_scope(), str(uuid.uuid4())
    token = cluster.library_token
    for name in ("x" * 40_000, "原" * 12_000, '"' * 20_000):
        rejected_id, operation = str(uuid.uuid4()), str(uuid.uuid4())
        cluster.upload(scope, rejected_id, b"must not be allocated", op=operation,
                       display_name=name, token=token, replica="a",
                       expected=413, error="limit_exceeded")
        state = cluster.manifest()
        assert operation not in state["grants"]
        assert operation not in state["reservations"]
        assert operation not in state["receipts"]
        assert cluster.stat(scope, rejected_id, replica="b", token=token)["exists"] is False
    content = b"one original user upload is reusable from multiple agent sessions"
    arguments = {"path": file_id, "expected_revision": None, "operation_id": str(uuid.uuid4()),
                 "size_bytes": len(content), "sha256": WORKSPACE.digest(content),
                 "content_type": "text/plain", "display_name": "report-" * 4_000 + '原始"file".txt'}
    grant = cluster.call(scope, "create_upload", replica="a", token=token, **arguments)
    cluster.put_workspace(grant, content, replica="b", token=token)
    receipt = cluster.complete_workspace(scope, grant, replica="a", token=token)
    assert receipt["display_name"] == arguments["display_name"]
    assert cluster.call(scope, "create_upload", replica="b", token=token, **arguments) == receipt
    cluster.stop(("a",), kill=True)
    cluster.reset_runtime("a")
    cluster.start(("a",))
    for replica in ("a", "b"):
        assert cluster.read_workspace(scope, file_id, replica=replica, token=token) == content
        listed = cluster.call(scope, "list", replica=replica, prefix="", limit=10, token=token)
        assert any(row["path"] == file_id and row["display_name"] == arguments["display_name"]
                   for row in listed["entries"])
    assert cluster.stat(cluster.library_scope("bob"), file_id, replica="b", token=token)["exists"] is False
    for agent in ("writer", "researcher"):
        assert cluster.stat(cluster.scope(agent=agent), file_id, replica="b")["exists"] is False
        cluster.complete_workspace(cluster.scope(agent=agent), grant, replica="b", expected=404, error="not_found")
    changed = {**arguments, "operation_id": str(uuid.uuid4())}
    cluster.call(scope, "create_upload", replica="b", token=token, expected=409, error="conflict", **changed)
    cluster.call(scope, "read", path=file_id, replica="b", token=cluster.token,
                 expected=403, error="forbidden")
    peer = cluster.token_for(subject="platform-peer", scope=WORKSPACE.LIBRARY_SCOPES)
    cluster.call(scope, "read", path=file_id, replica="b", token=peer,
                 expected=403, error="forbidden")
    cluster.test_contents.append(content)
    record(report, cluster.backend, "user library persists filename/content across pods and sessions, preserves replay, and isolates users and agent scopes")


def provider_response_crash(cluster, report):
    if cluster.backend != "s3":
        return
    scope, content = cluster.scope(), b"provider published before the uploading pod lost its response"
    grant, _ = cluster.upload(scope, "crash/provider-response.txt", content)
    key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
    cluster.storage.hold_key = key
    cluster.storage.published.clear()
    cluster.storage.release.clear()
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(cluster.put_workspace, grant, content, replica="a")
        try:
            assert cluster.storage.published.wait(timeout=10), "provider did not reach post-publication pause"
            assert cluster.manifest()["grants"][grant["upload_id"]]["data"]["status"] == "uploading"
            assert cluster.endpoints["b"].request("GET", "/health/ready")[0] == 200
            cluster.complete_workspace(scope, grant, replica="b", expected=409, error="conflict")
            cluster.stop(("a",), kill=True)
        finally:
            cluster.storage.hold_key = None
            cluster.storage.release.set()
        try:
            pending.result(timeout=10)
        except (AssertionError, OSError, http.client.HTTPException):
            pass
        else:
            raise AssertionError("killed uploading pod acknowledged a response")
    cluster.reset_runtime("a")
    cluster.start(("a",))
    cluster.put_workspace(grant, content, replica="b")
    cluster.complete_workspace(scope, grant, replica="a")
    assert cluster.read_workspace(scope, "crash/provider-response.txt", replica="b") == content
    versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
    assert len([row for row in versions if row["Key"] == key]) == 1
    record(report, cluster.backend, "SIGKILL after provider publication but before Ready retries safely on another pod without duplicate content")


def provider_retirement_races(cluster, report):
    if cluster.backend != "s3":
        return
    scope = cluster.scope()
    for content in (b"provider accepted bytes before terminal SQL and fencing", b""):
        path = "provider-retirement/" + ("empty" if not content else "nonempty")
        grant, _ = cluster.upload(scope, path, content)
        key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
        cluster.storage.hold_key = key
        cluster.storage.published.clear()
        cluster.storage.release.clear()
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(cluster.put_workspace, grant, content, replica="a", expected=(404, 409))
            try:
                assert cluster.storage.published.wait(timeout=10), "provider publication was not paused"
                # Only the first publication's response stays paused. Allow the
                # other replica's permanent fence to reach the same provider.
                cluster.storage.hold_key = None
                cluster.call(scope, "abort_upload", upload_id=grant["upload_id"], replica="b")
                cluster.assert_fenced(key)
                assert grant["upload_id"] not in cluster.manifest()["reservations"]
            finally:
                cluster.storage.hold_key = None
                cluster.storage.release.set()
            pending.result(timeout=10)
        assert cluster.stat(scope, path, replica="b")["exists"] is False
        cluster.assert_fenced(key)

    content = b"an undeletable version stays charged until provider cleanup succeeds"
    grant, _ = cluster.upload(scope, "provider-retirement/blocked-delete", content)
    cluster.put_workspace(grant, content, replica="a")
    key = cluster.manifest()["reservations"][grant["upload_id"]]["path"]
    cluster.storage.block_delete_prefix = key
    try:
        cluster.call(scope, "abort_upload", upload_id=grant["upload_id"], replica="b",
                     expected=503, error="unavailable")
        document = cluster.manifest()
        assert document["grants"][grant["upload_id"]]["data"]["status"] == "discarding"
        assert document["reservations"][grant["upload_id"]]["size_bytes"] == len(content), \
            "failed provider deletion prematurely released quota"
        # Observe multiple one-second maintenance turns. An object-specific
        # cleanup failure must not remove every healthy replica from routing.
        deadline = time.monotonic() + 2.5
        while time.monotonic() < deadline:
            for replica in ("a", "b"):
                assert cluster.endpoints[replica].request("GET", "/health/ready")[0] == 200, \
                    "one undeletable revision made an otherwise healthy replica unready"
            time.sleep(0.1)
        assert grant["upload_id"] in cluster.manifest()["reservations"]
    finally:
        cluster.storage.block_delete_prefix = None
    SHARED.eventually(lambda: grant["upload_id"] not in cluster.manifest()["reservations"],
                      "unblocked provider retirement did not release accounting")
    cluster.assert_fenced(key)
    record(report, cluster.backend, "late provider responses cannot revive terminal revisions, and failed deletion retains quota while both replicas remain ready")


def binding_and_database_loss(cluster, report):
    cluster.stop(("b",))
    original = cluster.services["b"].config["replication"]["deployment_id"]
    cluster.services["b"].config["replication"]["deployment_id"] = str(uuid.uuid4())
    SHARED.expected_startup_failure(cluster, "b")
    cluster.services["b"].config["replication"]["deployment_id"] = original
    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200
    local_marker = cluster.runtime_roots["b"] / "state.json"
    local_marker.write_text("{}")
    SHARED.expected_startup_failure(cluster, "b")
    local_marker.unlink()
    cluster.start(("b",))

    cluster.stop()
    before = cluster.manifest()
    name, saved = cluster.postgres.name, cluster.postgres.name + "_saved"
    cluster.postgres.run(f'ALTER DATABASE "{name}" RENAME TO "{saved}"', admin=True)
    replacement_created = False
    try:
        cluster.postgres.run(f'CREATE DATABASE "{name}"', admin=True)
        replacement_created = True
        for replica in ("a", "b"):
            cluster.reset_runtime(replica)
            SHARED.expected_startup_failure(cluster, replica)
        assert cluster.postgres.run("SELECT to_regnamespace('infimount_state') IS NULL") == "t", \
            "a serving replica silently recreated lost accounting"
        cluster.initialize(success=False)
        assert cluster.postgres.run("SELECT initialized FROM infimount_state.metadata WHERE singleton") == "f", \
            "explicit bootstrap adopted existing provider content without its original ledger"
    finally:
        cluster.stop()
        if replacement_created:
            cluster.postgres.run(f'DROP DATABASE "{name}" WITH (FORCE)', admin=True)
        cluster.postgres.run(f'ALTER DATABASE "{saved}" RENAME TO "{name}"', admin=True)
    assert cluster.manifest() == before, "failed recovery changed the original durable state"
    cluster.start()
    assert cluster.read_workspace(cluster.scope(), "cross-pod/persistent.bin", replica="b")
    record(report, cluster.backend, "deployment binding rejects wrong identity/local stages, and loss of PostgreSQL never silently bootstraps over existing content")


def run_backend(args, admin_url, backend, report):
    with tempfile.TemporaryDirectory(prefix="infimount-replicated-" + backend + "-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url, backend)
        try:
            bootstrap(cluster, report)
            cross_pod_crash(cluster, report)
            racing_completions(cluster, report)
            transfer_validation(cluster, report)
            terminal_late_writers(cluster, report)
            completion_abort_race(cluster, report)
            expiry_and_retirement(cluster, report)
            user_library(cluster, report)
            provider_response_crash(cluster, report)
            provider_retirement_races(cluster, report)
            binding_and_database_loss(cluster, report)
            cluster.stop()
            WORKSPACE.assert_redacted(cluster)
        except BaseException:
            print(WORKSPACE.safe_logs(cluster)[-8000:], flush=True)
            raise
        finally:
            cluster.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--backend", choices=("all", "file", "s3"), default="all")
    parser.add_argument("--content-root", type=Path,
                        help="create an isolated file-provider fixture beneath this mounted directory")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--require-no-egress", action="store_true")
    args = parser.parse_args()
    args.image = None
    assert Path(args.binary).is_file(), "the production executable is required"
    if args.content_root:
        assert args.content_root.is_dir(), "--content-root must be an existing mounted directory"
    admin_url = (os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_URL")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_DSN")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_URL")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_DSN"))
    assert admin_url, "real PostgreSQL is required, configure INFIMOUNT_TEST_POSTGRES_URL"
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
    report = []
    backends = ("file", "s3") if args.backend == "all" else (args.backend,)
    for backend in backends:
        run_backend(args, admin_url, backend, report)
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
    evidence = {
        "target": "two production service processes with independent disposable roots",
        "state": "real disposable PostgreSQL databases with explicit initialization",
        "providers": list(backends),
        "passed": report,
        "external_egress_denied": args.require_no_egress,
        "fixture_scope": "local managed files and versioned Moto S3 protocol behavior",
        "file_content_mount": "operator-selected mount" if args.content_root else "local temporary directory",
        "deployment_scope": "no real NFS server crash, S3 vendor enforcement, deployed consuming application or production Keycloak is claimed",
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"Replicated workspace acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
