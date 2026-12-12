# Agent workspace readiness

Reviewed on 2026-12-13 against main
[`f75978a`](https://github.com/infimount/infimount/commit/f75978aea12e7f805705aff2123a8d99afbaa415).
This is a readiness assessment, not acceptance of a new hosted workspace API or
a claim that an external iQ Studio deployment has been qualified.

## Verdict

Infimount can provide **shared artifact storage and sandbox exchange for agent
platforms**. Multiple remote agents and sessions can use one hosted service.
It does not yet provide a mutable distributed workspace or support multiple
hosted service replicas. Removing publication capacity ceilings changes admission
policy. It does not supply either capability.

SQLite and PostgreSQL currently store Infimount transfer and accounting metadata.
They do not implement a LangGraph checkpointer or make local staged files
available on another host. Both indexed backends retain the supported
single-process deployment. See the [SQLite](../hosted-sqlite-state.md) and
[PostgreSQL](../hosted-postgres-state.md) operating contracts.

## What the implementation supports

| Requirement | Current behavior | Readiness |
| --- | --- | --- |
| Read a published file from another agent or later session | S3 persistence, authorized list/stat/read and exact-object download | Supported |
| Publish independent files concurrently | Create-only publication, durable reservations and idempotent completion | Supported through one service process |
| Edit an existing working file | Hosted writes create new objects and reject existing paths | Missing |
| Prevent lost concurrent edits | No mutable path revision or conditional replacement API | Missing |
| Delete or rename working files | No hosted caller-facing delete or rename tool | Missing |
| Use a complete DeepAgents filesystem backend | No qualified `BackendProtocol` adapter | Missing |
| Resume graph execution or conversation | No LangGraph checkpointer implementation | Platform responsibility |
| Execute against persisted files in a sandbox | Transfer primitives exist, but no automatic mount or workspace synchronization | Platform adapter required |
| Authenticate an iQ Studio service through Keycloak | Explicit service profile, verified token identity and controlled provider qualification | Supported integration contract |
| Enforce user workspace membership and sharing | Static service grants, scopes and path policy, with audit-only `acting_for` | iQ Studio responsibility |
| Survive loss of a service host through another active replica | Local staging ownership and single-process locking remain | Missing |

The [hosted tool implementation](../../crates/hosted/src/mcp.rs) exposes list,
stat, read, create-only write and four transfer methods. Its
[storage implementation](../../crates/hosted/src/storage.rs) preserves create-only
publication. Internal retention deletion does not provide a mutable workspace
delete API. The [SQLite schema](../../crates/hosted/src/state/sqlite_schema.sql)
contains transfers, objects, receipts, cursors, events and accounting, rather
than mutable workspace paths or graph checkpoints.

The [embedded Python API](../python-bindings.md) has a delete operation, but no
edit, overwrite, append, glob or grep API. It is not a drop-in DeepAgents backend
or an independent authentication boundary for untrusted Python code.

## First iQ Studio integration

The intended platform has distinct stores for editable files, execution state
and published artifacts:

```mermaid
flowchart TD
    K["Keycloak"] --> G["iQ Studio gateway"]
    A["Agents and sessions"] --> G
    S["Sandboxes"] <--> G
    G --> W["Mutable workspace store"]
    G --> C["LangGraph checkpoints"]
    G --> I["Infimount artifact service"]
    I --> M["SQLite or PostgreSQL metadata"]
    I --> O["S3 artifact bytes"]
```

The workspace store, checkpointer and platform adapters still require integration
and end-to-end qualification. This diagram describes their responsibilities.

Keep the current responsibility boundary explicit:

| Component | Responsibility |
| --- | --- |
| Keycloak | Human identity and the configured iQ Studio service's access tokens |
| iQ Studio gateway | Current tenant/workspace membership, sharing, canonical paths and audit attribution |
| Runtime workspace backend | Durable editable files shared across authorized sessions and agents |
| LangGraph checkpointer | Thread execution state, conversation continuity and recovery |
| Sandbox adapter | Selected input materialization, isolated execution and output collection |
| Infimount | Governed immutable publication, artifact reads and verified transfers |

Use a stable workspace identity across runs. For example, iQ Studio can resolve
verified opaque IDs into `tenants/<tenant>/workspaces/<workspace>/`, with run IDs
used for history or published outputs. Neither a model-proposed path nor an
`acting_for` value determines membership. iQ Studio must authorize each request
before choosing the permitted root.

The [authorization code](../../crates/hosted/src/storage.rs) intersects verified
principal identity, scopes, configured grants and storage policy. As documented
in [trusted platform attribution](../hosted-artifact-service.md#trusted-platform-attribution),
`acting_for` is an audit assertion. It does not narrow a broad service account's
authority. Keep that service token outside untrusted sandboxes. Use the trusted
platform proxy or supported narrowly bound transfer capabilities for file handoff.

Use a persistent runtime store for editable cross-session files and a persistent
checkpointer for graph state. Infimount's internal PostgreSQL tables do not
substitute for either integration. LangGraph distinguishes
[thread checkpoints from cross-thread stores](https://docs.langchain.com/oss/python/langgraph/persistence).
DeepAgents likewise distinguishes its thread-scoped backend from a
[durable namespaced store](https://docs.langchain.com/oss/python/deepagents/backends).

No iQ Studio deployment configuration or end-to-end iQ Studio fixture is present
in this repository. The controlled Keycloak tests establish provider behavior,
not the correctness of an external platform's membership checks.

## Required gates for a mutable distributed workspace

1. **Mutable files with revision conflicts.** Define a separate working-file
   contract. A suitable design is immutable content versions plus a transactional
   `(workspace, path)` current-revision mapping. Conditional replacement and
   deletion must reject a stale expected revision. Specify edit ambiguity and
   deletion behavior while preserving published artifacts' create-only contract.
2. **Qualified runtime integration.** Implement and test the advertised
   DeepAgents backend methods, path mapping, text/binary results, pagination,
   typed errors and synchronous/asynchronous entry points. Integrate iQ Studio
   membership checks and persistent graph checkpoints.
3. **Sandbox synchronization.** Materialize a selected workspace revision in the
   sandbox and commit changes against their base revisions. Define what survives
   sandbox loss and how conflicting changes are reported. File APIs alone do not
   create the execution environment described by
   [DeepAgents sandbox backends](https://docs.langchain.com/oss/python/deepagents/sandboxes).
4. **Cross-host service recovery.** Make staged bytes portable and coordinate
   commit ownership, cleanup and recovery with durable claims and stale-writer
   fencing. Qualify this before enabling multiple hosted replicas. PostgreSQL is
   a building block, not evidence that this coordination already exists.

The first three gates establish a useful shared mutable workspace through one
service process. The fourth is additionally required for multiple service
replicas and host failover. A distributed set of agent workers does not itself
require multiple Infimount replicas.

### Acceptance scenarios

| Scenario | Required outcome |
| --- | --- |
| Session A edits, application restarts, session B continues | Same authorized workspace and committed file contents are restored |
| Two agents edit the same base revision | One accepted update and one explicit conflict, without a lost update |
| Sandbox produces files and is destroyed | A later sandbox reconstructs the committed workspace |
| Another tenant accesses a path, or a member is revoked | Cross-tenant access is denied and the revoked member's next platform request fails |
| Service dies during commit | Recovery exposes a complete prior or new revision with consistent accounting |
| Different hosts race completion and recovery | One accepted commit, no stale overwrite, duplicate redemption or premature reclamation |

### DeepAgents version qualification

Pin the version used by iQ Studio and verify its actual backend protocol before
advertising compatibility. The older
[workspace proposal](agent-platform-shared-workspace-requirements.md#r4-p0-a-mutable-working-area-somewhere-in-the-architecture)
records overwrite semantics from its pinned package inspection. The current
[backend documentation](https://docs.langchain.com/oss/python/deepagents/backends)
describes create-only `write` and mutable `edit`. This discrepancy must be resolved
against the selected dependency. The missing edit, adapter and workspace
integration remain material under either contract.

This assessment adds no throughput promise. Resource capacity must be measured
for the deployed provider, database, file sizes and workload. The existing
[workspace requirements proposal](agent-platform-shared-workspace-requirements.md)
remains a broader decision input, not a claim that these gates are implemented.
