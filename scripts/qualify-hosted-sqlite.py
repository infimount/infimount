#!/usr/bin/env python3
"""Qualify bundled SQLite through the production hosted executable.

The service uses one process and durable local Linux staging. Existing HTTPS,
OIDC, versioned Moto S3 and webhook fixtures exercise real HTTP requests and
injected crashes. They do not qualify presigned signature enforcement. The
full suite also requires disposable real PostgreSQL for offline replacement.
--sqlite-only explicitly omits that replacement coverage for offline packaging
checks. History seeding is fixture-only and never claims provider bytes exist.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import copy
import hashlib
import http.client
import importlib.util
import json
import logging
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location("hosted_postgres_fixtures", ROOT / "scripts/qualify-hosted-postgres.py")
PG = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PG)
SHARED, PROCESS = PG.SHARED, PG.PROCESS
TABLES = (("grants", "id"), ("reservations", "id"), ("objects", "object_key"),
          ("receipts", "id"), ("cursors", "id"), ("events", "id"))
CAPACITIES = {"max_objects": 1000000, "max_receipts": 100000, "max_events": 100000}
USAGE_FIELDS = ("reservation_count", "reserved_bytes", "pending_uploads", "object_count", "receipt_count",
                "event_count", "cursor_count", "active_grant_count", "completed_grant_count")


def record(report, message):
    report.append(message)
    print("PASS " + message, flush=True)


class Cluster(SHARED.Cluster):
    def __init__(self, args, directory, *, legacy=False, limits=None):
        self.postgres = None
        super().__init__(args, directory, PROCESS, limits)
        # The B client is a concurrent caller of A. Its unused process retains
        # a separate listener for exclusive-root startup rejection.
        self.endpoints["b"] = self.endpoints["a"]
        self.legacy_state = copy.deepcopy(self.config["state"])
        self.sqlite_file = self.state / "state.sqlite3"
        self.connection_file = self.directory / "postgres-url"
        if not legacy:
            self.use_sqlite()

    def sqlite_config(self):
        state = copy.deepcopy(self.legacy_state)
        state.update(mode="sqlite", capacities=copy.deepcopy(CAPACITIES))
        return state

    def configure_state(self, state):
        self.config["state"] = copy.deepcopy(state)
        for service in self.services.values():
            service.config["state"] = copy.deepcopy(state)

    def use_sqlite(self):
        self.configure_state(self.sqlite_config())

    def use_postgres(self, admin_url):
        assert self.postgres is None
        self.postgres = PG.Database(admin_url)
        self.connection_file.write_text(self.postgres.url)
        self.connection_file.chmod(0o600)
        state = self.sqlite_config()
        state.update(mode="postgres", connection={"kind": "file", "path": str(self.connection_file)})
        self.configure_state(state)

    def start(self, names=("a",)):
        super().start(names)

    def stop(self, names=("a",), kill=False):
        super().stop(names, kill)

    @contextlib.contextmanager
    def sqlite(self, *, write=False):
        assert self.sqlite_file.is_file(), "fixture must not create a missing production database"
        if write:
            assert all(service.process is None for service in self.services.values()), "fixture edits require a stopped service"
        mode = "rw" if write else "ro"
        connection = sqlite3.connect(self.sqlite_file.as_uri() + "?mode=" + mode, uri=True, timeout=5)
        try:
            connection.row_factory = sqlite3.Row
            yield connection
            if write:
                connection.commit()
        finally:
            connection.close()

    def manifest(self):
        mode = self.config["state"]["mode"]
        if mode == "shared_filesystem":
            return super().manifest()
        if mode == "postgres":
            fields = ["'fingerprint',m.fingerprint", "'initialized',m.initialized",
                      "'cursor_key',encode(m.cursor_key,'hex')"]
            for table, key in TABLES:
                fields.append(f"'{table}',(SELECT coalesce(jsonb_object_agg({key},payload),'{{}}'::jsonb) "
                              f"FROM infimount_state.{table})")
            totals = ",".join(f"'{name}',m.{name}" for name in USAGE_FIELDS)
            fields.append("'accounting',jsonb_build_object('totals',jsonb_build_object(" + totals + "),"
                          "'principals',(SELECT coalesce(jsonb_object_agg(owner,to_jsonb(p)-'owner'),'{}'::jsonb) "
                          "FROM infimount_state.principal_usage p),"
                          "'quotas',(SELECT coalesce(jsonb_agg(to_jsonb(q) ORDER BY storage_id,prefix_key),'[]'::jsonb) "
                          "FROM infimount_state.quota_usage q))")
            return self.postgres.json("SELECT jsonb_build_object(" + ",".join(fields)
                                      + ") FROM infimount_state.metadata m WHERE singleton")
        return self.sqlite_manifest()

    def sqlite_manifest(self):
        with self.sqlite() as connection:
            connection.execute("BEGIN")
            metadata = connection.execute("SELECT * FROM infimount_metadata WHERE singleton=1").fetchone()
            assert metadata, "SQLite fixture has no initialized metadata record"
            document = {"fingerprint": metadata["fingerprint"], "initialized": bool(metadata["initialized"]),
                        "cursor_key": bytes(metadata["cursor_key"]).hex()}
            for table, key in TABLES:
                document[table] = {row[key]: json.loads(row["payload"]) for row in connection.execute(
                    f"SELECT {key},payload FROM infimount_{table}")}
            document["accounting"] = {
                "totals": {name: metadata[name] for name in USAGE_FIELDS},
                "principals": {row["owner"]: {key: row[key] for key in row.keys() if key != "owner"}
                               for row in connection.execute("SELECT * FROM infimount_principal_usage")},
                "quotas": [dict(row) for row in connection.execute("SELECT * FROM infimount_quota_usage ORDER BY storage_id,prefix_key")],
            }
            return document

    def close(self):
        try:
            super().close()
        finally:
            if self.postgres:
                self.postgres.close()


def secrets(cluster):
    values = [cluster.token, cluster.peer_token, cluster.webhook.secret, PROCESS.S3_SECRET]
    if cluster.postgres:
        values.extend((cluster.postgres.url, cluster.postgres.admin_url))
        password = urllib.parse.urlsplit(cluster.postgres.url).password
        if password and len(password) > 4:
            values.append(urllib.parse.unquote(password))
    return values


def safe_logs(cluster):
    logs = "\n".join(service.log.read_text(errors="replace") for service in cluster.services.values() if service.log.exists())
    for value in secrets(cluster):
        logs = logs.replace(value, "[redacted]")
    return re.sub(r"eyJ[A-Za-z0-9_.-]+", "[redacted JWT]", logs)


def cli(cluster, config=None, *, success=True, expected_error=None):
    path = cluster.directory / "offline-config.json"
    settings = copy.deepcopy(config or cluster.config)
    settings["listen"] = cluster.services["a"].config["listen"]
    path.write_text(json.dumps(settings))
    path.chmod(0o600)
    result = subprocess.run([str(Path(cluster.args.binary).resolve()), "migrate-state", "--config", str(path)],
                            capture_output=True, text=True, timeout=90)
    text = result.stdout + result.stderr
    for value in secrets(cluster):
        assert value not in text, "migration exposed a qualification credential"
    assert (result.returncode == 0) == success, "offline migration returned an unexpected status: " + result.stderr[-1200:]
    if expected_error:
        assert expected_error in result.stderr, "offline migration failed for an unrelated reason: " + result.stderr[-1200:]
    return result


def cursor_single_use(cluster, report):
    for number in range(4):
        cluster.write("a", f"cursor-race/{number}.txt", str(number).encode())
    first = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "cursor-race", "limit": 1})
    cursor = first["next_cursor"]
    assert cursor
    barrier = threading.Barrier(2, timeout=5)

    def consume(_):
        barrier.wait()
        response = cluster.endpoints["a"].rpc(cluster.token, "tools/call", {
            "name": "list_dir", "arguments": {"path": SHARED.TENANT_PATH + "cursor-race", "limit": 1, "cursor": cursor}})
        assert "error" not in response
        return response["result"]

    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(consume, range(2)))
    successes = [value["structuredContent"] for value in responses if not value.get("isError", False)]
    failures = [value["structuredContent"] for value in responses if value.get("isError", False)]
    assert len(successes) == 1 and failures == [{"error": "not_found"}], "concurrent callers consumed one cursor revision twice"
    assert successes[0]["entries"]
    record(report, "racing listing calls consume one owner-bound cursor revision exactly once")


def file_safety(cluster, report):
    cluster.stop()
    before = cluster.manifest()
    saved = cluster.state / "fixture-saved.sqlite3"
    cluster.sqlite_file.rename(saved)
    try:
        SHARED.expected_startup_failure(cluster, "a")
        assert not cluster.sqlite_file.exists(), "missing bound database was recreated as empty accounting"
    finally:
        saved.rename(cluster.sqlite_file)
    assert cluster.manifest() == before
    record(report, "an active SQLite binding refuses a missing database without recreating empty accounting")

    cluster.sqlite_file.rename(saved)
    try:
        cluster.sqlite_file.touch(mode=0o600)
        SHARED.expected_startup_failure(cluster, "a")
        assert cluster.sqlite_file.stat().st_size == 0, "invalid bound database was silently initialized"
    finally:
        cluster.sqlite_file.unlink(missing_ok=True)
        saved.rename(cluster.sqlite_file)
    assert cluster.manifest() == before
    record(report, "an active SQLite binding refuses an empty replacement database without changing it")

    marker_path = cluster.state / "sqlite-state.json"
    marker_bytes = marker_path.read_bytes()
    marker = json.loads(marker_bytes)
    marker["binding"] = str(uuid.uuid4())
    try:
        marker_path.write_text(json.dumps(marker))
        SHARED.expected_startup_failure(cluster, "a")
    finally:
        marker_path.write_bytes(marker_bytes)
    assert cluster.manifest() == before
    record(report, "SQLite rejects a marker/database binding mismatch without resetting metadata")

    sentinel = cluster.directory / "outside-state-sentinel"
    sentinel.write_bytes(b"must not be opened, truncated, checkpointed or overwritten")
    sentinel.chmod(0o600)
    original = sentinel.read_bytes()
    for suffix in ("", "-wal", "-shm", "-journal"):
        path = Path(str(cluster.sqlite_file) + suffix)
        backup = path.with_name(path.name + ".fixture-saved")
        if path.exists():
            path.rename(backup)
        try:
            for kind in ("symlink", "hardlink"):
                if kind == "symlink":
                    path.symlink_to(sentinel)
                else:
                    os.link(sentinel, path)
                try:
                    SHARED.expected_startup_failure(cluster, "a")
                    assert sentinel.read_bytes() == original, f"SQLite {kind} {suffix} altered outside-root bytes"
                finally:
                    path.unlink(missing_ok=True)
        finally:
            if backup.exists():
                backup.rename(path)
    assert cluster.manifest() == before
    cluster.start()
    record(report, "SQLite database and journal sidecar symlinks/hardlinks fail closed without touching outside-root bytes")


def bootstrap(args, report):
    with tempfile.TemporaryDirectory(prefix="infimount-sqlite-bootstrap-") as temporary:
        cluster = Cluster(args, Path(temporary))
        try:
            cluster.client.put_object(Bucket=cluster.bucket, Key="tenants/unmanaged/existing.bin", Body=b"existing")
            SHARED.expected_startup_failure(cluster, "a")
            assert cluster.read_backend("tenants/unmanaged/existing.bin") == b"existing"
            document = cluster.manifest()
            assert not document["initialized"] and not document["objects"]
            record(report, "fresh SQLite accounting refuses a populated provider namespace without assuming zero usage")
        finally:
            cluster.close()


def run_transfers(args, report):
    with tempfile.TemporaryDirectory(prefix="infimount-sqlite-process-") as temporary:
        cluster = Cluster(args, Path(temporary))
        try:
            cluster.start()
            PG.single_replica_transfers(cluster, report)
            PG.partial_upload(cluster, report)
            cursor_single_use(cluster, report)
            for scenario in (SHARED.quotas, SHARED.crash_recovery, SHARED.retention, SHARED.events):
                evidence = []
                scenario(cluster, evidence)
                for line in evidence:
                    line = line.replace("across replicas and principals", "across requests and principals")
                    line = line.replace("concurrent replicas", "concurrent requests")
                    line = line.replace("replica replacement", "process replacement")
                    record(report, line)
            file_safety(cluster, report)
            logs = "\n".join(service.log.read_text(errors="replace") for service in cluster.services.values() if service.log.exists())
            for value in secrets(cluster):
                assert value not in logs, "a qualification credential escaped into service logs"
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()


def pending_transfers(cluster):
    """Leave actual production work at the boundaries an offline import must preserve."""
    cluster.write("a", "migration/published.bin", b"published")
    cluster.write("a", "migration/another.bin", b"another")
    cluster.write("a", "bytes/migrated-quota.bin", b"12345678")
    cursor = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "migration", "limit": 1})["next_cursor"]
    assert cursor
    ready = cluster.upload("a", "migration/ready.bin", b"ready")
    cluster.put("a", ready, b"ready")
    download = cluster.tool("a", "create_download", {"path": SHARED.TENANT_PATH + "migration/published.bin", "mode": "proxy"})
    publishing = cluster.upload("a", "migration/accepted.bin", b"accepted")
    cluster.put("a", publishing, b"accepted")
    cluster.storage.hold_key = "tenants/migration/accepted.bin"
    cluster.storage.published.clear()
    cluster.storage.release.clear()
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(cluster.complete, "a", publishing)
        assert cluster.storage.published.wait(timeout=15), "migration fixture did not reach accepted publication"
        cluster.stop(kill=True)
        cluster.storage.hold_key = None
        cluster.storage.release.set()
        with contextlib.suppress(AssertionError, OSError, http.client.HTTPException):
            pending.result(timeout=10)
    document = cluster.manifest()
    assert document["reservations"][publishing["upload_id"]]["phase"] == "publishing"
    return {"cursor": cursor, "ready": ready, "download": download, "publishing": publishing, "document": document}


def same_records(before, after):
    for field, _ in TABLES:
        assert before[field] == after[field], "migration changed " + field
    key = before["cursor_key"]
    if isinstance(key, list):
        key = bytes(key).hex()
    assert key == after["cursor_key"], "migration replaced the cursor encryption key"
    if "accounting" in before:
        assert before["accounting"] == after["accounting"], "migration changed durable quota and staging accounting"


def finish_migrated(cluster, pending):
    cluster.start()
    denied = cluster.tool("a", "create_upload", {
        "path": SHARED.TENANT_PATH + "bytes/overspend.bin", "size": 1,
        "sha256": cluster.module.sha(b"x"), "mode": "proxy"}, error=True)
    assert denied == {"error": "limit_exceeded"}, "migration freed committed tenant quota"
    cursor = pending["cursor"]
    denied = cluster.endpoints["a"].tool(cluster.peer_token, "list_dir", {
        "path": SHARED.TENANT_PATH + "migration", "limit": 1, "cursor": cursor}, error=True)
    assert denied == {"error": "not_found"}
    page = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "migration", "limit": 1, "cursor": cursor})
    assert page["entries"], "migration lost owner-bound cursor continuation"
    denied = cluster.tool("a", "list_dir", {
        "path": SHARED.TENANT_PATH + "migration", "limit": 1, "cursor": cursor}, error=True)
    assert denied == {"error": "not_found"}, "migration revived a consumed cursor revision"
    denied = cluster.endpoints["a"].tool(cluster.peer_token, "complete_upload", {"id": pending["ready"]["upload_id"]}, error=True)
    assert denied == {"error": "not_found"}
    SHARED.validate_receipt(cluster.complete("a", pending["ready"]), b"ready")
    SHARED.validate_receipt(cluster.complete("a", pending["publishing"]), b"accepted")
    status, _, body = cluster.endpoints["a"].request("GET", pending["download"]["url"], cluster.token)
    assert status == 200 and body == b"published"
    assert cluster.endpoints["a"].request("GET", pending["download"]["url"], cluster.token)[0] == 404
    key = "tenants/migration/accepted.bin"
    versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
    assert len([row for row in versions if row["Key"] == key]) == 1
    assert len(cluster.events(key)) == 1
    SHARED.eventually(lambda: pending["download"]["download_id"] not in cluster.manifest()["reservations"],
                      "migrated download did not release its stage")
    cluster.stop()


def filesystem_migration(args, report):
    with tempfile.TemporaryDirectory(prefix="infimount-sqlite-migration-") as temporary:
        cluster = Cluster(args, Path(temporary), legacy=True)
        try:
            cluster.start()
            pending = pending_transfers(cluster)
            source = (cluster.state / "state.json").read_bytes()
            cluster.use_sqlite()
            SHARED.expected_startup_failure(cluster, "a")
            cli(cluster)
            archive = cluster.state / "state.pre-sqlite.json"
            marker_path = cluster.state / "sqlite-state.json"
            assert not (cluster.state / "state.json").exists() and archive.read_bytes() == source
            imported = cluster.manifest()
            same_records(pending["document"], imported)
            record(report, "offline filesystem-to-SQLite import preserves completed, ready and accepted-publication state atomically")

            marker = json.loads(marker_path.read_text())
            marker["phase"] = "migrating"
            marker_path.write_text(json.dumps(marker))
            SHARED.expected_startup_failure(cluster, "a")
            archive.write_bytes(source + b"\n")
            cli(cluster, success=False, expected_error="migration source changed")
            assert cluster.manifest() == imported
            archive.write_bytes(source)
            cli(cluster)
            assert cluster.manifest() == imported
            record(report, "SQLite pending migration refuses serving, detects source changes and replays a committed import once")

            # A real crash can leave the retired source and durable marker
            # before the target database has been created or imported.
            marker["phase"] = "migrating"
            marker_path.write_text(json.dumps(marker))
            for suffix in ("", "-wal", "-shm", "-journal"):
                Path(str(cluster.sqlite_file) + suffix).unlink(missing_ok=True)
            cli(cluster)
            assert cluster.manifest() == imported
            record(report, "SQLite import resumes after source retirement but before target database creation")

            saved = copy.deepcopy(cluster.services["b"].config)
            cluster.services["b"].config["state"] = copy.deepcopy(cluster.legacy_state)
            SHARED.expected_startup_failure(cluster, "b")
            cluster.services["b"].config = saved
            assert not (cluster.state / "state.json").exists()
            record(report, "legacy filesystem mode stays fenced after SQLite migration")

            finish_migrated(cluster, pending)
            completed = cluster.manifest()
            cli(cluster)
            assert cluster.manifest() == completed
            record(report, "SQLite-migrated transfers preserve ownership, single use and idempotent replay after stage cleanup")
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()


def busy_filesystem_migration(args, report):
    with tempfile.TemporaryDirectory(prefix="infimount-sqlite-busy-") as temporary:
        cluster = Cluster(args, Path(temporary), legacy=True)
        connection = None
        try:
            cluster.start()
            content = b"x" * 2048
            grant = cluster.upload("a", "migration/busy.bin", content)
            connection = http.client.HTTPConnection("127.0.0.1", cluster.ports["a"], timeout=5)
            connection.putrequest("PUT", urllib.parse.urlsplit(grant["url"]).path, skip_host=True)
            connection.putheader("Host", urllib.parse.urlsplit(cluster.fixture.origin).netloc)
            connection.putheader("Authorization", "Bearer " + cluster.token)
            connection.putheader("Content-Type", "application/octet-stream")
            connection.putheader("Content-Length", str(len(content)))
            connection.endheaders()
            connection.send(content[:512])
            stage = cluster.state / "staging" / grant["upload_id"]
            SHARED.eventually(lambda: stage.exists() and stage.stat().st_size == 512, "old worker did not acquire its stage")
            config = copy.deepcopy(cluster.config)
            config["state"] = cluster.sqlite_config()
            cli(cluster, config, success=False, expected_error="stop all transfers")
            assert not (cluster.state / "sqlite-state.json").exists(), "failed migration stranded an immutable source hash"
            assert (cluster.state / "state.json").exists()
            connection.send(content[512:])
            response = connection.getresponse()
            assert response.status == 200
            response.read()
            connection.close()
            connection = None
            cluster.stop()
            cluster.use_sqlite()
            cli(cluster)
            cluster.start()
            SHARED.validate_receipt(cluster.complete("a", grant), content)
            record(report, "filesystem-to-SQLite migration refuses a live stage worker before recording its source hash")
        finally:
            if connection:
                connection.close()
            cluster.close()


def postgres_replacement(args, admin_url, report):
    with tempfile.TemporaryDirectory(prefix="infimount-sqlite-to-pg-") as temporary:
        cluster = Cluster(args, Path(temporary))
        try:
            cluster.start()
            source_config = copy.deepcopy(cluster.config)
            cluster.use_postgres(admin_url)
            target_config = copy.deepcopy(cluster.config)
            cli(cluster, success=False)
            assert not (cluster.state / "postgres-state.json").exists()
            assert not (cluster.state / "state.sqlite-export.jsonl").exists()
            assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200
            assert cluster.postgres.run("SELECT to_regnamespace('infimount_state') IS NULL") == "t"
            cluster.configure_state(source_config["state"])
            record(report, "SQLite-to-PostgreSQL migration refuses a live source without fencing or exporting it")

            cluster.stop()
            unchanged = cluster.sqlite_manifest()
            cluster.configure_state(target_config["state"])
            name, saved_name = cluster.postgres.name, cluster.postgres.name + "_saved"
            cluster.postgres.run(f'ALTER DATABASE "{name}" RENAME TO "{saved_name}"', admin=True)
            try:
                cli(cluster, success=False)
                assert cluster.sqlite_manifest() == unchanged
                assert not (cluster.state / "postgres-state.json").exists(), "unreachable target prematurely fenced SQLite"
            finally:
                cluster.postgres.run(f'ALTER DATABASE "{saved_name}" RENAME TO "{name}"', admin=True)
            cluster.configure_state(source_config["state"])
            cluster.start()
            cluster.write("a", "migration/source-still-usable.bin", b"after failed preflight")
            record(report, "an unavailable PostgreSQL target leaves SQLite serving, and later source writes remain migratable")
            pending = pending_transfers(cluster)
            original = cluster.sqlite_manifest()
            cluster.configure_state(target_config["state"])
            cli(cluster)
            imported = cluster.manifest()
            same_records(original, imported)
            record(report, "SQLite-to-PostgreSQL migration survives an unavailable target and preserves every durable record")

            marker_path = cluster.state / "postgres-state.json"
            export_path = cluster.state / "state.sqlite-export.jsonl"
            source = export_path.read_bytes()
            marker = json.loads(marker_path.read_text())
            marker["phase"] = "migrating"
            marker_path.write_text(json.dumps(marker))
            SHARED.expected_startup_failure(cluster, "a")
            # Retain valid JSONL and the same decoded records. A different
            # byte sequence must fail the recorded immutable source hash.
            assert b"\n" in source
            export_path.write_bytes(source.replace(b"\n", b" \n", 1))
            cli(cluster, success=False, expected_error="recorded source hash")
            assert cluster.manifest() == imported
            export_path.write_bytes(source)
            cli(cluster)
            assert cluster.manifest() == imported
            record(report, "PostgreSQL replacement binds the exact SQLite export and idempotently replays a committed import")

            wrong = PG.Database(admin_url)
            try:
                cluster.connection_file.write_text(wrong.url)
                cli(cluster, success=False)
                assert wrong.run("SELECT to_regnamespace('infimount_state') IS NULL") == "t"
            finally:
                cluster.connection_file.write_text(cluster.postgres.url)
                wrong.close()
            assert cluster.manifest() == imported
            record(report, "a changed PostgreSQL replacement target is refused before initializing unrelated accounting")

            settings = copy.deepcopy(cluster.services["b"].config)
            cluster.services["b"].config["state"] = copy.deepcopy(source_config["state"])
            SHARED.expected_startup_failure(cluster, "b")
            cluster.services["b"].config = settings
            assert cluster.sqlite_manifest() == original
            record(report, "the previous SQLite backend cannot restart after PostgreSQL replacement")

            finish_migrated(cluster, pending)
            completed = cluster.manifest()
            source_db = cluster.sqlite_file.with_name("fixture-retired-source.sqlite3")
            cluster.sqlite_file.rename(source_db)
            try:
                cli(cluster)
                assert cluster.manifest() == completed
            finally:
                source_db.rename(cluster.sqlite_file)
            record(report, "replacement preserves transfer ownership and single use, and completed replay needs no retired SQLite database")

            cluster.postgres.run(f'ALTER DATABASE "{name}" RENAME TO "{saved_name}"', admin=True)
            try:
                SHARED.expected_startup_failure(cluster, "a")
                assert cluster.postgres.run("SELECT count(*) FROM pg_database WHERE datname=" + PG.literal(name), admin=True) == "0"
            finally:
                cluster.postgres.run(f'ALTER DATABASE "{saved_name}" RENAME TO "{name}"', admin=True)
            assert cluster.manifest() == completed
            record(report, "an unavailable active PostgreSQL replacement never creates a new empty database")
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()


def seed_history(cluster, count, receipt_count):
    """Stopped-fixture metadata only, deliberately beyond legacy JSON limits."""
    before = cluster.manifest()
    prototype = next(iter(before["objects"].values()))
    owner, storage_id = prototype["owner"], prototype["storage_id"]
    receipt_prototype = next(iter(before["receipts"].values()))
    grant_prototype = next(value for value in before["grants"].values() if value["kind"] == "completed")
    now = int(time.time())
    objects, claims, receipts, grants = [], [], [], []
    for number in range(count):
        path = f"tenants/history/{number:08d}.bin"
        publication_id = str(uuid.uuid5(uuid.NAMESPACE_URL, path))
        key = PG.object_key(storage_id, path)
        obj = {"publication_id": publication_id, "owner": owner, "storage_id": storage_id,
               "path": path, "size_bytes": 0, "sha256": hashlib.sha256(b"").hexdigest(),
               "version": None, "etag": None, "committed_at": now,
               "expires_at": None, "delete_pending": False}
        claims.append((key, publication_id))
        objects.append((key, json.dumps(obj, separators=(",", ":"))))
        if number < receipt_count:
            receipt = {**receipt_prototype, "object_key": key, "size_bytes": 0,
                       "sha256": obj["sha256"], "committed_at": now, "expires_at": now + 86400}
            grant = copy.deepcopy(grant_prototype)
            grant["canonical"] = SHARED.TENANT_PATH + path.removeprefix("tenants/")
            grant["expires_at"] = now + 86400
            grant["data"]["size"] = 0
            grant["data"]["sha256"] = obj["sha256"]
            if isinstance(grant["data"].get("receipt"), dict):
                grant["data"]["receipt"].update(upload_id=publication_id, path=grant["canonical"],
                                                  written_bytes=0, sha256=obj["sha256"])
            receipts.append((publication_id, json.dumps(receipt, separators=(",", ":"))))
            grants.append((publication_id, json.dumps(grant, separators=(",", ":"))))
    with cluster.sqlite(write=True) as connection:
        connection.execute("BEGIN IMMEDIATE")
        connection.executemany("INSERT INTO infimount_target_claims(object_key,publication_id) VALUES(?,?)", claims)
        connection.executemany("INSERT INTO infimount_objects(object_key,payload) VALUES(?,?)", objects)
        connection.executemany("INSERT INTO infimount_receipts(id,payload) VALUES(?,?)", receipts)
        connection.executemany("INSERT INTO infimount_grants(id,payload) VALUES(?,?)", grants)
        connection.execute("UPDATE infimount_metadata SET object_count=object_count+?,receipt_count=receipt_count+?,"
                           "completed_grant_count=completed_grant_count+? WHERE singleton=1", (count, receipt_count, receipt_count))
        connection.execute("ANALYZE")


def inventory(cluster):
    with cluster.sqlite() as connection:
        row = connection.execute("SELECT object_count,receipt_count,event_count,reservation_count FROM infimount_metadata WHERE singleton=1").fetchone()
        return dict(row)


def drained_events(cluster):
    def drained():
        with cluster.sqlite() as connection:
            row = connection.execute("SELECT count(*) AS total,"
                                     "coalesce(sum(delivered_at IS NULL AND failed_at IS NULL),0) AS pending,"
                                     "coalesce(sum(failed_at IS NOT NULL),0) AS failed FROM infimount_events").fetchone()
        assert row["failed"] == 0, "history warmup exhausted a webhook delivery"
        return dict(row) if row["pending"] == 0 else None
    return SHARED.eventually(drained, "history warmup events did not drain", timeout=90)


def indexed_plans(cluster):
    queries = {
        "object": ("SELECT payload FROM infimount_objects WHERE object_key=?", ("f" * 64,)),
        "grant_cleanup": ("SELECT id FROM infimount_grants WHERE kind<>'completed' AND expires_at<=? ORDER BY expires_at,id LIMIT 128", (int(time.time()),)),
        "retention": ("SELECT object_key FROM infimount_objects WHERE expires_at<=? AND NOT delete_pending ORDER BY expires_at,object_key LIMIT 16", (int(time.time()),)),
        "terminal_events": ("SELECT id FROM infimount_events WHERE (delivered_at IS NOT NULL OR failed_at IS NOT NULL) "
                            "AND coalesce(delivered_at,failed_at)<=? ORDER BY coalesce(delivered_at,failed_at),id LIMIT 128", (int(time.time()) - 86400,)),
    }
    result = {}
    with cluster.sqlite() as connection:
        for name, (sql, parameters) in queries.items():
            detail = [row["detail"] for row in connection.execute("EXPLAIN QUERY PLAN " + sql, parameters)]
            assert any("SEARCH" in line and "INDEX" in line for line in detail), f"{name} lost its indexed bound: {detail}"
            assert not any("TEMP B-TREE" in line for line in detail), f"{name} sorts historical state: {detail}"
            result[name] = detail
    return result


def history_scaling(args, report, admin_url=None):
    results = []
    warmup, measured, writers = 32, 256, 8
    for count, receipt_count in ((1000, 1000), (50000, 5000)):
        with tempfile.TemporaryDirectory(prefix=f"infimount-sqlite-history-{count}-") as temporary:
            cluster = Cluster(args, Path(temporary), limits={
                "global_concurrency": 16, "principal_concurrency": 16,
                "max_grants": 64, "max_grants_per_principal": 32,
                "staging_bytes": 1024 * 1024, "principal_staging_bytes": 1024 * 1024,
            })
            try:
                cluster.start()
                cluster.write("a", "history-read.txt", b"read probe")
                cluster.stop()
                seed_history(cluster, count, receipt_count)
                plans = indexed_plans(cluster)
                cluster.start()
                samples = {name: [] for name in ("write_file", "proxy_complete", "read_file", "ready")}
                failures = {name: 0 for name in samples}
                lock = threading.Lock()
                stopped = threading.Event()

                def sample(name, action):
                    started = time.monotonic()
                    try:
                        action()
                    except (AssertionError, OSError, http.client.HTTPException):
                        with lock:
                            failures[name] += 1
                    else:
                        with lock:
                            samples[name].append(time.monotonic() - started)

                def writer(number, phase="measured"):
                    content = b"indexed SQLite history qualification" * 4
                    path = f"measurement/{phase}/{number}.bin"
                    if number % 2 == 0:
                        action = lambda: cluster.write("a", path, content)
                        if phase == "warmup":
                            action()
                        else:
                            sample("write_file", action)
                    else:
                        try:
                            grant = cluster.upload("a", path, content)
                            cluster.put("a", grant, content)
                        except (AssertionError, OSError, http.client.HTTPException):
                            if phase == "warmup":
                                raise
                            with lock:
                                failures["proxy_complete"] += 1
                        else:
                            if phase == "warmup":
                                cluster.complete("a", grant)
                            else:
                                sample("proxy_complete", lambda: cluster.complete("a", grant))

                def read():
                    cluster.tool("a", "read_file", {"path": SHARED.TENANT_PATH + "history-read.txt"})

                def ready():
                    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200

                def probes():
                    while not stopped.is_set():
                        sample("read_file", read)
                        sample("ready", ready)
                        stopped.wait(.02)

                with ThreadPoolExecutor(max_workers=writers) as pool:
                    list(pool.map(lambda number: writer(number, "warmup"), range(warmup)))
                for _ in range(4):
                    read()
                    ready()
                outbox = drained_events(cluster)
                before = inventory(cluster)
                assert before["object_count"] == count + warmup + 1
                assert before["receipt_count"] == receipt_count + warmup + 1
                assert before["reservation_count"] == 0
                thread = threading.Thread(target=probes, daemon=True)
                thread.start()
                started = time.monotonic()
                try:
                    with ThreadPoolExecutor(max_workers=writers) as pool:
                        list(pool.map(writer, range(measured)))
                finally:
                    elapsed = time.monotonic() - started
                    stopped.set()
                    thread.join(timeout=25)
                assert not thread.is_alive(), "history probe did not stop"
                row = {"history_objects": count, "history_receipts": receipt_count, "writers": writers,
                       "warmup_publications": warmup, "attempted_publications": measured,
                       "completed_publications": len(samples["write_file"]) + len(samples["proxy_complete"]),
                       "elapsed_seconds": round(elapsed, 3), "publications_per_second": round(measured / elapsed, 3),
                       "inventory_before_measurement": before, "outbox_before_measurement": outbox,
                       "indexed_plans": plans, "latency": {name: PG.latency(values) for name, values in samples.items()},
                       "failures": failures, "latency_samples_ms": {name: [round(value * 1000, 6) for value in values]
                                                                  for name, values in samples.items()}}
                results.append(row)
                print("HISTORY " + json.dumps({key: value for key, value in row.items() if key != "latency_samples_ms"}, sort_keys=True), flush=True)
                assert not any(failures.values()) and row["completed_publications"] == measured, "history-scaled production operations failed"
                assert all(samples.values()), "history comparison did not exercise every operation"
                record(report, f"indexed SQLite state with {count} historical objects and {receipt_count} receipts serves concurrent publication and reads")
                if count == 50000 and admin_url:
                    cluster.stop()
                    original_counts = inventory(cluster)
                    cluster.use_postgres(admin_url)
                    cli(cluster)
                    imported_counts = cluster.postgres.json(
                        "SELECT jsonb_build_object('object_count',object_count,'receipt_count',receipt_count,"
                        "'event_count',event_count,'reservation_count',reservation_count) FROM infimount_state.metadata WHERE singleton")
                    assert imported_counts == original_counts, "large replacement changed durable accounting"
                    cluster.start()
                    cluster.tool("a", "read_file", {"path": SHARED.TENANT_PATH + "history-read.txt"})
                    cluster.write("a", "measurement/after-postgres-replacement.bin", b"large migration")
                    record(report, "SQLite-to-PostgreSQL replacement exceeds old JSON object/receipt bounds and serves retained and new data")
            except BaseException:
                print(safe_logs(cluster)[-8000:])
                raise
            finally:
                cluster.close()
    ratios = {name + "_p95_50k_over_1k": round(results[1]["latency"][name]["p95_ms"] / results[0]["latency"][name]["p95_ms"], 3)
              for name in results[0]["latency"] if results[0]["latency"][name]["p95_ms"]}
    return {"scope": "synthetic historical metadata, one production SQLite process, versioned Moto S3 and private HTTPS gateway",
            "protocol": {"isolated_cluster_per_case": True, "warmup_publications_per_case": warmup,
                         "measured_publications_per_case": measured, "writers": writers,
                         "publication_types": "equal counts of write_file and proxy completion",
                         "events": "same enabled webhook contract and zero pending warmup events"},
            "threshold": "operation success and indexed plans are required; timings are observations, not a flaky CI threshold",
            "runs": results, "ratios": ratios}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--sqlite-only", action="store_true", help="omit only PostgreSQL replacement for standalone SQLite qualification")
    parser.add_argument("--require-no-egress", action="store_true", help="prove OS-enforced loopback-only networking before and after qualification")
    args = parser.parse_args()
    args.image = None
    assert Path(args.binary).is_file(), "the production executable is required"
    admin_url = (os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_URL") or os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_DSN")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_URL") or os.environ.get("INFIMOUNT_TEST_POSTGRES_DSN"))
    if not args.sqlite_only:
        assert admin_url, "real PostgreSQL is required for replacement qualification; set INFIMOUNT_TEST_POSTGRES_URL"
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    report = []
    run_transfers(args, report)
    bootstrap(args, report)
    busy_filesystem_migration(args, report)
    filesystem_migration(args, report)
    if not args.sqlite_only:
        postgres_replacement(args, admin_url, report)
    evidence = {"target": "one production-binary process with restart, cancellation and failure contenders",
                "backend": "bundled SQLite on local Linux staging", "passed": report,
                "postgres_replacement": "explicitly omitted by --sqlite-only" if args.sqlite_only else "real disposable PostgreSQL",
                "fixture_sqlite_version": sqlite3.sqlite_version,
                "external_egress_denied": args.require_no_egress,
                "fixture_scope": "private-CA HTTPS/OIDC/webhook and versioned Moto S3, no multi-replica or presigned signature qualification",
                "history": history_scaling(args, report, None if args.sqlite_only else admin_url)}
    if args.require_no_egress:
        PROCESS.prove_no_external_egress()
        record(report, "bundled SQLite qualification runs with OS-enforced external egress denial")
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"SQLite process acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
