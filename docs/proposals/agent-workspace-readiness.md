# Agent workspace readiness

Reviewed on 2026-12-14 after the scoped workspace implementation in
[PR #277](https://github.com/infimount/infimount/pull/277) and replicated workspaces
and reusable user uploads in [PR #279](https://github.com/infimount/infimount/pull/279).
The latest qualification at the exact candidate commit is authoritative. An
earlier passing run does not supersede a later failing run. This assessment does
not claim that an external application deployment has been tested.

See the [harness compatibility matrix](../agent-harness-compatibility.md) for
client-specific evidence and the [agent storage comparison](agent-storage-landscape.md)
for adjacent projects and demand-driven improvements.

## Supported service profiles

Infimount stores durable editable files for an owner tuple of identity issuer,
tenant, user and agent. Sessions reuse that scope. Immutable user uploads use the
same issuer, tenant and user without an agent ID. A trusted selection exposes
only chosen originals to a particular agent.

| Profile | Metadata and local state | Content | Replica contract |
| --- | --- | --- | --- |
| Embedded workspace | SQLite and durable local Linux stages | Versioned S3 or managed files | One process, Recreate rollout |
| Standalone PostgreSQL workspace | PostgreSQL and durable local Linux stages | Versioned S3 or managed files | One process, Recreate rollout |
| Explicit replicated workspace | PostgreSQL and disposable per-pod scratch | Shared versioned S3 or shared managed files | Multiple processes, cross-replica completion, RollingUpdate |

PostgreSQL alone does not enable replication. The replicated profile requires an
explicit stable deployment ID, deliberate database initialization and shared
content. It supports workspaces and user libraries with proxy delivery. Generic
artifact grants, artifact webhooks and presigned workspace delivery are outside
that profile. Existing standalone deployment semantics remain unchanged.

## Implementation and evidence boundaries

| Requirement | Implemented contract | Qualification boundary |
| --- | --- | --- |
| Files across sessions | Persistent SQL heads and stable owner tuple | Application gateway supplies verified context |
| Separate users and agents | Explicit gateway delegation, dedicated scopes, private revision namespace | Gateway checks current user-to-agent membership |
| Reusable uploaded originals | Immutable file IDs, metadata, pinned revisions, list/read/delete API | Consuming application supplies upload and attachment UI |
| Selected agent inputs | Trusted read-only aliases tied to the user and target agent | Selection metadata is not a sandbox bearer capability |
| Mutable files without lost edits | Immutable revisions and transactional head compare-and-swap | Conflicts require a fresh read |
| Delete and recreate | Revisioned tombstones prevent stale updates | User-library file IDs cannot be reused, directory delete is per-file |
| DeepAgents filesystem | Mutable and selected-input adapters tested independently with actual 0.7.15 and 0.7.49 | Package range `>=0.7.15,<0.8` admits installation, while other versions need their own contract qualification |
| Sandbox working files | Trusted materialize/commit with captured base revisions | Provider execution, output acceptance and graph checkpoints belong to the platform |
| Standalone metadata replacement | Offline SQLite-to-PostgreSQL migration preserves heads and tombstones | Does not convert a standalone deployment into replicated mode |
| Replicated transfers | Two processes, separate scratch, acknowledged PUT survives receiving-process and scratch loss | Actual multi-node infrastructure, database failover and storage outages require deployment testing |
| Managed files and NFS | Confined immutable file provider, core tests through two independently cached NFS 4.2 mounts | Requires an unaffected or patched Linux NFS client. Fixture uses one host, hosted processes use the first mount, no appliance or server-failover certification |
| Storage without application users | Service credentials and scoped SQL metadata | Explicit configured S3 credentials, no automatic workload-role refresh or Keycloak-to-STS exchange |

The repository's process tests cover competing completions and head updates,
delayed writes after abort/expiry, empty uploads, user-library isolation and
refusal to rebuild a missing ledger over existing content. The NFS gate must
pass with ordinary caching enabled. These tests establish particular contracts,
not exhaustive production qualification or a throughput SLA.

The release audit reproduced an upstream failed-mkdir negative-cache defect on
the Ubuntu 24.04 runner's Linux NFS client. The dedicated NFS gate uses the
maintained pre-regression Linux 6.8 profile and retains all race assertions.
See the [client-kernel requirement](../managed-nfs-qualification.md#required-nfs-client-behavior)
before selecting a production NFS client.

See the [operating and integration guide](../hosted-agent-workspaces.md),
[replicated profile](../replicated-agent-workspaces.md),
[user-upload library](../user-upload-library.md) and
[NFS fixture](../managed-nfs-qualification.md). The existing artifact MCP tools
remain create-only. The workspace API supplies the separately authorized mutable
file contract.

## Deployment responsibilities

```mermaid
flowchart TD
    K["Identity provider"] --> G["Trusted application gateway"]
    G --> A["Scoped DeepAgents backend"]
    G --> S["Sandbox materialize and commit"]
    A --> W["Infimount workspace API"]
    S --> W
    W --> D["SQLite or PostgreSQL metadata"]
    W --> O["Versioned S3 or managed files"]
    G --> C["Platform graph checkpoints"]
```

The gateway selects issuer, tenant, user and agent in trusted server code. It
checks current membership when resuming a run or supplying a fresh token. Keep
the broad library/workspace credentials, saved input selection and sandbox base
revisions outside model and sandbox control. `acting_for` is audit data, never
authority. The controlled Keycloak tests qualify gateway service tokens, not
an application's complete login and membership implementation.

The storage sees the service's S3 principal or filesystem UID. It needs no
storage account per application user. Direct broad storage access bypasses
Infimount authorization. Per-user STS is optional when clients must access S3
directly and does not replace file selections, ownership or commit semantics.

Back up metadata and content together and prove restoration for the chosen
deployment. Do not restore only a database while assuming that subsequently
retired content is still present. Keep SQLite and standalone stages on local
Linux storage. Shared managed content has a separate qualified-filesystem
contract. A ReadWriteMany volume declaration alone does not prove it.

## Acceptance before broader claims

A consuming application can qualify its integration through the public API and
SDK without sharing its proprietary source:

1. Authenticate a real user, upload and list an original, restart the session,
   and select that same original for two agents. Verify denied cross-user,
   cross-agent and revoked-access paths through the application.
2. Resume a graph and replace a sandbox while keeping the same owner scope and
   trusted selections. Verify that accepted output commits persist and stale
   edits conflict. Graph state requires the application's persistent checkpointer.
3. For multiple service replicas, route requests across separate nodes, remove
   the accepting pod and scratch after a successful PUT, and complete elsewhere.
   Exercise the chosen database and storage outage/recovery procedures and a
   coordinated backup restore before claiming deployment high availability.
4. Qualify the actual S3 endpoint or NFS appliance, filesystem/mount options,
   credential rotation and representative file sizes. Existing Moto, Silo and
   single-host NFS results do not certify a different provider or topology.

OpenClaw, Hermes and other harnesses need an adapter qualified against their own
file or sandbox interface before native compatibility is advertised. Generic
MCP connectivity does not make the workspace API a mounted POSIX filesystem.

Indexed stores have no default daily publication/history cap. The recorded
[PostgreSQL comparison](../hosted-postgres-state.md#controlled-local-observation)
measures a specific standalone history-scaling workload. It does not establish
replicated throughput, large-file capacity or appliance performance. Measure
those on the actual deployment. Operator resource budgets, explicit quotas and
security expiries remain.
