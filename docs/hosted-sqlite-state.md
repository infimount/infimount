# Embedded SQLite state with optional PostgreSQL

SQLite is the recommended durable metadata backend for a new standalone hosted
deployment. It is compiled into `infimount-hosted` and its production container.
No database service, SQLite package installation or runtime download is needed.
Use the [complete SQLite example](../deploy/hosted/example-sqlite-s3.json).
The same executable also includes the optional PostgreSQL backend.

This stores artifact metadata, reservations and recovery state. Artifact bytes
remain in the configured S3 storage. Mutable agent workspaces and checkpoints
remain owned by the platform/runtime.

## Backend selection

| Mode | Intended use | External database |
| --- | --- | --- |
| `sqlite` | New standalone deployments with durable local Linux storage | None |
| `postgres` | Platforms with an operated PostgreSQL service | PostgreSQL |
| `shared_filesystem` | Existing bounded JSON deployments | None |
| `disabled` or omitted | Existing stateless configuration behavior | None |

The packaged recommendation does not silently convert existing configuration.
An omitted `state` field still means disabled. An initialized state directory
must be migrated explicitly before its backend changes.

## Local storage and durability

Run one service process with a durable local Linux filesystem. The state root
must be an existing canonical absolute directory, owned by the service UID with
mode 0700. A node-local disk or an attached block volume can provide it. NFS,
SMB and object-store FUSE mounts are unsupported. Retain the same root and staged
bytes across restarts.

The service holds the permanent `state.lock` inode for its lifetime. SQLite uses
write-ahead logging with `synchronous=FULL`, indexed records and transactional
quota counters. Mutation transactions claim the writer before reading counters.
Readers use a consistent snapshot. Provider streaming and verification stay
outside metadata transactions. Startup verifies the database binding and the
database and sidecar file boundaries. Losing an activated database never
initializes an empty replacement ledger.

The database file is `state.sqlite3`. Its WAL can contain acknowledged changes
that are not yet in the main file. Never delete a WAL file to repair a startup
failure, rename an open database or copy only the main file as a live backup.
See SQLite's [WAL documentation](https://www.sqlite.org/wal.html) and
[backup guidance](https://www.sqlite.org/backup.html).

The current service remains single-replica with either database. PostgreSQL
does not make local stage bytes available on another host or fence a stale
provider writer. The deployment renderer retains one replica and `Recreate`.

## Configuration

The state section requires no database connection credentials:

```json
{
  "mode": "sqlite",
  "root": "/data/state",
  "capacities": {
    "max_objects": 1000000,
    "max_receipts": 100000,
    "max_events": 100000
  },
  "quotas": [],
  "retention": []
}
```

Capacities are configurable from 1 to 10,000,000 at initialization and have the
same meaning as PostgreSQL capacities. They are global to the store. Receipt
lifetime remains 24 hours and pending uploads reserve publication capacity.
Disabled events reserve no event capacity. Active transfers and cursors retain
their separate configured limits. Prefix quotas charge every overlapping rule.
Capacity or policy changes to an initialized store require a separately planned
migration. A configuration edit and restart cannot change those guarantees.

Validate the complete deployment configuration before starting:

```bash
infimount-hosted check --config /run/infimount/hosted.json
infimount-hosted serve --config /run/infimount/hosted.json
```

`check` performs schema and policy validation without opening the state directory,
resolving secrets or connecting to external services. Fresh durable state must
start against empty managed provider namespaces. Existing objects are not
silently excluded from quota accounting.

The production image includes examples under
`/usr/share/infimount/examples/hosted-sqlite-s3.json` and
`/usr/share/infimount/examples/hosted-postgres-s3.json`. Supply deployment-specific
issuer, storage and secret references. A mounted configuration and explicit
`serve` command remain required. Mount `/data/state` on persistent storage when
the container root filesystem is read-only.

For a private Kubernetes installation, use the
[deployment renderer](hosted-private-deployment.md) with `--state-pvc`. SQLite
requires no database egress rule or PostgreSQL connection secret.

## Offline migration from JSON

1. Stop the service and wait for all workers to stop. Back up the complete state
   directory, staged bytes and corresponding provider object versions together.
2. Keep the same root and authority, quota, retention, limits and delivery policy.
   Change `state.mode` from `shared_filesystem` to `sqlite` and configure capacities
   large enough for the imported state.
3. Run the offline command, then start the service with the migrated configuration:

   ```bash
   infimount-hosted migrate-state --config /run/infimount/hosted.json
   infimount-hosted serve --config /run/infimount/hosted.json
   ```

The importer validates the source, locks live stage files, preserves the cursor
encryption key and reconstructs accounting. It retires the old JSON manifest
before the new database import commits, so a legacy process cannot restart with
stale quota usage. An interrupted import is resumed with the exact same source,
target and policy. Normal service startup refuses an incomplete migration.

## Offline migration from SQLite to PostgreSQL

1. Stop the service and back up the complete local state and provider recovery set.
2. Provision an empty dedicated PostgreSQL database and role using the durability
   and TLS requirements in the [PostgreSQL guide](hosted-postgres-state.md).
3. Keep the same `state.root`, capacities and all artifact policies. Change the
   mode to `postgres`, and add `connection` and, when needed, `ca_cert` using the
   [complete PostgreSQL example](../deploy/hosted/example-postgres-s3.json).
4. Run `migrate-state` with that configuration. After it succeeds, start the service
   using the PostgreSQL configuration.

The export uses bounded batches from one SQLite snapshot, including histories
larger than the old JSON limits. The destination import commits atomically.
Active grants, cursor revisions and key, publication intent, object versions,
retry receipts, events and quota usage are preserved. A durable migration binding
prevents SQLite from serving after the replacement begins. Lost commit responses
can be retried against the recorded source hash and exact destination.

The operation is offline and one-way. Switching the mode back to SQLite after
PostgreSQL accepts writes is not a rollback. Recover the complete pre-migration
backup set only under a coordinated recovery procedure. Neither backend is an
automatic fallback for the other.

## Qualification

`scripts/qualify-hosted-sqlite.py` exercises the production executable through
private TLS, OAuth and disposable versioned S3 fixtures. It covers restart and
process-kill recovery, concurrent admission and completion, single-use grants and
cursors, exact-version retention, events, database confinement and offline
migrations. Its synthetic indexed-history comparison exceeds the legacy JSON
object and receipt limits. It reports measurements without asserting a production
throughput guarantee.

The full suite uses a real disposable PostgreSQL server for backend migration.
`--sqlite-only` explicitly omits cross-backend migration for standalone and native
container qualification. Native image tests run without external network access,
as the non-root service user with a read-only container root.

The [local qualification evidence](qualification/hosted-sqlite-local.json)
records 34 passing scenario groups, including migration of 50,000 objects and
5,000 receipts to PostgreSQL 17.12. Both measured history sizes completed all
256 publications without publication, read or readiness failures. These are
debug-build observations on one executor, not a production sizing result.

Independent capabilities, per-tenant receipt capacities and production multiple
replicas remain follow-up scope in [#270](https://github.com/infimount/infimount/issues/270).
