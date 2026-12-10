# Hosted presigned provider profile

Presigned delivery is an optional hosted-service transport. The platform still
authenticates its users, constructs their run paths and authorizes each request.
Infimount checks the service principal, scopes, grants and storage policy before
issuing a capability. Desktop storage browsing is independent of this feature.

## Conditional-create startup check

All hosted S3 publications, including proxy uploads, require the actual provider
to enforce `If-None-Match: *`. The S3 client's capability flag alone does not
prove that the configured bucket honors it. Before serving requests, Infimount
runs one check per writable S3 storage, deduplicating its create grants:

1. Conditionally create a small object at a fresh private staging key.
2. Repeat the conditional create with different bytes and require a conflict.
3. Read back the first payload to verify it was not changed.
4. List and delete only that exact key's versions and delete markers, then
   verify that no versions or current object remain.

The check has a 15-second deadline and a separate 10-second cleanup deadline per
storage. It uses several dependent requests and is not a single round trip.
Cleanup is attempted even after rejection or timeout. Failure of the check,
version listing or cleanup refuses startup. There is no warning-only exception
for a configured ledger: an existence check and a reservation cannot replace
atomic provider writes during a race or publication recovery. The static
configuration-only `check` command does not contact storage.

Storage with no create grants, a read-only record, or a disabled/unexposed record
is not write-probed. There is no override that permits writes to an unqualified
provider. This check does not require bucket versioning by itself, but cleanup
must support listing versions and exact-version deletion when versions exist.

In addition to normal artifact permissions, the service credentials need read,
conditional write and cleanup access under `.infimount-hosted-staging/`. For AWS
general-purpose buckets, allow `s3:ListBucket` and `s3:ListBucketVersions` for that
prefix, and `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and
`s3:DeleteObjectVersion` on its objects. Listing versions requires the distinct
[`ListBucketVersions` permission](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectVersions.html).
Cleanup preserves literal `null` version IDs and does not fall back to a bare
delete when listing is denied. A bare delete can leave older versions behind or
add a delete marker in a versioned or suspended bucket. See
[S3 deletion semantics](https://docs.aws.amazon.com/AmazonS3/latest/API/API_DeleteObject.html).
An object-lock policy that prevents removal of the probe also prevents startup.

Probe keys carry a future expiry and are outside granted artifact namespaces.
Configure private-prefix lifecycle cleanup for a process crash or a write that
finishes after a timeout. The ordinary stage sweep can also reclaim expired
probes when presigned uploads or retention enable that maintenance. Memory state
and shared state without those features do not run that sweep. Startup does not
alter bucket policies or lifecycle rules.

This is a conditional-PUT sanity check, not full provider qualification. It
does not establish multipart completion atomicity, concurrent-write behavior,
signed-header enforcement or distributed failure semantics. Keep the large
upload, concurrency and presigned negative controls against the intended
provider version. A failed startup check is not a passing qualification result.

## Explicit activation and provider qualification

The default remains authenticated proxy delivery. A configured S3 provider may
use this delivery section after its conformance checks pass:

```json
{
  "delivery": {
    "mode": "presigned",
    "max_ttl_seconds": 300,
    "uploads": true,
    "provider_qualified": true
  }
}
```

This is a configuration section, not a complete service configuration. Use it
with the explicit storage, OAuth, grants and limits described in the
[hosted service guide](hosted-artifact-service.md). Presigned uploads also require
the configured shared filesystem state store. Without durable grant records,
reservations and cleanup, upload issuance is rejected during configuration
validation.

`provider_qualified` is an operator assertion backed by a provider conformance
run. It is not automatic discovery or a compatibility guarantee for every
S3-compatible server. The TTL is bounded to 1–900 seconds and is also limited by
the token, transfer and applicable retention deadlines. Signing output is checked
against its absolute deadline to avoid extending authority across a clock-second
boundary.

The repository's real-provider qualification uses the maintained MinIO fork
[Silo `RELEASE.2026-11-12T00-00-00Z`](https://github.com/pgsty/silo/releases/tag/RELEASE.2026-11-12T00-00-00Z),
from source commit `44e848fedf8cec3d8c0da4b1aa8422390a2b7a8b`.
CI verifies the Linux amd64 release archive's SHA-256
`378adce81515d31d48d8ac9b79effc62980e964c470fb06cc3ee8984786c2f4d`
and the extracted executable's SHA-256
`6d1a049d7d0ba547d9ab9901718e3d3adb6013268a03b39337a70b03e99d9714`.
The harness independently checks that executable digest before starting it.

Old upstream MinIO releases are **not qualified for presigned uploads**. They
accept unsigned extra `x-amz-*` headers, which can change a PUT into CopyObject
and expand the capability beyond the signed operation. The Silo profile includes
the provider-side fix. The harness requires the actual provider to reject
unsigned copy-source, metadata and tagging headers, preserving the private
source and creating neither a stage version nor a published destination. Its
forwarding fixture does not enforce these checks for the provider. See the
[upstream defect advisory](https://github.com/chainguard-forks/minio/security/advisories/GHSA-48rv-pgqh-mhjg)
and [Silo security fixes](https://silo.pgsty.com/about/security-advisories/).

This is a disposable loopback qualification profile. Passing it does not
establish live AWS compatibility, other provider releases, distributed
object-store failure behavior or the operator's production deployment. Run the
same negative controls against the intended deployment before asserting
qualification there. Providers that cannot meet them must keep proxy uploads.
Moto remains useful for state-machine testing but does not establish SigV4,
signed-header, expiry or checksum enforcement.

## Download contracts

| Requested mode | Result |
| --- | --- |
| Omitted, with proxy configuration | Existing authenticated, single-use proxy grant. |
| Omitted, with presigned configuration | A version-bound S3 GET URL when the object has a real version ID. Otherwise an authenticated proxy grant. |
| `proxy` | Authenticated proxy, including when presigning is enabled. |
| `presigned` | Browser-compatible version-bound GET, with proxy fallback when version binding is unavailable. |
| `presigned_headers` | Version-bound GET when possible, otherwise a programmatic GET with a signed `If-Match` header. |

A real version ID is nonempty and differs from the mutable S3 `null` version.
The response identifies the selected delivery and binding. A presigned response
contains the method, URL and required headers. Never discard required headers or
turn a header-bound response into an ordinary browser redirect. Browser anchors
and redirects cannot attach the required `If-Match` header. Such clients use a
version-bound URL or the proxy fallback.

Every presigned GET signs these response overrides:

- `Content-Disposition: attachment`
- `Content-Type: application/octet-stream`
- `Cache-Control: private, no-store`

HTML and SVG therefore remain downloads, regardless of stored content type.
Inline active-content preview is not enabled by this profile. A gateway should
store the stable object reference in run history and obtain a fresh capability
when the user requests the file. Do not store URLs in chat, model context or logs.

**Exact-version delivery preserves exact bytes, not current-key revocation.**
Overwriting a key or creating an S3 delete marker does not remove an older
version. Its URL can still retrieve those old bytes until capability expiry or
exact-version removal. Header-bound ETag delivery fails when the current key's
ETag changes. See [S3 GetObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html)
and [version deletion](https://docs.aws.amazon.com/AmazonS3/latest/userguide/DeletingObjectVersions.html).

Presigned URLs are reusable bearer capabilities. S3 checks expiry when a request
begins. A request accepted before expiry may continue afterward, and provider
credential revocation can stop new requests earlier. Infimount records issuance,
including the verified principal, accepted `acting_for`, hashed path and TTL.
It cannot observe every direct S3 redemption. Provider access audit remains a
separate operator responsibility. See [S3 presigned URL behavior](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html).

## Sandbox upload contract

`create_upload` uses the configured default or an explicit `mode` of `proxy` or
`presigned`. A presigned PUT targets a server-generated object under the private
`.infimount-hosted-staging/` namespace. It never targets the published artifact.
The URL signs an exact `Content-Length`, the SHA-256 checksum header,
`Content-Type: application/octet-stream` and `If-None-Match: *`. Changing the key,
length or signed headers invalidates the signature. The provider must reject a
body that does not match the signed checksum. These semantics are covered by
[S3 PutObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html).

The sandbox sends only the returned method, URL, headers and raw bytes. It
receives neither the platform OAuth token nor storage credentials. Publication
still requires an authenticated `complete_upload` from the owning service
identity. Completion reads the staged version or ETag conditionally, verifies
the exact length and SHA-256 into an immutable private local stage, and performs
atomic create-only publication. Changing the remote stage afterward cannot
change the already verified publication source. An existing destination wins
the race and is never overwritten.

A staged object is retained until the PUT capability expires. Abort seals an
unused staging key with a private tombstone. Deleting it before expiry would
make its create-only PUT usable again. Stage keys encode their expiry, and
periodic cleanup enumerates expired versions and delete markers independently
of live grant records. This also reclaims a slow upload that was accepted before
expiry but completed after an earlier cleanup pass. Such late bytes cannot
publish because their grant is expired. Physical cleanup is eventual and
depends on provider availability.

Local staging reservations are released after abort or completion, while the
remote stage can remain. The configured staging-byte budgets therefore do not
cap total temporary S3 usage. Provision and monitor that capacity separately,
bound capability issuance in the trusted gateway, and configure private-prefix
lifecycle cleanup as recovery. See the [shared-state capacity contract](hosted-shared-state.md).

## Retention and deployment requirements

Service-managed physical retention requires bucket versioning. Before accepting
requests, the service creates a fresh zero-byte object in its private staging
namespace, requires a non-null version ID, deletes that exact version and verifies
its removal. Cleanup of the probe is bounded. A crash can leave a zero-byte probe
for the ordinary expiry sweep to remove.

Published object retention records the exact version, denies logical access at
expiry, removes that version and releases committed quota only after deletion
is confirmed. ETag-only deletion fails closed. This is deliberate because some
S3-compatible providers, including older MinIO releases, ignore conditional
DELETE headers. See the [MinIO conditional-delete issue](https://github.com/minio/minio/issues/21677).
An unversioned bucket can still use authenticated proxy, explicit header-bound
GETs, and shared quotas without service-managed retention.

The operator must preserve the qualified provider configuration, the exclusive
managed namespaces and the service's required permissions. These include version
reads/deletes and version listing for cleanup, in addition to ordinary reads and
conditional writes. Configure private-prefix lifecycle cleanup as additional
recovery, not as evidence of a precise access deadline.

Both staging and artifact prefixes must reject anonymous reads and writes. A
reserved prefix name alone does not provide storage privacy. Keep the bucket
private and deny public ACLs or policies. For AWS, use
[S3 Block Public Access](https://docs.aws.amazon.com/AmazonS3/latest/userguide/access-control-block-public-access.html).
The qualification harness checks that removing the signed query cannot read or
write a staged object. The service does not modify bucket access policies.

Presigned endpoints must be reachable by the consuming browser or sandbox and
have a TLS chain trusted by that consumer. A private issuer and a private S3 CA
are supported independently of public egress. When clients cannot reach S3,
select authenticated proxy delivery. No runtime component downloads a provider
binary or SDK.

## Reproducing the real-provider gate

Supply the exact pinned Silo executable and the built production service:

```bash
cargo +1.94.0 build -p infimount_hosted --locked
python scripts/qualify-hosted-presign.py \
  --binary target/debug/infimount-hosted \
  --provider-binary /tmp/infimount-silo-20261112 \
  --report presign-provider-acceptance.json
```

The harness verifies the binary digest before execution, creates a temporary
private CA and verifies TLS for both issuer and S3. It checks version and ETag
semantics, response headers, replay, expiry, signed-header tampering, corrupt
payloads, publication conflicts, stage mutation before verification and at the
final publication boundary, abort, late cleanup, retention and audit redaction.
A private-CA TLS forwarding fixture preserves provider signature validation and
changes the remote stage only after the accepted publication intent is durable.
The artifact must still contain the verified original bytes. Its JSON receipt
identifies the provider release and the scenario groups actually passed. A failed
or environment-blocked run is not a passing provider qualification.
