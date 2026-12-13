# ADR 0016: Scoped agent workspaces over immutable revisions

- Status: accepted for opt-in implementation
- Decision date: 2026-12-13
- User approval: extend Infimount with durable user-scoped and agent-scoped working files
- Extends ADR 0015 H5(b) for the explicitly enabled workspace API

This ADR records the original single-process S3 decision. Subsequent accepted
implementation added managed filesystem content, reusable user uploads and the
explicit PostgreSQL replicated profile. Current deployment and schema contracts
are in [the workspace guide](../hosted-agent-workspaces.md) and
[replicated workspaces](../replicated-agent-workspaces.md).
[ADR 0017](0017-current-mcp-and-studio-workspace-tools.md) adds the focused
LangGraph and iQ Studio integration target.

## Decision

An agent workspace is identified by the end-user identity issuer, tenant, stable
user subject and agent ID. Sessions and runs operate inside that workspace.
They do not select a new workspace. Different users and different agents have
distinct workspaces by default.

The hosted service adds an opt-in authenticated workspace API. Existing artifact
tools retain their immutable create-only contract. Private workspace revisions
cannot be read or created through those artifact tools, including through an
otherwise broad artifact prefix grant.

Each logical path has an indexed SQL head. Its content is an immutable,
create-only S3 object. A mutation supplies the revision it observed. Publication
compares that revision and updates the head in the same transaction that records
the verified immutable publication. The service generates a new revision UUID.
Client operation IDs identify retry attempts and never become revision tokens.

Deletion writes a tombstone with a new revision. Recreating a deleted file
requires the tombstone revision. This prevents a stale create or edit from
matching after deletion and recreation. Live files cannot also be directories
containing other live paths. Cross-file commits, directory deletion and sandbox
sync are explicitly per-file operations.

## Authority

The trusted platform gateway authenticates the end user with its identity
provider and checks user-to-agent permission before constructing the fixed
workspace context.
Infimount accepts that context only from an exact configured gateway issuer,
subject, service tenant and client, with dedicated workspace token scopes and
an explicitly allowed end-user issuer and workspace tenant.

This is trusted gateway delegation. It does not claim that Infimount has verified
the end user's login token or independently queried the platform's membership
database. The existing RFC 9068 RS256 and qualified Keycloak service-account
profiles are unchanged. Keycloak is a provider option, independent of the backing
storage's identity model. Storage uses service credentials and does not need
per-user accounts or buckets. The acting_for field remains audit-only.

The gateway credential, owner context and sandbox base-revision manifest remain
in trusted application state. The model sees relative paths. The sandbox
receives selected bytes and paths. Neither receives a broad service credential.

## Durability and cleanup

Workspace intent is stored with the existing durable upload reservation before
provider I/O. Recovery uses that accepted intent. Current workspace objects have
no ordinary artifact retention deadline. Retired revisions and failed CAS
publications receive a cleanup deadline after the maximum transfer/request
lifetime. Quota is released only after exact-version deletion succeeds.

Workspace activation requires a versioned S3 provider and qualifies exact-version
deletion at startup. It also requires indexed SQLite or PostgreSQL metadata.
Schema version 2 persists heads and tombstones, upgrades indexed schema version 1
transactionally and prevents old binaries from reopening the upgraded store.
Offline SQLite-to-PostgreSQL migration includes workspace metadata and accepted
transfer intents.

A completed upload's existing durable receipt provides retry reconciliation for
its configured retention period, currently 24 hours. A retry after that period
may return Conflict. Callers must read the current revision before starting a
different operation. No total publication or history capacity is imposed by
default on indexed stores.

## Deployment boundary

This implementation uses the existing durable transfer recovery and local stage
locks. It supports one hosted service process on a local Linux filesystem.
Distributed agents and sandboxes can share it through HTTPS. This does not
qualify multiple storage-service replicas.

SQLite is the packaged deployment. PostgreSQL replaces metadata storage through
the existing offline migration. A multi-replica workspace API still requires
portable publication ownership or a separate stateless immutable-blob protocol,
plus independent-volume competing-commit and crash-recovery tests. The renderer's
one-replica Recreate guard stays in place.

## Acceptance gates

- Separate tenant, issuer, user and agent ownership, with sessions retaining the
  same workspace.
- Dedicated gateway delegation and read/write scopes, including denied cases.
- Immutable content with server-issued CAS revisions, conflict-safe completion,
  retry reconciliation, tombstones and file/directory collision checks.
- Pin current heads against artifact retention and account for retired/losing
  revisions until verified deletion.
- Restart and SQLite-to-PostgreSQL export/import preserve heads and tombstones.
- Actual pinned DeepAgents protocol and trusted sandbox materialize/commit
  contract tests, plus a real hosted-process workspace qualification.
- Existing artifact, Keycloak, confinement, container and migration gates remain.

Each external application's login, agent authorization and sandbox integration
must be verified through its deployed API/SDK behavior. This includes proprietary
applications such as iQ Studio and does not require access to their source.

