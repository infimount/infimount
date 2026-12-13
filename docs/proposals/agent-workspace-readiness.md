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
| Files across sessions | Stable owner tuple and persistent SQL heads | Application gateway supplies verified context |
| Separate users and agents | Explicit gateway delegation, dedicated scopes, private revision namespace | Gateway checks user-to-agent membership |
| Mutable files without lost edits | Immutable S3 revisions and transactional head CAS | Conflicts require a fresh read |
| Delete and recreate | Revisioned tombstones | Directory delete is per-file |
| DeepAgents filesystem | Adapter pinned to actual 0.7.49 protocol | Match the version used by the application |
| Sandbox working files | Trusted materialize/commit with captured base revisions | Platform selects inputs and accepts outputs |
| Restart and metadata replacement | Durable transfer recovery, SQLite-to-PostgreSQL migration includes heads | Same local-stage single-process contract |
| Conversation and graph recovery | Platform LangGraph checkpointer | Separate from file persistence |
| Storage without application users | Service credentials, scoped SQL metadata and private revision keys | Hosted workspaces currently require versioned S3 |
| Multiple storage-service replicas | Deployment guard stays enabled | Cross-host ownership and recovery qualification missing |

See [the operating and integration guide](../hosted-agent-workspaces.md) and
[ADR 0016](../adr/0016-scoped-agent-workspaces.md) for the accepted contract.
The existing artifact MCP tools remain create-only. The workspace API supplies
the separately authorized mutable file contract.

## Deployment responsibilities

```mermaid
flowchart TD
    K["Identity provider, including Keycloak"] --> G["Application gateway: identity and agent permission"]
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

Keycloak is the qualified provider profile used by the example. The service also
supports its documented RFC 9068 RS256 access-token contract. It authenticates
the gateway, which supplies trusted user context. It does not automatically map
an ordinary user token to a folder. Backing storage needs only the service's
credentials, without per-user accounts or buckets. Direct broad storage access
would bypass Infimount's authorization.

Versioned S3 is the current workspace content provider. Core OpenDAL filesystem
support does not qualify NFS or other mounted content stores for this profile.
A file provider still needs immutable publication, confined revision reads and
durable recovery/cleanup. That future content role is separate from the current
local-filesystem requirement for SQLite, state files and transfer stages.

SQLite packages a local deployment. PostgreSQL replaces metadata storage, but
current transfer stages and locks remain local. Neither selecting PostgreSQL nor
removing admission caps establishes storage-service failover. Multiple remote
agent workers can use one hosted process without claiming that process is highly
available.

## External application acceptance

An application such as iQ Studio can establish this through its deployed API and
SDK integration. Access to its proprietary source is not required:

1. Derive scope from the verified user identity and authoritative agent
   membership. Verify denied cross-user and cross-agent operations and revoked
   access through the application, with credentials outside model and sandbox
   control.
2. Exercise session restart, scheduled owner resolution and sandbox replacement
   with stable workspace scope, the platform's persistent LangGraph checkpointer
   and sandbox provider. Verify accepted output commits and stale-write conflicts.

The repository's controlled provider tests and workspace process qualification
are evidence for the implemented service contract. They do not establish a
particular application's login, membership or sandbox behavior. OpenClaw, Hermes
and other harnesses need a qualified adapter for their own file/sandbox interface
before compatibility is advertised.

Before multiple Infimount replicas, make service ownership and recovery portable
and test competing commits, host loss and cleanup with independent volumes. This
service implementation boundary is independent of external application access.

No throughput promise is inferred from table sizes or configuration. Indexed
stores have no default daily publication/history cap. Operator resource budgets,
explicit quotas and security expiries remain. Measure capacity with the actual
provider, database, file sizes and workload.
