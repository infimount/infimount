# Requirements: hosted shared workspace for agent platforms

Status: **proposal, not approved.** This document is decision input under the
[product scope and decision gate](../../PRODUCT.md#product-scope-and-decision-gate).
It does not schedule work or add release blockers to the accepted artifact
service. Each extension needs acceptance in an ADR (or an amendment to
[ADR 0012](../adr/0012-hosted-artifact-data-plane.md) /
[ADR 0013](../adr/0013-artifact-integrations-and-distribution.md)) before
implementation PRs start. Merging this proposal does not record that acceptance.

Subsequent bounded decision: [ADR 0014](../adr/0014-trusted-platform-attribution.md)
accepts trusted service-client audit attribution and runtime-owned mutable working
files from the follow-up [issue #266](https://github.com/infimount/infimount/issues/266).
The [implementation review](platform-owned-authorization-review.md) records that
increment and the remaining contract corrections. It does not approve this whole
shared-workspace proposal.

[ADR 0015](../adr/0015-hosted-platform-completion.md) subsequently accepts the
remaining corrected trusted-platform slice from issue #266. It adds hosted
artifact delivery and operational guarantees, while leaving the broader dynamic
sharing, end-user grants and mutable-workspace alternatives in this proposal.

Baseline evaluated: `8a752c8f93f79602a291c3fcf3fac1bb3deced75`, the unpublished
v0.8.2-rc.1 source candidate after PRs #257, #260, #261, #262 and #263. See
[acceptance evidence](../artifact-acceptance-review.md). Synthetic qualification
does not establish live identity-provider or production deployment compatibility.

## 1. Use case and architecture decision

A multi-tenant agent platform runs a no-code workflow builder, a LangChain
`deepagents` runtime with a working file tree, and untrusted code in per-run
Kubernetes containers. Its container-local files currently disappear after a run.
The platform wants governed persistent storage over operator-owned S3-compatible
storage, including on-premises deployments, so that:

1. An agent or sandbox creates a script, report, chart or dataset.
2. Later steps and later runs can read and update working files.
3. A human opens an artifact through the platform UI, including repeated access
   later and, if explicitly authorized, sharing with another tenant member.

One storage service is an architectural option, not a demonstrated prerequisite.
The decision must compare an existing mutable workspace plus explicit Infimount
publication, an independently operated workspace service reusing the core, and
an expanded Infimount hosted service. Compare authority boundaries, operating
cost, maintenance and the effect on the primary desktop storage browser.

## 2. What the source candidate already provides

| Need | Current capability | Fit |
| --- | --- | --- |
| Backing store | Hosted S3-compatible storage through OpenDAL | Fits artifact persistence |
| Agent access | Stateless Streamable HTTP MCP with list, stat, read, create-only write and transfers | Fits the accepted artifact contract |
| Binary files | Base64 writes and staged uploads with size and SHA-256 verification | Implemented |
| Per-user isolation | Verified principal, static server grants, scopes and storage policy | Intentional static mapping, see R1 |
| Human downloads | Delegated platform URL, platform login and server-side OAuth relay | Qualified for short-lived, single-use access, see R3 |
| Observability | Sanitized audit stream and OTLP counters | Implemented |
| Deployment | Non-root read-only container and single-replica Kubernetes examples | No production or HA qualification, see R5/R11 |
| Embedded Python | Native wheel with trusted application-owned configuration | No hostile-code isolation boundary, see R10 |

## 3. Conditional requirements

**P0** means prerequisite for the proposed scenario, **P1** means an additional
production capability, and **P2** means an optional extension. They are not
retroactive rc.1 requirements. R6 is P0 wherever untrusted sandboxes receive
storage access. R7 is P0 wherever scheduled jobs need another user's authority.

### R1 (P0): scalable per-principal authorization

**Problem.** Current grants enumerate `(issuer, subject, tenant, client, prefix)`
in operator configuration. Updating that mapping requires restart and invalidates
in-memory grants. Enumerating users is possible within the 1,024-grant and
1 MiB configuration limits, but those caps and restarts constrain scaling.

**Requirement.** Compare trusted platform/control-plane grant provisioning with
operator-owned templates derived from verified identity. If templates are chosen:

- Identity mapping must include an issuer namespace or another explicitly
  collision-free mapping. Identical subject/tenant strings across issuers must
  not silently share a prefix. Any intended aliases require operator ownership.
- Tenant membership and claim sources must be authoritative. A signed claim alone
  does not authorize a new prefix. Scopes and storage policy still intersect the
  resulting grant, including denial when confirmation is required.
- Each substituted segment must have one canonical representation, with defined
  Unicode/reserved-name rules and rejection of separators, dot segments, escapes
  and controls. Templates and shared-prefix permissions are never caller input.
- Policy revisions, revocation and outstanding-grant invalidation need explicit
  semantics before configuration can change without restarting.

**Acceptance.** Provision two previously unknown users without restart and prove
isolation. Reject traversal/encoded aliases, missing or conflicting claims and
unintended cross-issuer collisions before storage access. A valid mapping must
still fail when scope or storage policy denies the operation.

### R2 (P0): qualify the selected identity provider

**Problem.** The verifier accepts `at+jwt` or `application/at+jwt` and requires
`client_id`, `jti` and an Infimount-specific `tenant_id`. The tenant claim is not
an RFC 9068 requirement. For example, Auth0's documented default access-token
profile uses `JWT` and `azp` and omits `jti`, while its RFC 9068 profile supplies
`at+jwt`, `client_id` and `jti`. Organization claims are conditional. See the
[provider profiles](https://auth0.com/docs/secure/tokens/access-tokens/access-token-profiles)
and [RFC 9068](https://www.rfc-editor.org/rfc/rfc9068.html).

**Requirement.** First qualify the actual chosen provider and evaluate its
RFC 9068 configuration or a trusted exchange/broker. If compatibility behavior
is necessary, define issuer-specific tenant/client mappings, permitted token
types, access-token versus ID-token discrimination and behavior when `jti` is
absent. Merely allowing `JWT` and mapping `azp` is insufficient. Preserve pinned
issuer, audience, algorithm, signature, time, scope and replay protections.
Strict verification remains the default.

**Acceptance.** Use controlled provider test accounts to qualify accepted access
tokens and rejected ID tokens, wrong audiences, conflicting/missing claims and
expired authority. Preserve strict-profile regression coverage. No live provider
has been qualified by this review, and bearer tokens must not enter repository
fixtures or logs.

### R3 (P0): durable, reusable and explicitly shared artifact access

**Problem.** The existing platform login plus server-side OAuth relay already
lets a human open an artifact. The platform session can differ from the storage
client, while the relay uses the authorized original storage principal. Direct
redemption with another OAuth client is intentionally denied. This flow is
qualified in the [production-process harness](../../scripts/qualify-hosted-process.py).

Current transfer grants are single-use and process-local. Their default maximum
lifetime is 300 seconds, configurable up to 900 seconds and always capped by the
issuing token's expiry. A second range or retry needs a fresh grant. These grants
do not themselves provide durable, reusable or cross-user shares.

**Requirement.** Compare a platform-owned durable URL/index that obtains a fresh
owner-authorized transfer on each visit with a service-owned durable share object.
Neither may bypass current authorization. For whichever design is approved:

- Bind access to an immutable object version or verified copy and reauthorize
  each request. Define persistence, lifetime and owner/operator revocation.
- Cross-client or cross-user access requires explicit trusted-client and audience
  policy. An authorization callback, if used, must fail closed and have bounded
  latency. Same-tenant membership alone must not imply sharing permission.
- Keep anonymous public links outside scope unless separately approved.
- Treat inline preview as a separate decision. MIME allow-lists and CSP alone do
  not make images, PDFs, text or CSV safe. Define isolated-origin/credential
  handling, sandboxed rendering, `nosniff`, version binding and active-content
  rejection. Preserve attachment fallback for unqualified content.

**Acceptance.** Open the exact artifact through the platform UI 24 hours later,
twice, obtaining fresh transfer authority where needed. Admit another member only
when authorized, deny other tenants/clients and callback failure, and enforce
revocation on the next request. Test retries/ranges through the chosen relay and
prove unqualified content cannot execute in the platform's credential context.

### R4 (P0): a mutable working area somewhere in the architecture

**Problem.** Hosted artifact publication is intentionally create-only. In
[`deepagents==0.7.13`](https://pypi.org/project/deepagents/0.7.13/), `BackendProtocol`
exposes `ls`, `read`, `write`, `edit`, `glob`, `grep`, binary upload/download and
optional recursive `delete`. `write` creates or overwrites, and `edit` performs
exact string replacement. There is no move method. The base permits subset
implementations and provides asynchronous wrappers. These facts were checked
against the exact published wheel's `deepagents/backends/protocol.py`.

**Requirement.** Decide whether the runtime uses an existing mutable backend
with explicit publication to Infimount or a separately approved hosted workspace
zone. A full mutable Infimount backend is not implied by the runtime contract.
For any hosted mutations, define version preconditions, edit conflict behavior,
bounded search and optional deletion. Move is a separate platform requirement.
Published objects retain create-only, hash-verified semantics and receipts.

File operations do not supply execution or make remote files visible in a
sandbox. In this pinned version, `SandboxBackendProtocol` adds execution and
`CompositeBackend` routes execution to its default backend. Define the handoff
between storage and the actual per-run container.

**Acceptance.** Qualify each advertised method through synchronous and
asynchronous entry points, including overwrite, exact-string edit ambiguity and
concurrent conflicts, read pagination, bounded glob/literal grep, ordered binary
batch results and per-file errors. Test optional deletion if advertised. Show
write → sandbox reads/runs → explicit publication of the exact output. Published
objects must remain immutable.

### R5 (P0 for HA): durable bytes, coordinated state and multiple replicas

**Problem.** Committed S3 objects survive a service restart. Cursors, grants,
budgets and replay state are process-local. Upload stages and download snapshots
use private local files. Remote-upload stages and download snapshots are unlinked
and descriptor-owned, while local-upload stages stay privately named for atomic
publication. A shared metadata database alone cannot make those bytes available
to another replica. The current contract supports one replica and invalidates
outstanding transfers on restart.

**Requirement.** Decide which layer owns durable state and immutable bytes before
designing durable R3 shares. Evaluate a shared state store and a portable staging
or immutable object-version strategy together. Define globally atomic grant
claims, quota reservations, commit ownership/fencing, cleanup and create-only
publication. Specify which in-flight operations survive loss and which fail with
safe recovery. Preserve bounded single-node operation as an option.

**Acceptance.** A share created through A works through B and after a rolling
restart. Abruptly terminate A with an active upload/download and verify the
defined recovery without leaked capacity or partial publication. Concurrent
redemption consumes a one-shot grant once, and simultaneous creates through
different replicas produce one winner without overwriting existing bytes.

### R6 (P0 for untrusted sandboxes): restricted ingress and egress

**Problem.** Untrusted code must not receive a broad user token or backend
credential. A file-storage API is not itself a sandbox boundary.

**Requirement.** Compare a trusted platform proxy with narrowly delegated
credentials. Restrict prefix, operation/direction, byte budget and expiry to the
run, with revocation and no ability to delegate or create shares. Define a plain
HTTP handoff usable from the selected container images. A static CLI or tar
transport is optional and needs separate packaging and path-confinement review.

**Acceptance.** Untrusted code cannot escape its prefix, exceed its budget,
create shares, obtain underlying authority or continue after expiry/revocation.
If archive transfer is selected, reject traversal, links and expansion beyond
budgets. Qualify this boundary before admitting untrusted execution.

### R7 (P0 for scheduled user work): acting on behalf of a user

**Problem.** Scheduled/webhook jobs may lack an interactive user's token but need
to publish into that user's authorized prefix.

**Requirement.** Evaluate a provider-supported token exchange or narrowly
configured delegation. Define allowed actor, subject, tenant, scope and lifetime
without trusting a caller-supplied subject. Audit both actor and subject, preserve
policy checks and revoke delegation when ownership or service permission changes.

**Acceptance.** An authorized service write is visible to the owner via R3 with
both identities audited. Reject an arbitrary subject, another tenant, excessive
scope and revoked/expired delegation. Never expand authority by changing a path.

### R8 (P1): run ownership, retention and committed quotas

**Requirement.** Define run/thread prefix ownership and byte/object quotas for
committed data as well as staging. Choose whether a share pins an immutable copy,
defers deletion or is revoked by deletion. Specify physical deletion, owner
deletion and retention separately, with quota accounting for pinned versions.
Reserve declared capacity before staging and enforce actual usage atomically
across replicas. Define cleanup of abandoned reservations.

**Acceptance.** Race cleanup with redemption, revocation, mutation and owner
deletion and verify the chosen semantics. Concurrent writes cannot exceed quotas.
Reject over-budget admission before staging and reclaim abandoned capacity.

### R9 (P1): resumable and larger transfers

**Requirement.** Existing transfers default to 128 MiB and can be configured up
to 1 GiB when staging quotas permit. Establish actual size/concurrency needs
before raising that ceiling. Resumable multipart upload is a separate extension
requiring part identity/checksums, bounded sessions, whole-object verification,
expiry and atomic create-only completion.

**Acceptance.** Resume interrupted transfers, reject changed/foreign/replayed
parts and checksum failures, and prove no partial destination appears. Exercise
configured size/quota boundaries, cancellation and abandoned-session cleanup.

### R10 (P1): client libraries and runtime adapters

**Requirement.** Evaluate a thin authenticated Python HTTP/MCP client and an
optional adapter for the R4 architecture. Native `infimount` remains appropriate
for trusted embedding with application-owned configuration, including a trusted
application that supplies its own tenant isolation. It is not an independent
request-authentication or hostile-code boundary. See
[Python authority rules](../python-bindings.md#authority-and-configuration).

**Acceptance.** The selected network client retains no backend credentials and
handles typed denials, expiry, pagination and exact binary bytes without leaking
tokens. Pin and qualify any advertised runtime/version contract through R4.

### R11 (P1): on-premises and air-gapped operation

**Requirement.** Establish the deployment matrix before selecting Helm or other
packaging. Cover mirrored image digests, offline dependencies, private issuer/JWKS,
storage/ingress/state-store configuration, NetworkPolicy and secret rotation.
Any reload must apply R1 revocation and R5 durability rules.

**Acceptance.** Install and restart in a test environment with external egress
blocked. Exercise certificate/key rotation, unavailable dependencies, denied
ingress bypass, supported reloads and recovery with the chosen replica count.

### R12 (P2): change events

**Requirement.** Evaluate webhook/queue notifications for publication and sharing.
Define delivery guarantees, event IDs, authorization, retry bounds and retention.

**Acceptance.** Duplicate, delayed and reordered delivery cannot create duplicate
UI artifacts or leak another tenant's metadata. Consumer outage has bounded cost.

### R13 (P2): artifact metadata and listing

**Requirement.** Attach bounded run/workflow/agent metadata and support authorized
filtering with stable pagination. Define who may set each field and index cost.

**Acceptance.** Filters cannot reveal unauthorized artifacts or counts. Oversized
metadata fails before publication, and concurrent updates preserve defined paging.

### R14 (P2): content scanning

**Requirement.** Evaluate an operator-configured scanner before publication or
sharing. Bind its verdict to the exact immutable bytes and scanner policy/version.
Define bounded quarantine, timeout, rescan and cleanup behavior. Scanning does
not replace the separate preview isolation decision.

**Acceptance.** Scanner outage/timeouts fail closed for gated publication or
sharing. Reject a verdict for different bytes and test cleanup/retry without
exposing quarantined content or unbounded resource consumption.

## 4. Decision and qualification order

1. Decide the product boundary and architecture alternatives in section 1.
2. Qualify the selected provider (R2) and define authoritative identity (R1).
3. Define workspace/execution separation (R4), sandbox authority (R6) and any
   scheduled delegation (R7) required by the chosen first scenario.
4. Resolve durable byte/state ownership (R5) and retention semantics (R8) before
   implementing durable sharing (R3) or making a multi-replica claim.
5. Approve a bounded first slice and its automated gates. Schedule R9–R14 only
   where the chosen scenario and evidence justify them.

## 5. Open decisions

- Which workspace alternative meets the need with the least additional product
  and operational surface while preserving the desktop-first thesis?
- Is platform-owned durable access sufficient, or are service-owned shares and
  named-user/tenant audiences required? Is inline preview independently needed?
- Which provider, authority broker, state store and durable byte strategy can the
  operator support, including offline operation and recovery?
- What measured file sizes, run concurrency, retention and availability targets
  determine the first implementation and its acceptance environment?
