"""Scoped file operations shared by optional LangGraph and MCP adapters.

Construct this object in trusted application code after authorizing the user
and agent. The callable schemas contain file operations only. Application
identity, credentials and selected-input authority stay in the bound clients.
"""
from __future__ import annotations

import asyncio
import base64
from collections.abc import Callable
from dataclasses import asdict
from functools import wraps
from typing import Any, Literal
import uuid

from .library import SelectedInputClient
from .workspace import (
    WorkspaceClient, WorkspaceError, WorkspaceReadPage, WorkspaceScope,
)


def async_operation(function: Callable[..., dict[str, Any]]) -> Callable[..., Any]:
    """Keep blocking HTTPS outside harness event loops, preserving the schema."""
    @wraps(function)
    async def invoke(*args: Any, **kwargs: Any) -> dict[str, Any]:
        return await asyncio.to_thread(function, *args, **kwargs)
    return invoke


def _result(operation: Callable[[], dict[str, Any]]) -> dict[str, Any]:
    try:
        return {"ok": True, **operation()}
    except WorkspaceError as error:
        result: dict[str, Any] = {
            "ok": False, "error": error.code, "message": str(error),
        }
        if error.operation_id is not None:
            result["operation_id"] = error.operation_id
        return result


def _read_result(page: WorkspaceReadPage) -> dict[str, Any]:
    try:
        content = page.content.decode("utf-8")
        if "\x00" in content:
            raise UnicodeError
        encoding = "utf-8"
    except UnicodeError:
        content = base64.b64encode(page.content).decode("ascii")
        encoding = "base64"
    return {
        "metadata": asdict(page.metadata), "content": content, "encoding": encoding,
        "offset": page.offset, "next_offset": page.next_offset,
    }


class WorkspaceTools:
    """Five scoped workspace operations and optional read-only selected inputs.

    Results use an explicit ok flag and stable error codes. A tool error is
    returned as data to both harnesses. There are no hidden retries, implicit
    overwrites, shell tools, library browsing or authority parameters.
    """

    def __init__(
        self, client: WorkspaceClient, *, inputs: SelectedInputClient | None = None,
    ) -> None:
        if not isinstance(client, WorkspaceClient) or not isinstance(client.scope, WorkspaceScope):
            raise TypeError("An agent-scoped WorkspaceClient is required.")
        if inputs is not None and (
            not isinstance(inputs, SelectedInputClient) or inputs.scope != client.scope
        ):
            raise WorkspaceError("forbidden")
        self._client = client
        self._inputs = inputs

    def __repr__(self) -> str:
        return "WorkspaceTools(scope=<trusted>, credentials=<redacted>)"

    def __getstate__(self) -> None:
        raise TypeError("Tool bindings cannot be pickled. Persist references, not clients.")

    def functions(self) -> tuple[Callable[..., dict[str, Any]], ...]:
        result = (
            self.workspace_stat, self.workspace_list, self.workspace_read,
            self.workspace_write, self.workspace_delete,
        )
        if self._inputs is not None:
            result += (self.input_list, self.input_read)
        return result

    def workspace_stat(self, path: str) -> dict[str, Any]:
        """Inspect one scoped file, including its revision or deletion tombstone."""
        return _result(lambda: {"metadata": asdict(self._client.stat(path))})

    def workspace_list(
        self, prefix: str = "/", after: str | None = None, include_deleted: bool = False,
    ) -> dict[str, Any]:
        """List one page. Continue with next_after until null. No whole-tree snapshot."""
        def operation() -> dict[str, Any]:
            page = self._client.list_page(prefix, after=after, include_deleted=include_deleted)
            return {"entries": [asdict(entry) for entry in page.entries], "next_after": page.next_after}
        return _result(operation)

    def workspace_read(
        self, path: str, offset: int = 0, revision: str | None = None,
    ) -> dict[str, Any]:
        """Read one byte page. Continue using returned revision and next_offset.

        Content encoding is utf-8 or base64. Byte ranges can split a UTF-8
        character, in which case that page uses base64. Metadata SHA-256 is the
        whole-file digest, not independent verification of this partial range.
        """
        return _result(lambda: _read_result(self._client.read_page(path, offset=offset, revision=revision)))

    def workspace_write(
        self, path: str, content: str, expected_revision: str | None,
        encoding: Literal["utf-8", "base64"] = "utf-8",
        operation_id: str | None = None, content_type: str | None = None,
    ) -> dict[str, Any]:
        """Create or replace one file using the exact revision you observed.

        Null expected_revision means a never-created path. A deleted path needs
        its tombstone revision. Conflicts require a fresh read and an explicit
        decision. After an ambiguous error, retry identical arguments with the
        returned operation_id to reconcile that attempt. No automatic retry.
        """
        def operation() -> dict[str, Any]:
            if not isinstance(content, str):
                raise WorkspaceError("invalid_request")
            try:
                if encoding == "utf-8":
                    data = content.encode("utf-8")
                elif encoding == "base64":
                    data = base64.b64decode(content, validate=True)
                else:
                    raise WorkspaceError("invalid_request")
            except (ValueError, UnicodeError):
                raise WorkspaceError("invalid_request") from None
            identifier = operation_id if operation_id is not None else str(uuid.uuid4())
            metadata = self._client.write(
                path, data, expected_revision=expected_revision, operation_id=identifier,
                content_type=content_type,
            )
            return {"metadata": asdict(metadata), "operation_id": identifier}
        return _result(operation)

    def workspace_delete(
        self, path: str, expected_revision: str, operation_id: str | None = None,
    ) -> dict[str, Any]:
        """Delete one file only if its current revision matches. Returns a tombstone."""
        def operation() -> dict[str, Any]:
            identifier = operation_id if operation_id is not None else str(uuid.uuid4())
            metadata = self._client.delete(path, expected_revision=expected_revision, operation_id=identifier)
            return {"metadata": asdict(metadata), "operation_id": identifier}
        return _result(operation)

    def input_list(self, prefix: str = "/", after: str | None = None) -> dict[str, Any]:
        """List a page of explicitly selected read-only input aliases, not the user's library."""
        def operation() -> dict[str, Any]:
            if self._inputs is None:
                raise WorkspaceError("forbidden")
            page = self._inputs.list_page(prefix, after=after)
            return {"entries": [asdict(entry) for entry in page.entries], "next_after": page.next_after}
        return _result(operation)

    def input_read(
        self, path: str, offset: int = 0, revision: str | None = None,
    ) -> dict[str, Any]:
        """Read one byte page of an explicitly selected original. Inputs are immutable."""
        def operation() -> dict[str, Any]:
            if self._inputs is None:
                raise WorkspaceError("forbidden")
            return _read_result(self._inputs.read_page(path, offset=offset, revision=revision))
        return _result(operation)
