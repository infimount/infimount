"""Persistent user uploads and explicit, revision-pinned agent inputs.

Construct clients and selections in trusted orchestration after authenticating
the user and checking access to the target agent. Persist InputSelection in the
platform's trusted run/thread metadata, never in model-editable workspace files.
Only SelectedInputClient belongs behind agent file tools. It cannot enumerate
unselected uploads, overwrite originals, or follow a file to another revision.
"""
from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from dataclasses import asdict, dataclass, replace
import ssl
from typing import Any
import uuid

from .workspace import (
    UserLibraryScope, WorkspaceClient, WorkspaceError, WorkspaceFile,
    WorkspaceListPage, WorkspaceMetadata, WorkspaceReadPage, WorkspaceScope,
    _display_name, _revision, normalize_path,
)


def _file_id(value: str) -> str:
    try:
        return _revision(value, optional=False)
    except WorkspaceError:
        raise WorkspaceError("invalid_request") from None


@dataclass(frozen=True)
class UserFile:
    """UI metadata. The display name is never an identifier or storage key."""

    file_id: str
    revision: str
    display_name: str
    size_bytes: int
    sha256: str
    content_type: str | None
    created_at_unix_seconds: int


@dataclass(frozen=True)
class UserFileContent:
    file: UserFile
    content: bytes


def _user_file(metadata: WorkspaceMetadata) -> UserFile:
    if not metadata.exists:
        raise WorkspaceError("not_found")
    try:
        file_id = _file_id(metadata.path.removeprefix("/"))
        revision = _revision(metadata.revision, optional=False)
        display_name = _display_name(metadata.display_name)
        if metadata.sha256 is None or metadata.updated_at_unix_seconds is None:
            raise WorkspaceError("invalid_response")
        return UserFile(
            file_id, revision, display_name, metadata.size_bytes, metadata.sha256,
            metadata.content_type, metadata.updated_at_unix_seconds,
        )
    except WorkspaceError:
        raise WorkspaceError("invalid_response") from None


@dataclass(frozen=True)
class SelectedFile:
    alias: str
    file_id: str
    revision: str

    def __post_init__(self) -> None:
        object.__setattr__(self, "alias", normalize_path(self.alias))
        _file_id(self.file_id)
        try:
            _revision(self.revision, optional=False)
        except WorkspaceError:
            raise WorkspaceError("invalid_request") from None


@dataclass(frozen=True)
class InputSelection:
    """Credential-free references bound to one user's particular agent.

    This is an assertion by trusted orchestration, not a signed delegation or
    an authorization token. Loading it requires the same platform checks as
    constructing it. Never accept a manifest supplied by a model or sandbox.
    """

    agent_scope: WorkspaceScope
    library_scope: UserLibraryScope
    files: tuple[SelectedFile, ...]

    def __post_init__(self) -> None:
        if not isinstance(self.agent_scope, WorkspaceScope) or not isinstance(
            self.library_scope, UserLibraryScope
        ):
            raise TypeError("Explicit agent and library scopes are required.")
        if any(
            getattr(self.agent_scope, component) != getattr(self.library_scope, component)
            for component in ("user_issuer", "tenant", "user_subject")
        ):
            raise WorkspaceError("forbidden")
        if not isinstance(self.files, tuple) or any(
            not isinstance(item, SelectedFile) for item in self.files
        ):
            raise TypeError("Selection files must be an immutable tuple of SelectedFile records.")
        aliases = set()
        for alias in sorted(item.alias for item in self.files):
            components = alias.split("/")
            if alias in aliases or any(
                "/".join(components[:index]) in aliases for index in range(2, len(components))
            ):
                raise WorkspaceError("invalid_request")
            aliases.add(alias)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, value: Mapping[str, Any]) -> InputSelection:
        """Restore metadata already authenticated by the owning platform."""
        try:
            if not isinstance(value, Mapping) or set(value) != {"agent_scope", "library_scope", "files"}:
                raise ValueError
            library = dict(value["library_scope"])
            if library.pop("kind") != "user_library":
                raise ValueError
            if not isinstance(value["files"], (tuple, list)):
                raise ValueError
            return cls(
                WorkspaceScope(**value["agent_scope"]), UserLibraryScope(**library),
                tuple(SelectedFile(**item) for item in value["files"]),
            )
        except (KeyError, TypeError, ValueError):
            raise WorkspaceError("invalid_request") from None


class UserLibraryClient:
    """Trusted UI/gateway operations on one authenticated user's uploads.

    Upload allocates a fresh ID and never replaces an existing ID, including a
    deleted one. For an ambiguous failure, retry the same bytes, metadata,
    file_id and operation_id. WorkspaceError carries both IDs for reconciliation.
    """

    def __init__(
        self, base_url: str, scope: UserLibraryScope, token_provider: Callable[[], str],
        *, ssl_context: ssl.SSLContext | None = None, timeout: float = 30.0,
        page_size: int = 200, read_chunk_bytes: int = 64 * 1024,
    ) -> None:
        if not isinstance(scope, UserLibraryScope):
            raise TypeError("A UserLibraryScope is required.")
        self._client = WorkspaceClient(
            base_url, scope, token_provider, ssl_context=ssl_context, timeout=timeout,
            page_size=page_size, read_chunk_bytes=read_chunk_bytes,
        )

    @property
    def scope(self) -> UserLibraryScope:
        return self._client.scope

    def __repr__(self) -> str:
        return "UserLibraryClient(scope=<trusted>, credentials=<redacted>)"

    def __getstate__(self) -> None:
        raise TypeError("Library clients cannot be pickled. Persist IDs and selections only.")

    def upload(
        self, display_name: str, content: bytes, *, file_id: str | None = None,
        operation_id: str | None = None, content_type: str | None = None,
    ) -> UserFile:
        file_id = _file_id(str(uuid.uuid4()) if file_id is None else file_id)
        operation_id = _file_id(str(uuid.uuid4()) if operation_id is None else operation_id)
        try:
            result = self._client.write(
                file_id, content, expected_revision=None, operation_id=operation_id,
                content_type=content_type, display_name=_display_name(display_name),
            )
            return _user_file(result)
        except WorkspaceError as error:
            error.file_id = file_id
            error.operation_id = operation_id
            raise

    def list_files(self) -> Iterator[UserFile]:
        for metadata in self._client.list():
            yield _user_file(metadata)

    def get_file(self, file_id: str) -> UserFile:
        return _user_file(self._client.stat(_file_id(file_id)))

    def read_file(self, file_id: str, *, revision: str) -> UserFileContent:
        _file_id(file_id)
        _file_id(revision)
        result = self._client.read(file_id, revision=revision)
        return UserFileContent(_user_file(result.metadata), result.content)

    def delete_file(
        self, file_id: str, *, expected_revision: str, operation_id: str | None = None,
    ) -> WorkspaceMetadata:
        return self._client.delete(
            _file_id(file_id), expected_revision=expected_revision, operation_id=operation_id,
        )

    def select_inputs(
        self, agent_scope: WorkspaceScope, files: Mapping[str, str],
    ) -> InputSelection:
        """Resolve explicit user selections to immutable revisions for a run."""
        # Check the asserted owner before even looking up the supplied IDs.
        InputSelection(agent_scope, self.scope, ())
        resolved = []
        for alias, file_id in files.items():
            alias = normalize_path(alias)
            file = self.get_file(file_id)
            resolved.append(SelectedFile(alias, file.file_id, file.revision))
        return InputSelection(agent_scope, self.scope, tuple(resolved))

    def inputs(self, selection: InputSelection, *, agent_scope: WorkspaceScope) -> SelectedInputClient:
        """Bind trusted saved selection to the currently authenticated agent."""
        if selection.library_scope != self.scope or selection.agent_scope != agent_scope:
            raise WorkspaceError("forbidden")
        return SelectedInputClient(self, selection)


class SelectedInputClient:
    """Read-only virtual paths for exactly the selected immutable originals.

    This object is trusted process state, not a capability to pass to sandbox
    Python. File tools can call it using paths only. Deleted inputs disappear,
    and an unexpected revision conflicts instead of silently following it.
    """

    def __init__(self, library: UserLibraryClient, selection: InputSelection) -> None:
        if not isinstance(selection, InputSelection) or selection.library_scope != library.scope:
            raise WorkspaceError("forbidden")
        self._library = library
        self._selection = selection
        self._files = {item.alias: item for item in selection.files}

    @property
    def scope(self) -> WorkspaceScope:
        return self._selection.agent_scope

    @property
    def paths(self) -> tuple[str, ...]:
        return tuple(sorted(self._files))

    def __repr__(self) -> str:
        return "SelectedInputClient(scope=<trusted>, credentials=<redacted>)"

    def __getstate__(self) -> None:
        raise TypeError("Input clients cannot be pickled. Persist InputSelection only.")

    def stat(self, path: str) -> WorkspaceMetadata:
        alias = normalize_path(path)
        selected = self._files.get(alias)
        if selected is None:
            return WorkspaceMetadata(alias, None, False)
        metadata = self._library._client.stat(selected.file_id)
        if metadata.exists and metadata.revision != selected.revision:
            raise WorkspaceError("conflict")
        if metadata.exists:
            _user_file(metadata)
        return replace(metadata, path=alias)

    def list(self, prefix: str = "", *, include_deleted: bool = False) -> Iterator[WorkspaceMetadata]:
        root = normalize_path(prefix, allow_root=True)
        for alias in self.paths:
            if root != "/" and alias != root and not alias.startswith(root + "/"):
                continue
            metadata = self.stat(alias)
            if metadata.exists or include_deleted:
                yield metadata

    def list_page(self, prefix: str = "", *, after: str | None = None) -> WorkspaceListPage:
        """Page only the trusted selection, never enumerate the user's library."""
        root = normalize_path(prefix, allow_root=True)
        if after is not None:
            after = normalize_path(after)
        entries = []
        for alias in self.paths:
            if after is not None and alias <= after:
                continue
            if root != "/" and alias != root and not alias.startswith(root + "/"):
                continue
            metadata = self.stat(alias)
            if metadata.exists:
                if len(entries) == self._library._client.page_size:
                    return WorkspaceListPage(tuple(entries), entries[-1].path)
                entries.append(metadata)
        return WorkspaceListPage(tuple(entries), None)

    def read_page(
        self, path: str, *, offset: int = 0, revision: str | None = None,
    ) -> WorkspaceReadPage:
        """Read a byte range from the selection's fixed original revision."""
        alias = normalize_path(path)
        selected = self._files.get(alias)
        if selected is None:
            raise WorkspaceError("not_found")
        if revision is not None and revision != selected.revision:
            raise WorkspaceError("conflict")
        result = self._library._client.read_page(
            selected.file_id, offset=offset, revision=selected.revision,
        )
        _user_file(result.metadata)
        return replace(result, metadata=replace(result.metadata, path=alias))

    def read(self, path: str, *, revision: str | None = None) -> WorkspaceFile:
        alias = normalize_path(path)
        selected = self._files.get(alias)
        if selected is None:
            raise WorkspaceError("not_found")
        if revision is not None and revision != selected.revision:
            raise WorkspaceError("conflict")
        result = self._library._client.read(selected.file_id, revision=selected.revision)
        _user_file(result.metadata)
        return WorkspaceFile(replace(result.metadata, path=alias), result.content)

    def write(self, *args: Any, **kwargs: Any) -> WorkspaceMetadata:
        raise WorkspaceError("forbidden")

    def delete(self, *args: Any, **kwargs: Any) -> WorkspaceMetadata:
        raise WorkspaceError("forbidden")

    def abort_upload(self, *args: Any, **kwargs: Any) -> None:
        raise WorkspaceError("forbidden")
