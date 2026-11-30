# Durable hosted state, quotas, retention and publish events

[ADR 0015](adr/0015-hosted-platform-completion.md) accepts this opt-in extension.
The [complete S3 configuration](../deploy/hosted/example-shared-s3.json) combines
one trusted platform identity, tenant-prefix quotas, run-artifact retention and
publish events. Proxy delivery remains its default. This is artifact publication
and coordination, not the platform's mutable agent workspace.

## Deployment contract

`state.mode: "shared_filesystem"` requires a dedicated, existing, canonical
absolute directory owned by the service UID, with mode 0700. Every replica must
mount the same directory. Filesystem advisory locks, atomic rename and file and
directory fsync must work coherently across those replicas. Independent volumes,
object-store FUSE and an unqualified shared mount do not meet this contract.
Shared mode supports S3 artifact storage. Local artifact storage retains the
existing single-process mode when state is omitted or disabled.

The implementation serializes durable mutations and publication through one
cross-process lock. It favors simple, reviewable recovery over write-throughput
scaling. Contending operations can return `unavailable` after a bounded lock
wait. HTTP request concurrency limits remain per replica. Transfer reservations
and local staged-byte limits are shared across replicas.

The service fingerprints state-relevant storage, identity, grant, delivery,
quota and event configuration. A replica with different policy fails startup.
Changing those policies requires a coordinated, reviewed state migration and
restart. Changing only the local listen address does not change authority.
The cursor encryption key is random, private, persisted once and passed
explicitly to the listing codec. Desktop callers retain their original codec.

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
still retain the coordination lock until its OS operation finishes.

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
Exhausted events remain in the private outbox for operator inspection. Delivered
events and publication receipts expire after 24 hours.

The manifest is bounded to 32 MiB, 32,768 committed objects and 4,096 entries in
each transient collection. Exhausted outbox entries count toward that bound.
Admission fails closed when capacity is exhausted. This implementation requires
an operational retention and outbox-management plan before a large deployment.
It does not silently drop undelivered events to make room.

## Reproducible acceptance

`scripts/qualify-hosted-shared.py` exercises two actual service processes behind
one TLS gateway, cross-replica cursor continuation after restart, upload and
download ownership, partial-upload crash recovery, simultaneous completion,
committed quotas, a killed publisher after S3 writes, retention during deletion
outage and durable webhook retries. The S3 emulator in this test validates
state-machine behavior. Actual signature constraints are separately exercised
against the pinned provider by `scripts/qualify-hosted-presign.py`.

The [private deployment guide](hosted-private-deployment.md) covers image
digests, CA trust, shared volumes and egress isolation. A customer's CNI, CSI,
private registry and S3 deployment still need their own installation acceptance.
