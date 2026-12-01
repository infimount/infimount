# ADR 0014: Trusted platform attribution and runtime-owned working files

## Status and approval

Accepted for a bounded first implementation on 2026-11-30. After another agent
expanded [issue #266](https://github.com/infimount/infimount/issues/266), the
maintainer requested review and instructed us to start working on it. This
decision records the reviewed first increment: H3 service-client audit
attribution and the H5(b) boundary for mutable working files.

This does not accept every H1–H9 requirement unchanged. In particular, direct
bearer delivery, presigned upload staging, alternative token profiles, committed
tenant quotas and multiple replicas need their own corrected contracts and
qualification. Existing release and deployment gates continue to apply.

## Problem and alternatives

A trusted platform may authenticate to Infimount with its own service identity
while authorizing the humans and runs behind its requests. The current audit
records identify that service but cannot attribute operations to a platform
user. Requiring a separate Infimount token for every user would add identity
provider and delegation work before the platform can use the existing artifact
service. Logging arbitrary request metadata would instead create an unbounded,
untrusted audit channel.

The selected extension accepts one bounded opaque attribution reference from
explicitly configured service identities. It retains the existing authenticated
proxy transfer contract and create-only publication. Platform-side presigning
remains an integration alternative, but splits delivery policy and audit across
systems. It is not necessary for this first useful increment.

## Decision

- Every advertised hosted tool accepts an optional `acting_for` argument. The
  value is an exact ASCII opaque token of 1–128 bytes containing only letters,
  digits, underscores or hyphens. There is no trimming or normalization.
  Explicit null, other JSON types, empty values and noncanonical values fail
  with `invalid_request` and are never copied into logs.
- An operator allowlist pins the complete verified service identity: issuer,
  subject, tenant and client ID. Matching only an OAuth client ID is insufficient
  because user-delegated tokens may share that client. New attribution assertions
  on grant issuance and ordinary tool calls require this allowlist and are
  disabled by default. A non-listed identity supplying a new assertion fails
  with `forbidden` before storage operations. Repeating an owned grant's stored
  attribution at completion or abort follows the consistency check below.
- `acting_for` is a claim made by the trusted platform, not an independently
  authenticated end-user identity or delegated authority. It never changes
  token scopes, grants, path policy, cursor ownership, transfer ownership,
  concurrency limits or quota accounting. It is not an OTLP metric label.
- An accepted attribution reference is recorded beside the verified principal
  in operation audit events. Authentication and transport failures that occur
  before attribution validation record no attribution.
- Upload and download grants retain their issuance attribution. Authenticated
  byte transfer and deferred stream audit events use that stored reference only
  after verifying grant ownership, including subsequent lifecycle failures.
  Completion and abort may omit the argument and inherit it, or repeat the same
  value. Both forms remain supported after an audit allowlist change, subject
  to the current token scope and grant ownership checks. A repeated value is
  checked against the owned grant's immutable metadata, not admitted as a new
  attribution assertion. A different supplied value fails with `invalid_request`
  before consuming or modifying the grant. An unattributed grant cannot be
  relabeled at completion. Rejected replacement values never appear in audit
  output. These are audit consistency checks, not additional storage authority.
- Choose H5(b): the platform/runtime owns mutable working files and any durable
  scratch or checkpoint store needed across runs. Infimount receives explicit,
  create-only, hash-verified publication of finished artifacts. This increment
  does not add overwrite, edit, delete, glob or grep tools, or claim a complete
  Deep Agents backend implementation.

## Platform responsibilities and product boundary

The platform derives run roots from verified, opaque tenant/user/agent/run
identities, authorizes every access and sharing decision, and never accepts an
agent-selected root. Scheduled runs resolve ownership from trusted stored
workflow records. Sandboxes receive no platform service or storage credential.
Authenticated gateway relay remains available for browser delivery.

One service identity with access to `tenants/` has cross-tenant authority inside
that prefix. Platform path and ownership checks are the end-user isolation
boundary. Attribution does not add tenant isolation or create per-user quotas.
Existing per-principal budgets remain shared by all requests from that service.

All changes are confined to the optional, explicitly started hosted service.
Desktop browsing, local MCP and storage-only onboarding do not acquire this
configuration or depend on it. This remains the v0.8.2 feature train, with one
Linux service replica and no implied public deployment or live-provider access.

## Acceptance and regression gates

Prove configured full-identity matching, default rejection, canonical token
validation, identical storage authorization and quota results for valid,
allowlisted attribution, denied scopes and paths, confirmation-required policy
and expired-token behavior. Exercise all
advertised tool schemas, concurrent distinct attributions, upload completion
and abort inheritance/mismatch, repetition of retained attribution after
allowlist removal, authenticated download redemption, replay and deferred stream
cleanup. Rejected text, URLs, grants, credentials and raw paths
must not appear in audit output. The bounded telemetry schema stays unchanged.

Qualify these cases in Rust tests and the existing production-process harness,
including the exact audit schema. Keep the existing desktop, dependency,
integration, release rehearsal and native artifact qualification gates. A merge
changes the previously validated candidate source and requires fresh exact-source
release validation before a release tag is created.
