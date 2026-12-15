# Backend Capability Matrix

Infimount uses OpenDAL capabilities at runtime. A backend being listed here does not mean every account, bucket, container, or server has every feature enabled.
Use the desktop **Validate** action to check the effective capabilities for a configured storage. Validation is a desktop control-plane operation and is not exposed through public MCP. It reports grouped browse, mutation, sharing/versioning, and metadata capabilities, plus sanitized fix hints and MCP readiness notes.

This matrix tracks the latest stable release and the current `main` branch. The current stable release is v0.8.1. Active v0.8.2 development continues to use the same OpenDAL-first capability boundary unless a documented change explicitly updates this matrix.

## OpenDAL-First Storage Policy

OpenDAL is Infimount's storage abstraction boundary. File operations should stay routed through OpenDAL-backed core/MCP layers rather than provider-specific SDKs or custom per-provider implementations.

This means future features should be designed around capabilities exposed through OpenDAL. If a feature requires backend-specific primitives that are not available through the common OpenDAL path, prefer a backend-agnostic UX fallback, capability detection, or clear "not supported" state over adding provider-specific storage code.

For backend expansion, a backend is not considered product-ready until it has an OpenDAL operator builder, desktop schema, MCP builder support, capability coverage, automated tests, and documentation. Optional write-time user metadata is capability-gated: Infimount only sends requested metadata when OpenDAL reports `write_with_user_metadata`, and otherwise returns an explicit unsupported-backend error instead of silently dropping metadata. OpenDAL 0.56.0 also introduced a Volcengine TOS service crate, but its Rust backend currently reports no read/write/list/stat capability, so Infimount does not expose it as a user-selectable storage yet.

| Backend                   | Browse/read/write | Presigned download links | Object versions          | Notes                                                                       |
| ------------------------- | ----------------- | ------------------------ | ------------------------ | --------------------------------------------------------------------------- |
| Local filesystem          | Yes               | No                       | No                       | Local paths are direct filesystem operations.                               |
| Amazon S3 / S3-compatible | Yes               | Backend-dependent        | Backend/config-dependent | Versioning requires bucket support and versioning enabled. Optional `defaultAcl` is passed through OpenDAL for writes. |
| Backblaze B2              | Yes               | Yes                      | No                       | Native OpenDAL B2 backend. Supports capability-gated write-time user metadata when OpenDAL reports `write_with_user_metadata`. |
| Aliyun OSS                | Yes               | Yes                      | Backend/config-dependent | Object storage through OpenDAL. Generic rename and create-directory capabilities are not exposed. |
| Tencent COS               | Yes               | Yes                      | Backend/config-dependent | Object storage through OpenDAL. Generic rename and create-directory capabilities are not exposed. |
| Huawei OBS                | Yes               | Yes                      | Backend/config-dependent | Object storage through OpenDAL. Generic rename and create-directory capabilities are not exposed. |
| Azure Blob Storage        | Yes               | Backend-dependent        | Backend/config-dependent | Version behavior depends on account/container support and configuration.    |
| Google Cloud Storage      | Yes               | Backend-dependent        | Backend/config-dependent | Versioning requires object versioning/generation support and configuration. |
| Google Drive              | Yes               | No                       | No                       | OAuth-backed Google Drive through OpenDAL. The desktop app can guide connection with a local loopback OAuth + PKCE flow, or advanced users can provide tokens manually. See [Guided OAuth for Google Drive and Microsoft OneDrive](oauth-drive-setup.md). Tokens stay local. |
| Microsoft OneDrive        | Yes               | No                       | Config-dependent         | OAuth-backed OneDrive Personal through OpenDAL. The desktop app can guide connection with a local loopback OAuth + PKCE flow, or advanced users can provide tokens manually. See [Guided OAuth for Google Drive and Microsoft OneDrive](oauth-drive-setup.md). Enable `versioning` for version listing when the account supports it. Tokens stay local. |
| WebDAV                    | Yes               | No                       | No                       | Version tools return `ERR_VERSIONS_NOT_SUPPORTED`. Use `disableCreateDir` for servers that reject collection creation probes/placeholders. |
| SFTP                      | Yes               | No                       | No                       | Linux/macOS only. Key-based SFTP through OpenDAL. Infimount does not expose password login. Optional remote copy depends on server extension support and `enableCopy`. See the v0.8.2 configuration migration below. |
| FTP                       | No                | No                       | No                       | Remains disabled following the affected OpenDAL 0.58.x / `suppaftp` 8.x adapter (RUSTSEC-2026-0271). Re-enabling it requires separate qualification of a released adapter using `suppaftp >=10.0.2`. |

## SFTP Configuration Migration in v0.8.2

The OpenDAL 0.60 migration on `main` changes SFTP from an OpenSSH subprocess to
a built-in client. This section applies to that v0.8.2 source, while the published
v0.8.1 release retains its earlier behavior. The
[upstream SFTP contract](https://github.com/apache/opendal/blob/v0.60.0/core/services/sftp/src/docs.md#differences-from-the-openssh-client)
defines these differences:

| Existing setup | Configuration for v0.8.2 |
| --- | --- |
| `~/.ssh/config` with `Host` aliases, `HostName`, `User`, `Port` or `IdentityFile` | Supply the actual host and port in `endpoint`, the login in `user`, and the key in `privateKeyPath`. The client does not read OpenSSH configuration. |
| `ProxyJump` or `ProxyCommand` | These are unsupported. If a tunnel is required, manage it separately, configure its reachable endpoint explicitly, and verify the host key for that endpoint, including its port. |
| Passphrase-protected private key on Linux/macOS | Load the key into the Unix SSH agent before launching Infimount, preserve `SSH_AUTH_SOCK` in its environment, and leave `privateKeyPath` unset. An explicitly configured encrypted key returns `ConfigInvalid`. |
| SSH user or host certificates | Unsupported. Use a plain authentication key and a verified server key in `known_hosts`. |

Explicit endpoint, user and supported key configurations remain the supported
path. Host key verification remains controlled by `knownHostsStrategy`: `Strict`
rejects unknown or changed hosts, `Add` records an unknown key before accepting
it, and `Accept` skips host-key verification. Obtain the expected fingerprint
through a trusted channel before recording a key. A forwarded localhost endpoint
has its own `[host]:port` entry.

Infimount continues to disable SFTP on Windows and exposes key-based
authentication only. OpenDAL's additional Windows and password features are not
enabled by this migration. Remote copy still needs both `enableCopy` and the
server's `copy-data` extension. See
[ADR 0018](adr/0018-storage-signing-rsa-migration.md) for the dependency decision.

## Atomic No-Overwrite Writes

MCP `write_file` with `overwrite=false` requires an atomic create-if-absent write (`write_with_if_not_exists`). Backends that cannot guarantee atomic no-overwrite return `ERR_BACKEND_UNSUPPORTED` for no-overwrite writes instead of falling back to a stat-then-write sequence that could race and silently overwrite an existing object. Use the desktop **Validate** action to check a storage's effective capabilities, including atomic create-if-absent support.

## Error Semantics

Version-aware tools return deterministic MCP errors:

- `ERR_VERSIONS_NOT_SUPPORTED`: the backend cannot support versions.
- `ERR_VERSIONS_NOT_ENABLED`: the backend can support versions, but this storage is configured or detected as not version-enabled.
- `ERR_STORAGE_READ_ONLY`: a mutation was attempted on a read-only storage.
- `ERR_BACKEND_UNSUPPORTED`: a non-version capability such as presigned links is not available for that backend.

## Validation Output

The desktop **Validate** action reports:

- `valid`: whether the storage could be reached with the configured root, bucket, container, or prefix.
- `details`: a sanitized result message such as success, timeout, permission denied, missing target, or invalid local root.
- `capabilities`: OpenDAL-reported booleans for list, stat, read, write, delete, copy, rename, create directory, presigned reads, object versions, and write-time user metadata.
- `fix_hints`: actionable next steps that avoid echoing raw credentials or full secret-bearing config.
- `warnings`: advisory MCP readiness notes, such as disabled storage, not exposed to MCP, writable MCP exposure, or presigned-link capability.

Validation does not automatically change storage exposure or MCP settings.

## Recommended Validation Before Exposing a Storage

1. Add or edit the storage in Infimount.
2. Run Validate.
3. Confirm the effective capabilities match the intended MCP exposure.
4. Review MCP readiness notes, especially writable exposed storage or presigned download-link support.
5. Set `read_only=true` for storages that agents should not mutate.
6. Keep `mcp_exposed=false` for storages that should remain desktop-only.
