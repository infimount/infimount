# Platform-owned authorization: issue #266 implementation review

## Follow-up disposition

After the first increment merged, the maintainer instructed completion of the
remaining slice before independent review. [ADR 0015](../adr/0015-hosted-platform-completion.md)
accepts corrected H1/H2/H4/H6–H9 contracts. Their implementation, qualification
entry points and boundaries are summarized in the
[hosted service guide](../hosted-artifact-service.md#trusted-platform-extensions).
The original findings below remain the rationale for those corrections. They
are not a claim that the later implementation is absent or already released.

## Original first-increment review

Reviewed on 2026-11-30 against main
`a99ec74f91ac5528f32b78f281c4ad44deb62cd4` and
[issue #266](https://github.com/infimount/infimount/issues/266), updated at
2026-11-30 06:35 UTC. This review narrows the issue into an implementable first
increment. It does not claim the entire proposed platform has been delivered.

[ADR 0014](../adr/0014-trusted-platform-attribution.md) records acceptance of H3
trusted service attribution and H5(b), runtime-owned mutable working files. The
existing authenticated proxy, including a platform login followed by a server-side
OAuth relay, already supplies artifact delivery. Presigned S3 URLs are an optional
transport optimization, not a prerequisite for this increment.

## First increment and responsibility boundary

| Responsibility | Owner |
| --- | --- |
| Human login, ownership, sharing and scheduled workflow owner | Platform gateway |
| Canonical run root from verified opaque IDs | Platform gateway |
| Mutable working files and durable cross-run checkpoints | Platform/runtime |
| Sandbox isolation and credential-free input/output transfer | Platform sandbox adapter |
| Scope, static grant, storage policy and capability intersection | Infimount hosted |
| Verified create-only artifact publication and authenticated redemption | Infimount hosted |
| Verified service identity plus bounded platform attribution in audit | Infimount hosted |

One service identity with access to `tenants/` can access multiple tenant
prefixes. Infimount cannot independently prove the end-user ownership claimed by
the platform. `acting_for` must remain outside authorization, path selection,
tenant mapping, transfer ownership and quota keys. Otherwise changing an audit
label could silently change authority or evade the service's resource budget.

H5(b) is a deliberate scope choice. Finished artifact storage does not itself
provide a mutable, durable workspace. The platform must select its working store
and persist or checkpoint it if a later run must continue editing earlier work.
No complete `deepagents` backend adapter is claimed by this increment.

## Requirement disposition

| Item | Disposition | Required correction or next evidence |
| --- | --- | --- |
| H1, presigned downloads | Separate delivery contract | Choose exact-version bearer delivery with its revocation limits, or authenticated proxy with redemption-time checks. Qualify signed response headers and browser behavior. |
| H2, sandbox presigned PUT | Separate upload contract | Use private, bounded staging and immutable verified source bytes, then atomic create-only publication. Qualify provider enforcement and late/replayed uploads. |
| H3, trusted attribution | Accepted first implementation | Full service-identity allowlist, bounded canonical reference, immutable transfer attribution, audit redaction and unchanged storage authority. |
| H4, service-token profile | Provider qualification remains open | A tenant pin alone does not address token type, client claim or missing `jti`. Qualify a complete issuer-specific profile using a controlled provider. |
| H5, mutable workspace | Choose (b) | Platform-owned mutable scratch/checkpoints, explicit immutable artifact publication. |
| H6, retention and committed quotas | Separate accounting contract | Atomic reservations, committed accounting, deletion recovery and exact-version retention/revocation semantics. |
| H7, multiple replicas | Remain single replica | Portable staged bytes, atomic claims/publication, fencing, replay handling, global reservations and restart recovery are all required. |
| H8, on-premises qualification | Extend existing evidence separately | Actual operations with private-CA S3 and issuer together, with external egress denied. Existing offline configuration checks are insufficient. |
| H9, change events | Later independent increment | Durable event identity, retry bounds, destination authority and duplicate handling. |

## Presigned delivery corrections

**Exact bytes and current-key revocation are different guarantees.** S3 can read
a specific `versionId`. A simple delete in a versioned bucket adds a delete
marker and preserves earlier versions. An old version-bound URL can therefore
continue serving the previously authorized bytes after an overwrite or ordinary
delete. Revocation by deletion must remove the exact referenced version, or use
an applicable backend denial. It cannot be promised merely from deleting the
current key. See [GetObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html)
and [deleting object versions](https://docs.aws.amazon.com/AmazonS3/latest/userguide/DeletingObjectVersions.html).

`If-Match` is a request header. A normal browser redirect or anchor cannot attach
an arbitrary presigner-required header. URL-only browser delivery therefore
needs a qualified query-bound version, while a programmatic header-based mode
needs an explicit method/URL/headers contract and compatible browser CORS.
An unsupported backend must use the existing proxy, rather than claim exact
bytes from a TTL-only URL to a mutable key.

Presigned URLs are bearer capabilities and may be reused until their effective
expiry. S3 evaluates expiry when a request begins, so an accepted download may
continue afterward. Signing credentials can expire or be revoked earlier than
the requested TTL. The contract should say that new requests fail after expiry,
not that every in-flight byte stops at that instant. The issue's exclusion of
"anonymous public links" must distinguish public ACLs and unbounded sharing
from the short-lived bearer access it proposes. See
[AWS presigned URL behavior](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html).

The desktop's native link path does not establish these hosted guarantees. It
uses ordinary OpenDAL `presign_read`; version pinning, forced attachment/type,
required-header handling and qualified provider bounds remain additional work.

## Presigned upload and retention corrections

A PUT to the final artifact key publishes before `complete_upload` can verify
the object. Presigned egress must instead target private staging. The service
must claim the transfer once, verify size and SHA-256 against immutable staged
bytes, then perform atomic create-only publication to the authorized destination.
An earlier existence check followed by an unconditional write is insufficient.

Presigned PUT reuse also permits a staging overwrite or recreation after
cleanup. Required acceptance includes a stage changed between verification and
publication, concurrent completion, missing signed headers, late uploads after
cleanup, crashes and abandoned stages. Providers that cannot enforce the needed
byte or integrity bounds must retain proxy upload.

S3 lifecycle cleanup is asynchronous. Current-version expiration in a versioned
bucket normally adds a delete marker and does not remove noncurrent versions.
Define logical expiry, physical cleanup and noncurrent-version retention
separately. Do not use a lifecycle rule as evidence of a precise access-revocation
deadline. See [S3 expiration semantics](https://docs.aws.amazon.com/AmazonS3/latest/userguide/lifecycle-expire-general-considerations.html).

Committed tenant quotas need atomic byte/object reservations before staging,
conversion to committed usage, and recovery after failure or deletion. Select
the quota tenant from a server-owned canonical namespace, never from `acting_for`.
Two independent current-usage checks do not prevent concurrent overcommit.

## Existing evidence and remaining qualification

The strict verifier already accepts `at+jwt` and `application/at+jwt` and requires
`client_id`, `jti` and the Infimount-specific `tenant_id`. H4 must address the whole
selected provider profile, preserving pinned issuer, audience, algorithm,
signature, time and scope checks. This review does not claim a live provider test.

The existing production harness exercises private-CA TLS for JWKS and platform/
collector traffic. Its S3 fixture uses loopback HTTP and native runtime image
tests use host networking. The separate network-disabled container check only
validates configuration. H8 therefore still needs private-CA S3 plus issuer
operations under an actual external-egress restriction.

The first H3 implementation adds Rust and production-process tests for trust
matching, canonical inputs, unchanged storage authorization and shared budgets,
concurrent request isolation, transfer attribution inheritance and mismatch
rejection, deferred body auditing, redaction and telemetry exclusion. Existing
desktop, dependency, integration and native artifact workflows remain required.
Qualification results belong in the implementation PR. No publication, deployment
or live-provider compatibility is inferred from source changes.
