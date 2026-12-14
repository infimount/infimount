"""Transport/unit contracts, including the real pinned DeepAgents protocol.

The in-memory service below is deliberately a test double. These tests do not
qualify HTTP, SQL persistence, Keycloak, or a deployed consuming application.
"""
from __future__ import annotations

import asyncio
import base64
from dataclasses import FrozenInstanceError, asdict
import hashlib
import importlib.util
import inspect
import json
import pickle
import sys
from threading import RLock
from types import SimpleNamespace
import unittest
from unittest import mock
import uuid

from infimount.workspace import (
    WorkspaceClient, WorkspaceError, WorkspaceScope, normalize_path,
)
from infimount.sandbox import materialize, commit, amaterialize, acommit


class FakeService:
    def __init__(self):
        self.files = {}
        self.grants = {}
        self.receipts = {}
        self.calls = []
        self.lock = RLock()
        self.after_read = None
        self.forbid_delete = set()
        self.grant_url = None

    def key(self, scope, path):
        return tuple(sorted(scope.items())), path

    def missing(self, path):
        return {
            "path": path, "revision": None, "exists": False, "size_bytes": 0,
            "sha256": None, "content_type": None, "updated_at_unix_seconds": None,
        }

    def metadata(self, scope, path):
        record = self.files.get(self.key(scope, path))
        return dict(record["metadata"]) if record else self.missing(path)

    def apply(self, scope, path, revision, content, content_type=None, display_name=None):
        metadata = {
            "path": path, "revision": revision, "exists": content is not None,
            "size_bytes": len(content) if content is not None else 0,
            "sha256": hashlib.sha256(content).hexdigest() if content is not None else None,
            "content_type": content_type, "updated_at_unix_seconds": 1,
        }
        if display_name is not None:
            metadata["display_name"] = display_name
        self.files[self.key(scope, path)] = {"metadata": metadata, "content": content}
        return dict(metadata)

    def exchange(self, method, url, body, headers):
        with self.lock:
            self.calls.append((method, url, body, dict(headers)))
            if headers["Authorization"] != "Bearer test-token":
                return 401, {"error": "unauthorized"}
            if method == "PUT":
                grant = self.grants[url.rsplit("/", 1)[-1]]
                if len(body) != grant["size_bytes"] or hashlib.sha256(body).hexdigest() != grant["sha256"]:
                    return 400, {"error": "invalid_request"}
                grant["content"] = body
                return 200, {}
            request = json.loads(body)
            scope, operation = request["scope"], request["operation"]
            path = request.get("path")
            if operation == "stat":
                return 200, self.metadata(scope, path)
            if operation == "list":
                prefix, after = request["prefix"], request["after"]
                entries = [
                    dict(value["metadata"]) for (owner, name), value in sorted(self.files.items())
                    if owner == tuple(sorted(scope.items()))
                    and (not prefix or name == prefix or name.startswith(prefix + "/"))
                    and (after is None or name > after)
                    and (request["include_deleted"] or value["metadata"]["exists"])
                ]
                page = entries[:request["limit"]]
                return 200, {
                    "entries": page,
                    "next_after": page[-1]["path"] if len(entries) > len(page) else None,
                }
            if operation == "read":
                metadata = self.metadata(scope, path)
                if not metadata["exists"]:
                    return 404, {"error": "not_found"}
                if request.get("revision", metadata["revision"]) != metadata["revision"]:
                    return 409, {"error": "conflict"}
                content = self.files[self.key(scope, path)]["content"]
                start = request["offset"]
                part = content[start:start + request["length"]]
                result = {
                    **metadata, "content": base64.b64encode(part).decode(),
                    "next_offset": start + len(part) if start + len(part) < len(content) else None,
                }
                if self.after_read:
                    callback, self.after_read = self.after_read, None
                    callback()
                return 200, result
            if operation == "create_upload":
                key = self.key(scope, request["operation_id"])
                if key in self.receipts:
                    return 200, {**self.receipts[key], "state": "committed"}
                if self.metadata(scope, path)["revision"] != request["expected_revision"]:
                    return 409, {"error": "conflict"}
                existing = next((identifier for identifier, grant in self.grants.items()
                                 if grant["scope"] == scope
                                 and grant["operation_id"] == request["operation_id"]), None)
                upload_id = existing or str(uuid.uuid4())
                if existing is None:
                    self.grants[upload_id] = {**request, "content": None}
                return 200, {
                    "upload_id": upload_id,
                    "url": self.grant_url or "https://test.invalid/uploads/" + upload_id,
                    "method": "PUT", "requires_authorization": True,
                    "delivery": "proxy",
                    "state": "ready" if self.grants[upload_id]["content"] is not None else "created",
                }
            if operation == "complete_upload":
                grant = self.grants[request["upload_id"]]
                if scope != grant["scope"]:
                    return 403, {"error": "forbidden"}
                current = self.metadata(scope, grant["path"])
                if current["revision"] != grant["expected_revision"]:
                    return 409, {"error": "conflict"}
                if grant["content"] is None:
                    return 409, {"error": "conflict"}
                result = self.apply(
                    scope, grant["path"], str(uuid.uuid4()),
                    grant["content"], grant.get("content_type"), grant.get("display_name"),
                )
                result["upload_id"] = request["upload_id"]
                self.receipts[self.key(scope, grant["operation_id"])] = result
                return 200, {**result, "state": "committed"}
            if operation == "delete":
                if path in self.forbid_delete:
                    return 403, {"error": "forbidden"}
                key = self.key(scope, request["operation_id"])
                if key in self.receipts:
                    return 200, self.receipts[key]
                current = self.metadata(scope, path)
                if not current["exists"] or current["revision"] != request["expected_revision"]:
                    return 409, {"error": "conflict"}
                result = self.apply(
                    scope, path, str(uuid.uuid4()), None,
                    display_name=current.get("display_name"),
                )
                self.receipts[key] = result
                return 200, result
            if operation == "abort_upload":
                return 200, {}
            raise AssertionError(operation)


class TestClient(WorkspaceClient):
    __test__ = False

    def __init__(self, service, *, user="user-a", agent="agent-a", tenant="tenant-a", **kwargs):
        self.service = service
        super().__init__(
            "https://test.invalid",
            WorkspaceScope("https://issuer.invalid", tenant, user, agent),
            lambda: "test-token", page_size=2, read_chunk_bytes=4, **kwargs,
        )

    def _exchange(self, method, url, body, headers):
        status, response = self.service.exchange(method, url, body, headers)
        return status, json.dumps(response).encode()


class FakeSandbox:
    def __init__(self):
        self.files = {}
        self.calls = []

    def upload_files(self, files):
        self.calls.append(("upload", files))
        for path, content in files:
            self.files[path] = content
        return [SimpleNamespace(path=path, error=None) for path, _ in files]

    def download_files(self, paths):
        self.calls.append(("download", paths))
        return [
            SimpleNamespace(
                path=path, content=self.files.get(path),
                error=None if path in self.files else "file_not_found",
            )
            for path in paths
        ]


class WorkspaceClientTests(unittest.TestCase):
    def setUp(self):
        self.service = FakeService()
        self.client = TestClient(self.service)

    def test_remote_import_and_lazy_native_public_names(self):
        import infimount
        sentinel = object()
        previous = infimount.__dict__.pop("NativeClient", sentinel)
        fake = SimpleNamespace(NativeClient=object())
        try:
            with mock.patch("importlib.import_module", return_value=fake) as importer:
                self.assertIs(infimount.__getattr__("NativeClient"), fake.NativeClient)
                importer.assert_called_once_with("infimount._native")
            with self.assertRaises(AttributeError):
                infimount.__getattr__("not_a_public_name")
        finally:
            infimount.__dict__.pop("NativeClient", None)
            if previous is not sentinel:
                infimount.__dict__["NativeClient"] = previous

    def test_scope_is_fixed_and_never_a_model_operation_argument(self):
        with self.assertRaises(FrozenInstanceError):
            self.client.scope.agent_id = "other"
        with self.assertRaises(AttributeError):
            self.client.scope = WorkspaceScope("issuer", "tenant", "user", "agent")
        self.client.write("/same", b"a", expected_revision=None)
        other_user = TestClient(self.service, user="user-b")
        other_agent = TestClient(self.service, agent="agent-b")
        other_tenant = TestClient(self.service, tenant="tenant-b")
        for other in (other_user, other_agent, other_tenant):
            self.assertFalse(other.stat("/same").exists)
            self.assertEqual(list(other.list()), [])
        for method, _, body, _ in self.service.calls:
            if method == "POST":
                self.assertIn("scope", json.loads(body))
        self.assertNotIn("test-token", repr(self.client))
        with self.assertRaises(TypeError):
            pickle.dumps(self.client)

    def test_pages_bytes_zero_files_and_tombstone_recreation(self):
        for index in range(5):
            self.client.write(f"/dir/{index}", bytes([index, 255]) * 5, expected_revision=None)
        self.assertEqual(len(list(self.client.list("/dir"))), 5)
        self.assertEqual(self.client.read("/dir/4").content, bytes([4, 255]) * 5)
        empty = self.client.write("/empty", b"", expected_revision=None)
        self.assertEqual(self.client.read("/empty").content, b"")
        tombstone = self.client.delete("/empty", expected_revision=empty.revision)
        self.assertFalse(tombstone.exists)
        self.assertEqual(self.client.stat("/empty").revision, tombstone.revision)
        with self.assertRaises(WorkspaceError) as conflict:
            self.client.write("/empty", b"bad", expected_revision=None)
        self.assertEqual(conflict.exception.code, "conflict")
        recreated = self.client.write("/empty", b"new", expected_revision=tombstone.revision)
        self.assertNotEqual(recreated.revision, empty.revision)

    def test_fresh_client_session_and_replay_share_durable_service_state(self):
        operation_id = str(uuid.uuid4())
        first = self.client.write("/notes", b"persistent", expected_revision=None, operation_id=operation_id)
        next_session = TestClient(self.service)
        self.assertEqual(next_session.read("/notes").content, b"persistent")
        put_count = sum(call[0] == "PUT" for call in self.service.calls)
        replay = next_session.write("/notes", b"persistent", expected_revision=None, operation_id=operation_id)
        self.assertEqual(replay.revision, first.revision)
        self.assertEqual(sum(call[0] == "PUT" for call in self.service.calls), put_count)

    def test_ready_upload_replay_completes_without_second_put(self):
        operation_id = str(uuid.uuid4())
        content = b"resume"
        grant = self.client._call(
            "create_upload", path="resume", expected_revision=None, operation_id=operation_id,
            size_bytes=len(content), sha256=hashlib.sha256(content).hexdigest(),
        )
        self.client._request("PUT", grant["url"], content, "application/octet-stream")
        self.client.write("/resume", content, expected_revision=None, operation_id=operation_id)
        self.assertEqual(sum(call[0] == "PUT" for call in self.service.calls), 1)
        self.assertEqual(self.client.read("/resume").content, content)

    def test_changed_revision_during_chunked_read_fails_instead_of_mixing(self):
        original = self.client.write("/file", b"12345678", expected_revision=None)
        self.service.after_read = lambda: self.service.apply(
            asdict(self.client.scope), "file", str(uuid.uuid4()), b"abcdefgh",
        )
        with self.assertRaises(WorkspaceError) as failure:
            self.client.read("/file", revision=original.revision)
        self.assertEqual(failure.exception.code, "conflict")

    def test_no_cross_origin_upload_and_invalid_path_rejected(self):
        self.service.grant_url = "https://attacker.invalid/steal"
        with self.assertRaises(WorkspaceError) as failure:
            self.client.write("/file", b"secret bytes", expected_revision=None)
        self.assertEqual(failure.exception.code, "invalid_response")
        self.assertFalse(any(call[0] == "PUT" for call in self.service.calls))
        for path in ("../other", "/a/../other", "/a\\other", "/a//b", "/a/\x00"):
            with self.assertRaises(WorkspaceError):
                normalize_path(path)
        with self.assertRaises(ValueError):
            WorkspaceClient("http://test.invalid", self.client.scope, lambda: "test-token")

    def test_sandbox_partial_commits_reject_stale_base_and_keep_credentials_out(self):
        initial = self.client.write("/notes", b"base", expected_revision=None)
        sandbox = FakeSandbox()
        snapshot = materialize(self.client, sandbox, ["/notes", "/output"])
        other = TestClient(self.service)
        other.write("/notes", b"other session", expected_revision=initial.revision)
        sandbox.files["/workspace/notes"] = b"stale sandbox"
        sandbox.files["/workspace/output"] = b"new output"
        results = commit(self.client, sandbox, snapshot, ["/notes", "/output"])
        self.assertEqual([(x.status, x.error) for x in results], [("error", "conflict"), ("committed", None)])
        self.assertEqual(self.client.read("/notes").content, b"other session")
        self.assertEqual(self.client.read("/output").content, b"new output")
        self.assertNotIn("test-token", repr(sandbox.calls))
        self.assertNotIn("test-token", repr(snapshot))
        with self.assertRaises(WorkspaceError):
            commit(TestClient(self.service, user="other"), sandbox, snapshot, ["/output"])

    def test_new_sandbox_output_reconciles_lost_response_and_tombstone_recreation(self):
        class LostCompletionClient(TestClient):
            def __init__(self, service):
                super().__init__(service)
                self.lose_completion = True

            def _exchange(self, method, url, body, headers):
                result = super()._exchange(method, url, body, headers)
                if (self.lose_completion and method == "POST"
                        and json.loads(body)["operation"] == "complete_upload"):
                    self.lose_completion = False
                    raise WorkspaceError("unavailable")
                return result

        for prior_tombstone in (False, True):
            with self.subTest(prior_tombstone=prior_tombstone):
                path = "/recreated-output" if prior_tombstone else "/new-output"
                if prior_tombstone:
                    prior = self.client.write(path, b"previous", expected_revision=None)
                    self.client.delete(path, expected_revision=prior.revision)
                client = LostCompletionClient(self.service)
                sandbox = FakeSandbox()
                snapshot = materialize(client, sandbox, [])
                sandbox.files["/workspace" + path] = b"completed output"
                first = commit(client, sandbox, snapshot, [path])[0]
                self.assertEqual((first.status, first.error), ("error", "unavailable"))
                self.assertEqual(self.client.read(path).content, b"completed output")
                puts = sum(call[0] == "PUT" for call in self.service.calls)
                replay = commit(client, sandbox, snapshot, [path])[0]
                self.assertEqual(replay.status, "unchanged")
                self.assertEqual(sum(call[0] == "PUT" for call in self.service.calls), puts)

                current = self.client.stat(path)
                self.client.write(path, b"another writer", expected_revision=current.revision)
                conflict = commit(client, sandbox, snapshot, [path])[0]
                self.assertEqual((conflict.status, conflict.error), ("error", "conflict"))
                self.assertEqual(self.client.read(path).content, b"another writer")

    def test_sandbox_unchanged_missing_and_explicit_delete(self):
        self.client.write("/file", b"keep", expected_revision=None)
        sandbox = FakeSandbox()
        snapshot = materialize(self.client, sandbox, ["/file"])
        self.assertEqual(commit(self.client, sandbox, snapshot, ["/file"])[0].status, "unchanged")
        del sandbox.files["/workspace/file"]
        self.assertEqual(commit(self.client, sandbox, snapshot, ["/file"])[0].status, "error")
        self.assertTrue(self.client.stat("/file").exists)
        outcome = commit(self.client, sandbox, snapshot, [], deleted_paths=["/file"])[0]
        self.assertEqual(outcome.status, "deleted")
        self.assertFalse(self.client.stat("/file").exists)

    def test_async_sandbox_helpers(self):
        async def scenario():
            self.client.write("/file", b"base", expected_revision=None)
            sandbox = FakeSandbox()
            snapshot = await amaterialize(self.client, sandbox, ["/file"])
            sandbox.files["/workspace/file"] = b"updated"
            self.assertEqual((await acommit(self.client, sandbox, snapshot, ["/file"]))[0].status, "committed")
        asyncio.run(scenario())


_HAS_DEEPAGENTS = importlib.util.find_spec("deepagents") is not None


@unittest.skipUnless(_HAS_DEEPAGENTS, "install the pinned deepagents extra for protocol qualification")
class DeepAgentsProtocolTests(unittest.TestCase):
    def setUp(self):
        from infimount.deepagents import InfimountBackend
        self.service = FakeService()
        self.client = TestClient(self.service)
        self.backend = InfimountBackend(self.client)

    def test_real_protocol_types_write_upsert_and_line_windows(self):
        from deepagents.backends.protocol import BackendProtocol, ReadResult, WriteResult
        self.assertIsInstance(self.backend, BackendProtocol)
        self.assertIsInstance(self.backend.write("/notes", "a\r\nb\r\nc"), WriteResult)
        result = self.backend.read("/notes", offset=1, limit=1)
        self.assertIsInstance(result, ReadResult)
        self.assertEqual(result.file_data["content"], "b\n")
        self.assertEqual((result.start_line, result.end_line, result.next_offset), (2, 2, 2))
        before = len(self.service.calls)
        self.assertTrue(self.backend.read("/missing", limit=0).no_lines_requested)
        self.assertEqual(len(self.service.calls), before)
        self.assertIsNone(self.backend.write("/notes", "replacement").error)
        self.assertEqual(self.backend.read("/notes").file_data["content"], "replacement")
        self.assertEqual(self.backend.read("/notes", offset=-2).start_line, 1)

    def test_stale_session_whole_write_and_exact_edit_conflicts(self):
        from infimount.deepagents import InfimountBackend
        self.backend.write("/file", "two two")
        other = InfimountBackend(TestClient(self.service))
        other.read("/file")
        self.assertIsNotNone(self.backend.edit("/file", "two", "three").error)
        self.assertEqual(self.backend.edit("/file", "two", "three", replace_all=True).occurrences, 2)
        self.assertIn("conflict", other.write("/file", "stale").error)
        self.assertEqual(self.client.read("/file").content, b"three three")
        self.assertIsNotNone(self.backend.edit("/file", "", "bad").error)

    def test_binary_batches_listing_glob_and_literal_grep(self):
        uploaded = self.backend.upload_files([
            ("/a.py", b"A.b\nA.b\n"), ("/src/b.py", b"unrelated"),
            ("/binary", b"\x00\xff"), ("/empty", b""),
        ])
        self.assertTrue(all(x.error is None for x in uploaded))
        self.assertEqual(self.backend.download_files(["/binary"])[0].content, b"\x00\xff")
        self.assertEqual(self.backend.download_files(["/missing"])[0].error, "file_not_found")
        self.assertEqual(self.backend.read("/binary").file_data["encoding"], "base64")
        self.assertIsNotNone(self.backend.edit("/binary", "a", "b").error)
        self.assertIn("/src/", [x["path"] for x in self.backend.ls("/").entries])
        self.assertEqual(
            [x["path"] for x in self.backend.glob("*.py").matches],
            ["/a.py", "/src/b.py"],
        )
        self.assertIsNotNone(self.backend.glob("../*").error)
        self.assertEqual(self.backend.grep("A.b", max_count=2).truncated, False)
        self.assertEqual(self.backend.grep("a.b", ignore_case=True, max_count=1).truncated, True)
        self.assertEqual(self.backend.grep("A.*").matches, [])

    def test_recursive_delete_has_explicit_partial_result(self):
        self.backend.write("/tree/a", "first")
        self.backend.write("/tree/locked", "second")
        self.service.forbid_delete.add("tree/locked")
        result = self.backend.delete("/tree")
        self.assertIn("Deleted 1", result.error)
        self.assertFalse(self.client.stat("/tree/a").exists)
        self.assertTrue(self.client.stat("/tree/locked").exists)

    def test_all_async_protocol_operations(self):
        async def scenario():
            self.assertIsNone((await self.backend.awrite("/a", "one")).error)
            self.assertIsNone((await self.backend.aread("/a")).error)
            self.assertEqual((await self.backend.aedit("/a", "one", "two")).occurrences, 1)
            self.assertEqual(len((await self.backend.als("/")).entries), 1)
            self.assertEqual(len((await self.backend.aglob("*")).matches), 1)
            self.assertEqual(len((await self.backend.agrep("two")).matches), 1)
            self.assertIsNone((await self.backend.aupload_files([("/b", b"binary")]))[0].error)
            self.assertEqual((await self.backend.adownload_files(["/b"]))[0].content, b"binary")
            self.assertIsNone((await self.backend.adelete("/b")).error)
        asyncio.run(scenario())

    def test_real_filesystem_middleware_accepts_initialized_backend(self):
        from deepagents.middleware.filesystem import FilesystemMiddleware
        middleware = FilesystemMiddleware(backend=self.backend)
        tools = {tool.name: tool for tool in middleware.tools}
        runtime = SimpleNamespace(tool_call_id="contract-test")
        written = tools["write_file"].func(file_path="/tool", content="alpha", runtime=runtime)
        self.assertEqual(written.status, "success")
        edited = tools["edit_file"].func(
            file_path="/tool", old_string="alpha", new_string="beta", runtime=runtime,
        )
        self.assertEqual(edited.status, "success")
        listed = tools["ls"].func(path="/", runtime=runtime)
        self.assertEqual(listed.status, "success")

    def test_filesystem_permission_denies_canonical_and_alias_paths(self):
        from deepagents.middleware.filesystem import FilesystemMiddleware, FilesystemPermission

        content = "synthetic-content-for-permission-regression"
        self.assertIsNone(self.backend.write("/secret", content).error)
        self.assertEqual(self.client.read("/secret").content, content.encode())
        rule = FilesystemPermission(paths=["/secret"], operations=["read"], mode="deny")
        # Current versions expose permissions publicly. The legacy version's
        # real middleware uses the same rule through its earlier keyword.
        permission_key = (
            "permissions" if "permissions" in inspect.signature(FilesystemMiddleware).parameters
            else "_permissions"
        )
        middleware = FilesystemMiddleware(backend=self.backend, **{permission_key: [rule]})
        read = next(tool for tool in middleware.tools if tool.name == "read_file")
        runtime = SimpleNamespace(tool_call_id="permission-alias-regression")
        for path in ("/secret", "//secret", "///secret", "/secret/", "secret", "/./secret"):
            with self.subTest(path=path):
                self.service.calls.clear()
                result = read.func(file_path=path, runtime=runtime)
                self.assertEqual(result.status, "error")
                self.assertNotIn(content, str(result.content))
                operations = [
                    json.loads(body).get("operation")
                    for method, _, body, _ in self.service.calls if method == "POST"
                ]
                self.assertNotIn("read", operations)


if __name__ == "__main__":
    unittest.main()
