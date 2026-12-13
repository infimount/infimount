#!/usr/bin/env python3
"""Qualify real current MCP clients against the built Infimount sidecar.

No model inference, external storage or account credentials are used. Linux
stdio and authenticated loopback Streamable HTTP are exercised with synthetic
local data. The optional hosted branch adds verified TLS and JWT/JWKS fixtures.
Keep dependency pins explicit so a moving client cannot silently change the
meaning of a passing release gate.
"""
from __future__ import annotations

import argparse
import asyncio
import base64
import hashlib
from importlib.metadata import version
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace

import httpx2
from agents import Agent, RunContextWrapper
from agents.mcp import MCPServerStdio, MCPServerStreamableHttp
from agents.tracing import set_trace_provider
from agents.tracing.provider import DefaultTraceProvider
from mcp import Client
from mcp.client.stdio import StdioServerParameters
from mcp.shared.exceptions import MCPError


QUALIFIED = {"mcp": "2.3.0", "openai-agents": "0.27.0"}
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
    # Do not read or replace the invoking user's storage registry or token.
    return [
        "/usr/bin/env", "-u", "HOME", "-u", "INFIMOUNT_AUTH_TOKEN", "RUST_LOG=error",
        str(binary), *arguments,
    ]


async def exercise(client, *, agent_sdk: bool = False) -> list[str]:
    tools = await client.list_tools()
    if hasattr(tools, "tools"):
        tools = tools.tools
    assert {tool.name for tool in tools} == TOOLS, "unexpected tool catalog"
    read = await client.call_tool("read_file", {"path": "/Qualification/hello.txt"})
    assert not read.is_error and CONTENT in str(read), "authorized read failed"
    denied = await client.call_tool("read_file", {
        "path": "/Qualification/blocked/secret.txt",
    })
    assert denied.is_error and "ERR_MCP_POLICY_DENIED" in str(denied), "path policy bypass"
    assert "not agent-visible" not in str(denied), "denied content leaked"
    try:
        await client.call_tool("write_file", {
            "path": "/Qualification/new.txt", "content": "must not be written",
        })
    except MCPError as error:
        assert error.code == -32601, "unexpected disabled-tool error"
    else:
        raise AssertionError("disabled write tool was accepted")
    checks = ["tool_catalog", "authorized_read", "denied_path", "disabled_write"]
    if agent_sdk:
        # Build real SDK FunctionTools, including schema conversion. No Runner
        # or model call is needed to verify this integration boundary.
        agent = Agent(name="Infimount MCP qualification", mcp_servers=[client])
        converted = await agent.get_all_tools(RunContextWrapper(context=None))
        assert {tool.name for tool in converted} == TOOLS, "SDK tool conversion failed"
        checks.append("agent_function_tool_conversion")
    return checks


async def qualify(binary: Path, results: list[dict]) -> None:
    with tempfile.TemporaryDirectory(prefix="infimount-current-mcp-") as temporary:
        directory = Path(temporary)
        fixture(directory)
        command, *arguments = launch(binary, "serve", "--transport", "stdio")
        params = {"command": command, "args": arguments, "cwd": str(directory)}
        for mode in ("legacy", "auto"):
            async with Client(
                StdioServerParameters(**params), mode=mode, read_timeout_seconds=10,
            ) as client:
                checks = await exercise(client)
                results.append({
                    "name": "mcp_stdio_" + mode, "status": "passed",
                    "protocol": client.protocol_version, "checks": checks,
                })
        async with MCPServerStdio(
            params=params, client_session_timeout_seconds=10,
        ) as client:
            checks = await exercise(client, agent_sdk=True)
            results.append({"name": "openai_agents_stdio", "status": "passed", "checks": checks})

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

            def http_client(**kwargs):
                # The endpoint is an isolated loopback fixture. Inheriting a
                # developer's proxy would change the tested network boundary.
                return httpx2.AsyncClient(trust_env=False, follow_redirects=False, **kwargs)

            async with MCPServerStreamableHttp(
                params={
                    "url": endpoint, "headers": {"Authorization": "Bearer " + TOKEN},
                    "httpx_client_factory": http_client,
                },
                client_session_timeout_seconds=10,
            ) as client:
                checks = await exercise(client, agent_sdk=True)
                results.append({
                    "name": "openai_agents_streamable_http", "status": "passed",
                    "checks": checks,
                })
            assert not (directory / "storage/new.txt").exists(), "denied write changed storage"
        finally:
            if process.returncode is None:
                process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), timeout=5)
                except TimeoutError:
                    process.kill()
                    await process.wait()


async def exercise_hosted(fixture, alice: str, bob: str) -> dict:
    def http_client(**kwargs):
        return httpx2.AsyncClient(
            verify=fixture.context, trust_env=False, follow_redirects=False, **kwargs,
        )

    expected = {
        "list_dir", "stat_path", "read_file", "write_file", "create_download",
        "create_upload", "complete_upload", "abort_upload",
    }
    async with MCPServerStreamableHttp(
        params={
            "url": fixture.origin + "/mcp",
            "headers": {"Authorization": "Bearer " + fixture.token()},
            "httpx_client_factory": http_client,
        },
        client_session_timeout_seconds=10,
    ) as client:
        assert {tool.name for tool in await client.list_tools()} == expected
        read = await client.call_tool("read_file", {"path": alice + "/hello.txt"})
        assert not read.is_error, "hosted authorized read failed"
        assert base64.b64decode(read.structured_content["content"]) == CONTENT.encode()
        denied = await client.call_tool("read_file", {"path": bob + "/secret.txt"})
        assert denied.is_error, "hosted principal boundary bypass"
        assert "other-principal-secret" not in str(denied), "foreign content leaked"
        created = await client.call_tool("write_file", {
            "path": alice + "/new.txt", "content": "first",
        })
        assert not created.is_error, "hosted artifact create failed"
        overwrite = await client.call_tool("write_file", {
            "path": alice + "/new.txt", "content": "second",
        })
        assert overwrite.is_error, "hosted artifact overwrite was accepted"
        agent = Agent(name="Infimount hosted qualification", mcp_servers=[client])
        converted = await agent.get_all_tools(RunContextWrapper(context=None))
        assert {tool.name for tool in converted} == expected, "hosted SDK conversion failed"
        server_info = client.session.server_info
        evidence = {
            "server_version": server_info.version,
            "protocol": client.session.protocol_version,
        }
    evidence["checks"] = [
        "tls_verified", "oauth_jwks", "tool_catalog", "authorized_read",
        "cross_principal_denial", "create_only", "agent_function_tool_conversion",
    ]
    return evidence


def qualify_hosted(binary: Path, results: list[dict]) -> None:
    # Reuse the production HTTPS/OAuth fixture. Its Moto dependency is loaded
    # only for this optional hosted branch, never for the ordinary sidecar gate.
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
            evidence = asyncio.run(exercise_hosted(fixture, module.ALICE, module.BOB))
            assert not fixture.errors, "hosted fixture reported a contract violation"
            created = data / module.ALICE.removeprefix("/Artifacts/") / "new.txt"
            assert created.read_text() == "first", "rejected overwrite changed stored bytes"
            results.append({
                "name": "openai_agents_hosted_tls_oauth", "status": "passed",
                **evidence,
            })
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


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="built ordinary MCP sidecar")
    parser.add_argument("--hosted-binary", type=Path, help="built hosted HTTPS/OAuth service")
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if not (args.binary or args.hosted_binary):
        parser.error("at least one of --binary or --hosted-binary is required")
    versions = {name: version(name) for name in QUALIFIED}
    if versions != QUALIFIED:
        raise SystemExit("Install the qualified clients: mcp==2.3.0 openai-agents==0.27.0")
    tracing = DefaultTraceProvider()
    tracing.set_disabled(True)
    set_trace_provider(tracing)
    report = {
        "clients": versions, "model_calls": 0, "binaries": {}, "cases": [],
    }
    failure = None
    try:
        if args.binary:
            binary = args.binary.resolve(strict=True)
            report["binaries"]["sidecar"] = binary_evidence(binary)
            asyncio.run(qualify(binary, report["cases"]))
        if args.hosted_binary:
            binary = args.hosted_binary.resolve(strict=True)
            # Hosted reports its version in the real MCP handshake, not a CLI
            # --version command. Retain that evidence with its test case.
            report["binaries"]["hosted"] = binary_evidence(binary, version_command=False)
            report["hosted_fixture_versions"] = {
                name: version(name) for name in ("moto", "boto3", "cryptography")
            }
            qualify_hosted(binary, report["cases"])
        report["status"] = "passed"
    except Exception as error:
        report["status"] = "failed"
        report["error_type"] = type(error).__name__
        failure = error
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    if failure is not None:
        raise failure


if __name__ == "__main__":
    main()
