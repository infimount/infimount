"""Disposable real-process fixtures shared by independently pinned MCP clients.

This module has no MCP or agent SDK dependency. FastMCP 3 and 4 deliberately run
in separate environments because they use different MCP Python SDK majors.
"""
from __future__ import annotations

from contextlib import asynccontextmanager, contextmanager
import asyncio
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace


TOOLS = {"list_dir", "stat_path", "read_file"}
CONTENT = "Infimount current-client qualification"
TOKEN = "synthetic-local-mcp-qualification"


def fixture(directory: Path) -> None:
    config = directory / ".infimount"
    config.mkdir()
    (config / "mcp_settings.json").write_text(json.dumps({
        "schemaVersion": 2,
        "enabled": True,
        "transport": "stdio",
        "bindAddress": "127.0.0.1",
        "port": 7331,
        "enabledTools": sorted(TOOLS),
        "securityBaselineVersion": 2,
    }))
    storage = directory / "storage"
    (storage / "blocked").mkdir(parents=True)
    (storage / "hello.txt").write_text(CONTENT)
    (storage / "blocked/secret.txt").write_text("not agent-visible")
    (config / "storages.json").write_text(json.dumps([{
        "id": "11111111-1111-4111-8111-111111111111",
        "name": "Qualification",
        "backend": "local",
        "config": {"root": str(storage)},
        "enabled": True,
        "mcp_exposed": True,
        "read_only": True,
        "mcp_policy": {
            "version": 2, "default_access": "read_only", "denied_paths": ["blocked"],
        },
        "created_at": "2026-12-13T00:00:00Z",
        "updated_at": "2026-12-13T00:00:00Z",
    }]))


def launch(binary: Path, *arguments: str) -> list[str]:
    # Missing HOME makes the sidecar use the fixture's private working directory.
    # Never read or replace the invoking user's storage registry or token.
    return [
        "/usr/bin/env", "-u", "HOME", "-u", "INFIMOUNT_AUTH_TOKEN", "RUST_LOG=error",
        str(binary), *arguments,
    ]


@asynccontextmanager
async def http_sidecar(binary: Path, directory: Path):
    command = launch(binary, "serve", "--transport", "http", "--port", "0")
    command.insert(command.index(str(binary)), "INFIMOUNT_AUTH_TOKEN=" + TOKEN)
    process = await asyncio.create_subprocess_exec(
        *command, cwd=directory,
        stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
    )
    try:
        while True:
            line = await asyncio.wait_for(process.stderr.readline(), timeout=10)
            if not line:
                raise AssertionError("HTTP sidecar exited before listening")
            if b"listening at " in line:
                endpoint = line.decode().split("listening at ", 1)[1].strip()
                break
        yield endpoint
    finally:
        if process.returncode is None:
            process.terminate()
            try:
                await asyncio.wait_for(process.wait(), timeout=5)
            except TimeoutError:
                process.kill()
                await process.wait()


@contextmanager
def hosted_fixture(binary: Path):
    # Load Moto only for hosted tests, never for ordinary sidecar qualification.
    root = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location(
        "hosted_process_fixture", root / "scripts/qualify-hosted-process.py",
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    with tempfile.TemporaryDirectory(prefix="infimount-hosted-clients-") as temporary:
        directory = Path(temporary)
        data = directory / "data"
        data.mkdir()
        for prefix, name, content in (
            (module.ALICE, "hello.txt", CONTENT),
            (module.BOB, "secret.txt", "other-principal-secret"),
        ):
            target = data / prefix.removeprefix("/Artifacts/")
            target.mkdir(parents=True)
            (target / name).write_text(content)
        fixture = module.Fixture(directory)
        service = None
        try:
            config = json.loads((root / "deploy/hosted/example-local.json").read_text())
            config.update(
                public_url=fixture.origin, listen=f"127.0.0.1:{fixture.backend_port}",
                allow_non_loopback=False,
            )
            config["auth"].update(
                issuer=fixture.origin + "/identity", audience=fixture.origin + "/mcp",
                jwks_url=fixture.origin + "/jwks",
            )
            for grant in config["grants"]:
                grant["issuer"] = fixture.origin + "/identity"
            config["storages"][0]["record"]["config"]["root"] = str(data)
            service = module.Service(
                SimpleNamespace(binary=binary, image=None), fixture, config, data,
            )
            service.start()
            yield fixture, module.ALICE, module.BOB
            assert not fixture.errors, "hosted fixture reported a contract violation"
            created = data / module.ALICE.removeprefix("/Artifacts/") / "new.txt"
            assert created.read_text() == "first", "rejected overwrite changed stored bytes"
        finally:
            if service is not None:
                service.stop()
            fixture.close()


def binary_evidence(binary: Path, *, version_command: bool = True) -> dict[str, str]:
    with binary.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    evidence = {"sha256": digest}
    if version_command:
        evidence["version"] = subprocess.check_output(
            [str(binary), "--version"], text=True, timeout=5,
        ).strip()
    return evidence
