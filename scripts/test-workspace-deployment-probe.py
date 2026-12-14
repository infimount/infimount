#!/usr/bin/env python3
"""Failure-boundary tests for the SDK deployment probe, using existing doubles.

The production HTTPS behavior runs the same callable in
qualify-hosted-workspace.py. This file does not emulate another service stack.
"""
from __future__ import annotations

from contextlib import redirect_stdout
from dataclasses import asdict, replace
import importlib.util
import io
import json
from pathlib import Path
import ssl
import sys
import tempfile
import unittest
from unittest import mock
import uuid

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
sys.path.insert(0, str(ROOT / "python/tests"))
from infimount.workspace import WorkspaceClient, WorkspaceScope
from test_workspace import FakeService

SPEC = importlib.util.spec_from_file_location("workspace_deployment_probe", ROOT / "scripts/probe-workspace-deployment.py")
PROBE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PROBE)


class DeploymentProbeTests(unittest.TestCase):
    def setUp(self):
        self.service = FakeService()
        self.owner = WorkspaceScope("https://issuer.invalid", "tenant-a", "user-a", "agent-a")
        self.foreign = replace(self.owner, user_subject="user-b")
        self.second = replace(self.owner, agent_id="agent-b")
        self.arguments = {
            "owner_scope": self.owner, "foreign_user_scope": self.foreign,
            "second_agent_scope": self.second, "token_provider": lambda: "test-token",
        }

        def exchange(client, method, url, body, headers):
            status, result = self.service.exchange(method, url, body, headers)
            return status, json.dumps(result).encode()
        self.patch = mock.patch.object(WorkspaceClient, "_exchange", exchange)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def run_probe(self, **changes):
        return PROBE.run_probe("https://test.invalid", **{**self.arguments, **changes})

    def test_full_scenario_cleans_only_its_five_acknowledged_resources(self):
        existing = self.service.apply(asdict(self.owner), "untouched.txt", str(uuid.uuid4()), b"existing user bytes")
        report = self.run_probe()
        self.assertEqual(report["status"], "passed")
        self.assertTrue(report["cleanup_complete"])
        self.assertEqual(len(report["checks"]), 7)
        self.assertTrue(all(item["status"] == "passed" for item in report["checks"]))
        self.assertEqual(len(report["cleanup"]), 5)
        self.assertTrue(all(item["status"] == "deleted" for item in report["cleanup"]))
        self.assertEqual(self.service.metadata(asdict(self.owner), "untouched.txt"), existing)
        self.assertNotIn("test-token", json.dumps(report))
        self.assertIn("no service restart", report["reconnect_evidence"])
        for method, _, body, _ in self.service.calls:
            if method == "POST":
                self.assertNotEqual(json.loads(body)["operation"], "list")

    def test_foreign_and_second_agent_bad_credentials_cannot_pass_isolation(self):
        for role in ("foreign_user", "second_agent"):
            with self.subTest(role=role):
                self.service = FakeService()
                report = self.run_probe(**{role + "_token_provider": lambda: "expired-secret"})
                failed = report["checks"][-1]
                self.assertEqual(report["status"], "failed")
                self.assertEqual(failed["name"], role + "_workspace_isolation")
                self.assertEqual(failed["error"], "unauthorized")
                self.assertNotIn("expired-secret", json.dumps(report))

    def test_namespace_collapse_is_detected_after_successful_control_write(self):
        class CollapsedUsers(FakeService):
            def key(self, scope, path):
                return super().key({**scope, "user_subject": "collapsed"}, path)
        self.service = CollapsedUsers()
        report = self.run_probe()
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["checks"][-1]["error"], "foreign_workspace_stat_exposed_output")
        self.assertTrue(any(item["scope"] == "foreign_user" and item["status"] == "committed"
                            for item in report["mutations"]))

    def test_small_server_read_budget_requires_configured_pages_and_preserves_error_code(self):
        class SmallReadBudget(FakeService):
            def exchange(self, method, url, body, headers):
                if method == "POST":
                    request = json.loads(body)
                    if (request["operation"] == "read" and request["length"] > 8
                            and self.metadata(request["scope"], request["path"])["exists"]):
                        return 413, {"error": "limit_exceeded"}
                return super().exchange(method, url, body, headers)

        self.service = SmallReadBudget()
        denied = self.run_probe()
        self.assertEqual(denied["status"], "failed")
        self.assertEqual(denied["checks"][-1], {
            "name": "upload_and_selected_input", "status": "failed", "error": "limit_exceeded",
        })
        self.assertTrue(denied["cleanup_complete"])

        self.service = SmallReadBudget()
        report = self.run_probe(read_chunk_bytes=8)
        self.assertEqual(report["status"], "passed")
        self.assertTrue(report["cleanup_complete"])
        source = report["mutations"][0]
        reads = [json.loads(body) for method, _, body, _ in self.service.calls
                 if method == "POST" and json.loads(body)["operation"] == "read"]
        self.assertTrue(all(request["length"] == 8 for request in reads))
        source_reads = [request for request in reads if request["path"] == source["path"]]
        self.assertTrue(any(request["offset"] > 0 for request in source_reads))
        self.assertTrue(all(request["revision"] == source["revision"] for request in source_reads))

    def test_expired_credential_during_negative_read_is_not_isolation_evidence(self):
        class ExpireNegativeRead(FakeService):
            def exchange(self, method, url, body, headers):
                if method == "POST":
                    request = json.loads(body)
                    if (request["operation"] == "read" and request["scope"].get("user_subject") == "user-b"
                            and request["path"].endswith("/output.txt")):
                        return 401, {"error": "unauthorized"}
                return super().exchange(method, url, body, headers)
        self.service = ExpireNegativeRead()
        report = self.run_probe()
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["checks"][-1]["error"], "expected_not_found_received_unauthorized")

    def test_foreign_library_needs_its_own_positive_control(self):
        class DeniedForeignLibrary(FakeService):
            def exchange(self, method, url, body, headers):
                if method == "POST":
                    scope = json.loads(body)["scope"]
                    if scope.get("kind") == "user_library" and scope["user_subject"] == "user-b":
                        return 403, {"error": "forbidden"}
                return super().exchange(method, url, body, headers)
        self.service = DeniedForeignLibrary()
        report = self.run_probe()
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["checks"][-1], {
            "name": "foreign_user_library_isolation", "status": "failed", "error": "forbidden",
        })

    def test_cleanup_conflict_preserves_newer_revision(self):
        changed = {}

        def concurrent_update(report):
            if report["cleanup"]:
                entry = report["cleanup"][-1]
                if entry["kind"] == "workspace" and entry["scope"] == "owner" and not changed:
                    path = entry["path"].lstrip("/")
                    changed.update(path=path, metadata=self.service.apply(
                        asdict(self.owner), path, str(uuid.uuid4()), b"newer external edit",
                    ))

        report = self.run_probe(evidence_writer=concurrent_update)
        self.assertEqual(report["status"], "failed")
        self.assertFalse(report["cleanup_complete"])
        cleanup = next(item for item in report["cleanup"] if item["kind"] == "workspace" and item["scope"] == "owner")
        self.assertEqual(cleanup["error"], "conflict")
        self.assertNotEqual(cleanup["expected_revision"], changed["metadata"]["revision"])
        self.assertEqual(self.service.metadata(asdict(self.owner), changed["path"]), changed["metadata"])

    def test_primary_failure_is_retained_when_cleanup_also_fails(self):
        failed = False

        def fail_evidence_and_cleanup(report):
            nonlocal failed
            if not failed and any(item["name"] == "stale_revision_conflict" for item in report["checks"]):
                failed = True
                for (_, path), record in self.service.files.items():
                    if path.endswith("/output.txt") and record["metadata"]["exists"]:
                        self.service.forbid_delete.add(path)
                raise OSError("private exception detail must never appear")

        report = self.run_probe(evidence_writer=fail_evidence_and_cleanup)
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["checks"][-1]["error"], "OSError")
        self.assertTrue(any(item.get("error") == "forbidden" for item in report["cleanup"]))
        self.assertNotIn("private exception detail", json.dumps(report))

    def test_ambiguous_committed_upload_keeps_reconciliation_ids_and_does_not_guess_cleanup(self):
        class LostReceipt(FakeService):
            def exchange(self, method, url, body, headers):
                status, result = super().exchange(method, url, body, headers)
                if method == "POST" and json.loads(body)["operation"] == "complete_upload":
                    return 503, {"error": "unavailable", "detail": "private response must never appear"}
                return status, result
        self.service = LostReceipt()
        report = self.run_probe()
        self.assertEqual(report["status"], "failed")
        self.assertFalse(report["cleanup_complete"])
        self.assertEqual(report["cleanup"], [])
        self.assertEqual(report["mutations"][0]["status"], "unconfirmed")
        self.assertEqual(str(uuid.UUID(report["mutations"][0]["operation_id"])), report["mutations"][0]["operation_id"])
        self.assertEqual(str(uuid.UUID(report["mutations"][0]["path"])), report["mutations"][0]["path"])
        self.assertTrue(any(item["metadata"]["exists"] for item in self.service.files.values()))
        self.assertNotIn("private response", json.dumps(report))

    def test_unexpected_stale_write_success_fails_and_cleans_its_acknowledged_revision(self):
        class AcceptStale(FakeService):
            def exchange(self, method, url, body, headers):
                if method == "POST":
                    request = json.loads(body)
                    if request["operation"] == "create_upload" and request.get("expected_revision") is not None:
                        request["expected_revision"] = self.metadata(request["scope"], request["path"])["revision"]
                        body = json.dumps(request).encode()
                return super().exchange(method, url, body, headers)
        self.service = AcceptStale()
        report = self.run_probe()
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["checks"][-1]["error"], "expected_conflict_was_not_rejected")
        writes = [item for item in report["mutations"] if item["kind"] == "workspace"]
        self.assertEqual(len(writes), 3)
        cleanup = next(item for item in report["cleanup"] if item["kind"] == "workspace")
        self.assertEqual(cleanup["expected_revision"], writes[-1]["revision"])
        self.assertTrue(report["cleanup_complete"])

    def test_scope_and_tls_validation_precede_every_network_request(self):
        insecure = ssl._create_unverified_context()
        changes = (
            {"foreign_user_scope": self.owner}, {"second_agent_scope": self.owner},
            {"foreign_user_scope": replace(self.foreign, tenant="another-tenant")},
            {"ssl_context": insecure},
        )
        for change in changes:
            with self.subTest(change=list(change)), self.assertRaises(ValueError):
                self.run_probe(**change)
        self.assertEqual(self.service.calls, [])

    def test_evidence_is_journaled_before_mutation_and_never_reports_early_success(self):
        snapshots = []
        self.run_probe(evidence_writer=lambda report: snapshots.append(json.loads(json.dumps(report))))
        self.assertEqual(snapshots[1]["mutations"][0]["status"], "unconfirmed")
        self.assertEqual(snapshots[-1]["status"], "passed")
        self.assertTrue(snapshots[-1]["cleanup_complete"])
        self.assertFalse(any(report["status"] == "passed" for report in snapshots[:-1]))

    def test_cli_uses_token_files_and_exclusive_private_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            scopes = directory / "scopes.json"
            scopes.write_text(json.dumps({"owner": asdict(self.owner), "foreign_user": asdict(self.foreign),
                                         "second_agent": asdict(self.second)}))
            token = directory / "token"
            token.write_text("test-token\n")
            report_path = directory / "report.json"
            arguments = ["--base-url", "https://test.invalid", "--scope-file", str(scopes),
                         "--token-file", str(token), "--read-chunk-bytes", "8", "--report", str(report_path)]
            with redirect_stdout(io.StringIO()):
                self.assertEqual(PROBE.main(arguments), 0)
            evidence = report_path.read_text()
            self.assertEqual(json.loads(evidence)["status"], "passed")
            self.assertEqual(json.loads(evidence)["read_chunk_bytes"], 8)
            self.assertEqual(report_path.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                PROBE.report_writer(report_path)
            self.assertEqual(report_path.read_text(), evidence)
            provider = PROBE.token_file(token)
            self.assertEqual(provider(), "test-token")
            token.write_text("rotated-token\n")
            self.assertEqual(provider(), "rotated-token")


if __name__ == "__main__":
    unittest.main()
