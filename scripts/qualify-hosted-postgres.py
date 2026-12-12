#!/usr/bin/env python3
"""Exercise production hosted processes with real PostgreSQL and local stages.

The configured PostgreSQL role must create disposable databases. There is no
mock or skip path. Existing HTTPS/OIDC, versioned Moto S3, and webhook fixtures
model provider responses. They do not qualify presigned signature enforcement.
Migration cases deliberately restore crash-boundary metadata in the disposable
root/database. --benchmark adds a metadata-history scaling measurement, without
a timing threshold or a claim about production S3 throughput.
"""
from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import contextlib
import copy
import csv
import hashlib
import http.client
import importlib.util
import json
import logging
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parent.parent


def fixtures():
    spec = importlib.util.spec_from_file_location("hosted_shared_fixtures", ROOT / "scripts/qualify-hosted-shared.py")
    shared = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(shared)
    return shared, shared.helpers()


SHARED, PROCESS = fixtures()


def literal(value):
    return "'" + str(value).replace("'", "''") + "'"


class Database:
    def __init__(self, admin_url):
        self.admin_url = admin_url
        self.name = "infimount_qual_" + uuid.uuid4().hex
        directory = os.environ.get("INFIMOUNT_TEST_POSTGRES_BIN")
        self.psql = str(Path(directory) / "psql") if directory else shutil.which("psql")
        assert self.psql and Path(self.psql).is_file(), "psql is required, set INFIMOUNT_TEST_POSTGRES_BIN or PATH"
        parsed = urllib.parse.urlsplit(admin_url)
        assert parsed.scheme in ("postgres", "postgresql") and parsed.hostname and parsed.username, \
            "INFIMOUNT_TEST_POSTGRES_URL must be a PostgreSQL URL with an explicit host and user"
        self.url = urllib.parse.urlunsplit(parsed._replace(path="/" + self.name))
        self.run(f'CREATE DATABASE "{self.name}"', admin=True)

    def run(self, sql, *, admin=False, url=None):
        connection = url or (self.admin_url if admin else self.url)
        environment = {name: value for name, value in os.environ.items() if not name.startswith("PG")}
        parsed = urllib.parse.urlsplit(connection)
        query = dict(urllib.parse.parse_qsl(parsed.query))
        environment.update(PGHOST=parsed.hostname, PGPORT=str(parsed.port or 5432),
                           PGUSER=urllib.parse.unquote(parsed.username),
                           PGPASSWORD=urllib.parse.unquote(parsed.password or ""),
                           PGDATABASE=urllib.parse.unquote(parsed.path.removeprefix("/")),
                           PGSSLMODE=query.get("sslmode", "verify-full"), PGCONNECT_TIMEOUT="5")
        result = subprocess.run(
            [self.psql, "--no-psqlrc", "--no-password", "--quiet", "--tuples-only", "--no-align", "--set=ON_ERROR_STOP=1"],
            input=sql, text=True, capture_output=True, env=environment, timeout=90,
        )
        if result.returncode:
            message = result.stderr.replace(connection, "[database URL]")
            password = urllib.parse.urlsplit(connection).password
            if password:
                message = message.replace(password, "[password]")
            raise AssertionError("PostgreSQL fixture operation failed: " + message[-1500:])
        return result.stdout.strip()

    def json(self, sql):
        return json.loads(self.run(sql))

    def close(self):
        self.run(f'DROP DATABASE IF EXISTS "{self.name}" WITH (FORCE)', admin=True)


class Cluster(SHARED.Cluster):
    def __init__(self, args, directory, admin_url, *, legacy=False, limits=None):
        self.database = Database(admin_url)
        try:
            super().__init__(args, directory, PROCESS, limits)
            # Both clients address one running process. The unused B service
            # retains its own route for the exclusive-root rejection test.
            self.endpoints["b"] = self.endpoints["a"]
            self.connection_file = directory / "postgres-url"
            self.connection_file.write_text(self.database.url)
            self.connection_file.chmod(0o600)
            self.legacy_state = copy.deepcopy(self.config["state"])
            if not legacy:
                self.use_postgres()
        except BaseException:
            self.database.close()
            raise

    def postgres_config(self):
        state = copy.deepcopy(self.legacy_state)
        state.update(mode="postgres", connection={"kind": "file", "path": str(self.connection_file)})
        return state

    def use_postgres(self):
        state = self.postgres_config()
        self.config["state"] = copy.deepcopy(state)
        for service in self.services.values():
            service.config["state"] = copy.deepcopy(state)

    def start(self, names=("a",)):
        super().start(names)

    def stop(self, names=("a",), kill=False):
        super().stop(names, kill)

    def manifest(self):
        fields = ["'fingerprint',m.fingerprint", "'initialized',m.initialized", "'cursor_key',encode(m.cursor_key,'hex')"]
        for table, key in (("grants", "id"), ("reservations", "id"), ("objects", "object_key"),
                           ("receipts", "id"), ("cursors", "id"), ("events", "id")):
            fields.append(f"'{table}',(SELECT coalesce(jsonb_object_agg({key},payload),'{{}}'::jsonb) FROM infimount_state.{table})")
        return self.database.json("SELECT jsonb_build_object(" + ",".join(fields) + ") FROM infimount_state.metadata m WHERE singleton")

    def objects(self, prefix):
        return self.database.json("SELECT coalesce(jsonb_agg(payload),'[]'::jsonb) FROM infimount_state.objects "
                                  "WHERE starts_with(payload->>'path'," + literal(prefix) + ")")

    def events(self, path):
        return self.database.json("SELECT coalesce(jsonb_agg(payload),'[]'::jsonb) FROM infimount_state.events "
                                  "WHERE payload->'payload'->'object'->>'path'=" + literal(path))

    def close(self):
        try:
            super().close()
        finally:
            self.database.close()


def cli(cluster, config=None, *, success=True, expected_error=None):
    path = cluster.directory / "offline-config.json"
    settings = copy.deepcopy(config or cluster.config)
    settings["listen"] = cluster.services["a"].config["listen"]
    path.write_text(json.dumps(settings))
    path.chmod(0o600)
    result = subprocess.run([str(Path(cluster.args.binary).resolve()), "migrate-state", "--config", str(path)],
                            capture_output=True, text=True, timeout=60)
    assert (result.returncode == 0) == success, "offline migration returned an unexpected status: " + result.stderr[-1200:]
    assert cluster.database.url not in result.stdout + result.stderr, "migration exposed the database credential URL"
    if expected_error:
        assert expected_error in result.stderr, "offline migration failed for an unrelated reason: " + result.stderr[-1200:]
    return result


def record(report, message):
    report.append(message)
    print("PASS " + message, flush=True)


def optional_publication_capacities(cluster, report):
    """Exercise admission-only limits through real restarts and transfer requests."""
    settings = [cluster.config, *(service.config for service in cluster.services.values())]
    assert all("capacities" not in config["state"] for config in settings), \
        "indexed qualification must exercise uncapped defaults"
    existing = b"existing bytes remain readable after tightening admission"
    accepted = b"accepted upload remains completable after tightening admission"
    cluster.write("a", "capacity/existing.bin", existing)
    ready = cluster.upload("a", "capacity/accepted.bin", accepted)
    cluster.put("a", ready, accepted)
    fingerprint = cluster.manifest()["fingerprint"]

    cluster.stop()
    for config in settings:
        config["state"]["capacities"] = {"max_objects": 1, "max_receipts": 1, "max_events": 1}
    cluster.start()
    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200
    read = cluster.tool("a", "read_file", {"path": SHARED.TENANT_PATH + "capacity/existing.bin"})
    assert base64.b64decode(read["content"], validate=True) == existing
    denied_arguments = {"path": SHARED.TENANT_PATH + "capacity/denied.bin", "size": 1,
                        "sha256": PROCESS.sha(b"x"), "mode": "proxy"}
    assert cluster.tool("a", "create_upload", denied_arguments, error=True) == {"error": "limit_exceeded"}
    receipt = cluster.complete("a", ready)
    SHARED.validate_receipt(receipt, accepted)
    assert cluster.complete("a", ready) == receipt, "capacity change broke completion idempotency"
    read = cluster.tool("a", "read_file", {"path": SHARED.TENANT_PATH + "capacity/accepted.bin"})
    assert base64.b64decode(read["content"], validate=True) == accepted
    assert cluster.tool("a", "create_upload", denied_arguments, error=True) == {"error": "limit_exceeded"}
    document = cluster.manifest()
    assert document["fingerprint"] == fingerprint, "admission caps changed persisted artifact authority"
    assert ready["upload_id"] in document["receipts"] and ready["upload_id"] not in document["reservations"]
    assert len(cluster.events("tenants/capacity/accepted.bin")) == 1

    cluster.stop()
    for config in settings:
        config["state"].pop("capacities")
    cluster.start()
    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200
    new_content = b"admission resumes when explicit capacity controls are removed"
    new_grant = cluster.upload("a", "capacity/after-removal.bin", new_content)
    cluster.put("a", new_grant, new_content)
    SHARED.validate_receipt(cluster.complete("a", new_grant), new_content)
    assert cluster.read_backend("tenants/capacity/after-removal.bin") == new_content
    assert cluster.manifest()["fingerprint"] == fingerprint
    record(report, "uncapped defaults and capacity changes preserve reads and accepted uploads while limiting only new admission")


def single_replica_transfers(cluster, report):
    SHARED.expected_startup_failure(cluster, "b")
    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200
    record(report, "a second production process cannot acquire the same local staging root")

    content = b"ready-stage-survives-postgres-restart"
    grant = cluster.upload("a", "general/rolling.bin", content, "stored-owner")
    cluster.put("a", grant, content)
    cluster.stop(kill=True)
    cluster.start()
    barrier = threading.Barrier(2, timeout=5)

    def complete(_):
        barrier.wait()
        return cluster.complete("a", grant)

    with ThreadPoolExecutor(max_workers=2) as pool:
        receipts = list(pool.map(complete, range(2)))
    for receipt in receipts:
        SHARED.validate_receipt(receipt, content)
    key = "tenants/general/rolling.bin"
    versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
    assert len([row for row in versions if row["Key"] == key]) == 1
    document = cluster.manifest()
    assert grant["upload_id"] in document["receipts"] and grant["upload_id"] not in document["reservations"]
    assert len(cluster.events(key)) == 1
    denied = cluster.endpoints["a"].tool(cluster.peer_token, "complete_upload", {"id": grant["upload_id"]}, error=True)
    assert denied == {"error": "not_found"}
    record(report, "ready upload survives SIGKILL, racing completions produce one object/receipt/event, and owner checks remain intact")

    download = cluster.tool("a", "create_download", {"path": SHARED.TENANT_PATH + "general/rolling.bin", "mode": "proxy"})
    cluster.stop(kill=True)
    cluster.start()
    assert cluster.endpoints["a"].request("GET", download["url"], cluster.peer_token)[0] == 404
    barrier = threading.Barrier(2, timeout=5)

    def redeem(_):
        barrier.wait()
        return cluster.endpoints["a"].request("GET", download["url"], cluster.token)

    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(redeem, range(2)))
    assert sum(status == 200 for status, _, _ in responses) == 1
    assert all(status in (200, 404, 409) for status, _, _ in responses)
    assert next(body for status, _, body in responses if status == 200) == content
    SHARED.eventually(lambda: download["download_id"] not in cluster.manifest()["reservations"],
                      "consumed download retained its reservation")
    record(report, "ready proxy download survives restart and racing redemption returns bytes once")

    for number in range(5):
        cluster.write("a", f"general/paging/{number}.txt", str(number).encode())
    first = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "general/paging", "limit": 2})
    assert first["next_cursor"]
    cluster.stop(kill=True)
    cluster.start()
    denied = cluster.endpoints["a"].tool(cluster.peer_token, "list_dir", {
        "path": SHARED.TENANT_PATH + "general/paging", "limit": 2, "cursor": first["next_cursor"]}, error=True)
    assert denied == {"error": "not_found"}
    entries, cursor = first["entries"], first["next_cursor"]
    while cursor:
        page = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "general/paging", "limit": 2, "cursor": cursor})
        entries += page["entries"]
        cursor = page["next_cursor"]
    assert len(entries) == 5 and len({json.dumps(row, sort_keys=True) for row in entries}) == 5
    record(report, "owner-bound encrypted listing cursors continue after a production process restart")


def partial_upload(cluster, report):
    content = bytes(range(256)) * 8
    grant = cluster.upload("a", "general/interrupted.bin", content)
    connection = http.client.HTTPConnection("127.0.0.1", cluster.ports["a"], timeout=5)
    try:
        connection.putrequest("PUT", urllib.parse.urlsplit(grant["url"]).path, skip_host=True)
        connection.putheader("Host", urllib.parse.urlsplit(cluster.fixture.origin).netloc)
        connection.putheader("Authorization", "Bearer " + cluster.token)
        connection.putheader("Content-Type", "application/octet-stream")
        connection.putheader("Content-Length", str(len(content)))
        connection.endheaders()
        connection.send(content[:512])
        stage = cluster.state / "staging" / grant["upload_id"]
        SHARED.eventually(lambda: stage.exists() and stage.stat().st_size == 512, "partial upload did not reach durable staging")
        cluster.stop(kill=True)
    finally:
        connection.close()
    cluster.start()
    cluster.put("a", grant, content)
    SHARED.validate_receipt(cluster.complete("a", grant), content)
    assert cluster.read_backend("tenants/general/interrupted.bin") == content
    record(report, "a killed partial proxy upload retries from byte zero without losing its durable reservation")


def fail_closed(cluster, report):
    cluster.stop()
    before = cluster.manifest()
    new_root = cluster.directory / "wrong-root"
    new_root.mkdir(mode=0o700)
    original = copy.deepcopy(cluster.services["b"].config)
    cluster.services["b"].config["state"]["root"] = str(new_root)
    SHARED.expected_startup_failure(cluster, "b")
    cluster.services["b"].config = original
    assert cluster.manifest() == before
    record(report, "the database rejects a different local staging binding without resetting metadata")

    wrong = Database(cluster.database.admin_url)
    try:
        cluster.connection_file.write_text(wrong.url)
        SHARED.expected_startup_failure(cluster, "a")
        assert wrong.run("SELECT to_regnamespace('infimount_state') IS NULL") == "t"
    finally:
        cluster.connection_file.write_text(cluster.database.url)
        wrong.close()
    assert cluster.manifest() == before
    record(report, "changing the database target fails before creating replacement metadata")

    name = cluster.database.name
    saved = name + "_saved"
    cluster.database.run(f'ALTER DATABASE "{name}" RENAME TO "{saved}"', admin=True)
    try:
        SHARED.expected_startup_failure(cluster, "a")
        assert cluster.database.run("SELECT count(*) FROM pg_database WHERE datname=" + literal(name), admin=True) == "0"
    finally:
        cluster.database.run(f'ALTER DATABASE "{saved}" RENAME TO "{name}"', admin=True)
    assert cluster.manifest() == before
    cluster.start()
    assert cluster.read_backend("tenants/general/rolling.bin") == b"ready-stage-survives-postgres-restart"
    record(report, "an unavailable bound database prevents startup and is never recreated as empty state")


def migration(args, admin_url, report):
    with tempfile.TemporaryDirectory(prefix="infimount-pg-migration-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url, legacy=True)
        try:
            cluster.start()
            cluster.write("a", "migration/published.bin", b"published")
            cluster.write("a", "migration/another.bin", b"another")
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
                assert cluster.storage.published.wait(timeout=15)
                cluster.stop(kill=True)
                cluster.storage.hold_key = None
                cluster.storage.release.set()
                with contextlib.suppress(AssertionError, OSError, http.client.HTTPException):
                    pending.result(timeout=10)
            manifest = cluster.state / "state.json"
            source = manifest.read_bytes()
            original = json.loads(source)
            assert original["reservations"][publishing["upload_id"]]["phase"] == "publishing"
            cluster.use_postgres()
            cli(cluster)
            archive = cluster.state / "state.pre-postgres.json"
            marker_path = cluster.state / "postgres-state.json"
            assert not manifest.exists() and archive.read_bytes() == source
            imported = cluster.manifest()
            for field in ("grants", "reservations", "objects", "receipts", "cursors", "events"):
                assert imported[field] == original[field], "migration changed " + field
            record(report, "offline CLI imports completed, ready-download, ready-upload and accepted-publication state atomically")

            marker = json.loads(marker_path.read_text())
            marker["phase"] = "migrating"
            marker_path.write_text(json.dumps(marker))
            archive.write_bytes(source + b"\n")
            cli(cluster, success=False, expected_error="migration source changed")
            assert cluster.manifest() == imported
            assert json.loads(marker_path.read_text())["phase"] == "migrating"
            archive.write_bytes(source)
            cli(cluster)
            assert cluster.manifest() == imported
            assert json.loads(marker_path.read_text())["phase"] == "active"
            record(report, "post-commit migration replay checks the exact archive hash and does not duplicate records")

            # Recreate the other crash boundary: retirement was fsynced but
            # the import transaction never committed. No service has started.
            marker["phase"] = "migrating"
            marker_path.write_text(json.dumps(marker))
            cluster.database.run("DROP SCHEMA infimount_state CASCADE")
            cli(cluster)
            assert cluster.manifest() == imported
            record(report, "a retired local manifest with no committed database import resumes from the bound archive")

            legacy_config = copy.deepcopy(cluster.services["b"].config)
            legacy_config["state"] = copy.deepcopy(cluster.legacy_state)
            cluster.services["b"].config = legacy_config
            SHARED.expected_startup_failure(cluster, "b")
            assert not manifest.exists()
            record(report, "legacy filesystem mode refuses to restart after manifest retirement")

            cluster.start()
            denied = cluster.endpoints["a"].tool(cluster.peer_token, "list_dir", {
                "path": SHARED.TENANT_PATH + "migration", "limit": 1, "cursor": cursor}, error=True)
            assert denied == {"error": "not_found"}
            page = cluster.tool("a", "list_dir", {"path": SHARED.TENANT_PATH + "migration", "limit": 1, "cursor": cursor})
            assert page["entries"], "migration lost the cursor encryption key or owner-bound continuation"
            SHARED.validate_receipt(cluster.complete("a", ready), b"ready")
            SHARED.validate_receipt(cluster.complete("a", publishing), b"accepted")
            status, _, body = cluster.endpoints["a"].request("GET", download["url"], cluster.token)
            assert status == 200 and body == b"published"
            key = "tenants/migration/accepted.bin"
            versions = cluster.client.list_object_versions(Bucket=cluster.bucket, Prefix=key).get("Versions", [])
            assert len([row for row in versions if row["Key"] == key]) == 1
            assert len(cluster.events(key)) == 1
            cluster.stop()
            cli(cluster)
            record(report, "migrated transfers retain ownership and single-publication semantics, and completed migration remains idempotent after stage cleanup")
        finally:
            cluster.close()



def bootstrap(args, admin_url, report):
    with tempfile.TemporaryDirectory(prefix="infimount-pg-bootstrap-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url)
        try:
            cluster.client.put_object(Bucket=cluster.bucket, Key="tenants/unmanaged/existing.bin", Body=b"existing")
            SHARED.expected_startup_failure(cluster, "a")
            assert cluster.read_backend("tenants/unmanaged/existing.bin") == b"existing"
            document = cluster.manifest()
            assert not document["initialized"] and not document["objects"]
            record(report, "fresh PostgreSQL accounting refuses a populated provider namespace without assuming zero usage")
        finally:
            cluster.close()

def busy_migration(args, admin_url, report):
    with tempfile.TemporaryDirectory(prefix="infimount-pg-busy-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url, legacy=True)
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
            config["state"] = cluster.postgres_config()
            cli(cluster, config, success=False, expected_error="stop all transfers")
            assert not (cluster.state / "postgres-state.json").exists(), "failed live-worker check stranded an immutable source hash"
            assert (cluster.state / "state.json").exists()
            connection.send(content[512:])
            response = connection.getresponse()
            assert response.status == 200
            response.read()
            connection.close()
            connection = None
            cluster.stop()
            cluster.use_postgres()
            cli(cluster)
            cluster.start()
            SHARED.validate_receipt(cluster.complete("a", grant), content)
            record(report, "offline migration refuses a live stage worker before recording a source hash and succeeds once that worker drains")
        finally:
            if connection:
                connection.close()
            cluster.close()


def object_key(storage_id, path):
    digest = hashlib.sha256(b"infimount-hosted-object-v1\0")
    for value in (storage_id, path):
        encoded = value.encode()
        digest.update(len(encoded).to_bytes(8, "big"))
        digest.update(encoded)
    return digest.hexdigest()


def seed_history(cluster, previous, count, owner):
    """Offline fixture inventory only. No production API claims these S3 bytes."""
    assert cluster.services["a"].process is None
    storage_id = cluster.config["storages"][0]["record"]["id"]
    path = cluster.directory / "synthetic-history.csv"
    with path.open("w", newline="") as output:
        writer = csv.writer(output)
        for number in range(previous, count):
            relative = f"tenants/benchmark/history/{number:08d}.bin"
            publication_id = str(uuid.uuid5(uuid.NAMESPACE_URL, relative))
            payload = {"publication_id": publication_id, "owner": owner, "storage_id": storage_id,
                       "path": relative, "size_bytes": 0, "sha256": hashlib.sha256(b"").hexdigest(),
                       "version": None, "etag": None, "committed_at": int(time.time()),
                       "expires_at": None, "delete_pending": False}
            writer.writerow((object_key(storage_id, relative), publication_id, json.dumps(payload, separators=(",", ":"))))
    path.chmod(0o600)
    cluster.database.run(
        "BEGIN;\nCREATE TEMP TABLE fixture_history(object_key text,publication_id text,payload jsonb);\n"
        f"\\copy fixture_history FROM {literal(path)} WITH (FORMAT csv)\n"
        "INSERT INTO infimount_state.target_claims SELECT object_key,publication_id FROM fixture_history;\n"
        "INSERT INTO infimount_state.objects(object_key,payload) SELECT object_key,payload FROM fixture_history;\n"
        "UPDATE infimount_state.metadata SET object_count=(SELECT count(*) FROM infimount_state.objects) WHERE singleton;\n"
        "COMMIT;\nANALYZE infimount_state.objects;\nANALYZE infimount_state.target_claims;\n"
    )
    path.unlink()


def latency(values):
    ordered = sorted(values)
    if not ordered:
        return {"samples": 0, "p50_ms": None, "p95_ms": None}
    return {"samples": len(ordered),
            "p50_ms": round(ordered[max(0, math.ceil(len(ordered) * .50) - 1)] * 1000, 3),
            "p95_ms": round(ordered[max(0, math.ceil(len(ordered) * .95) - 1)] * 1000, 3)}


def drain_events(cluster, timeout=90):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        counts = cluster.database.json(
            "SELECT jsonb_build_object('pending',count(*) FILTER (WHERE delivered_at IS NULL AND failed_at IS NULL),"
            "'failed',count(*) FILTER (WHERE failed_at IS NOT NULL),"
            "'delivered',count(*) FILTER (WHERE delivered_at IS NOT NULL)) FROM infimount_state.events"
        )
        assert counts["failed"] == 0, "benchmark warmup exhausted an event delivery"
        if counts["pending"] == 0:
            return counts
        time.sleep(.2)
    raise AssertionError("benchmark warmup events did not drain before measurement")


def benchmark(args, admin_url):
    result = []
    warmup_publications, measured_publications, writers = 32, 256, 8
    for count in (1000, 50000):
        # Each history size gets its own database, provider bucket, process and
        # local stage root. Earlier measurements cannot leave an event backlog
        # or extra receipt/history rows in the later case.
        with tempfile.TemporaryDirectory(prefix=f"infimount-pg-benchmark-{count}-") as temporary:
            cluster = Cluster(args, Path(temporary), admin_url, limits={
                "global_concurrency": 16, "principal_concurrency": 16,
                "max_grants": 64, "max_grants_per_principal": 32,
                "staging_bytes": 1024 * 1024, "principal_staging_bytes": 1024 * 1024,
            })
            try:
                cluster.start()
                cluster.write("a", "benchmark/read.txt", b"read probe")
                owner = cluster.objects("tenants/benchmark/read.txt")[0]["owner"]
                cluster.stop()
                seed_history(cluster, 0, count, owner)
                cluster.start()
                samples = {name: [] for name in ("write_file", "proxy_complete", "read_file", "ready")}
                failures = {name: 0 for name in samples}
                stopped = threading.Event()
                lock = threading.Lock()

                def measured(name, action):
                    started = time.monotonic()
                    try:
                        action()
                    except (AssertionError, OSError, http.client.HTTPException):
                        with lock:
                            failures[name] += 1
                    else:
                        with lock:
                            samples[name].append(time.monotonic() - started)

                def read():
                    cluster.tool("a", "read_file", {"path": SHARED.TENANT_PATH + "benchmark/read.txt"})

                def ready():
                    assert cluster.endpoints["a"].request("GET", "/health/ready")[0] == 200

                def probes():
                    while not stopped.is_set():
                        measured("read_file", read)
                        measured("ready", ready)
                        stopped.wait(.02)

                def writer(number, phase="measured"):
                    content = b"benchmark object bytes" * 8
                    path = f"benchmark/{phase}/{number}.bin"
                    if phase == "warmup":
                        if number % 2 == 0:
                            cluster.write("a", path, content)
                        else:
                            grant = cluster.upload("a", path, content)
                            cluster.put("a", grant, content)
                            cluster.complete("a", grant)
                    elif number % 2 == 0:
                        measured("write_file", lambda: cluster.write("a", path, content))
                    else:
                        try:
                            grant = cluster.upload("a", path, content)
                            cluster.put("a", grant, content)
                        except (AssertionError, OSError, http.client.HTTPException):
                            with lock:
                                failures["proxy_complete"] += 1
                        else:
                            measured("proxy_complete", lambda: cluster.complete("a", grant))

                print(f"BENCHMARK warming isolated {count}-object history with {warmup_publications} publications", flush=True)
                with ThreadPoolExecutor(max_workers=writers) as pool:
                    list(pool.map(lambda number: writer(number, "warmup"), range(warmup_publications)))
                for _ in range(4):
                    read()
                    ready()
                outbox = drain_events(cluster)
                inventory = cluster.database.json(
                    "SELECT jsonb_build_object('objects',object_count,'receipts',receipt_count,'events',event_count,"
                    "'reservations',reservation_count) FROM infimount_state.metadata WHERE singleton"
                )
                assert inventory["objects"] == count + warmup_publications + 1
                assert inventory["receipts"] == warmup_publications + 1
                assert inventory["events"] == warmup_publications + 1
                assert inventory["reservations"] == 0
                print(f"BENCHMARK measuring isolated {count}-object history with a drained outbox", flush=True)
                probe_thread = threading.Thread(target=probes, daemon=True)
                probe_thread.start()
                started = time.monotonic()
                try:
                    with ThreadPoolExecutor(max_workers=writers) as pool:
                        list(pool.map(writer, range(measured_publications)))
                finally:
                    elapsed = time.monotonic() - started
                    stopped.set()
                    probe_thread.join(timeout=25)
                assert not probe_thread.is_alive(), "benchmark probe did not stop"
                completed = len(samples["write_file"]) + len(samples["proxy_complete"])
                row = {"history_objects": count, "writers": writers,
                       "warmup_publications": warmup_publications, "outbox_before_measurement": outbox,
                       "inventory_before_measurement": inventory,
                       "attempted_publications": measured_publications, "completed_publications": completed,
                       "elapsed_seconds": round(elapsed, 3), "publications_per_second": round(completed / elapsed, 3),
                       "latency": {name: latency(values) for name, values in samples.items()}, "failures": failures,
                       "latency_samples_ms": {name: [round(value * 1000, 6) for value in values]
                                              for name, values in samples.items()}}
                result.append(row)
                summary = {name: value for name, value in row.items() if name != "latency_samples_ms"}
                print("BENCHMARK " + json.dumps(summary, sort_keys=True), flush=True)
            except BaseException:
                print(safe_logs(cluster)[-8000:])
                raise
            finally:
                cluster.close()
    ratio = {"throughput_50k_over_1k": round(result[1]["publications_per_second"] / result[0]["publications_per_second"], 3)
             if result[0]["publications_per_second"] else None}
    for name in result[0]["latency"]:
        first, second = result[0]["latency"][name]["p95_ms"], result[1]["latency"][name]["p95_ms"]
        ratio[name + "_p95_50k_over_1k"] = round(second / first, 3) if first and second is not None else None
    return {"scope": "synthetic metadata history, one production process, real PostgreSQL, local Moto S3 and HTTPS gateway",
            "protocol": {"isolated_cluster_per_case": True, "warmup_publications_per_case": warmup_publications,
                         "measured_publications_per_case": measured_publications, "writers": writers,
                         "publication_types": "equal counts of write_file and proxy upload/completion",
                         "events": "identical enabled webhooks, one-second dispatch interval, zero pending warmup events before measurement"},
            "threshold": "observed comparison only, no timing assertion", "runs": result, "ratios": ratio}


def safe_logs(cluster):
    logs = "\n".join(service.log.read_text(errors="replace") for service in cluster.services.values() if service.log.exists())
    secrets = [cluster.token, cluster.peer_token, cluster.webhook.secret, PROCESS.S3_SECRET,
               cluster.database.url, cluster.database.admin_url]
    password = urllib.parse.urlsplit(cluster.database.url).password
    if password and len(password) > 4:
        secrets.append(urllib.parse.unquote(password))
    for secret in secrets:
        logs = logs.replace(secret, "[redacted]")
    return re.sub(r"eyJ[A-Za-z0-9_.-]+", "[redacted JWT]", logs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--benchmark", action="store_true")
    parser.add_argument("--benchmark-only", action="store_true", help="run only the isolated history-scaling benchmark")
    args = parser.parse_args()
    args.image = None
    admin_url = (os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_URL") or os.environ.get("INFIMOUNT_TEST_POSTGRES_ADMIN_DSN")
                 or os.environ.get("INFIMOUNT_TEST_POSTGRES_URL") or os.environ.get("INFIMOUNT_TEST_POSTGRES_DSN"))
    assert admin_url, "real PostgreSQL is required, set INFIMOUNT_TEST_POSTGRES_URL (no skip path)"
    assert Path(args.binary).is_file(), "the production executable is required"
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    if args.benchmark_only:
        evidence = {"target": "single production-binary process, isolated history-scaling benchmark only",
                    "postgres": "required real disposable PostgreSQL databases", "benchmark": benchmark(args, admin_url)}
        if args.report:
            args.report.parent.mkdir(parents=True, exist_ok=True)
            args.report.write_text(json.dumps(evidence, indent=2) + "\n")
        print("PostgreSQL controlled scaling benchmark completed.", flush=True)
        return
    report = []
    with tempfile.TemporaryDirectory(prefix="infimount-pg-process-") as temporary:
        cluster = Cluster(args, Path(temporary), admin_url)
        try:
            cluster.start()
            optional_publication_capacities(cluster, report)
            single_replica_transfers(cluster, report)
            partial_upload(cluster, report)
            for scenario in (SHARED.quotas, SHARED.crash_recovery, SHARED.retention, SHARED.events):
                evidence = []
                scenario(cluster, evidence)
                for line in evidence:
                    line = line.replace("across replicas and principals", "across requests and principals")
                    line = line.replace("concurrent replicas", "concurrent requests")
                    line = line.replace("replica replacement", "process replacement")
                    record(report, line)
            fail_closed(cluster, report)
            raw_logs = "\n".join(service.log.read_text(errors="replace") for service in cluster.services.values() if service.log.exists())
            for secret in (cluster.token, cluster.peer_token, cluster.webhook.secret, PROCESS.S3_SECRET, cluster.database.url):
                assert secret not in raw_logs, "a qualification credential escaped into service logs"
        except BaseException:
            print(safe_logs(cluster)[-8000:])
            raise
        finally:
            cluster.close()
    bootstrap(args, admin_url, report)
    busy_migration(args, admin_url, report)
    migration(args, admin_url, report)
    evidence = {"target": "single production-binary process with restart/failure contenders",
                "postgres": "required real disposable PostgreSQL databases", "passed": report,
                "fixture_scope": "local Linux staging, private-CA HTTPS/OIDC/webhook, versioned Moto S3; no multi-replica or presigned signature qualification"}
    if args.benchmark:
        evidence["benchmark"] = benchmark(args, admin_url)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"PostgreSQL process acceptance passed: {len(report)} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
