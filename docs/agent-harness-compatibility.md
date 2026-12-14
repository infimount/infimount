# Agent harness compatibility

This matrix separates a storage tool connection, a persistent file backend and
an Infimount-managed Agent Task launch. Support for one does not imply support
for the other two. Evidence and supported integration targets were reviewed on 2026-12-14.

## Integration surfaces

| Surface | Contract | Current evidence and boundary |
| --- | --- | --- |
| Python DeepAgents | `InfimountBackend` and `InfimountInputsBackend` implement `BackendProtocol` | Dependency range `deepagents>=0.7.15,<0.8`, with API tests for exact 0.7.15 (legacy) and 0.7.49 (recommended for new production installs), Python 3.11+. Real synchronous/async protocol, middleware, composite routing and complete deterministic agent graph tests. No shell execution. |
| LangGraph | `create_workspace_tools` returns sync/async tools for `ToolNode`, with workspace files outliving graph threads | Pinned LangGraph 1.3.3, model schemas contain only file arguments, real graph over the hosted HTTPS service. The consuming application supplies authorization, selected-input metadata and its graph checkpointer. |
| Scoped FastMCP workspace facade | `create_workspace_server` exposes the same fixed-scope file operations | FastMCP 3.4.15 and 4.2.9 in separate environments, real in-process clients and shared operation tests. No listener starts automatically. The embedding application authenticates callers and binds one authorized owner. |
| Ordinary desktop MCP | stdio or loopback Streamable HTTP filesystem tools | Generated setup for Claude Code/Desktop, Cursor, VS Code and OpenCode. Pi has an extension starter. Protocol/configuration tests do not certify every client release or model. |
| Hosted artifact MCP | OAuth-protected Streamable HTTP tools for immutable artifacts | Production HTTP/TLS/OAuth qualification and the actual current OpenAI Agents SDK exercise the artifact surface. The mutable `/workspace` API is separate. Its optional scoped Python MCP facade does not alter the artifact catalog. |
| First-class desktop Agent Tasks | Restricted, task-scoped launch, followed by independent review and publication | Only Codex is enabled. Its terminal handoff is detached, so it is not a supervised job with captured completion/cancellation. Broader client qualification needs packaged real-client evidence. |
| Claude Code Agent Tasks | Experimental `claude-pilot` feature | Not enabled in ordinary builds. Authenticated packaged Unix qualification remains outstanding. Windows process containment is not implemented. Normal Claude MCP access remains separate. |
| OpenAI Agents SDK / Claude Agent SDK | MCP clients for connecting tool servers | OpenAI Agents 0.27.0 and MCP Python 2.3.0 are qualified against the actual sidecar over stdio and authenticated loopback HTTP, plus the hosted binary through verified TLS and synthetic JWT/JWKS. SDK FunctionTool conversion is covered. Claude Agent SDK supports MCP but has not been independently qualified here. Neither has a shipped native Infimount workspace or sandbox-provider adapter. |
| JavaScript DeepAgents | Separate JavaScript backend protocol | No native JavaScript adapter is shipped. Use trusted application integration with the HTTP API or an appropriate MCP surface. Python adapter qualification does not cover JavaScript. |
| E2B, Daytona, Modal and other sandboxes | Explicit file materialization and compare-and-swap commit | Helpers require the `SandboxFiles` protocol. Raw provider objects are not promised to match it. Use a compatible DeepAgents backend or a provider adapter, then qualify that actual provider. No continuous mount or automatic sync is provided. |

## DeepAgents evidence

The optional package extra accepts `deepagents>=0.7.15,<0.8`. The adapter does
not require equality with one CI pin. Exact 0.7.15 is retained as legacy
interoperability evidence. **Use the tested 0.7.49 for new production installs.**
The dependency range does not establish qualification of every intervening or
future 0.7 release.

[GHSA-47w2-rfrr-wvq8](https://github.com/langchain-ai/deepagents/security/advisories/GHSA-47w2-rfrr-wvq8)
affects versions `>=0.5.2,<0.7.25` and is fixed in 0.7.25. It concerns configured
path-based denial or approval rules with `FilesystemBackend`, where an alternate
path can reach a target the rule intended to restrict. Infimount's remote logical
workspace tests establish its API and owner checks. They do not certify
`FilesystemBackend`, other `CompositeBackend` routes or external sandboxes.
Those components need acceptance against the application's actual configuration.

Run each pinned qualification in a separate Python environment. For the
recommended 0.7.49:

```sh
python -m pip install 'deepagents==0.7.49' 'langgraph==1.3.3'
python scripts/test-deepagents-workspace.py --deepagents-version 0.7.49
python scripts/test-workspace-tools.py --framework langgraph
```

For legacy interoperability with 0.7.15:

```sh
python -m pip install 'deepagents==0.7.15' 'langgraph==1.3.3'
python scripts/test-deepagents-workspace.py --deepagents-version 0.7.15
python scripts/test-workspace-tools.py --framework langgraph
```

The gate verifies the requested exact DeepAgents version, checks that the
package extra admits it and refuses skipped tests. CI runs 0.7.15 on Python 3.14
and 0.7.49 on Python 3.11 with the same pinned LangGraph version. The complete
graph regression uses the actual `create_deep_agent`,
`CompositeBackend`, filesystem tools and LangGraph runtime. A deterministic chat
model issues tool calls and an in-memory transport double implements the HTTP
boundary. It proves:

- Selected originals can be read through `/inputs/` and cannot be overwritten.
- Agent outputs remain writable and can be read by a fresh backend in another
  graph thread with the same owner tuple.
- Graph checkpoints and workspace files have independent lifetimes.
- A file-only backend does not register the `execute` tool.
- Read denials reject the tested path aliases before the remote backend reads content.

The earlier 2026-12-13 local run passed 30 tests with DeepAgents 0.7.49,
LangGraph 1.3.3 and LangChain 1.6.0 on Python 3.12. On 2026-12-14, separate
0.7.15 and 0.7.49 environments each passed 31 backend, library, sandbox and
complete graph tests, including path-alias denial, plus 7 LangGraph/shared-tool
tests, using LangGraph 1.3.3 and Python 3.12.16. Both used ordinary adapter
construction, with no skipped tests.

### Production HTTPS lab

The hosted workspace gate also composes the actual `create_deep_agent` and
`CompositeBackend` with the production Rust executable through verified HTTPS.
Its deterministic model emits real tool calls. Controlled OAuth issuer and S3
fixtures supply identity and storage without external accounts.

| Lab check | Required result |
| --- | --- |
| Selected input | The agent reads every line across multiple SDK pages. An attempted write through `/inputs/` fails, preserving the original bytes. |
| Process replacement | After `SIGKILL`, a restarted service, reconstructed clients, backend, saved input selection and fresh graph thread retrieve the original and accepted output revisions. |
| Stale output | The new graph edits the accepted output. A write from the old graph receives `conflict` and preserves the newer revision and bytes. |
| Owner isolation | A different user and a second agent each write and read their own control file before being denied the owner's output. |
| Reusable original | A separate selection lets the second agent read the same original. The durable manifest still contains one original object. |
| Authority boundary | No `execute` tool is registered. Credentials stay out of graph checkpoints, saved selections and service audit logs. |

Run the SQLite lab with the pinned dependencies and a built hosted executable:

```sh
python -m pip install 'moto[server,s3]==5.2.6' 'deepagents==0.7.49' 'langgraph==1.3.3'
cargo +1.94.0 build -p infimount_hosted --locked
LANGSMITH_TRACING=false LANGCHAIN_TRACING_V2=false \
  python scripts/qualify-hosted-workspace.py \
  --binary target/debug/infimount-hosted --sqlite-only --require-adapter \
  --deepagents-version 0.7.49 --report hosted-workspace-acceptance.json
```

On 2026-12-14, the complete SQLite lab passed all 19 scenario groups separately
with DeepAgents 0.7.15 and 0.7.49, LangGraph 1.3.3 and Python 3.12.16, using the
verified production executable from source revision
`62a9cf7cd20c97d42bab3126333b098c731d0196`. Hosted CI runs the same graph scenario
with 0.7.49 against both SQLite and PostgreSQL. The independent API matrix
retains legacy 0.7.15 coverage.

Each reconstructed graph deliberately uses a fresh `InMemorySaver`. This proves
file persistence independently of chat history. Lab acceptance covers the
Infimount integration without access to a proprietary application. Application
login, live membership enforcement, a provider sandbox launcher, durable chat
checkpoints and live model quality require their own deployment evidence.

## MCP version compatibility

The lockfile resolves **rmcp 3.13.0**, which implements MCP **2026-07-28**
natively and preserves supported legacy clients. Modern clients use
`server/discover` or a direct first request with per-request metadata. They do
not need the old initialize fallback. The previous discovery-rejection shim is
removed. Legacy clients retain their negotiated version and legacy result shape.

The SDK validates modern HTTP routing headers against request bodies before
handler dispatch. Hosted authentication still runs for every request, including
discovery. Principal-sensitive discovery and list results use private, zero-TTL
cache hints. Unsupported versions receive the standard error with supported
versions. Only implemented capabilities are advertised. Support for the core
protocol does not imply every optional extension.

FastMCP is a separate Python framework, not the protocol version. The maintained
3.x and current 4.x lines are qualified independently:

| Actual client and transport | Required protocol | Verified boundary |
| --- | --- | --- |
| MCP Python 2.3.0, legacy stdio | 2025-11-25 | Legacy initialization, exact tool catalog, read, path denial and disabled write |
| MCP Python 2.3.0, automatic stdio | 2026-07-28 | Native discovery plus the same tool/policy checks |
| MCP Python 2.3.0, modern-only stdio | 2026-07-28 | Direct first request with no legacy fallback |
| OpenAI Agents 0.27.0, stdio and authenticated loopback HTTP | 2026-07-28 | Current SDK negotiation, policy checks and FunctionTool schema conversion |
| OpenAI Agents 0.27.0, hosted HTTPS | 2026-07-28 | Verified private CA, JWT/JWKS, scoped reads, foreign-principal denial and create-only publication |
| FastMCP 3.4.15 with MCP Python 1.30.0, stdio and authenticated loopback HTTP | 2025-11-25 | Exact catalog, allowed read, denied path and disabled write |
| FastMCP 4.2.9 with MCP Python 2.3.0, stdio and authenticated loopback HTTP | 2026-07-28 | Native modern negotiation and the same policy checks |
| Both FastMCP versions, hosted HTTPS | Respective legacy or modern revision | Verified TLS, authentication, foreign-principal denial, create-only write and rejected overwrite preserving bytes |

Run the MCP Python/OpenAI gate with built binaries:

```sh
python -m pip install 'mcp==2.3.0' 'openai-agents==0.27.0' 'moto[server,s3]==5.2.6'
python scripts/qualify-mcp-clients.py --binary target/debug/infimount_mcp --hosted-binary target/debug/infimount-hosted --report mcp-clients-acceptance.json
```

The FastMCP runner creates separate disposable environments for the incompatible
MCP SDK majors, checks the actual workspace facade, then tests the binaries:

```sh
bash scripts/qualify-fastmcp-clients.sh --binary target/debug/infimount_mcp --hosted-binary target/debug/infimount-hosted --report-prefix fastmcp-clients-acceptance
```

Reports record exact client versions, negotiated protocol and binary SHA-256.
The two gates cover twelve actual-binary client/transport cases. Rust CI,
hosted data-plane CI and release qualification run the appropriate transports.
Existing Pi/JavaScript legacy client smoke remains part of qualification.
All fixtures use synthetic data, retain certificate verification, disable model
tracing and make no model calls.

FastMCP 3's underlying MCP 1.30 client logs a nonfatal warning when rmcp returns
HTTP 202 after closing a legacy desktop HTTP session. Qualification verifies
that the old session then receives HTTP 404, proving it was retired. The warning
does not occur on the modern or hosted paths and is not suppressed by the gate.

External OAuth consent, real identity-provider accounts, hosted SaaS MCP clients,
paid model calls and the consuming application's complete workflow remain
separate evidence. These checks do not turn deployment choices into a blanket
manual release gate.

## LangGraph and application tools

The optional Python factories share one `WorkspaceTools` implementation over the
existing authenticated `WorkspaceClient`. They expose five workspace operations
and, when explicitly supplied, two read-only selected-input operations. No tool
schema accepts owner identity, agent ID, backend configuration or credentials.
Replacements and deletions require the exact observed revision.

Run the strict graph gate with:

```sh
python -m pip install 'langgraph==1.3.3'
python scripts/test-workspace-tools.py --framework langgraph
```

The strict runner refuses missing/wrong dependencies or skipped tests. The real
hosted workspace qualification additionally runs a deterministic `StateGraph`
and `ToolNode` against the actual service through TLS, with persistent output,
stale-write rejection and current application authorization checks. There is no
paid model, proprietary application source or real sandbox in that fixture.

See [the application integration guide](studio-workspace-integration.md) for the
fixed-scope factories, storage profiles and actual deployment acceptance.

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
