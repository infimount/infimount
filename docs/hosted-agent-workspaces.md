# Scoped agent workspaces

Infimount's opt-in workspace API stores editable files for a stable owner tuple:

`(user identity issuer, tenant, user subject, agent ID)`

Sessions and runs reuse that tuple. A user's different agents have separate
workspaces, and two users with the same agent ID have separate workspaces. This
is a remote file backend for distributed agents. SQLite provides the embedded
single-process profile. The explicit PostgreSQL replicated profile accepts
requests through any service replica. Neither profile provides a POSIX mount,
sandbox execution or graph checkpoints.

## Deployment

Start from [the SQLite workspace example](../deploy/hosted/example-workspace-sqlite-s3.json).
Use a fresh dedicated state directory and an empty private S3 prefix. The service
checks the prefix before initializing accounting. Configure the actual token
issuer, signing-key endpoint, service-account subject, client ID, allowed workspace
tenant and secrets. The example uses the qualified Keycloak service profile and
proxy uploads. For the private deployment renderer, use a separate namespace and
fresh state PVC. Its container mount stays `/data/state`, while the underlying
volume is dedicated to this workspace service.

State and staging require a local Linux filesystem with standard Linux flock
semantics. Use a local disk or attached block volume. Do not place SQLite,
state or staging on NFS, SMB or an object-store FUSE mount. Keep one replica and
Recreate rollouts. SQLite does not make cross-host writes safe. Selecting
PostgreSQL alone does not remove local-stage ownership. To run multiple replicas,
use the [replicated workspace profile](replicated-agent-workspaces.md), which
publishes immutable shared content before acknowledging upload completion.

Enable S3 bucket versioning. Startup qualifies create-only writes and exact
version deletion. Current file heads are pinned against ordinary retention.
Replaced or rejected revisions are reclaimed after a grace period, and continue
to consume quota until deletion is verified. Workspace uploads currently use
the verified proxy route. Artifact presigned delivery remains a separate
operator-enabled feature. Workspace mutations do not emit the artifact.published
webhook. Publish a finished artifact separately when that event is required.

Existing initialized artifact configurations retain their policy fingerprint.
Enabling a workspace or changing its authority is not silently accepted as a
policy migration. Keep the existing artifact deployment and initialize the
workspace profile with its own empty state/prefix. Do not discard an existing
database to bypass a configuration mismatch. Enabling the new library flags on
an otherwise unchanged workspace authority is an explicitly supported additive
upgrade. Existing agent heads, pending uploads and owner hashes are preserved.

Indexed schema versions 1 and 2 upgrade transactionally to version 3, including
when the workspace feature is disabled. Older binaries refuse version 3. Back up the
metadata and local staging before upgrading. An older binary requires restoring
its matching pre-upgrade backup, not just changing the image tag.

The existing [SQLite-to-PostgreSQL procedure](hosted-sqlite-state.md) exports and
imports workspace heads and tombstones along with transfers, receipts and
accounting. The migration is offline. Keep the same workspace authority and
object storage configuration across the move.

## Ownership and authorization

The application gateway is the trusted delegator. It authenticates the user with
the application's identity provider and checks permission to run the selected
agent. It then constructs one fixed workspace scope in server code. The model
supplies only paths inside that scope.

Keycloak is a qualified identity-provider profile, not a storage requirement.
The hosted verifier also supports its documented RFC 9068 RS256 access-token
contract. Another issuer must satisfy that contract, including the configured
audience, claims and signing keys. This does not imply arbitrary JWT compatibility
or an unauthenticated hosted mode.

Infimount authenticates the gateway token and requires all of the following:

- Exact configured gateway issuer, subject, service tenant and client ID.
- A dedicated `infimount:workspace:read` or `infimount:workspace:write` scope.
- Corresponding read/write permission on that configured delegate.
- The configured end-user issuer and explicitly allowed workspace tenant.

Use client-credentials tokens for the listed gateway service account. When using
the [Keycloak service profile](hosted-artifact-service.md), disable legacy token
exchange and impersonation for that account. The profile continues to reject ID
tokens and ordinary user tokens presented as the trusted service.

The gateway service tenant may be `platform` while the workspace tenant is a
customer tenant. Each allowed owner tenant needs an explicit delegate entry.
The gateway still verifies current user-to-agent membership. Infimount does not
independently authenticate the end-user assertion or query that membership
store. Sending an ordinary user token does not select a workspace automatically.
See [the authority contract](proposals/workspace-gateway-authority.md).

User uploads have a separate, explicitly enabled user library. Its originals
belong to the user across sessions and agents. An agent sees only files selected
by the user and authorized by the gateway, pinned to their exact revisions.
See [persistent uploads and selected inputs](user-upload-library.md) for the UI,
API, DeepAgents and sandbox integration. Workspace permissions do not grant
library access.

`acting_for` remains audit-only. An artifact `create` grant does not authorize
workspace mutation. Workspace revisions are private even under an otherwise
broad artifact grant. Workspace write permission authorizes logical create,
replacement and deletion through the workspace API. It never overwrites a
published artifact or a physical revision object.

Keep the gateway credential and scope out of model arguments and sandbox
processes. Recheck current authorization when supplying a fresh token for an
operation. Scheduled runs obtain the owner tuple from a trusted job record and
recheck the applicable permission. Recovery may finish an already accepted
durable publication without reconstructing authorization from an audit label.

## Storage without application users

Workspace ownership belongs to Infimount's authorization and metadata model.
The backing storage only needs to authenticate the service that accesses it.
Infimount does not create a storage account, operating-system user or bucket for
each application user. One private bucket and prefix can hold many workspaces.
Hashed issuer, tenant, user and agent components separate physical revision keys,
while SQL maps each scoped logical path to its current immutable revision.

| Storage role | Support | Requirement |
| --- | --- | --- |
| Workspace content on S3 | Versioned S3 through OpenDAL | Qualified conditional create, exact-version access and deletion |
| Workspace content on a mounted filesystem | Managed immutable file provider | Linux service-owned private directory, atomic hard-link install, rename, durable file/directory synchronization and confined traversal |
| Embedded metadata and standalone staging | SQLite or standalone PostgreSQL | Private local Linux state directory, one service process |
| Replicated metadata | Explicit PostgreSQL replicated profile | Shared content, durable PostgreSQL, stable deployment ID, explicit initialization |
| Replicated runtime scratch | Per-pod private local directory | Disposable, never the only copy of acknowledged content |

The managed file provider uses OpenDAL for bytes and pinned descriptors for
namespace confinement. It persists an opaque revision reference based on key,
size and content hash. It does not persist host-specific device or inode numbers.
Atomic installation and retirement add the workspace semantics ordinary filesystem
read/write operations do not provide. State/staging restrictions are separate
from the content provider. SQLite must not be put on NFS.

A mounted NFS product is admitted only when the immutable-file capability probe
passes. Qualification of the actual mount options, server durability and failover
is still required. See the replicated profile for the exact evidence and tests.
An S3 or filesystem product name by itself is not a capability guarantee.

Keep storage credentials with the Infimount service. Broad direct bucket access,
a shared root mount, or a generic storage tool available to agents can bypass
workspace authorization. Folder names and hashes do not enforce access by
themselves. The current sandbox integration shares selected bytes through
materialize and commit, keeping backend credentials outside the sandbox.

## DeepAgents integration

For ordinary LangGraph graphs or a scoped MCP tool surface, use the optional
factories described in [the application integration guide](studio-workspace-integration.md).
Both call this same authenticated workspace API with fixed owner context and
explicit revision preconditions. The existing hosted `/mcp` artifact catalog
retains its separate immutable publication contract.

Use a source checkout or qualified release wheel containing this feature.
Merging the source does not publish a package release. For new production
installs, use the independently tested DeepAgents 0.7.49. From the repository root:

```sh
python -m pip install './python[deepagents]' 'deepagents==0.7.49'
```

The integration requires Python 3.11 or later. The extra accepts
`deepagents>=0.7.15,<0.8`, with 0.7.15 retained as legacy interoperability evidence.
The dependency range is not evidence that every intervening or future release
has been tested. The base Infimount package retains its existing Python support.

[GHSA-47w2-rfrr-wvq8](https://github.com/langchain-ai/deepagents/security/advisories/GHSA-47w2-rfrr-wvq8)
covers a permission-rule bypass with `FilesystemBackend` in `>=0.5.2,<0.7.25`,
fixed in 0.7.25. Legacy remote-workspace compatibility does not certify path-based
rules on `FilesystemBackend`, a composite's other routes or an external sandbox.

For source qualification in a separate environment:

```sh
python -m pip install 'deepagents==0.7.49' 'langgraph==1.3.3'
python scripts/test-deepagents-workspace.py --deepagents-version 0.7.49
```

The [compatibility matrix](agent-harness-compatibility.md#deepagents-evidence)
includes the legacy 0.7.15 gate, real graph tests and the advisory's scope.

The trusted application creates `WorkspaceScope`, then
`WorkspaceClient(service_url, scope, token_provider=...)`, then
`InfimountBackend(client)` from `infimount.deepagents`. The credential callback
must stay in trusted code and is called for each HTTP request. Its implementation
can recheck membership and refresh the gateway token. HTTPS certificates are
verified. A private CA can be provided through an `ssl.SSLContext`.

Pass the initialized `InfimountBackend` instance to `create_deep_agent` or to a
`CompositeBackend` route. Construct a new backend instance for an independent
session or concurrent run, using the same stable scope when they should see the same files.

The adapter supports listing, structured reads, create/replace writes, exact
text edits, literal grep, glob, deletion, binary upload/download and async entry
points. `write` follows the qualified DeepAgents upsert contract. An edit reads the
current content and compares its revision on commit. No stale edit is silently
retried against newer content. Directory deletion is per-file and can report
partial conflicts. Atomic rename and cross-file transactions are not provided.

Conversation history and graph execution remain in the platform's LangGraph
checkpointer. Infimount's SQL tables store file and transfer metadata. They are
not a LangGraph checkpoint implementation.

## Sandbox handoff

`infimount.sandbox.materialize(client, sandbox, paths)` copies only selected
files through the sandbox provider's file protocol and returns a
`WorkspaceSnapshot`. Keep that snapshot in trusted application state. It records
owner scope, base file revisions and hashes. The sandbox receives bytes and
paths, not the snapshot's authority or a service token.

Use a fresh sandbox or an isolated directory dedicated to this owner scope.
Materialization does not erase unselected files from a reused sandbox. The
platform must prevent a different user's files from remaining in that directory.

After execution, `commit(client, sandbox, snapshot, paths, deleted_paths=())`
collects explicitly selected outputs and compares each file against its captured
base revision. A stale output reports a conflict. Other successful independent
files remain committed. Missing sandbox files do not imply deletion. Deletions
must be selected explicitly. Async equivalents are `amaterialize` and `acommit`.

A recreated sandbox can materialize the latest committed files. Unsaved changes
inside a destroyed sandbox are not durable. This is materialize-and-commit
synchronization, not a continuously mounted or automatically synchronized
filesystem. The platform decides when outputs are accepted.

## HTTP contract

The API is authenticated `POST /workspace`. Agent workspace requests contain a
fixed `scope` object with `user_issuer`, `tenant`, `user_subject` and `agent_id`,
plus an `operation`. User library requests use the explicit
`kind: "user_library"` and the same owner fields without `agent_id`. Requests
reject unknown fields. Logical paths are canonical, relative and confined to
the selected scope. Library paths are canonical UUID file IDs.

| Operation | Parameters | Result |
| --- | --- | --- |
| `stat` | `path` | Metadata, including current revision or null for a never-created path |
| `list` | `prefix`, `after`, `limit`, `include_deleted` | Recursive keyset page and `next_after` |
| `read` | `path`, `offset`, `length`, optional `revision` | Metadata, base64 `content` and `next_offset` |
| `create_upload` | `path`, `expected_revision`, `operation_id`, `size_bytes`, `sha256`, optional `content_type`, library-only `display_name` | Bound proxy upload grant |
| `complete_upload` | `upload_id` | Durable commit result or Conflict |
| `abort_upload` | `upload_id` | Abort of an unaccepted upload |
| `delete` | `path`, `expected_revision`, `operation_id` | Tombstone with a fresh server revision |

The upload body uses authenticated `PUT /uploads/{upload_id}`. The service checks
exact size and SHA-256 before publication. A grant is bound to its owner scope,
path, expected revision and content identity. Reusing its operation ID with
different parameters fails. A ready retry skips PUT and completes. A committed
retry returns its durable receipt. Receipts currently survive for 24 hours.
After receipt expiry, reconcile by reading the current head before starting a
new operation.

A null expected revision means the path has never existed. A deleted path has a
tombstone revision, which must be supplied to recreate it in an agent workspace.
Library uploads always require a null expected revision and cannot recreate a
deleted file ID. A revised original receives a new file ID. The server generates
revision IDs independently of caller operation IDs. Reusing a client retry ID
cannot recreate an old revision token. Repeating a deletion returns the same
result while its tombstone is current. After another write replaces that
tombstone, the old deletion returns Conflict and leaves the newer file intact.

Lists and multi-file sandbox snapshots are not transactional whole-workspace
snapshots. Each file read is pinned to its returned revision. If a head changes
between chunks, the next chunk fails rather than mixing two file versions.

## Capacity and qualification

There is no default daily publication cap or cumulative file/query count cap on
indexed metadata. Configured quotas remain deliberate operator policy. Finite
request sizes, concurrent work, staging budgets, page sizes and credential
lifetimes remain in force. They bound one unit of work or protect resources.
They are not throughput claims. DeepAgents also has its own configurable output
and execution limits, separate from storage admission.

Configured storage, grant, service-client, audit-client and quota/retention-rule
collections have no independent entry-count ceilings. The configuration parser
still bounds the size of one input file. Inline and JSON body budgets are
operator-selected, with checked encoding and allocation arithmetic. Their
defaults are resource choices, not measured provider capacity. Confined directory
listing can continue beyond earlier scan cutoffs, and provider staging cleanup
streams paginated results within its maintenance deadline.

The repository's gates cover SQL mutation/recovery, trusted scope enforcement,
the actual pinned DeepAgents protocol and the production hosted process through
TLS and OAuth. The workspace process script also exercises both SQL backends and
offline migration when PostgreSQL is available. It does not qualify the consuming
application's login middleware, membership database or sandbox launcher.

An external application can qualify its integration through the API and SDK
without sharing its source. Verify stable
ownership across sessions, denied cross-user and cross-agent requests, permission
revocation and sandbox commits through the deployed application. This acceptance
is separate from Infimount's own qualification. The [replicated profile](replicated-agent-workspaces.md) has separate
two-process race and crash qualification. The deployment renderer permits rolling
replicas only for that explicit profile and keeps standalone SQLite/artifact
deployments on one replica.
