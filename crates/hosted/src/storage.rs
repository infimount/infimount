//! One authority boundary shared by hosted MCP and artifact transfer routes.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use futures::{io::AsyncReadExt, TryStreamExt};
use infimount_core::hosted_io::{
    validate_relative_path, ConfinedRoot, FileIdentity, PinnedFile, StagedFile,
};
use infimount_core::{CoreError, Source, SourceKind};
use infimount_mcp::{evaluate_storage_policy, McpOperation, PolicyDecision, StorageRecord};
use opendal::Operator;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::Principal;
use crate::config::{Grant, HostedConfig};
use crate::error::{HostedError, Result};
use crate::state::StateStore;

pub struct StoragePlane {
    config: Arc<HostedConfig>,
    storages: HashMap<String, Arc<HostedStorage>>,
    cursors: Mutex<HashMap<String, Cursor>>,
    readiness_busy: Arc<AtomicBool>,
    shared: Option<crate::state::SharedState>,
    shared_healthy: AtomicBool,
    shared_cursor_key: OnceLock<[u8; 32]>,
    file_workers: Arc<tokio::sync::Semaphore>,
}

struct ReadinessProbe(Arc<AtomicBool>);

struct FileResources {
    _permit: tokio::sync::OwnedSemaphorePermit,
    _request: Option<Arc<dyn Send + Sync>>,
    _additional: Option<Arc<dyn Send + Sync>>,
}

impl Drop for ReadinessProbe {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) struct HostedStorage {
    pub record: StorageRecord,
    backend: Backend,
    presigner: Option<crate::presign::S3Presigner>,
    cleanup_failed: Arc<AtomicBool>,
}

enum Backend {
    Local(ConfinedRoot),
    ManagedFile(infimount_core::managed_file::ManagedFileRoot),
    Remote(Operator),
}

#[derive(Clone)]
pub(crate) struct AuthorizedObject {
    pub storage: Arc<HostedStorage>,
    pub relative: String,
    pub canonical: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ObjectIdentity {
    pub size: u64,
    pub(crate) version: Option<String>,
    pub(crate) etag: Option<String>,
    #[serde(skip)]
    local: Option<FileIdentity>,
}

pub(crate) struct PreparedRead {
    pub object: AuthorizedObject,
    pub identity: ObjectIdentity,
    operator: Operator,
    key: String,
    _pin: Option<PinnedFile>,
}

impl PreparedRead {
    pub(crate) async fn presign_download(
        &self,
        ttl_seconds: u64,
        allow_required_headers: bool,
    ) -> Result<crate::presign::SignedTransfer> {
        if !(1..=900).contains(&ttl_seconds)
            || self.identity.local.is_some()
            || self.object.storage.record.backend != "s3"
        {
            return Err(HostedError::Unsupported);
        }
        let info = self.operator.info();
        let capability = info.capability();
        if !capability.presign_read() {
            return Err(HostedError::Unsupported);
        }
        // OpenDAL 0.60 treats presentation headers as best effort. The signed
        // URL is checked below for every required response override and binding.
        let mut options = opendal::options::ReadOptions {
            override_content_disposition: Some("attachment".into()),
            override_content_type: Some("application/octet-stream".into()),
            override_cache_control: Some("private, no-store".into()),
            ..opendal::options::ReadOptions::default()
        };
        let binding = if let Some(version) = &self.identity.version {
            if version.is_empty()
                || version == "null"
                || version.len() > 4096
                || !capability.read_with_version()
            {
                return Err(HostedError::Unsupported);
            }
            options.version = Some(version.clone());
            "version"
        } else if let Some(etag) = &self.identity.etag {
            if !allow_required_headers
                || etag.is_empty()
                || etag.len() > 512
                || etag == "*"
                || !capability.read_with_if_match()
            {
                return Err(HostedError::Unsupported);
            }
            options.if_match = Some(etag.clone());
            "etag"
        } else {
            return Err(HostedError::Unsupported);
        };
        let signed = crate::presign::SignedTransfer::from_opendal(
            self.operator
                .presign_read_options(&self.key, Duration::from_secs(ttl_seconds), options)
                .await
                .map_err(map_storage)?,
            binding,
        )?;
        if signed.method != "GET" || (!allow_required_headers && !signed.headers.is_empty()) {
            return Err(HostedError::Unsupported);
        }
        let url = reqwest::Url::parse(&signed.url).map_err(|_| HostedError::Unsupported)?;
        let query = url
            .query_pairs()
            .collect::<std::collections::BTreeMap<_, _>>();
        if query
            .get("response-content-disposition")
            .map(|v| v.as_ref())
            != Some("attachment")
            || query.get("response-content-type").map(|v| v.as_ref())
                != Some("application/octet-stream")
            || query.get("response-cache-control").map(|v| v.as_ref()) != Some("private, no-store")
            || (binding == "version"
                && query.get("versionId").map(|v| v.as_ref()) != self.identity.version.as_deref())
            || (binding == "etag" && signed.headers.get("if-match") != self.identity.etag.as_ref())
        {
            return Err(HostedError::Unsupported);
        }
        Ok(signed)
    }

    pub async fn reader(
        &self,
        offset: u64,
        end: u64,
    ) -> Result<Box<dyn futures::io::AsyncRead + Unpin + Send>> {
        if let Some(pin) = &self._pin {
            return Ok(Box::new(
                pin.reader_with_retention(offset, end, crate::transport::current_resource_lease())
                    .map_err(map_core)?,
            ));
        }
        let mut request = self.operator.reader_with(&self.key);
        if self.identity.local.is_none() {
            if let Some(version) = &self.identity.version {
                if !self.operator.info().capability().read_with_version() {
                    return Err(HostedError::Unsupported);
                }
                request = request.version(version);
            } else if let Some(etag) = &self.identity.etag {
                if !self.operator.info().capability().read_with_if_match() {
                    return Err(HostedError::Unsupported);
                }
                request = request.if_match(etag);
            } else {
                return Err(HostedError::Unsupported);
            }
        }
        Ok(Box::new(
            request
                .await
                .map_err(map_storage)?
                .into_futures_async_read(offset..end)
                .await
                .map_err(map_storage)?,
        ))
    }
}

#[derive(Clone)]
struct Cursor {
    owner: String,
    canonical: String,
    revision: u64,
    expires: Instant,
    backend: Option<String>,
    offset: usize,
}

fn within(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn matches_principal(grant: &Grant, principal: &Principal) -> bool {
    grant.issuer == principal.issuer
        && grant.subject == principal.subject
        && grant.tenant == principal.tenant
        && grant
            .client_id
            .as_ref()
            .is_none_or(|client| client == &principal.client_id)
}

/// Admission capacities do not change the authority of existing records.
/// Preserve the historical hashes so an upgrade cannot strand an existing store.
pub(crate) fn state_fingerprints(
    config: &HostedConfig,
    include_backend: bool,
) -> Result<(String, String)> {
    let (current, legacy, _) = policy_fingerprints(config, include_backend)?;
    Ok((current, legacy))
}

pub(crate) fn accepted_state_fingerprint(
    config: &HostedConfig,
    include_backend: bool,
    saved: &str,
) -> Result<bool> {
    let (current, legacy, with_capacities) = policy_fingerprints(config, include_backend)?;
    if saved == current || saved == legacy || saved == with_capacities {
        return Ok(true);
    }
    // Enabling the new, separately scoped user library must not orphan existing
    // agent files. Accept only that additive permission change. Issuer, tenant,
    // storage, agent permissions and every other durable policy stay identical.
    let mut prior = config.clone();
    if let Some(workspace) = prior.workspace.as_mut() {
        let changed = workspace
            .delegates
            .iter()
            .any(|delegate| delegate.library_read || delegate.library_write);
        for delegate in &mut workspace.delegates {
            delegate.library_read = false;
            delegate.library_write = false;
        }
        workspace
            .delegates
            .retain(|delegate| delegate.read || delegate.write);
        if changed && !workspace.delegates.is_empty() {
            let (current, legacy, capacities) = policy_fingerprints(&prior, include_backend)?;
            return Ok(saved == current || saved == legacy || saved == capacities);
        }
    }
    Ok(false)
}

fn policy_fingerprints(
    config: &HostedConfig,
    include_backend: bool,
) -> Result<(String, String, String)> {
    use sha2::{Digest, Sha256};
    let mut policy = json!({"public_url":config.public_url,"auth":config.auth,
        "storages":config.storages.iter().map(|s| &s.record).collect::<Vec<_>>(),
        "grants":config.grants,"limits":config.limits,"audit":config.audit,
        "quotas":config.state.quotas(),"retention":config.state.retention(),
        "delivery":config.delivery,"events":config.events});
    if let Some(workspace) = &config.workspace {
        policy["workspace"] = serde_json::to_value(workspace).map_err(|_| HostedError::Internal)?;
    }
    if let Some(replication) = &config.replication {
        policy["replication"] =
            serde_json::to_value(replication).map_err(|_| HostedError::Internal)?;
    }
    if include_backend {
        if let Some(capacities) = config.state.capacities() {
            // Before optional admission caps, omitted fields had these defaults.
            // Reconstruct only that exact policy. An old custom configuration
            // must first upgrade with its original explicit capacities.
            policy["postgres_capacities"] = json!({
                "max_objects": capacities.max_objects.unwrap_or(1_000_000),
                "max_receipts": capacities.max_receipts.unwrap_or(100_000),
                "max_events": capacities.max_events.unwrap_or(100_000),
            });
        }
    }
    let legacy = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&policy).map_err(|_| HostedError::Internal)?)
    );
    policy
        .as_object_mut()
        .ok_or(HostedError::Internal)?
        .remove("audit");
    let with_capacities = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&policy).map_err(|_| HostedError::Internal)?)
    );
    policy
        .as_object_mut()
        .ok_or(HostedError::Internal)?
        .remove("postgres_capacities");
    let current = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&policy).map_err(|_| HostedError::Internal)?)
    );
    Ok((current, legacy, with_capacities))
}

impl StoragePlane {
    pub fn new(config: Arc<HostedConfig>) -> Result<Self> {
        config.validate()?;
        let shared = crate::state::SharedState::open_with_replication(
            &config.state,
            config.events.enabled(),
            config.replication.clone(),
        )?;
        if !cfg!(target_os = "linux") {
            return Err(HostedError::Unsupported);
        }
        let mut storages = HashMap::new();
        for storage in &config.storages {
            let resolved = storage.resolved_record()?;
            let presigner = if resolved.backend == "s3" {
                Some(crate::presign::S3Presigner::from_record(&resolved)?)
            } else {
                None
            };
            let backend = match resolved.backend.as_str() {
                "local" => {
                    let path = resolved
                        .config
                        .get("root")
                        .and_then(Value::as_str)
                        .ok_or(HostedError::Config("local root missing"))?;
                    if config.state.enabled() && config.workspace.is_some() {
                        Backend::ManagedFile(
                            infimount_core::managed_file::ManagedFileRoot::open(
                                std::path::Path::new(path),
                            )
                            .map_err(map_core)?,
                        )
                    } else {
                        let root =
                            ConfinedRoot::open(std::path::Path::new(path)).map_err(map_core)?;
                        // These prefixes are operator-provisioned deployment config,
                        // never values supplied by a token or request.
                        for grant in config
                            .grants
                            .iter()
                            .filter(|grant| grant.storage_id == resolved.id && grant.create)
                        {
                            root.ensure_directory(&grant.prefix).map_err(map_core)?;
                        }
                        Backend::Local(root)
                    }
                }
                "s3" => {
                    let source = Source {
                        id: resolved.id.clone(),
                        name: resolved.name.clone(),
                        kind: SourceKind::S3,
                        root: String::new(),
                        config: resolved.config.clone(),
                    };
                    let operator = infimount_core::registry::build_hosted_s3_operator(&source)
                        .map_err(map_core)?;
                    if !operator.info().capability().write_with_if_not_exists() {
                        return Err(HostedError::Unsupported);
                    }
                    Backend::Remote(operator)
                }
                _ => return Err(HostedError::Unsupported),
            };
            // Do not retain expanded credentials in the public policy record.
            storages.insert(
                storage.record.name.clone(),
                Arc::new(HostedStorage {
                    record: storage.record.clone(),
                    backend,
                    presigner,
                    cleanup_failed: Arc::new(AtomicBool::new(false)),
                }),
            );
        }
        Ok(Self {
            file_workers: Arc::new(tokio::sync::Semaphore::new(
                config.limits.global_concurrency,
            )),
            config,
            storages,
            cursors: Mutex::new(HashMap::new()),
            readiness_busy: Arc::new(AtomicBool::new(false)),
            shared,
            shared_healthy: AtomicBool::new(true),
            shared_cursor_key: OnceLock::new(),
        })
    }

    pub fn config(&self) -> &HostedConfig {
        &self.config
    }

    pub(crate) fn shared(&self) -> Option<&crate::state::SharedState> {
        self.shared.as_ref()
    }
    pub(crate) fn set_shared_health(&self, healthy: bool) {
        self.shared_healthy.store(healthy, Ordering::Release);
    }

    async fn file_task<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> infimount_core::Result<T> + Send + 'static,
    ) -> Result<T> {
        let resources = self.file_resources(None).await?;
        tokio::task::spawn_blocking(move || {
            let _resources = resources;
            operation()
        })
        .await
        .map_err(|_| HostedError::Unavailable)?
        .map_err(map_core)
    }

    async fn file_resources(
        &self,
        additional: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Arc<dyn Send + Sync>> {
        let permit = self
            .file_workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| HostedError::Unavailable)?;
        Ok(Arc::new(FileResources {
            _permit: permit,
            _request: crate::transport::current_resource_lease(),
            _additional: additional,
        }))
    }

    pub(crate) async fn initialize_shared(&self) -> Result<()> {
        self.initialize_shared_mode(false).await
    }

    /// Explicit deployment bootstrap. Serving processes never create a missing
    /// replicated ledger, including after all pods have lost their local disks.
    pub async fn initialize_replicated_state(&self) -> Result<()> {
        let shared = self.shared.as_ref().ok_or(HostedError::Unsupported)?;
        if shared.replicated_binding().is_none() {
            return Err(HostedError::Config(
                "init-state requires replication configuration",
            ));
        }
        self.qualify_create_backends().await?;
        self.qualify_retention_backends().await?;
        shared.bootstrap_replicated().await?;
        self.initialize_shared_mode(true).await
    }

    async fn initialize_shared_mode(&self, bootstrap: bool) -> Result<()> {
        let Some(shared) = &self.shared else {
            return Ok(());
        };
        let (fingerprint, _) = state_fingerprints(&self.config, true)?;
        let mut transaction = Some(shared.transaction().await?);
        let metadata = transaction
            .as_mut()
            .ok_or(HostedError::Internal)?
            .metadata()
            .await?;
        let cursor_key = *metadata.cursor_key.as_bytes();
        if metadata.initialized {
            if metadata.fingerprint != fingerprint {
                // Reconstruct the old configuration rather than accepting an
                // arbitrary policy change while upgrading audit/admission data.
                if !accepted_state_fingerprint(&self.config, true, &metadata.fingerprint)? {
                    return Err(HostedError::Config(
                        "persisted state policy differs from configuration",
                    ));
                }
                let tx = transaction.as_mut().ok_or(HostedError::Internal)?;
                tx.set_fingerprint(&fingerprint).await?;
                tx.commit().await?;
            }
            return self.install_cursor_key(cursor_key);
        }
        if shared.replicated_binding().is_some() && !bootstrap {
            return Err(HostedError::Config(
                "run init-state explicitly before serving this deployment",
            ));
        }
        // Indexed backends hold the local lifetime lock. Release their
        // metadata transaction before querying the object provider.
        if shared.config().is_postgres() || shared.config().is_sqlite() {
            drop(transaction.take());
        }
        let mut prefixes = self
            .config
            .grants
            .iter()
            .filter(|g| g.create)
            .map(|g| (g.storage_id.clone(), g.prefix.clone()))
            .collect::<std::collections::BTreeSet<_>>();
        prefixes.extend(
            self.config
                .state
                .quotas()
                .iter()
                .map(|q| (q.storage_id.clone(), q.prefix.clone())),
        );
        if let Some(workspace) = &self.config.workspace {
            prefixes.insert((workspace.storage_id.clone(), workspace.prefix.clone()));
        }
        for (id, prefix) in prefixes {
            let storage = self
                .storages
                .values()
                .find(|s| s.record.id == id)
                .ok_or(HostedError::NotFound)?;
            if let Backend::ManagedFile(root) = &storage.backend {
                if root
                    .has_entries_with_retention(&prefix, Some(self.file_resources(None).await?))
                    .await
                    .map_err(map_core)?
                {
                    return Err(HostedError::Config(
                        "managed prefixes must be empty before initializing durable state",
                    ));
                }
                continue;
            }
            let Backend::Remote(op) = &storage.backend else {
                return Err(HostedError::Unsupported);
            };
            match op.stat(&prefix).await {
                Ok(meta) if meta.is_file() => {
                    return Err(HostedError::Config(
                        "managed prefixes must be empty before initializing durable state",
                    ))
                }
                Err(e) if e.kind() != opendal::ErrorKind::NotFound => return Err(map_storage(e)),
                _ => {}
            }
            let mut entries = op
                .lister_with(&format!("{prefix}/"))
                .recursive(true)
                .limit(1)
                .await
                .map_err(map_storage)?;
            while let Some(entry) = entries.try_next().await.map_err(map_storage)? {
                if !entry.metadata().is_dir() {
                    return Err(HostedError::Config(
                        "managed prefixes must be empty before initializing durable state",
                    ));
                }
            }
        }
        let mut tx = match transaction {
            Some(tx) => tx,
            None => shared.transaction().await?,
        };
        let current = tx.metadata().await?;
        if current.cursor_key.as_bytes() != &cursor_key {
            return Err(HostedError::Unavailable);
        }
        if current.initialized {
            if current.fingerprint != fingerprint {
                return Err(HostedError::Config(
                    "persisted state policy differs from configuration",
                ));
            }
            return self.install_cursor_key(cursor_key);
        }
        tx.initialize(&fingerprint).await?;
        tx.commit().await?;
        self.install_cursor_key(cursor_key)
    }

    fn install_cursor_key(&self, cursor_key: [u8; 32]) -> Result<()> {
        if self.shared_cursor_key.get_or_init(|| cursor_key) != &cursor_key {
            return Err(HostedError::Unavailable);
        }
        Ok(())
    }

    pub(crate) async fn ensure_live_object(
        &self,
        object: &AuthorizedObject,
    ) -> Result<Option<u64>> {
        let Some(shared) = &self.shared else {
            return Ok(None);
        };
        let mut tx = shared.read_transaction().await?;
        tx.ensure_object_live(
            &object.storage.record.id,
            &object.relative,
            crate::now_epoch_seconds(),
        )
        .await
    }

    pub async fn ready(&self) -> Result<()> {
        if let Some(shared) = &self.shared {
            if !self.shared_healthy.load(Ordering::Acquire)
                || !shared
                    .read_transaction()
                    .await?
                    .metadata()
                    .await?
                    .initialized
            {
                return Err(HostedError::Unavailable);
            }
        }
        // Public readiness timeouts must not queue additional filesystem work
        // while an earlier non-cancellable metadata operation is still running.
        self.readiness_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| HostedError::Unavailable)?;
        let probe = Arc::new(ReadinessProbe(self.readiness_busy.clone()));
        for storage in self.storages.values() {
            if storage.cleanup_failed.load(Ordering::Acquire) {
                return Err(HostedError::Unavailable);
            }
            match &storage.backend {
                Backend::ManagedFile(root) => root
                    .check_with_retention(Some(self.file_resources(Some(probe.clone())).await?))
                    .await
                    .map_err(map_core)?,
                Backend::Local(root) => {
                    root.stat_with_retention("", Some(probe.clone()))
                        .await
                        .map_err(map_core)?;
                }
                Backend::Remote(op) => {
                    op.check().await.map_err(map_storage)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn authorize(
        &self,
        principal: &Principal,
        path: &str,
        operation: McpOperation,
    ) -> Result<AuthorizedObject> {
        principal.ensure_live()?;
        let relative = path.strip_prefix('/').ok_or(HostedError::InvalidRequest)?;
        validate_relative_path(relative, false).map_err(|_| HostedError::InvalidRequest)?;
        let (name, relative) = relative.split_once('/').ok_or(HostedError::NotFound)?;
        let scope = match operation {
            McpOperation::Write | McpOperation::Upload | McpOperation::Mkdir => "infimount:create",
            McpOperation::PresignDownloadLink => "infimount:download",
            McpOperation::Read | McpOperation::Metadata | McpOperation::List => "infimount:read",
            _ => return Err(HostedError::Forbidden),
        };
        if !principal.has_scope(scope) {
            return Err(HostedError::Forbidden);
        }
        let storage = self.storages.get(name).ok_or(HostedError::NotFound)?;
        // Workspace revisions are private, even under a broad artifact grant.
        if self.config.workspace.as_ref().is_some_and(|workspace| {
            workspace.storage_id == storage.record.id && within(relative, &workspace.prefix)
        }) {
            return Err(HostedError::NotFound);
        }
        if !self.config.grants.iter().any(|grant| {
            matches_principal(grant, principal)
                && grant.storage_id == storage.record.id
                && within(relative, &grant.prefix)
                && match operation {
                    McpOperation::Write | McpOperation::Upload | McpOperation::Mkdir => {
                        grant.create
                    }
                    McpOperation::PresignDownloadLink => grant.download && grant.read,
                    _ => grant.read,
                }
        }) {
            return Err(HostedError::NotFound);
        }
        if !storage.record.enabled || !storage.record.mcp_exposed {
            return Err(HostedError::NotFound);
        }
        let evaluation =
            evaluate_storage_policy(&storage.record, relative, operation, false, false)
                .map_err(|_| HostedError::Forbidden)?;
        if !matches!(evaluation.decision, PolicyDecision::Allow) {
            return Err(HostedError::Forbidden);
        }
        if operation.is_write_like() && storage.cleanup_failed.load(Ordering::Acquire) {
            return Err(HostedError::Unavailable);
        }
        Ok(AuthorizedObject {
            storage: storage.clone(),
            relative: relative.into(),
            canonical: path.into(),
        })
    }

    /// Only the trusted workspace receiver can derive a physical revision path.
    pub(crate) fn authorize_workspace(
        &self,
        principal: &Principal,
        scope: &crate::workspace_auth::WorkspaceScope,
        revision: &str,
        operation: crate::workspace_auth::WorkspaceOperation,
    ) -> Result<AuthorizedObject> {
        let config = self
            .config
            .workspace
            .as_ref()
            .ok_or(HostedError::NotFound)?;
        crate::workspace_auth::authorize(config, principal, scope, operation)?;
        let relative = config.version_path(scope, revision)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == config.storage_id)
            .ok_or(HostedError::NotFound)?;
        if !storage.record.enabled || !storage.record.mcp_exposed {
            return Err(HostedError::NotFound);
        }
        let mcp_operation = match operation {
            crate::workspace_auth::WorkspaceOperation::Read => McpOperation::Read,
            crate::workspace_auth::WorkspaceOperation::Write => McpOperation::Write,
        };
        let evaluation =
            evaluate_storage_policy(&storage.record, &relative, mcp_operation, false, false)
                .map_err(|_| HostedError::Forbidden)?;
        if !matches!(evaluation.decision, PolicyDecision::Allow) {
            return Err(HostedError::Forbidden);
        }
        if mcp_operation.is_write_like() && storage.cleanup_failed.load(Ordering::Acquire) {
            return Err(HostedError::Unavailable);
        }
        Ok(AuthorizedObject {
            storage: storage.clone(),
            canonical: format!("/{}/{}", storage.record.name, relative),
            relative,
        })
    }

    /// Read the exact immutable version selected by the workspace transaction.
    /// The latest version at the provider is deliberately not used as authority.
    pub(crate) async fn read_workspace_revision(
        &self,
        principal: &Principal,
        scope: &crate::workspace_auth::WorkspaceScope,
        revision: &str,
        object: &crate::state::CommittedObject,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>> {
        if length == 0 || length > self.config.limits.inline_bytes as u64 {
            return Err(HostedError::Limit);
        }
        let authorized = self.authorize_workspace(
            principal,
            scope,
            revision,
            crate::workspace_auth::WorkspaceOperation::Read,
        )?;
        if object.storage_id != authorized.storage.record.id
            || object.path != authorized.relative
            || object.delete_pending
            || object
                .version
                .as_ref()
                .is_none_or(|value| value.is_empty() || value == "null")
        {
            return Err(HostedError::Unavailable);
        }
        if offset > object.size_bytes {
            return Err(HostedError::InvalidRequest);
        }
        let (operator, key, pin) = match &authorized.storage.backend {
            Backend::Remote(operator) => (operator.clone(), authorized.relative.clone(), None),
            Backend::ManagedFile(root) => {
                let root = root.clone();
                let path = authorized.relative.clone();
                let version = object.version.clone().ok_or(HostedError::Unavailable)?;
                let pin = self.file_task(move || root.pin(&path, &version)).await?;
                (pin.operator().clone(), pin.key().to_owned(), Some(pin))
            }
            Backend::Local(_) => return Err(HostedError::Unsupported),
        };
        let source = PreparedRead {
            object: authorized.clone(),
            identity: ObjectIdentity {
                size: object.size_bytes,
                version: object.version.clone(),
                etag: object.etag.clone(),
                local: None,
            },
            operator,
            key,
            _pin: pin,
        };
        let end = object.size_bytes.min(offset.saturating_add(length));
        if end == offset {
            return Ok(Vec::new());
        }
        let mut reader = source.reader(offset, end).await?.take(end - offset + 1);
        let mut bytes = Vec::with_capacity((end - offset) as usize);
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| HostedError::Unavailable)?;
        if bytes.len() as u64 != end - offset {
            return Err(HostedError::Conflict);
        }
        self.authorize_workspace(
            principal,
            scope,
            revision,
            crate::workspace_auth::WorkspaceOperation::Read,
        )?;
        Ok(bytes)
    }

    pub async fn list(
        &self,
        principal: &Principal,
        path: &str,
        limit: u32,
        cursor: Option<String>,
    ) -> Result<Value> {
        principal.ensure_live()?;
        if limit == 0 || limit > 200 {
            return Err(HostedError::InvalidRequest);
        }
        if path == "/" {
            if cursor.is_some() {
                return Err(HostedError::InvalidRequest);
            }
            let mut entries = Vec::new();
            for grant in self
                .config
                .grants
                .iter()
                .filter(|grant| matches_principal(grant, principal) && grant.read)
            {
                if let Some(storage) = self
                    .storages
                    .values()
                    .find(|storage| storage.record.id == grant.storage_id)
                {
                    let path = format!("/{}/{}", storage.record.name, grant.prefix);
                    if self.authorize(principal, &path, McpOperation::List).is_ok() {
                        entries.push(json!({"name":grant.prefix.rsplit('/').next(),"path":path,"entry_type":"dir"}));
                    }
                }
            }
            entries.sort_by_key(|entry| entry["path"].as_str().unwrap_or_default().to_owned());
            entries.dedup();
            if entries.len() > limit as usize {
                return Err(HostedError::Limit);
            }
            return Ok(json!({"path":"/","entries":entries,"next_cursor":null,"truncated":false}));
        }
        let object = self.authorize(principal, path, McpOperation::List)?;
        let old = if let Some(cursor) = cursor {
            if let Some(shared) = &self.shared {
                let mut tx = shared.transaction().await?;
                let now = crate::now_epoch_seconds();
                let old = tx
                    .claim_cursor(
                        &cursor,
                        &principal.owner_key(),
                        path,
                        object.storage.record.revision,
                        now,
                    )
                    .await?;
                tx.commit().await?;
                Some(Cursor {
                    owner: old.owner,
                    canonical: old.canonical,
                    revision: old.revision,
                    expires: Instant::now()
                        + Duration::from_secs(old.expires_at.saturating_sub(now)),
                    backend: old.backend,
                    offset: old.offset,
                })
            } else {
                let mut cursors = self.cursors.lock().map_err(|_| HostedError::Internal)?;
                cursors.retain(|_, cursor| cursor.expires > Instant::now());
                let old = cursors.get(&cursor).ok_or(HostedError::NotFound)?;
                if old.owner != principal.owner_key()
                    || old.canonical != path
                    || old.revision != object.storage.record.revision
                {
                    return Err(HostedError::NotFound);
                }
                // A cursor is an owner-bound, single-use continuation. Claim it
                // under the lock before backend work so replay/concurrent requests
                // cannot create unbounded replacement cursors. A failed page can
                // be restarted from the original list query.
                cursors.remove(&cursor)
            }
        } else {
            None
        };
        let (entries, next_backend, next_offset, truncated) = match &object.storage.backend {
            Backend::ManagedFile(_) => return Err(HostedError::Unsupported),
            Backend::Local(root) => {
                let (entries, next) = root
                    .list_page_with_filter_and_retention(
                        &object.relative,
                        old.as_ref().map_or(0, |cursor| cursor.offset),
                        limit as usize,
                        |candidate| {
                            self.authorize(
                                principal,
                                &format!("/{}/{}", object.storage.record.name, candidate),
                                McpOperation::Metadata,
                            )
                            .is_ok()
                        },
                        crate::transport::current_resource_lease(),
                    )
                    .await
                    .map_err(map_core)?;
                (entries, None, next, false)
            }
            Backend::Remote(op) => {
                let filter = |candidate: &str| {
                    Ok(self
                        .authorize(
                            principal,
                            &format!(
                                "/{}/{}",
                                object.storage.record.name,
                                candidate.trim_end_matches('/')
                            ),
                            McpOperation::Metadata,
                        )
                        .is_ok())
                };
                let cursor = old.as_ref().and_then(|cursor| cursor.backend.clone());
                let page = if self.shared.is_some() {
                    let key = self
                        .shared_cursor_key
                        .get()
                        .ok_or(HostedError::Unavailable)?;
                    infimount_core::operations::list_entries_page_with_filter_and_key(
                        op,
                        &object.relative,
                        limit,
                        cursor,
                        false,
                        object.storage.record.revision,
                        key,
                        filter,
                    )
                    .await
                } else {
                    infimount_core::operations::list_entries_page_with_filter(
                        op,
                        &object.relative,
                        limit,
                        cursor,
                        false,
                        object.storage.record.revision,
                        filter,
                    )
                    .await
                }
                .map_err(map_core)?;
                (page.entries, page.next_cursor, None, page.truncated)
            }
        };
        let hidden = if let Some(shared) = &self.shared {
            let paths = entries
                .iter()
                .map(|entry| entry.path.trim_end_matches('/').to_owned())
                .collect::<Vec<_>>();
            let mut tx = shared.read_transaction().await?;
            tx.hidden_paths(
                &object.storage.record.id,
                &paths,
                crate::now_epoch_seconds(),
            )
            .await?
        } else {
            std::collections::BTreeSet::new()
        };
        let entries = entries.into_iter().filter_map(|entry| {
            let relative = entry.path.trim_end_matches('/');
            let canonical = format!("/{}/{}",object.storage.record.name,relative);
            self.authorize(principal,&canonical,McpOperation::Metadata).ok()?;
            if hidden.contains(relative) { return None; }
            Some(json!({"name":entry.name,"path":canonical,"entry_type":if entry.is_dir {"dir"} else {"file"},"size_bytes":entry.size,"modified_at":entry.modified_at,"etag":entry.etag}))
        }).collect::<Vec<_>>();
        principal.ensure_live()?;
        let next_cursor = if next_backend.is_some() || next_offset.is_some() {
            if let Some(shared) = &self.shared {
                let mut tx = shared.transaction().await?;
                let now = crate::now_epoch_seconds();
                let id = Uuid::new_v4().to_string();
                tx.insert_cursor(
                    &id,
                    crate::state::CursorRecord {
                        owner: principal.owner_key(),
                        canonical: path.into(),
                        revision: object.storage.record.revision,
                        expires_at: now
                            .saturating_add(self.config.limits.grant_ttl_seconds)
                            .min(principal.expires_at),
                        backend: next_backend,
                        offset: next_offset.unwrap_or(0),
                    },
                    &self.config.limits,
                    now,
                )
                .await?;
                tx.commit().await?;
                Some(id)
            } else {
                let mut cursors = self.cursors.lock().map_err(|_| HostedError::Internal)?;
                cursors.retain(|_, cursor| cursor.expires > Instant::now());
                if cursors.len() >= self.config.limits.max_grants
                    || cursors
                        .values()
                        .filter(|cursor| cursor.owner == principal.owner_key())
                        .count()
                        >= self.config.limits.max_grants_per_principal
                {
                    return Err(HostedError::Limit);
                }
                let id = Uuid::new_v4().to_string();
                cursors.insert(
                    id.clone(),
                    Cursor {
                        owner: principal.owner_key(),
                        canonical: path.into(),
                        revision: object.storage.record.revision,
                        expires: Instant::now()
                            + Duration::from_secs(self.config.limits.grant_ttl_seconds),
                        backend: next_backend,
                        offset: next_offset.unwrap_or(0),
                    },
                );
                Some(id)
            }
        } else {
            None
        };
        Ok(json!({"path":path,"entries":entries,"next_cursor":next_cursor,"truncated":truncated}))
    }

    pub async fn stat(&self, principal: &Principal, path: &str) -> Result<Value> {
        let object = self.authorize(principal, path, McpOperation::Metadata)?;
        self.ensure_live_object(&object).await?;
        let entry = match &object.storage.backend {
            Backend::ManagedFile(_) => return Err(HostedError::Unsupported),
            Backend::Local(root) => root
                .stat_with_retention(&object.relative, crate::transport::current_resource_lease())
                .await
                .map_err(map_core)?,
            Backend::Remote(op) => infimount_core::operations::stat_entry(op, &object.relative)
                .await
                .map_err(map_core)?,
        };
        Ok(
            json!({"path":path,"entry_type":if entry.is_dir {"dir"} else {"file"},"size_bytes":entry.size,"etag":entry.etag,"modified_at":entry.modified_at}),
        )
    }

    pub(crate) async fn prepare_read(
        &self,
        principal: &Principal,
        path: &str,
        download: bool,
    ) -> Result<PreparedRead> {
        let object = self.authorize(principal, path, McpOperation::Read)?;
        if download {
            self.authorize(principal, path, McpOperation::PresignDownloadLink)?;
        }
        let (operator, key, pin, local) = match &object.storage.backend {
            Backend::ManagedFile(_) => return Err(HostedError::Unsupported),
            Backend::Local(root) => {
                let pin = root.pin_file(&object.relative).map_err(map_core)?;
                let identity = pin.identity().map_err(|_| HostedError::NotFound)?;
                (
                    pin.operator().clone(),
                    pin.key().to_owned(),
                    Some(pin),
                    Some(identity),
                )
            }
            Backend::Remote(op) => (op.clone(), object.relative.clone(), None, None),
        };
        let metadata = match &pin {
            Some(pin) => pin
                .metadata_with_retention(crate::transport::current_resource_lease())
                .await
                .map_err(map_core)?,
            None => operator.stat(&key).await.map_err(map_storage)?,
        };
        if metadata.is_dir() {
            return Err(HostedError::InvalidRequest);
        }
        let identity = ObjectIdentity {
            size: metadata.content_length(),
            version: metadata
                .version()
                .filter(|version| !version.is_empty() && *version != "null")
                .map(str::to_owned),
            etag: metadata.etag().map(str::to_owned),
            local,
        };
        Ok(PreparedRead {
            object,
            identity,
            operator,
            key,
            _pin: pin,
        })
    }

    pub(crate) async fn check_identity(
        &self,
        principal: &Principal,
        object: &AuthorizedObject,
        expected: &ObjectIdentity,
        download: bool,
    ) -> Result<()> {
        let current = self
            .prepare_read(principal, &object.canonical, download)
            .await?;
        if current.object.storage.record.revision != object.storage.record.revision
            || &current.identity != expected
        {
            return Err(HostedError::Conflict);
        }
        Ok(())
    }

    pub async fn read(
        &self,
        principal: &Principal,
        path: &str,
        offset: u64,
        max_bytes: u64,
    ) -> Result<Value> {
        if max_bytes == 0 || max_bytes > self.config.limits.inline_bytes as u64 {
            return Err(HostedError::Limit);
        }
        let source = self.prepare_read(principal, path, false).await?;
        self.ensure_live_object(&source.object).await?;
        if offset > source.identity.size {
            return Err(HostedError::InvalidRequest);
        }
        let end = source.identity.size.min(offset.saturating_add(max_bytes));
        // A backend can ignore Range. Bound locally before allocating beyond
        // the requested bytes, with one extra byte to reject an oversized body.
        let mut reader = source.reader(offset, end).await?.take(end - offset + 1);
        let mut bytes = Vec::with_capacity((end - offset) as usize);
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| HostedError::Unavailable)?;
        if bytes.len() as u64 != end - offset {
            return Err(HostedError::Conflict);
        }
        self.check_identity(principal, &source.object, &source.identity, false)
            .await?;
        self.ensure_live_object(&source.object).await?;
        Ok(
            json!({"path":path,"encoding":"base64","content":STANDARD.encode(&bytes),"read_bytes":bytes.len(),"offset":offset,"total_size":source.identity.size,"truncated":end<source.identity.size}),
        )
    }

    pub(crate) fn new_stage(
        &self,
        principal: &Principal,
        path: &str,
        size: u64,
        content_type: Option<&str>,
    ) -> Result<(AuthorizedObject, StagedFile)> {
        if size > self.config.limits.transfer_bytes as u64 {
            return Err(HostedError::Limit);
        }
        let object = self.authorize(principal, path, McpOperation::Write)?;
        Self::check_content_type(&object, content_type)?;
        let stage = match &object.storage.backend {
            Backend::ManagedFile(_) => return Err(HostedError::Unsupported),
            Backend::Local(root) => root.new_stage(size).map_err(map_core)?,
            Backend::Remote(_) => StagedFile::temporary(size).map_err(map_core)?,
        };
        Ok((object, stage))
    }

    pub(crate) async fn commit_stage(
        &self,
        principal: &Principal,
        object: &AuthorizedObject,
        stage: &mut StagedFile,
        content_type: Option<&str>,
        valid_until: Option<Instant>,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<()> {
        if valid_until.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(HostedError::NotFound);
        }
        let authorized = self.authorize(principal, &object.canonical, McpOperation::Write)?;
        Self::check_content_type(&authorized, content_type)?;
        if authorized.storage.record.revision != object.storage.record.revision {
            return Err(HostedError::Conflict);
        }
        match &object.storage.backend {
            Backend::ManagedFile(_) => return Err(HostedError::Unsupported),
            Backend::Local(root) => {
                if let Some((parent, _)) = object.relative.rsplit_once('/') {
                    // Parent creation is independently authorized at every
                    // ancestor, and confined root traversal cannot follow links.
                    let mut prefix = String::new();
                    for segment in parent.split('/') {
                        if !prefix.is_empty() {
                            prefix.push('/');
                        }
                        prefix.push_str(segment);
                        if root
                            .stat_with_retention(
                                &prefix,
                                crate::transport::current_resource_lease(),
                            )
                            .await
                            .is_err()
                        {
                            self.authorize(
                                principal,
                                &format!("/{}/{}", object.storage.record.name, prefix),
                                McpOperation::Mkdir,
                            )?;
                            root.ensure_directory(&prefix).map_err(map_core)?;
                        }
                    }
                }
                self.authorize(principal, &object.canonical, McpOperation::Write)?;
                if valid_until.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(HostedError::NotFound);
                }
                root.publish(stage, &object.relative).map_err(map_core)?;
            }
            Backend::Remote(op) => infimount_core::hosted_io::publish_stage_checked(
                stage,
                op,
                &object.relative,
                content_type,
                Some(infimount_core::hosted_io::PublishCleanup {
                    retention,
                    failed: object.storage.cleanup_failed.clone(),
                }),
                || {
                    if valid_until.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(CoreError::Config("transfer expired".into()));
                    }
                    self.authorize(principal, &object.canonical, McpOperation::Write)
                        .map(|_| ())
                        .map_err(|_| CoreError::Config("authority expired".into()))
                },
            )
            .await
            .map_err(map_core)?,
        }
        Ok(())
    }

    pub async fn write(
        &self,
        principal: &Principal,
        path: &str,
        content: &str,
        encoding: &str,
        content_type: Option<&str>,
    ) -> Result<Value> {
        self.write_with_retention(principal, path, content, encoding, content_type, None)
            .await
    }

    pub(crate) async fn write_with_retention(
        &self,
        principal: &Principal,
        path: &str,
        content: &str,
        encoding: &str,
        content_type: Option<&str>,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Value> {
        validate_content_type(content_type)?;
        self.authorize(principal, path, McpOperation::Write)?;
        let cap = self.config.limits.inline_bytes;
        let bytes = match encoding {
            "utf-8" => {
                if content.len() > cap {
                    return Err(HostedError::Limit);
                }
                content.as_bytes().to_vec()
            }
            "base64" => {
                if content.len() > cap.div_ceil(3) * 4 {
                    return Err(HostedError::Limit);
                }
                STANDARD
                    .decode(content)
                    .map_err(|_| HostedError::InvalidRequest)?
            }
            _ => return Err(HostedError::InvalidRequest),
        };
        if bytes.len() > cap {
            return Err(HostedError::Limit);
        }
        let (object, mut stage) =
            self.new_stage(principal, path, bytes.len() as u64, content_type)?;
        stage.set_resource_retention(retention.clone());
        stage.write_chunk(&bytes).await.map_err(map_core)?;
        stage.finish(None).await.map_err(map_core)?;
        self.commit_stage(
            principal,
            &object,
            &mut stage,
            content_type,
            None,
            retention,
        )
        .await?;
        Ok(
            json!({"path":path,"written_bytes":bytes.len(),"sha256":stage.sha256(),"content_type":content_type.unwrap_or("application/octet-stream"),"overwrite":false}),
        )
    }

    pub(crate) fn check_content_type(
        object: &AuthorizedObject,
        content_type: Option<&str>,
    ) -> Result<()> {
        validate_content_type(content_type)?;
        if content_type.is_none() {
            return Ok(());
        }
        match &object.storage.backend {
            Backend::ManagedFile(_) => Ok(()),
            // Hosted remote writes are restricted to S3. OpenDAL 0.60 accepts
            // Content-Type as best-effort presentation metadata, without a
            // separate capability flag.
            Backend::Remote(_) if object.storage.record.backend == "s3" => Ok(()),
            _ => Err(HostedError::Unsupported),
        }
    }
}

impl StoragePlane {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn presign_upload(
        &self,
        principal: &Principal,
        path: &str,
        stage_key: &str,
        size: u64,
        sha256: &str,
        content_type: Option<&str>,
        ttl_seconds: u64,
    ) -> Result<crate::presign::SignedTransfer> {
        if size > self.config.limits.transfer_bytes as u64 {
            return Err(HostedError::Limit);
        }
        let object = self.authorize(principal, path, McpOperation::Write)?;
        Self::check_content_type(&object, content_type)?;
        let Backend::Remote(operator) = &object.storage.backend else {
            return Err(HostedError::Unsupported);
        };
        // A successful publication is still create-only, but reject an already
        // occupied destination before handing out a staging capability as well.
        match operator.stat(&object.relative).await {
            Ok(_) => return Err(HostedError::Conflict),
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => {}
            Err(error) => return Err(map_storage(error)),
        }
        object
            .storage
            .presigner
            .as_ref()
            .ok_or(HostedError::Unsupported)?
            .upload(operator, stage_key, size, sha256, ttl_seconds)
            .await
    }

    /// Import only the exact, bounded verified bytes into a private local file.
    /// Subsequent publication never rereads the remote key, so a stage changed
    /// after verification cannot substitute bytes into the final artifact.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn import_presigned_upload(
        &self,
        principal: &Principal,
        path: &str,
        stage_key: &str,
        size: u64,
        sha256: &str,
        content_type: Option<&str>,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<(AuthorizedObject, StagedFile)> {
        if size > self.config.limits.transfer_bytes as u64 {
            return Err(HostedError::Limit);
        }
        crate::presign::staging_expiry(stage_key)?;
        let object = self.authorize(principal, path, McpOperation::Write)?;
        Self::check_content_type(&object, content_type)?;
        let Backend::Remote(operator) = &object.storage.backend else {
            return Err(HostedError::Unsupported);
        };
        let metadata = operator.stat(stage_key).await.map_err(map_storage)?;
        if metadata.is_dir() || metadata.content_length() != size {
            return Err(HostedError::InvalidRequest);
        }
        let mut request = operator.reader_with(stage_key);
        if let Some(version) = metadata
            .version()
            .filter(|version| !version.is_empty() && *version != "null")
        {
            request = request.version(version);
        } else if let Some(etag) = metadata
            .etag()
            .filter(|etag| !etag.is_empty() && *etag != "*")
        {
            request = request.if_match(etag);
        } else {
            return Err(HostedError::Unsupported);
        }
        let mut reader = request
            .await
            .map_err(map_storage)?
            .into_futures_async_read(0..size)
            .await
            .map_err(map_storage)?
            .take(size.saturating_add(1));
        let mut stage = StagedFile::temporary(size).map_err(map_core)?;
        stage.set_resource_retention(retention);
        let mut buffer = vec![0; infimount_core::hosted_io::STREAM_BUFFER_BYTES];
        loop {
            let count = reader
                .read(&mut buffer)
                .await
                .map_err(|_| HostedError::Unavailable)?;
            if count == 0 {
                break;
            }
            stage
                .write_chunk(&buffer[..count])
                .await
                .map_err(map_core)?;
        }
        stage.finish(Some(sha256)).await.map_err(map_core)?;
        principal.ensure_live()?;
        self.authorize(principal, path, McpOperation::Write)?;
        Ok((object, stage))
    }

    /// An aborted capability must not be made reusable by deleting its key
    /// before expiry. If it has not been uploaded yet, occupy it with a private
    /// empty tombstone. An existing stage is retained until the expiry sweep.
    pub(crate) async fn seal_presigned_upload(
        &self,
        principal: &Principal,
        path: &str,
        stage_key: &str,
    ) -> Result<()> {
        crate::presign::staging_expiry(stage_key)?;
        let object = self.authorize(principal, path, McpOperation::Write)?;
        let Backend::Remote(operator) = &object.storage.backend else {
            return Err(HostedError::Unsupported);
        };
        match operator
            .write_with(stage_key, Vec::<u8>::new())
            .if_not_exists(true)
            .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    opendal::ErrorKind::AlreadyExists | opendal::ErrorKind::ConditionNotMatch
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(map_storage(error)),
        }
    }

    /// Revisit the private namespace on every sweep, including versions and
    /// delete markers. A PUT accepted just before expiry can complete after a
    /// prior sweep, so cleanup cannot depend only on live transfer records.
    pub(crate) async fn sweep_presigned_staging(&self, now_epoch: u64) -> Result<u64> {
        let mut deleted = 0;
        let mut first_error = None;
        for storage in self.storages.values() {
            if let Backend::ManagedFile(root) = &storage.backend {
                let deadline = Instant::now()
                    + Duration::from_secs(self.config.limits.request_timeout_seconds) / 4;
                match root
                    .sweep_terminal_stages(deadline, Some(self.file_resources(None).await?))
                    .await
                    .map_err(map_core)
                {
                    Ok(count) => deleted += count,
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
                continue;
            }
            let Backend::Remote(operator) = &storage.backend else {
                continue;
            };
            let mut entries = match operator
                .lister_with(crate::presign::STAGING_PREFIX)
                .recursive(true)
                .versions(true)
                .deleted(true)
                .limit(256)
                .await
            {
                Ok(entries) => entries,
                Err(error) => {
                    first_error.get_or_insert(map_storage(error));
                    continue;
                }
            };
            // Stream provider pages until exhaustion. A total scan cutoff here
            // strands expired versions behind a persistent prefix of unrelated,
            // live or undeletable entries. The maintenance deadline still bounds
            // the elapsed work without imposing a namespace-size ceiling.
            loop {
                let entry = match entries.try_next().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(error) => {
                        first_error.get_or_insert(map_storage(error));
                        break;
                    }
                };
                if entry.metadata().is_dir() {
                    continue;
                }
                let Ok(expiry) = crate::presign::staging_expiry(entry.path()) else {
                    // Never delete an unrelated operator object merely because
                    // it is under a similarly named prefix.
                    continue;
                };
                if expiry > now_epoch {
                    continue;
                }
                let mut request = operator.delete_with(entry.path());
                if let Some(version) = entry.metadata().version() {
                    request = request.version(version);
                }
                match request.await {
                    Ok(()) => deleted += 1,
                    Err(error) => {
                        // A locked version or one unavailable object must not
                        // strand other expired stages behind it on every pass.
                        first_error.get_or_insert(map_storage(error));
                    }
                }
            }
        }
        first_error.map_or(Ok(deleted), Err)
    }

    /// Background accounting and retention use an operator-selected storage ID
    /// and a persisted canonical relative path. They do not fabricate a user
    /// principal or expose a delete tool to callers.
    pub(crate) async fn managed_identity(
        &self,
        storage_id: &str,
        path: &str,
    ) -> Result<Option<ObjectIdentity>> {
        validate_relative_path(path, false).map_err(|_| HostedError::InvalidRequest)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        if let Backend::ManagedFile(root) = &storage.backend {
            return root
                .inspect_with_retention(path, Some(self.file_resources(None).await?))
                .await
                .map_err(map_core)
                .map(|revision| {
                    revision.map(|value| ObjectIdentity {
                        size: value.size,
                        version: Some(value.provider_ref),
                        etag: None,
                        local: None,
                    })
                });
        }
        let Backend::Remote(operator) = &storage.backend else {
            return Err(HostedError::Unsupported);
        };
        let metadata = match operator.stat(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(map_storage(error)),
        };
        if metadata.is_dir() {
            return Err(HostedError::Conflict);
        }
        Ok(Some(ObjectIdentity {
            size: metadata.content_length(),
            version: metadata
                .version()
                .filter(|version| !version.is_empty() && *version != "null")
                .map(str::to_owned),
            etag: metadata.etag().map(str::to_owned),
            local: None,
        }))
    }

    pub(crate) async fn delete_managed(
        &self,
        storage_id: &str,
        path: &str,
        version: Option<&str>,
        _etag: Option<&str>,
    ) -> Result<()> {
        validate_relative_path(path, false).map_err(|_| HostedError::InvalidRequest)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        if let Backend::ManagedFile(root) = &storage.backend {
            let root = root.clone();
            let path = path.to_owned();
            return self.file_task(move || root.retire(&path)).await;
        }
        let Backend::Remote(operator) = &storage.backend else {
            return Err(HostedError::Unsupported);
        };
        if let Some(version) = version.filter(|version| !version.is_empty() && *version != "null") {
            if version.len() > 4096 {
                return Err(HostedError::InvalidRequest);
            }
            operator
                .delete_with(path)
                .version(version)
                .await
                .map_err(map_storage)?;
            match operator.stat_with(path).version(version).await {
                Err(error) if error.kind() == opendal::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(map_storage(error)),
                Ok(_) => Err(HostedError::Unavailable),
            }
        } else {
            // Some S3-compatible providers silently ignore DeleteObject's
            // If-Match header. Retention therefore requires a concrete version,
            // rather than treating an ETag header as a qualified delete CAS.
            Err(HostedError::Unsupported)
        }
    }

    /// The SQL generation must already be terminal before calling this method.
    /// A permanent live empty object prevents a delayed conditional writer from
    /// recreating bytes after accounting has been released. A delete marker
    /// alone does not provide that guarantee. Never lifecycle-delete these keys.
    pub(crate) async fn fence_managed_revision(&self, storage_id: &str, path: &str) -> Result<()> {
        validate_relative_path(path, false).map_err(|_| HostedError::InvalidRequest)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        if let Backend::ManagedFile(root) = &storage.backend {
            let root = root.clone();
            let path = path.to_owned();
            return self.file_task(move || root.retire(&path)).await;
        }
        let Backend::Remote(operator) = &storage.backend else {
            return Err(HostedError::Unsupported);
        };
        fence_s3_revision(operator, path).await
    }

    /// Probe each writable S3 storage once during startup, including when the
    /// durable ledger is enabled. Read-only grants need no probe write access.
    pub(crate) async fn qualify_create_backends(&self) -> Result<()> {
        let mut ids = self
            .config
            .grants
            .iter()
            .filter(|grant| grant.create)
            .map(|grant| grant.storage_id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(workspace) = &self.config.workspace {
            ids.insert(workspace.storage_id.as_str());
        }
        for id in ids {
            let storage = self
                .storages
                .values()
                .find(|storage| storage.record.id == id)
                .ok_or(HostedError::NotFound)?;
            if storage.record.read_only || !storage.record.enabled || !storage.record.mcp_exposed {
                continue;
            }
            if let Backend::ManagedFile(root) = &storage.backend {
                root.qualify_with_retention(Some(self.file_resources(None).await?))
                    .await
                    .map_err(map_core)?;
            }
            if let Backend::Remote(operator) = &storage.backend {
                crate::provider_probe::qualify_create(operator).await?;
            }
        }
        Ok(())
    }

    /// Retention promises require an actually versioned backend, not merely an
    /// S3 capability bit. Probe only a fresh private zero-byte object, clean its
    /// exact versions, and reject startup before accepting user publications.
    pub(crate) async fn qualify_retention_backends(&self) -> Result<()> {
        let mut ids = self
            .config
            .state
            .retention()
            .iter()
            .map(|rule| rule.storage_id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(workspace) = &self.config.workspace {
            ids.insert(workspace.storage_id.as_str());
        }
        for id in ids {
            let storage = self
                .storages
                .values()
                .find(|storage| storage.record.id == id)
                .ok_or(HostedError::NotFound)?;
            if matches!(&storage.backend, Backend::ManagedFile(_)) {
                continue;
            }
            let Backend::Remote(operator) = &storage.backend else {
                return Err(HostedError::Unsupported);
            };
            let key = crate::presign::staging_key(
                crate::now_epoch_seconds() + 60,
                &Uuid::new_v4().to_string(),
            )?;
            // The future expiry prevents another replica's normal stage sweep
            // from racing this startup probe. A crashed probe remains eligible
            // for the ordinary periodic orphan cleanup after that deadline.
            let qualified = async {
                operator
                    .write_with(&key, Vec::<u8>::new())
                    .if_not_exists(true)
                    .await
                    .map_err(map_storage)?;
                let metadata = operator.stat(&key).await.map_err(map_storage)?;
                let version = metadata
                    .version()
                    .filter(|version| !version.is_empty() && *version != "null")
                    .ok_or(HostedError::Config(
                        "managed retention requires enabled S3 bucket versioning",
                    ))?;
                if self.config.replication.is_some() {
                    operator
                        .write(&key, b"retired revision".as_slice())
                        .await
                        .map_err(map_storage)?;
                    fence_s3_revision(operator, &key).await?;
                    match operator.write_with(&key, b"delayed writer".as_slice()).if_not_exists(true).await {
                        Err(error) if matches!(error.kind(), opendal::ErrorKind::AlreadyExists | opendal::ErrorKind::ConditionNotMatch) => {}
                        Err(error) => return Err(map_storage(error)),
                        Ok(_) => return Err(HostedError::Config("replicated content requires conditional writes to reject an empty live fence")),
                    }
                    if operator
                        .stat(&key)
                        .await
                        .map_err(map_storage)?
                        .content_length()
                        != 0
                    {
                        return Err(HostedError::Config(
                            "provider changed a permanent empty fence",
                        ));
                    }
                }
                operator
                    .delete_with(&key)
                    .version(version)
                    .await
                    .map_err(map_storage)?;
                match operator.stat_with(&key).version(version).await {
                    Err(error) if error.kind() == opendal::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(map_storage(error)),
                    Ok(_) => Err(HostedError::Unsupported),
                }
            };
            let result = tokio::time::timeout(Duration::from_secs(15), qualified)
                .await
                .map_err(|_| HostedError::Unavailable)
                .and_then(|result| result);
            tokio::time::timeout(
                Duration::from_secs(10),
                crate::provider_probe::cleanup_probe(operator, &key),
            )
            .await
            .map_err(|_| HostedError::Unavailable)??;
            result?;
        }
        Ok(())
    }

    pub(crate) async fn managed_verify(
        &self,
        storage_id: &str,
        path: &str,
        size: u64,
        sha256: &str,
    ) -> Result<Option<ObjectIdentity>> {
        use sha2::{Digest, Sha256};
        if size > self.config.limits.transfer_bytes as u64 {
            return Err(HostedError::Limit);
        }
        validate_relative_path(path, false).map_err(|_| HostedError::InvalidRequest)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        if let Backend::ManagedFile(root) = &storage.backend {
            return root
                .verify_with_retention(path, size, sha256, Some(self.file_resources(None).await?))
                .await
                .map_err(map_core)
                .map(|revision| {
                    revision.map(|value| ObjectIdentity {
                        size: value.size,
                        version: Some(value.provider_ref),
                        etag: None,
                        local: None,
                    })
                });
        }
        let Some(identity) = self.managed_identity(storage_id, path).await? else {
            return Ok(None);
        };
        if identity.size != size {
            return Err(HostedError::Conflict);
        }
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        let Backend::Remote(operator) = &storage.backend else {
            return Err(HostedError::Unsupported);
        };
        let mut request = operator.reader_with(path);
        if let Some(version) = &identity.version {
            request = request.version(version);
        } else if let Some(etag) = &identity.etag {
            if etag.is_empty() || etag == "*" {
                return Err(HostedError::Unsupported);
            }
            request = request.if_match(etag);
        } else {
            return Err(HostedError::Unsupported);
        }
        let mut reader = request
            .await
            .map_err(map_storage)?
            .into_futures_async_read(0..size)
            .await
            .map_err(map_storage)?
            .take(size.saturating_add(1));
        let mut digest = Sha256::new();
        let mut count = 0_u64;
        let mut buffer = vec![0; infimount_core::hosted_io::STREAM_BUFFER_BYTES];
        loop {
            let read = reader
                .read(&mut buffer)
                .await
                .map_err(|_| HostedError::Unavailable)?;
            if read == 0 {
                break;
            }
            count = count.saturating_add(read as u64);
            if count > size {
                return Err(HostedError::Conflict);
            }
            digest.update(&buffer[..read]);
        }
        if count != size || format!("{:x}", digest.finalize()) != sha256 {
            return Err(HostedError::Conflict);
        }
        Ok(Some(identity))
    }

    /// Retry a durable, already accepted publication intent. The caller must
    /// hold the per-transfer stage inode lock and retain the persisted Publishing
    /// reservation. This is not an alternate caller-visible authorization API.
    pub(crate) async fn publish_managed_intent(
        &self,
        storage_id: &str,
        path: &str,
        stage: &mut StagedFile,
        content_type: Option<&str>,
    ) -> Result<()> {
        validate_relative_path(path, false).map_err(|_| HostedError::InvalidRequest)?;
        validate_content_type(content_type)?;
        let storage = self
            .storages
            .values()
            .find(|storage| storage.record.id == storage_id)
            .ok_or(HostedError::NotFound)?;
        if !storage.record.enabled
            || !storage.record.mcp_exposed
            || storage.record.read_only
            || storage.cleanup_failed.load(Ordering::Acquire)
            || !matches!(
                evaluate_storage_policy(&storage.record, path, McpOperation::Write, false, false)
                    .map_err(|_| HostedError::Forbidden)?
                    .decision,
                PolicyDecision::Allow
            )
        {
            return Err(HostedError::Forbidden);
        }
        if let Backend::ManagedFile(root) = &storage.backend {
            root.publish_with_retention(stage, path, Some(self.file_resources(None).await?))
                .await
                .map_err(map_core)?;
            return Ok(());
        }
        let Backend::Remote(operator) = &storage.backend else {
            return Err(HostedError::Unsupported);
        };
        infimount_core::hosted_io::publish_stage_checked(
            stage,
            operator,
            path,
            content_type,
            Some(infimount_core::hosted_io::PublishCleanup {
                retention: crate::transport::current_resource_lease(),
                failed: storage.cleanup_failed.clone(),
            }),
            || Ok(()),
        )
        .await
        .map_err(map_core)
    }
}

async fn fence_s3_revision(operator: &Operator, path: &str) -> Result<()> {
    let empty = match operator.stat(path).await {
        Ok(metadata) => {
            metadata.is_file()
                && metadata.content_length() == 0
                && metadata
                    .version()
                    .is_some_and(|version| !version.is_empty() && version != "null")
        }
        Err(error) if error.kind() == opendal::ErrorKind::NotFound => false,
        Err(error) => return Err(map_storage(error)),
    };
    if !empty {
        operator
            .write(path, Vec::<u8>::new())
            .await
            .map_err(map_storage)?;
    }
    let fence = operator.stat(path).await.map_err(map_storage)?;
    if !fence.is_file()
        || fence.content_length() != 0
        || fence
            .version()
            .is_none_or(|version| version.is_empty() || version == "null")
    {
        return Err(HostedError::Unavailable);
    }
    let mut versions = operator
        .lister_with(path)
        .recursive(true)
        .versions(true)
        .deleted(true)
        .await
        .map_err(map_storage)?;
    while let Some(entry) = versions.try_next().await.map_err(map_storage)? {
        if entry.path() != path || entry.metadata().is_dir() {
            continue;
        }
        let version = entry.metadata().version().ok_or(HostedError::Unsupported)?;
        if version.is_empty() || version == "null" {
            return Err(HostedError::Unsupported);
        }
        let metadata = match operator.stat_with(path).version(version).await {
            Ok(metadata) => metadata,
            // A deleted version/marker or another cleanup worker's deletion.
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => continue,
            Err(error) => return Err(map_storage(error)),
        };
        // Keep empty versions, including concurrent maintenance fences and
        // retired empty files. Deleting them could expose an absent name.
        if metadata.content_length() == 0 {
            continue;
        }
        operator
            .delete_with(path)
            .version(version)
            .await
            .map_err(map_storage)?;
        match operator.stat_with(path).version(version).await {
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => {}
            Err(error) => return Err(map_storage(error)),
            Ok(_) => return Err(HostedError::Unavailable),
        }
    }
    Ok(())
}

pub(crate) fn validate_content_type(value: Option<&str>) -> Result<()> {
    if value.is_some_and(|value| {
        value.is_empty()
            || value.len() > 127
            || !value.is_ascii()
            || value.chars().any(char::is_control)
            || !value.contains('/')
    }) {
        return Err(HostedError::InvalidRequest);
    }
    Ok(())
}

pub(crate) fn map_storage(error: opendal::Error) -> HostedError {
    match error.kind() {
        opendal::ErrorKind::AlreadyExists
        | opendal::ErrorKind::ConditionNotMatch
        | opendal::ErrorKind::Conflict => HostedError::Conflict,
        opendal::ErrorKind::NotFound | opendal::ErrorKind::PermissionDenied => {
            HostedError::NotFound
        }
        opendal::ErrorKind::Unsupported => HostedError::Unsupported,
        _ => HostedError::Unavailable,
    }
}
pub(crate) fn map_core(error: CoreError) -> HostedError {
    match error {
        CoreError::Storage(error) => map_storage(error),
        CoreError::Io(error) => match error.kind() {
            std::io::ErrorKind::AlreadyExists => HostedError::Conflict,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                HostedError::NotFound
            }
            std::io::ErrorKind::Unsupported => HostedError::Unsupported,
            _ => HostedError::Unavailable,
        },
        CoreError::Config(_) => HostedError::InvalidRequest,
        _ => HostedError::Unavailable,
    }
}

#[cfg(test)]
mod presign_tests {
    use super::*;

    fn original_indexed_policy(config: &HostedConfig, capacities: Value, audit: bool) -> String {
        use sha2::{Digest, Sha256};
        // Reproduce the released serialization, independently of the new
        // admission-cap helper, including its historical PostgreSQL key.
        let mut policy = json!({"public_url":config.public_url,"auth":config.auth,
            "storages":config.storages.iter().map(|s| &s.record).collect::<Vec<_>>(),
            "grants":config.grants,"limits":config.limits,
            "quotas":config.state.quotas(),"retention":config.state.retention(),
            "delivery":config.delivery,"events":config.events,
            "postgres_capacities":capacities});
        if audit {
            policy["audit"] = serde_json::to_value(&config.audit).unwrap();
        }
        format!("{:x}", Sha256::digest(serde_json::to_vec(&policy).unwrap()))
    }

    #[test]
    fn indexed_capacity_upgrade_accepts_only_reconstructable_old_policies() {
        let mut config: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-sqlite-s3.json"
        ))
        .unwrap();
        let defaults = json!({"max_objects":1_000_000,"max_receipts":100_000,"max_events":100_000});
        for audit in [false, true] {
            let old = original_indexed_policy(&config, defaults.clone(), audit);
            assert!(accepted_state_fingerprint(&config, true, &old).unwrap());
        }

        let custom = json!({"max_objects":81,"max_receipts":82,"max_events":83});
        let old = original_indexed_policy(&config, custom.clone(), false);
        assert!(!accepted_state_fingerprint(&config, true, &old).unwrap());
        let crate::state::StateConfig::Sqlite { capacities, .. } = &mut config.state else {
            unreachable!();
        };
        *capacities = serde_json::from_value(custom).unwrap();
        assert!(accepted_state_fingerprint(&config, true, &old).unwrap());
        let canonical = state_fingerprints(&config, true).unwrap().0;
        let crate::state::StateConfig::Sqlite { capacities, .. } = &mut config.state else {
            unreachable!();
        };
        *capacities = Default::default();
        assert!(accepted_state_fingerprint(&config, true, &canonical).unwrap());

        // The compatibility path cannot authorize a change in scope, issuer,
        // quota, retention, delivery or the resource policy of existing work.
        let mut changes = vec![config.clone(); 6];
        changes[0].grants[0].prefix.push_str("/changed");
        changes[1].auth.jwks_url.push_str("/changed");
        changes[2].limits.max_grants += 1;
        changes[3].storages[0].record.revision += 1;
        let crate::state::StateConfig::Sqlite { quotas, .. } = &mut changes[4].state else {
            unreachable!();
        };
        quotas.push(crate::state::PrefixQuota {
            storage_id: "artifacts-s3".into(),
            prefix: "tenants".into(),
            max_bytes: 1,
            max_objects: 1,
        });
        let crate::state::StateConfig::Sqlite { retention, .. } = &mut changes[5].state else {
            unreachable!();
        };
        retention.push(crate::state::RetentionRule {
            storage_id: "artifacts-s3".into(),
            prefix_pattern: "tenants/*".into(),
            seconds: 60,
        });
        for changed in changes {
            assert!(!accepted_state_fingerprint(&changed, true, &canonical).unwrap());
            assert!(!accepted_state_fingerprint(&changed, true, &old).unwrap());
        }
    }

    #[test]
    fn library_activation_preserves_only_unchanged_agent_authority() {
        let original: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-workspace-sqlite-s3.json"
        ))
        .unwrap();
        let saved = state_fingerprints(&original, true).unwrap().0;
        let mut enabled = original.clone();
        let delegate = &mut enabled.workspace.as_mut().unwrap().delegates[0];
        delegate.library_read = true;
        delegate.library_write = true;
        assert!(accepted_state_fingerprint(&enabled, true, &saved).unwrap());
        let mut changed = enabled.clone();
        changed.workspace.as_mut().unwrap().delegates[0]
            .workspace_tenant
            .push_str("-other");
        assert!(!accepted_state_fingerprint(&changed, true, &saved).unwrap());
        let mut changed = enabled.clone();
        changed.workspace.as_mut().unwrap().delegates[0].write = false;
        assert!(!accepted_state_fingerprint(&changed, true, &saved).unwrap());
        let mut changed = enabled;
        changed
            .workspace
            .as_mut()
            .unwrap()
            .prefix
            .push_str("/other");
        assert!(!accepted_state_fingerprint(&changed, true, &saved).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sqlite_default_capacity_upgrade_keeps_cursor_authority_and_records() {
        use crate::state::{CursorRecord, StateStore};
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-sqlite-s3.json"
        ))
        .unwrap();
        let crate::state::StateConfig::Sqlite { root, .. } = &mut config.state else {
            unreachable!();
        };
        *root = directory.path().to_owned();
        let shared = crate::state::SharedState::open(&config.state)
            .unwrap()
            .unwrap();
        let old = original_indexed_policy(
            &config,
            json!({"max_objects":1_000_000,"max_receipts":100_000,"max_events":100_000}),
            false,
        );
        let id = uuid::Uuid::new_v4().to_string();
        let owner = "a".repeat(64);
        let canonical_path = "/Artifacts/tenants/alpha";
        let mut tx = shared.transaction().await.unwrap();
        tx.initialize(&old).await.unwrap();
        tx.insert_cursor(
            &id,
            CursorRecord {
                owner: owner.clone(),
                canonical: canonical_path.into(),
                revision: 7,
                expires_at: 10_000,
                backend: Some("existing-provider-cursor".into()),
                offset: 123,
            },
            &config.limits,
            1,
        )
        .await
        .unwrap();
        let cursor_key = *tx.metadata().await.unwrap().cursor_key.as_bytes();
        tx.commit().await.unwrap();
        drop(tx);
        let plane = StoragePlane {
            config: Arc::new(config.clone()),
            storages: HashMap::new(),
            cursors: Mutex::new(HashMap::new()),
            readiness_busy: Arc::new(AtomicBool::new(false)),
            shared: Some(shared.clone()),
            shared_healthy: AtomicBool::new(true),
            shared_cursor_key: OnceLock::new(),
            file_workers: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        plane.initialize_shared().await.unwrap();
        plane.initialize_shared().await.unwrap();
        let mut tx = shared.transaction().await.unwrap();
        let metadata = tx.metadata().await.unwrap();
        assert_eq!(
            metadata.fingerprint,
            state_fingerprints(&config, true).unwrap().0
        );
        assert_eq!(metadata.cursor_key.as_bytes(), &cursor_key);
        let cursor = tx
            .claim_cursor(&id, &owner, canonical_path, 7, 1)
            .await
            .unwrap();
        assert_eq!(cursor.offset, 123);
        assert_eq!(cursor.backend.as_deref(), Some("existing-provider-cursor"));
        tx.commit().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shared_policy_upgrades_exact_legacy_state_before_allowing_audit_only_changes() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-shared-s3.json"
        ))
        .unwrap();
        let crate::state::StateConfig::SharedFilesystem { root, .. } = &mut config.state else {
            panic!("fixture must use durable state");
        };
        *root = directory.path().to_owned();
        let shared = crate::state::SharedState::open(&config.state)
            .unwrap()
            .unwrap();
        // Reproduce the exact original fingerprint, including audit metadata.
        let legacy_policy = json!({"public_url":config.public_url,"auth":config.auth,
            "storages":config.storages.iter().map(|s| &s.record).collect::<Vec<_>>(),
            "grants":config.grants,"limits":config.limits,"audit":config.audit,
            "quotas":config.state.quotas(),"retention":config.state.retention(),
            "delivery":config.delivery,"events":config.events});
        let legacy = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&legacy_policy).unwrap())
        );
        let original = {
            let mut tx = shared.lock().await.unwrap();
            tx.document.fingerprint = legacy.clone();
            tx.document.initialized = true;
            tx.commit().unwrap();
            serde_json::to_value(&tx.document).unwrap()
        };
        let plane = |config: HostedConfig| StoragePlane {
            config: Arc::new(config),
            storages: HashMap::new(),
            cursors: Mutex::new(HashMap::new()),
            readiness_busy: Arc::new(AtomicBool::new(false)),
            shared: Some(shared.clone()),
            shared_healthy: AtomicBool::new(true),
            shared_cursor_key: OnceLock::new(),
            file_workers: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let mut audit_changed = config.clone();
        audit_changed.audit.acting_for_clients.clear();
        assert!(matches!(
            plane(audit_changed.clone()).initialize_shared().await,
            Err(HostedError::Config(_))
        ));
        assert_eq!(shared.lock().await.unwrap().document.fingerprint, legacy);

        plane(config.clone()).initialize_shared().await.unwrap();
        let mut upgraded = {
            let tx = shared.lock().await.unwrap();
            assert_ne!(tx.document.fingerprint, legacy);
            serde_json::to_value(&tx.document).unwrap()
        };
        // Migration commits one new generation and changes only the fingerprint,
        // preserving the cursor key and every accounting/recovery field.
        assert_eq!(
            upgraded["generation"].as_u64().unwrap(),
            original["generation"].as_u64().unwrap() + 1
        );
        upgraded["fingerprint"] = json!(legacy);
        upgraded["generation"] = original["generation"].clone();
        assert_eq!(upgraded, original);
        plane(audit_changed.clone())
            .initialize_shared()
            .await
            .unwrap();

        let mut changed = vec![audit_changed.clone(); 4];
        changed[0].auth.jwks_url.push_str("/different");
        changed[1].grants[0].create = false;
        changed[2].limits.transfer_bytes -= 1;
        changed[3].storages[0].record.revision += 1;
        for config in changed {
            assert!(matches!(
                plane(config).initialize_shared().await,
                Err(HostedError::Config(_))
            ));
        }
    }

    #[tokio::test]
    async fn staging_sweep_continues_after_a_locked_version_and_preserves_live_keys() {
        assert_staging_sweep_preserves_live_keys(0).await;
    }

    #[tokio::test]
    async fn staging_sweep_reaches_expired_versions_beyond_the_old_scan_ceiling() {
        assert_staging_sweep_preserves_live_keys(16).await;
    }

    async fn assert_staging_sweep_preserves_live_keys(padding_pages: usize) {
        use axum::http::{Method, StatusCode, Uri};
        use std::sync::atomic::AtomicUsize;

        let expired = crate::presign::staging_key(1, &Uuid::new_v4().to_string()).unwrap();
        let other_expired = crate::presign::staging_key(2, &Uuid::new_v4().to_string()).unwrap();
        let live = crate::presign::staging_key(200, &Uuid::new_v4().to_string()).unwrap();
        let listing = format!(
            r#"<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>staging-fixture</Name><IsTruncated>false</IsTruncated>
<Version><Key>{expired}</Key><VersionId>locked-version</VersionId><IsLatest>true</IsLatest>
<LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"locked"</ETag><Size>1</Size></Version>
<Version><Key>{other_expired}</Key><VersionId>expired-version</VersionId><IsLatest>true</IsLatest>
<LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"expired"</ETag><Size>1</Size></Version>
<DeleteMarker><Key>{other_expired}</Key><VersionId>expired-marker</VersionId><IsLatest>false</IsLatest>
<LastModified>2026-01-01T00:00:00Z</LastModified></DeleteMarker>
<Version><Key>{live}</Key><VersionId>live-version</VersionId><IsLatest>true</IsLatest>
<LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"live"</ETag><Size>1</Size></Version>
<Version><Key>.infimount-hosted-staging/operator-note</Key><VersionId>unrelated-version</VersionId>
<IsLatest>true</IsLatest><LastModified>2026-01-01T00:00:00Z</LastModified>
<ETag>"unrelated"</ETag><Size>1</Size></Version></ListVersionsResult>"#
        );
        // Real provider pagination: 16 full pages of unrelated entries precede
        // the expired versions. Repeating a prefix-limited scan could never
        // reach the final page, even after many maintenance passes.
        let mut listings = HashMap::new();
        let mut marker = String::new();
        for page in 0..padding_pages {
            let mut versions = String::new();
            for index in page * 256..(page + 1) * 256 {
                versions.push_str(&format!(
                    r#"<Version><Key>.infimount-hosted-staging/00000000000000000000/operator-note-{index:05}</Key>
<VersionId>unrelated-{index}</VersionId><IsLatest>true</IsLatest>
<LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"unrelated"</ETag><Size>1</Size></Version>"#
                ));
            }
            let last = (page + 1) * 256 - 1;
            let next_marker =
                format!(".infimount-hosted-staging/00000000000000000000/operator-note-{last:05}");
            let page_listing = format!(
                r#"<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>staging-fixture</Name><IsTruncated>true</IsTruncated>
<NextKeyMarker>{next_marker}</NextKeyMarker><NextVersionIdMarker>unrelated-{last}</NextVersionIdMarker>
{versions}</ListVersionsResult>"#
            );
            listings.insert(marker, page_listing);
            marker = next_marker;
        }
        listings.insert(marker, listing);
        let listings = Arc::new(listings);
        let listed_pages = Arc::new(AtomicUsize::new(0));
        let observed_pages = listed_pages.clone();
        let deletes = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let observed = deletes.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let listings = listings.clone();
            let observed = observed.clone();
            let observed_pages = observed_pages.clone();
            async move {
                match method {
                    Method::GET => {
                        observed_pages.fetch_add(1, Ordering::SeqCst);
                        let marker =
                            url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                                .find(|(key, _)| key == "key-marker")
                                .map(|(_, value)| value.into_owned())
                                .unwrap_or_default();
                        match listings.get(&marker) {
                            Some(listing) => (StatusCode::OK, listing.clone()),
                            None => (StatusCode::BAD_REQUEST, String::new()),
                        }
                    }
                    Method::DELETE => {
                        let query = uri.query().unwrap_or_default().to_owned();
                        observed
                            .lock()
                            .unwrap()
                            .push((uri.path().to_owned(), query.clone()));
                        if query.contains("locked-version") {
                            (
                                StatusCode::FORBIDDEN,
                                "<Error><Code>AccessDenied</Code></Error>".into(),
                            )
                        } else {
                            (StatusCode::NO_CONTENT, String::new())
                        }
                    }
                    _ => (StatusCode::METHOD_NOT_ALLOWED, String::new()),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let operator = Operator::new(
            opendal::services::S3::default()
                .bucket("staging-fixture")
                .region("us-east-1")
                .endpoint(&endpoint)
                .access_key_id("synthetic-access-key")
                .secret_access_key("synthetic-secret-key")
                .disable_config_load()
                .disable_ec2_metadata(),
        )
        .unwrap();
        let config: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        let storage = Arc::new(HostedStorage {
            record: config.storages[0].record.clone(),
            backend: Backend::Remote(operator),
            presigner: None,
            cleanup_failed: Arc::new(AtomicBool::new(false)),
        });
        let plane = StoragePlane {
            config: Arc::new(config),
            storages: HashMap::from([("Artifacts".to_owned(), storage)]),
            cursors: Mutex::new(HashMap::new()),
            readiness_busy: Arc::new(AtomicBool::new(false)),
            shared: None,
            shared_healthy: AtomicBool::new(true),
            shared_cursor_key: OnceLock::new(),
            file_workers: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let result =
            tokio::time::timeout(Duration::from_secs(5), plane.sweep_presigned_staging(100)).await;
        server.abort();
        assert_eq!(result.unwrap(), Err(HostedError::NotFound));
        assert_eq!(listed_pages.load(Ordering::SeqCst), padding_pages + 1);
        let deletes = deletes.lock().unwrap();
        assert_eq!(deletes.len(), 3);
        for (key, version) in [
            (&expired, "locked-version"),
            (&other_expired, "expired-version"),
            (&other_expired, "expired-marker"),
        ] {
            assert!(deletes.iter().any(|(path, query)| {
                path == &format!("/staging-fixture/{key}")
                    && query == &format!("versionId={version}")
            }));
        }
    }

    fn source(version: Option<&str>, etag: Option<&str>) -> PreparedRead {
        let config: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        let record = config.storages[0].record.clone();
        let operator = Operator::new(
            opendal::services::S3::default()
                .bucket("presign-fixture")
                .region("us-east-1")
                .endpoint("http://127.0.0.1:9")
                .access_key_id("synthetic-access-key")
                .secret_access_key("synthetic-secret-key")
                .disable_config_load()
                .disable_ec2_metadata(),
        )
        .unwrap();
        let relative = "tenants/alpha/users/alice/active.svg".to_owned();
        PreparedRead {
            object: AuthorizedObject {
                storage: Arc::new(HostedStorage {
                    record,
                    backend: Backend::Remote(operator.clone()),
                    presigner: None,
                    cleanup_failed: Arc::new(AtomicBool::new(false)),
                }),
                relative: relative.clone(),
                canonical: format!("/Artifacts/{relative}"),
            },
            identity: ObjectIdentity {
                size: 7,
                version: version.map(str::to_owned),
                etag: etag.map(str::to_owned),
                local: None,
            },
            operator,
            key: relative,
            _pin: None,
        }
    }

    #[tokio::test]
    async fn browser_urls_require_real_versions_and_force_safe_response_headers() {
        let source = source(Some("a+/version=="), Some("\"etag\""));
        let signed = source.presign_download(30, false).await.unwrap();
        let url = reqwest::Url::parse(&signed.url).unwrap();
        let query = url
            .query_pairs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(signed.binding, "version");
        assert_eq!(signed.method, "GET");
        assert!(signed.headers.is_empty());
        assert_eq!(query["versionId"], "a+/version==");
        assert_eq!(query["response-content-disposition"], "attachment");
        assert_eq!(query["response-content-type"], "application/octet-stream");
        assert_eq!(query["response-cache-control"], "private, no-store");
        assert_eq!(query["X-Amz-SignedHeaders"], "host");
        assert!(signed
            .ensure_expires_by(crate::now_epoch_seconds() + 30)
            .is_ok());
        assert!(matches!(
            source.presign_download(901, false).await,
            Err(HostedError::Unsupported)
        ));
    }

    #[tokio::test]
    async fn etag_mode_requires_headers_and_never_returns_a_mutable_key_browser_url() {
        let unversioned = source(None, Some("\"etag\""));
        assert!(matches!(
            unversioned.presign_download(30, false).await,
            Err(HostedError::Unsupported)
        ));
        let signed = unversioned.presign_download(30, true).await.unwrap();
        assert_eq!(signed.binding, "etag");
        assert_eq!(signed.headers["if-match"], "\"etag\"");
        let url = reqwest::Url::parse(&signed.url).unwrap();
        let query = url
            .query_pairs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(query["X-Amz-SignedHeaders"], "host;if-match");
        assert!(!query.contains_key("versionId"));
        for invalid in [
            source(Some("null"), Some("\"etag\"")),
            source(None, None),
            source(None, Some("*")),
        ] {
            assert!(matches!(
                invalid.presign_download(30, false).await,
                Err(HostedError::Unsupported)
            ));
            assert!(matches!(
                invalid.presign_download(30, true).await,
                Err(HostedError::Unsupported)
            ));
        }
    }
}
