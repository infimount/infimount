# LangGraph workspace integration for agent platforms

This guide describes a dependable file layer for an agent platform using
LangGraph. The consuming application binds the user and agent. Infimount persists
their files over the configured storage. The same scoped operations work as
ordinary LangGraph tools or through an optional FastMCP facade.

This guide covers the Infimount integration contract. It does not claim that
proprietary application source or its deployed login flow has been modified.
The scope is accepted in
[ADR 0017](adr/0017-current-mcp-and-studio-workspace-tools.md).

## Responsibility map

```mermaid
flowchart TD
    U["Application: user login and selected agent"] --> A["Authorize and bind workspace"]
    A --> L["LangGraph tools"]
    A --> M["Scoped MCP tools"]
    L --> W["Infimount workspace service"]
    M --> W
    W --> Q["SQL: owners, revisions and receipts"]
    W --> C["Managed content through OpenDAL"]
    C --> S["Versioned S3"]
    C --> F["Qualified mounted filesystem"]
```

| Owner | Responsibilities |
| --- | --- |
| Application | Login, current user-to-agent permission, selecting original uploads, graph execution, LangGraph checkpoints, sandbox lifecycle and output acceptance |
| Infimount | Scoped logical files, immutable original uploads, revision preconditions, transfer verification, persistence, retention and storage access |
| Storage deployment | Service credentials, durable provider operations, its own availability and backup guarantees |

The stable workspace key is `(user_issuer, tenant, user_subject, agent_id)`.
Thread IDs, run IDs and worker pod IDs do not change that key. New sessions see
the same accepted files. A different user or agent gets a separate workspace.
Original uploads belong to the user and can be explicitly selected for multiple
agents without copying or granting the whole library.

Backing storage does not need accounts for every application user. Service
credentials reach a dedicated private namespace, while Infimount and the application
enforce logical ownership. The workspace is managed content. It does not adopt
an arbitrary existing bucket or NFS directory tree in place. Existing documents
enter through explicit uploads or selections.

## Installation and dependency scope

Use a wheel or source build containing this feature. The current source version
is an unpublished release candidate. An extra declaration does not establish
PyPI publication.

| Extra | Adapter dependency | Purpose |
| --- | --- | --- |
| `langgraph` | LangGraph 1.3.3 | Standard tools for a real `ToolNode` |
| `mcp` | FastMCP 4.2.9 | Optional scoped MCP server factory |
| `deepagents` | `deepagents>=0.7.15,<0.8` | Existing complete file-backend protocol |

DeepAgents 0.7.15 and 0.7.49 are qualified independently. Applications can retain
their exact pin within the dependency range. That range does not establish
qualification of every intervening or future 0.7 release.

These integrations require Python 3.11 or later. The base package retains
CPython 3.10 support and has no new mandatory Python runtime dependency.
Install only the extra used by the application. Direct LangGraph calls do not
need FastMCP. FastMCP 3.4.15 is also qualified separately, with its own MCP SDK
major, for applications retaining the maintained 3.x line.

The Rust service uses the official rmcp SDK. It does not need a Python FastMCP
installation to serve current MCP clients. See
[the protocol matrix](agent-harness-compatibility.md#mcp-version-compatibility).

## Bind the trusted scope once

The following function accepts already authenticated application context and
returns a graph that executes scoped file tools. The credential supplier must
check current access before returning the service token on every request.

```python
from collections.abc import Callable
import ssl

from langgraph.graph import END, START, MessagesState, StateGraph
from langgraph.prebuilt import ToolNode

from infimount.langgraph import create_workspace_tools
from infimount.library import SelectedInputClient
from infimount.workspace import WorkspaceClient, WorkspaceScope


def build_workspace_graph(
    service_url: str,
    authorized_scope: WorkspaceScope,
    token_provider: Callable[[], str],
    *,
    inputs: SelectedInputClient | None = None,
    ssl_context: ssl.SSLContext | None = None,
):
    client = WorkspaceClient(
        service_url,
        authorized_scope,
        token_provider,
        ssl_context=ssl_context,
    )
    tools = create_workspace_tools(client, inputs=inputs)
    graph = StateGraph(MessagesState)
    graph.add_node("files", ToolNode(tools))
    graph.add_edge(START, "files")
    graph.add_edge("files", END)
    return graph.compile()
```

An existing agent graph can use the returned tool list in its own `ToolNode`
and model binding. Both synchronous and asynchronous tool calls use the same
operations. Async wrappers move blocking HTTPS work off the event loop.
The application supplies its existing graph checkpointer. Keep clients, service
tokens and tool bindings out of checkpoint state. Persist authorized selection
references, revisions and ordinary graph messages as appropriate.

The application constructs a fresh binding for an authorized invocation. Never
accept a `WorkspaceScope` from model-generated arguments or deserialize a client
from a checkpoint. A saved selection is trusted application metadata and must
be checked against current user-agent permission when reused.
Both the workspace client's and selected-input library client's credential
suppliers must recheck that permission. Revoking only one supplier would leave
the other operation path usable.

## Small shared tool contract

| Tool | Arguments and result |
| --- | --- |
| `workspace_stat` | Path to metadata, including a current revision or deletion tombstone |
| `workspace_list` | Prefix and optional `after` to one page plus `next_after` |
| `workspace_read` | Path and byte offset to one page plus `next_offset`, with a pinned revision required after the first page |
| `workspace_write` | Path, UTF-8 or base64 content, required nullable `expected_revision`, optional retry ID and content type |
| `workspace_delete` | Path and required `expected_revision`, optional retry ID, returning a tombstone |
| `input_list` | One page of explicitly selected original aliases, available only with a supplied selection |
| `input_read` | One page of a selected immutable original, pinned to its saved revision |

Every result has an `ok` flag. Failure has a stable `error` code and sanitized
message. An ambiguous mutation can also return its `operation_id`. These errors
are structured tool data on both adapters, so a caller must inspect `ok`.

No owner, agent ID, storage name, endpoint or credential is a tool argument.
There is no shell tool, library-wide enumeration or operation that edits an
original input. A workspace file with the same visible name as an input is a
separate output and does not replace that original.

### Revisions and retries

1. Read or stat a path to obtain its revision.
2. Supply that revision when replacing or deleting it. Supply `null` only for a
   path that has never existed. Recreating a deleted path uses its tombstone.
3. On `conflict`, read current state and make a new application decision. There
   is no automatic retry that overwrites another writer.
4. After an ambiguous transport failure, retry the identical operation with the
   same operation ID. A new operation ID represents a new attempt.

Mutation receipts have the service's existing retention period. Read current
state to reconcile after that period. Accepted writes are durable file state.
Unsaved sandbox files remain dependent on the sandbox's lifetime.

### Paged bytes

Listing and reading return one page using the client's configured `page_size`
and `read_chunk_bytes`. Continue until the corresponding cursor is null.
The first read returns the revision to supply on subsequent pages. A changed
head causes a conflict, avoiding mixed versions.

Read content declares `encoding` as `utf-8` or `base64`. Byte pages can split
a UTF-8 character, so a page may use base64 even for a text file. Reassemble
decoded bytes before interpreting the complete text. The metadata hash describes
the whole file. It is not independent verification of a partial page.

## Optional MCP facade

`infimount.mcp.create_workspace_server(client, inputs=..., auth=...)` returns a
FastMCP instance with the same tools. It starts no listener. The factory is
useful when an application or harness consumes MCP instead of Python tools.

The object is bound to one authorized user-agent scope. In-process use or a
dedicated trusted run can use that binding directly. To expose it over HTTP,
the application must authenticate the connecting caller and ensure the caller is
authorized for that exact scope. Passing a FastMCP auth provider authenticates
the caller, but does not itself map arbitrary users to the correct workspace.
Do not mount one owner's facade globally for unrelated users.

The underlying `WorkspaceClient` still authenticates every storage request with
the gateway credential. That service credential does not authenticate the client
connecting to the application. These are separate boundaries.

The hosted service's existing `/mcp` endpoint retains its immutable artifact
catalog. The mutable workspace API is `/workspace`. The optional Python facade
adapts that API without changing artifact publication semantics.

## Storage choice for the first application deployment

| Profile | Fit and evidence |
| --- | --- |
| SQLite plus versioned S3 or managed files | One hosted service process, local private state and staging |
| Explicit replicated PostgreSQL plus versioned S3 | Multiple service replicas, shared durable content and separate disposable scratch |
| Explicit replicated PostgreSQL plus managed NFS content | Same contract, qualified against the documented cached Linux NFS profile |
| Mounted CephFS | Candidate for the managed-file contract, requiring its actual capability, crash and failover qualification |

See [replicated workspaces](replicated-agent-workspaces.md) for initialization,
content ownership and recovery. SQLite and standalone state/staging do not move
onto NFS. The managed-file contract requires confined traversal, atomic install,
exact revision handling and durable synchronization. A storage product name or
successful mount does not prove those guarantees.

## Deployment acceptance

Repository tests qualify tools, protocols and the real hosted process. One
actual application deployment must demonstrate this sequence through its UI and APIs:

1. A user logs in, uploads an original and finds it again in a new session.
2. The user selects the original for two authorized agents. Each receives only
   its selected inputs and its own workspace.
3. A LangGraph run reads an input and writes an output. Another run can retrieve
   the accepted bytes with the same scope.
4. Two writers race on one revision. Only one update wins and the other receives
   a conflict. A foreign user or agent cannot read that output.
5. A membership change blocks the next storage operation through the application's
   credential callback.
6. The application materializes selected files into its sandbox, accepts selected outputs,
   replaces the sandbox and retrieves the committed output.
7. The selected service and storage profile pass restart, credential rotation,
   interrupted transfer and coordinated database/content restore checks.

This sequence is application acceptance, not a requirement to implement every
sandbox provider or a new orchestration system.

## What to borrow and what to defer

These are design lessons from documented upstream contracts, not claims that
those projects have been independently qualified here.

| Reference | Apply now | Defer until a workload needs it |
| --- | --- | --- |
| [AgentFS](https://docs.turso.tech/agentfs/introduction) | Small inspectable file operations and explicit revisions | Portable whole-run filesystem export |
| [Nexus](https://github.com/nexi-lab/nexus) | Concrete framework integration and a stable file interface | Federation, coordination, messaging and semantic search |
| [DeepAgents](https://docs.langchain.com/oss/python/deepagents/backends) | Reuse the harness's tool/backend contracts and keep checkpoints separate | A replacement agent runtime |
| [OpenDAL YinYang](https://github.com/apache/opendal-yinyang) | Evaluate its upstream contracts before a future mount project | Adoption while the filesystem foundation remains experimental |

The decision criterion is a complete, reliable application workflow. More interfaces,
continuous synchronization, POSIX mounting, atomic multi-file commits and
additional providers follow demonstrated gaps in that workflow.
