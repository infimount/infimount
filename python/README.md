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

The optional `deepagents` extra pins the qualified DeepAgents version. Its
backends expose file tools, including a read-only selected-input view. They do
not provide shell execution or replace the LangGraph checkpointer. A composite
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
