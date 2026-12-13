"""DeepAgents 0.7.49 backend for one trusted Infimount workspace.

Install the infimount[deepagents] extra on Python 3.11 or later. Construct one
backend per authenticated agent session. The workspace scope remains stable
across sessions. This backend provides files, not LangGraph checkpoints or a
shell. Async methods use BackendProtocol's thread-based implementations.
"""
from __future__ import annotations

import base64
from datetime import datetime, timezone
from importlib.metadata import version
from threading import Lock
from typing import Any

from deepagents.backends.protocol import (
    BackendProtocol, DeleteResult, EditResult, FileDownloadResponse,
    FileInfo, FileUploadResponse, GlobResult, GrepResult, LsResult, ReadResult,
    WriteResult,
)
from deepagents.backends.utils import (
    InvalidGlobPatternError, compile_grep_include_glob,
    perform_string_replacement, slice_read_response,
)

from .workspace import (
    WorkspaceClient, WorkspaceError, WorkspaceFile, WorkspaceMetadata, WorkspaceScope,
    normalize_path,
)
from .library import SelectedInputClient

QUALIFIED_DEEPAGENTS_VERSION = "0.7.49"


def _file_info(metadata: WorkspaceMetadata) -> FileInfo:
    result: FileInfo = {
        "path": metadata.path, "is_dir": False, "size": metadata.size_bytes,
    }
    if metadata.updated_at_unix_seconds is not None:
        result["modified_at"] = datetime.fromtimestamp(
            metadata.updated_at_unix_seconds, timezone.utc
        ).isoformat()
    return result


def _file_data(file: WorkspaceFile) -> dict[str, str]:
    try:
        content = file.content.decode("utf-8")
        encoding = "utf-8" if "\x00" not in content else "base64"
    except UnicodeDecodeError:
        encoding = "base64"
        content = ""
    if encoding == "base64":
        content = base64.b64encode(file.content).decode("ascii")
    result = {"content": content, "encoding": encoding}
    if file.metadata.updated_at_unix_seconds is not None:
        result["modified_at"] = datetime.fromtimestamp(
            file.metadata.updated_at_unix_seconds, timezone.utc
        ).isoformat()
    return result


def _error(error: WorkspaceError) -> str:
    return f"Error: {error.code}: {error}"


def _batch_error(error: WorkspaceError) -> str:
    return {
        "not_found": "file_not_found",
        "forbidden": "permission_denied",
        "unauthorized": "permission_denied",
        "invalid_request": "invalid_path",
    }.get(error.code, _error(error))


def _relative(path: str, root: str) -> str:
    return path.rsplit("/", 1)[-1] if path == root else path[len(root.rstrip("/")) + 1:]


class InfimountBackend(BackendProtocol):
    """Persistent files isolated to the client's tenant, user, and agent.

    Whole-file writes use the last revision observed by this session when
    available, or stat before the first write. Edits always compare-and-swap
    the bytes they actually read. Conflicts are returned to the caller and
    never retried as an unconditional overwrite.
    """

    def __init__(self, client: WorkspaceClient | SelectedInputClient) -> None:
        if not isinstance(client.scope, WorkspaceScope):
            raise TypeError("Agent tools require an agent workspace or an explicit input selection.")
        if version("deepagents") != QUALIFIED_DEEPAGENTS_VERSION:
            raise RuntimeError(
                "This adapter is qualified with deepagents=="
                + QUALIFIED_DEEPAGENTS_VERSION + ". Install infimount[deepagents]."
            )
        self._client = client
        self._seen: dict[str, str | None] = {}
        self._seen_lock = Lock()

    def _remember(self, metadata: WorkspaceMetadata) -> None:
        with self._seen_lock:
            self._seen[metadata.path] = metadata.revision

    def _expected(self, path: str) -> str | None:
        with self._seen_lock:
            if path in self._seen:
                return self._seen[path]
        metadata = self._client.stat(path)
        self._remember(metadata)
        return metadata.revision

    def ls(self, path: str) -> LsResult:
        try:
            root = normalize_path(path, allow_root=True)
            entries: dict[str, FileInfo] = {}
            for metadata in self._client.list(root):
                relative = _relative(metadata.path, root)
                if "/" in relative:
                    directory = root.rstrip("/") + "/" + relative.split("/", 1)[0] + "/"
                    entries[directory] = {"path": directory, "is_dir": True, "size": 0}
                else:
                    entries[metadata.path] = _file_info(metadata)
            return LsResult(entries=[entries[key] for key in sorted(entries)])
        except WorkspaceError as error:
            return LsResult(error=_error(error))

    def read(self, file_path: str, offset: int = 0, limit: int = 2000) -> ReadResult:
        try:
            path = normalize_path(file_path)
            if limit <= 0:
                return ReadResult(
                    file_data={"content": "", "encoding": "utf-8"},
                    no_lines_requested=True,
                )
            file = self._client.read(path)
            self._remember(file.metadata)
            data = _file_data(file)
            if data["encoding"] == "base64":
                return ReadResult(file_data=data)
            return slice_read_response(data, offset, limit)
        except WorkspaceError as error:
            return ReadResult(error=_error(error))

    def write(self, file_path: str, content: str) -> WriteResult:
        try:
            path = normalize_path(file_path)
            metadata = self._client.write(
                path, content.encode("utf-8"), expected_revision=self._expected(path),
                content_type="text/plain; charset=utf-8",
            )
            self._remember(metadata)
            return WriteResult(path=path)
        except UnicodeEncodeError:
            return WriteResult(error="Error: Content must be valid UTF-8 text.")
        except WorkspaceError as error:
            return WriteResult(error=_error(error))

    def edit(
        self, file_path: str, old_string: str, new_string: str, replace_all: bool = False,
    ) -> EditResult:
        try:
            path = normalize_path(file_path)
            file = self._client.read(path)
            self._remember(file.metadata)
            data = _file_data(file)
            if data["encoding"] != "utf-8":
                return EditResult(error="Error: Binary files cannot be edited as text.")
            if old_string == new_string:
                return EditResult(error="Error: new_string must differ from old_string.")
            # The pinned read contract normalizes CRLF/CR to LF.
            content = data["content"].replace("\r\n", "\n").replace("\r", "\n")
            replaced = perform_string_replacement(content, old_string, new_string, replace_all)
            if isinstance(replaced, str):
                return EditResult(error=replaced)
            updated, occurrences = replaced
            metadata = self._client.write(
                path, updated.encode("utf-8"), expected_revision=file.metadata.revision,
                content_type=file.metadata.content_type,
            )
            self._remember(metadata)
            return EditResult(path=path, occurrences=occurrences)
        except UnicodeEncodeError:
            return EditResult(error="Error: Content must be valid UTF-8 text.")
        except WorkspaceError as error:
            return EditResult(error=_error(error))

    def glob(self, pattern: str, path: str | None = None) -> GlobResult:
        matches: list[FileInfo] = []
        try:
            root = normalize_path(path or "/", allow_root=True)
            matcher = compile_grep_include_glob(pattern)
            for metadata in self._client.list(root):
                if matcher(_relative(metadata.path, root)):
                    matches.append(_file_info(metadata))
            return GlobResult(matches=matches)
        except InvalidGlobPatternError as error:
            return GlobResult(error=str(error))
        except WorkspaceError as error:
            return GlobResult(
                error=_error(error), matches=matches or None, truncated=bool(matches),
                truncation_reason="unreadable" if matches else None,
            )

    def grep(
        self, pattern: str, path: str | None = None, glob: str | None = None,
        *, max_count: int | None = None, ignore_case: bool = False,
    ) -> GrepResult:
        matches: list[dict[str, Any]] = []
        try:
            if max_count is not None and (type(max_count) is not int or max_count < 0):
                raise WorkspaceError("invalid_request")
            root = normalize_path(path or "/", allow_root=True)
            matcher = compile_grep_include_glob(glob) if glob else None
            needle = pattern.casefold() if ignore_case else pattern
            for metadata in self._client.list(root):
                if matcher is not None and not matcher(_relative(metadata.path, root)):
                    continue
                file = self._client.read(metadata.path, revision=metadata.revision)
                data = _file_data(file)
                if data["encoding"] != "utf-8":
                    continue
                content = data["content"].replace("\r\n", "\n").replace("\r", "\n")
                for line, text in enumerate(content.split("\n"), 1):
                    if needle in (text.casefold() if ignore_case else text):
                        if max_count is not None and len(matches) >= max_count:
                            return GrepResult(matches=matches, truncated=True)
                        matches.append({"path": metadata.path, "line": line, "text": text})
            return GrepResult(matches=matches)
        except InvalidGlobPatternError as error:
            return GrepResult(error=str(error))
        except WorkspaceError as error:
            return GrepResult(error=_error(error), matches=matches or None, truncated=bool(matches))

    def delete(self, file_path: str) -> DeleteResult:
        """Recursively tombstone observed files, reporting any partial failure.

        This is a sequence of file CAS operations. It is not an atomic directory
        transaction. Concurrent new files can survive the walk.
        """
        deleted = 0
        failures: list[str] = []
        try:
            path = normalize_path(file_path, allow_root=True)
            files = list(self._client.list(path))
            if path != "/":
                exact = self._client.stat(path)
                if exact.exists and all(item.path != path for item in files):
                    files.insert(0, exact)
            if not files:
                return DeleteResult(error="Error: File or directory not found.")
            for metadata in files:
                try:
                    with self._seen_lock:
                        expected = self._seen.get(metadata.path, metadata.revision)
                    if expected is None:
                        raise WorkspaceError("conflict")
                    tombstone = self._client.delete(metadata.path, expected_revision=expected)
                    self._remember(tombstone)
                    deleted += 1
                except WorkspaceError as error:
                    failures.append(metadata.path + ": " + error.code)
            if failures:
                return DeleteResult(error=(
                    f"Error: Deleted {deleted} file(s). Remaining failures: "
                    + ", ".join(failures) + ". Read current revisions before retrying."
                ))
            return DeleteResult(path=path)
        except WorkspaceError as error:
            return DeleteResult(error=_error(error))

    def upload_files(self, files: list[tuple[str, bytes]]) -> list[FileUploadResponse]:
        responses = []
        for file_path, content in files:
            try:
                path = normalize_path(file_path)
                metadata = self._client.write(
                    path, content, expected_revision=self._expected(path),
                )
                self._remember(metadata)
                responses.append(FileUploadResponse(path=file_path))
            except WorkspaceError as error:
                responses.append(FileUploadResponse(path=file_path, error=_batch_error(error)))
        return responses

    def download_files(self, paths: list[str]) -> list[FileDownloadResponse]:
        responses = []
        for file_path in paths:
            try:
                file = self._client.read(normalize_path(file_path))
                self._remember(file.metadata)
                responses.append(FileDownloadResponse(path=file_path, content=file.content))
            except WorkspaceError as error:
                code = _batch_error(error)
                if error.code == "not_found":
                    try:
                        if next(self._client.list(file_path), None) is not None:
                            code = "is_directory"
                    except WorkspaceError:
                        pass
                responses.append(FileDownloadResponse(path=file_path, error=code))
        return responses


class InfimountInputsBackend(InfimountBackend):
    """Read-only DeepAgents route for explicitly selected user uploads.

    Mount beside the mutable agent backend with CompositeBackend, for example
    at /inputs/. It has no library browse operation and never uploads or commits
    a modification to a user's original file.
    """

    def __init__(self, client: SelectedInputClient) -> None:
        if not isinstance(client, SelectedInputClient):
            raise TypeError("An explicit SelectedInputClient is required.")
        super().__init__(client)

    def write(self, file_path: str, content: str) -> WriteResult:
        return WriteResult(error=_error(WorkspaceError("forbidden")))

    def edit(
        self, file_path: str, old_string: str, new_string: str, replace_all: bool = False,
    ) -> EditResult:
        return EditResult(error=_error(WorkspaceError("forbidden")))

    def delete(self, file_path: str) -> DeleteResult:
        return DeleteResult(error=_error(WorkspaceError("forbidden")))

    def upload_files(self, files: list[tuple[str, bytes]]) -> list[FileUploadResponse]:
        return [FileUploadResponse(path=path, error="permission_denied") for path, _ in files]
