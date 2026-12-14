# Hosted artifact service

Release status: included in the [v0.8.2-rc.1 source candidate](release-notes-0.8.2-rc.1.md),
prepared for automated qualification. v0.8.1 remains the stable release.

The candidate adds the optional `infimount-hosted` executable for an authenticated storage
data plane for agent platforms. It runs independently of the desktop browser and
its loopback MCP sidecar. The accepted scope is recorded in
[ADR 0012](adr/0012-hosted-artifact-data-plane.md) and the integration extension in
[ADR 0013](adr/0013-artifact-integrations-and-distribution.md).
Trusted service-client audit attribution and the platform-owned working-file
boundary are specified by [ADR 0014](adr/0014-trusted-platform-attribution.md).
The remaining trusted-platform slice is accepted by
[ADR 0015](adr/0015-hosted-platform-completion.md).

The opt-in [agent workspace extension](hosted-agent-workspaces.md), accepted in
[ADR 0016](adr/0016-scoped-agent-workspaces.md), adds editable files scoped by user
and agent through a separately authorized API. This guide describes the artifact
API, whose publication operations retain their create-only contract.

The supported deployment is one Linux replica with dedicated local storage or
S3-compatible storage. Optional [shared state](hosted-shared-state.md) adds durable
transfers, committed quotas, retention and publish events with S3. Its local
multi-process tests do not qualify production multi-replica operation or NFS
lock-loss recovery. [Presigned transfers](hosted-presigned-provider-profile.md)
are separately operator-enabled. The existing authenticated proxy remains
available. These changes do not enable the separate live-provider execution pilot.

## Trusted platform extensions

| Requirement | Contract and evidence entry point |
| --- | --- |
| H1, S3 delivery | Version-bound browser URLs, explicit signed-header ETag mode, safe attachment headers and proxy fallback |
| H2, sandbox output | Exact-length/checksum signed PUT into private staging, immutable verification and create-only publication |
| H3, attribution | Full verified service identity allowlist and immutable audit-only `acting_for` |
| H4, service tokens | Explicit RFC 9068 or Keycloak service profile, with real controlled Keycloak qualification |
| H5, artifact profile | Platform/runtime-owned working files and explicit artifact publication. The opt-in workspace extension is specified separately by ADR 0016 |
| H6, accounting | Atomic tenant-prefix admission and exact-version retention |
| H7, replicas | Durable POSIX state, portable cursors and recovery tested locally across processes. Production multi-replica support is deferred pending fencing and cross-node qualification |
| H8, private deployment | Digest-pinned renderer, CA trust, restricted NetworkPolicy and OS-isolated process qualification |
| H9, notifications | Durable event IDs, fixed HTTPS destination with optional bearer authentication, bounded retries and 24-hour terminal-event retention |

New standalone durable deployments can use [bundled SQLite](hosted-sqlite-state.md)
without an external database. PostgreSQL remains an optional backend with a
documented offline migration path. Existing omitted state stays disabled.
Both indexed backends leave publication-history count capacities unset by
default. Operators can enable explicit capacities or prefix quotas when their
policy requires them. Resource budgets for requests, transfers and staging
remain active.

Multiple agents, sessions and sandboxes can share one service. The workspace
profile adds durable editable files and revision conflict checks. The platform
continues to own end-user and agent authorization, sandbox orchestration and
conversation/graph checkpoints. Neither database backend currently enables
multiple service replicas.

See [SQLite state configuration](../deploy/hosted/example-sqlite-s3.json), the
[provider contract](hosted-presigned-provider-profile.md) and the
[private deployment guide](hosted-private-deployment.md) for exact prerequisites
and limits. Implementation and automated evidence do not substitute for the
independent review or a customer's installation acceptance.

```mermaid
flowchart TD
    A[Agent or platform client] --> B[Verify OAuth access token]
    B --> C[Intersect scopes, static grants and storage policy]
    C --> D[MCP metadata and small files]
    C --> E[Authenticated upload and download routes]
    D --> F[OpenDAL and confined core operations]
    E --> F
    F --> G[Dedicated filesystem or S3-compatible storage]
```

## Start explicitly

Build and validate from the repository root:

```bash
cargo build --locked -p infimount_hosted --release
target/release/infimount-hosted check --config deploy/hosted/example-local.json
target/release/infimount-hosted check --config deploy/hosted/example-s3.json
```

`check` validates the configuration schema and limits. It does not contact an
identity provider, resolve credentials, start a listener or test storage access.
`serve` loads the configured JWKS and storage authority before serving traffic:

```bash
target/release/infimount-hosted serve --config /etc/infimount/hosted.json
```

`INFIMOUNT_HOSTED_CONFIG` can supply the configuration path when `--config` is
omitted. The `serve` command is still mandatory. There is no implicit start,
desktop settings lookup, native keyring lookup or fallback to insecure HTTP auth.

The listener is plain HTTP behind a trusted TLS ingress. `public_url` must be the
canonical external HTTPS origin, for example `https://storage.example.com`.
The expected access-token audience is exactly that origin plus `/mcp`.
Non-loopback binding also requires `allow_non_loopback: true`.

Ingress must preserve the public Host header, reject direct untrusted access to
the backend, and terminate TLS. The application validates Host and accepts only
the configured public origin when an Origin header is supplied. Forwarded
identity headers are not authentication. The initial service does not enable
cross-origin browser access.

The container and Kubernetes examples can be prepared locally:

```bash
docker build -f deploy/hosted/Dockerfile -t infimount-hosted:local .
kubectl kustomize deploy/hosted
```

The manifests use one non-root replica, a read-only container root, bounded
temporary storage, a dedicated artifact volume and a ClusterIP service. They
do not create a public ingress or provision an identity provider. The image
must be available in the deployment's registry, and the trusted issuer, public
origin, TLS ingress and storage configuration must agree before deployment.
Rendering the manifests performs no cluster mutation.

The canonical release workflow qualifies native Linux amd64 and arm64 images,
then publishes a combined image at `ghcr.io/infimount/infimount-hosted:<release-tag>`.
The release's `hosted-image.json` contains the immutable image digest, both
platform digests and the exact source commit. Pin deployments to that digest.
The [distribution guide](artifact-distribution.md) explains verification and the
separate stable/prerelease tags. Source builds remain available without a registry.

Qualification includes starting the production executable and each native image,
then exercising real TLS/OAuth requests against a dedicated filesystem and a
disposable S3 emulator. The process harness covers exact artifact bytes, two-user
isolation, grant lifecycle, delegated platform login and telemetry. The offline
`check` command remains a configuration assertion only. See the
[acceptance review](artifact-acceptance-review.md) for the requirements matrix,
regressions and limits of this evidence.

If `public_url` changes, update the Host header in the startup, liveness and
readiness probes to match its authority. The sample NetworkPolicy permits
ingress from pods labeled `app.kubernetes.io/component: controller` in the
`ingress-nginx` namespace and DNS from pods labeled `k8s-app: kube-dns` in
`kube-system`. Update those selectors for the deployment's ingress controller
and DNS service.

## Explicit configuration and storage ownership

Complete examples are provided for
[a dedicated local root](../deploy/hosted/example-local.json) and
[S3-compatible storage](../deploy/hosted/example-s3.json).
Their example domains, subjects and bucket describe a deployment configuration,
not provisioned resources. Use the issuer, audience, JWKS endpoint and subjects
registered for the deployment.

Both examples implement this fixed mapping:

| Verified subject | Verified tenant | Verified client | Storage path prefix |
| --- | --- | --- | --- |
| `alice` | `alpha` | `artifact-agent` | `/Artifacts/tenants/alpha/users/alice` |
| `bob` | `beta` | `artifact-agent` | `/Artifacts/tenants/beta/users/bob` |

The tenant and subject are matched against those records. Claim values are never
interpolated into paths. Prefixes must already be canonical. Empty prefixes,
dot segments, backslashes, percent escapes, control characters and private
staging directories are rejected. Unicode path segments are supported.

Effective authority requires all three conditions:

1. The verified token carries the operation's scope.
2. A configured grant matches issuer, subject, tenant and configured client.
3. The storage record is enabled and exposed, and its path policy allows the operation.

Storage policy defaults to `none` in the examples. Only the two explicit prefixes
allow read/write access. Their rules explicitly allow unattended create and
authenticated download operations. A policy requiring confirmation fails closed.
This service has no approval inbox and cannot approve its own request. Overwrite,
delete, move, administration and publication into desktop source storage are absent.

Local storage requires `dedicated_local: true` and an absolute operator-owned
directory. It must not be a user's home directory or a shared writable mount.
Linux descriptor-based traversal rejects symbolic-link escape and pins directories
and files used by OpenDAL. Publication uses atomic create-only behavior. A string
prefix or an ordinary OpenDAL filesystem root alone is not the confinement boundary.

S3 credentials are explicit references, for example:

```json
{
  "accessKeyId": {
    "kind": "file",
    "path": "/run/secrets/infimount/access-key"
  },
  "secretAccessKey": {
    "kind": "file",
    "path": "/run/secrets/infimount/secret-key"
  }
}
```

An environment reference has the form `{"kind":"env","name":"INFIMOUNT_S3_SECRET"}`.
Credential contents are resolved only into operator configuration. The input
configuration and public policy records retain references. Secret files are
limited to 64 KiB, terminal line endings are removed, and missing or malformed
values stop startup. Inline secrets, desktop `secret_ref` accounts and ambient
provider-credential discovery are rejected. The initial S3 configuration requires
explicit access-key and secret-key references, a region and an endpoint. Hosted
operator construction disables ambient configuration and instance metadata
loading. Bucket selection comes from `bucket` or `bucketName`. A separate S3
`root` field is rejected because it would not constrain the operator's namespace.
Remote S3 endpoints require HTTPS. HTTP is accepted only for a loopback fixture
endpoint.

The configuration file is bounded to 1 MiB. Unknown fields, duplicate storage
identities, duplicate grants, unsupported backends and invalid policy versions
stop startup. Configuration is immutable during a process lifetime. Apply policy
changes by replacing trusted configuration and restarting. In default memory
mode, restart invalidates cursors and transfer grants. Shared mode preserves
them and requires a coordinated policy migration when its stored configuration
fingerprint changes. Audit-only allowlist changes and indexed publication
capacities are excluded from the current fingerprint. Older stores require
the [fingerprint upgrade procedure](hosted-shared-state.md#policy-fingerprints-and-upgrades)
before changing historical custom capacities or audit-inclusive policy.

### Trusted platform attribution

A platform that authorizes its own users may call the service with one verified
service identity. To correlate its operations with an opaque platform user or
run reference, add the following section to a complete trusted configuration:

```json
{
  "audit": {
    "acting_for_clients": [
      {
        "issuer": "https://identity.example.com",
        "subject": "platform-service",
        "tenant": "platform",
        "client_id": "platform-gateway"
      }
    ]
  }
}
```

All four fields must match the verified token identity exactly. The issuer must
also match `auth.issuer`. This list does not add a storage grant or accept a
different token profile. Omitted `audit`, or an empty `acting_for_clients` list,
disables new attribution assertions on grant issuance and ordinary tool calls.
Previously accepted grant attribution remains immutable. Duplicate entries,
invalid identities and more than 1,024 entries fail configuration validation.
The 1 MiB total configuration bound still applies. Configuration changes take
effect on process restart.

Every hosted tool accepts optional `acting_for`, for example:

```json
{
  "name": "write_file",
  "arguments": {
    "path": "/Artifacts/tenants/t1/users/u1/agents/a1/runs/r1/report.md",
    "content": "Completed report",
    "acting_for": "user_7fc822"
  }
}
```

The value must contain 1–128 ASCII letters, digits, underscores or hyphens. It is
case-sensitive and is not trimmed or decoded. Use opaque references, never email
addresses, names, credentials or URLs. Explicit `null`, wrong JSON types,
whitespace, separators, percent escapes and overlong strings return
`invalid_request`. A new assertion from an unlisted identity returns `forbidden`.
Repeating a stored value on completion or abort follows the owned-grant
consistency check below. Rejected values are not echoed into errors or audit
records.

`acting_for` is a trusted platform assertion for audit correlation. It is not an
independently authenticated end user and never affects scopes, configured grants,
path policy, transfer ownership, cursors or resource budgets. A service account
that can reach several tenants retains that authority regardless of this field.
The platform must build roots from verified identity and enforce ownership and
sharing on every access. All of its users still share that service principal's
concurrency and staging budgets.

Upload and download grants retain the attribution recorded when they were issued.
Their authenticated PUT/GET and deferred streaming audit events recover it only
after ownership verification. `complete_upload` and `abort_upload` may omit
`acting_for` to inherit it, or repeat the same value. A different supplied value
returns `invalid_request` without consuming the grant. A grant created without
attribution cannot be relabeled at completion. Omission and exact repetition
remain supported after the service identity is removed from the audit allowlist.
Repeating the value checks consistency with the owned grant's immutable metadata
and does not assert new attribution. Current token scopes and grant ownership
are still required. Stored attribution is never exposed to another principal
or returned as part of transfer responses.

Structured operation audit events include `acting_for` beside the verified
principal fields. It is `null` when absent or when authentication, transport or
argument validation fails before trusted attribution is available. It is not
forwarded to a delegated issuer and never becomes a metrics label. Deployments
must protect and retain the audit stream as identity-bearing operational data.

In the artifact-only profile, the platform/runtime provides working-file storage
and publishes finished outputs through create-only writes or verified staged
uploads. Platforms that need Infimount-backed editable files can enable the
[agent workspace profile](hosted-agent-workspaces.md) and its qualified DeepAgents
adapter. Graph and conversation checkpoints remain separate. The original
[issue #266 review](proposals/platform-owned-authorization-review.md) records the
artifact boundary, and [ADR 0016](adr/0016-scoped-agent-workspaces.md) extends it
only for the explicitly enabled workspace API.

## OAuth access-token contract

By default the service verifies the
[RFC 9068 access-token profile](https://www.rfc-editor.org/rfc/rfc9068.html),
with RS256 as its initially supported asymmetric algorithm. It acts as the
resource server in the [MCP authorization model](https://modelcontextprotocol.io/specification/latest/basic/authorization).
The identity provider remains responsible for login, client registration, consent
and access-token issuance.

| Field | Requirement |
| --- | --- |
| Header `alg` | `RS256` only |
| Header `typ` | Access-token media type `at+jwt` or `application/at+jwt`, case insensitive |
| Header `kid` | Bounded identifier matching a configured JWKS signing key |
| `iss` | Exact configured issuer string |
| `aud` | Must include the exact configured `public_url` plus `/mcp` |
| `sub`, `client_id`, `jti` | Required bounded nonempty strings |
| `tenant_id` | Required private claim, matched to the configured grant's `tenant` |
| `iat`, `exp` | Integer times, valid order, bounded lifetime, and unexpired token |
| `nbf` | Checked when present |
| `scope` | Space-separated scopes, bounded in count and length |

An optional `auth.service_clients` list selects a complete profile for an exact
subject and client under the pinned issuer. Each entry contains `profile`,
`subject`, `client_id` and `tenant`. `profile: "rfc9068"` preserves the table's
token type and client claim requirements while allowing that identity's missing
tenant to be supplied by configuration. `profile: "keycloak"` requires JWT
header type, signed payload `typ: "Bearer"`, exact `sub` and `azp`, and consistent
`client_id` if present. It still requires `jti`, audience, time, signature and
scope checks. An explicit conflicting or null tenant claim is rejected.

The Keycloak profile is qualified using real client-credentials and ID tokens
from a disposable, private-CA Keycloak 26.8.2 server. Its harness is
`scripts/qualify-hosted-keycloak.py`. This establishes the controlled provider
profile, not the configuration of every external identity tenant. There is no
generic JWT compatibility fallback, and ID tokens remain invalid.

For listed Keycloak service accounts, **disable legacy token exchange and its
impersonation permissions**. The profile trusts the signed subject/client pair
to identify the service account. It cannot distinguish a client-credentials
token from an impersonation token carrying the same identity. Keep interactive
user subjects separate from the listed service-account subjects.

The default maximum token lifetime is one hour. Expiry has no grace period.
Issue time allows at most 30 seconds of clock skew into the future. ID tokens,
unsigned tokens, HMAC tokens, malformed registered claims, unrecognized critical
headers, embedded signing-key URLs and foreign audiences are rejected.

JWKS retrieval uses the explicit HTTPS URL from configuration, with redirects
disabled, a five-second timeout, a 64 KiB body limit and at most 32 RSA signing
signing keys selected from the bounded set. Duplicate key IDs or private key
material fail closed. Unsupported encryption keys are ignored, but the set must
contain a usable RS256 signing key. The default cache
lifetime is five minutes. Refresh is single-flight and rate limited, including
unknown-key requests. Background refresh keeps readiness independent of incoming
traffic. A failed refresh never extends expired keys.

There is no token-introspection or per-token revocation store. Revocation takes
effect through token expiry, signing-key refresh or a policy change followed by
restart. Deployments that require immediate centralized revocation need an
additional qualified authorization mechanism.

Every protected HTTP request carries `Authorization: Bearer` with a valid token.
The same subject, tenant, issuer and client must redeem their transfer grant.
A refreshed token may be used if it preserves that identity and still has the
required scopes. A token does not authorize other subjects' grants, cursors or paths.

Protected resource metadata is available at
`/.well-known/oauth-protected-resource/mcp`. Authentication failures advertise
that metadata location. The service does not expose an authorization server or
mint access tokens.

## MCP surface

`POST /mcp` uses stateless Streamable HTTP. There are no application sessions,
server-side conversations, transport-session IDs, subscriptions or administrative
tools. Each operation obtains its principal from the authenticated request.

| Tool | Arguments | Required scope |
| --- | --- | --- |
| `list_dir` | `path`, optional `limit` and `cursor` | `infimount:read` |
| `stat_path` | `path` | `infimount:read` |
| `read_file` | `path`, optional `offset` and `max_bytes` | `infimount:read` |
| `write_file` | `path`, `content`, optional `encoding` and `content_type` | `infimount:create` |
| `create_download` | `path`, optional `ttl_seconds` | `infimount:read` and `infimount:download` |
| `create_upload` | `path`, `size`, `sha256`, optional `content_type` and `ttl_seconds` | `infimount:create` |
| `complete_upload` | `id` | `infimount:create` |
| `abort_upload` | `id` | `infimount:create` |

All tool schemas reject unknown arguments. `overwrite`, `create_parents`,
`session_id` and caller-defined roots cannot widen this surface. All writes are
create-only. A conflicting destination remains unchanged.

Paths use the configured storage name, for example
`/Artifacts/tenants/alpha/users/alice/report.bin`. Directory listing is bounded
and continuation cursors are opaque, short-lived and bound to the principal,
path and configuration revision. Enumeration does not reveal another principal's
objects or the existence of their grants.

`read_file` returns base64 in `result.structuredContent.content`. Its text content
contains only a short summary and a pointer to the structured data, avoiding a
second copy of the binary payload. Hosted clients must read MCP structured
content, supported from protocol version 2025-06-18 onward.
`write_file` accepts UTF-8 by default or standard
padded base64 with `encoding: "base64"`. The inline limit applies to decoded
bytes and can be lowered by configuration. Optional `content_type` is persisted
only when the backend supports that metadata. An explicit type on local storage
is rejected before side effects. Omit it for local files.

For example, this tool call creates three exact binary bytes `ff 00 01`:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "tools/call",
  "params": {
    "name": "write_file",
    "arguments": {
      "path": "/Artifacts/tenants/alpha/users/alice/chart.bin",
      "content": "/wAB",
      "encoding": "base64"
    }
  }
}
```

## Streaming and artifact delivery

Large payloads use a separate authenticated byte path. They are not accumulated
as one base64 MCP argument.

### Proxy upload

1. Calculate the byte length and lowercase hexadecimal SHA-256 of the intended artifact.
2. Call `create_upload` with the exact path, `size` and `sha256`.
3. Read `upload_id` and `url` from the result. Send the raw bytes with `PUT` to
   that URL using the same authenticated identity.
4. The upload must return `state: "ready"`. Call `complete_upload` with
   `{"id": upload_id}` to verify and atomically create the final object.
5. Call `abort_upload` to discard a grant that will not be completed.

An upload grant is single use. Wrong length, wrong checksum, expiration,
disconnection, conflicting completion or loss of authority does not publish
partial bytes. There is no append, overwrite or multipart-resume contract in
default memory mode. Allocate a fresh grant after a failed transfer in that
mode. Shared mode also supports retrying an interrupted, unexpired upload from
byte zero and idempotent completion receipts. It never appends partial data.

With operator-enabled presigned upload, `create_upload` returns a private S3 PUT
URL and its required signed headers. The PUT does not use an Infimount token or
publish an artifact. `complete_upload` imports and verifies its immutable bytes
before publication. Explicit `mode: "proxy"` selects the authenticated path.
Use proxy uploads until the deployed provider passes the negative controls in
the [provider contract](hosted-presigned-provider-profile.md). The repository's
pinned Silo qualification does not qualify older upstream MinIO or a live AWS
deployment.

### Proxy download

Call `create_download` for an authorized path. It returns `download_id`, `url`,
`size_bytes`, `sha256`, `expires_seconds`, `requires_authorization: true` and
`single_use: true`. The server captures a verified private snapshot and rechecks
the object's identity and current authority before redemption.

The default delivery mode returns the direct authenticated service URL.
An optional [delegated link issuer](delegated-links.md) can supply a platform URL
on a separately pinned HTTPS origin. That response also contains `redeem_url`
on the hosted service's own origin. Send the storage OAuth token only to
`redeem_url`. Open the external platform URL using that platform's own session.
Delegation does not create anonymous storage authority or forward user tokens.

`GET /downloads/{id}` requires the same authenticated identity. There is no
backend redirect in this mode. An authenticated application
backend can fetch the bytes and relay them to its browser session. A plain
HTML link alone does not supply the required access token. Token values must
never be put in query strings.

Operator-enabled presigned mode returns an S3 bearer URL, method, required
headers and exact-object binding. It has `requires_authorization: false` and
`single_use: false`. No Infimount grant ID or content hash is promised in that
response. Clients retain the hash from publication if they require one.
Version-bound URL-only delivery supports a browser redirect. ETag-only delivery
requires explicit `mode: "presigned_headers"` and every returned header.
Otherwise the service falls back to the authenticated proxy. Explicit
`mode: "proxy"` remains available. The gateway must authorize the human before
issuance and keep bearer URLs out of stored chat, history and model context.

Download responses are attachments with `application/octet-stream`, `nosniff`,
`private, no-store` caching and a no-referrer policy. Stored MIME metadata does
not turn an artifact into active browser content. A single HTTP byte range is
supported, and redemption still consumes the grant. Obtain a new grant for a
second range or retry.

## Resource limits and operations

The budgets below bound work in flight and memory or staging use. They are not
daily query quotas, publication-history caps or estimates of production
throughput. SQLite and PostgreSQL impose no default object, receipt or event
count ceiling. Operators can separately configure those policies and tenant
quotas. The legacy JSON backend retains its documented
[accounting limits](hosted-shared-state.md#legacy-json-accounting-limits).

| Limit | Default |
| --- | --- |
| MCP JSON body | 6 MiB, enforced before JSON parsing |
| Inline decoded content | 4 MiB |
| One streamed transfer | 128 MiB, configurable within the staging budgets |
| Reserved transfer staging, all principals | 512 MiB |
| Reserved transfer staging, one principal | 128 MiB |
| Input processing chunk | 1 MiB configured, internally capped to a 64 KiB streaming buffer |
| Concurrent requests | 16 globally, 4 per principal |
| Live transfer grants | 256 globally, 16 per principal |
| Grant lifetime | 300 seconds, configurable up to 900 seconds, never beyond the issuing token's expiry |
| Request lifetime | 60 seconds, including streaming bodies |

Operators choose finite concurrency, streamed-transfer and staging budgets for
the resources they provision. These settings have no separate product ceiling.
Validation preserves principal/global ordering, signed database counter bounds
and the semaphore's representable permit count. A large transfer does not
allocate its declared size in memory. Inline content and MCP JSON remain bounded
because those operations materialize the complete value. Use streamed transfers
for larger files. Resource policies remain part of the durable-state fingerprint,
so changes to an initialized store require coordinated policy migration.

Capacity is reserved for inline writes and pending transfers, and remains held
while response bodies are streaming. Cancellation, completion and cleanup release
reservations.
Staging resides on private local storage even when the final backend is S3.
Provision writable temporary space with an explicit storage limit. Run as an
unprivileged user with a read-only container root filesystem and only the required
data, temporary and secret mounts.

S3 publication uses conditional create-only writes. At service startup, every
writable S3 storage is checked against its actual bucket: create a fresh private
probe, require a second conditional write to fail, verify the original bytes,
then remove and verify removal of the probe's exact versions. Startup fails if
the check or cleanup fails, including with shared state enabled. A ledger does
not replace the provider's atomic create primitive. Read-only storage is not
write-probed. This runs once per writable storage during startup, not on each
readiness request. See the [startup probe permissions and limits](hosted-presigned-provider-profile.md#conditional-create-startup-check).

When publication fails or a request is cancelled, the service retains request
capacity and staging quota for up to five seconds while aborting the multipart
writer. If abort fails or times
out, that storage stops accepting writes and fails readiness. Inspect the backend
for incomplete uploads and resolve the storage failure before restarting the
service. The service never deletes a destination after an ambiguous write result.

Configure a backend lifecycle rule that expires incomplete multipart uploads.
This is required as a backstop for process termination or a lost initiation
response, when the service cannot recover the upload ID needed to abort. The
request and staging limits alone do not impose committed quotas or retention.
Enable the optional [shared-state policies](hosted-shared-state.md) for those
controls. They reserve twice the artifact size for durable and working stages,
and require versioned S3 for physical retention. Independent backend lifecycle
rules remain a backstop for incomplete multipart uploads and operational cleanup.

`GET /health/live` is a cheap process liveness check. `GET /health/ready` uses cached,
bounded storage checks and valid cached authentication keys. Neither endpoint
returns credentials, configured roots or backend diagnostics. Collect the
structured audit stream externally with retention appropriate for the deployment.

After `serve` starts, the process emits a cumulative JSON metrics snapshot every
30 seconds through the `infimount_hosted::metrics` tracing target. Counters use a
fixed set of operation categories and allowed/denied outcomes. Unknown operations
fold into `other`. Snapshots contain audit-event counts and reported byte totals,
with no identity, path, token or transfer labels. They do not reset counters.
Audit events are not one-to-one request counts: one request can report several
transfer or protocol stages, and reported bytes can occur at more than one stage.
The deployment's log or metrics collector handles export and retention. There is
no separate metrics HTTP endpoint.

### Optional OTLP export

Hosted network telemetry is disabled by default and is separate from desktop
telemetry consent. The trusted service configuration can opt in to a single
HTTPS OTLP/HTTP JSON metrics endpoint:

```json
{
  "telemetry": {
    "mode": "otlp_http",
    "endpoint": "https://collector.example.com/v1/metrics",
    "bearer_token": {
      "kind": "file",
      "path": "/run/secrets/infimount/collector-token"
    },
    "interval_seconds": 30,
    "timeout_milliseconds": 2000
  }
}
```

This is a section to add to a complete hosted configuration. `bearer_token` is
optional. When present, it is a dedicated collector credential. It is never an
artifact user's OAuth token or a storage credential. `check` validates references
without resolving them. `serve` resolves the configured secret before listening.
Omitting `telemetry`, or setting `{"mode":"disabled"}`, exports nothing.
Ambient `OTEL_*` variables and HTTP proxy variables do not enable or redirect
hosted export. Changing the destination or disabling export requires a restart.

| Metric | Unit | Attributes |
| --- | --- | --- |
| `infimount.hosted.audit.events` | `1` | Fixed operation and allowed/denied outcome |
| `infimount.hosted.reported.bytes` | `By` | The same fixed attributes |

Both sums are monotonic and cumulative, with the process-lifetime start timestamp
required by the [OTLP data model](https://opentelemetry.io/docs/specs/otel/metrics/data-model/).
There are 21 operation categories and two outcomes, so each metric has at most
42 series. Unknown operations use `other`. The resource contains only the static
service name and build version. User, tenant, client, storage, path, token, grant,
URL, error text and file-content attributes are absent. Reported byte totals can
include multiple stages for the same bytes and must not be used as a billing meter.

The export interval is 5–300 seconds and the total request deadline is 100–5000 ms.
One worker sends one current snapshot at a time, with no event queue or retries.
Requests are capped at 64 KiB and collector responses at 16 KiB. Redirects,
credentials in URLs, query strings and insecure HTTP endpoints are rejected.
Collector failures and partial rejections produce static error codes in local logs.
Arbitrary collector text and URLs are never logged. Failures do not block artifact
requests. A later cumulative snapshot carries the current totals. Shutdown can
discard the final unsent interval.

Keep one replica in both memory and shared-state modes. In-memory cursors,
transfer grants, budgets and replay state do not survive restart, so clients
must obtain new grants while preserving create-only destination behavior.
The [shared state contract](hosted-shared-state.md) adds durable recovery but
does not yet qualify distributed locking or fence stale writers. The private
deployment renderer uses `Recreate` to avoid normal rollout overlap. Anonymous
sharing, dynamic administration and additional storage backends require separate
work. Optional
[delegated links](delegated-links.md) preserve authenticated storage redemption.
The separate [Python binding](python-bindings.md) embeds governed operations in a
trusted Python process and does not share this service's grants or cursors.

## Qualification

The automated suite uses synthetic signing keys and offline/local fixtures. It
checks wrong issuer and audience, ID tokens, critical headers, expiry, JWKS
rotation and failure, two subjects in two tenants, scope and policy intersections,
cursor and grant ownership, bounded writes and transfers, checksum mismatch,
replay, cancellation, no-overwrite and confined filesystem traversal.

Run the targeted checks with:

```bash
cargo fmt --all -- --check
cargo clippy -p infimount_hosted -p infimount_core --all-targets -- -D warnings
cargo test -p infimount_hosted -p infimount_core
```

Repository-wide CI and the existing desktop release pilots remain required.
Passing local fixtures is not a claim that a deployment's identity provider,
ingress, Kubernetes distribution or storage service has been qualified. This
implementation does not deploy a public service or make paid provider requests.
