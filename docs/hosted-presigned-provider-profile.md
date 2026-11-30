# Hosted presigned provider profile

Presigned delivery is an optional hosted-service transport. The platform still
authenticates its users, constructs their run paths and authorizes each request.
Infimount checks the service principal, scopes, grants and storage policy before
issuing a capability. Desktop storage browsing is independent of this feature.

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

The repository's real-provider qualification uses the official MinIO
`RELEASE.2025-09-07T16-13-09Z` executable, pinned to SHA-256
`7c5bd8512c6e966455b1d198209358b2d191c77a83ab377c4073281065fb855f`.
It is a disposable test fixture bound to loopback, not a recommended production
server version. Passing this gate establishes evidence for this exact tested
profile. It does not establish live AWS compatibility, every MinIO release, a
distributed object-store failure mode, or the operator's production deployment.
Run the same negative controls against the intended deployment before asserting
qualification there. Moto remains useful for state-machine testing but does not
establish SigV4, signed-header, expiry or checksum enforcement.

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

## Retention and deployment requirements

Service-managed physical retention requires bucket versioning. Before accepting
requests, the service creates a fresh zero-byte object in its private staging
namespace, requires a non-null version ID, deletes that exact version and verifies
its removal. Cleanup of the probe is bounded. A crash can leave a zero-byte probe
for the ordinary expiry sweep to remove.

Published object retention records the exact version, denies logical access at
expiry, removes that version and releases committed quota only after deletion
is confirmed. ETag-only deletion fails closed. This is deliberate because some
S3-compatible providers, including the pinned MinIO fixture, ignore conditional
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

Supply the exact pinned MinIO executable and the built production service:

```bash
cargo +1.94.0 build -p infimount_hosted --locked
python scripts/qualify-hosted-presign.py \
  --binary target/debug/infimount-hosted \
  --minio /tmp/infimount-minio-20250907 \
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
