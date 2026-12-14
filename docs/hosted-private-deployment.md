# Hosted service in a private or disconnected environment

This guide deploys the optional hosted service using operator-owned storage,
a private OAuth issuer/JWKS and private certificate authorities. It
does not change the desktop browser. The deployment renderer produces complete
Kubernetes resources from actual deployment values and validates the exact
configuration with the production executable before writing them.

## Deployment inputs and boundaries

| Input | Required value |
| --- | --- |
| Image | A qualified image mirrored into the private registry, referenced by its actual `@sha256:` digest |
| Configuration | Valid hosted JSON with `listen: "0.0.0.0:8080"`, explicit non-loopback opt-in, private issuer/JWKS and HTTPS for configured S3 endpoints |
| Trust | A PEM bundle containing the CA certificates for every configured private TLS dependency |
| Credentials | An existing namespace Secret holding only the file or environment keys explicitly referenced by the configuration |
| Registry access | An existing namespace image-pull Secret, and registry CA trust configured on cluster nodes |
| Ingress | Namespace and pod labels for the gateway or TLS ingress that may reach port 8080 |
| Egress | Exact dependency hostnames mapped to operator-verified RFC1918 or IPv6 ULA CIDRs |
| Standalone durable state | For `sqlite`, `shared_filesystem` or standalone `postgres` mode, a persistent PVC with a local Linux filesystem and `state.root: "/data/state"`, used by one replica |
| Replicated state | Explicit workspace `replication` configuration, PostgreSQL, stable deployment ID and shared content, with disposable per-pod `emptyDir` scratch |
| Managed file content | A separate `--content-pvc` mounted at `/data/content`, shared between nodes when replicas run on different nodes |

Use the digest from the qualified mirrored artifact. Do not substitute a tag or
invent a digest. Kubernetes image digests identify fixed image content, while
tags can move. The renderer rejects floating references and obvious placeholder
digests. It does not contact a registry or publish an image. See
[Kubernetes image identities](https://kubernetes.io/docs/concepts/containers/images/).

The executable, libraries and CA-loading support are in the production image.
There is no runtime package installation, module download, discovery request to
a public issuer, or cloud instance-metadata credential lookup. The pod's
`SSL_CERT_FILE` points to the mounted CA bundle. TLS hostname verification stays
enabled. Cluster nodes need their own private-registry trust because image
pulling occurs outside the application container.

The credentials volume is mounted at `/run/secrets/infimount`. A file reference
must name a direct key under that directory. An environment reference maps the
same variable name to a key in the Secret. The renderer never reads credentials
and never places their values in the output ConfigMap.

## Render and inspect the deployment

The environment variables below are required installation inputs, not example
credentials or guessed infrastructure addresses. `HOSTED_ISSUER_DEPENDENCY` and
`HOSTED_S3_DEPENDENCY` each contain `hostname=private-CIDR`. Repeat `--dependency`
for separate JWKS, webhook, delegated-link issuer or OTLP hosts, and for each
allowed CIDR of a host. Missing or unused mappings fail generation.

```bash
python3 scripts/render-hosted-private-deployment.py \
  --binary "${HOSTED_BINARY:?qualified production executable required}" \
  --config "${HOSTED_CONFIG:?validated deployment JSON required}" \
  --image "${HOSTED_IMAGE:?private registry image digest required}" \
  --ca-bundle "${HOSTED_CA_BUNDLE:?private CA PEM bundle required}" \
  --namespace "${HOSTED_NAMESPACE:?target namespace required}" \
  --secret-name "${HOSTED_SECRET:?existing storage/service Secret required}" \
  --image-pull-secret "${HOSTED_REGISTRY_SECRET:?existing registry Secret required}" \
  --ingress-namespace "${HOSTED_INGRESS_NAMESPACE:?gateway namespace required}" \
  --ingress-label "${HOSTED_INGRESS_LABEL:?gateway key=value label required}" \
  --dependency "${HOSTED_ISSUER_DEPENDENCY:?issuer hostname=private-CIDR required}" \
  --dependency "${HOSTED_S3_DEPENDENCY:?S3 hostname=private-CIDR required}" \
  --output hosted-private-deployment.json

kubectl apply --dry-run=server -f hosted-private-deployment.json
kubectl diff -f hosted-private-deployment.json
```

After the rendered resources and external dependencies have been reviewed, the
deployment command is:

```bash
kubectl apply -f hosted-private-deployment.json
kubectl -n "${HOSTED_NAMESPACE:?target namespace required}" \
  rollout status deployment/infimount-hosted --timeout=180s
```

For a standalone profile, the renderer supports **one replica**. For durable state, add
`--state-pvc "$HOSTED_STATE_PVC"` using an actual provisioned PVC. The renderer
rejects any other replica count in a standalone profile and uses `Recreate`, including in shared-state
mode, so a normal rollout stops the old pod before starting its replacement.
Updates therefore have a service interruption. Config and CA content hashes
trigger a rollout when either input changes. State policy changes still require
the coordinated migration described by the shared-state contract.

For PostgreSQL mode, also pass `--postgres-endpoint postgresql://host:port` and
the database host's explicit private `--dependency` mapping. The endpoint must
match the connection secret. It contains no user, password or database name.
The database connection secret uses the same file or environment reference
mechanism. Set `state.ca_cert` to `/run/private-ca/ca.pem` when using the private
bundle. See the [PostgreSQL deployment and migration guide](hosted-postgres-state.md).

For a new standalone installation, start with the
[bundled SQLite configuration](../deploy/hosted/example-sqlite-s3.json). It needs
the same durable local PVC but no database server, connection secret or database
egress. The [SQLite guide](hosted-sqlite-state.md) includes offline upgrade to
PostgreSQL. Existing configuration is not automatically converted.

## Explicit replicated workspace deployment

The renderer also supports the [replicated workspace profile](replicated-agent-workspaces.md).
Start with its S3 or managed-file example and configure the stable deployment ID
and PostgreSQL connection. Add `--replicas` with the desired count. The renderer
uses `RollingUpdate`, ordinary Service routing and per-pod disposable `emptyDir`
runtime state. It rejects `--state-pvc` in this profile because scratch is not
authoritative storage. Do not share scratch between replicas.

For managed-file content, set the content root to `/data/content` and supply
`--content-pvc` with the actual provisioned volume. Replicas scheduled on separate
nodes need a shared filesystem that satisfies the managed-file publication,
synchronization and retirement contract. Qualify the actual appliance and mount
options. The [NFS fixture](managed-nfs-qualification.md) tests independent caches
on one Linux host and does not certify multi-node or appliance failover.

Initialize the replicated ledger once with `infimount-hosted init-state` using
the same configuration, storage namespace and credentials before serving. The
renderer does not run initialization in every pod. Existing standalone data is
not converted by changing the replica count or adding `replication`. Preserve it
until a deliberate migration has been validated. The replicated profile supports
workspaces and user libraries with proxy delivery, not generic artifact grants,
artifact webhooks or presigned workspace delivery.

## Standalone state volume and replica behavior

For standalone state and transfer stages, use a PVC backed by a local Linux filesystem on node-local storage or a block
volume attached to one node. A CSI-provisioned block volume can satisfy this
requirement. NFS, SMB/CIFS and object-store FUSE mounts are not qualified for
state and staging, including with one replica. A `ReadWriteOnce` access mode
does not identify the filesystem or prove its lock semantics.

The filesystem must provide atomic rename, durable file and directory `fsync`,
and the [open-file-description locking contract](hosted-shared-state.md#deployment-contract):
independent opens contend within one process, duplicated descriptors keep a
lock alive until the original and all duplicates close, and closing an
independent descriptor does not release another open's lock. These properties protect
staged bytes and their quota while canceled requests leave I/O workers running.
Shared state provides restart recovery, quotas and retention on the supported
single replica. It does not establish production high availability. The current
implementation has no fencing against a writer that loses a network filesystem
lock, and its two-process tests use a local directory on one host. Cross-node
locking, lock-loss recovery and fencing remain unqualified.

Do not scale a standalone deployment, enable an HPA or force a replacement while the old
process might still be writing. Confirm that the old process has stopped, or
fence its node and storage access, before recovering from an uncertain node
failure. `Recreate` prevents ordinary rollout overlap but is not a fencing
mechanism. Keep the service host's clock synchronized for token, retention and
event-lease deadlines.

The PVC root must be accessible to service group 65532. A non-root init
container from the exact same image creates its private `infimount` child at
mode 0700, mounted by the service as `/data/state`. Manifest and stage files
remain private to UID 65532. `fsGroupChangePolicy: OnRootMismatch` avoids widening
existing private child permissions on later mounts when the PVC root already
has the expected ownership and permissions. Qualify the actual CSI driver:
drivers handling mount groups can apply their own ownership behavior. See
[Kubernetes volume ownership](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/).

Initialize new quota-managed namespaces while they are empty. The service fails
closed when initialization finds pre-existing objects instead of silently
excluding them from committed usage. Do not discard the manifest or split its
volume across replicas to reset usage. Back up shared state and the corresponding
object data consistently.

## Network boundary and browser delivery

The rendered policy allows port 8080 only from the selected gateway pods. It
allows DNS to the selected cluster DNS pods and TCP only to the supplied private
dependency CIDRs on ports derived from the configured HTTPS URLs and, for
PostgreSQL mode, the explicit database endpoint. There is no
`0.0.0.0/0` or `::/0` egress rule. The renderer uses the same policy name as the
baseline deployment so applying it replaces that baseline rule set.

The cluster network plugin must enforce NetworkPolicy. Kubernetes policies are
additive, so another matching policy that allows general egress would widen this
boundary. Verify DNS endpoints and service-to-backend address translation with
the selected CNI. See
[Kubernetes NetworkPolicy semantics](https://kubernetes.io/docs/concepts/services-networking/network-policies/).

Presigned downloads require that the browser can reach the configured S3
endpoint and trust its certificate. A service-only internal endpoint cannot
become browser-reachable merely by signing it. Use authenticated proxy delivery
through the platform gateway when browser routing or trust is unavailable.
Programmatic signed-header delivery also requires the client to send every
returned signed header. It cannot be implemented by a plain browser redirect.

Keep sandbox uploads on the authenticated proxy unless the exact deployed
provider passes the [presigned-upload qualification](hosted-presigned-provider-profile.md).
The repository qualifies a pinned Silo build. Older upstream MinIO is not
qualified, and AWS S3 still needs deployment-specific conformance evidence.

## Probe the deployed workspace API

After the service is reachable, run
[`scripts/probe-workspace-deployment.py`](../scripts/probe-workspace-deployment.py)
from the trusted gateway network using the qualified installed Python SDK,
actual delegated test scopes and a bearer-token file. The
[application integration guide](studio-workspace-integration.md#executable-workspace-api-probe)
defines the scope-file format, command and exact acceptance boundary.
Match `--read-chunk-bytes` to the deployment's `limits.inline_bytes` budget when
it is below the SDK's default 64 KiB request size. The probe reuses the SDK's
paged reader, so a smaller page does not impose a total-file-size limit.

This small scenario exercises the actual public HTTPS route, CA trust, upload
proxy, user-library original, read-only selected SDK view, workspace writes,
client reconnect and stale-write rejection. Foreign-user and second-agent
isolation each require a successful write/read control first. The same scenario
is exercised against disposable SQLite and PostgreSQL hosted-process fixtures
in CI. That CI result does not imply that this particular deployment was tested.

The externally visible URL and prefix must agree with the service's `public_url`
and upload grants. The SDK forwards credentials only to the same verified
HTTPS origin and expected upload path. A proxy rewriting the public origin or
prefix needs matching service configuration. The probe can expose that mismatch
before an application integration attempt.

Use dedicated authorized integration identities. The probe creates only fresh
synthetic originals and run-unique workspace paths. It journals operation IDs
and cleans up only acknowledged exact revisions. A newer revision, ambiguous
response or failed cleanup produces failure evidence for reconciliation, with
no broad cleanup operation. Reports contain no bearer credentials and require
a new private output file.

Reconnecting SDK clients does not establish process restart or failover. Gateway
login and membership checks, the actual sandbox lifecycle, credential rotation,
network policy enforcement and coordinated database/content recovery remain
deployment acceptance tasks. A delegated token's ability to select an allowed
user scope is part of the gateway trust contract.

## Qualification with external egress blocked

The Dockerfile provides a `qualification` target extending the exact production
runtime. Python and pinned Moto fixtures are installed when that image is built.
The default final `production` target remains the minimal runtime image. The
qualification target is a test artifact and is not published as the service.

```bash
docker build -f deploy/hosted/Dockerfile --target production \
  -t infimount-hosted:runtime .
docker build -f deploy/hosted/Dockerfile --target qualification \
  -t infimount-hosted:isolated .

docker run --rm --network=none --entrypoint /usr/bin/sha256sum \
  infimount-hosted:runtime /usr/local/bin/infimount-hosted
docker run --rm --network=none --entrypoint /usr/bin/sha256sum \
  infimount-hosted:isolated /usr/local/bin/infimount-hosted

mkdir -p isolated-evidence
chmod 0777 isolated-evidence
docker run --rm --network=none --read-only --cap-drop=ALL \
  --security-opt=no-new-privileges \
  --tmpfs /tmp:rw,nosuid,nodev,size=512m \
  --mount "type=bind,src=$PWD/isolated-evidence,dst=/evidence" \
  infimount-hosted:isolated \
  --binary /usr/local/bin/infimount-hosted \
  --private-s3-tls --require-no-egress \
  --report /evidence/acceptance.json
```

The executable hashes must match. The harness runs real TLS, OAuth and artifact
operations against the issuer and S3 fixtures, both using a newly generated
private CA. An untrusted-CA negative control must fail. It preserves the existing
filesystem and S3 scenario suite, including concurrent create-only publication,
checksums, disconnects, expiry, quota recovery, JWKS rotation and audit redaction.

Before and after those operations, the harness requires only a loopback network
interface, no network administration/raw-socket capabilities, and actual outbound
socket failures. Docker's `none` network creates only a loopback interface, so
the fixture dependencies remain reachable while external services do not. See
[Docker network isolation](https://docs.docker.com/engine/network/drivers/none/).

This evidence qualifies the production executable with private-CA dependencies
under an OS-enforced egress restriction. The emulator is not a qualification of
a particular commercial S3 provider, Kubernetes CNI, CSI driver, private registry
or customer's identity tenant. Those deployment-specific systems must pass the
same acceptance scenarios before that deployment is promoted.
