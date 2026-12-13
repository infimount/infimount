"""User upload SDK and real DeepAgents selected-input protocol contracts.

The service transport is a test double, not provider/process qualification.
Rust/process tests separately prove scope authorization and durable immutability.
"""
from __future__ import annotations

import asyncio
from dataclasses import asdict, replace
import importlib.util
import json
import pickle
import unittest
import uuid

from infimount.library import InputSelection, SelectedFile, UserLibraryClient
from infimount.sandbox import commit, materialize_inputs, amaterialize_inputs
from infimount.workspace import UserLibraryScope, WorkspaceError, WorkspaceScope
from test_workspace import FakeSandbox, FakeService, TestClient


def library_client(service, *, issuer="https://issuer.invalid", tenant="tenant-a", user="user-a"):
    client = UserLibraryClient(
        "https://test.invalid", UserLibraryScope(issuer, tenant, user),
        lambda: "test-token", page_size=2, read_chunk_bytes=4,
    )

    def exchange(method, url, body, headers):
        status, response = service.exchange(method, url, body, headers)
        return status, json.dumps(response).encode()

    client._client._exchange = exchange
    return client


class UserLibraryTests(unittest.TestCase):
    def setUp(self):
        self.service = FakeService()
        self.library = library_client(self.service)
        self.agent = WorkspaceScope("https://issuer.invalid", "tenant-a", "user-a", "research")

    def assert_code(self, expected, action):
        with self.assertRaises(WorkspaceError) as caught:
            action()
        self.assertEqual(caught.exception.code, expected)
        return caught.exception

    def test_upload_list_download_across_sessions_and_preserve_original_name(self):
        uploaded = [self.library.upload("Report.pdf", b"a\x00\xff" * index) for index in range(5)]
        self.assertEqual(len({item.file_id for item in uploaded}), 5)
        fresh = library_client(self.service)
        self.assertEqual({file.file_id for file in fresh.list_files()}, {file.file_id for file in uploaded})
        file = fresh.get_file(uploaded[4].file_id)
        self.assertEqual(file.display_name, "Report.pdf")
        self.assertEqual(file, uploaded[4])
        self.assertEqual(
            fresh.read_file(file.file_id, revision=file.revision).content,
            b"a\x00\xff" * 4,
        )
        requests = [json.loads(body) for method, _, body, _ in self.service.calls if method == "POST"]
        self.assertTrue(all(request["scope"]["kind"] == "user_library" for request in requests))
        self.assertTrue(all("agent_id" not in request["scope"] for request in requests))

    def test_user_issuer_tenant_and_agent_workspaces_are_separate(self):
        file = self.library.upload("private.txt", b"private")
        for other in (
            library_client(self.service, user="other"),
            library_client(self.service, tenant="other"),
            library_client(self.service, issuer="https://other.invalid"),
        ):
            self.assertEqual(list(other.list_files()), [])
            self.assert_code("not_found", lambda: other.get_file(file.file_id))
        private_agent = TestClient(self.service)
        self.assertFalse(private_agent.stat(file.file_id).exists)

    def test_immutable_ids_survive_delete_and_display_name_is_metadata(self):
        file = self.library.upload("report.txt", b"first")
        self.assert_code("conflict", lambda: self.library.upload("report.txt", b"new", file_id=file.file_id))
        deleted = self.library.delete_file(file.file_id, expected_revision=file.revision)
        self.assertFalse(deleted.exists)
        self.assertEqual(deleted.display_name, "report.txt")
        self.assert_code("not_found", lambda: self.library.get_file(file.file_id))
        self.assert_code("conflict", lambda: self.library.upload("report.txt", b"new", file_id=file.file_id))
        self.assert_code("invalid_request", lambda: self.library._client.write(
            file.file_id, b"new", expected_revision=deleted.revision, display_name="report.txt",
        ))
        for name in ("", "../report.txt", "a/b", "a\\b", "control\x7f.txt", " name"):
            self.assert_code("invalid_request", lambda: self.library.upload(name, b"bad"))
        self.assert_code("invalid_request", lambda: self.library.get_file("report.txt"))

    def test_lost_completion_response_preserves_both_retry_ids(self):
        exchange = self.library._client._exchange
        lost = False

        def fail_after_commit(method, url, body, headers):
            nonlocal lost
            result = exchange(method, url, body, headers)
            if method == "POST" and json.loads(body)["operation"] == "complete_upload" and not lost:
                lost = True
                raise WorkspaceError("unavailable")
            return result

        self.library._client._exchange = fail_after_commit
        error = self.assert_code("unavailable", lambda: self.library.upload("saved.txt", b"saved"))
        self.assertIsNotNone(error.file_id)
        self.assertIsNotNone(error.operation_id)
        self.library._client._exchange = exchange
        file = self.library.upload(
            "saved.txt", b"saved", file_id=error.file_id, operation_id=error.operation_id,
        )
        self.assertEqual(file.file_id, error.file_id)
        self.assertEqual(len(list(self.library.list_files())), 1)
        self.assertNotIn("test-token", str(error))

    def test_two_agents_can_select_one_original_without_copying_it(self):
        selected_file = self.library.upload("input.txt", b"same bytes")
        self.library.upload("not-selected.txt", b"secret")
        other_agent = replace(self.agent, agent_id="writer")
        first_selection = self.library.select_inputs(self.agent, {"input.txt": selected_file.file_id})
        second_selection = self.library.select_inputs(other_agent, {"source.txt": selected_file.file_id})
        first = self.library.inputs(first_selection, agent_scope=self.agent)
        second = self.library.inputs(second_selection, agent_scope=other_agent)
        before = len(self.service.files)
        self.assertEqual(first.read("/input.txt").content, b"same bytes")
        self.assertEqual(second.read("/source.txt").content, b"same bytes")
        self.assertEqual(len(self.service.files), before)
        self.assertEqual([item.path for item in first.list()], ["/input.txt"])
        self.assertEqual([item.path for item in second.list()], ["/source.txt"])
        self.assert_code("forbidden", lambda: self.library.inputs(first_selection, agent_scope=other_agent))
        requests = [json.loads(body) for method, _, body, _ in self.service.calls if method == "POST"]
        # All reads resolve to the same original file ID, never an agent copy.
        self.assertEqual({request["path"] for request in requests if request["operation"] == "read"}, {selected_file.file_id})

    def test_unselected_paths_and_mutations_do_not_reach_library_transport(self):
        file = self.library.upload("input.txt", b"read only")
        selection = self.library.select_inputs(self.agent, {"input.txt": file.file_id})
        inputs = self.library.inputs(selection, agent_scope=self.agent)
        self.service.calls.clear()
        self.assertFalse(inputs.stat("/anything.txt").exists)
        self.assertEqual(list(inputs.list("/anything")), [])
        self.assert_code("not_found", lambda: inputs.read("/" + file.file_id))
        self.assert_code("forbidden", lambda: inputs.write("/input.txt", b"change", expected_revision=file.revision))
        self.assert_code("forbidden", lambda: inputs.delete("/input.txt", expected_revision=file.revision))
        self.assert_code("forbidden", lambda: inputs.abort_upload(str(uuid.uuid4())))
        self.assertEqual(self.service.calls, [])

    def test_selection_rejects_foreign_owner_before_lookup(self):
        for field, value in (("user_subject", "other"), ("tenant", "other"), ("user_issuer", "https://other.invalid")):
            changed = replace(self.agent, **{field: value})
            self.assert_code("forbidden", lambda: self.library.select_inputs(changed, {"input": str(uuid.uuid4())}))
        self.assertEqual(self.service.calls, [])

    def test_saved_selection_is_credential_free_strict_and_not_a_client(self):
        file = self.library.upload("input.txt", b"bytes")
        selection = self.library.select_inputs(self.agent, {"input.txt": file.file_id})
        saved = json.loads(json.dumps(selection.to_dict()))
        self.assertNotIn("test-token", json.dumps(saved))
        restored = InputSelection.from_dict(saved)
        self.assertEqual(restored, selection)
        fresh = library_client(self.service)
        inputs = fresh.inputs(restored, agent_scope=self.agent)
        self.assertEqual(inputs.read("/input.txt").content, b"bytes")
        for client in (self.library, inputs):
            self.assertNotIn("test-token", repr(client))
            with self.assertRaises(TypeError):
                pickle.dumps(client)
        for key in ("token", "physical_path", "acting_for"):
            self.assert_code("invalid_request", lambda: InputSelection.from_dict({**saved, key: "untrusted"}))
        for aliases in (("/a", "/a"), ("/a", "/a-b", "/a/input.txt")):
            self.assert_code("invalid_request", lambda: InputSelection(
                self.agent, self.library.scope,
                tuple(SelectedFile(alias, file.file_id, file.revision) for alias in aliases),
            ))

    def test_selected_inputs_never_follow_replaced_revision_and_delete_revokes_reads(self):
        file = self.library.upload("input.txt", b"original")
        selection = self.library.select_inputs(self.agent, {"input.txt": file.file_id})
        inputs = self.library.inputs(selection, agent_scope=self.agent)
        self.assert_code("conflict", lambda: inputs.read("/input.txt", revision=str(uuid.uuid4())))
        # Inject corrupted metadata in the double to prove the client never
        # follows a changed head, even though the production API forbids it.
        self.service.apply(
            asdict(self.library.scope), file.file_id, str(uuid.uuid4()), b"replacement",
            display_name="input.txt",
        )
        self.assert_code("conflict", lambda: inputs.stat("/input.txt"))
        self.assert_code("conflict", lambda: inputs.read("/input.txt"))
        current = self.library.get_file(file.file_id)
        self.library.delete_file(file.file_id, expected_revision=current.revision)
        self.assertEqual(list(inputs.list()), [])
        self.assert_code("not_found", lambda: inputs.read("/input.txt"))

    def test_materialize_inputs_copies_only_selected_bytes_and_has_no_writeback_manifest(self):
        file = self.library.upload("input.txt", b"original")
        self.library.upload("unselected.txt", b"hidden")
        selection = self.library.select_inputs(self.agent, {"input.txt": file.file_id})
        inputs = self.library.inputs(selection, agent_scope=self.agent)
        sandbox = FakeSandbox()
        receipt = materialize_inputs(inputs, sandbox)
        self.assertEqual(sandbox.files, {"/inputs/input.txt": b"original"})
        self.assertEqual(receipt.outcomes[0].status, "materialized")
        self.assertFalse(hasattr(receipt, "files"))
        sandbox.files["/inputs/input.txt"] = b"sandbox changed copy"
        self.assert_code("invalid_request", lambda: commit(inputs, sandbox, receipt, ["/input.txt"]))
        self.assertEqual(inputs.read("/input.txt").content, b"original")
        async_receipt = asyncio.run(amaterialize_inputs(inputs, FakeSandbox()))
        self.assertEqual(receipt, async_receipt)


@unittest.skipUnless(
    importlib.util.find_spec("deepagents") is not None,
    "install the pinned deepagents extra for protocol qualification",
)
class SelectedInputsDeepAgentsTests(unittest.TestCase):
    """Exercise the actual pinned BackendProtocol and CompositeBackend."""

    def setUp(self):
        self.service = FakeService()
        self.library = library_client(self.service)
        self.agent = WorkspaceScope("https://issuer.invalid", "tenant-a", "user-a", "research")
        from infimount.deepagents import InfimountInputsBackend
        file = self.library.upload("input.txt", b"first line\nsecond line")
        selection = self.library.select_inputs(self.agent, {"source/input.txt": file.file_id})
        self.inputs = self.library.inputs(selection, agent_scope=self.agent)
        self.backend = InfimountInputsBackend(self.inputs)

    def test_read_only_protocol_sync_and_async(self):
        self.assertIsNone(self.backend.read("/source/input.txt").error)
        self.assertEqual([item["path"] for item in self.backend.glob("**/*.txt").matches], ["/source/input.txt"])
        self.assertEqual(len(self.backend.grep("line").matches), 2)
        self.service.calls.clear()
        for result in (
            self.backend.write("/source/input.txt", "overwrite"),
            self.backend.edit("/source/input.txt", "first", "new"),
            self.backend.delete("/source"),
        ):
            self.assertIn("forbidden", result.error)
        self.assertEqual(self.backend.upload_files([("/new.txt", b"new")])[0].error, "permission_denied")
        self.assertEqual(self.service.calls, [])
        self.assertIn("forbidden", asyncio.run(self.backend.awrite("/new.txt", "new")).error)
        self.assertIsNone(asyncio.run(self.backend.aread("/source/input.txt")).error)

    def test_composite_routes_inputs_and_keeps_agent_outputs_mutable(self):
        from deepagents.backends import CompositeBackend
        from infimount.deepagents import InfimountBackend
        agent_client = TestClient(self.service, agent=self.agent.agent_id)
        backend = CompositeBackend(
            default=InfimountBackend(agent_client), routes={"/inputs/": self.backend},
        )
        self.assertIsNone(backend.read("/inputs/source/input.txt").error)
        self.assertIn("forbidden", backend.write("/inputs/source/input.txt", "change").error)
        self.assertIsNone(backend.write("/outputs/result.txt", "result").error)
        self.assertEqual(agent_client.read("/outputs/result.txt").content, b"result")
        with self.assertRaises(TypeError):
            InfimountBackend(self.library._client)

    def test_actual_agent_graph_routes_inputs_and_reuses_files_across_threads(self):
        """Run the real async harness with a deterministic model and fake HTTP.

        This closes the gap between direct backend/middleware calls and graph
        execution. It does not qualify a model provider or deployed service.
        """
        from deepagents import create_deep_agent
        from deepagents.backends import CompositeBackend
        from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
        from langchain_core.messages import AIMessage, ToolMessage
        from langgraph.checkpoint.memory import InMemorySaver
        from pydantic import Field
        from infimount.deepagents import InfimountBackend

        class ScriptedModel(FakeMessagesListChatModel):
            bound_names: list[list[str]] = Field(default_factory=list)

            def bind_tools(self, tools, **kwargs):
                self.bound_names.append([
                    tool.name if hasattr(tool, "name") else tool["name"] for tool in tools
                ])
                return self

            def get_num_tokens_from_messages(self, messages, tools=None):
                return 100

        def call(name, arguments, call_id):
            return AIMessage(content="", tool_calls=[{
                "name": name, "args": arguments, "id": call_id, "type": "tool_call",
            }])

        async def scenario():
            client = TestClient(self.service, agent=self.agent.agent_id)
            backend = CompositeBackend(
                default=InfimountBackend(client), routes={"/inputs/": self.backend},
            )
            model = ScriptedModel(responses=[
                call("read_file", {"file_path": "/inputs/source/input.txt"}, "read-input"),
                call("write_file", {
                    "file_path": "/inputs/source/input.txt", "content": "overwrite original",
                }, "deny-input-write"),
                call("write_file", {
                    "file_path": "/outputs/result.txt", "content": "saved output",
                }, "write-output"),
                call("read_file", {"file_path": "/outputs/result.txt"}, "read-output"),
                AIMessage(content="done"),
            ])
            checkpointer = InMemorySaver()
            agent = create_deep_agent(
                model=model, backend=backend, checkpointer=checkpointer,
            )
            result = await agent.ainvoke(
                {"messages": [{"role": "user", "content": "Process the selected input."}]},
                {"configurable": {"thread_id": "first-session"}},
            )
            outcomes = [item for item in result["messages"] if isinstance(item, ToolMessage)]
            self.assertEqual([item.status for item in outcomes], [
                "success", "error", "success", "success",
            ])
            self.assertIn("first line", str(outcomes[0].content))
            self.assertIn("forbidden", str(outcomes[1].content))
            self.assertIn("saved output", str(outcomes[3].content))
            self.assertEqual(self.inputs.read("/source/input.txt").content, b"first line\nsecond line")
            self.assertEqual(client.read("/outputs/result.txt").content, b"saved output")
            self.assertTrue(model.bound_names)
            self.assertTrue(all("execute" not in names for names in model.bound_names))

            # Graph history belongs to the checkpointer. Stable workspace
            # ownership lets a fresh backend see files in a different thread.
            fresh_model = ScriptedModel(responses=[
                call("read_file", {"file_path": "/outputs/result.txt"}, "fresh-read"),
                AIMessage(content="done"),
            ])
            fresh_agent = create_deep_agent(
                model=fresh_model,
                backend=InfimountBackend(TestClient(self.service, agent=self.agent.agent_id)),
                checkpointer=checkpointer,
            )
            fresh_result = await fresh_agent.ainvoke(
                {"messages": [{"role": "user", "content": "Read my previous output."}]},
                {"configurable": {"thread_id": "second-session"}},
            )
            fresh_outcomes = [
                item for item in fresh_result["messages"] if isinstance(item, ToolMessage)
            ]
            self.assertEqual(len(fresh_outcomes), 1)
            self.assertEqual(fresh_outcomes[0].status, "success")
            self.assertIn("saved output", str(fresh_outcomes[0].content))
            self.assertEqual(len(checkpointer.storage), 2)

        asyncio.run(scenario())


if __name__ == "__main__":
    unittest.main()
