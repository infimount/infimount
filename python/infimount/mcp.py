"""Optional scoped FastMCP facade embedded in a trusted application.

This module does not start a listener, select an owner from request arguments,
or implement application login. A returned server is bound to one authorized
workspace. Before exposing it over HTTP, the application must authenticate and
bind its callers to that same owner. Never share a single owner's facade across
unrelated users. Use the auth argument for an appropriate FastMCP auth provider.
"""
from __future__ import annotations

from typing import Any

from .library import SelectedInputClient
from .tools import WorkspaceTools, async_operation
from .workspace import WorkspaceClient


def create_workspace_server(
    client: WorkspaceClient, *, inputs: SelectedInputClient | None = None,
    name: str = "Infimount workspace", auth: Any = None,
) -> Any:
    """Create a FastMCP 3/4 server with scoped file tools and no shell.

    Workspace scope and selected originals come from trusted application state,
    not model arguments. Tools return structured ok/error results. The client's
    token supplier runs for every storage request, including later invocations.
    Requires optional FastMCP dependencies. This factory starts no transport.
    """
    from fastmcp import FastMCP

    operations = WorkspaceTools(client, inputs=inputs)
    server = FastMCP(
        name,
        instructions=(
            "Files belong to this already authorized workspace. Check the ok flag "
            "on every result. Supply observed revisions for mutations. Follow "
            "next_after and next_offset to continue paged results. Selected input "
            "tools expose immutable originals separately from editable workspace files."
        ),
        auth=auth,
    )
    for function in operations.functions():
        server.tool(async_operation(function))
    return server
