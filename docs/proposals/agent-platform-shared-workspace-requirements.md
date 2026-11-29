# Requirements: hosted shared workspace for agent platforms

Status: **proposal, not approved.** This document is decision input under the
[product scope and decision gate](../../PRODUCT.md#product-scope-and-decision-gate).
It does not schedule work. Each item below needs acceptance in an ADR (or an
amendment to [ADR 0012](../adr/0012-hosted-artifact-data-plane.md) /
[ADR 0013](../adr/0013-artifact-integrations-and-distribution.md)) before
implementation PRs start.

Baseline evaluated: `main` at the v0.8.2-rc.1 source candidate (PRs #257, #260,
#261, #262).

## 1. Use case

A multi-tenant agent platform runs:

- a no-code workflow builder whose nodes call LLM agents,
- a deep-agent runtime (LangChain `deepagents`) that keeps a working file tree,
- untrusted code-execution sandboxes (one container per run) started on Kubernetes.

Today the files an agent or sandbox writes live in container-local temporary
storage and disappear when the run ends. The platform needs **one governed,
distributed storage layer** so that:

1. An agent or sandbox creates a file (code, report, chart, dataset).
2. Later steps of the same run, and later runs, can read and update it.
3. The platform shows the file to the human who started the run and gives them a
   **link they can open from the chat or workflow UI**, possibly later, possibly
   more than once, possibly to share with a colleague in the same tenant.
4. Storage is S3-compatible object storage the operator already runs
   (including air-gapped, on-premises S3).

## 2. What rc.1 already provides

| Need | rc.1 capability | Fit |
| --- | --- | --- |
| Distributed backing store | Hosted service over S3-compatible storage via OpenDAL | Good |
| Agent access protocol | Stateless Streamable HTTP MCP: `list_dir`, `stat_path`, `read_file`, `write_file`, uploads, downloads | Good |
| Binary files | base64 `write_file` (#249) and staged uploads with size + SHA-256 | Good |
| Per-user isolation | Grants intersect verified principal, scopes and storage policy | Good model, static mapping (see R1) |
| Platform-owned link URLs | Delegated issuer webhook (`delivery.mode: delegated`) | Partial (see R3) |
| Observability | Sanitized audit stream, OTLP counters | Good |
| Container deployment | Non-root read-only image, Kubernetes example manifests | Partial (see R11) |
| In-process Python access | Native `infimount` wheel with explicit S3 config | Not suitable for a multi-tenant service (see R10) |

## 3. Gaps

Priority: **P0** blocks the use case; **P1** needed for production; **P2** improves it.

### R1 (P0): dynamic per-principal grants

**Problem.** Grants are a static list of `(issuer, subject, tenant, client_id,
prefix)` in the config file. Adding a user means editing config and restarting
the single replica, which also invalidates every live grant. A platform with
thousands of users cannot enumerate them.

**Requirement.** Support grant *templates* that derive a canonical prefix from
verified claims, for example `tenants/{tenant}/users/{sub}`, while keeping the
current guarantees:

- each substituted value is validated as one canonical path segment (no `/`,
  dot segments, escapes, controls), and rejected rather than encoded;
- templates are operator configuration, never caller input;
- optional shared prefixes per tenant (`tenants/{tenant}/shared`) with separate
  scopes.

**Acceptance.** Two users unknown at startup get isolated prefixes with no
restart; a claim containing `../`, `/`, `%2F` or a control character is rejected
before any storage call.

### R2 (P0): identity-provider compatibility

**Problem.** The verifier requires the RFC 9068 profile: header `typ` of
`at+jwt`, and claims `client_id`, `tenant_id` and `jti`. Many deployed OIDC
providers issue access tokens with `typ: JWT`, carry the client in `azp`, and
have no tenant claim (tenancy may come from a group, an organization claim or a
platform lookup). This has **not** been checked against a real provider yet; it
needs a live token sample before design.

**Requirement.** Configurable claim mapping per issuer (tenant claim name or a
fixed tenant per issuer, client from `client_id` or `azp`), and an explicit,
opt-in allowance for `typ: JWT` per issuer. Defaults remain the strict RFC 9068
profile.

**Acceptance.** Qualification against at least one widely deployed provider's
real tokens, with the strict profile still the default and still tested.

### R3 (P0): links a human can actually use

**Problem.** A download grant today is single-use, at most 300 seconds, bound to
the same issuer, subject, tenant **and OAuth client**, and lost on restart. In
practice:

- An agent creates the file using the agent's client; the human opens the
  platform UI, which uses a different client, so redemption is rejected.
- A link posted in a chat message is dead after five minutes or one click,
  including a range request or browser retry.
- A colleague in the same tenant cannot open it.

**Requirement.** A durable *share* object separate from a one-shot transfer grant:

- redeemable by the same subject/tenant through any of a configured set of
  trusted clients;
- multi-use within a configurable lifetime (hours to days), revocable by its
  owner and by the operator;
- optional audience beyond the owner: named users, or the whole tenant, decided by
  an operator-configured authorization callback (so the platform's existing
  sharing model stays the source of truth);
- inline display for an operator allow-list of safe types (images, PDF, plain
  text, CSV) with a sandboxed content-security policy; all other types stay
  `attachment` + `application/octet-stream`.
- anonymous public links stay out of scope unless separately decided.

**Acceptance.** A file written by an agent client is opened by the same user
through the platform UI client 24 hours later, twice; a second tenant member is
admitted only when the callback allows it; revocation takes effect on the next
request; a non-allow-listed type is never rendered inline.

### R4 (P0): a mutable working area for agents

**Problem.** The hosted surface is create-only: no overwrite, edit, delete or
move. Agents iterate (write a script, fix it, rerun it). The deep-agent backend
contract needs those operations: `deepagents` 0.7.13 `BackendProtocol` exposes
`ls`, `read`, `write`, `edit`, `delete`, `glob`, `grep`, `upload_files` and
`download_files` (checked by importing the installed package).

**Requirement.** Two zones per principal or run:

- **workspace zone**: overwrite, edit (replace content with an
  expected-version or ETag precondition), delete, move and `glob`. `grep` may be
  bounded or left to the client;
- **published zone**: today's create-only, hash-verified semantics. Promotion
  from workspace to published is an explicit create-only copy with a receipt,
  matching the existing desktop publication model.

**Acceptance.** A `deepagents` backend adapter implements every
`BackendProtocol` method against the hosted service, with integration tests for
each; published objects are still never overwritten.

### R5 (P0): durable state and more than one replica

**Problem.** Cursors, grants, budgets and replay state are in memory, and only
one replica is supported. A restart or reschedule kills every outstanding link
and in-flight upload; one replica is a single point of failure for every agent
run.

**Requirement.** Pluggable shared state (Redis-protocol store and/or
PostgreSQL) for grants, shares, replay protection and quotas, with at least two
replicas behind one Service. In-memory state stays the default for single-node
use.

**Acceptance.** A link created through replica A is redeemed through replica B;
a rolling restart loses no share and double-spends no single-use grant.

### R6 (P1): sandbox ingress and egress credentials

**Problem.** Sandboxes run untrusted code. Handing them the user's OAuth token
grants everything that token allows for up to an hour.

**Requirement.** The trusted platform backend can mint a short-lived credential
bound to one prefix (for example `runs/{run_id}/`), one direction (read, write or
both), a byte budget and an expiry no longer than the run. Plus a plain HTTP
contract (and a tiny static CLI) usable from any container image with `curl`,
including directory upload/download as a tar stream.

**Acceptance.** A sandbox credential cannot read or write outside its prefix,
cannot create shares, and stops working at expiry or when the platform revokes
the run.

### R7 (P1): acting on behalf of a user

**Problem.** Scheduled and webhook-triggered workflows run as a platform service
account, with no interactive user token. Files must still land in, and be
downloadable from, the owning user's prefix.

**Requirement.** Either RFC 8693 token exchange accepted from a configured
service client, or an operator-configured *delegation grant* letting a named
service client act for subjects in a tenant. The audit record carries both actor
and subject.

**Acceptance.** A service-client write appears in the user's prefix, the user can
open it via R3, and the audit record names both identities.

### R8 (P1): run-scoped workspaces, retention and quotas

**Requirement.** On-demand creation of `runs/{run_id}` or `threads/{thread_id}`
prefixes under the owner; retention policies (time to live per zone, cleanup job
that respects shares); per-user and per-tenant byte and object quotas on
committed data, not only staging.

**Acceptance.** Expired workspace data is removed without breaking an active
share; a principal over quota gets a stable error code before bytes are staged.

### R9 (P1): larger files

**Requirement.** Transfers above 128 MiB (datasets, model outputs) using
resumable multipart upload with per-part checksums, keeping today's no-partial-
publish guarantee.

### R10 (P1): client libraries

**Requirement.** A thin Python client (HTTP + MCP, no embedded storage
credentials) and an optional `deepagents` backend package built on it. The
existing native wheel stays for trusted single-tenant embedding; its docs should
say it is not a multi-tenant service boundary.

### R11 (P1): on-premises and air-gapped deployment

**Requirement.** A Helm chart (values for issuer, storage, ingress, state store,
NetworkPolicy), image digests mirrored to private registries, no runtime
downloads, and configuration reload without dropping durable shares (after R5).

### R12 (P2): change events

Webhook or queue notification on publish, share creation and redemption so the
platform can post "your file is ready" messages and keep its own index current.

### R13 (P2): artifact metadata and listing

Attach bounded metadata (run ID, workflow ID, agent name, tags) at write time and
list a principal's artifacts filtered by it, so the UI can show "files from this
run".

### R14 (P2): content scanning hook

Optional operator-configured scan (for example ClamAV over ICAP) before an object
becomes published or shareable, failing closed when the scanner is unavailable.

## 4. Suggested order

1. Decision record covering R1–R5 (the minimum for the use case).
2. R2 live-token check first. It is cheap and may change the R1/R3 design.
3. R1 → R4 → R3 → R5, then R6/R7 together (both are credential minting).
4. R8–R11 for production, R12–R14 as demand appears.

## 5. Open questions for the reviewer

- Should the workspace zone (R4) live in this service, or should the agent
  runtime keep a mutable scratch area elsewhere and use Infimount only for
  published artifacts? The second keeps ADR 0012's create-only scope but leaves
  the distributed-scratch problem unsolved.
- Is tenant-wide or named-user sharing (R3) in scope, or only "same user,
  different client, longer lifetime"?
- Which state store is acceptable as a dependency for R5?
- Does a hosted shared workspace still fit the product thesis, or should it be a
  separate repository that reuses `infimount_core`?
