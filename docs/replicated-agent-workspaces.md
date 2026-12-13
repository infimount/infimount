# Replicated agent workspaces and managed file content

Infimount separates identity, file metadata and file bytes. A storage provider
does not need an application-user concept. The trusted application gateway
authenticates its user, checks access to the selected agent and supplies a fixed
owner scope. Infimount authenticates the gateway, checks its explicit delegation
and resolves only that scope's logical files. PostgreSQL or SQLite holds those
mappings. OpenDAL accesses immutable revision content with service credentials.

## Choose the deployment profile

| Profile | Metadata | Content | Service replicas |
| --- | --- | --- | --- |
| Embedded workspace | SQLite on a private local Linux volume | Versioned S3 or managed files | One, with Recreate rollout |
| Standalone PostgreSQL workspace | PostgreSQL plus private durable local stages | Versioned S3 or managed files | One, with Recreate rollout |
| Replicated workspace | PostgreSQL with explicit `replication` configuration | Shared versioned S3 or shared managed files | Multiple, with ordinary Kubernetes Service routing |

Selecting PostgreSQL in an existing standalone configuration does not change
its transfer protocol. SQLite does not support independent replicas sharing a
database file. Kubernetes routes requests and starts pods. It does not implement
file publication, compare-and-swap updates or recovery of acknowledged uploads.

The replicated profile implements those operations and is intentionally scoped
to workspaces and user libraries. It requires proxy delivery, no generic
artifact grants and disabled artifact webhooks. Existing artifact and presigned
features continue to use their standalone profile.

## Initialization and storage requirements

Start with `deploy/hosted/example-workspace-replicated-s3.json` or
`deploy/hosted/example-workspace-replicated-file.json`. Set the actual issuer,
gateway identity, allowed owner tenants, service origin, PostgreSQL secret and
storage endpoint or mount. Generate one deployment UUID and keep it stable for
every replica and restart. The UUID binds this configuration to its ledger.

Every pod has its own private local `state.root` runtime directory. It contains
no authoritative acknowledged workspace bytes. Do not share this scratch
directory or copy a standalone state directory into it. All replicas use the
same PostgreSQL database and the same content namespace.

Initialize a new deployment explicitly before serving it:

```sh
infimount-hosted init-state --config /run/infimount/hosted.json
infimount-hosted serve --config /run/infimount/hosted.json
```

Run initialization once as an operator action with the same configuration,
credentials and mounted content that serving pods use. Repeating it against the
same initialized deployment is idempotent. Do not automatically initialize the
database in every pod's startup path. Serving refuses a missing or uninitialized
ledger. Explicit initialization also refuses a populated content prefix, so a
lost database cannot silently reset ownership or quota for existing bytes.

Back up metadata and content together. An existing standalone deployment is not
silently converted by adding `replication`. Keep it running separately until its
files have been migrated through a deliberate, validated procedure. The existing
offline SQLite-to-standalone-PostgreSQL migration remains supported.

For S3, enable bucket versioning and grant the service conditional writes,
version reads, version listing and exact-version deletion. Keep the managed
prefix private to this service. Do not apply external current-object expiry,
manual deletion or mutable tools to workspace revision keys. Lifecycle cleanup
for abandoned multipart uploads is appropriate, but current revision/fence keys
must remain under Infimount's lifecycle. Startup probes the actual provider's
conditional-create and exact-version deletion behavior.

For managed files, use one service-owned directory with mode `0700` and a stable
service UID across clients. File bytes use OpenDAL. Confined, descriptor-relative
operations install immutable revisions with atomic hard links, recover only
proven internal extra links, synchronize files and ancestor directories, and
replace retired revisions atomically with permanent empty fences. External
writers, arbitrary hard links and symlink traversal are not supported.

A shared filesystem must provide these Linux namespace and durability semantics.
A read-write-many volume is necessary for cross-node mounting, but the volume
access mode alone does not prove the semantics. Qualify the actual NFS server,
mount options, outage and failover behavior. No Hitachi appliance model is
certified merely because its interface is named NFS, S3 or Fast File. SMB and
object-store FUSE mounts are not qualified by this feature. Keep SQLite and
standalone durable staging on local Linux storage.

## Publication, cancellation and recovery

1. Creating an upload reserves accounting and records its exact size, hash,
   owner, logical path, operation ID and a fresh server-generated revision.
2. A pod receives and hashes the body in disposable local scratch. It publishes
   the bytes create-only to that revision's shared key and verifies the durable
   provider reference. It records `ready` in PostgreSQL before acknowledging PUT.
3. Any replica completes the upload in one SQL transaction. Head comparison,
   publication accounting and the retry receipt commit together. Completion
   performs no provider I/O while holding the metadata transaction.
4. Abort or expiry first makes the SQL generation terminal. Cleanup installs a
   permanent live empty fence at the physical key before releasing accounting.
   A delayed create-only writer cannot recreate the retired file. Its later SQL
   transition also fails the generation/phase check, including for empty files.

An S3 delete marker alone is insufficient for fencing. The fence must remain a
live object. File publication uses the same never-reused-key rule. Terminal
private-stage markers permit recurring cleanup of late-created temporary files,
including a crash after a cancelled writer resumes. Provider work remains outside
SQL transactions. Blocked filesystem workers retain their operation resources
until the operating system call actually finishes.

A killed pod may leave an unacknowledged operation for a retry or expiry cleanup.
A successful PUT is already shared and can be completed after the receiving pod
and its scratch disk disappear. The client still needs the successful completion
receipt before treating the logical file as committed. Ambiguous responses must
reuse the same operation ID or reconcile the current head.

Permanent empty fence objects/files and cleanup markers consume namespace
metadata. This is a correctness cost of fencing delayed provider writes without
a provider-side generation API. They are not visible user files or daily admission
slots. No default cumulative object/publication/query ceiling is added. Request,
staging and concurrency budgets remain explicit operational settings.

The current SQL mutation path serializes accounting using a short metadata row
lock. More service replicas improve availability and parallelize independent I/O.
They do not establish unlimited or linear write throughput. Measure the actual
PostgreSQL, network and storage deployment before making capacity claims. A cache
is not a replacement for durable ownership or revision transactions.

## Kubernetes rendering

The private deployment renderer accepts `--replicas` greater than one only when
the explicit replicated profile is configured. It uses RollingUpdate and a
per-pod `emptyDir` for runtime state. It does not use sticky sessions and does not
automatically run `init-state`. For file content, `--content-pvc` mounts a separate
persistent volume at `/data/content`. The operator must provide a qualified shared
volume when scheduling replicas on different nodes. Standalone profiles retain
their state PVC and Recreate strategy.

## User uploads, agents and identity providers

Uploaded originals belong to a user library keyed by issuer, tenant and user.
Each original has an immutable file ID, a display name and a pinned revision.
The UI can list that user's persisted metadata after sessions and pods restart.
Agent workspaces add an agent ID to the owner tuple. Selecting an original for
two agents creates two trusted references, not two permanent copies or implicit
permission for every agent to enumerate the library.

See [user-upload-library.md](user-upload-library.md) for the implemented Python,
DeepAgents and sandbox contracts. Persist selections in trusted platform run or
thread metadata. Keep gateway credentials out of model arguments and sandboxes.
Infimount does not implement the proprietary application's login middleware,
agent-membership database or upload-panel UI. Those consumers can integrate and
qualify through the public API without sharing their source.

Keycloak provides application identity and tokens. S3 prefixes organize keys,
and do not themselves enforce user authorization. S3 normally sees the service's
AWS/S3 principal. A file server normally sees the service's filesystem identity.
Neither needs a storage account per application user for this gateway model.

AWS STS solves a different access requirement. `AssumeRoleWithWebIdentity` can
exchange a token from a configured trusted OIDC provider for temporary AWS role
credentials. A scoped STS role/session policy is useful when a sandbox or native
S3 tool must call S3 directly. STS still does not provide Infimount's library
selection, metadata, file revisions, agent membership or commit protocol. Broad
prefix credentials must not expose private workspace revision keys to mutation.

Per-user STS is optional for proxy access. A presigned URL can authorize one
specific object without giving its recipient AWS credentials. Workload roles
and automatic credential refresh are a separate service-credential concern.
The hosted S3 builder currently uses explicit configured credentials and does
not implement an automatic Keycloak-to-STS exchange or credential refresh loop.
Do not claim that simply configuring Keycloak enables either feature.

Primary references:

- [AWS STS AssumeRoleWithWebIdentity](https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRoleWithWebIdentity.html)
- [S3 presigned URLs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html)
- [AWS temporary credential requests](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_credentials_temp_request.html)

## Qualification and its boundary

`scripts/qualify-hosted-replicated.py` uses two real hosted processes with separate
scratch roots and a real PostgreSQL server. It exercises cross-pod upload and
completion, process death with scratch removal, competing completions, head CAS,
abort/expiry against delayed writes, empty files, operation-ID reuse, cleanup,
library isolation and refusal to recreate a missing ledger. The default S3
fixture proves protocol behavior. It does not certify a vendor's implementation.
The separate real Silo qualification checks the actual conditional-write path.

Managed-file core tests cover independent roots, confinement, recoverable
installation, pinned reads and retirement. The [NFS fixture](managed-nfs-qualification.md) additionally runs
these operations through two separately mounted clients. These are reproducible
acceptance gates, not throughput benchmarks or an appliance failover guarantee.
