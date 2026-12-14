# Infimount Python integrations

The `infimount` package provides two integration surfaces:

| Surface | Purpose | Runtime |
| --- | --- | --- |
| Native storage client | Explicitly configured access to local and S3-compatible storage through shared Rust policy and OpenDAL | In the embedding Python process, without a desktop session or hosted service |
| Hosted workspace and library clients | Persistent user uploads, selected inputs and editable agent files with revision checks | Authenticated `infimount-hosted` service |

## Native storage client

Configuration is trusted application input. This in-process library is not a
sandbox for hostile Python code. Use the authenticated hosted service or an
independent sandbox for untrusted agent execution.

The API supports byte reads, conditional create-only writes, paginated listings,
metadata, file-only deletion and explicitly authorized native download links.
Policy rules requiring confirmation fail closed. No method can issue its own
human approval, obtain a raw operator, overwrite files or recursively delete.

See [the Python integration guide](https://github.com/infimount/infimount/blob/main/docs/python-bindings.md)
for configuration, limits, audit collection and platform qualification.

## Hosted files and DeepAgents

`infimount.workspace` provides the remote workspace client. `infimount.library`
provides immutable user-owned originals and explicit, revision-pinned selections
for an agent. Keep gateway credentials and saved selections in trusted
application state. The application authenticates users and checks agent access.

The optional `langgraph` extra pins LangGraph 1.3.3. Use
`infimount.langgraph.create_workspace_tools(client, inputs=...)` to obtain
synchronous and asynchronous tools for a `ToolNode`. The optional `mcp` extra
pins FastMCP 4.2.9. Use
`infimount.mcp.create_workspace_server(client, inputs=..., auth=...)` to create
a scoped server object. FastMCP 3.4.15 is qualified separately in its own
environment. Both factories share the same five workspace operations and
optional two read-only input operations, with explicit revision preconditions.

Neither factory accepts model-selected owner identities or starts a network
listener. Authenticate and bind each invocation in trusted application code.
Both the workspace and selected-input library credential suppliers must recheck
current user-agent permission. The tool response's `ok` field distinguishes
success from structured errors, including stale-revision conflicts. List and
read operations return one configured-size page with explicit continuation.
These optional integrations require Python 3.11+, while the base package keeps
its CPython 3.10 contract without new mandatory dependencies.

The optional `deepagents` extra accepts `deepagents>=0.7.15,<0.8`. Exact 0.7.15
is retained as legacy interoperability evidence. **Use the tested 0.7.49 for new
production installs.** The range does not establish qualification of every
intervening or future 0.7 release.

[GHSA-47w2-rfrr-wvq8](https://github.com/langchain-ai/deepagents/security/advisories/GHSA-47w2-rfrr-wvq8)
affects configured permissions with `FilesystemBackend` in `>=0.5.2,<0.7.25`,
fixed in 0.7.25.
Remote logical-workspace tests do not certify `FilesystemBackend`, other
`CompositeBackend` routes or external sandboxes. See the
[qualification scope](https://github.com/infimount/infimount/blob/main/docs/agent-harness-compatibility.md#deepagents-evidence).

The backends expose file tools, including a read-only selected-input view. They
do not provide shell execution or replace the LangGraph checkpointer. A composite
backend can route selected inputs, mutable workspace files and thread-local
state separately.

`infimount.sandbox` materializes selected files and commits explicitly selected
outputs through revision checks. A sandbox must implement its file-transfer
protocol directly or through a provider wrapper. This is explicit synchronization,
not a live mounted filesystem or a whole-workspace transaction.

- [User upload and selected-input examples](https://github.com/infimount/infimount/blob/main/docs/user-upload-library.md)
- [Hosted workspace configuration and Python usage](https://github.com/infimount/infimount/blob/main/docs/hosted-agent-workspaces.md)
- [Harness compatibility and qualification scope](https://github.com/infimount/infimount/blob/main/docs/agent-harness-compatibility.md)
- [Replicated deployment and shared content requirements](https://github.com/infimount/infimount/blob/main/docs/replicated-agent-workspaces.md)
- [LangGraph integration for agent platforms](https://github.com/infimount/infimount/blob/main/docs/studio-workspace-integration.md)
