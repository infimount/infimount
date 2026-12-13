"""Scoped operations and actual optional harnesses, with a fake HTTP transport.

The strict qualification runner requires each selected framework and rejects
skips. Base-wheel tests can run without installing these optional dependencies.
Production-process graph qualification is separate.
"""
from __future__ import annotations

import asyncio
import base64
import importlib.util
import json
import pickle
import unittest
import uuid

from infimount.tools import WorkspaceTools
from infimount.workspace import WorkspaceError
from test_user_library import library_client
from test_workspace import FakeService, TestClient


WORKSPACE_NAMES = {
    "workspace_stat", "workspace_list", "workspace_read", "workspace_write", "workspace_delete",
}


class WorkspaceToolTests(unittest.TestCase):
    def setUp(self):
        self.service = FakeService()
        self.client = TestClient(self.service)
        self.tools = WorkspaceTools(self.client)

    def test_single_pages_continue_without_total_cap_and_reads_pin_revisions(self):
        for index in range(5):
            self.client.write(f"/folder/{index}.txt", b"abcdefghij", expected_revision=None)
        paths, after = [], None
        while True:
            result = self.tools.workspace_list("/folder", after=after)
            self.assertTrue(result["ok"])
            self.assertLessEqual(len(result["entries"]), 2)
            paths.extend(item["path"] for item in result["entries"])
            after = result["next_after"]
            if after is None:
                break
        self.assertEqual(paths, [f"/folder/{index}.txt" for index in range(5)])
        first = self.tools.workspace_read(paths[0])
        self.assertEqual((first["content"], first["next_offset"]), ("abcd", 4))
        before = len(self.service.calls)
        self.assertEqual(self.tools.workspace_read(paths[0], offset=4)["error"], "invalid_request")
        self.assertEqual(len(self.service.calls), before)
        revision = first["metadata"]["revision"]
        second = self.tools.workspace_read(paths[0], offset=4, revision=revision)
        self.assertEqual((second["content"], second["next_offset"]), ("efgh", 8))
        self.client.write(paths[0], b"new bytes", expected_revision=revision)
        self.assertEqual(self.tools.workspace_read(paths[0], offset=8, revision=revision)["error"], "conflict")

    def test_binary_and_utf8_boundary_pages_preserve_exact_bytes(self):
        raw = "abc\u20acZ".encode()
        result = self.tools.workspace_write("/unicode.txt", base64.b64encode(raw).decode(), None, encoding="base64")
        self.assertTrue(result["ok"])
        revision = result["metadata"]["revision"]
        first = self.tools.workspace_read("/unicode.txt", revision=revision)
        second = self.tools.workspace_read("/unicode.txt", offset=first["next_offset"], revision=revision)
        self.assertEqual(first["encoding"], "base64")
        self.assertEqual(second["encoding"], "base64")
        self.assertEqual(base64.b64decode(first["content"]) + base64.b64decode(second["content"]), raw)
        self.assertIsNone(second["next_offset"])
        self.assertEqual(self.tools.workspace_write("/bad", "@@", None, encoding="base64")["error"], "invalid_request")
        self.assertEqual(self.tools.workspace_write("/bad", "text", None, encoding="unknown")["error"], "invalid_request")
        self.assertEqual(self.tools.workspace_read("/unicode.txt", offset=-1)["error"], "invalid_request")

    def test_explicit_cas_operation_replay_and_tombstone_recreation(self):
        identifier = str(uuid.uuid4())
        first = self.tools.workspace_write("/result.txt", "first", None, operation_id=identifier)
        self.assertTrue(first["ok"])
        self.assertEqual(first, self.tools.workspace_write("/result.txt", "first", None, operation_id=identifier))
        revision = first["metadata"]["revision"]
        changed = self.tools.workspace_write("/result.txt", "second", revision)
        self.assertTrue(changed["ok"])
        stale = self.tools.workspace_write("/result.txt", "stale", revision)
        self.assertEqual(stale["error"], "conflict")
        self.assertIsNotNone(stale["operation_id"])
        self.assertEqual(self.client.read("/result.txt").content, b"second")
        self.assertEqual(self.tools.workspace_delete("/result.txt", revision)["error"], "conflict")
        removed = self.tools.workspace_delete("/result.txt", changed["metadata"]["revision"])
        self.assertFalse(removed["metadata"]["exists"])
        self.assertEqual(self.tools.workspace_write("/result.txt", "recreate", None)["error"], "conflict")
        self.assertTrue(self.tools.workspace_write("/result.txt", "recreate", removed["metadata"]["revision"])["ok"])

    def test_invalid_retry_ids_are_rejected_before_storage(self):
        first = self.client.write("/result.txt", b"existing", expected_revision=None)
        for identifier in ("", False):
            before = len(self.service.calls)
            self.assertEqual(self.tools.workspace_write("/new.txt", "new", None, operation_id=identifier)["error"], "invalid_request")
            self.assertEqual(self.tools.workspace_delete("/result.txt", first.revision, operation_id=identifier)["error"], "invalid_request")
            self.assertEqual(len(self.service.calls), before)
        self.assertEqual(self.client.read("/result.txt").content, b"existing")

    def test_selected_inputs_are_bound_read_only_and_never_browse_library(self):
        library = library_client(self.service)
        files = [library.upload(f"input-{i}.txt", b"original") for i in range(4)]
        selection = library.select_inputs(self.client.scope, {f"/source/{i}.txt": f.file_id for i, f in enumerate(files[:3])})
        inputs = library.inputs(selection, agent_scope=self.client.scope)
        tools = WorkspaceTools(self.client, inputs=inputs)
        self.assertEqual({item.__name__ for item in tools.functions()}, WORKSPACE_NAMES | {"input_list", "input_read"})
        self.service.calls.clear()
        first = tools.input_list()
        self.assertEqual([item["path"] for item in first["entries"]], ["/source/0.txt", "/source/1.txt"])
        last = tools.input_list(after=first["next_after"])
        self.assertEqual([item["path"] for item in last["entries"]], ["/source/2.txt"])
        self.assertIsNone(last["next_after"])
        self.assertEqual(tools.input_read("/source/0.txt")["content"], "orig")
        self.assertEqual(tools.input_read("/not-selected.txt")["error"], "not_found")
        requests = [json.loads(body) for method, _, body, _ in self.service.calls if method == "POST"]
        self.assertNotIn("list", {request["operation"] for request in requests})
        self.assertNotIn(files[3].file_id, {request.get("path") for request in requests})
        self.assertTrue(tools.workspace_write("/source/0.txt", "workspace copy", None)["ok"])
        self.assertEqual(library.read_file(files[0].file_id, revision=files[0].revision).content, b"original")
        with self.assertRaises(WorkspaceError):
            WorkspaceTools(TestClient(self.service, user="someone-else"), inputs=inputs)
        with self.assertRaises(TypeError):
            WorkspaceTools(library._client)

    def test_revocation_and_sanitized_errors_keep_credentials_out_of_results(self):
        self.assertEqual({item.__name__ for item in self.tools.functions()}, WORKSPACE_NAMES)
        self.assertEqual(self.tools.input_read("/x")["error"], "forbidden")
        self.client._token_provider = lambda: (_ for _ in ()).throw(RuntimeError("private gateway credential"))
        before = len(self.service.calls)
        result = self.tools.workspace_stat("/x")
        self.assertEqual(result["error"], "unauthorized")
        self.assertEqual(len(self.service.calls), before)
        self.assertNotIn("private gateway credential", json.dumps(result))
        self.assertNotIn("test-token", repr(self.tools))
        with self.assertRaises(TypeError):
            pickle.dumps(self.tools)


@unittest.skipUnless(importlib.util.find_spec("langgraph"), "optional LangGraph dependency")
class LangGraphToolTests(unittest.TestCase):
    def setUp(self):
        self.service = FakeService()
        self.client = TestClient(self.service)

    def test_schema_sync_and_real_async_toolnode_across_threads(self):
        from infimount.langgraph import create_workspace_tools
        from langchain_core.messages import AIMessage, ToolMessage
        from langgraph.graph import StateGraph, MessagesState, START, END
        from langgraph.prebuilt import ToolNode
        from langgraph.checkpoint.memory import InMemorySaver

        tools = create_workspace_tools(self.client)
        by_name = {tool.name: tool for tool in tools}
        self.assertEqual(set(by_name), WORKSPACE_NAMES)
        forbidden = {"scope", "token", "user_subject", "tenant", "agent_id", "base_url"}
        for tool in tools:
            schema = tool.args_schema.model_json_schema()
            self.assertTrue(forbidden.isdisjoint(schema["properties"]))
            self.assertIsNotNone(tool.coroutine)
        self.assertIn("expected_revision", by_name["workspace_write"].args_schema.model_json_schema()["required"])
        first = by_name["workspace_write"].invoke({"path": "/result.txt", "content": "saved", "expected_revision": None})
        self.assertTrue(first["ok"])
        revision = first["metadata"]["revision"]
        checkpointer = InMemorySaver()

        def graph_for(client):
            builder = StateGraph(MessagesState)
            builder.add_node("files", ToolNode(create_workspace_tools(client)))
            builder.add_edge(START, "files")
            builder.add_edge("files", END)
            return builder.compile(checkpointer=checkpointer)

        async def call(graph, thread, name, arguments):
            response = await graph.ainvoke({"messages": [AIMessage(content="", tool_calls=[{
                "name": name, "args": arguments, "id": str(uuid.uuid4()), "type": "tool_call",
            }])]}, {"configurable": {"thread_id": thread}})
            message = next(item for item in reversed(response["messages"]) if isinstance(item, ToolMessage))
            return json.loads(message.content)

        async def scenario():
            graph = graph_for(self.client)
            read = await call(graph, "first", "workspace_read", {"path": "/result.txt"})
            self.assertEqual(read["content"], "save")
            fresh_client = TestClient(self.service)
            fresh_graph = graph_for(fresh_client)
            self.assertEqual((await call(fresh_graph, "second", "workspace_stat", {"path": "/result.txt"}))["metadata"]["revision"], revision)
            current = fresh_client.write("/result.txt", b"newer", expected_revision=revision)
            stale = await call(graph, "first", "workspace_write", {"path": "/result.txt", "content": "stale", "expected_revision": revision})
            self.assertEqual(stale["error"], "conflict")
            self.assertEqual(self.client.stat("/result.txt").revision, current.revision)
            self.client._token_provider = lambda: (_ for _ in ()).throw(PermissionError("membership revoked"))
            count = len(self.service.calls)
            denied = await call(graph, "first", "workspace_read", {"path": "/result.txt"})
            self.assertEqual(denied["error"], "unauthorized")
            self.assertEqual(len(self.service.calls), count)
            self.assertEqual(len(checkpointer.storage), 2)
            self.assertNotIn(b"test-token", repr(checkpointer.storage).encode())

        asyncio.run(scenario())


@unittest.skipUnless(importlib.util.find_spec("fastmcp"), "optional FastMCP dependency")
class FastMCPToolTests(unittest.TestCase):
    def test_actual_in_process_client_schemas_bytes_conflicts_and_selected_inputs(self):
        from fastmcp import Client
        from infimount.mcp import create_workspace_server

        service = FakeService()
        client = TestClient(service)
        library = library_client(service)
        original = library.upload("source.txt", b"original")
        selection = library.select_inputs(client.scope, {"/source.txt": original.file_id})
        server = create_workspace_server(client, inputs=library.inputs(selection, agent_scope=client.scope))

        async def scenario():
            async with Client(server) as connected:
                tools = await connected.list_tools()
                self.assertEqual({tool.name for tool in tools}, WORKSPACE_NAMES | {"input_list", "input_read"})
                for tool in tools:
                    schema = getattr(tool, "input_schema", None) or tool.inputSchema
                    self.assertTrue({"scope", "token", "agent_id", "user_subject", "tenant"}.isdisjoint(schema["properties"]))
                async def call(name, arguments):
                    result = await connected.call_tool(name, arguments, raise_on_error=False)
                    self.assertFalse(result.is_error)
                    self.assertIsInstance(result.structured_content, dict)
                    return result.structured_content

                written = await call("workspace_write", {"path": "/out.bin", "content": "AP8=", "encoding": "base64", "expected_revision": None})
                self.assertTrue(written["ok"])
                read = await call("workspace_read", {"path": "/out.bin"})
                self.assertEqual((read["encoding"], read["content"]), ("base64", "AP8="))
                stale = await call("workspace_write", {"path": "/out.bin", "content": "stale", "expected_revision": None})
                self.assertEqual(stale["error"], "conflict")
                selected = await call("input_read", {"path": "/source.txt"})
                self.assertEqual(selected["content"], "orig")
                self.assertEqual((await call("input_read", {"path": "/unselected"}))["error"], "not_found")
                client._token_provider = lambda: "expired-token"
                self.assertEqual((await call("workspace_stat", {"path": "/out.bin"}))["error"], "unauthorized")

        asyncio.run(scenario())


if __name__ == "__main__":
    unittest.main()
