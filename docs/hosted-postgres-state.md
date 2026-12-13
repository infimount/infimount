# PostgreSQL metadata with durable local staging

This page describes the standalone state profile. For multiple service replicas,
use the explicit [replicated workspace profile](replicated-agent-workspaces.md).
Changing the metadata engine alone does not select that transfer protocol.

Use `state.mode: "postgres"` to keep indexed metadata in an operated PostgreSQL
service. New standalone installations can use [bundled SQLite](hosted-sqlite-state.md)
without an external database. The [complete example](../deploy/hosted/example-postgres-s3.json)
keeps the existing identity, grants, S3, retention and event contract. The opt-in
[agent workspace profile](hosted-agent-workspaces.md) adds editable workspace
heads and tombstones over immutable S3 revisions. Agent conversation and graph
checkpoints remain with the platform/runtime.

## Supported deployment

Run **one service process**, with the same durable local Linux staging volume
after restart. The process holds the permanent `state.lock` inode for its lifetime.
A private local marker binds that volume to one PostgreSQL database identity.
A second process using that volume, a different database, a missing database
after activation, or an unfinished migration is refused. NFS, SMB and object-store
FUSE staging are unsupported. PostgreSQL does not make staged bytes portable or
fence a stale provider writer. Multi-replica operation remains unsupported.
One service can serve multiple agents, sessions and sandboxes within its
configured resource budgets. Workspace edits use revision preconditions, and
sandbox handoff uses explicit materialize/commit operations. Service replication
and automatic filesystem synchronization are separate capabilities.

Use a dedicated PostgreSQL database and application role. The role needs schema
creation for first initialization, followed by access to the `infimount_state`
schema. The service creates its schema transactionally. Database administrators
remain trusted. Run PostgreSQL with durable WAL and `fsync` enabled. The client
sets `synchronous_commit=on`, bounded statement and lock timeouts, and a fixed
search path. An asynchronous replica promoted after losing acknowledged WAL is
not a safe recovery source for quota or publication accounting.

The connection is an explicit file or environment secret reference. Its value
is a PostgreSQL URL with an explicit host, user and database. Passwords are never
copied to configuration output or logged. Only the `sslmode` query parameter is
accepted. Remote connections require `verify-full`. Disabling TLS is accepted
only for an explicitly configured loopback test server. `ca_cert` can name an
absolute CA PEM path. Ambient libpq credential discovery is disabled. Ambient certificate and session
option overrides are rejected instead of changing connection authority.

```json
{
  "mode": "postgres",
  "root": "/data/state",
  "connection": {"kind": "file", "path": "/run/secrets/infimount/postgres-url"},
  "ca_cert": "/run/private-ca/ca.pem",
  "quotas": [],
  "retention": []
}
```

Publication history has no default application count ceiling. Omit `capacities`,
omit an individual capacity field, or set an individual field to `null` to leave
that collection uncapped. Positive `max_objects`, `max_receipts` and `max_events` values are
optional operator policy. There is no artificial 10-million-entry ceiling.
Capacities apply only when admitting new publications. Once the store uses the
current fingerprint, change or remove them by editing configuration and
restarting. Lowering a cap below current usage preserves existing reads,
accepted transfers, recovery, event delivery and cleanup. New publications are
denied until their admission checks can pass. Authority, quota, retention and
resource limit policies remain pinned to the persisted fingerprint.

Historical default capacities can be omitted on upgrade. An older store with
custom capacities must first start the upgraded executable with its original
explicit values unchanged. After that startup updates the fingerprint, edit or
remove those values and restart. Keep other fingerprinted policy unchanged.
See the [fingerprint upgrade rules](hosted-shared-state.md#policy-fingerprints-and-upgrades)
for older audit-inclusive fingerprints and interrupted migration replay.

## Accounting and cost

| Operation | PostgreSQL behavior |
| --- | --- |
| Read, readiness, object visibility | Indexed records and a small metadata row, without the metadata writer lock |
| Reserve an upload | Claim its exact storage/path identity and charge global, principal and every overlapping quota counter atomically |
| Publish | Persist accepted intent before S3 I/O, then atomically commit object, retry receipt, completed grant and enabled outbox event |
| Download | Charge active transfer and staging budgets, without charging publication slots |
| Retention | Mark logical deletion, delete the exact S3 version outside the transaction, then release counters |
| Maintenance | Indexed, bounded batches with rotating continuations |
| Events | Durable lease and acknowledgement records, delivered outside database transactions |

Metadata mutations still serialize briefly on one coordination row. They do not
read, validate or rewrite historical objects. Provider streaming and re-hashing
remain outside those transactions. This backend removes cost proportional to the
whole ledger. It does not claim unlimited write throughput.

Object, receipt and outbox growth is governed by available database resources
and any explicitly configured policy. Pending uploads reserve capacity when an
operator has enabled a count limit. Receipt lifetime stays 24 hours, preserving
the existing retry guarantee. Disabled events reserve no outbox slots. Active
transfer and cursor admission remains bounded by the operator's `limits`
settings. Indexed stores impose no additional 4,096-entry ceiling on those
configured budgets. Request concurrency and staged-byte budgets continue to
provide backpressure. The old 32 MiB manifest limit applies only to
a filesystem import, not to PostgreSQL runtime state. These controls and the
absence of a default history cap do not predict request or write throughput.

Optional publication capacities are global to the database. Prefix quotas remain
independently enforced, including overlapping prefixes. Per-tenant receipt
capacity and an independently selectable capability matrix remain part of the
open follow-up in [#270](https://github.com/infimount/infimount/issues/270).
The packaged example leaves publication capacities and prefix quotas unset.

## Offline migration from the JSON ledger

For a SQLite source, follow the [SQLite to PostgreSQL migration](hosted-sqlite-state.md#offline-migration-from-sqlite-to-postgresql).
It uses the same `migrate-state` command and preserves the local staging root.

1. Stop the service and confirm all workers have stopped. Back up the state
   directory, staged bytes and corresponding S3 object versions consistently.
2. Keep the same `state.root` and all identity, storage, grant, quota, retention,
   delivery and event settings. Change the mode to `postgres`, add its connection
   secret and CA. Leave capacities unset or choose optional admission limits.
   Imported history may exceed them without being discarded or blocking recovery.
   Use an empty dedicated database. Do not copy a live volume to a second service.
3. Run the qualified executable as the same service UID:

   ```bash
   infimount-hosted check --config /run/infimount/hosted.json
   infimount-hosted migrate-state --config /run/infimount/hosted.json
   ```

4. Start that executable with `serve` and the same configuration and volume.
   Verify readiness, an existing artifact read, and a new publication.

`migrate-state` takes the permanent local lock, validates the bounded manifest,
policy fingerprint and grant/accounting relationships, and claims stage inode
locks. It preserves the cursor encryption key, publication intent, object version
identity, grants, receipts and events. Counters are reconstructed and validated
in the import transaction with the unchanged quota policy. Optional capacities
apply to new publication reservations, not to existing imported data.

Before importing, it durably renames `state.json` to `state.pre-postgres.json` and
keeps `state.lock` nonempty. Older JSON-backed binaries therefore refuse to start
after retirement. The archive stays private and is not used as a runtime fallback.
Do not restore its old filename after PostgreSQL has accepted writes.

A private `postgres-state.json` marker records the target identity, source hash
and migration phase. If interrupted, rerun the **same command and configuration**.
For an older migration, retain its original custom capacities during replay,
even when using an upgraded executable. The recorded marker, source fingerprint
and source bytes remain immutable. An exact replay completes the original import
or recognizes its committed hash.
Changed source bytes, a changed target, populated unrelated state, or an ambiguous
pair of manifests fails closed. Normal startup refuses a pending migration. A
missing or incomplete accepted-publication stage must be recovered under the old
configuration before migration, rather than dropping its reserved quota.

For backup and restore, treat PostgreSQL accounting, the local marker and staging
volume, and S3 versions as one recovery set. Keep the deployment stopped while
restoring that set. This change does not provide live export, automatic rollback
to JSON, or a general policy migration tool.

## Private deployment

The existing renderer accepts PostgreSQL mode with `--state-pvc` and an additional
`--postgres-endpoint postgresql://host:port`. This endpoint contains no credentials
or database name. Supply its exact private hostname/CIDR with `--dependency` too.
It must describe the server in the connection secret. The renderer never resolves
that secret. It emits only the explicit database TCP egress rule, retains the
local PVC, and continues to require one replica with a `Recreate` rollout.

## Qualification

The Rust PostgreSQL test uses a real, dedicated `infimount_test` database supplied
by `INFIMOUNT_TEST_POSTGRES_URL`. It checks atomic reservations and overlapping
quotas, rollback, duplicate completion, receipt/outbox consistency, exact deletion
accounting, cursor consumption, event acknowledgements, import replay and histories
beyond the JSON limits. CI supplies that database and runs the test explicitly.

`scripts/qualify-hosted-postgres.py` exercises the production process with real
PostgreSQL and disposable TLS, OAuth, S3 and webhook fixtures. Its optional
`--benchmark` records eight-writer latency at 1,000 and 50,000 historical objects.
Emulated S3 measurements show metadata behavior, not customer-provider throughput.
The original filesystem qualification remains unchanged and must still pass.

### Controlled local observation

The [recorded local run](qualification/hosted-postgres-local.json) passed all 21
process and migration scenario groups on SQLx 0.9.1. The controlled comparison
used a fresh database, provider bucket, process and staging root for each history
size. Each case warmed up with 32 publications and read/readiness requests, then
waited for all 33 initial events to be delivered. Measurement started with the
same 33 receipts, no pending events and no active reservations.

Eight writers completed 256 of 256 publications at each size, with 128 samples
per publication type and no read or readiness failures.

| Measurement | 1,000 historical objects | 50,000 historical objects |
| --- | ---: | ---: |
| Publications per second | 38.454 | 38.486 |
| `write_file` p95 | 234.838 ms | 244.863 ms |
| Proxy completion p95 | 149.176 ms | 140.967 ms |
| Read p95 | 54.051 ms | 63.286 ms |
| Readiness p95 | 14.617 ms | 11.639 ms |

Write p95 changed by +4.3% and proxy completion p95 by -5.5%, within the requested
20% comparison in this run. An earlier short run showed larger tail variation
and had different starting outbox state. Both raw results are retained in the
report. This one controlled observation supports the specific history-scaling
result. It does not establish a production SLA or the broader requirements of
#270. Installation acceptance must measure the actual provider and database.

Run the controlled comparison alone with `--benchmark-only`, or add `--benchmark`
to the complete process qualification. Timing comparisons are reported without a
flaky CI timing assertion. Functional scenarios and real database tests remain
mandatory CI gates.
