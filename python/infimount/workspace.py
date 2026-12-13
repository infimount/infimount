"""Authenticated remote workspaces for trusted platform processes.

Scope and the token provider are selected by the application after checking the
user's identity and agent membership. Never expose this client or its credentials
to untrusted Python or a sandbox. Agent tools receive only scoped file methods.
"""
from __future__ import annotations

import base64
import hashlib
import http.client
import json
import math
import ssl
import uuid
from collections.abc import Callable, Iterator, Mapping
from dataclasses import asdict, dataclass, field
from typing import Any
from urllib.parse import urlsplit


_ERROR_MESSAGES = {
    "unauthorized": "Authentication is required or has expired.",
    "forbidden": "Access to this workspace is denied.",
    "invalid_request": "The workspace request is invalid.",
    "not_found": "The workspace file does not exist.",
    "conflict": "The file changed. Read its current revision before retrying.",
    "limit_exceeded": "The operation exceeds an operator-configured resource limit.",
    "unsupported": "The workspace operation is not supported.",
    "unavailable": "The workspace service is temporarily unavailable.",
    "internal_error": "The workspace operation could not be completed.",
    "invalid_response": "The workspace service returned an invalid response.",
}


class WorkspaceError(Exception):
    """Stable error code without tokens, server responses, or credential URLs."""

    def __init__(
        self, code: str, *, operation_id: str | None = None, file_id: str | None = None,
    ) -> None:
        self.code = code if code in _ERROR_MESSAGES else "internal_error"
        self.operation_id = operation_id
        self.file_id = file_id
        super().__init__(_ERROR_MESSAGES[self.code])


@dataclass(frozen=True)
class WorkspaceScope:
    """Stable identity selected by trusted orchestration, never by the model."""

    user_issuer: str
    tenant: str
    user_subject: str
    agent_id: str

    def __post_init__(self) -> None:
        for value in asdict(self).values():
            if not isinstance(value, str) or not value or any(ord(c) < 32 for c in value):
                raise ValueError("Workspace identity components must be nonempty strings.")


@dataclass(frozen=True)
class UserLibraryScope:
    """User-owned originals, independent of any agent or conversation.

    The gateway derives this identity from its authenticated user session. The
    explicit kind cannot be confused with a missing or specially named agent.
    """

    user_issuer: str
    tenant: str
    user_subject: str
    kind: str = field(default="user_library", init=False)

    def __post_init__(self) -> None:
        for value in (self.user_issuer, self.tenant, self.user_subject):
            if not isinstance(value, str) or not value or any(ord(c) < 32 for c in value):
                raise ValueError("Library identity components must be nonempty strings.")


@dataclass(frozen=True)
class WorkspaceMetadata:
    path: str
    revision: str | None
    exists: bool
    size_bytes: int = 0
    sha256: str | None = None
    content_type: str | None = None
    updated_at_unix_seconds: int | None = None
    display_name: str | None = None


@dataclass(frozen=True)
class WorkspaceFile:
    metadata: WorkspaceMetadata
    content: bytes


@dataclass(frozen=True)
class WorkspaceListPage:
    entries: tuple[WorkspaceMetadata, ...]
    next_after: str | None


@dataclass(frozen=True)
class WorkspaceReadPage:
    metadata: WorkspaceMetadata
    content: bytes
    offset: int
    next_offset: int | None


def normalize_path(path: str, *, allow_root: bool = False) -> str:
    """Return a canonical absolute path inside the already selected workspace."""
    if not isinstance(path, str) or "\\" in path or any(ord(c) < 32 for c in path):
        raise WorkspaceError("invalid_request")
    relative = path.strip("/")
    if not relative:
        if allow_root and path in ("", "/"):
            return "/"
        raise WorkspaceError("invalid_request")
    if any(part in ("", ".", "..") for part in relative.split("/")):
        raise WorkspaceError("invalid_request")
    return "/" + relative


def _revision(value: Any, *, optional: bool = True) -> str | None:
    if value is None and optional:
        return None
    if not isinstance(value, str):
        raise WorkspaceError("invalid_response")
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        raise WorkspaceError("invalid_response") from None
    if str(parsed) != value:
        raise WorkspaceError("invalid_response")
    return value


def _display_name(value: Any) -> str:
    if (
        not isinstance(value, str) or not value or value.strip() != value
        or value in (".", "..") or "/" in value or "\\" in value
        or any(ord(c) < 32 or 127 <= ord(c) < 160 for c in value)
    ):
        raise WorkspaceError("invalid_request")
    return value


def _metadata(data: Mapping[str, Any]) -> WorkspaceMetadata:
    try:
        path = normalize_path(data["path"])
        exists = data["exists"]
        revision = _revision(data["revision"])
        size = data.get("size_bytes", 0)
        digest = data.get("sha256")
        updated = data.get("updated_at_unix_seconds")
        if not isinstance(exists, bool) or (exists and revision is None):
            raise ValueError
        if size is None and not exists:
            size = 0
        if type(size) is not int or size < 0:
            raise ValueError
        if digest is not None and (
            not isinstance(digest, str)
            or len(digest) != 64
            or any(c not in "0123456789abcdef" for c in digest)
        ):
            raise ValueError
        if updated is not None and (type(updated) is not int or updated < 0):
            raise ValueError
        content_type = data.get("content_type")
        if content_type is not None and not isinstance(content_type, str):
            raise ValueError
        display_name = data.get("display_name")
        if display_name is not None:
            _display_name(display_name)
        return WorkspaceMetadata(
            path, revision, exists, size, digest, content_type, updated, display_name,
        )
    except (KeyError, TypeError, ValueError, WorkspaceError):
        raise WorkspaceError("invalid_response") from None


class WorkspaceClient:
    """One trusted scope and credential supplier, usable across sessions.

    Each HTTP request obtains a fresh token from token_provider. Calls do not
    follow redirects. Mutations never retry automatically after an ambiguous
    network failure. Supply the same operation_id to reconcile the same write.
    """

    def __init__(
        self,
        base_url: str,
        scope: WorkspaceScope | UserLibraryScope,
        token_provider: Callable[[], str],
        *,
        ssl_context: ssl.SSLContext | None = None,
        timeout: float = 30.0,
        page_size: int = 200,
        read_chunk_bytes: int = 64 * 1024,
    ) -> None:
        parsed = urlsplit(base_url)
        if (
            parsed.scheme != "https" or not parsed.hostname
            or parsed.username is not None or parsed.password is not None
            or parsed.query or parsed.fragment
        ):
            raise ValueError("Workspace base_url must be an HTTPS origin or service prefix.")
        try:
            port = parsed.port
        except ValueError:
            raise ValueError("Workspace base_url has an invalid port.") from None
        if not isinstance(scope, (WorkspaceScope, UserLibraryScope)) or not callable(token_provider):
            raise TypeError("An explicit workspace or library scope and token provider are required.")
        if not math.isfinite(timeout) or timeout <= 0:
            raise ValueError("timeout must be finite and positive.")
        if type(page_size) is not int or page_size <= 0:
            raise ValueError("page_size must be positive.")
        if type(read_chunk_bytes) is not int or read_chunk_bytes <= 0:
            raise ValueError("read_chunk_bytes must be positive.")
        self._base_url = base_url.rstrip("/")
        self._origin = (parsed.scheme, parsed.hostname, port or 443)
        self._scope = scope
        self._token_provider = token_provider
        self._ssl_context = ssl_context or ssl.create_default_context()
        self._timeout = timeout
        self._page_size = page_size
        self._read_chunk_bytes = read_chunk_bytes

    @property
    def scope(self) -> WorkspaceScope | UserLibraryScope:
        return self._scope

    @property
    def page_size(self) -> int:
        return self._page_size

    def __repr__(self) -> str:
        return "WorkspaceClient(scope=<trusted>, credentials=<redacted>)"

    def __getstate__(self) -> None:
        raise TypeError("Workspace clients cannot be pickled. Persist scope and revisions only.")

    def _exchange(
        self, method: str, url: str, body: bytes, headers: dict[str, str]
    ) -> tuple[int, bytes]:
        """One request. No ambient proxy, redirect, or cross-origin credential forwarding."""
        parsed = urlsplit(url)
        if (
            (parsed.scheme, parsed.hostname, parsed.port or 443) != self._origin
            or parsed.username is not None or parsed.password is not None
            or parsed.fragment
        ):
            raise WorkspaceError("invalid_response")
        connection = http.client.HTTPSConnection(
            parsed.hostname, parsed.port or 443, context=self._ssl_context, timeout=self._timeout
        )
        try:
            connection.request(
                method, parsed.path + ("?" + parsed.query if parsed.query else ""),
                body=body, headers=headers,
            )
            response = connection.getresponse()
            return response.status, response.read()
        except (OSError, http.client.HTTPException, ValueError):
            raise WorkspaceError("unavailable") from None
        finally:
            connection.close()

    def _request(self, method: str, url: str, body: bytes, content_type: str) -> bytes:
        try:
            token = self._token_provider()
        except Exception:
            raise WorkspaceError("unauthorized") from None
        if not isinstance(token, str) or not token or any(ord(c) < 32 for c in token):
            raise WorkspaceError("unauthorized")
        status, payload = self._exchange(method, url, body, {
            "Authorization": "Bearer " + token,
            "Content-Type": content_type,
            "Content-Length": str(len(body)),
            "Accept": "application/json",
        })
        if 200 <= status < 300:
            return payload
        try:
            error = json.loads(payload)
            code = error.get("error") if isinstance(error, dict) else None
        except (ValueError, UnicodeError):
            code = None
        fallback = {401: "unauthorized", 403: "forbidden", 404: "not_found",
                    409: "conflict", 413: "limit_exceeded", 503: "unavailable"}
        raise WorkspaceError(code if isinstance(code, str) and code in _ERROR_MESSAGES else fallback.get(status, "internal_error"))

    def _call(self, operation: str, **arguments: Any) -> dict[str, Any]:
        payload = {
            "scope": asdict(self._scope),
            "operation": operation,
            **arguments,
        }
        raw = self._request(
            "POST", self._base_url + "/workspace",
            json.dumps(payload, allow_nan=False, separators=(",", ":")).encode("utf-8"),
            "application/json",
        )
        try:
            value = json.loads(raw)
        except (ValueError, UnicodeError):
            raise WorkspaceError("invalid_response") from None
        if not isinstance(value, dict):
            raise WorkspaceError("invalid_response")
        return value

    def stat(self, path: str) -> WorkspaceMetadata:
        canonical = normalize_path(path)
        result = _metadata(self._call("stat", path=canonical.lstrip("/")))
        if result.path != canonical:
            raise WorkspaceError("invalid_response")
        return result

    def list_page(
        self, prefix: str = "", *, after: str | None = None, include_deleted: bool = False,
    ) -> WorkspaceListPage:
        """Return one configured-size page. Pass next_after unchanged to continue."""
        canonical = normalize_path(prefix, allow_root=True)
        if after is not None:
            after = normalize_path(after).lstrip("/")
        if type(include_deleted) is not bool:
            raise WorkspaceError("invalid_request")
        response = self._call(
            "list", prefix=canonical.lstrip("/"), after=after,
            limit=self._page_size, include_deleted=include_deleted,
        )
        entries = response.get("entries")
        if not isinstance(entries, list) or len(entries) > self._page_size:
            raise WorkspaceError("invalid_response")
        previous = after
        result = []
        for entry in entries:
            if not isinstance(entry, dict):
                raise WorkspaceError("invalid_response")
            item = _metadata(entry)
            key = item.path.lstrip("/")
            if previous is not None and key <= previous:
                raise WorkspaceError("invalid_response")
            if canonical != "/" and item.path != canonical and not item.path.startswith(canonical + "/"):
                raise WorkspaceError("invalid_response")
            if not include_deleted and not item.exists:
                raise WorkspaceError("invalid_response")
            previous = key
            result.append(item)
        next_after = response.get("next_after")
        if next_after is not None:
            if not isinstance(next_after, str) or not next_after:
                raise WorkspaceError("invalid_response")
            if after is not None and next_after <= after:
                raise WorkspaceError("invalid_response")
            if previous is not None and next_after < previous:
                raise WorkspaceError("invalid_response")
        return WorkspaceListPage(tuple(result), next_after)

    def list(self, prefix: str = "", *, include_deleted: bool = False) -> Iterator[WorkspaceMetadata]:
        """Walk all keyset pages without an application-imposed total file cap."""
        after: str | None = None
        while True:
            page = self.list_page(prefix, after=after, include_deleted=include_deleted)
            yield from page.entries
            if page.next_after is None:
                return
            after = page.next_after

    def read_page(
        self, path: str, *, offset: int = 0, revision: str | None = None,
    ) -> WorkspaceReadPage:
        """Read one configured-size byte range, pinned to a supplied revision.

        A range does not independently verify the whole-file digest. Use read()
        for an assembled file with its full SHA-256 checked. For continuation,
        supply the returned revision and next_offset on the next request.
        """
        canonical = normalize_path(path)
        if type(offset) is not int or offset < 0 or (offset > 0 and revision is None):
            raise WorkspaceError("invalid_request")
        if revision is not None:
            try:
                _revision(revision, optional=False)
            except WorkspaceError:
                raise WorkspaceError("invalid_request") from None
        arguments: dict[str, Any] = {
            "path": canonical.lstrip("/"), "offset": offset,
            "length": self._read_chunk_bytes,
        }
        if revision is not None:
            arguments["revision"] = revision
        response = self._call("read", **arguments)
        metadata = _metadata(response)
        if metadata.path != canonical or not metadata.exists:
            raise WorkspaceError("not_found" if not metadata.exists else "invalid_response")
        if revision is not None and metadata.revision != revision:
            raise WorkspaceError("conflict")
        try:
            chunk = base64.b64decode(response["content"], validate=True)
        except (KeyError, ValueError, TypeError):
            raise WorkspaceError("invalid_response") from None
        if len(chunk) > self._read_chunk_bytes or offset + len(chunk) > metadata.size_bytes:
            raise WorkspaceError("invalid_response")
        next_offset = response.get("next_offset")
        if next_offset is None:
            if offset + len(chunk) != metadata.size_bytes:
                raise WorkspaceError("invalid_response")
        elif (
            type(next_offset) is not int or next_offset != offset + len(chunk)
            or not chunk or next_offset >= metadata.size_bytes
        ):
            raise WorkspaceError("invalid_response")
        return WorkspaceReadPage(metadata, chunk, offset, next_offset)

    def read(self, path: str, *, revision: str | None = None) -> WorkspaceFile:
        """Read one revision in bounded HTTP chunks. A concurrent change conflicts."""
        canonical = normalize_path(path)
        offset = 0
        chunks: list[bytes] = []
        first: WorkspaceMetadata | None = None
        expected_revision = revision
        while True:
            page = self.read_page(canonical, offset=offset, revision=expected_revision)
            metadata = page.metadata
            if first is None:
                first = metadata
                if revision is not None and metadata.revision != revision:
                    raise WorkspaceError("conflict")
                expected_revision = metadata.revision
            elif metadata != first:
                raise WorkspaceError("conflict")
            chunks.append(page.content)
            next_offset = page.next_offset
            if next_offset is None:
                break
            offset = next_offset
        content = b"".join(chunks)
        if first.sha256 is not None and hashlib.sha256(content).hexdigest() != first.sha256:
            raise WorkspaceError("invalid_response")
        return WorkspaceFile(first, content)

    def write(
        self, path: str, content: bytes, *, expected_revision: str | None,
        operation_id: str | None = None, content_type: str | None = None,
        display_name: str | None = None,
    ) -> WorkspaceMetadata:
        """Compare-and-swap a complete file through the authenticated upload flow."""
        canonical = normalize_path(path)
        if not isinstance(content, bytes):
            raise TypeError("content must be bytes.")
        operation_id = str(uuid.uuid4()) if operation_id is None else operation_id
        try:
            _revision(operation_id, optional=False)
            _revision(expected_revision)
        except WorkspaceError:
            raise WorkspaceError("invalid_request") from None
        arguments = {
            "path": canonical.lstrip("/"), "expected_revision": expected_revision,
            "operation_id": operation_id, "size_bytes": len(content),
            "sha256": hashlib.sha256(content).hexdigest(),
        }
        if content_type is not None:
            arguments["content_type"] = content_type
        if isinstance(self.scope, UserLibraryScope):
            if expected_revision is not None:
                raise WorkspaceError("invalid_request")
            arguments["display_name"] = _display_name(display_name)
        elif display_name is not None:
            raise WorkspaceError("invalid_request")
        try:
            grant = self._call("create_upload", **arguments)
            if grant.get("state") == "committed":
                result = _metadata(grant)
            else:
                upload_id = grant.get("upload_id")
                if not isinstance(upload_id, str):
                    raise WorkspaceError("invalid_response")
                _revision(upload_id, optional=False)
                if grant.get("state") != "ready":
                    url = grant.get("url")
                    if (
                        url != self._base_url + "/uploads/" + upload_id
                        or grant.get("method") != "PUT"
                        or grant.get("requires_authorization") is not True
                        or grant.get("delivery") != "proxy"
                    ):
                        raise WorkspaceError("invalid_response")
                    self._request("PUT", url, content, "application/octet-stream")
                result = _metadata(self._call("complete_upload", upload_id=upload_id))
            if (
                result.path != canonical or not result.exists
                or result.size_bytes != len(content)
                or result.sha256 != arguments["sha256"]
                or result.display_name != display_name
            ):
                raise WorkspaceError("invalid_response")
            return result
        except WorkspaceError as error:
            error.operation_id = operation_id
            raise

    def delete(
        self, path: str, *, expected_revision: str, operation_id: str | None = None,
    ) -> WorkspaceMetadata:
        canonical = normalize_path(path)
        operation_id = str(uuid.uuid4()) if operation_id is None else operation_id
        try:
            _revision(expected_revision, optional=False)
            _revision(operation_id, optional=False)
        except WorkspaceError:
            raise WorkspaceError("invalid_request") from None
        try:
            result = _metadata(self._call(
                "delete", path=canonical.lstrip("/"), expected_revision=expected_revision,
                operation_id=operation_id,
            ))
            if result.path != canonical or result.exists or result.revision is None:
                raise WorkspaceError("invalid_response")
            return result
        except WorkspaceError as error:
            error.operation_id = operation_id
            raise

    def abort_upload(self, upload_id: str) -> None:
        _revision(upload_id, optional=False)
        self._call("abort_upload", upload_id=upload_id)
