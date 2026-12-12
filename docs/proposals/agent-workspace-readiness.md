# Agent workspace readiness

Reviewed on 2026-12-13 for the scoped workspace implementation in
[PR #277](https://github.com/infimount/infimount/pull/277).
Qualification evidence is recorded on the PR. This assessment does not claim an
external iQ Studio deployment has been tested.

## Verdict

With the opt-in workspace profile, Infimount provides durable editable files
scoped by identity issuer, tenant, user and agent. Sessions reuse the same scope.
Distributed agents and sandboxes can share the service over HTTPS. The supported
storage-service deployment is still one process with local Linux staging.

| Requirement | Implementation | Remaining boundary |
| --- | --- | --- |
| Files across sessions | Stable owner tuple and persistent SQL heads | iQ Studio must supply verified context |
| Separate users and agents | Explicit gateway delegation, dedicated scopes, private revision namespace | Gateway checks user-to-agent membership |
| Mutable files without lost edits | Immutable S3 revisions and transactional head CAS | Conflicts require a fresh read |
| Delete and recreate | Revisioned tombstones | Directory delete is per-file |
| DeepAgents filesystem | Adapter pinned to actual 0.7.49 protocol | Match the version used by iQ Studio |
| Sandbox working files | Trusted materialize/commit with captured base revisions | Platform selects inputs and accepts outputs |
| Restart and metadata replacement | Durable transfer recovery, SQLite-to-PostgreSQL migration includes heads | Same local-stage single-process contract |
| Conversation and graph recovery | Platform LangGraph checkpointer | Separate from file persistence |
| Multiple storage-service replicas | Deployment guard stays enabled | Cross-host ownership and recovery qualification missing |

See [the operating and integration guide](../hosted-agent-workspaces.md) and
[ADR 0016](../adr/0016-scoped-agent-workspaces.md) for the accepted contract.
The existing artifact MCP tools remain create-only. The workspace API supplies
the separately authorized mutable file contract.

## Deployment responsibilities

```mermaid
flowchart TD
    K["Keycloak"] --> G["iQ Studio: identity and agent permission"]
    G --> A["DeepAgents scoped backend"]
    G --> S["Sandbox materialize and commit"]
    A --> W["Infimount workspace API"]
    S --> W
    W --> D["SQLite or PostgreSQL heads"]
    W --> O["Versioned S3 content"]
    G --> C["LangGraph checkpoints"]
```

The issuer, tenant, user subject and agent ID are selected in trusted server code.
A session or run never changes the persistent owner key. The gateway's token and
the sandbox base-revision manifest stay outside model and sandbox control.
`acting_for` is audit data and never grants authority.

SQLite packages a local deployment. PostgreSQL replaces metadata storage, but
current transfer stages and locks remain local. Neither selecting PostgreSQL nor
removing admission caps establishes storage-service failover. Multiple remote
agent workers can use one hosted process without claiming that process is highly
available.

## Gates before an iQ Studio production claim

1. Wire the adapter into the actual login and agent-launch path. Derive scope
   from verified Keycloak identity and authoritative membership, recheck revoked
   access, and keep credentials out of the model and sandbox.
2. Exercise a real session restart and sandbox replacement with the platform's
   persistent LangGraph checkpointer and sandbox provider.
3. Before multiple Infimount replicas, make ownership/recovery portable and test
   competing commits, host loss and cleanup with independent volumes.

The repository's controlled provider tests and workspace process qualification
are evidence for the implemented service contract. The connected repository set
contains no iQ Studio source, so it does not establish those external integration
gates. OpenClaw, Hermes and other harnesses need a qualified adapter for their own
file/sandbox interface before compatibility is advertised.

No throughput promise is inferred from table sizes or configuration. Indexed
stores have no default daily publication/history cap. Operator resource budgets,
explicit quotas and security expiries remain. Measure capacity with the actual
provider, database, file sizes and workload.
