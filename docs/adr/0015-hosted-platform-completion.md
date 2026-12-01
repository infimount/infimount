# ADR 0015: Durable hosted platform transfers and operations

## Status

Accepted for implementation on 2026-11-30 after the maintainer instructed us to
complete the remaining requirements in issue #266 and prepare them for another
agent's independent review and testing. This authorizes implementation of the
corrected H1, H2, H4 and H6–H9 contracts below. H3 and the H5(b) decision remain
as recorded in ADR 0014. Implementation approval does not claim qualification of
an external deployment or authorize publishing a release.

Review boundary: the supported deployment remains one replica, including with
durable state enabled. H7's local multi-process tests do not establish safe
production multi-replica operation. Distributed fencing and cross-node lock-loss
qualification are deferred. The deployment renderer enforces this boundary.

## Decisions

### Direct delivery and sandbox uploads

Proxy delivery remains the default. Operator-enabled S3 delivery signs forced
attachment disposition, octet-stream type and no-store response headers. A
URL-only result must bind a real non-null version ID. ETag binding requires an
explicit programmatic method/URL/headers contract. A browser redirect cannot
supply those headers, so unsupported URL-only requests fall back to proxy.
TTL is bounded by configuration, provider limits and the issuing token's expiry.
URLs are reusable bearer capabilities and are never persisted in state or logs.
Expiry prevents new requests, but cannot terminate an S3 request already accepted.

Presigned uploads require explicit provider qualification and durable state.
They target an unguessable private staging key, with signed exact Content-Length,
SHA-256 checksum and If-None-Match preconditions. Publication still verifies
immutable locally staged bytes and uses atomic create-only destination writes.
An abandoned or completed stage remains sealed until the PUT expires. Repeated
cleanup also handles writes that began before expiry and finished afterward.
No caller can address the staging namespace through ordinary storage tools.

Version-bound delivery guarantees exact bytes, not revocation by a current-key
delete marker. Service retention deletes the exact published version. External
operators must delete that version or deny backend access to revoke a live link.
TTL-only links to mutable keys are not supported by this contract.

### Service identity

The existing strict RFC 9068 verifier remains the default. Explicit service
profiles pin subject and client to an operator-selected tenant under the already
pinned issuer. The Keycloak profile additionally distinguishes signed Bearer
access tokens from ID tokens. Signature, algorithm, audience, time and scope
validation remain mandatory. Missing tenant claims may be mapped only for the
listed identity. Conflicting tenant claims fail closed. Real-provider evidence
must come from a controlled client-credentials exchange, not a handwritten JWT.
Listed Keycloak service accounts must not permit legacy token exchange or
impersonation that can mint the same trusted subject/client identity.

### Shared state, accounting and recovery

The first shared-state backend is a dedicated private POSIX filesystem with
coherent cross-process advisory locks, atomic rename and working fsync. All
replicas mount the same state and staging volume. S3 remains the artifact store.
This is a bounded, serialized coordination design for modest deployments. The
current filesystem backend has no fencing against a stale writer after lock
loss, so production deployment stays on one replica. A filesystem without the
required semantics is unsupported. Shared state remains usable on one replica
for durable transfers, accounting and recovery.

Reservations, transfer stages, cursors, committed usage, publication receipts and
event delivery attempts survive process restarts. All replicas must use matching
storage and policy configuration. Corrupt state or a configuration mismatch fails
closed. Audit-only attribution policy is excluded from the fingerprint, while
storage, authority and resource limits remain pinned. Existing state migrates
from the legacy fingerprint only when the upgraded executable first starts with
unchanged configuration. Operator quota prefixes are the tenant accounting
boundary. Attribution never selects that boundary. Overlapping quotas all apply.
Reservation precedes staging, and publication converts the reservation to
committed byte/object usage in the same durable transaction that creates the event.

The global manifest lock covers metadata transitions. Transfer I/O and
publication retain a per-transfer stage inode lock, including in detached
workers, without retaining the global lock.

Managed prefixes must be empty when shared accounting is first enabled. Existing
data requires an explicit inventory migration before enabling enforcement.
Operators must not write or delete objects behind the managed namespace, because
untracked external changes invalidate accounting and publication recovery.

A durable publication intent is written only after authority and immutable bytes
have been verified. An interrupted publication keeps its reservation and bytes.
Recovery reconciles the destination or retries the same create-only publication.
It never frees an uncertain publication's quota and starts a second publication
for that path. Completing an already accepted durable intent is recovery of the
same operation. Expiry prevents acceptance of a new operation. Published receipts
make retries idempotent and event identities stable.

### Retention and notifications

Retention is an operator policy over managed prefixes. Logical deadlines,
physical deletion and backend lifecycle cleanup are separate. New delivery
capabilities cannot outlive a known logical deadline. Deletion claims survive
restarts, and committed usage is released only after deletion is confirmed.
Versioned S3 cleanup removes the exact managed version, rather than only adding
a delete marker.

Publish notifications use a fixed operator-configured HTTPS destination with
optional bearer authentication. Durable event IDs, bounded retries and no
redirects allow repeated delivery of the same event. Receivers deduplicate by
event ID. Exhausted events remain visible in durable state for 24 hours after
failure, then expire so a failed optional receiver cannot permanently exhaust
publication capacity. Pending or retryable events do not expire by age. The
platform must tolerate missing notifications and query publication state when
needed. No URL, storage credential or OAuth token enters an event payload.

### On-premises deployment

Deployment uses a digest-pinned private image, explicit private CA trust, private
issuer/JWKS and S3 endpoints, and default-deny egress with operator-selected
internal exceptions. All executable and package downloads happen at build or
installation preparation time. Runtime needs no public network access. Browser
presigning requires browser-reachable S3 with trusted TLS. Proxy remains the
fallback when that condition is absent.

## Acceptance

Qualify actual provider tokens, signed request constraints, exact-version reads,
create-only publication and replay protection. Exercise two service processes,
cross-replica paging and upload completion, restart recovery, concurrent tenant
reservations, quota exhaustion, retention, and stable retried event IDs. Run the
actual executable with private-CA issuer and S3 while external egress is blocked.
Keep all existing hosted and desktop regression gates. Record exact evidence and
remaining deployment limitations in the implementation PR for independent review.
