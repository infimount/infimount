# Agent harness compatibility

This matrix separates a storage tool connection, a persistent file backend and
an Infimount-managed Agent Task launch. Support for one does not imply support
for the other two. Evidence was reviewed on 2026-12-13.

## Integration surfaces

| Surface | Contract | Current evidence and boundary |
| --- | --- | --- |
| Python DeepAgents | `InfimountBackend` and `InfimountInputsBackend` implement `BackendProtocol` | Qualified with `deepagents==0.7.49`, Python 3.11+. Real synchronous/async protocol, middleware, composite routing and complete deterministic agent graph tests. No shell execution. |
| LangGraph | Workspace files can outlive graph threads through the stable owner tuple | The application still supplies the graph checkpointer and persists selected-input metadata. Infimount is not a LangGraph checkpoint store. |
| Ordinary desktop MCP | stdio or loopback Streamable HTTP filesystem tools | Generated setup for Claude Code/Desktop, Cursor, VS Code and OpenCode. Pi has an extension starter. Protocol/configuration tests do not certify every client release or model. |
| Hosted artifact MCP | OAuth-protected Streamable HTTP tools for immutable artifacts | Production HTTP/TLS/OAuth qualification and the actual current OpenAI Agents SDK exercise the artifact surface. The mutable `/workspace` API is a separate authenticated HTTP contract, not an MCP tool. |
| First-class desktop Agent Tasks | Restricted, task-scoped launch, followed by independent review and publication | Only Codex is enabled. Its terminal handoff is detached, so it is not a supervised job with captured completion/cancellation. Broader client qualification needs packaged real-client evidence. |
| Claude Code Agent Tasks | Experimental `claude-pilot` feature | Not enabled in ordinary builds. Authenticated packaged Unix qualification remains outstanding. Windows process containment is not implemented. Normal Claude MCP access remains separate. |
| OpenAI Agents SDK / Claude Agent SDK | MCP clients for connecting tool servers | OpenAI Agents 0.27.0 and MCP Python 2.3.0 are qualified against the actual sidecar over stdio and authenticated loopback HTTP, plus the hosted binary through verified TLS and synthetic JWT/JWKS. SDK FunctionTool conversion is covered. Claude Agent SDK supports MCP but has not been independently qualified here. Neither has a shipped native Infimount workspace or sandbox-provider adapter. |
| JavaScript DeepAgents | Separate JavaScript backend protocol | No native JavaScript adapter is shipped. Use trusted application integration with the HTTP API or an appropriate MCP surface. Python adapter qualification does not cover JavaScript. |
| E2B, Daytona, Modal and other sandboxes | Explicit file materialization and compare-and-swap commit | Helpers require the `SandboxFiles` protocol. Raw provider objects are not promised to match it. Use a compatible DeepAgents backend or a provider adapter, then qualify that actual provider. No continuous mount or automatic sync is provided. |

## DeepAgents evidence

Run the pinned gate with:

```sh
python -m pip install 'deepagents==0.7.49'
python scripts/test-deepagents-workspace.py
```

The gate refuses a missing/different DeepAgents version and refuses skipped
tests. The complete graph regression uses the actual `create_deep_agent`,
`CompositeBackend`, filesystem tools and LangGraph runtime. A deterministic chat
model issues tool calls and an in-memory transport double implements the HTTP
boundary. It proves:

- Selected originals can be read through `/inputs/` and cannot be overwritten.
- Agent outputs remain writable and can be read by a fresh backend in another
  graph thread with the same owner tuple.
- Graph checkpoints and workspace files have independent lifetimes.
- A file-only backend does not register the `execute` tool.

The 2026-12-13 local run passed 30 tests with DeepAgents 0.7.49, LangGraph 1.3.3
and LangChain 1.6.0 on Python 3.12. This is real harness execution with a model
stub and transport double. Separate hosted process gates cover the deployed
service contracts. Neither proves the consuming application's login, membership
checks, sandbox launcher or end-to-end model quality.

## MCP version compatibility

The current lockfile resolves rmcp 1.8.0. Older protocol gates use the
`initialize` handshake and MCP `2025-06-18`. Current MCP Python SDK v2 clients
first send `server/discover`, then can fall back to the legacy handshake.
Review found that rmcp closed stdio on that first request, preventing fallback.
The stdio transport now answers the pre-initialize discovery probe with
JSON-RPC method-not-found and keeps the connection open. This applies to both
ordinary and task-scoped stdio. It does not advertise the newer protocol.
Clients that require the modern discovery protocol without legacy fallback are
outside the server's current protocol support.

Run the real-client gate with the built Linux sidecar:

```sh
python -m pip install 'mcp==2.3.0' 'openai-agents==0.27.0'
python scripts/qualify-mcp-clients.py --binary target/debug/infimount_mcp --report mcp-clients-acceptance.json
```

The gate covers MCP Python's legacy and automatic modes, OpenAI Agents stdio,
and OpenAI Agents authenticated loopback Streamable HTTP. It verifies the actual
tool catalog, allowed reads, denied paths, disabled writes and SDK FunctionTool
schema conversion. Automatic stdio negotiation falls back to `2025-11-25`.
It records client versions and the exact sidecar digest, uses synthetic data,
disables tracing and makes no model calls. These tests are included in Rust CI
and release qualification.

The hosted branch reuses the existing disposable process fixture:

```sh
python -m pip install 'moto[server,s3]==5.2.6' 'mcp==2.3.0' 'openai-agents==0.27.0'
python scripts/qualify-mcp-clients.py --hosted-binary target/debug/infimount-hosted --report hosted-mcp-clients-acceptance.json
```

The 2026-12-13 local run passed all five cases:

| Actual client and transport | Verified boundary |
| --- | --- |
| MCP Python 2.3.0, legacy stdio | Initialization, exact tool catalog, read, path denial, disabled write |
| MCP Python 2.3.0, automatic stdio | Discovery fallback plus the same tool/policy checks |
| OpenAI Agents 0.27.0, stdio | Current SDK connection and FunctionTool schema conversion |
| OpenAI Agents 0.27.0, authenticated loopback HTTP | Current SDK automatic negotiation, policy checks and tool conversion |
| OpenAI Agents 0.27.0, hosted HTTPS | Verified private CA, JWT/JWKS authentication, eight-tool catalog, exact allowed bytes, foreign-principal denial, create-only publication and tool conversion |

The hosted case is included in hosted data-plane CI and uses the real service
binary. It supplies a synthetic access token directly. External OAuth consent,
real identity-provider accounts, hosted SaaS MCP clients, paid model calls and
the consuming application's complete workflow are separate evidence. This
qualification does not turn those deployment choices into a mandatory manual
release gate.

The current HTTP SDK can log a nonfatal session-termination warning because
rmcp returns HTTP 202 after successfully closing a desktop HTTP session. Tool
operations and the connection cleanup complete. This is not evidence of an
authentication or storage failure.

For the enabled Codex task adapter, executable hashing proves which bytes will
launch. Recognizing `codex-cli <version>` does not independently prove that the
client still honors every launch flag and feature setting. Retain packaged
client evidence and check effective tool availability when updating the client.
Do not infer qualification of arbitrary future versions from a version string.

A no-model check of the public Codex 0.177.4 Linux CLI confirmed the current
launch flags still exist and all 30 feature keys remain recognized. Its feature
listing reports `unified_exec=true` despite the requested `false`, while
`shell_tool=false` remains effective. The exact release's tool-registration
source returns before registering shell, `exec_command` or `write_stdin` when
`shell_tool` is disabled. This is configuration drift worth tracking, not an
observed shell-authority bypass. The check is not an authenticated packaged
Agent Task run or evidence about arbitrary later Codex releases.

## Remaining deployment acceptance

Before making broader compatibility claims, retain evidence for the exact
packaged client and server versions, authentication mode, storage provider and
sandbox configuration. The useful scenario is selected upload, agent read and
edit, explicit output commit, process restart and retrieval. Include a stale
write conflict and a denied foreign user/agent request. It is unnecessary to
test every model to establish the storage protocol, but a real application
workflow is required to establish the application integration.

## Upstream contracts

- [DeepAgents backend protocol](https://reference.langchain.com/python/deepagents/backends/protocol/BackendProtocol)
- [DeepAgents package and supported Python versions](https://pypi.org/project/deepagents/)
- [OpenAI Agents SDK MCP transports and v1/v2 negotiation](https://openai.github.io/openai-agents-python/beta/mcp/)
- [Claude Agent SDK MCP configuration](https://code.claude.com/docs/en/agent-sdk/mcp)
- [Codex MCP configuration](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)
- [Codex 0.177.4 shell-tool registration](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/core/src/tools/spec_plan.rs#L1444-L1481)
- [OpenAI Agents SDK sandbox clients](https://openai.github.io/openai-agents-python/beta/sandbox/clients/)
- [E2B's DeepAgents wrapper](https://docs.e2b.dev/agents/deep-agents)
- [Daytona's native filesystem API](https://www.daytona.io/docs/en/python-sdk/sync/file-system/)

Related Infimount contracts: [MCP setup](mcp-client-setup.md),
[Agent Task adapters](agent-task-adapters.md),
[Claude task qualification](agent-task-claude-contract.md),
[hosted workspaces](hosted-agent-workspaces.md) and
[reusable user uploads](user-upload-library.md).
