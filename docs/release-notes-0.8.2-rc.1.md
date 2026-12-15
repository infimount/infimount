# Infimount 0.8.2-rc.1: artifact integrations and persistent agent files

Release: https://github.com/infimount/infimount/releases/tag/v0.8.2-rc.1

This source candidate is prepared for automated qualification. Candidate packages
become available after the canonical Release workflow publishes them. Publication
and validation status are recorded by Release and Post Release Validation.
**v0.8.1 remains the stable release.**

The candidate covers the artifact service and integration scope accepted
in [ADR 0012](adr/0012-hosted-artifact-data-plane.md) and
[ADR 0013](adr/0013-artifact-integrations-and-distribution.md), plus scoped files
from [ADR 0016](adr/0016-scoped-agent-workspaces.md). Other planned work
continues in the [v0.8.2 roadmap](roadmaps/v0.8.2-governed-agent-data-plane.md).

## Storage dependency and configuration migration

OpenDAL 0.60.0 and Reqsign 4.x replace affected RSA 0.9 signing consumers with
RSA 0.10.0. The RSA audit exception is removed. A complete dependency-graph guard
and actual GCS service-account signature qualification cover the storage signer
as well as the already updated hosted JWT verifier. The separately scoped
X25519 exception remains documented in the [audit policy](security.md#dependency-audit-policy).

Building from source now requires Rust 1.95 or newer, with exact Rust 1.95.0
qualification. Native Python wheels retain their CPython 3.10+ ABI contract.

SFTP now uses a built-in SSH client. It does not read OpenSSH configuration,
including host aliases, or run `ProxyJump` and `ProxyCommand`. Configure the
endpoint, user and key explicitly, and follow the
[SFTP migration notes](backend-capabilities.md#sftp-configuration-migration-in-v082)
for encrypted keys and certificate limitations. Windows SFTP remains disabled.

Filesystem pagination now uses one continuation order from its first page.
Admitted managed-file readers use a private descriptor-backed OpenDAL service
to preserve reads after retirement without reopening the pathname. See
[ADR 0018](adr/0018-storage-signing-rsa-migration.md) for the migration and its
required qualification.

## Desktop MCP binary operations

- The official Rust SDK is upgraded to rmcp 3.13.0 for native MCP 2026-07-28,
  preserving legacy initialize clients. Modern-only clients no longer depend on
  a fallback shim. FastMCP 3.4.15 and 4.2.9 are qualified separately.
- The obsolete rmcp RustSec exception is removed because the dependency now
  includes the upstream fix. Fresh dependency audits remain a publication gate.

- `write_file` accepts UTF-8 text or base64 binary content. Limits apply to decoded
  bytes, and invalid or oversized content fails before storage side effects.
- Configurable read and write limits can reduce the existing desktop ceilings.
  Ordinary MCP calls and Agent Task calls use the same configured limits.
- Content types are validated best-effort hints. A backend may omit the value,
  so use `stat_path` when a stored content type is required. Confirmation
  requests bind the encoding, content type and exact content.
- Bounded reads preserve the existing response contract and report content
  metadata. Shared path decoding preserves Unicode and rejects malformed escapes.

## Optional hosted artifact service

The standalone artifact profile of `infimount-hosted` supports one Linux replica with a
dedicated confined filesystem or explicitly configured S3-compatible storage.
The desktop remains independently usable with its existing local configuration.

- Every request verifies an OAuth access token against the configured issuer,
  audience and JWKS. Server-owned grants intersect the verified principal,
  token scopes and existing storage policy.
- The MCP surface provides scoped browsing, metadata, binary reads and create-only
  writes. Uploads use bounded staging, declared sizes and SHA-256 verification.
- Downloads require authentication and use expiring, single-use, owner-bound
  grants over a specific artifact snapshot.
- Concurrency, staging capacity and transfer sizes are bounded. Cancellation
  cleanup retains resource reservations until owned work finishes.
- Structured audit records use fixed operation names and sanitized outcomes.

Deployment remains explicit. Container images and Kubernetes examples do not
create a public service, configure an identity provider or run a live-provider
pilot. See the [hosted service guide](hosted-artifact-service.md) for configuration,
single-replica operation, storage cleanup requirements and deployment boundaries.

## Persistent user uploads and agent workspaces

User uploads now have immutable IDs and revisions, with persisted metadata that
can be listed after a new session or restart. The trusted application selects
specific originals for each agent. Selection permits read access to those files
without allowing that agent to enumerate the user's whole library. Reusing an
original across agents creates separate selections, not permanent duplicate
originals.

Mutable workspace files use revision preconditions. Concurrent changes to the
same logical file produce a conflict instead of silently replacing another
writer's output. Deletion retains a tombstone so an older revision cannot become
current again accidentally. Commits are per file, and listings are not atomic
whole-workspace snapshots.

Choose SQLite for a standalone service or PostgreSQL for operated metadata.
Multiple replicas require the explicit PostgreSQL replication profile and shared
versioned S3 or managed file content. That profile uses disposable pod scratch,
acknowledges uploads only after shared content and Ready metadata are durable,
and permits another replica to complete the same operation. Standalone artifact
and SQLite configurations retain their single-replica contract.

Managed file content is Linux-only and service-owned. Real cached NFS testing
uses independent mounts on one Ubuntu VM. This does not certify arbitrary NFS
clients. An unaffected or patched Linux NFS kernel is required because an
upstream failed-mkdir cache defect was reproduced during qualification. See
[the NFS client requirement](managed-nfs-qualification.md#required-nfs-client-behavior).
The fixture also does not certify arbitrary storage
appliances, separate client machines, server failover, SMB or object-store FUSE.
The current qualification outcome and remaining deployment boundaries belong in
the [workspace readiness matrix](proposals/agent-workspace-readiness.md).

Python clients include an optional DeepAgents file backend, read-only
selected-input routing and explicit materialize/commit sandbox synchronization.
The DeepAgents extra accepts `>=0.7.15,<0.8`, with exact 0.7.15 and 0.7.49
qualified separately. Adapter construction does not require one exact CI pin.
New optional LangGraph tools and a FastMCP workspace factory share the same
fixed-scope file operations, paged reads and explicit revision preconditions.
The first integration target is an agent platform using LangGraph under
[ADR 0017](adr/0017-current-mcp-and-studio-workspace-tools.md). The factory starts
no listener and does not replace the application's login or scope binding.
These are separate from MCP connections and native agent execution. See the
[harness compatibility matrix](agent-harness-compatibility.md) for exact claims.
The consuming application still owns login, agent membership, saved selections,
upload UI and conversation/graph checkpoints. S3 or NFS uses the service identity,
with logical user ownership enforced by Infimount and the trusted gateway.

Configuration-count and scan ceilings have been removed. Indexed publication
history has no default application count cap. Optional operator capacity policy
and bounded concurrent work remain available. These choices do not establish
unlimited throughput. Metadata mutations still serialize their accounting.

See [user uploads](user-upload-library.md), [hosted workspaces](hosted-agent-workspaces.md)
and [replicated deployments](replicated-agent-workspaces.md) for the contracts.

## Delegated download links and hosted counters

An optional platform issuer can choose the presentation URL for a download.
Issuance uses a static HTTPS webhook, a dedicated service credential and a pinned
returned origin. Grants remain unavailable until a bounded issuer response is
validated. Failure, timeout or cancellation releases provisional staging and
capacity. Redemption still enforces the original principal, policy, object and
expiry. Direct authenticated proxy delivery remains the default.

An optional OTLP/HTTP JSON exporter sends fixed-cardinality hosted counters to an
explicit HTTPS collector. It exports aggregate operation and byte counts, with
no principal, tenant, client, path, token, grant or artifact labels. Telemetry is
disabled by default.

See [delegated links](delegated-links.md) and
[hosted counters](hosted-artifact-service.md#optional-otlp-export) for the contracts.

## Governed native Python bindings

The `infimount` Python package embeds the shared Rust policy and OpenDAL behavior
inside the Python process. Each client uses explicit local or S3 configuration,
scopes, path policy and bounded byte limits. Binary operations preserve bytes,
and operations requiring human confirmation fail closed.

The release matrix builds native ABI3 wheels for Linux x86_64 and ARM64, macOS
Intel and Apple Silicon, and Windows x86_64. Each wheel must run on CPython 3.10
and 3.14. Linux wheels target glibc 2.28 or later. PyPy, free-threaded CPython,
Linux musl, 32-bit systems and Windows ARM64 are outside this matrix.

Wheels and the source archive are GitHub Release assets. This candidate does not
establish PyPI publication. The library's policy boundary assumes a trusted
embedding application. Python code with the same operating-system authority can
use other libraries or system calls directly. See [Python bindings](python-bindings.md).

## Required automated qualification

The exact candidate source must pass the existing desktop, integration, security,
documentation, rehearsal and release gates, plus these artifact gates:

1. Native Linux amd64 and arm64 hosted container execution with the declared
   non-root user and read-only container root.
2. Hosted identity, isolation, policy, transfer, cancellation and quota regressions,
   including deterministic local filesystem and S3 qualification.
3. Installation and execution of all five native Python wheels on both supported
   test interpreters.
4. A source archive with a qualified dependency lock that rebuilds outside the
   checkout, followed by installed-package and synthetic S3 tests.
5. Exact source, image and package identity checks, checksums, provenance and
   re-download of the draft release before final publication.
6. Automatic Post Release Validation after the candidate is published.

Hosted images use the complete `v0.8.2-rc.1` tag and an immutable digest receipt.
Candidate publication leaves the stable download channel on v0.8.1. A configured
workflow matrix is not evidence that a run has passed. See
[artifact distribution](artifact-distribution.md) for the publication and
verification contract.
