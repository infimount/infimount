#!/usr/bin/env python3
"""Qualify one pinned FastMCP client major against actual Infimount binaries.

Run through qualify-fastmcp-clients.sh for isolated FastMCP 3 and 4 environments.
Both majors exercise real stdio and authenticated HTTP. The optional hosted
branch reuses the production TLS/JWT fixture with certificate checks enabled.
No models, real credentials or external storage services are involved.
"""
from __future__ import annotations

import argparse
import asyncio
import base64
from importlib.metadata import version
import json
from pathlib import Path
import tempfile

from fastmcp import Client
from fastmcp.client.transports import StdioTransport, StreamableHttpTransport

from mcp_client_fixtures import (
    CONTENT, TOKEN, TOOLS, binary_evidence, fixture, hosted_fixture, http_sidecar, launch,
)


QUALIFIED = {
    3: {"fastmcp": "3.4.15", "mcp": "1.30.0"},
    4: {"fastmcp": "4.2.9", "mcp": "2.3.0"},
}
PROTOCOLS = {3: "2025-11-25", 4: "2026-07-28"}


def connection_evidence(client: Client, major: int) -> dict:
    if major == 3:
        protocol = client.initialize_result.protocolVersion
        server = client.initialize_result.serverInfo
    else:
        protocol = client.protocol_version
        server = client.server_info
    assert protocol == PROTOCOLS[major], "unexpected negotiated MCP revision"
    assert server is not None, "missing actual server identity"
    return {"protocol": protocol, "server_version": server.version}


def http_client_factory(major: int, *, context=True):
    # FastMCP 3 uses httpx and MCP 1. FastMCP 4 uses httpx2 and MCP 2.
    # The dedicated interpreter isolates these dependencies from each other.
    if major == 3:
        import httpx as http
    else:
        import httpx2 as http

    def create(**kwargs):
        kwargs.update(verify=context, trust_env=False, follow_redirects=False)
        return http.AsyncClient(**kwargs)

    return create


async def exercise(client: Client, major: int) -> dict:
    assert {tool.name for tool in await client.list_tools()} == TOOLS
    read = await client.call_tool("read_file", {"path": "/Qualification/hello.txt"})
    assert not read.is_error and CONTENT in str(read), "authorized read failed"
    denied = await client.call_tool("read_file", {
        "path": "/Qualification/blocked/secret.txt",
    }, raise_on_error=False)
    assert denied.is_error and "ERR_MCP_POLICY_DENIED" in str(denied), "path policy bypass"
    assert "not agent-visible" not in str(denied), "denied content leaked"
    if major == 3:
        from mcp.shared.exceptions import McpError as ProtocolError
    else:
        from mcp.shared.exceptions import MCPError as ProtocolError
    try:
        await client.call_tool("write_file", {
            "path": "/Qualification/new.txt", "content": "must not be written",
        }, raise_on_error=False)
    except ProtocolError as error:
        assert error.error.code == -32601, "unexpected disabled-tool error"
    else:
        raise AssertionError("disabled write tool was accepted")
    return {
        **connection_evidence(client, major),
        "checks": ["tool_catalog", "authorized_read", "denied_path", "disabled_write"],
    }


async def require_auth(endpoint: str, factory) -> None:
    async with factory() as client:
        response = await client.post(endpoint, json={
            "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {},
        }, headers={"Accept": "application/json, text/event-stream"})
        assert response.status_code == 401, "unauthenticated MCP endpoint accepted a request"


async def qualify(binary: Path, major: int, results: list[dict]) -> None:
    with tempfile.TemporaryDirectory(prefix=f"infimount-fastmcp{major}-") as temporary:
        directory = Path(temporary)
        fixture(directory)
        command, *arguments = launch(binary, "serve", "--transport", "stdio")
        transport = StdioTransport(
            command=command, args=arguments, cwd=str(directory), keep_alive=False,
        )
        async with Client(transport, timeout=10, init_timeout=10) as client:
            results.append({
                "name": f"fastmcp{major}_stdio", "status": "passed",
                **await exercise(client, major),
            })
        async with http_sidecar(binary, directory) as endpoint:
            factory = http_client_factory(major)
            await require_auth(endpoint, factory)
            transport = StreamableHttpTransport(
                endpoint, headers={"Authorization": "Bearer " + TOKEN},
                httpx_client_factory=factory,
            )
            async with Client(transport, timeout=10, init_timeout=10) as client:
                evidence = await exercise(client, major)
                evidence["checks"].append("unauthenticated_denial")
                session_id = transport.get_session_id() if major == 3 else None
            if major == 3:
                # rmcp closes the legacy session before returning HTTP 202.
                # MCP Python 1.30 logs a warning for that successful status.
                # Prove that session cleanup occurred instead of hiding it.
                assert session_id, "legacy sidecar did not establish a session"
                async with factory() as http:
                    response = await http.post(endpoint, json={
                        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {},
                    }, headers={
                        "Authorization": "Bearer " + TOKEN,
                        "Accept": "application/json, text/event-stream",
                        "MCP-Session-Id": session_id,
                        "MCP-Protocol-Version": PROTOCOLS[major],
                    })
                    assert response.status_code == 404, "closed legacy session remained usable"
                evidence["checks"].append("legacy_session_retired")
            results.append({
                "name": f"fastmcp{major}_streamable_http", "status": "passed",
                **evidence,
            })
        assert not (directory / "storage/new.txt").exists(), "denied write changed storage"


async def exercise_hosted(fixture, alice: str, bob: str, major: int) -> dict:
    factory = http_client_factory(major, context=fixture.context)
    endpoint = fixture.origin + "/mcp"
    await require_auth(endpoint, factory)
    transport = StreamableHttpTransport(
        endpoint, headers={"Authorization": "Bearer " + fixture.token()},
        httpx_client_factory=factory,
    )
    expected = {
        "list_dir", "stat_path", "read_file", "write_file", "create_download",
        "create_upload", "complete_upload", "abort_upload",
    }
    async with Client(transport, timeout=10, init_timeout=10) as client:
        assert {tool.name for tool in await client.list_tools()} == expected
        read = await client.call_tool("read_file", {"path": alice + "/hello.txt"})
        assert not read.is_error, "hosted authorized read failed"
        assert base64.b64decode(read.structured_content["content"]) == CONTENT.encode()
        denied = await client.call_tool("read_file", {
            "path": bob + "/secret.txt",
        }, raise_on_error=False)
        assert denied.is_error, "hosted principal boundary bypass"
        assert "other-principal-secret" not in str(denied), "foreign content leaked"
        created = await client.call_tool("write_file", {
            "path": alice + "/new.txt", "content": "first",
        })
        assert not created.is_error, "hosted artifact create failed"
        overwrite = await client.call_tool("write_file", {
            "path": alice + "/new.txt", "content": "second",
        }, raise_on_error=False)
        assert overwrite.is_error, "hosted artifact overwrite was accepted"
        return {
            **connection_evidence(client, major),
            "checks": [
                "tls_verified", "oauth_jwks", "tool_catalog", "authorized_read",
                "cross_principal_denial", "create_only", "unauthenticated_denial",
            ],
        }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--major", type=int, choices=(3, 4), required=True)
    parser.add_argument("--binary", type=Path, help="built ordinary MCP sidecar")
    parser.add_argument("--hosted-binary", type=Path, help="built hosted HTTPS/OAuth service")
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if not (args.binary or args.hosted_binary):
        parser.error("at least one of --binary or --hosted-binary is required")
    versions = {name: version(name) for name in QUALIFIED[args.major]}
    if versions != QUALIFIED[args.major]:
        raise SystemExit(f"Install the qualified clients: {QUALIFIED[args.major]}")
    report = {"clients": versions, "model_calls": 0, "binaries": {}, "cases": []}
    failure = None
    try:
        if args.binary:
            binary = args.binary.resolve(strict=True)
            report["binaries"]["sidecar"] = binary_evidence(binary)
            asyncio.run(qualify(binary, args.major, report["cases"]))
        if args.hosted_binary:
            binary = args.hosted_binary.resolve(strict=True)
            report["binaries"]["hosted"] = binary_evidence(binary, version_command=False)
            report["hosted_fixture_versions"] = {
                name: version(name) for name in ("moto", "boto3", "cryptography")
            }
            with hosted_fixture(binary) as (fixture, alice, bob):
                evidence = asyncio.run(exercise_hosted(fixture, alice, bob, args.major))
                report["cases"].append({
                    "name": f"fastmcp{args.major}_hosted_tls_oauth", "status": "passed",
                    **evidence,
                })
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
