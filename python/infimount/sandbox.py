"""Trusted snapshot handoff between a scoped workspace and an isolated sandbox.

Only file bytes and sandbox paths cross into the sandbox. Keep WorkspaceSnapshot
in trusted application state. Never reconstruct it from a sandbox file or model
arguments. Commits are explicit, per-file compare-and-swap operations.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import uuid
from collections.abc import Iterable
from dataclasses import asdict, dataclass
from typing import Any, Protocol

from .workspace import WorkspaceClient, WorkspaceError, WorkspaceScope, normalize_path
from .library import SelectedInputClient


class SandboxFiles(Protocol):
    def upload_files(self, files: list[tuple[str, bytes]]) -> list[Any]: ...
    def download_files(self, paths: list[str]) -> list[Any]: ...


@dataclass(frozen=True)
class SnapshotFile:
    path: str
    revision: str | None
    exists: bool
    sha256: str | None


@dataclass(frozen=True)
class SandboxOutcome:
    path: str
    status: str
    revision: str | None = None
    error: str | None = None
    operation_id: str | None = None


@dataclass(frozen=True)
class WorkspaceSnapshot:
    scope: WorkspaceScope
    sandbox_root: str
    files: tuple[SnapshotFile, ...]
    outcomes: tuple[SandboxOutcome, ...]


@dataclass(frozen=True)
class InputMaterialization:
    """Receipt for copying inputs, deliberately without a commit manifest."""

    scope: WorkspaceScope
    sandbox_root: str
    outcomes: tuple[SandboxOutcome, ...]


def _selected(paths: Iterable[str]) -> list[str]:
    return list(dict.fromkeys(normalize_path(path) for path in paths))


def _sandbox_path(root: str, path: str) -> str:
    return root.rstrip("/") + path


def _response(items: list[Any], expected_path: str) -> Any:
    if not isinstance(items, list) or len(items) != 1:
        raise WorkspaceError("invalid_response")
    item = items[0]
    if getattr(item, "path", None) != expected_path:
        raise WorkspaceError("invalid_response")
    if getattr(item, "error", None) is not None:
        # Sandbox providers can put sensitive diagnostic text in errors.
        raise WorkspaceError("unavailable")
    return item


def materialize(
    client: WorkspaceClient | SelectedInputClient, sandbox: SandboxFiles, paths: Iterable[str],
    *, sandbox_root: str = "/workspace",
) -> WorkspaceSnapshot:
    """Copy selected files and record their revisions outside the sandbox.

    Selected absent paths are recorded too, allowing an agent to create them.
    Failures are reported per file. A failed upload is excluded from the
    commit manifest. This is a collection of file snapshots, not a transaction
    spanning the whole workspace.
    """
    root = normalize_path(sandbox_root, allow_root=True)
    selected = _selected(paths)
    entries: list[SnapshotFile] = []
    outcomes: list[SandboxOutcome] = []
    for path in selected:
        try:
            metadata = client.stat(path)
            digest = metadata.sha256
            if metadata.exists:
                file = client.read(path, revision=metadata.revision)
                destination = _sandbox_path(root, path)
                _response(sandbox.upload_files([(destination, file.content)]), destination)
                digest = hashlib.sha256(file.content).hexdigest()
            entries.append(SnapshotFile(path, metadata.revision, metadata.exists, digest))
            outcomes.append(SandboxOutcome(
                path, "materialized" if metadata.exists else "absent", metadata.revision,
            ))
        except WorkspaceError as error:
            outcomes.append(SandboxOutcome(path, "error", error=error.code))
        except Exception:
            outcomes.append(SandboxOutcome(path, "error", error="sandbox_unavailable"))
    return WorkspaceSnapshot(client.scope, root, tuple(entries), tuple(outcomes))


def materialize_inputs(
    client: SelectedInputClient, sandbox: SandboxFiles, *, sandbox_root: str = "/inputs",
) -> InputMaterialization:
    """Copy only the run's pinned inputs without granting a write-back route.

    The sandbox may change its private copies. Originals remain immutable and
    produced files must be committed separately to the agent workspace. The
    platform must use a fresh or owner-isolated sandbox directory.
    """
    if not isinstance(client, SelectedInputClient):
        raise TypeError("An explicit SelectedInputClient is required.")
    snapshot = materialize(client, sandbox, client.paths, sandbox_root=sandbox_root)
    return InputMaterialization(snapshot.scope, snapshot.sandbox_root, snapshot.outcomes)


def _operation_id(
    scope: WorkspaceScope, path: str, revision: str | None, digest: str, action: str,
) -> str:
    # The same trusted snapshot and output can reconcile a lost HTTP response
    # without turning a retry into a new overwrite.
    identity = json.dumps(
        [asdict(scope), path, revision, digest, action], sort_keys=True, separators=(",", ":"),
    )
    return str(uuid.uuid5(uuid.NAMESPACE_URL, "infimount-workspace:" + identity))


def commit(
    client: WorkspaceClient, sandbox: SandboxFiles, snapshot: WorkspaceSnapshot,
    paths: Iterable[str], *, deleted_paths: Iterable[str] = (),
) -> tuple[SandboxOutcome, ...]:
    """Commit selected outputs against their trusted materialization revisions.

    New paths must be explicitly selected by the application and currently
    absent. Missing sandbox files never imply deletion. Deletions must be
    explicit and must have an existing file's trusted base revision.
    Successful files stay committed if another file conflicts.
    """
    if not isinstance(snapshot, WorkspaceSnapshot):
        raise WorkspaceError("invalid_request")
    if snapshot.scope != client.scope:
        raise WorkspaceError("forbidden")
    selected = _selected(paths)
    deleted = _selected(deleted_paths)
    if set(selected) & set(deleted):
        raise WorkspaceError("invalid_request")
    bases = {entry.path: entry for entry in snapshot.files}
    failed_materializations = {item.path for item in snapshot.outcomes if item.status == "error"}
    outcomes: list[SandboxOutcome] = []
    for path in selected:
        operation_id = None
        try:
            if path in failed_materializations:
                raise WorkspaceError("conflict")
            source = _sandbox_path(snapshot.sandbox_root, path)
            item = _response(sandbox.download_files([source]), source)
            content = getattr(item, "content", None)
            if not isinstance(content, bytes):
                raise WorkspaceError("invalid_response")
            digest = hashlib.sha256(content).hexdigest()
            base = bases.get(path)
            if base is None:
                # The first commit of a newly selected output may have succeeded
                # before its HTTP response was lost. Its original absent or
                # tombstone base is not in this snapshot. Reconcile only exact
                # content using the service's verified size and SHA-256. Never
                # overwrite a different existing file to make a retry succeed.
                current = client.stat(path)
                if current.exists:
                    if current.size_bytes == len(content) and current.sha256 == digest:
                        outcomes.append(SandboxOutcome(path, "unchanged", current.revision))
                        continue
                    raise WorkspaceError("conflict")
                base = SnapshotFile(path, current.revision, False, None)
            if base.exists and digest == base.sha256:
                outcomes.append(SandboxOutcome(path, "unchanged", base.revision))
                continue
            operation_id = _operation_id(client.scope, path, base.revision, digest, "write")
            metadata = client.write(
                path, content, expected_revision=base.revision, operation_id=operation_id,
            )
            outcomes.append(SandboxOutcome(
                path, "committed", metadata.revision, operation_id=operation_id,
            ))
        except WorkspaceError as error:
            outcomes.append(SandboxOutcome(
                path, "error", error=error.code, operation_id=operation_id,
            ))
        except Exception:
            outcomes.append(SandboxOutcome(path, "error", error="sandbox_unavailable"))
    for path in deleted:
        operation_id = None
        try:
            base = bases.get(path)
            if base is None or not base.exists or base.revision is None:
                raise WorkspaceError("conflict")
            operation_id = _operation_id(client.scope, path, base.revision, "", "delete")
            metadata = client.delete(
                path, expected_revision=base.revision, operation_id=operation_id,
            )
            outcomes.append(SandboxOutcome(
                path, "deleted", metadata.revision, operation_id=operation_id,
            ))
        except WorkspaceError as error:
            outcomes.append(SandboxOutcome(
                path, "error", error=error.code, operation_id=operation_id,
            ))
    return tuple(outcomes)


async def amaterialize(
    client: WorkspaceClient, sandbox: SandboxFiles, paths: Iterable[str],
    *, sandbox_root: str = "/workspace",
) -> WorkspaceSnapshot:
    return await asyncio.to_thread(
        materialize, client, sandbox, paths, sandbox_root=sandbox_root,
    )


async def acommit(
    client: WorkspaceClient, sandbox: SandboxFiles, snapshot: WorkspaceSnapshot,
    paths: Iterable[str], *, deleted_paths: Iterable[str] = (),
) -> tuple[SandboxOutcome, ...]:
    return await asyncio.to_thread(
        commit, client, sandbox, snapshot, paths, deleted_paths=deleted_paths,
    )


async def amaterialize_inputs(
    client: SelectedInputClient, sandbox: SandboxFiles, *, sandbox_root: str = "/inputs",
) -> InputMaterialization:
    return await asyncio.to_thread(materialize_inputs, client, sandbox, sandbox_root=sandbox_root)
