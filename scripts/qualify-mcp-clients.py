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
from importlib.metadata import version
import json
from pathlib import Path
import tempfile

import httpx2
from agents import Agent, RunContextWrapper
from agents.mcp import MCPServerStdio, MCPServerStreamableHttp
from agents.tracing import set_trace_provider
from agents.tracing.provider import DefaultTraceProvider
from mcp import Client
from mcp.client.stdio import StdioServerParameters
from mcp.shared.exceptions import MCPError

from mcp_client_fixtures import (
    CONTENT, TOKEN, TOOLS, binary_evidence, fixture, hosted_fixture, http_sidecar, launch,
)


QUALIFIED = {"mcp": "2.3.0", "openai-agents": "0.27.0"}
MODERN_PROTOCOL = "2026-07-28"
LEGACY_PROTOCOL = "2025-11-25"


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
        for mode in ("legacy", "auto", MODERN_PROTOCOL):
            async with Client(
                StdioServerParameters(**params), mode=mode, read_timeout_seconds=10,
            ) as client:
                checks = await exercise(client)
                expected = LEGACY_PROTOCOL if mode == "legacy" else MODERN_PROTOCOL
                assert client.protocol_version == expected, "unexpected negotiated MCP revision"
                name = "modern_only" if mode == MODERN_PROTOCOL else mode
                results.append({
                    "name": "mcp_stdio_" + name, "status": "passed",
                    "protocol": client.protocol_version, "checks": checks,
                })
        async with MCPServerStdio(
            params=params, client_session_timeout_seconds=10,
        ) as client:
            checks = await exercise(client, agent_sdk=True)
            assert client.session.protocol_version == MODERN_PROTOCOL
            results.append({
                "name": "openai_agents_stdio", "status": "passed",
                "protocol": client.session.protocol_version, "checks": checks,
            })

        async with http_sidecar(binary, directory) as endpoint:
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
                assert client.session.protocol_version == MODERN_PROTOCOL
                results.append({
                    "name": "openai_agents_streamable_http", "status": "passed",
                    "protocol": client.session.protocol_version, "checks": checks,
                })
            assert not (directory / "storage/new.txt").exists(), "denied write changed storage"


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
        assert client.session.protocol_version == MODERN_PROTOCOL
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
    with hosted_fixture(binary) as (fixture, alice, bob):
        evidence = asyncio.run(exercise_hosted(fixture, alice, bob))
        results.append({
            "name": "openai_agents_hosted_tls_oauth", "status": "passed", **evidence,
        })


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
