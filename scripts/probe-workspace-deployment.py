#!/usr/bin/env python3
"""Probe an existing HTTPS workspace deployment using the installed Python SDK.

This creates synthetic files in three explicitly trusted scopes and removes only
the exact revisions it created. It does not authenticate application users,
check agent membership, restart the service, or exercise a sandbox provider.
"""
from __future__ import annotations

import argparse
import base64
from collections.abc import Callable
from dataclasses import asdict
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import ssl
import tempfile
from typing import Any
import uuid

from infimount.library import InputSelection, UserLibraryClient
from infimount.tools import WorkspaceTools
from infimount.workspace import (
    UserLibraryScope, WorkspaceClient, WorkspaceError, WorkspaceMetadata, WorkspaceScope,
)


class ProbeFailure(Exception):
    """A fixed, credential-free acceptance failure code."""


def require(condition: bool, code: str) -> None:
    if not condition:
        raise ProbeFailure(code)


def error_code(error: Exception) -> str:
    if isinstance(error, WorkspaceError):
        return error.code
    if isinstance(error, ProbeFailure):
        return str(error)
    # Never include exception messages, response bodies, URLs, or token values.
    return type(error).__name__


def expect_error(operation: Callable[[], Any], code: str) -> None:
    try:
        operation()
    except WorkspaceError as error:
        require(error.code == code, "expected_" + code + "_received_" + error.code)
    else:
        raise ProbeFailure("expected_" + code + "_was_not_rejected")


def validate_scopes(owner: WorkspaceScope, foreign: WorkspaceScope, second: WorkspaceScope) -> None:
    if any(not isinstance(scope, WorkspaceScope) for scope in (owner, foreign, second)):
        raise ValueError("Three explicit WorkspaceScope values are required.")
    for scope in (foreign, second):
        if (scope.user_issuer, scope.tenant) != (owner.user_issuer, owner.tenant):
            raise ValueError("Probe scopes must use the same trusted issuer and tenant.")
    if foreign.user_subject == owner.user_subject or foreign.agent_id != owner.agent_id:
        raise ValueError("The foreign-user control must change only the user subject.")
    if second.user_subject != owner.user_subject or second.agent_id == owner.agent_id:
        raise ValueError("The second-agent control must change only the agent ID.")


def run_probe(
    base_url: str, *, owner_scope: WorkspaceScope, foreign_user_scope: WorkspaceScope,
    second_agent_scope: WorkspaceScope, token_provider: Callable[[], str],
    foreign_user_token_provider: Callable[[], str] | None = None,
    second_agent_token_provider: Callable[[], str] | None = None,
    ssl_context: ssl.SSLContext | None = None, timeout: float = 30.0,
    read_chunk_bytes: int = 64 * 1024,
    evidence_writer: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Run the same bounded SDK scenario in deployed and disposable environments.

    A delegated credential may legitimately assert every supplied owner. The
    foreign controls test namespace separation, not the gateway's user login or
    membership decisions. Scope configuration and callbacks must be trusted.
    """
    validate_scopes(owner_scope, foreign_user_scope, second_agent_scope)
    context = ssl_context or ssl.create_default_context()
    if context.verify_mode != ssl.CERT_REQUIRED or not context.check_hostname:
        raise ValueError("Verified TLS with hostname validation is required.")
    scopes = {"owner": owner_scope, "foreign_user": foreign_user_scope, "second_agent": second_agent_scope}
    providers = {
        "owner": token_provider,
        "foreign_user": foreign_user_token_provider or token_provider,
        "second_agent": second_agent_token_provider or token_provider,
    }
    options = {"ssl_context": context, "timeout": timeout, "read_chunk_bytes": read_chunk_bytes}

    def workspace(role: str) -> WorkspaceClient:
        return WorkspaceClient(base_url, scopes[role], providers[role], **options)

    def library(role: str) -> UserLibraryClient:
        scope = scopes[role]
        return UserLibraryClient(
            base_url, UserLibraryScope(scope.user_issuer, scope.tenant, scope.user_subject),
            providers[role], **options,
        )

    clients = {role: workspace(role) for role in scopes}
    libraries = {role: library(role) for role in ("owner", "foreign_user")}
    run_id = str(uuid.uuid4())
    prefix = "/__infimount_probe__/" + run_id
    output_path = prefix + "/output.txt"
    original = ("Synthetic workspace deployment input " + run_id + "\n").encode()
    output = ("Synthetic workspace deployment output " + run_id + "\n").encode()
    updated = output + b"accepted update\n"
    report: dict[str, Any] = {
        "schema_version": 1, "status": "running", "run_id": run_id,
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "base_url": base_url, "read_chunk_bytes": read_chunk_bytes,
        "scope_sha256": {
            role: hashlib.sha256(json.dumps(asdict(scope), sort_keys=True).encode()).hexdigest()
            for role, scope in scopes.items()
        },
        "reconnect_evidence": "new SDK clients only, no service restart or pod replacement",
        "boundary": "delegated workspace and library API, not application login, membership, UI, or sandbox acceptance",
        "checks": [], "mutations": [], "cleanup": [],
    }
    # Only acknowledged probe revisions enter this registry. A failed or
    # ambiguous request never authorizes deleting a newly observed revision.
    owned: dict[tuple[str, str, str], str] = {}
    stage = "initialize"

    def checkpoint() -> None:
        if evidence_writer is not None:
            evidence_writer(report)

    def passed(name: str) -> None:
        report["checks"].append({"name": name, "status": "passed"})
        checkpoint()

    def mutate(kind: str, role: str, path: str, expected: str | None, operation: Callable[[str], Any]) -> Any:
        entry = {"kind": kind, "scope": role, "path": path, "expected_revision": expected,
                 "operation_id": str(uuid.uuid4()), "status": "unconfirmed"}
        report["mutations"].append(entry)
        checkpoint()  # Record the reconciliation ID before sending any mutation.
        try:
            result = operation(entry["operation_id"])
        except WorkspaceError as error:
            entry["error"] = error.code
            if error.code == "conflict":
                entry["status"] = "rejected"
            raise
        entry.update(status="committed", revision=result.revision)
        owned[(kind, role, path)] = result.revision
        checkpoint()
        return result

    def upload(role: str, content: bytes) -> Any:
        file_id = str(uuid.uuid4())
        return mutate("library", role, file_id, None, lambda identifier: libraries[role].upload(
            "deployment-probe-" + run_id + ".txt", content, file_id=file_id,
            operation_id=identifier, content_type="text/plain",
        ))

    def write(role: str, path: str, content: bytes, revision: str | None) -> WorkspaceMetadata:
        def operation(identifier: str) -> WorkspaceMetadata:
            result = WorkspaceTools(clients[role]).workspace_write(
                path, content.decode("utf-8"), revision, operation_id=identifier, content_type="text/plain",
            )
            if result["ok"] is not True:
                raise WorkspaceError(result["error"], operation_id=identifier)
            return WorkspaceMetadata(**result["metadata"])
        return mutate("workspace", role, path, revision, operation)

    try:
        checkpoint()
        stage = "upload_and_selected_input"
        source = upload("owner", original)
        selection = libraries["owner"].select_inputs(owner_scope, {"/source.txt": source.file_id})
        inputs = libraries["owner"].inputs(selection, agent_scope=owner_scope)
        tools = WorkspaceTools(clients["owner"], inputs=inputs)
        read = tools.input_read("/source.txt", revision=source.revision)
        if read["ok"] is not True:
            raise WorkspaceError(read["error"])
        require(read["encoding"] in ("utf-8", "base64"), "selected_input_encoding_invalid")
        page = (read["content"].encode("utf-8") if read["encoding"] == "utf-8"
                else base64.b64decode(read["content"], validate=True))
        # Shared tools return one byte page. Validate that page's contract, then
        # reuse the SDK's revision-pinned full reader for complete-byte evidence.
        require(bool(page) and page == original[:len(page)] and read["offset"] == 0
                and read["metadata"]["revision"] == source.revision
                and read["next_offset"] == (len(page) if len(page) < len(original) else None),
                "selected_input_page_mismatch")
        require(inputs.read("/source.txt", revision=source.revision).content == original,
                "selected_input_readback_mismatch")
        expect_error(lambda: inputs.read("/unselected.txt"), "not_found")
        expect_error(lambda: inputs.write("/source.txt", b"forbidden", expected_revision=source.revision), "forbidden")
        expect_error(lambda: inputs.delete("/source.txt", expected_revision=source.revision), "forbidden")
        require(libraries["owner"].read_file(source.file_id, revision=source.revision).content == original,
                "original_changed_after_input_mutation_attempts")
        passed(stage)

        stage = "workspace_write_and_reconnect"
        first = write("owner", output_path, output, None)
        clients["owner"] = workspace("owner")
        libraries["owner"] = library("owner")
        restored = InputSelection.from_dict(json.loads(json.dumps(selection.to_dict())))
        restored_inputs = libraries["owner"].inputs(restored, agent_scope=owner_scope)
        require(restored_inputs.read("/source.txt").content == original, "input_reconnect_mismatch")
        require(clients["owner"].read(output_path, revision=first.revision).content == output,
                "workspace_reconnect_mismatch")
        passed(stage)

        stage = "stale_revision_conflict"
        current = write("owner", output_path, updated, first.revision)
        expect_error(lambda: write("owner", output_path, b"stale replacement", first.revision), "conflict")
        require(clients["owner"].read(output_path, revision=current.revision).content == updated,
                "stale_write_changed_output")
        passed(stage)

        for role in ("foreign_user", "second_agent"):
            stage = role + "_workspace_isolation"
            control_path = prefix + "/" + role + "-control.txt"
            control_bytes = ("Synthetic positive control " + role + " " + run_id).encode()
            control = write(role, control_path, control_bytes, None)
            require(clients[role].read(control_path, revision=control.revision).content == control_bytes,
                    "scope_positive_control_failed")
            require(clients[role].stat(output_path).exists is False, "foreign_workspace_stat_exposed_output")
            expect_error(lambda: clients[role].read(output_path), "not_found")
            passed(stage)

        stage = "foreign_user_library_isolation"
        foreign_source = upload("foreign_user", b"Synthetic foreign library positive control\n")
        require(libraries["foreign_user"].read_file(foreign_source.file_id, revision=foreign_source.revision).content
                == b"Synthetic foreign library positive control\n", "library_positive_control_failed")
        expect_error(lambda: libraries["foreign_user"].read_file(source.file_id, revision=source.revision), "not_found")
        passed(stage)

        stage = "second_agent_explicit_selection"
        expect_error(lambda: libraries["owner"].inputs(restored, agent_scope=second_agent_scope), "forbidden")
        second_selection = libraries["owner"].select_inputs(second_agent_scope, {"/source.txt": source.file_id})
        second_inputs = libraries["owner"].inputs(second_selection, agent_scope=second_agent_scope)
        require(second_inputs.read("/source.txt").content == original, "second_agent_selection_mismatch")
        require(libraries["owner"].read_file(source.file_id, revision=source.revision).content == original,
                "original_changed")
        require(clients["owner"].read(output_path, revision=current.revision).content == updated,
                "owner_output_changed")
        passed(stage)
        report["status"] = "cleaning_up"
    except Exception as error:
        report["checks"].append({"name": stage, "status": "failed", "error": error_code(error)})
        report["status"] = "failed"
    finally:
        for (kind, role, path), revision in reversed(list(owned.items())):
            entry = {"kind": kind, "scope": role, "path": path, "expected_revision": revision,
                     "operation_id": str(uuid.uuid4()), "status": "unconfirmed"}
            report["cleanup"].append(entry)
            try:
                checkpoint()
            except Exception:
                # Reporting failure must not prevent exact-revision cleanup.
                report["report_write_failed"] = True
            try:
                if kind == "library":
                    tombstone = libraries[role].delete_file(path, expected_revision=revision, operation_id=entry["operation_id"])
                    expect_error(lambda: libraries[role].read_file(path, revision=revision), "not_found")
                else:
                    tombstone = clients[role].delete(path, expected_revision=revision, operation_id=entry["operation_id"])
                    observed = clients[role].stat(path)
                    require(not observed.exists and observed.revision == tombstone.revision, "cleanup_readback_mismatch")
                entry.update(status="deleted", tombstone_revision=tombstone.revision)
            except Exception as error:
                entry.update(status="failed", error=error_code(error))
        report["cleanup_complete"] = (
            all(item["status"] == "deleted" for item in report["cleanup"])
            and all(item["status"] != "unconfirmed" for item in report["mutations"])
        )
        report["status"] = "passed" if (
            report["status"] == "cleaning_up" and report["cleanup_complete"]
            and not report.get("report_write_failed")
        ) else "failed"
        report["finished_at_utc"] = datetime.now(timezone.utc).isoformat()
        try:
            checkpoint()
        except Exception:
            report.update(status="failed", report_write_failed=True)
    return report


def token_file(path: Path) -> Callable[[], str]:
    """Read on every request so a trusted process can rotate the credential."""
    def provide() -> str:
        return path.read_text().strip()
    return provide


def report_writer(path: Path) -> Callable[[dict[str, Any]], None]:
    # Refuse to overwrite any existing file, including a credential or old report.
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    os.close(descriptor)

    def write(report: dict[str, Any]) -> None:
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, prefix=path.name + ".", delete=False) as stream:
                temporary = Path(stream.name)
                json.dump(report, stream, indent=2)
                stream.write("\n")
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temporary, path)
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)
    return write


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", required=True, help="verified HTTPS origin or public service prefix")
    parser.add_argument("--scope-file", type=Path, required=True, help="trusted JSON owner, foreign_user and second_agent scopes")
    parser.add_argument("--token-file", type=Path, required=True, help="gateway bearer token, reread for every request")
    parser.add_argument("--foreign-user-token-file", type=Path)
    parser.add_argument("--second-agent-token-file", type=Path)
    parser.add_argument("--ca-bundle", type=Path)
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--read-chunk-bytes", type=int, default=64 * 1024,
                        help="SDK read-page size, must fit the deployment's inline_bytes budget")
    parser.add_argument("--report", type=Path, required=True, help="new evidence file, must not already exist")
    args = parser.parse_args(argv)
    try:
        values = json.loads(args.scope_file.read_text())
        if not isinstance(values, dict) or set(values) != {"owner", "foreign_user", "second_agent"}:
            raise ValueError("Three explicit scopes are required.")
        scopes = {role: WorkspaceScope(**value) for role, value in values.items()}
        validate_scopes(scopes["owner"], scopes["foreign_user"], scopes["second_agent"])
        context = ssl.create_default_context(cafile=str(args.ca_bundle) if args.ca_bundle else None)
        report = run_probe(
            args.base_url, owner_scope=scopes["owner"], foreign_user_scope=scopes["foreign_user"],
            second_agent_scope=scopes["second_agent"], token_provider=token_file(args.token_file),
            foreign_user_token_provider=token_file(args.foreign_user_token_file) if args.foreign_user_token_file else None,
            second_agent_token_provider=token_file(args.second_agent_token_file) if args.second_agent_token_file else None,
            ssl_context=context, timeout=args.timeout, read_chunk_bytes=args.read_chunk_bytes,
            evidence_writer=report_writer(args.report),
        )
    except (OSError, ValueError, TypeError):
        parser.exit(2, "Deployment probe could not start. Check trusted scopes, HTTPS URL, CA, credentials and a new writable report path.\n")
    print("Workspace deployment probe " + report["status"] + ". Reconnect evidence only, no service restart.")
    if report.get("report_write_failed"):
        print("Evidence could not be fully saved. Reconciliation details follow:")
        print(json.dumps(report, indent=2))
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
