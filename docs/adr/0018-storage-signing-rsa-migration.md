# ADR 0018: Supported storage signing migration and Rust 1.95

- Status: accepted for implementation, qualification required before merge
- Decision date: 2026-12-15
- User approval: remove the inherited RSA storage-signing exception in
  [issue #285](https://github.com/infimount/infimount/issues/285)
- Supersedes the Rust 1.94 build baseline in
  [ADR 0003](0003-native-secret-storage.md) and
  [ADR 0004](0004-bundled-mcp-sidecar.md)

## Problem

Before this migration, the storage dependency graph retained `rsa 0.9.10` through Reqsign 3.x.
Configured Google Cloud Storage service-account credentials use its private-key
JWT signing path. Upgrading the separate hosted JWT verifier to `rsa 0.10.0`
does not remove that storage dependency. The
[Marvin timing advisory](https://github.com/RustSec/advisory-db/blob/main/crates/rsa/RUSTSEC-2023-0071.md)
is fixed in `rsa >=0.10.0`.

The maintained upstream migration is
[OpenDAL 0.60.0](https://github.com/apache/opendal/releases/tag/v0.60.0), whose
Reqsign 4.x stack uses
[`reqsign-crypto-rustcrypto 1.0.0`](https://docs.rs/crate/reqsign-crypto-rustcrypto/1.0.0/source/Cargo.toml)
and patched RSA. OpenDAL 0.60.0 requires Rust 1.95. Keeping the old compiler
contract would require a separately supported backport, rather than a compatible
lockfile update.

## Decision

Use OpenDAL 0.60.0 and its supported Reqsign crypto provider. Raise the workspace
minimum Rust version to 1.95 and pin compiler qualification, native Python
packages and hosted image builds to 1.95.0. Update build instructions and the
release-policy checks together. The minimum compiler version is an explicit
compatibility change for source consumers. It does not change the Python ABI
contract or require consumers of native release artifacts to install Rust.

Keep the existing storage providers and storage authority boundaries. Adapt the
changed OpenDAL capability, metadata and operation APIs while retaining the
existing storage qualification. This migration does not enable disabled FTP or
add new providers.

Use a version-independent `Rust MSRV` check name. The job installs and invokes
the exact declared compiler version. Before merging, replace the previous
`Rust MSRV 1.94.0` context in the active main ruleset after the new context passes
on the reviewed PR head. Preserve its GitHub Actions app binding, the other 20
required contexts, strict freshness and the empty CI bypass list.

### Content type handling

MCP `write_file` passes `content_type` as a best-effort hint under the OpenDAL
0.60 contract. A backend can accept a write without retaining that hint. A
workflow that requires a particular stored content type must verify it through
stat after writing. Hosted managed metadata and the fixed content-type and
content-disposition headers for presigned downloads retain their strict
postconditions.

### Already admitted file readers

Retirement fences new access to an immutable managed revision, while a reader
that already pinned the revision must be able to finish. OpenDAL 0.60's
[ordinary FS reader](https://github.com/apache/opendal/blob/v0.60.0/core/services/fs/src/reader.rs)
reopens a path and obtains its metadata before reading. Reopening the
procfs path of a retired NFS inode does not establish the required descriptor
lifetime contract. The independent-mount qualification exposed `ESTALE` when
the first byte was requested after retirement.

Use a private read-only service through OpenDAL's supported `Service` and
`PositionRead` APIs. It reads from the already validated, retained descriptor,
with positioned OS reads on Tokio's blocking pool. OpenDAL continues to plan
ranges and stream bounded buffers. This keeps pinning synchronous and byte
reads lazy, without a dependency fork, content prefetch or a change to the
retirement protocol. Ordinary metadata and writes continue through the FS
service. The adapter is an explicit part of Infimount's confinement boundary.

The existing retire-before-first-byte NFS assertion remains unchanged. Range,
descriptor lifetime, cancellation retention and single-worker progress are
required regression checks for this adapter.

## Qualification and audit removal

1. Resolve the entire workspace with every member feature and no Cargo platform
   filter. A dependency guard rejects any RSA package below the fixed 0.10.0
   baseline, including aliases, native target conditions and build/dev
   dependencies. Absence of RSA is also permitted.
2. Exercise the production GCS service-account credential path against a
   controlled token endpoint. Verify the actual JWT signature and its expected
   claims, reject tampered or incorrectly signed assertions, and prove the issued
   credential reaches the controlled storage endpoint.
3. Pass the affected provider and hosted identity qualification, the declared
   compiler check, all supported native package targets and a fresh audit on the
   reviewed source.
4. Remove only the `RUSTSEC-2023-0071` audit ignore and the obsolete RSA exception
   explanation after the dependency and signing evidence passes. Retain the
   separately scoped X25519 exception and its existing guard.

The normal dependency audit, also reused by the release workflow, runs
[`check-rsa-patched.mjs`](../../scripts/check-rsa-patched.mjs). Its regressions
cover old RSA alongside a patched signer, platform-specific and aliased paths,
omitted workspace features and incomplete resolution metadata. A passing hosted
JWT verifier test alone cannot satisfy the storage-signing requirement.

Historical qualification reports retain the compiler and binary digest used for
their original run. They are not rewritten to claim that Rust 1.95 was tested
before this migration.

## SFTP compatibility change

OpenDAL 0.60 uses a built-in SSH client. Its
[documented differences from OpenSSH](https://github.com/apache/opendal/blob/v0.60.0/core/services/sftp/src/docs.md#differences-from-the-openssh-client)
are part of this migration. It does not read `~/.ssh/config`, including `Host`
aliases, `HostName`, `User`, `Port` or `IdentityFile`, and does not run
`ProxyJump` or `ProxyCommand`. Existing configurations must provide the actual
endpoint, user and private-key path explicitly, or use an independently managed
tunnel with the correct verified host identity. Infimount does not emulate
OpenSSH configuration.

On Unix, a passphrase-protected key can be loaded into the agent identified by
`SSH_AUTH_SOCK`, with Infimount's `privateKeyPath` unset. Configuring that encrypted
key path explicitly fails with `ConfigInvalid`. User and host certificates are
unsupported. Infimount retains key-based SFTP on Linux/macOS and keeps Windows
SFTP disabled. Upstream's new Windows and password support does not enable those
features in Infimount. See the
[configuration migration notes](../backend-capabilities.md#sftp-configuration-migration-in-v082).

## Alternatives considered

| Alternative | Decision |
| --- | --- |
| Keep the RSA audit ignore indefinitely | Does not remove the affected signing implementation |
| Force RSA 0.10 into Reqsign 3.x | Crosses an unsupported crypto API boundary |
| Vendor a private crypto fork or backport | Adds maintenance and signing code ownership when a supported upstream migration exists |
| Upgrade only the hosted JWT verifier | Leaves the affected storage signing path in the graph |
| Raise the compiler without native qualification | Does not establish package and deployment compatibility |
