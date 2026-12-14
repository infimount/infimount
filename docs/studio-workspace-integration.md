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

### Executable workspace API probe

Run `scripts/probe-workspace-deployment.py` from a trusted integration process
with the installed, qualified `infimount` Python package. It targets an existing
HTTPS deployment through the public `/workspace` and `/uploads` protocol. It
uses the same SDK scenario exercised by the repository's real hosted-process
qualification, with no emulator or framework dependency in the operator CLI.

Supply three explicit scopes in a trusted JSON file. For example, an integration
tenant can use this structure, with its actual issuer and authorized test identities:

```json
{
  "owner": {
    "user_issuer": "https://identity.internal/realms/agent-platform",
    "tenant": "integration-tenant",
    "user_subject": "integration-user-a",
    "agent_id": "integration-agent-a"
  },
  "foreign_user": {
    "user_issuer": "https://identity.internal/realms/agent-platform",
    "tenant": "integration-tenant",
    "user_subject": "integration-user-b",
    "agent_id": "integration-agent-a"
  },
  "second_agent": {
    "user_issuer": "https://identity.internal/realms/agent-platform",
    "tenant": "integration-tenant",
    "user_subject": "integration-user-a",
    "agent_id": "integration-agent-b"
  }
}
```

The foreign-user control changes only the subject. The second-agent control
changes only the agent ID. Both share the owner's trusted issuer and tenant.
The gateway credential must have workspace and library read/write permission
for these test owners. Keep scope configuration outside model-editable files.

With the deployment URL, trusted scope file, token file and CA bundle selected
by the operator:

```bash
python scripts/probe-workspace-deployment.py \
  --base-url "$WORKSPACE_BASE_URL" \
  --scope-file "$WORKSPACE_PROBE_SCOPES" \
  --token-file "$WORKSPACE_TOKEN_FILE" \
  --ca-bundle "$WORKSPACE_CA_BUNDLE" \
  --report workspace-deployment-probe.json
```

Omit `--ca-bundle` to use the platform's standard trust store. TLS certificate
and hostname verification remain required. The token file is read for each
request, so a trusted credential process can rotate it during a run. Use
`--foreign-user-token-file` and `--second-agent-token-file` when the controls
need separate credentials. The callable `run_probe` accepts credential
callbacks for trusted application orchestration.

The SDK requests read pages of 64 KiB by default. Set `--read-chunk-bytes` to a
positive page size within the deployment's configured `limits.inline_bytes`
budget when necessary. This controls each request, not total file size. The
probe checks the shared input tool's first-page encoding, revision and cursor,
then uses the SDK's existing pinned-page reader to verify the complete original.
A rejected page request preserves the service's stable error code, including
`limit_exceeded`, in the report.

| Check | Evidence produced |
| --- | --- |
| Uploaded original and selected input | Original bytes round-trip. The selected SDK view rejects writes, deletes and an unselected alias. |
| Workspace output and reconnect | Shared file tools write an output. Fresh SDK clients and a restored trusted input selection retrieve the accepted revisions. |
| Stale revision | A replacement succeeds at the observed revision. A stale write receives `conflict` and leaves the newer bytes intact. |
| Foreign user and second agent | Each scope first writes and reads its own control. The owner's output then returns absent metadata and `not_found`. |
| User-library isolation | The foreign user uploads and reads its own original before the owner's original returns `not_found`. |
| Explicit sharing | A separate selection lets the second agent read the same original. The first agent's saved binding cannot be reused as that second agent. |
| Cleanup | Every acknowledged probe resource is deleted at its exact latest probe-created revision and checked again. A concurrent change causes cleanup to fail without deleting the newer revision. |

The probe generates unique paths under `/__infimount_probe__/<run UUID>/` and
fresh user-library IDs. It never enumerates or deletes existing user content.
The report records reconciliation operation IDs before mutations and contains
scope hashes, resource IDs and revision evidence. It contains no bearer tokens
or raw server error bodies. The report path must be new and is created with
private permissions. Keep it with the trusted scope configuration for recovery.
Exit `0` requires all checks and cleanup to pass. Operational failures exit `1`,
and invalid startup configuration exits `2`. An ambiguous mutation or cleanup
conflict leaves a failed report with the exact IDs to reconcile. Deletions use
the service's normal tombstone and retention policy.

This is namespace isolation under explicitly delegated gateway authority. A
gateway token may legitimately assert multiple user subjects within its allowed
tenant. The probe does not establish that the gateway authenticated those users
or checked agent membership. Reconstructing clients proves reconnect behavior.
It does not restart a service, replace a pod, or replace a sandbox. A proprietary
application endpoint needs its own acceptance path unless it exposes the same
public workspace/upload protocol.

### Lab integration acceptance

The repository lab is the acceptance target for the Infimount integration. It
runs actual LangGraph `StateGraph`/`ToolNode` and DeepAgents `create_deep_agent`
graphs against the production hosted executable over verified HTTPS. A scripted
model supplies deterministic DeepAgents tool calls without a model API.

The graph scenarios preserve files across service `SIGKILL`, reconstruct clients,
backends and selected inputs in fresh graph threads, reject stale output writes,
and check user and agent isolation with independent write/read controls. Two
agents reuse one read-only original without duplicating its durable object.
Fresh in-memory graph checkpointers keep this evidence specific to file
persistence. The same hosted gate separately exercises interrupted uploads,
operation replay, trusted sandbox file handoff and the deployment probe.

See [the lab command and evidence](agent-harness-compatibility.md#production-https-lab)
for exact versions, backend coverage and reproducible qualification. This lab
does not depend on access to a proprietary application's deployment.

### Application and deployment acceptance

Repository tests qualify tools, protocols and the real hosted process. The API
probe adds evidence against the selected deployed endpoint. Before claiming
integration with a particular application's deployment, demonstrate this
sequence through that application's UI and APIs:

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
