# ADR 0017: Current MCP and scoped application workspace tools

- Status: accepted for opt-in implementation
- Decision date: 2026-12-14
- User approval: current MCP and FastMCP support, with an agent platform using
  LangGraph as the first integration target and a deliberately narrow storage scope
- Extends [ADR 0016](0016-scoped-agent-workspaces.md)

## Problem

Infimount already persists user originals and agent workspaces over qualified
S3 or managed filesystem content. LangGraph can use the DeepAgents backend, but
ordinary graphs lack a small scoped tool adapter. Testing a real graph with a
transport double and testing the hosted process separately do not establish the
combined integration. The prior MCP compatibility shim only lets current clients
fall back to a legacy protocol.

The consuming application needs durable files across agent runs while retaining
its own login, agent permissions, graph checkpoints and
sandbox runtime. Infimount should supply this storage contract without becoming
another agent runtime, identity service or general MCP gateway.

## Decision

### Native protocol support

Upgrade the official Rust MCP SDK to rmcp 3.13.0. Serve MCP 2026-07-28 natively
and retain the supported legacy initialize flow. Use upstream protocol handling
for discovery, request metadata, HTTP routing headers and version-specific
results. Remove the discovery-rejection compatibility shim and the obsolete
RUSTSEC-2026-0462 exception.

FastMCP package versions are independent of the MCP wire version. Qualify the
maintained FastMCP 3.4.15 client and current 4.2.9 client in separate environments.
The former uses the legacy protocol. The latter must use the modern protocol,
including a modern-only client that cannot fall back. Retain existing MCP Python,
OpenAI Agents and JavaScript client checks.

This enables the core protocol used by Infimount's tools. It does not advertise
extensions, background tasks, sampling or other capabilities that Infimount does
not implement.

### One scoped workspace tool implementation

Add a dependency-free operation layer over `WorkspaceClient` and thin optional
factories for LangGraph tools and a FastMCP server instance. Both expose the same
bounded stat, list, read, write and delete operations. Selected original inputs
add list and read operations only when the trusted application supplies an
explicit selection.

The model-facing schemas contain file paths, content, revisions and retry IDs.
They do not contain an owner identity, agent ID, backend configuration or token.
Listing and reading use the client's configured page sizes. No additional daily
or lifetime throughput ceilings are introduced.

Writes and deletes require an explicit expected revision. A stale mutation
returns a conflict. It must never be retried automatically against a newer
revision. A supplied operation ID reconciles the same attempted mutation.

### Application boundary

```mermaid
flowchart TD
    S["Application: login and agent permission"] --> G["LangGraph tool adapter"]
    S --> M["Scoped MCP facade"]
    G --> W["Infimount workspace API"]
    M --> W
    W --> D["SQL file metadata"]
    W --> B["OpenDAL and managed content"]
    B --> O["Versioned S3"]
    B --> F["Qualified mounted filesystem"]
```

The application binds one authorized scope in trusted code and obtains a fresh
credential for each operation. Its credential callback rechecks current membership. The
FastMCP factory returns a server object and does not open a listener. A shared
network deployment must authenticate its own caller and resolve the authorized
scope before routing to that object. One owner's server object must never become
an unauthenticated endpoint shared by unrelated users.

Direct LangGraph integration does not require MCP. The MCP facade is for clients
that use that protocol. Both reach the same authenticated workspace service and
the same consistency rules. Storage credentials remain at the service, while
graph checkpoints and sandbox execution remain in the application.

### Storage scope

The supported managed-content profiles remain those in
[the hosted workspace guide](../hosted-agent-workspaces.md) and
[the replicated profile](../replicated-agent-workspaces.md). A mounted CephFS
deployment is a candidate for the existing immutable-file contract, not a new
provider implementation or a claim of qualification. Test its actual client,
mount, durability and failover before admitting that deployment. The same applies
to NFS products beyond the tested profile.

## Alternatives considered

| Alternative | Decision |
| --- | --- |
| Force all Python graph calls through MCP | Unnecessary extra protocol hop and dependencies for a trusted in-process adapter |
| Make MCP tool arguments select arbitrary owner or backend | Rejected because model-supplied values cannot establish application authority |
| Add mutable workspace operations to the existing artifact tool catalog | Keep separate contracts so create-only artifacts retain their behavior |
| Replace the Rust service with FastMCP | No need to replace storage, transport and native packaging to interoperate with a client library |
| Add live mounts, memory search, workflow execution and broad provider SDKs | Outside this focused integration target |

## Acceptance

1. Actual sidecar and hosted binaries serve modern and legacy clients, with
   expected protocol versions recorded alongside exact binary digests.
2. Modern discovery and direct first requests retain authentication, path policy,
   input limits and tool allowlists. Legacy clients retain their wire shapes.
3. Both tool factories use the same file operations, expose no scope or credential
   arguments and preserve revision conflicts and immutable selected inputs.
4. A real LangGraph graph uses real HTTPS against the production hosted binary,
   writes an output, retrieves it in a new thread and rejects stale writes and
   revoked application access. Deterministic tool calls require no paid model.
5. Existing desktop, DeepAgents, hosted identity, transfer, replication and release
   gates continue to pass. Optional extras do not become base Python dependencies.

The consuming application's login and agent-membership integration remains a
deployment acceptance step. Source qualification does not claim access to or
modification of proprietary application code.

## Narrow roadmap

Complete this shared tool and protocol contract first. Then qualify one application
deployment with one storage profile and its existing sandbox provider. Add
interfaces or consistency features only for a demonstrated workflow gap.
See [the application integration guide](../studio-workspace-integration.md).

## Primary upstream contracts

- [MCP 2026-07-28 versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
- [Official rmcp migration guide](https://github.com/modelcontextprotocol/rust-sdk/discussions/969)
- [FastMCP releases](https://github.com/PrefectHQ/fastmcp/releases)
- [LangGraph workflows and tools](https://docs.langchain.com/oss/python/langgraph/workflows-agents)
