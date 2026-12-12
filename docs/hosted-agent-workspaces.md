# Scoped agent workspaces

Infimount's opt-in workspace API stores editable files for a stable owner tuple:

`(user identity issuer, tenant, user subject, agent ID)`

Sessions and runs reuse that tuple. A user's different agents have separate
workspaces, and two users with the same agent ID have separate workspaces. This
is a remote file backend for distributed agents, served by one hosted service
process. It does not provide a POSIX mount, sandbox execution, graph checkpoints
or qualified storage-service replicas.

## Deployment

Start from [the SQLite workspace example](../deploy/hosted/example-workspace-sqlite-s3.json).
Use a fresh dedicated state directory and an empty private S3 prefix. The service
checks the prefix before initializing accounting. Configure the actual Keycloak
realm, service-account subject, client ID, allowed workspace tenant and secrets.
The example uses a Keycloak service profile and proxy uploads. For the private
deployment renderer, use a separate namespace and fresh state PVC. Its container
mount stays `/data/state`, while the underlying volume is dedicated to this
workspace service.

State and staging require a local Linux filesystem with standard Linux flock
semantics. Use a local disk or attached block volume. Do not place SQLite,
state or staging on NFS, SMB or an object-store FUSE mount. Keep one replica and
Recreate rollouts. SQLite does not make cross-host writes safe. Selecting
PostgreSQL does not remove the current local-stage ownership requirement.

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
database to bypass a configuration mismatch.

Indexed schema version 1 upgrades transactionally to version 2, including when
the workspace feature is disabled. Older binaries refuse version 2. Back up the
metadata and local staging before upgrading. An older binary requires restoring
its matching pre-upgrade backup, not just changing the image tag.

The existing [SQLite-to-PostgreSQL procedure](hosted-sqlite-state.md) exports and
imports workspace heads and tombstones along with transfers, receipts and
accounting. The migration is offline. Keep the same workspace authority and
object storage configuration across the move.

## Ownership and authorization

The platform is the trusted delegator. iQ Studio verifies the user's Keycloak
login and checks that the user may run the selected agent. It then constructs
one fixed workspace scope in server code. The model supplies only paths inside
that scope.

Infimount authenticates the gateway token and requires all of the following:

- Exact configured gateway issuer, subject, service tenant and client ID.
- A dedicated `infimount:workspace:read` or `infimount:workspace:write` scope.
- Corresponding read/write permission on that configured delegate.
- The configured end-user issuer and explicitly allowed workspace tenant.

Use client-credentials tokens for the listed gateway service account. Disable
legacy token exchange and impersonation for that account, as required by the
[Keycloak service profile](hosted-artifact-service.md). The profile continues to
reject ID tokens and ordinary user tokens presented as the trusted service.

The gateway service tenant may be `platform` while the workspace tenant is a
customer tenant. Each allowed owner tenant needs an explicit delegate entry.
The gateway still verifies current user-to-agent membership. Infimount does not
independently authenticate the end-user assertion or query that membership
store. See [the authority contract](proposals/workspace-gateway-authority.md).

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

## DeepAgents integration

Use a build containing this feature. Merging the source does not publish a
package release. The optional Python extra pins the tested protocol:

```sh
pip install 'infimount[deepagents]'
```

The integration requires Python 3.11 or later and DeepAgents 0.7.49. The base
Infimount package retains its existing Python support. For source qualification:

```sh
python -m pip install 'deepagents==0.7.49'
python scripts/test-deepagents-workspace.py
```

The trusted application creates `WorkspaceScope`, then
`WorkspaceClient(service_url, scope, token_provider=...)`, then
`InfimountBackend(client)` from `infimount.deepagents`. The credential callback
must stay in trusted code and is called for each HTTP request. Its implementation
can recheck membership and refresh the gateway token. HTTPS certificates are
verified. A private CA can be provided through an `ssl.SSLContext`.

Pass the initialized `InfimountBackend` instance to `create_deep_agent` or to a
`CompositeBackend` route. The pinned DeepAgents release does not accept backend
factories. Construct a new backend instance for an independent session or
concurrent run, using the same stable scope when they should see the same files.

The adapter supports listing, structured reads, create/replace writes, exact
text edits, literal grep, glob, deletion, binary upload/download and async entry
points. `write` follows the actual 0.7.49 upsert contract. An edit reads the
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

The API is authenticated `POST /workspace`. Every request contains a fixed
`scope` object with `user_issuer`, `tenant`, `user_subject` and `agent_id`, plus an
`operation`. Requests reject unknown fields. Logical paths are canonical,
relative and confined to the selected workspace.

| Operation | Parameters | Result |
| --- | --- | --- |
| `stat` | `path` | Metadata, including current revision or null for a never-created path |
| `list` | `prefix`, `after`, `limit`, `include_deleted` | Recursive keyset page and `next_after` |
| `read` | `path`, `offset`, `length`, optional `revision` | Metadata, base64 `content` and `next_offset` |
| `create_upload` | `path`, `expected_revision`, `operation_id`, `size_bytes`, `sha256`, optional `content_type` | Bound proxy upload grant |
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
tombstone revision, which must be supplied to recreate it. The server generates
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

The repository's gates cover SQL mutation/recovery, trusted scope enforcement,
the actual pinned DeepAgents protocol and the production hosted process through
TLS and OAuth. The workspace process script also exercises both SQL backends and
offline migration when PostgreSQL is available. It does not qualify the actual
iQ Studio login middleware, membership database or sandbox launcher.

The two remaining integration boundaries are explicit: verify the adapter in the
actual iQ Studio repository and qualify cross-host service ownership/recovery
before enabling storage-service replicas. The deployment renderer continues to
refuse multiple replicas.
