#!/usr/bin/env python3
"""Qualify scoped workspaces through the production executable and real HTTPS.

The fixture uses a disposable OAuth issuer, private CA, versioned Moto S3 and
local SQLite. The full suite also uses disposable real PostgreSQL, including
offline replacement with live workspace heads, tombstones and pending writes.
This is one service process with concurrent callers and restart. It does not
claim multi-replica operation, deployed application integration or a real sandbox
runtime. --require-adapter requires real DeepAgents and LangGraph graphs with
pinned packages and deterministic tool calls, without a model API.
"""
from __future__ import annotations

import argparse
import asyncio
import base64
from concurrent.futures import ThreadPoolExecutor
import copy
import hashlib
import importlib.util
import json
import logging
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import uuid

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "hosted_workspace_sqlite_fixtures", ROOT / "scripts/qualify-hosted-sqlite.py"
)
SQLITE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SQLITE)
SHARED, PROCESS = SQLITE.SHARED, SQLITE.PROCESS
READ_SCOPE = "infimount:workspace:read"
WRITE_SCOPE = "infimount:workspace:write"
WORKSPACE_SCOPES = READ_SCOPE + " " + WRITE_SCOPE
LIBRARY_READ_SCOPE = "infimount:library:read"
LIBRARY_WRITE_SCOPE = "infimount:library:write"
LIBRARY_SCOPES = LIBRARY_READ_SCOPE + " " + LIBRARY_WRITE_SCOPE
DEFAULT_TOKEN = object()


def record(report, message):
    report.append(message)
    print("PASS " + message, flush=True)


def operation_id():
    return str(uuid.uuid4())


def digest(content):
    return hashlib.sha256(content).hexdigest()


METADATA_FIELDS = (
    "path", "exists", "revision", "size_bytes", "sha256", "content_type", "updated_at_unix_seconds",
)


def assert_stat_matches(actual, receipt):
    """Compare the full stat contract, excluding transport-only receipt fields."""
    fields = METADATA_FIELDS + (("display_name",) if "display_name" in receipt else ())
    assert set(actual) == set(fields), "stat returned unexpected metadata field names"
    missing = [field for field in fields if field not in receipt]
    assert not missing, "receipt omitted metadata fields: " + ", ".join(missing)
    changed = [field for field in fields if actual[field] != receipt[field]]
    assert not changed, "stat differs from committed metadata in: " + ", ".join(changed)


class Cluster(SQLITE.Cluster):
    def __init__(self, args, directory, *, admin_url=None, broad_artifacts=False):
        super().__init__(args, directory)
        self.storage_id = self.config["storages"][0]["record"]["id"]
        self.storage_name = self.config["storages"][0]["record"]["name"]
        self.private_prefix = "tenants/private-workspaces"
        self.user_issuer = self.fixture.origin + "/identity"
        self.config["workspace"] = {
            "storage_id": self.storage_id,
            "prefix": self.private_prefix,
            "delegates": [{
                "issuer": self.user_issuer, "subject": "platform-service",
                "tenant": "platform", "client_id": "platform-gateway",
                "user_issuer": self.user_issuer, "workspace_tenant": "customer-a",
                "read": True, "write": True,
                "library_read": True, "library_write": True,
            }],
        }
        self.config["grants"] = self.config["grants"][:1] if broad_artifacts else []
        # Let metadata admission reach the actual persisted-row constraints.
        # The inherited 4 KiB transport fixture would reject even valid long
        # names before the workspace handler could inspect them.
        self.config["limits"].update(
            max_grants=64, max_grants_per_principal=32, json_bytes=128 * 1024,
        )
        # These short durations drive retention tests. They are fixture policy,
        # not a claimed production throughput or capacity limit.
        self.legacy_state["quotas"] = []
        self.legacy_state["retention"] = [
            {"storage_id": self.storage_id, "prefix_pattern": self.private_prefix, "seconds": 2},
            {"storage_id": self.storage_id, "prefix_pattern": "tenants/control", "seconds": 2},
        ]
        self.use_sqlite()
        for service in self.services.values():
            listener = service.config["listen"]
            service.config = copy.deepcopy(self.config)
            service.config["listen"] = listener
        if admin_url:
            self.use_postgres(admin_url)
        scopes = WORKSPACE_SCOPES + (" " + PROCESS.SCOPES if broad_artifacts else "")
        self.token = self.token_for(scope=scopes)
        self.library_token = self.token_for(scope=LIBRARY_SCOPES)
        self.peer_token = self.token_for(subject="platform-peer")
        self.test_contents = []

    def token_for(self, *, subject="platform-service", **changes):
        claims = {
            "tenant_id": "platform", "client_id": "platform-gateway",
            "scope": WORKSPACE_SCOPES, "exp": int(time.time()) + 1800,
        }
        claims.update(changes)
        return self.fixture.token(subject, **claims)

    def scope(self, user="alice", agent="writer", **changes):
        return {
            "user_issuer": self.user_issuer, "tenant": "customer-a",
            "user_subject": user, "agent_id": agent, **changes,
        }

    def library_scope(self, user="alice", **changes):
        return {
            "kind": "user_library", "user_issuer": self.user_issuer,
            "tenant": "customer-a", "user_subject": user, **changes,
        }

    def raw(self, payload, *, token=DEFAULT_TOKEN):
        if token is DEFAULT_TOKEN:
            token = self.token
        status, _, body = self.endpoints["a"].request(
            "POST", "/workspace", token, PROCESS.compact(payload),
            {"Content-Type": "application/json"},
        )
        try:
            response = json.loads(body)
        except ValueError as error:
            raise AssertionError(f"workspace returned non-JSON HTTP {status}") from error
        assert isinstance(response, dict), "workspace response must be one JSON object"
        return status, response

    def call(self, scope, operation, *, token=DEFAULT_TOKEN, expected=200, error=None, **fields):
        status, response = self.raw(
            {"operation": operation, "scope": scope, **fields}, token=token
        )
        statuses = {expected} if isinstance(expected, int) else set(expected)
        assert status in statuses, f"{operation}: expected HTTP {sorted(statuses)}, got {status}: {response}"
        if error is not None:
            codes = {error} if isinstance(error, str) else set(error)
            assert response.get("error") in codes, f"{operation}: unexpected error {response}"
        return response

    def stat(self, scope, path, **kwargs):
        return self.call(scope, "stat", path=path, **kwargs)

    def upload(self, scope, path, content, expected_revision=None, *, op=None,
               content_type="application/octet-stream", display_name=None, **kwargs):
        op = op or operation_id()
        arguments = {
            "path": path, "expected_revision": expected_revision, "operation_id": op,
            "size_bytes": len(content), "sha256": digest(content), "content_type": content_type,
        }
        if display_name is not None:
            arguments["display_name"] = display_name
        grant = self.call(scope, "create_upload", **arguments, **kwargs)
        if kwargs.get("expected", 200) == 200:
            assert grant["upload_id"] == op, "operation ID must identify the upload for safe replay"
        return grant, arguments

    def put_workspace(self, grant, content, *, token=DEFAULT_TOKEN, expected=200):
        if token is DEFAULT_TOKEN:
            token = self.token
        status, _, body = self.endpoints["a"].request(
            "PUT", grant["url"], token, content, {"Content-Type": "application/octet-stream"}
        )
        assert status == expected, f"workspace PUT returned HTTP {status}"
        response = json.loads(body)
        if status == 200:
            assert response["state"] == "ready" and response["received_bytes"] == len(content)
        return response

    def complete_workspace(self, scope, grant, **kwargs):
        return self.call(scope, "complete_upload", upload_id=grant["upload_id"], **kwargs)

    def write_workspace(self, scope, path, content, expected_revision=None, *, op=None):
        grant, arguments = self.upload(scope, path, content, expected_revision, op=op)
        self.put_workspace(grant, content)
        result = self.complete_workspace(scope, grant)
        self.validate_file(result, path, content)
        assert result["revision"] != grant["upload_id"], "client operation IDs cannot become reusable revisions"
        self.test_contents.append(content)
        return result, grant, arguments

    def conflicting_write(self, scope, path, content, expected_revision=None):
        status, response = self.raw({
            "operation": "create_upload", "scope": scope, "path": path,
            "expected_revision": expected_revision, "operation_id": operation_id(),
            "size_bytes": len(content), "sha256": digest(content),
        })
        if status == 409:
            assert response["error"] == "conflict"
            return
        assert status == 200, f"stale write returned unexpected HTTP {status}: {response}"
        self.put_workspace(response, content)
        self.complete_workspace(scope, response, expected=409, error="conflict")

    def read_workspace(self, scope, path, revision=None, *, token=DEFAULT_TOKEN):
        content = bytearray()
        offset = 0
        expected_revision = revision
        while True:
            fields = {"path": path, "offset": offset, "length": 257}
            if expected_revision is not None:
                fields["revision"] = expected_revision
            response = self.call(scope, "read", token=token, **fields)
            expected_revision = expected_revision or response["revision"]
            assert response["revision"] == expected_revision, "chunked reads mixed revisions"
            part = base64.b64decode(response["content"], validate=True)
            assert len(part) <= 257
            content.extend(part)
            next_offset = response["next_offset"]
            if next_offset is None:
                assert len(content) == response["size_bytes"]
                assert digest(content) == response["sha256"]
                return bytes(content)
            assert next_offset == offset + len(part) and next_offset > offset
            offset = next_offset

    def delete_workspace(self, scope, path, revision, *, op=None, **kwargs):
        return self.call(
            scope, "delete", path=path, expected_revision=revision,
            operation_id=op or operation_id(), **kwargs,
        )

    @staticmethod
    def validate_file(metadata, path, content):
        assert metadata["path"] == path and metadata["exists"] is True
        assert str(uuid.UUID(metadata["revision"])) == metadata["revision"]
        assert metadata["size_bytes"] == len(content)
        assert metadata["sha256"] == digest(content)
        assert isinstance(metadata["content_type"], str)
        assert isinstance(metadata["updated_at_unix_seconds"], int)

    @staticmethod
    def validate_absent(metadata, path, *, tombstone=False):
        assert metadata["path"] == path and metadata["exists"] is False
        assert metadata["size_bytes"] == 0
        assert metadata["sha256"] is None and metadata["content_type"] is None
        if tombstone:
            assert str(uuid.UUID(metadata["revision"])) == metadata["revision"]
            assert isinstance(metadata["updated_at_unix_seconds"], int)
        else:
            assert metadata["revision"] is None and metadata["updated_at_unix_seconds"] is None

    def object_for(self, revision):
        matches = [
            item for item in self.manifest()["objects"].values()
            if item["path"].endswith("/" + revision)
        ]
        assert len(matches) == 1, "workspace revision must have one accounted immutable object"
        return matches[0]


def scope_isolation(cluster, report):
    alice, bob, alice_research = cluster.scope(), cluster.scope("bob"), cluster.scope(agent="research")
    path = "sessions/shared-name.txt"
    Cluster.validate_absent(cluster.stat(alice, path), path)
    first, _, _ = cluster.write_workspace(alice, path, b"alice writer session one")
    Cluster.validate_absent(cluster.stat(bob, path), path)
    Cluster.validate_absent(cluster.stat(alice_research, path), path)
    cluster.write_workspace(bob, path, b"bob writer session one")
    cluster.write_workspace(alice_research, path, b"alice research session one")
    assert cluster.read_workspace(alice, path) == b"alice writer session one"
    assert cluster.read_workspace(bob, path) == b"bob writer session one"
    assert cluster.read_workspace(alice_research, path) == b"alice research session one"
    fresh_session_token = cluster.token_for()
    assert_stat_matches(cluster.stat(alice, path, token=fresh_session_token), first)
    cluster.call(bob, "read", path=path, revision=first["revision"], expected=409, error="conflict")
    record(report, "users and agents have separate files, while a new authenticated session resumes the same owner")


def authority(cluster, report):
    scope = cluster.scope()
    for changed in (
        {**scope, "tenant": "unlisted-tenant"},
        {**scope, "user_issuer": "https://unlisted.example.invalid/identity"},
    ):
        cluster.stat(changed, "private.txt", expected=403, error="forbidden")
    for token in (
        cluster.peer_token,
        cluster.token_for(client_id="different-client"),
        cluster.token_for(tenant_id="different-platform"),
    ):
        cluster.stat(scope, "private.txt", token=token, expected=403, error="forbidden")
    cluster.stat(scope, "private.txt", token=cluster.token_for(scope=PROCESS.SCOPES),
                 expected=403, error="forbidden")
    status, response = cluster.raw({"operation": "stat", "scope": scope, "path": "private.txt"}, token=None)
    assert status == 401 and response["error"] == "unauthorized"
    reader = cluster.token_for(scope=READ_SCOPE)
    writer = cluster.token_for(scope=WRITE_SCOPE)
    cluster.stat(scope, "private.txt", token=reader)
    cluster.upload(scope, "denied-write.txt", b"denied", token=reader, expected=403, error="forbidden")
    cluster.stat(scope, "private.txt", token=writer, expected=403, error="forbidden")
    grant, _ = cluster.upload(scope, "write-only.txt", b"write-only", token=writer)
    cluster.put_workspace(grant, b"write-only", token=writer)
    cluster.complete_workspace(scope, grant, token=writer)
    grant, _ = cluster.upload(scope, "scope-bound.txt", b"scope bound")
    cluster.put_workspace(grant, b"scope bound")
    cluster.complete_workspace(cluster.scope("bob"), grant, expected=(403, 404), error=("forbidden", "not_found"))
    cluster.complete_workspace(scope, grant)
    record(report, "full gateway identity, owner tenant and issuer, dedicated scopes and transfer scope are enforced")


def canonical_paths(cluster, report):
    scope = cluster.scope()
    for path in ("", "/escape", "../escape", "a/../escape", "a//b", "a/./b",
                 "a\\b", "%2e%2e/escape", "a/", " a", "a /b", "a/\0b"):
        cluster.stat(scope, path, expected=400, error="invalid_request")
    for changed in ({**scope, "agent_id": ""}, {**scope, "user_subject": "\0"}, {**scope, "prefix": "other"}):
        cluster.stat(changed, "file", expected=400, error="invalid_request")
    cluster.call(scope, "list", prefix="a/", expected=400, error="invalid_request")
    cluster.call(scope, "read", path="missing-read-limit.txt", expected=404, error="not_found")
    cluster.write_workspace(scope, "read-limit.txt", b"read limit fixture")
    cluster.call(scope, "read", path="read-limit.txt", offset=0,
                 length=cluster.config["limits"]["inline_bytes"] + 1,
                 expected=413, error="limit_exceeded")
    record(report, "hostile paths, scope aliases and oversized inline reads fail without crossing workspace boundaries")


def pagination_and_empty_files(cluster, report):
    scope = cluster.scope("listing")
    names = ["reports/1.txt", "reports/2.txt", "reports/nested/3.txt", "reportsonly/hidden.txt"]
    for name in names:
        cluster.write_workspace(scope, name, name.encode())
    deleted, _, _ = cluster.write_workspace(scope, "reports/deleted.txt", b"delete me")
    tombstone = cluster.delete_workspace(scope, "reports/deleted.txt", deleted["revision"])
    after, seen = None, []
    skipped_tombstone_page = False
    while True:
        fields = {"prefix": "reports", "limit": 1, "include_deleted": False}
        if after is not None:
            fields["after"] = after
        page = cluster.call(scope, "list", **fields)
        paths = [entry["path"] for entry in page["entries"]]
        assert paths == sorted(paths)
        assert all(path.startswith("reports/") for path in paths)
        assert len(paths) <= 1
        seen.extend(paths)
        next_after = page["next_after"]
        if next_after is None:
            break
        assert isinstance(next_after, str) and next_after
        assert after is None or next_after > after, "pagination continuation did not advance"
        assert not paths or next_after >= paths[-1], "continuation skipped behind returned entries"
        skipped_tombstone_page |= not paths
        after = next_after
    assert skipped_tombstone_page, "fixture did not exercise an empty page with a continuation"
    assert seen == names[:3], "pagination leaked a sibling prefix, tombstone, or duplicate"
    page = cluster.call(scope, "list", prefix="reports", include_deleted=True, limit=20)
    assert [item["path"] for item in page["entries"]] == sorted(names[:3] + ["reports/deleted.txt"])
    assert next(item for item in page["entries"] if item["path"] == "reports/deleted.txt") == tombstone
    empty, _, _ = cluster.write_workspace(scope, "empty.bin", b"")
    response = cluster.call(scope, "read", path="empty.bin", offset=0, length=10)
    assert response["content"] == "" and response["next_offset"] is None
    assert cluster.read_workspace(scope, "empty.bin", empty["revision"]) == b""
    content = bytes(range(256)) * 8
    result, _, _ = cluster.write_workspace(scope, "chunked.bin", content)
    assert cluster.read_workspace(scope, "chunked.bin", result["revision"]) == content
    record(report, "recursive lexical pages preserve prefix and tombstone boundaries, with exact empty and chunked file reads")


def competing_commits(cluster, report):
    scope = cluster.scope("racing")
    path = "result.bin"
    base, _, _ = cluster.write_workspace(scope, path, b"base")
    candidates = [b"candidate one", b"candidate two"]
    grants = [cluster.upload(scope, path, content, base["revision"])[0] for content in candidates]
    for grant, content in zip(grants, candidates):
        cluster.put_workspace(grant, content)
    gate = threading.Barrier(2)

    def complete(grant):
        gate.wait(timeout=10)
        return cluster.raw({"operation": "complete_upload", "scope": scope, "upload_id": grant["upload_id"]})

    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(complete, grants))
    assert sorted(status for status, _ in outcomes) == [200, 409], outcomes
    winner = next(index for index, (status, _) in enumerate(outcomes) if status == 200)
    loser = 1 - winner
    result = outcomes[winner][1]
    assert outcomes[loser][1]["error"] == "conflict"
    assert cluster.read_workspace(scope, path) == candidates[winner]
    assert cluster.complete_workspace(scope, grants[winner]) == result
    cluster.complete_workspace(scope, grants[loser], expected=409, error="conflict")
    assert cluster.stat(scope, path)["revision"] == result["revision"]
    record(report, "two concurrent completions have one CAS winner, stable retry results and no lost update")


def delete_upload_operation_collisions(cluster, report):
    scope = cluster.scope("operation-kind")
    before = cluster.manifest()["accounting"]["totals"]
    reserved_before = (before["reservation_count"], before["reserved_bytes"])

    base, _, _ = cluster.write_workspace(scope, "same-operation.txt", b"original")
    shared_id = operation_id()
    pending, arguments = cluster.upload(
        scope, "same-operation.txt", b"pending replacement", base["revision"], op=shared_id
    )
    cluster.put_workspace(pending, b"pending replacement")
    cluster.delete_workspace(
        scope, "same-operation.txt", base["revision"], op=shared_id,
        expected=409, error="conflict",
    )
    assert_stat_matches(cluster.stat(scope, "same-operation.txt"), base)
    committed = cluster.complete_workspace(scope, pending)
    assert cluster.read_workspace(scope, "same-operation.txt") == b"pending replacement"
    assert cluster.complete_workspace(scope, pending) == committed
    cluster.delete_workspace(
        scope, "same-operation.txt", base["revision"], op=shared_id,
        expected=409, error="conflict",
    )

    other_base, _, _ = cluster.write_workspace(scope, "different-operation.txt", b"original")
    losing, _ = cluster.upload(
        scope, "different-operation.txt", b"losing replacement", other_base["revision"]
    )
    cluster.put_workspace(losing, b"losing replacement")
    tombstone = cluster.delete_workspace(scope, "different-operation.txt", other_base["revision"])
    Cluster.validate_absent(tombstone, "different-operation.txt", tombstone=True)
    cluster.complete_workspace(scope, losing, expected=409, error="conflict")
    assert cluster.stat(scope, "different-operation.txt") == tombstone

    def settled():
        manifest = cluster.manifest()
        totals = manifest["accounting"]["totals"]
        return (
            shared_id not in manifest["reservations"]
            and losing["upload_id"] not in manifest["reservations"]
            and (totals["reservation_count"], totals["reserved_bytes"]) == reserved_before
        )

    SHARED.eventually(settled, "upload/delete collision left a publication reservation or staging quota")
    cluster.stop(kill=True)
    cluster.start()
    assert cluster.complete_workspace(scope, pending) == committed
    replay = cluster.call(scope, "create_upload", **arguments)
    assert replay["state"] == "committed" and replay["revision"] == committed["revision"]
    cluster.delete_workspace(
        scope, "same-operation.txt", base["revision"], op=shared_id,
        expected=409, error="conflict",
    )
    cluster.complete_workspace(scope, losing, expected=409, error="conflict")
    assert cluster.read_workspace(scope, "same-operation.txt") == b"pending replacement"
    assert cluster.stat(scope, "different-operation.txt") == tombstone
    cluster.call(scope, "read", path="different-operation.txt", expected=404, error="not_found")
    SHARED.eventually(settled, "restart revived a terminal upload/delete publication reservation")
    record(report, "upload operation IDs cannot authorize deletion, and independent deletion wins with terminal conflict and no leaked reservations")


def operation_replay_and_tombstones(cluster, report):
    scope = cluster.scope("replay")
    path = "reused.txt"
    original, grant, arguments = cluster.write_workspace(scope, path, b"first")
    replay = cluster.call(scope, "create_upload", **arguments)
    assert replay["state"] == "committed" and replay["revision"] == original["revision"]
    assert "url" not in replay
    for changed in (
        {**arguments, "path": "other.txt"},
        {**arguments, "expected_revision": original["revision"]},
        {**arguments, "sha256": digest(b"other")},
        {**arguments, "content_type": "text/plain"},
    ):
        cluster.call(scope, "create_upload", **changed, expected=409, error="conflict")
    deletion_id = operation_id()
    tombstone = cluster.delete_workspace(scope, path, original["revision"], op=deletion_id)
    Cluster.validate_absent(tombstone, path, tombstone=True)
    assert tombstone["revision"] != original["revision"]
    assert cluster.stat(scope, path) == tombstone
    assert cluster.delete_workspace(scope, path, original["revision"], op=deletion_id) == tombstone
    cluster.call(scope, "read", path=path, expected=404, error="not_found")
    cluster.conflicting_write(scope, path, b"bad recreate")
    assert cluster.complete_workspace(scope, grant) == original
    assert cluster.stat(scope, path) == tombstone, "old upload replay resurrected a deleted file"
    current, _, _ = cluster.write_workspace(scope, path, b"second", tombstone["revision"])
    assert len({original["revision"], tombstone["revision"], current["revision"]}) == 3
    cluster.call(scope, "create_upload", **{**arguments, "expected_revision": tombstone["revision"]},
                 expected=409, error="conflict")
    cluster.call(cluster.scope("other-user"), "create_upload", **arguments,
                 expected=(403, 404, 409), error=("forbidden", "not_found", "conflict"))
    cluster.delete_workspace(scope, path, original["revision"], expected=409, error="conflict")
    cluster.delete_workspace(scope, path, original["revision"], op=deletion_id,
                             expected=409, error="conflict")
    assert_stat_matches(cluster.stat(scope, path), current)
    cluster.conflicting_write(scope, path, b"stale first", original["revision"])
    cluster.conflicting_write(scope, path, b"stale tombstone", tombstone["revision"])
    assert cluster.read_workspace(scope, path) == b"second"
    record(report, "durable operation replay cannot change its request, resurrect tombstones or trigger delete/recreate ABA")


def hierarchy_conflicts(cluster, report):
    scope = cluster.scope("hierarchy")
    child, _, _ = cluster.write_workspace(scope, "directory/child", b"child")
    cluster.conflicting_write(scope, "directory", b"parent")
    assert cluster.read_workspace(scope, "directory/child") == b"child"
    leaf, _, _ = cluster.write_workspace(scope, "leaf", b"leaf")
    cluster.conflicting_write(scope, "leaf/child", b"nested")
    assert cluster.read_workspace(scope, "leaf") == b"leaf"
    cluster.delete_workspace(scope, "directory/child", child["revision"])
    cluster.write_workspace(scope, "directory", b"new parent")
    cluster.delete_workspace(scope, "leaf", leaf["revision"])
    cluster.write_workspace(scope, "leaf/child", b"new child")
    record(report, "live file/directory conflicts are rejected and tombstones do not permanently obstruct descendants")


def restart_and_pending_upload(cluster, report):
    scope = cluster.scope("restart")
    saved, grant, arguments = cluster.write_workspace(scope, "saved.txt", b"durable committed bytes")
    pending, _ = cluster.upload(scope, "pending.txt", b"ready across process death")
    cluster.put_workspace(pending, b"ready across process death")
    cluster.stop(kill=True)
    cluster.start()
    assert_stat_matches(cluster.stat(scope, "saved.txt"), saved)
    assert cluster.read_workspace(scope, "saved.txt") == b"durable committed bytes"
    assert cluster.complete_workspace(scope, grant) == saved
    replay = cluster.call(scope, "create_upload", **arguments)
    assert replay["state"] == "committed" and replay["revision"] == saved["revision"]
    completed = cluster.complete_workspace(scope, pending)
    assert completed["revision"] != pending["upload_id"]
    assert cluster.read_workspace(scope, "pending.txt") == b"ready across process death"
    record(report, "process death preserves current heads, completed replay and fully staged pending workspace uploads")


def user_library_metadata(cluster, report):
    """Admission must fit persisted metadata before allocating an upload."""
    owner = cluster.library_scope("library-metadata")
    token = cluster.library_token
    provider_before = {
        (item["Key"], item["VersionId"])
        for item in cluster.client.list_object_versions(
            Bucket=cluster.bucket, Prefix=cluster.private_prefix
        ).get("Versions", [])
    }
    for display_name in ("x" * 40_000, "原" * 12_000, '"' * 20_000):
        file_id, upload_id = operation_id(), operation_id()
        cluster.upload(owner, file_id, b"must not be allocated", op=upload_id,
                       display_name=display_name, token=token,
                       expected=413, error="limit_exceeded")
        state = cluster.manifest()
        assert upload_id not in state["grants"], "uncommittable metadata allocated a grant"
        assert upload_id not in state["reservations"], "uncommittable metadata reserved quota"
        assert upload_id not in state["receipts"], "uncommittable metadata created a receipt"
        Cluster.validate_absent(cluster.stat(owner, file_id, token=token), file_id)
    provider_after = {
        (item["Key"], item["VersionId"])
        for item in cluster.client.list_object_versions(
            Bucket=cluster.bucket, Prefix=cluster.private_prefix
        ).get("Versions", [])
    }
    assert not provider_after - provider_before, "rejected metadata wrote provider objects"

    # The bound belongs to the SQL representation, not a conventional 255-byte
    # filename rule. Long Unicode and quoted display metadata remains usable.
    display_name = "report-" * 4_000 + '原始"file".txt'
    file_id, content = operation_id(), b"long name remains readable"
    grant, _ = cluster.upload(owner, file_id, content, display_name=display_name, token=token)
    cluster.put_workspace(grant, content, token=token)
    original = cluster.complete_workspace(owner, grant, token=token)
    assert original["display_name"] == display_name
    assert_stat_matches(cluster.stat(owner, file_id, token=token), original)
    assert cluster.read_workspace(owner, file_id, original["revision"], token=token) == content
    assert cluster.complete_workspace(owner, grant, token=token) == original
    record(report, "metadata that cannot fit SQL rows is rejected before grants or provider writes, while long display names commit and replay")


def user_library(cluster, report):
    """Exercise the production library API, storage and SQL through HTTPS."""
    owner = cluster.library_scope("library-user")
    token = cluster.library_token
    file_id = operation_id()
    content = b"persistent user original\x00\xff"
    display_name = "User report.pdf"

    # Workspace/artifact authority does not imply user-library authority.
    for denied in (cluster.token, cluster.token_for(scope=PROCESS.SCOPES),
                   cluster.token_for(scope=LIBRARY_SCOPES, client_id="other-client")):
        cluster.stat(owner, file_id, token=denied, expected=403, error="forbidden")
    reader = cluster.token_for(scope=LIBRARY_READ_SCOPE)
    writer = cluster.token_for(scope=LIBRARY_WRITE_SCOPE)
    cluster.stat(owner, file_id, token=reader)
    cluster.stat(owner, file_id, token=writer, expected=403, error="forbidden")
    cluster.upload(owner, file_id, content, display_name=display_name, token=reader,
                   expected=403, error="forbidden")
    cluster.stat(cluster.scope("library-user"), "private.txt", token=token,
                 expected=403, error="forbidden")
    for changed in ({**owner, "tenant": "unlisted"},
                    {**owner, "user_issuer": "https://unlisted.invalid/identity"}):
        cluster.stat(changed, file_id, token=token, expected=403, error="forbidden")
    for changed in ({**owner, "agent_id": "writer"}, {**owner, "kind": "shared"}):
        cluster.stat(changed, file_id, token=token, expected=400, error="invalid_request")
    cluster.upload(owner, "filename.pdf", content, display_name=display_name, token=writer,
                   expected=400, error="invalid_request")
    cluster.upload(owner, file_id, content, token=writer, expected=400, error="invalid_request")
    cluster.upload(owner, file_id, content, display_name="../report.pdf", token=writer,
                   expected=400, error="invalid_request")
    record(report, "library endpoints require independent token scopes, exact delegated identity, explicit kind and immutable UUID paths")

    grant, arguments = cluster.upload(owner, file_id, content, display_name=display_name, token=writer)
    cluster.put_workspace(grant, content, token=writer)
    cluster.complete_workspace(cluster.library_scope("other-user"), grant, token=token,
                               expected=(403, 404), error=("forbidden", "not_found"))
    original = cluster.complete_workspace(owner, grant, token=writer)
    Cluster.validate_file(original, file_id, content)
    assert original["display_name"] == display_name
    assert_stat_matches(cluster.stat(owner, file_id, token=reader), original)
    assert cluster.read_workspace(owner, file_id, original["revision"], token=reader) == content
    Cluster.validate_absent(cluster.stat(cluster.library_scope("other-user"), file_id, token=token), file_id)
    for agent in ("writer", "research"):
        Cluster.validate_absent(cluster.stat(cluster.scope("library-user", agent), file_id), file_id)
    cluster.call(owner, "create_upload", token=token,
                 **{**arguments, "display_name": "changed name.pdf"}, expected=409, error="conflict")
    cluster.upload(owner, file_id, b"replace", display_name=display_name, token=token,
                   expected=409, error="conflict")
    cluster.upload(owner, file_id, b"replace", original["revision"], display_name=display_name,
                   token=token, expected=400, error="invalid_request")
    cluster.test_contents.append(content)

    # Repeated names and empty/binary originals remain independently selectable.
    records = [original]
    for data in (b"", bytes(range(256)) * 3):
        another_id = operation_id()
        pending, _ = cluster.upload(owner, another_id, data, display_name=display_name, token=token)
        cluster.put_workspace(pending, data, token=token)
        uploaded = cluster.complete_workspace(owner, pending, token=token)
        assert uploaded["display_name"] == display_name
        assert cluster.read_workspace(owner, another_id, uploaded["revision"], token=token) == data
        records.append(uploaded)
    after, listed = None, []
    while True:
        page = cluster.call(owner, "list", token=reader, prefix="", after=after, limit=1)
        listed.extend(page["entries"])
        if page["next_after"] is None:
            break
        assert after is None or page["next_after"] > after
        after = page["next_after"]
    assert [entry["path"] for entry in listed] == sorted(entry["path"] for entry in records)
    assert all(entry["display_name"] == display_name for entry in listed)
    cluster.call(owner, "list", prefix="reports", token=reader, expected=400, error="invalid_request")

    staged_id = operation_id()
    staged, _ = cluster.upload(owner, staged_id, b"pending library input", display_name="pending.txt", token=token)
    cluster.put_workspace(staged, b"pending library input", token=token)
    cluster.stop(kill=True)
    cluster.start()
    assert_stat_matches(cluster.stat(owner, file_id, token=reader), original)
    assert cluster.complete_workspace(owner, grant, token=token) == original
    restored = cluster.complete_workspace(owner, staged, token=token)
    assert restored["display_name"] == "pending.txt"
    assert cluster.read_workspace(owner, staged_id, restored["revision"], token=reader) == b"pending library input"
    record(report, "library names, paginated metadata, binary/empty bytes, committed receipts and pending uploads survive process loss without entering agent workspaces")

    sys.path.insert(0, str(ROOT / "python"))
    from infimount.library import InputSelection, UserLibraryClient
    from infimount.workspace import UserLibraryScope, WorkspaceScope, WorkspaceError
    library = UserLibraryClient(
        cluster.fixture.origin,
        UserLibraryScope(owner["user_issuer"], owner["tenant"], owner["user_subject"]),
        lambda: cluster.library_token, ssl_context=cluster.fixture.context,
        read_chunk_bytes=257, page_size=1,
    )
    agent_a = WorkspaceScope(**cluster.scope("library-user", "research"))
    agent_b = WorkspaceScope(**cluster.scope("library-user", "writer"))
    object_before = cluster.object_for(original["revision"])
    library_objects = {
        item["path"] for item in cluster.manifest()["objects"].values()
        if "/library/versions/" in item["path"]
    }
    selection = library.select_inputs(agent_a, {"source/report.pdf": file_id})
    restored_selection = InputSelection.from_dict(json.loads(json.dumps(selection.to_dict())))
    inputs_a = library.inputs(restored_selection, agent_scope=agent_a)
    inputs_b = library.inputs(library.select_inputs(agent_b, {"report.pdf": file_id}), agent_scope=agent_b)
    assert inputs_a.read("/source/report.pdf").content == inputs_b.read("/report.pdf").content == content
    assert [item.path for item in inputs_a.list()] == ["/source/report.pdf"]
    assert not inputs_a.stat("/" + staged_id).exists
    assert not inputs_b.stat("/source/report.pdf").exists
    assert all(secret not in json.dumps(selection.to_dict()) for secret in cluster.fixture.tokens)
    for action in (
        lambda: library.inputs(selection, agent_scope=agent_b),
        lambda: inputs_a.write("/source/report.pdf", b"tamper", expected_revision=original["revision"]),
        lambda: library.select_inputs(WorkspaceScope(**cluster.scope("another-user")), {"file": file_id}),
    ):
        try:
            action()
        except WorkspaceError as error:
            assert error.code == "forbidden"
        else:
            raise AssertionError("input selection widened owner or write authority")
    assert display_name not in object_before["path"]
    assert cluster.object_for(original["revision"]) == object_before
    assert {
        item["path"] for item in cluster.manifest()["objects"].values()
        if "/library/versions/" in item["path"]
    } == library_objects, "selecting inputs duplicated permanent objects per agent"

    deletion_id = operation_id()
    tombstone = cluster.delete_workspace(owner, file_id, original["revision"], op=deletion_id, token=token)
    assert tombstone["display_name"] == display_name
    Cluster.validate_absent(tombstone, file_id, tombstone=True)
    assert cluster.delete_workspace(owner, file_id, original["revision"], op=deletion_id, token=token) == tombstone
    assert cluster.complete_workspace(owner, grant, token=token) == original
    assert cluster.stat(owner, file_id, token=reader) == tombstone
    cluster.upload(owner, file_id, b"recreate", display_name=display_name, token=token,
                   expected=409, error="conflict")
    cluster.upload(owner, file_id, b"recreate", tombstone["revision"], display_name=display_name,
                   token=token, expected=400, error="invalid_request")
    try:
        inputs_a.read("/source/report.pdf")
    except WorkspaceError as error:
        assert error.code == "not_found"
    else:
        raise AssertionError("deleted original remained readable through an old selection")
    assert list(inputs_a.list()) == []
    cluster.stop(kill=True)
    cluster.start()
    assert cluster.stat(owner, file_id, token=reader) == tombstone
    cluster.upload(owner, file_id, b"recreate after restart", display_name=display_name, token=token,
                   expected=409, error="conflict")
    record(report, "trusted saved selections reuse one original across agents, remain read-only, and deletion permanently revokes later reads without ID resurrection")


class FilesystemSandbox:
    """Only file bytes cross this disposable sandbox-protocol fixture."""

    def __init__(self, root):
        self.root = root
        self.root.mkdir(mode=0o700)

    def local(self, path):
        assert path.startswith("/workspace/")
        relative = path.removeprefix("/workspace/")
        assert relative and all(part not in ("", ".", "..") for part in relative.split("/"))
        return self.root / relative

    def upload_files(self, files):
        responses = []
        for path, content in files:
            destination = self.local(path)
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(content)
            responses.append(SimpleNamespace(path=path, error=None))
        return responses

    def download_files(self, paths):
        return [
            SimpleNamespace(path=path, content=self.local(path).read_bytes(), error=None)
            for path in paths
        ]


def langgraph_integration(cluster, args, report):
    """Actual ToolNode graph plus production HTTPS, without a live application."""
    from importlib.metadata import PackageNotFoundError, version
    try:
        installed = version("langgraph")
    except PackageNotFoundError:
        assert not args.require_adapter, "langgraph==1.3.3 is required by --require-adapter"
        return "explicitly omitted because the optional package is not installed"
    assert installed == "1.3.3", f"unexpected LangGraph version {installed}"
    from infimount.langgraph import create_workspace_tools
    from infimount.library import UserLibraryClient
    from infimount.workspace import UserLibraryScope, WorkspaceClient, WorkspaceScope
    from langchain_core.messages import AIMessage, ToolMessage
    from langgraph.checkpoint.memory import InMemorySaver
    from langgraph.graph import END, START, MessagesState, StateGraph
    from langgraph.prebuilt import ToolNode

    owner = WorkspaceScope(**cluster.scope("graph-adapter"))
    allowed = True

    def authorized_token(scopes):
        # Synthetic application authorization. A deployed application supplies its
        # actual login and current membership decision here.
        if not allowed:
            raise PermissionError("fixture membership revoked")
        return cluster.token_for(scope=scopes)

    def token_provider():
        return authorized_token(WORKSPACE_SCOPES)

    def workspace(scope=owner):
        return WorkspaceClient(
            cluster.fixture.origin, scope, token_provider=token_provider,
            ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
        )

    library = UserLibraryClient(
        cluster.fixture.origin,
        UserLibraryScope(owner.user_issuer, owner.tenant, owner.user_subject),
        token_provider=lambda: authorized_token(LIBRARY_SCOPES),
        ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
    )
    original = library.upload("graph-source.txt", b"selected source for the real graph")
    selection = library.select_inputs(owner, {"/source.txt": original.file_id})
    selected = library.inputs(selection, agent_scope=owner)
    checkpointer = InMemorySaver()

    def graph_for(client, inputs=None):
        tools = create_workspace_tools(client, inputs=inputs)
        assert "input_write" not in {tool.name for tool in tools}
        for tool in tools:
            properties = tool.args_schema.model_json_schema()["properties"]
            assert {"scope", "token", "tenant", "agent_id", "user_subject"}.isdisjoint(properties)
        builder = StateGraph(MessagesState)
        builder.add_node("files", ToolNode(tools))
        builder.add_edge(START, "files")
        builder.add_edge("files", END)
        return builder.compile(checkpointer=checkpointer)

    async def call(graph, thread, name, arguments):
        result = await graph.ainvoke({"messages": [AIMessage(content="", tool_calls=[{
            "name": name, "args": arguments, "id": operation_id(), "type": "tool_call",
        }])]}, {"configurable": {"thread_id": thread}})
        message = next(item for item in reversed(result["messages"]) if isinstance(item, ToolMessage))
        return json.loads(message.content)

    first_client = workspace()
    first_graph = graph_for(first_client, selected)

    async def initial():
        read = await call(first_graph, "graph-session-one", "input_read", {"path": "/source.txt"})
        assert read["ok"] and read["content"] == "selected source for the real graph"
        output = await call(first_graph, "graph-session-one", "workspace_write", {
            "path": "/result.txt", "content": "durable graph output", "expected_revision": None,
        })
        assert output["ok"]
        return output["metadata"]["revision"]

    observed = asyncio.run(initial())
    cluster.stop(kill=True)
    cluster.start()
    fresh_client = workspace()
    fresh_graph = graph_for(fresh_client)

    async def resumed():
        result = await call(fresh_graph, "graph-session-two", "workspace_read", {"path": "/result.txt"})
        assert result["ok"] and result["content"] == "durable graph output"
        assert result["metadata"]["revision"] == observed
        changed = await call(fresh_graph, "graph-session-two", "workspace_write", {
            "path": "/result.txt", "content": "newer accepted output", "expected_revision": observed,
        })
        assert changed["ok"]
        stale = await call(first_graph, "graph-session-one", "workspace_write", {
            "path": "/result.txt", "content": "stale graph output", "expected_revision": observed,
        })
        assert not stale["ok"] and stale["error"] == "conflict"
        assert first_client.read("/result.txt").content == b"newer accepted output"
        foreign = graph_for(workspace(WorkspaceScope(**cluster.scope("foreign-graph-user"))))
        hidden = await call(foreign, "foreign-graph-thread", "workspace_stat", {"path": "/result.txt"})
        assert hidden["ok"] and hidden["metadata"]["exists"] is False
        assert library.read_file(original.file_id, revision=original.revision).content == b"selected source for the real graph"

    asyncio.run(resumed())
    allowed = False
    denied = asyncio.run(call(first_graph, "graph-session-one", "workspace_read", {"path": "/result.txt"}))
    assert not denied["ok"] and denied["error"] == "unauthorized"
    denied_input = asyncio.run(call(first_graph, "graph-session-one", "input_read", {"path": "/source.txt"}))
    assert not denied_input["ok"] and denied_input["error"] == "unauthorized"
    assert len(checkpointer.storage) == 3
    checkpoint_bytes = repr(checkpointer.storage).encode()
    assert PROCESS.S3_SECRET.encode() not in checkpoint_bytes
    assert all(token.encode() not in checkpoint_bytes for token in cluster.fixture.tokens)
    record(report, "actual LangGraph ToolNode reads selected input, writes via HTTPS, survives process replacement in a new thread, rejects stale writes and foreign owners, and honors revoked gateway authorization")
    return {"version": installed, "transport": "real HTTPS", "model": "none", "checkpointer": "InMemorySaver fixture"}


def deployed_probe_integration(cluster, report):
    """Keep the operator CLI's scenario on the existing real-process gate."""
    sys.path.insert(0, str(ROOT / "python"))
    from infimount.workspace import WorkspaceScope

    spec = importlib.util.spec_from_file_location(
        "workspace_deployment_probe", ROOT / "scripts/probe-workspace-deployment.py",
    )
    probe = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(probe)
    evidence = probe.run_probe(
        cluster.fixture.origin,
        owner_scope=WorkspaceScope(**cluster.scope("deployment-probe-owner")),
        foreign_user_scope=WorkspaceScope(**cluster.scope("deployment-probe-foreign")),
        second_agent_scope=WorkspaceScope(**cluster.scope("deployment-probe-owner", "second-agent")),
        token_provider=lambda: cluster.token_for(scope=WORKSPACE_SCOPES + " " + LIBRARY_SCOPES),
        ssl_context=cluster.fixture.context,
        read_chunk_bytes=cluster.config["limits"]["inline_bytes"],
    )
    if evidence["status"] != "passed":
        raise AssertionError("deployed workspace probe failed: " + json.dumps(evidence))
    record(report, "deployed CLI scenario passes through real HTTPS: pinned inputs, reconnect, stale conflicts, positively controlled owner isolation and exact-revision cleanup")
    return evidence


def deepagents_integration(cluster, report):
    """Compose the actual agent graph with production HTTPS and durable files."""
    from deepagents import create_deep_agent
    from deepagents.backends import CompositeBackend
    from infimount.deepagents import InfimountBackend, InfimountInputsBackend
    from infimount.library import InputSelection, UserLibraryClient
    from infimount.workspace import UserLibraryScope, WorkspaceClient, WorkspaceScope
    from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
    from langchain_core.messages import AIMessage, ToolMessage
    from langgraph.checkpoint.memory import InMemorySaver
    from pydantic import Field

    class ScriptedModel(FakeMessagesListChatModel):
        bound_names: list[list[str]] = Field(default_factory=list)

        def bind_tools(self, tools, **kwargs):
            self.bound_names.append([tool.name if hasattr(tool, "name") else tool["name"] for tool in tools])
            return self

        def get_num_tokens_from_messages(self, messages, tools=None):
            return 100

    owner = WorkspaceScope(**cluster.scope("deepagents-lab"))

    def workspace(scope=owner):
        return WorkspaceClient(
            cluster.fixture.origin, scope, token_provider=lambda: cluster.token_for(),
            ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
        )

    def library():
        return UserLibraryClient(
            cluster.fixture.origin, UserLibraryScope(owner.user_issuer, owner.tenant, owner.user_subject),
            token_provider=lambda: cluster.token_for(scope=LIBRARY_SCOPES),
            ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
        )

    originals = library()
    content = b"reusable original for the lab graph\n" * 12
    cluster.test_contents.extend([content, b"saved output", b"newer accepted output", b"forbidden replacement"])
    original = originals.upload("lab-source.txt", content)
    original_object = cluster.object_for(original.revision)
    selection_path = cluster.directory / "deepagents-selected-inputs.json"
    selection_path.write_text(json.dumps(originals.select_inputs(owner, {"/source.txt": original.file_id}).to_dict()))
    selection_path.chmod(0o600)

    def selected(client, scope=owner):
        saved = InputSelection.from_dict(json.loads(selection_path.read_text()))
        return client.inputs(saved, agent_scope=scope)

    models, checkpoints = [], []

    def call(name, arguments, identifier):
        return AIMessage(content="", tool_calls=[{
            "name": name, "args": arguments, "id": identifier, "type": "tool_call",
        }])

    def graph(client, responses, inputs=None):
        model, checkpoint = ScriptedModel(responses=responses), InMemorySaver()
        models.append(model)
        checkpoints.append(checkpoint)
        backend = InfimountBackend(client)
        if inputs is not None:
            backend = CompositeBackend(default=backend, routes={"/inputs/": InfimountInputsBackend(inputs)})
        return create_deep_agent(model=model, backend=backend, checkpointer=checkpoint)

    async def invoke(agent, thread, expected):
        result = await agent.ainvoke(
            {"messages": [{"role": "user", "content": "Run the deterministic lab file scenario."}]},
            {"configurable": {"thread_id": thread}},
        )
        identifiers = {identifier for identifier, _ in expected}
        outcomes = [item for item in result["messages"]
                    if isinstance(item, ToolMessage) and item.tool_call_id in identifiers]
        assert [(item.tool_call_id, item.status) for item in outcomes] == expected
        return outcomes

    first_client = workspace()
    first_graph = graph(first_client, [
        call("read_file", {"file_path": "/inputs/source.txt"}, "initial-input"),
        call("write_file", {"file_path": "/inputs/source.txt", "content": "forbidden replacement"}, "deny-input"),
        call("write_file", {"file_path": "/outputs/result.txt", "content": "saved output"}, "initial-output"),
        call("read_file", {"file_path": "/outputs/result.txt"}, "initial-read"),
        AIMessage(content="first session complete"),
        call("write_file", {"file_path": "/outputs/result.txt", "content": "stale output"}, "stale-output"),
        AIMessage(content="stale attempt complete"),
    ], selected(originals))
    initial = asyncio.run(invoke(first_graph, "deepagents-first", [
        ("initial-input", "success"), ("deny-input", "error"),
        ("initial-output", "success"), ("initial-read", "success"),
    ]))
    assert str(initial[0].content).count("reusable original for the lab graph") == 12
    assert "forbidden" in str(initial[1].content)
    assert "saved output" in str(initial[3].content)
    observed = first_client.stat("/outputs/result.txt").revision
    assert originals.read_file(original.file_id, revision=original.revision).content == content

    cluster.stop(kill=True)
    cluster.start()
    fresh_client, fresh_originals = workspace(), library()
    assert fresh_client.stat("/outputs/result.txt").revision == observed
    fresh_graph = graph(fresh_client, [
        call("read_file", {"file_path": "/inputs/source.txt"}, "restored-input"),
        call("read_file", {"file_path": "/outputs/result.txt"}, "restored-output"),
        call("edit_file", {
            "file_path": "/outputs/result.txt", "old_string": "saved output", "new_string": "newer accepted output",
        }, "fresh-edit"),
        AIMessage(content="reconstructed session complete"),
    ], selected(fresh_originals))
    resumed = asyncio.run(invoke(fresh_graph, "deepagents-new-thread", [
        ("restored-input", "success"), ("restored-output", "success"), ("fresh-edit", "success"),
    ]))
    assert str(resumed[0].content).count("reusable original for the lab graph") == 12
    assert "saved output" in str(resumed[1].content)
    current = fresh_client.read("/outputs/result.txt")
    assert current.content == b"newer accepted output" and current.metadata.revision != observed
    stale = asyncio.run(invoke(first_graph, "deepagents-first", [("stale-output", "error")]))
    assert "conflict" in str(stale[0].content)
    assert fresh_client.read("/outputs/result.txt") == current

    for label, scope in (
        ("second-agent", WorkspaceScope(**cluster.scope("deepagents-lab", "second-agent"))),
        ("foreign-user", WorkspaceScope(**cluster.scope("deepagents-foreign"))),
    ):
        inputs = None
        responses = []
        expected = []
        if label == "second-agent":
            second_selection = fresh_originals.select_inputs(scope, {"/source.txt": original.file_id})
            inputs = fresh_originals.inputs(second_selection, agent_scope=scope)
            responses.append(call("read_file", {"file_path": "/inputs/source.txt"}, "shared-original"))
            expected.append(("shared-original", "success"))
        responses.extend([
            call("write_file", {"file_path": "/outputs/control.txt", "content": label}, "own-control"),
            call("read_file", {"file_path": "/outputs/control.txt"}, "read-control"),
            call("read_file", {"file_path": "/outputs/result.txt"}, "denied-output"),
            AIMessage(content="isolation check complete"),
        ])
        outcomes = asyncio.run(invoke(graph(workspace(scope), responses, inputs), label, expected + [
            ("own-control", "success"), ("read-control", "success"), ("denied-output", "error"),
        ]))
        assert label in str(outcomes[-2].content) and "not_found" in str(outcomes[-1].content)
        if inputs is not None:
            assert str(outcomes[0].content).count("reusable original for the lab graph") == 12
    assert fresh_client.read("/outputs/result.txt") == current
    assert fresh_originals.read_file(original.file_id, revision=original.revision).content == content
    assert cluster.object_for(original.revision) == original_object
    assert [item["path"] for item in cluster.manifest()["objects"].values()
            if item["sha256"] == original.sha256] == [original_object["path"]], \
        "agent input selection duplicated the permanent original"
    for model in models:
        assert model.bound_names and all("execute" not in names for names in model.bound_names)
    for checkpoint in checkpoints:
        data = repr(checkpoint.storage).encode()
        assert PROCESS.S3_SECRET.encode() not in data
        assert all(token.encode() not in data for token in cluster.fixture.tokens)
    assert all(token not in selection_path.read_text() for token in cluster.fixture.tokens)
    record(report, "actual DeepAgents graphs reuse a read-only original and persistent output after SIGKILL with reconstructed clients, backends, selection and a fresh graph thread, reject stale output and foreign user/agent reads, and expose no shell")
    return {"factory": "create_deep_agent", "transport": "real HTTPS",
            "model": "deterministic scripted model, no model API",
            "checkpointer": "fresh InMemorySaver per graph, no chat-history persistence claim"}


def adapter_integration(cluster, args, report):
    sys.path.insert(0, str(ROOT / "python"))
    from infimount.workspace import WorkspaceClient, WorkspaceScope, WorkspaceError
    from infimount.sandbox import materialize, commit

    owner = cluster.scope("adapter")
    client = WorkspaceClient(
        cluster.fixture.origin, WorkspaceScope(**owner), token_provider=lambda: cluster.token,
        ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
    )
    first = client.write("/notes.txt", b"persistent note", expected_revision=None)
    assert client.read("/notes.txt", revision=first.revision).content == b"persistent note"
    second_session = WorkspaceClient(
        cluster.fixture.origin, WorkspaceScope(**owner), token_provider=lambda: cluster.token_for(),
        ssl_context=cluster.fixture.context, read_chunk_bytes=257, page_size=2,
    )
    assert second_session.stat("/notes.txt") == first
    sandbox = FilesystemSandbox(cluster.directory / "sandbox-files")
    snapshot = materialize(client, sandbox, ["/notes.txt", "/new-output.txt"])
    assert all(item.status in ("materialized", "absent") for item in snapshot.outcomes)
    assert sandbox.local("/workspace/notes.txt").read_bytes() == b"persistent note"
    fresh = second_session.write("/notes.txt", b"newer trusted edit", expected_revision=first.revision)
    sandbox.local("/workspace/notes.txt").write_bytes(b"stale sandbox edit")
    sandbox.upload_files([("/workspace/new-output.txt", b"sandbox generated output")])
    outcomes = commit(client, sandbox, snapshot, ["/notes.txt", "/new-output.txt"])
    assert [(item.status, item.error) for item in outcomes] == [("error", "conflict"), ("committed", None)]
    assert client.read("/notes.txt").metadata.revision == fresh.revision
    assert client.read("/new-output.txt").content == b"sandbox generated output"
    # Replaying the same snapshot and output reuses the same operation IDs.
    replay = commit(client, sandbox, snapshot, ["/notes.txt", "/new-output.txt"])
    assert [(item.status, item.error, item.revision, item.operation_id) for item in replay] == [
        (item.status, item.error, item.revision, item.operation_id) for item in outcomes
    ]
    other = WorkspaceClient(
        cluster.fixture.origin, WorkspaceScope(**cluster.scope("other-adapter")),
        token_provider=lambda: cluster.token, ssl_context=cluster.fixture.context,
        read_chunk_bytes=257,
    )
    try:
        commit(other, sandbox, snapshot, ["/new-output.txt"])
    except WorkspaceError as error:
        assert error.code == "forbidden"
    else:
        raise AssertionError("sandbox manifest was accepted for another user")
    for path in sandbox.root.rglob("*"):
        if path.is_file():
            content = path.read_bytes()
            assert all(token.encode() not in content for token in cluster.fixture.tokens)
            assert PROCESS.S3_SECRET.encode() not in content
    record(report, "real scoped Python clients resume sessions and commit sandbox outputs with stale-base conflicts and no credentials in files")
    graph = langgraph_integration(cluster, args, report)

    from importlib.metadata import PackageNotFoundError, version
    try:
        installed = version("deepagents")
    except PackageNotFoundError:
        assert not args.require_adapter, f"deepagents=={args.deepagents_version} is required by --require-adapter"
        return {"workspace_client": "real HTTPS", "sandbox": "filesystem protocol fixture",
                "deepagents": "explicitly omitted because the optional package is not installed",
                "langgraph": graph}
    assert installed == args.deepagents_version, f"unexpected DeepAgents version {installed}, expected {args.deepagents_version}"
    deepagents_graph = deepagents_integration(cluster, report)
    return {"workspace_client": "real HTTPS", "sandbox": "filesystem protocol fixture",
            "deepagents": installed, "deepagents_graph": deepagents_graph, "langgraph": graph}


def safe_logs(cluster):
    return SQLITE.safe_logs(cluster)


def assert_redacted(cluster):
    logs = "\n".join(
        service.log.read_text(errors="replace")
        for service in cluster.services.values() if service.log.exists()
    )
    for secret in [*cluster.fixture.tokens, PROCESS.S3_SECRET, cluster.webhook.secret]:
        assert secret not in logs, "workspace audit exposed a credential"
    for content in cluster.test_contents:
        if len(content) >= 16:
            assert content.decode(errors="replace") not in logs, "workspace audit exposed file content"


def run_backend(args, report, *, admin_url=None):
    mode = "postgresql" if admin_url else "sqlite"
    with tempfile.TemporaryDirectory(prefix="infimount-workspace-" + mode + "-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url=admin_url)
        results = []
        try:
            assert cluster.config["grants"] == [], "workspace-only fixture accidentally granted artifact authority"
            cluster.start()
            scope_isolation(cluster, results)
            authority(cluster, results)
            canonical_paths(cluster, results)
            pagination_and_empty_files(cluster, results)
            competing_commits(cluster, results)
            delete_upload_operation_collisions(cluster, results)
            operation_replay_and_tombstones(cluster, results)
            hierarchy_conflicts(cluster, results)
            restart_and_pending_upload(cluster, results)
            user_library_metadata(cluster, results)
            user_library(cluster, results)
            adapter = adapter_integration(cluster, args, results)
            adapter["deployment_probe"] = deployed_probe_integration(cluster, results)
            assert_redacted(cluster)
            record(results, "workspace successes and denials keep OAuth credentials and file contents out of audit logs")
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()
        report.extend(f"{mode}: {message}" for message in results)
        return adapter


def artifact_guard_and_retention(args, report, *, admin_url=None):
    mode = "postgresql" if admin_url else "sqlite"
    with tempfile.TemporaryDirectory(prefix="infimount-workspace-private-" + mode + "-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url=admin_url, broad_artifacts=True)
        try:
            cluster.start()
            scope = cluster.scope()
            current, _, _ = cluster.write_workspace(scope, "keep.txt", b"current workspace head must survive")
            obj = cluster.object_for(current["revision"])
            canonical = "/" + cluster.storage_name + "/" + obj["path"]
            endpoint = cluster.endpoints["a"]
            for tool, arguments in (
                ("stat_path", {"path": canonical}),
                ("read_file", {"path": canonical}),
                ("create_download", {"path": canonical}),
                ("create_upload", {"path": canonical + "-intruder", "size": 1,
                                   "sha256": digest(b"x"), "mode": "proxy"}),
            ):
                result = endpoint.tool(cluster.token, tool, arguments, error=True)
                assert result["error"] in ("not_found", "forbidden"), (tool, result)
            endpoint.tool(cluster.token, "write_file", {
                "path": "/" + cluster.storage_name + "/tenants/control/expiry.txt",
                "content": base64.b64encode(b"ordinary expiring artifact").decode(), "encoding": "base64",
            })
            control = next(
                row for row in cluster.manifest()["objects"].values()
                if row["path"] == "tenants/control/expiry.txt"
            )
            assert control["expires_at"] is not None
            SHARED.eventually(
                lambda: cluster.version_absent(control["path"], control["version"]),
                "ordinary retention did not run", timeout=20,
            )
            assert_stat_matches(cluster.stat(scope, "keep.txt"), current)
            assert cluster.read_workspace(scope, "keep.txt") == b"current workspace head must survive"
            assert cluster.read_backend(obj["path"], obj["version"]) == b"current workspace head must survive"
            record(report, f"{mode}: broad artifact grants cannot access workspace revisions, while current heads survive active retention")
            assert_redacted(cluster)
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()


def postgres_replacement(args, admin_url, report):
    with tempfile.TemporaryDirectory(prefix="infimount-workspace-sqlite-to-pg-") as temporary:
        cluster = Cluster(args, Path(temporary))
        try:
            cluster.start()
            scope = cluster.scope("migration")
            old, old_grant, old_arguments = cluster.write_workspace(scope, "keep.txt", b"before replacement")
            current, _, _ = cluster.write_workspace(scope, "keep.txt", b"current bytes", old["revision"])
            removed, _, _ = cluster.write_workspace(scope, "deleted.txt", b"remove before replacement")
            deletion_id = operation_id()
            tombstone = cluster.delete_workspace(scope, "deleted.txt", removed["revision"], op=deletion_id)
            pending, _ = cluster.upload(scope, "pending.txt", b"ready for database replacement")
            cluster.put_workspace(pending, b"ready for database replacement")
            library_owner = cluster.library_scope("migration")
            library_id = operation_id()
            library_grant, library_arguments = cluster.upload(
                library_owner, library_id, b"library before migration",
                display_name="migration input.txt", token=cluster.library_token,
            )
            cluster.put_workspace(library_grant, b"library before migration", token=cluster.library_token)
            library_head = cluster.complete_workspace(library_owner, library_grant, token=cluster.library_token)
            removed_id = operation_id()
            removed_grant, _ = cluster.upload(
                library_owner, removed_id, b"deleted library before migration",
                display_name="deleted input.txt", token=cluster.library_token,
            )
            cluster.put_workspace(removed_grant, b"deleted library before migration", token=cluster.library_token)
            removed_head = cluster.complete_workspace(library_owner, removed_grant, token=cluster.library_token)
            library_tombstone = cluster.delete_workspace(
                library_owner, removed_id, removed_head["revision"], token=cluster.library_token,
            )
            library_pending_id = operation_id()
            library_pending, _ = cluster.upload(
                library_owner, library_pending_id, b"library pending migration",
                display_name="pending input.txt", token=cluster.library_token,
            )
            cluster.put_workspace(library_pending, b"library pending migration", token=cluster.library_token)
            cluster.stop()
            cluster.use_postgres(admin_url)
            SQLITE.cli(cluster)
            cluster.start()
            assert_stat_matches(cluster.stat(scope, "keep.txt"), current)
            assert cluster.read_workspace(scope, "keep.txt") == b"current bytes"
            assert cluster.stat(scope, "deleted.txt") == tombstone
            assert cluster.complete_workspace(scope, old_grant) == old
            replay = cluster.call(scope, "create_upload", **old_arguments)
            assert replay["state"] == "committed" and replay["revision"] == old["revision"]
            assert cluster.delete_workspace(scope, "deleted.txt", removed["revision"], op=deletion_id) == tombstone
            cluster.complete_workspace(scope, pending)
            assert cluster.read_workspace(scope, "pending.txt") == b"ready for database replacement"
            recreated, _, _ = cluster.write_workspace(scope, "deleted.txt", b"recreated", tombstone["revision"])
            cluster.conflicting_write(scope, "deleted.txt", b"stale", removed["revision"])
            assert_stat_matches(cluster.stat(scope, "deleted.txt"), recreated)
            assert_stat_matches(cluster.stat(library_owner, library_id, token=cluster.library_token), library_head)
            assert cluster.read_workspace(
                library_owner, library_id, library_head["revision"], token=cluster.library_token,
            ) == b"library before migration"
            assert cluster.stat(library_owner, removed_id, token=cluster.library_token) == library_tombstone
            library_replay = cluster.call(library_owner, "create_upload", token=cluster.library_token,
                                          **library_arguments)
            assert library_replay["display_name"] == library_head["display_name"]
            assert library_replay["revision"] == library_head["revision"]
            library_completed = cluster.complete_workspace(library_owner, library_pending, token=cluster.library_token)
            assert library_completed["display_name"] == "pending input.txt"
            assert cluster.read_workspace(library_owner, library_pending_id, token=cluster.library_token) == b"library pending migration"
            cluster.upload(library_owner, removed_id, b"recreate", display_name="deleted input.txt",
                           token=cluster.library_token, expected=409, error="conflict")
            record(report, "offline SQLite-to-PostgreSQL replacement preserves heads, tombstones, durable operation replay and pending workspace writes")
            record(report, "offline replacement preserves user-library ownership, original names, immutable IDs, deletion and pending uploads")
            assert_redacted(cluster)
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--sqlite-only", action="store_true",
                        help="explicitly omit PostgreSQL backend and offline replacement qualification")
    parser.add_argument("--require-adapter", action="store_true",
                        help="require pinned DeepAgents and LangGraph graphs over production HTTPS")
    parser.add_argument("--deepagents-version", choices=("0.7.15", "0.7.49"), default="0.7.49",
                        help="exact DeepAgents version to qualify when its optional adapter is installed")
    parser.add_argument("--require-no-egress", action="store_true")
    args = parser.parse_args()
    args.image = None
    assert Path(args.binary).is_file(), "the production executable is required"
    admin_url = (os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_URL")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_DSN")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_URL")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_DSN"))
    if not args.sqlite_only:
        assert admin_url, "real PostgreSQL is required; configure INFIMOUNT_TEST_POSTGRES_URL or select --sqlite-only"
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    report = []
    adapters = {"sqlite": run_backend(args, report)}
    artifact_guard_and_retention(args, report)
    if not args.sqlite_only:
        adapters["postgresql"] = run_backend(args, report, admin_url=admin_url)
        artifact_guard_and_retention(args, report, admin_url=admin_url)
        postgres_replacement(args, admin_url, report)
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
        record(report, "workspace qualification runs with OS-enforced external egress denial")
    evidence = {
        "target": "one production service process with concurrent HTTPS callers and crash/restart",
        "backends": ["SQLite"] if args.sqlite_only else ["SQLite", "PostgreSQL"],
        "passed": report,
        "adapters": adapters,
        "postgres_replacement": "explicitly omitted by --sqlite-only" if args.sqlite_only else "real disposable PostgreSQL",
        "external_egress_denied": args.require_no_egress,
        "fixture_scope": "private-CA OAuth and versioned Moto S3, no presigned signature or multi-replica qualification",
        "deployment_scope": "no live consuming application, production Keycloak, or external sandbox deployment is claimed",
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"Workspace process acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
