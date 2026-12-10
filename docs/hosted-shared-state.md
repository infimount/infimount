# Durable hosted state, quotas, retention and publish events

[ADR 0015](adr/0015-hosted-platform-completion.md) accepts this opt-in extension.
The [complete S3 configuration](../deploy/hosted/example-shared-s3.json) combines
one trusted platform identity, tenant-prefix quotas, run-artifact retention and
publish events. Proxy delivery remains its default. This is artifact publication
and coordination, not the platform's mutable agent workspace.

## Deployment contract

**The supported deployment is one replica**, including when shared state is
enabled. Durable coordination supports restart recovery and the policies below.
Multi-process behavior is tested locally, but cross-node filesystem locking and
recovery from a lost network filesystem lock are not qualified. There is no
fencing token to prevent a stale writer from replacing newer state. Production
multi-replica support remains deferred until those guarantees are implemented
and tested. The private deployment renderer enforces one replica and `Recreate`.

`state.mode: "shared_filesystem"` requires a dedicated, existing, canonical
absolute directory owned by the service UID, with mode 0700. Use a local Linux
filesystem on node-local storage or a block volume attached to one node. A
CSI-provisioned block volume can meet this contract when it is formatted and
mounted as a local filesystem. Atomic rename and durable file and directory
fsync must work correctly.

State and staging files require open-file-description advisory locking: separate
opens of the same file must contend even within one process, and duplicated
descriptors must retain the lock until the original and all duplicates close.
Closing a separately opened descriptor must not release that lock. These are the native
Linux [`flock` semantics](https://man7.org/linux/man-pages/man2/flock.2.html)
relied on by `File::try_lock` and detached I/O workers. Generic POSIX compliance
or a PVC access mode alone does not establish these guarantees. NFS, SMB/CIFS
and object-store FUSE mounts remain unqualified for state and staging, even
with one replica. Do not infer support from a successful lock call alone.

All processes in a qualification test must mount the same directory.
Shared mode supports S3 artifact storage. Local artifact storage retains the
existing single-process mode when state is omitted or disabled.

The global cross-process lock protects manifest transitions only. Each transfer
holds its own stage inode lock during upload, hashing, download preparation and
publication. Detached filesystem workers retain that transfer lock until their
work actually ends, including after request cancellation. Slow transfer I/O
therefore does not hold the global manifest lock. Contending metadata operations
can still return `unavailable` after a bounded wait. HTTP request concurrency
limits remain per process. Transfer reservations and staged-byte limits are
shared through the manifest.

The service fingerprints state-relevant storage, identity, grants, limits,
delivery, quota and event configuration. A process with different policy fails
startup. Changing those policies requires a coordinated, reviewed state migration
and restart. Audit-only `audit.acting_for_clients` is excluded from this
fingerprint. Changing its allowlist affects new attribution assertions while
previously accepted transfers retain their original attribution. Completion
and abort may omit or exactly repeat that stored value after the change,
subject to the current token scope and grant ownership checks.

When upgrading an existing state directory from the earlier fingerprint format,
first start the upgraded executable once with the **unchanged existing
configuration**. It verifies and migrates the legacy fingerprint automatically.
Only then change the audit allowlist and restart. Changing audit or other
fingerprinted policy during that first upgrade fails closed because the legacy
fingerprint no longer matches. Changing only the local listen address does not
change authority.
The cursor encryption key is random, private, persisted once and passed
explicitly to the listing codec. Desktop callers retain their original codec.

Keep host clocks synchronized. Event leases and persisted expiry deadlines use
wall-clock time. Local concurrency tests do not establish correctness under
cross-node clock skew. A replacement after node failure also requires confirming
the old writer has stopped or fencing its access. `Recreate` alone cannot prove
that a process on an unreachable node is dead.

Before first initialization, every managed write prefix and quota prefix must
be empty. Existing data requires an explicit inventory migration. Deleting or
corrupting the manifest cannot silently reset usage. Keep consistent backups of
the state directory and its artifact objects.

**Use exclusive writer IAM for managed prefixes.** All writes and deletions in
those prefixes must pass through this service, except a coordinated operator
recovery. Out-of-band writes are not discovered by the accounting ledger and can
make publication reconciliation ambiguous. Read-only access to other granted
prefixes does not make their contents quota-managed.

## Admission, publication and recovery

```mermaid
stateDiagram-v2
    [*] --> Reserved: Atomic quota admission
    Reserved --> Ready: Verify durable staged bytes
    Reserved --> [*]: Abort or expired cleanup
    Ready --> Publishing: Persist accepted intent
    Publishing --> Publishing: Restart and reconcile
    Publishing --> Committed: Confirm exact destination bytes
    Committed --> Deleting: Retention deadline
    Deleting --> [*]: Confirm exact-version deletion
```

The service reserves an object's bytes and one object before allocating an
upload stage or returning a presigned PUT. Every applicable overlapping quota
must admit it. Quota selection uses an operator-configured storage ID and
canonical prefix, never a token-supplied path root or `acting_for`.

Each pending transfer also reserves twice its declared size against global and
per-principal staging budgets. This accounts for its durable shared stage and
the private immutable working copy used for verification or streaming. Download
snapshots use those staging and grant budgets but consume no committed-object
quota. Zero-byte transfers still consume a grant slot.

These staging budgets do not bound temporary S3 storage. A presigned upload's
remote stage remains sealed until capability expiry and eventual cleanup, even
after abort or completion releases its local staging reservation. Repeated
upload-and-abort cycles can therefore accumulate remote bytes beyond
`staging_bytes` and `principal_staging_bytes`. Committed tenant quotas still
apply. Operators must separately provision and monitor provider staging
capacity, configure private-prefix lifecycle recovery, and bound upload issuance
in the trusted gateway. A hard provider-stage byte limit is not implemented.

The publication intent is fsynced only after current authority and staged size
and SHA-256 are verified. Atomic create-only publication cannot overwrite an
existing artifact. If the process dies after S3 accepted the write but before
the response or receipt, recovery verifies the destination's exact bytes. If it
is absent, recovery retries the same accepted intent from the same durable bytes.
It never releases an uncertain intent's reservation based only on a missing
response or an initial NotFound result.

An unresolved publication keeps its quota and verified bytes. Maintenance
continues unrelated stage cleanup and retention. Recovery and deletion use
separate time budgets and rotate bounded batches so conflicted or stalled
operations cannot monopolize every pass. Each attempt loads a fresh durable
transaction, including after a failed or cancelled commit. Private S3 staging
cleanup runs independently. A failed maintenance pass makes readiness unhealthy.
A later successful pass restores it.

For `limits.request_timeout_seconds` of T, one maintenance attempt, including
its lock wait and network work, gets at most T/4. Recovery stops at T/2 and
retention and provider cleanup stop at 7T/8, measured from the pass's start.
Each recovery or retention batch attempts at most 16 records. Size the transfer
limit and request timeout so full verification and a publication retry fit that
attempt budget on the actual backend. A slow or unavailable filesystem can
still retain the manifest lock during a metadata operation, or a transfer's
stage lock during its I/O, until the OS operation finishes.

Receipt, committed accounting and event creation are one manifest transaction.
Successful `complete_upload` retries return the same receipt for the same owner
for 24 hours. Original attribution is preserved and cannot be replaced. The
normal token scope and ownership checks still apply to retries. Recovery of an
already accepted intent can finish after the original token or grant expires.
This does not accept a new operation or give a caller fresh authority. Recovery
audits reconstruct identity only for logging, with no usable scopes or lifetime.

Partial proxy uploads survive restart as reservations and can be retried from
byte zero by their owner before expiry. An upload that is ready for completion
keeps its verified bytes. Abandoned claimed downloads are reclaimed when their
stage inode lock is no longer held. Live response bodies and detached filesystem
workers retain their locks and HTTP resource leases until work actually ends,
including after request cancellation.

## Fixed accounting limits

These bounds are global to one state directory, in addition to configured
tenant quotas and transfer limits. They are not configurable throughput targets.

| Collection | Bound and release condition |
| --- | --- |
| Manifest | 32 MiB serialized state. This may be reached before the count limits |
| Publication receipts and pending uploads | 4,096 slots. A completed receipt and its retained grant occupy one publication slot for 24 hours |
| Committed objects and pending uploads | 32,768 slots. An object's slot is released only after confirmed retention deletion |
| Publish outbox and pending uploads | 4,096 slots. Delivered or exhausted events expire 24 hours after their terminal outcome |
| Active transfer grants and reservations | At most 4,096 each, also subject to the lower configured grant and staging limits. Retained completed grants use the separate publication slots above |
| Cursors | At most 4,096 entries |

The receipt limit permits at most about 4,096 completed publications in a rolling
24-hour window, with fewer slots available while uploads are pending. Reaching
a publication count limit rejects new uploads before staging. Downloads still
use their own grant and staging budgets and do not consume publication slots.

An artifact without a matching retention rule remains in committed accounting
indefinitely. Continuous publication therefore needs suitable finite retention
on managed run prefixes, with volume comfortably below both the daily receipt
limit and the total object limit. There is no hosted administrative delete or
outbox-management API. Do not delete S3 objects or edit the manifest to evade a
limit. Preserve the state and follow coordinated operator recovery when needed.
Higher throughput, dynamic limits and administration APIs are deferred work.

## Availability at growing state sizes

Each shared-state transaction reads and validates the whole JSON manifest while
holding the global lock. Each commit serializes and durably replaces the whole
manifest. Quota admission also scans reservations and committed objects for each
matching quota. These operations therefore do work proportional to retained
state, even with one replica. Moving transfer I/O outside the lock does not
remove this metadata bottleneck.

Object reads, listing, cursor operations and readiness also acquire this lock.
A growing ledger can therefore delay those operations as well as publication,
and lock contention can exhaust their bounded wait. The count limits above are
not evidence of acceptable latency near those limits. Raising them alone is
unsafe as a scaling fix because it permits more work under the same global lock.

Before a bounded pilot, load-test the intended Linux filesystem and provider at
the expected retained-object count, recent-publication count and burst concurrency.
Include publication, reads, listing and readiness, and record latency, lock waits
and failures. Establish capacity headroom against both the measured workload and
the fixed limits. No new performance measurements are claimed here.

## Scoped per-record state follow-up

[Issue #270](https://github.com/infimount/infimount/issues/270) remains open.
The first backend follow-up should use PostgreSQL for per-record transactional
metadata while retaining one replica and the current durable local staging and
inode-lock contract. This documents scope and acceptance criteria only. No new
backend implementation or capacity increase is included in this change.

Acceptance requires:

- Indexed record access for normal reads, grants, cursors and readiness, plus
  bounded maintenance batches. Normal operations must not load or rewrite the
  entire ledger. Quota admission must use transactional accounting counters.
- Atomic target-path reservation and charging of every applicable quota, global
  staging budget and principal staging budget. Preserve current ownership,
  scope checks and audit-only attribution, including owner-bound retry receipts.
- A durable accepted publication intent before provider I/O. Uncertain outcomes
  retain their reservation and staged bytes. Object identity, receipt, completed
  grant and any enabled outbox event must commit atomically after verification.
- Conditional transfer transitions that prevent double completion and redemption
  while preserving cleanup of cancelled or detached I/O. Local stage ownership
  must remain valid until that I/O ends. Provider create-only enforcement remains
  required, independently of the metadata backend.
- Retention that releases quota only after confirmed exact-version deletion,
  and event leases and acknowledgements that preserve replay-safe delivery.
  Provider I/O must not hold database transactions open.
- An offline, validated migration preserving policy identity, cursor key,
  grants, intents, object versions, receipts, events and local stage references.
  Reconcile accounting before activation and prevent old JSON writers from
  restarting against stale state. Never discard an unresolved publication.
- Recovery and concurrency qualification for crashes around intent, provider
  write and receipt commit, quota admission, completion, redemption, retention
  and event acknowledgement. Measure latency and record-access growth as the
  ledger grows, including mixed read traffic and readiness under publication load.

Redis, a fully independent capability matrix and multi-replica operation are
separate work. PostgreSQL metadata alone does not make local staged bytes
available on another host or fence a stale worker's provider writes. Cross-host
staging, ownership and failure qualification are required before claiming HA.

## Retention

Retention rules contain `storage_id`, `prefix_pattern` and `seconds`. A `*`
matches one complete path segment. Matching prefixes include descendants. Age
starts at each artifact's committed timestamp. When rules overlap, the earliest
deadline wins. This is object-age retention under run prefixes, not a run-state
database or an interpretation of an opaque run ID.

Physical retention requires bucket versioning. Startup performs a private,
bounded create/stat/exact-version-delete probe and refuses an unversioned
retention backend. MinIO's conditional DELETE behavior cannot be assumed to
match S3's If-Match semantics, so ETag-only deletion is deliberately unsupported.
See the [provider qualification contract](hosted-presigned-provider-profile.md).

At the logical deadline, new reads, metadata results and delivery capabilities
stop exposing the object. Issued capabilities are clamped to that deadline.
Cleanup persists a deletion claim and deletes the exact stored version. Quota
is released only after physical deletion is confirmed. A backend outage can
delay deletion and quota recovery, but cannot extend logical access. Repeating
the deletion after a crash is safe. Exact-version deletion also invalidates a
URL bound to that version. Previously accepted S3 streams can still finish.

## Publish events

`events.mode: "webhook"` requires shared state and a fixed HTTPS `endpoint`.
An optional `bearer_token` uses the same file/environment secret references as
other hosted credentials. Redirects and environment HTTP proxies are disabled.
Only the operator chooses the destination. Event delivery does not publish a
file to an arbitrary request-selected URL.

The JSON payload has this structure:

```json
{
  "schema_version": 1,
  "event_id": "e136cd7f-a56a-4c36-a99b-e9b6d5f68634",
  "event_type": "artifact.published",
  "published_at": 1796025600,
  "object": {
    "storage_id": "hosted-artifacts",
    "path": "tenants/alpha/users/u1/agents/a1/runs/r1/report.txt",
    "size_bytes": 5,
    "sha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
  }
}
```

The receiver must authenticate the service, authorize any subsequent UI lookup
and deduplicate by `event_id`. A lost acknowledgement can cause the same event
to be delivered again. Leased attempts prevent two replicas sending one attempt
concurrently, and attempt counts survive restart. Retry delay grows up to a
five-minute cap. Maximum attempts is configurable from 1 to 16, default 8.
Exhausted events remain in the private outbox for 24 hours after failure for
operator inspection, then expire. Delivered events likewise expire 24 hours
after acknowledgement. Pending or retryable events are not dropped by age.
Publication receipts have their own 24-hour lifetime from completion.

Exhausted outbox entries count toward the fixed limit during that inspection
window and can temporarily block new uploads. Notifications are optional. Enable
them with receiver monitoring, and collect failure diagnostics before they age
out. Bounded retries do not guarantee that a failing receiver will get every
notification. The platform must be able to query the published artifact state.

## Reproducible acceptance

`scripts/qualify-hosted-shared.py` exercises two actual service processes behind
one TLS gateway, cross-replica cursor continuation after restart, upload and
download ownership, partial-upload crash recovery, simultaneous completion,
committed quotas, a killed publisher after S3 writes, retention during deletion
outage and durable webhook retries. The S3 emulator in this test validates
state-machine behavior. Actual signature constraints are separately exercised
against the pinned provider by `scripts/qualify-hosted-presign.py`. Both service
processes use one host and a local temporary directory. This is regression
evidence for state transitions and concurrency, not production NFS or multi-node
qualification.

The [private deployment guide](hosted-private-deployment.md) covers image
digests, CA trust, shared volumes and egress isolation. A customer's CNI, CSI,
private registry and S3 deployment still need their own installation acceptance.
