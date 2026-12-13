"""Optional LangGraph tools for a workspace selected by trusted application code."""
from __future__ import annotations

from typing import Any

from .library import SelectedInputClient
from .tools import WorkspaceTools, async_operation
from .workspace import WorkspaceClient


def create_workspace_tools(
    client: WorkspaceClient, *, inputs: SelectedInputClient | None = None,
) -> list[Any]:
    """Return sync/async StructuredTools usable by LangGraph's ToolNode.

    Construct a fresh binding for each authorized user-agent invocation. The
    application must recheck permissions in its token supplier. Only file
    arguments are model-visible. Keep these bindings out of checkpoints.
    Requires the optional infimount[langgraph] dependencies.
    """
    from langchain_core.tools import StructuredTool

    operations = WorkspaceTools(client, inputs=inputs)
    return [
        StructuredTool.from_function(func=function, coroutine=async_operation(function))
        for function in operations.functions()
    ]
