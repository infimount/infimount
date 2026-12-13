//! Durable hosted accounting with local Linux staging and selectable metadata.
//!
//! Filesystem metadata uses bounded snapshots. SQLite and PostgreSQL use indexed
//! records. All retain local stage inode locks through detached transfer I/O,
//! and require atomic rename and durable fsync. These standalone profiles support
//! one replica. Explicit PostgreSQL replication uses portable workspace transfers.
//! Advisory locking does not fence a writer after distributed lock loss.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::{canonical_prefix, valid_identity, Limits};
use crate::error::{HostedError, Result};

mod migration;
mod postgres;
mod postgres_local;
mod record_validation;
mod sqlite;
mod sqlite_local;
pub mod store;
mod workspace;
pub use postgres_local::migrate_to_postgres;
pub use sqlite_local::migrate_to_sqlite;
pub use store::{StoreMetadata, StoreTransaction};
pub use workspace::{WorkspaceHead, WorkspaceMutation, WorkspaceObjectRef};

/// Per-record transactions used by hosted authorization, transfers and outbox
/// delivery. The filesystem implementation retains its bounded snapshot format.
pub trait StateStore: Send + Sync {
    fn transaction(&self) -> futures::future::BoxFuture<'_, Result<StoreTransaction>>;
    fn read_transaction(&self) -> futures::future::BoxFuture<'_, Result<StoreTransaction>>;
}

const SCHEMA_VERSION: u32 = 1;
const MAX_STATE_BYTES: usize = 32 * 1024 * 1024;
const MAX_OBJECTS: usize = 32_768;
const MAX_TRANSIENT: usize = 4096;
const MAX_EVENT_BYTES: usize = 8192;
// Match the existing complete grant row constraint in both SQL schemas.
pub(crate) const MAX_GRANT_PAYLOAD_BYTES: usize = 128 * 1024;
pub(crate) const MAX_PROVIDER_REFERENCE_BYTES: usize = 2048;
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const RECEIPT_SECONDS: u64 = 86_400;
const TERMINAL_EVENT_SECONDS: u64 = 86_400;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum StateConfig {
    #[default]
    Disabled,
    SharedFilesystem {
        root: PathBuf,
        #[serde(default)]
        quotas: Vec<PrefixQuota>,
        #[serde(default)]
        retention: Vec<RetentionRule>,
    },
    Sqlite {
        root: PathBuf,
        #[serde(default)]
        quotas: Vec<PrefixQuota>,
        #[serde(default)]
        retention: Vec<RetentionRule>,
        #[serde(default)]
        capacities: StateCapacities,
    },
    Postgres {
        root: PathBuf,
        connection: crate::config::SecretRef,
        #[serde(default)]
        ca_cert: Option<PathBuf>,
        #[serde(default)]
        quotas: Vec<PrefixQuota>,
        #[serde(default)]
        retention: Vec<RetentionRule>,
        #[serde(default)]
        capacities: StateCapacities,
    },
}

/// Optional admission controls for indexed publication history. Omitted or null
/// values impose no product capacity ceiling. Explicit values only constrain
/// new reservations, so changing them cannot strand already accepted work.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct StateCapacities {
    pub max_objects: Option<u64>,
    pub max_receipts: Option<u64>,
    pub max_events: Option<u64>,
}

/// Preserve the original PostgreSQL configuration API while sharing capacities
/// with the embedded backend. Existing numeric configuration remains valid.
pub type PostgresCapacities = StateCapacities;

/// Keep representation overflow separate from optional operational admission.
/// Pending publications reserve their future records before any provider write.
fn can_admit_count(used: i64, pending: i64, maximum: Option<u64>) -> bool {
    used >= 0
        && pending >= 0
        && used
            .checked_add(pending)
            .and_then(|count| count.checked_add(1))
            .is_some_and(|count| maximum.is_none_or(|maximum| count as u64 <= maximum))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefixQuota {
    pub storage_id: String,
    pub prefix: String,
    pub max_bytes: u64,
    pub max_objects: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionRule {
    pub storage_id: String,
    /// Whole path segments may be `*`. The matched prefix includes descendants.
    pub prefix_pattern: String,
    pub seconds: u64,
}

impl StateConfig {
    pub fn enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres { .. })
    }

    pub fn is_sqlite(&self) -> bool {
        matches!(self, Self::Sqlite { .. })
    }

    pub fn capacities(&self) -> Option<&StateCapacities> {
        match self {
            Self::Sqlite { capacities, .. } | Self::Postgres { capacities, .. } => Some(capacities),
            Self::Disabled | Self::SharedFilesystem { .. } => None,
        }
    }

    pub fn root(&self) -> Option<&Path> {
        match self {
            Self::Disabled => None,
            Self::SharedFilesystem { root, .. }
            | Self::Sqlite { root, .. }
            | Self::Postgres { root, .. } => Some(root),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let Some(root) = self.root() else {
            return Ok(());
        };
        let quotas = self.quotas();
        let retention = self.retention();
        if let Self::Postgres {
            connection,
            ca_cert,
            ..
        } = self
        {
            connection.validate()?;
            if ca_cert
                .as_ref()
                .is_some_and(|path| !path.is_absolute() || path.as_os_str().len() > 4096)
            {
                return Err(HostedError::Config(
                    "PostgreSQL TLS configuration is invalid",
                ));
            }
        }
        if let Some(capacities) = self.capacities() {
            if [
                capacities.max_objects,
                capacities.max_receipts,
                capacities.max_events,
            ]
            .into_iter()
            .flatten()
            .any(|value| value == 0 || value > i64::MAX as u64)
                || quotas.iter().any(|quota| {
                    quota.max_bytes > i64::MAX as u64 || quota.max_objects > i64::MAX as u64
                })
            {
                return Err(HostedError::Config("durable state capacities are invalid"));
            }
        }
        if !root.is_absolute()
            || root == Path::new("/")
            || root.as_os_str().len() > 4096
            || root.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(HostedError::Config("shared state configuration is invalid"));
        }
        let mut keys = std::collections::BTreeSet::new();
        for quota in quotas {
            if !valid_identity(&quota.storage_id)
                || !canonical_prefix(&quota.prefix)
                || quota.prefix.contains('*')
                || quota.max_bytes == 0
                || quota.max_objects == 0
                || !keys.insert((&quota.storage_id, &quota.prefix))
            {
                return Err(HostedError::Config("shared prefix quota is invalid"));
            }
        }
        keys.clear();
        for rule in retention {
            if !valid_identity(&rule.storage_id)
                || !valid_pattern(&rule.prefix_pattern)
                || !(1..=10 * 366 * 86_400).contains(&rule.seconds)
                || !keys.insert((&rule.storage_id, &rule.prefix_pattern))
            {
                return Err(HostedError::Config("shared retention rule is invalid"));
            }
        }
        Ok(())
    }

    pub fn quotas(&self) -> &[PrefixQuota] {
        match self {
            Self::Disabled => &[],
            Self::SharedFilesystem { quotas, .. }
            | Self::Sqlite { quotas, .. }
            | Self::Postgres { quotas, .. } => quotas,
        }
    }

    pub fn retention(&self) -> &[RetentionRule] {
        match self {
            Self::Disabled => &[],
            Self::SharedFilesystem { retention, .. }
            | Self::Sqlite { retention, .. }
            | Self::Postgres { retention, .. } => retention,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantRecord {
    pub owner: String,
    pub canonical: String,
    pub acting_for: Option<String>,
    pub expires_at: u64,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CursorRecord {
    pub owner: String,
    pub canonical: String,
    pub revision: u64,
    pub expires_at: u64,
    pub backend: Option<String>,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationPhase {
    Reserved,
    /// The destination may have been published. Expiry never releases this
    /// reservation until the caller resolves the destination's exact bytes.
    Publishing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationKind {
    Upload,
    Download,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReservationRecord {
    pub kind: ReservationKind,
    pub owner: String,
    pub storage_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub expires_at: u64,
    pub phase: ReservationPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommittedObject {
    pub publication_id: String,
    pub owner: String,
    pub storage_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub committed_at: u64,
    pub expires_at: Option<u64>,
    pub version: Option<String>,
    pub etag: Option<String>,
    /// Logical access is denied before physical deletion is attempted. Quota
    /// remains charged until exact-version deletion has been confirmed.
    pub delete_pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationReceipt {
    pub owner: String,
    pub object_key: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub committed_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectReference {
    pub storage_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishEvent {
    pub schema_version: u32,
    pub event_id: String,
    pub event_type: String,
    pub published_at: u64,
    pub object: ObjectReference,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboxEvent {
    pub payload: PublishEvent,
    pub attempts: u32,
    pub next_attempt_at: u64,
    pub lease_id: Option<String>,
    pub leased_until: u64,
    pub delivered_at: Option<u64>,
    pub failed_at: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CursorKey([u8; 32]);

impl CursorKey {
    fn generate() -> Self {
        let mut digest = Sha256::new();
        digest.update(Uuid::new_v4().as_bytes());
        digest.update(Uuid::new_v4().as_bytes());
        Self(digest.finalize().into())
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for CursorKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CursorKey([redacted])")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateDocument {
    pub schema_version: u32,
    pub generation: u64,
    /// Canonical digest of state-relevant operator policy. Startup must compare
    /// this before serving so rolling replicas cannot use different limits.
    pub fingerprint: String,
    /// Set only after verifying that every newly managed namespace is empty,
    /// or importing a complete trusted inventory before accepting writes.
    pub initialized: bool,
    /// Random private key for the encrypted backend continuation. Persisted
    /// once with the initial manifest, never derived from public policy data.
    pub cursor_key: CursorKey,
    pub grants: BTreeMap<String, GrantRecord>,
    pub cursors: BTreeMap<String, CursorRecord>,
    pub reservations: BTreeMap<String, ReservationRecord>,
    pub objects: BTreeMap<String, CommittedObject>,
    pub receipts: BTreeMap<String, PublicationReceipt>,
    pub events: BTreeMap<String, OutboxEvent>,
}

impl Default for StateDocument {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            generation: 0,
            fingerprint: String::new(),
            initialized: false,
            cursor_key: CursorKey::generate(),
            grants: BTreeMap::new(),
            cursors: BTreeMap::new(),
            reservations: BTreeMap::new(),
            objects: BTreeMap::new(),
            receipts: BTreeMap::new(),
            events: BTreeMap::new(),
        }
    }
}

#[derive(Clone)]
pub struct SharedState {
    inner: Arc<StateRoot>,
}

struct StateRoot {
    config: StateConfig,
    emit_events: bool,
    replication: Option<crate::config::ReplicationConfig>,
    root: PathBuf,
    directory: File,
    postgres: tokio::sync::OnceCell<postgres_local::LocalPostgres>,
    sqlite: tokio::sync::OnceCell<sqlite_local::LocalSqlite>,
}

pub struct StateTransaction {
    store: SharedState,
    // Never lock the manifest inode itself. Atomic rename replaces it.
    _lock: File,
    pub document: StateDocument,
}

impl SharedState {
    /// Opening is synchronous and happens at explicit service startup. No
    /// state directory is touched when the feature is disabled.
    pub fn open(config: &StateConfig) -> Result<Option<Self>> {
        Self::open_with_events(config, false)
    }

    pub(crate) fn open_with_events(
        config: &StateConfig,
        emit_events: bool,
    ) -> Result<Option<Self>> {
        Self::open_with_replication(config, emit_events, None)
    }

    pub(crate) fn open_with_replication(
        config: &StateConfig,
        emit_events: bool,
        replication: Option<crate::config::ReplicationConfig>,
    ) -> Result<Option<Self>> {
        config.validate()?;
        if replication.is_some() && !config.is_postgres() {
            return Err(HostedError::Config("replicas require PostgreSQL metadata"));
        }
        let Some(root) = config.root() else {
            return Ok(None);
        };
        if !cfg!(target_os = "linux") {
            return Err(HostedError::Unsupported);
        }
        let directory = open_directory(root)?;
        require_private_directory(&directory)?;
        let canonical = std::fs::canonicalize(root).map_err(|_| HostedError::Unavailable)?;
        if canonical != root {
            return Err(HostedError::Config("shared state root must be canonical"));
        }
        let staging = root.join("staging");
        match std::fs::create_dir(&staging) {
            Ok(()) => set_private_directory(&staging)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(HostedError::Unavailable),
        }
        require_private_directory(&open_directory(&staging)?)?;
        // Create the permanent lock inode before any manifest is read. Every
        // replica opens this same inode. It is never unlinked by cleanup.
        let lock = open_regular(&root.join("state.lock"), true, false)?;
        require_private_file(&lock)?;
        Ok(Some(Self {
            inner: Arc::new(StateRoot {
                config: config.clone(),
                emit_events,
                replication,
                root: root.to_owned(),
                directory,
                postgres: tokio::sync::OnceCell::new(),
                sqlite: tokio::sync::OnceCell::new(),
            }),
        }))
    }

    pub fn config(&self) -> &StateConfig {
        &self.inner.config
    }

    pub(crate) fn replicated_binding(&self) -> Option<&str> {
        self.inner
            .replication
            .as_ref()
            .map(|value| value.deployment_id.as_str())
    }

    pub(crate) async fn bootstrap_replicated(&self) -> Result<()> {
        let binding = self.replicated_binding().ok_or(HostedError::Config(
            "init-state requires an explicit replicated workspace deployment",
        ))?;
        // Serving replicas never call this. Replacing a lost database must be
        // an explicit operator action, followed by the empty-namespace check.
        postgres::PgStore::open_replicated(self.config(), binding, self.inner.emit_events, true)
            .await?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn stage_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.inner.root.join("staging").join(id))
    }

    pub fn create_stage(&self, id: &str) -> Result<File> {
        let file = open_regular(&self.stage_path(id)?, true, true)?;
        require_private_file(&file)?;
        Ok(file)
    }

    pub fn open_stage(&self, id: &str) -> Result<File> {
        let file = open_regular(&self.stage_path(id)?, false, false)?;
        require_private_file(&file)?;
        Ok(file)
    }

    pub fn remove_stage(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.stage_path(id)?) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(HostedError::Unavailable),
        }
        open_directory(&self.inner.root.join("staging"))?
            .sync_all()
            .map_err(|_| HostedError::Unavailable)
    }

    pub async fn lock(&self) -> Result<StateTransaction> {
        if self.config().is_postgres() || self.config().is_sqlite() {
            return Err(HostedError::Config(
                "database state requires per-record transactions",
            ));
        }
        let deadline = Instant::now() + LOCK_TIMEOUT;
        let lock = open_regular(&self.inner.root.join("state.lock"), false, false)?;
        require_private_file(&lock)?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(_) => return Err(HostedError::Unavailable),
            }
        }
        if postgres_local::exists(&self.inner.root.join("sqlite-state.json"))?
            || postgres_local::exists(&self.inner.root.join("postgres-state.json"))?
        {
            return Err(HostedError::Config(
                "local state belongs to a database backend or migration",
            ));
        }
        let manifest = self.inner.root.join("state.json");
        let document = match open_regular(&manifest, false, false) {
            Ok(file) => {
                require_private_file(&file)?;
                if file.metadata().map_err(|_| HostedError::Unavailable)?.len()
                    > MAX_STATE_BYTES as u64
                {
                    return Err(HostedError::Unavailable);
                }
                let mut bytes = Vec::new();
                file.take((MAX_STATE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|_| HostedError::Unavailable)?;
                if bytes.len() > MAX_STATE_BYTES {
                    return Err(HostedError::Unavailable);
                }
                let document: StateDocument =
                    serde_json::from_slice(&bytes).map_err(|_| HostedError::Unavailable)?;
                document.validate()?;
                document
            }
            Err(HostedError::NotFound) => {
                if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() != 0 {
                    // Losing the manifest must never silently reset usage.
                    return Err(HostedError::Unavailable);
                }
                StateDocument::default()
            }
            Err(error) => return Err(error),
        };
        // A killed writer can leave its fsynced temporary snapshot before the
        // rename. Once the durable manifest is valid and this lock is held,
        // no other live writer can own such a file. Never reset state from an
        // orphan, and preserve all evidence when the manifest is corrupt.
        let mut removed_snapshot = false;
        for entry in std::fs::read_dir(&self.inner.root)
            .map_err(|_| HostedError::Unavailable)?
            .take(MAX_TRANSIENT)
        {
            let entry = entry.map_err(|_| HostedError::Unavailable)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(id) = name
                .strip_prefix("snapshot-")
                .and_then(|name| name.strip_suffix(".tmp"))
            else {
                continue;
            };
            if validate_id(id).is_err() {
                continue;
            }
            require_private_file(&open_regular(&entry.path(), false, false)?)?;
            std::fs::remove_file(entry.path()).map_err(|_| HostedError::Unavailable)?;
            removed_snapshot = true;
        }
        if removed_snapshot {
            self.inner
                .directory
                .sync_all()
                .map_err(|_| HostedError::Unavailable)?;
        }
        Ok(StateTransaction {
            store: self.clone(),
            _lock: lock,
            document,
        })
    }
}

impl StateStore for SharedState {
    fn transaction(&self) -> futures::future::BoxFuture<'_, Result<StoreTransaction>> {
        Box::pin(async move {
            if self.config().is_postgres() {
                Ok(StoreTransaction::Postgres(
                    self.postgres_store().await?.transaction(true).await?,
                ))
            } else if self.config().is_sqlite() {
                Ok(StoreTransaction::Sqlite(
                    self.sqlite_store().await?.transaction(true).await?,
                ))
            } else {
                Ok(StoreTransaction::Filesystem(self.lock().await?))
            }
        })
    }

    fn read_transaction(&self) -> futures::future::BoxFuture<'_, Result<StoreTransaction>> {
        Box::pin(async move {
            if self.config().is_postgres() {
                Ok(StoreTransaction::Postgres(
                    self.postgres_store().await?.transaction(false).await?,
                ))
            } else if self.config().is_sqlite() {
                Ok(StoreTransaction::Sqlite(
                    self.sqlite_store().await?.transaction(false).await?,
                ))
            } else {
                Ok(StoreTransaction::Filesystem(self.lock().await?))
            }
        })
    }
}

impl StateTransaction {
    /// Persist a complete bounded snapshot. Callers drop the transaction before
    /// transfer I/O, then acquire a fresh transaction to record its outcome.
    pub fn commit(&mut self) -> Result<()> {
        self.document.validate()?;
        self.document.generation = self
            .document
            .generation
            .checked_add(1)
            .ok_or(HostedError::Unavailable)?;
        let bytes = serde_json::to_vec(&self.document).map_err(|_| HostedError::Unavailable)?;
        if bytes.len() > MAX_STATE_BYTES {
            return Err(HostedError::Limit);
        }
        let name = format!("snapshot-{}.tmp", Uuid::new_v4());
        let path = self.store.inner.root.join(name);
        let result = (|| {
            let mut file = open_regular(&path, true, true)?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|_| HostedError::Unavailable)?;
            std::fs::rename(&path, self.store.inner.root.join("state.json"))
                .map_err(|_| HostedError::Unavailable)?;
            self.store
                .inner
                .directory
                .sync_all()
                .map_err(|_| HostedError::Unavailable)?;
            if self
                ._lock
                .metadata()
                .map_err(|_| HostedError::Unavailable)?
                .len()
                == 0
            {
                self._lock
                    .write_all(b"infimount-shared-state-v1\n")
                    .and_then(|()| self._lock.sync_all())
                    .map_err(|_| HostedError::Unavailable)?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    pub fn reserve(&mut self, id: &str, record: ReservationRecord, limits: &Limits) -> Result<()> {
        validate_id(id)?;
        record.validate()?;
        if !self.document.initialized {
            return Err(HostedError::Unavailable);
        }
        if self.document.reservations.contains_key(id)
            || self.document.receipts.contains_key(id)
            || (record.kind == ReservationKind::Upload
                && (self
                    .document
                    .objects
                    .contains_key(&object_key(&record.storage_id, &record.path))
                    || self.document.reservations.values().any(|old| {
                        old.kind == ReservationKind::Upload
                            && old.storage_id == record.storage_id
                            && old.path == record.path
                    })))
        {
            return Err(HostedError::Conflict);
        }
        if record.phase != ReservationPhase::Reserved
            || record.size_bytes > limits.transfer_bytes as u64
            || self.document.reservations.len() >= limits.max_grants.min(MAX_TRANSIENT)
        {
            return Err(HostedError::Limit);
        }
        // Only uploads become objects, receipts and events. A full publication
        // ledger must not prevent downloading an existing artifact, and a
        // download must not consume space reserved for a future publication.
        if record.kind == ReservationKind::Upload {
            let pending_uploads = self
                .document
                .reservations
                .values()
                .filter(|item| item.kind == ReservationKind::Upload)
                .count();
            if self.document.objects.len() + pending_uploads >= MAX_OBJECTS
                || self.document.receipts.len() + pending_uploads >= MAX_TRANSIENT
                || self.document.events.len() + pending_uploads >= MAX_TRANSIENT
            {
                return Err(HostedError::Limit);
            }
        }
        let all_bytes = sum_sizes(
            self.document
                .reservations
                .values()
                .map(|item| item.size_bytes),
        )?;
        let owned = self
            .document
            .reservations
            .values()
            .filter(|item| item.owner == record.owner)
            .collect::<Vec<_>>();
        let owner_bytes = sum_sizes(owned.iter().map(|item| item.size_bytes))?;
        if owned.len() >= limits.max_grants_per_principal
            || all_bytes
                .checked_add(record.size_bytes)
                .and_then(|bytes| bytes.checked_mul(2))
                .is_none_or(|bytes| bytes > limits.staging_bytes as u64)
            || owner_bytes
                .checked_add(record.size_bytes)
                .and_then(|bytes| bytes.checked_mul(2))
                .is_none_or(|bytes| bytes > limits.principal_staging_bytes as u64)
        {
            return Err(HostedError::Limit);
        }
        for quota in self.store.config().quotas() {
            if record.kind != ReservationKind::Upload
                || quota.storage_id != record.storage_id
                || !within(&record.path, &quota.prefix)
            {
                continue;
            }
            let pending = self.document.reservations.values().filter(|item| {
                item.kind == ReservationKind::Upload
                    && item.storage_id == quota.storage_id
                    && within(&item.path, &quota.prefix)
            });
            let committed = self.document.objects.values().filter(|item| {
                item.storage_id == quota.storage_id && within(&item.path, &quota.prefix)
            });
            let mut bytes = record.size_bytes;
            let mut objects = 1_u64;
            for size in pending
                .map(|item| item.size_bytes)
                .chain(committed.map(|item| item.size_bytes))
            {
                bytes = bytes.checked_add(size).ok_or(HostedError::Limit)?;
                objects = objects.checked_add(1).ok_or(HostedError::Limit)?;
            }
            if bytes > quota.max_bytes || objects > quota.max_objects {
                return Err(HostedError::Limit);
            }
        }
        self.document.reservations.insert(id.into(), record);
        Ok(())
    }

    pub fn begin_publication(&mut self, id: &str) -> Result<()> {
        let reservation = self
            .document
            .reservations
            .get_mut(id)
            .ok_or(HostedError::NotFound)?;
        if reservation.kind != ReservationKind::Upload
            || reservation.phase != ReservationPhase::Reserved
        {
            return Err(HostedError::Conflict);
        }
        reservation.phase = ReservationPhase::Publishing;
        Ok(())
    }

    /// Call only after verifying publication, including reconciliation of an
    /// interrupted Publishing operation. This transition and its outbox entry
    /// become durable in the same subsequent commit().
    pub fn complete_publication(
        &mut self,
        id: &str,
        version: Option<String>,
        etag: Option<String>,
        now: u64,
        emit_event: bool,
    ) -> Result<CommittedObject> {
        if self.document.receipts.contains_key(id) {
            return Err(HostedError::Conflict);
        }
        let record = self
            .document
            .reservations
            .get(id)
            .ok_or(HostedError::NotFound)?
            .clone();
        if record.kind != ReservationKind::Upload || record.phase != ReservationPhase::Publishing {
            return Err(HostedError::Conflict);
        }
        let key = object_key(&record.storage_id, &record.path);
        if self.document.objects.contains_key(&key) {
            return Err(HostedError::Conflict);
        }
        if self.document.receipts.len() >= MAX_TRANSIENT
            || self.document.objects.len() >= MAX_OBJECTS
            || (emit_event && self.document.events.len() >= MAX_TRANSIENT)
        {
            return Err(HostedError::Limit);
        }
        let expires_at = self
            .store
            .config()
            .retention()
            .iter()
            .filter(|rule| {
                rule.storage_id == record.storage_id
                    && pattern_matches(&rule.prefix_pattern, &record.path)
            })
            .map(|rule| now.saturating_add(rule.seconds))
            .min();
        let object = CommittedObject {
            publication_id: id.into(),
            owner: record.owner.clone(),
            storage_id: record.storage_id.clone(),
            path: record.path.clone(),
            size_bytes: record.size_bytes,
            sha256: record.sha256.clone(),
            committed_at: now,
            expires_at,
            version,
            etag,
            delete_pending: false,
        };
        self.document.receipts.insert(
            id.into(),
            PublicationReceipt {
                owner: record.owner,
                object_key: key.clone(),
                size_bytes: record.size_bytes,
                sha256: record.sha256,
                committed_at: now,
                expires_at: now.saturating_add(RECEIPT_SECONDS),
            },
        );
        if emit_event {
            let event_id = Uuid::new_v4().to_string();
            self.document.events.insert(
                event_id.clone(),
                OutboxEvent {
                    payload: PublishEvent {
                        schema_version: 1,
                        event_id,
                        event_type: "artifact.published".into(),
                        published_at: now,
                        object: ObjectReference {
                            storage_id: object.storage_id.clone(),
                            path: object.path.clone(),
                            size_bytes: object.size_bytes,
                            sha256: object.sha256.clone(),
                        },
                    },
                    attempts: 0,
                    next_attempt_at: now,
                    lease_id: None,
                    leased_until: 0,
                    delivered_at: None,
                    failed_at: None,
                },
            );
        }
        self.document.objects.insert(key, object.clone());
        self.document.reservations.remove(id);
        self.document.grants.remove(id);
        Ok(object)
    }

    pub fn release_reservation(&mut self, id: &str) -> Result<()> {
        if self
            .document
            .reservations
            .get(id)
            .is_some_and(|record| record.phase == ReservationPhase::Publishing)
        {
            return Err(HostedError::Conflict);
        }
        self.document.reservations.remove(id);
        self.document.grants.remove(id);
        Ok(())
    }

    pub fn mark_expired_objects(&mut self, now: u64) -> Vec<CommittedObject> {
        let mut expired = Vec::new();
        for object in self.document.objects.values_mut() {
            if object.delete_pending || object.expires_at.is_some_and(|expiry| expiry <= now) {
                object.delete_pending = true;
                expired.push(object.clone());
            }
        }
        expired
    }

    pub fn finish_deletion(&mut self, object: &CommittedObject) -> Result<()> {
        let key = object_key(&object.storage_id, &object.path);
        let current = self
            .document
            .objects
            .get(&key)
            .ok_or(HostedError::NotFound)?;
        if !current.delete_pending || current.publication_id != object.publication_id {
            return Err(HostedError::Conflict);
        }
        self.document.objects.remove(&key);
        Ok(())
    }

    /// Prune metadata only. Return expired non-Publishing reservation IDs so
    /// the caller deletes and fsyncs their shared stages before releasing them.
    /// Publishing records are never garbage-collected by time alone.
    pub fn prune(&mut self, now: u64) -> Vec<String> {
        self.document
            .cursors
            .retain(|_, cursor| cursor.expires_at > now);
        self.document
            .receipts
            .retain(|_, receipt| receipt.expires_at > now);
        self.document.events.retain(|_, event| {
            // Terminal failures remain inspectable for the same bounded window
            // as successful notifications. Never age out pending or leased work.
            if event.lease_id.is_some() && event.leased_until > now {
                return true;
            }
            event
                .delivered_at
                .or(event.failed_at)
                .is_none_or(|terminal| terminal.saturating_add(TERMINAL_EVENT_SECONDS) > now)
        });
        self.document.grants.retain(|id, grant| {
            grant.expires_at > now || self.document.reservations.contains_key(id)
        });
        self.document
            .reservations
            .iter()
            .filter(|(_, record)| {
                record.phase == ReservationPhase::Reserved && record.expires_at <= now
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn ensure_object_live(&self, storage_id: &str, path: &str, now: u64) -> Result<()> {
        if self
            .document
            .objects
            .get(&object_key(storage_id, path))
            .is_some_and(|object| {
                object.delete_pending || object.expires_at.is_some_and(|expires| expires <= now)
            })
        {
            return Err(HostedError::NotFound);
        }
        Ok(())
    }
}

impl ReservationRecord {
    fn validate(&self) -> Result<()> {
        if !valid_hash(&self.owner)
            || !valid_identity(&self.storage_id)
            || !canonical_prefix(&self.path)
            || !(valid_hash(&self.sha256)
                || (self.kind == ReservationKind::Download && self.sha256.is_empty()))
            || self.expires_at == 0
        {
            return Err(HostedError::Unavailable);
        }
        Ok(())
    }
}

impl StateDocument {
    fn validate(&self) -> Result<()> {
        // Completed grants retain owner-bound receipt responses for 24 hours.
        // Their capacity is independent of active uploads and downloads.
        let completed_grants = self
            .grants
            .values()
            .filter(|grant| grant.kind == "completed")
            .count();
        if self.schema_version != SCHEMA_VERSION
            || self.cursor_key.0.iter().all(|byte| *byte == 0)
            || ((self.initialized || !self.fingerprint.is_empty())
                && !valid_hash(&self.fingerprint))
            || self.objects.len() > MAX_OBJECTS
            || completed_grants > MAX_TRANSIENT
            || self.grants.len() - completed_grants > MAX_TRANSIENT
            || [
                self.cursors.len(),
                self.reservations.len(),
                self.receipts.len(),
                self.events.len(),
            ]
            .into_iter()
            .any(|count| count > MAX_TRANSIENT)
        {
            return Err(HostedError::Unavailable);
        }
        for (id, grant) in &self.grants {
            validate_id(id)?;
            if !valid_hash(&grant.owner)
                || !valid_canonical(&grant.canonical)
                || grant.expires_at == 0
                || !matches!(grant.kind.as_str(), "upload" | "download" | "completed")
                || grant.acting_for.as_ref().is_some_and(|value| {
                    value.is_empty()
                        || value.len() > 128
                        || !value
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            {
                return Err(HostedError::Unavailable);
            }
            grant.validate_payload()?;
        }
        for (id, cursor) in &self.cursors {
            validate_id(id)?;
            if !valid_hash(&cursor.owner)
                || !valid_canonical(&cursor.canonical)
                || cursor.expires_at == 0
                || cursor
                    .backend
                    .as_ref()
                    .is_some_and(|value| value.len() > 64 * 1024)
            {
                return Err(HostedError::Unavailable);
            }
        }
        for (id, record) in &self.reservations {
            validate_id(id)?;
            record.validate()?;
        }
        for (key, object) in &self.objects {
            if key != &object_key(&object.storage_id, &object.path)
                || !valid_hash(&object.owner)
                || !valid_identity(&object.storage_id)
                || !canonical_prefix(&object.path)
                || !valid_hash(&object.sha256)
                || object
                    .version
                    .as_ref()
                    .is_some_and(|value| value.len() > MAX_PROVIDER_REFERENCE_BYTES)
                || object
                    .etag
                    .as_ref()
                    .is_some_and(|value| value.len() > MAX_PROVIDER_REFERENCE_BYTES)
            {
                return Err(HostedError::Unavailable);
            }
            validate_id(&object.publication_id)?;
        }
        for (id, receipt) in &self.receipts {
            validate_id(id)?;
            if !valid_hash(&receipt.owner)
                || !valid_hash(&receipt.object_key)
                || !valid_hash(&receipt.sha256)
            {
                return Err(HostedError::Unavailable);
            }
        }
        for (id, event) in &self.events {
            validate_id(id)?;
            let payload = &event.payload;
            if payload.event_id != *id
                || payload.schema_version != 1
                || payload.event_type != "artifact.published"
                || !valid_identity(&payload.object.storage_id)
                || !canonical_prefix(&payload.object.path)
                || !valid_hash(&payload.object.sha256)
                || event.attempts > 16
                || event
                    .lease_id
                    .as_ref()
                    .is_some_and(|id| validate_id(id).is_err())
                || serde_json::to_vec(payload).map_or(true, |bytes| bytes.len() > MAX_EVENT_BYTES)
            {
                return Err(HostedError::Unavailable);
            }
        }
        Ok(())
    }
}

pub fn object_key(storage_id: &str, path: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"infimount-hosted-object-v1\0");
    for value in [storage_id, path] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn sum_sizes(mut values: impl Iterator<Item = u64>) -> Result<u64> {
    values.try_fold(0_u64, |total, size| {
        total.checked_add(size).ok_or(HostedError::Limit)
    })
}

fn validate_id(id: &str) -> Result<()> {
    if Uuid::parse_str(id).is_err() || id.len() != 36 || id.to_ascii_lowercase() != id {
        return Err(HostedError::InvalidRequest);
    }
    Ok(())
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_canonical(value: &str) -> bool {
    value.strip_prefix('/').is_some_and(canonical_prefix)
}

fn within(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn valid_pattern(pattern: &str) -> bool {
    canonical_prefix(pattern)
        && pattern
            .split('/')
            .all(|segment| segment == "*" || !segment.contains('*'))
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    let mut parts = path.split('/');
    pattern.split('/').all(|expected| {
        parts
            .next()
            .is_some_and(|actual| expected == "*" || expected == actual)
    })
}

#[cfg(target_os = "linux")]
fn open_directory(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| HostedError::Unavailable)
}

#[cfg(not(target_os = "linux"))]
fn open_directory(_: &Path) -> Result<File> {
    Err(HostedError::Unsupported)
}

#[cfg(target_os = "linux")]
fn open_regular(path: &Path, create: bool, create_new: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .create_new(create_new)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => HostedError::NotFound,
            std::io::ErrorKind::AlreadyExists => HostedError::Conflict,
            _ => HostedError::Unavailable,
        })
}

#[cfg(not(target_os = "linux"))]
fn open_regular(_: &Path, _: bool, _: bool) -> Result<File> {
    Err(HostedError::Unsupported)
}

#[cfg(target_os = "linux")]
fn require_private_directory(file: &File) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = file.metadata().map_err(|_| HostedError::Unavailable)?;
    // All replicas run as one service UID. Group/world access would permit
    // another principal to replace the permanent lock or edit quota records.
    if !metadata.is_dir()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(HostedError::Config(
            "shared state directory must be private to the service UID",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn require_private_directory(_: &File) -> Result<()> {
    Err(HostedError::Unsupported)
}

#[cfg(target_os = "linux")]
fn require_private_file(file: &File) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = file.metadata().map_err(|_| HostedError::Unavailable)?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(HostedError::Unavailable);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn require_private_file(_: &File) -> Result<()> {
    Err(HostedError::Unsupported)
}

#[cfg(target_os = "linux")]
fn set_private_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| HostedError::Unavailable)
}

#[cfg(not(target_os = "linux"))]
fn set_private_directory(_: &Path) -> Result<()> {
    Err(HostedError::Unsupported)
}

#[cfg(test)]
mod capacity_tests {
    use super::*;

    #[test]
    fn policy_collections_have_no_legacy_count_ceiling() {
        let root = tempfile::tempdir().unwrap();
        let quotas: Vec<PrefixQuota> = (0..1025)
            .map(|index| PrefixQuota {
                storage_id: "storage".into(),
                prefix: format!("tenants/tenant-{index}"),
                max_bytes: 1024,
                max_objects: 1,
            })
            .collect();
        let retention: Vec<RetentionRule> = (0..1025)
            .map(|index| RetentionRule {
                storage_id: "storage".into(),
                prefix_pattern: format!("tenants/tenant-{index}/runs/*"),
                seconds: 60,
            })
            .collect();
        let config = StateConfig::Sqlite {
            root: root.path().into(),
            quotas,
            retention,
            capacities: StateCapacities::default(),
        };
        config.validate().unwrap();
        for invalid_case in 0..4 {
            let mut invalid = config.clone();
            if let StateConfig::Sqlite {
                quotas, retention, ..
            } = &mut invalid
            {
                match invalid_case {
                    0 => quotas[1024] = quotas[0].clone(),
                    1 => quotas[1024].storage_id = "invalid\nstorage".into(),
                    2 => retention[1024] = retention[0].clone(),
                    _ => retention[1024].prefix_pattern = "../outside".into(),
                }
            }
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn indexed_capacities_are_optional_without_an_artificial_numeric_ceiling() {
        let root = tempfile::tempdir().unwrap();
        let mut config: StateConfig = serde_json::from_value(serde_json::json!({
            "mode": "sqlite", "root": root.path()
        }))
        .unwrap();
        assert_eq!(config.capacities(), Some(&StateCapacities::default()));
        assert_eq!(config.capacities().unwrap().max_objects, None);
        config.validate().unwrap();

        if let StateConfig::Sqlite { capacities, .. } = &mut config {
            capacities.max_objects = Some(i64::MAX as u64);
            capacities.max_receipts = Some(10_000_001);
            capacities.max_events = Some(1);
        }
        config.validate().unwrap();
        for invalid in [0, i64::MAX as u64 + 1] {
            if let StateConfig::Sqlite { capacities, .. } = &mut config {
                capacities.max_objects = Some(invalid);
            }
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn numeric_capacity_configuration_remains_explicit_and_null_means_uncapped() {
        let value = serde_json::json!({
            "max_objects": 10, "max_receipts": 20, "max_events": 30
        });
        let capacities: StateCapacities = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(capacities.max_objects, Some(10));
        assert_eq!(serde_json::to_value(capacities).unwrap(), value);
        let capacities: StateCapacities = serde_json::from_value(serde_json::json!({
            "max_objects": null, "max_receipts": 20
        }))
        .unwrap();
        assert_eq!(capacities.max_objects, None);
        assert_eq!(capacities.max_receipts, Some(20));
        assert_eq!(capacities.max_events, None);
    }

    #[test]
    fn uncapped_history_still_rejects_counter_overflow() {
        assert!(can_admit_count(1_000_001, 4_096, None));
        assert!(can_admit_count(100_001, 4_096, None));
        assert!(can_admit_count(8, 1, Some(10)));
        assert!(!can_admit_count(8, 2, Some(10)));
        assert!(!can_admit_count(i64::MAX, 0, None));
        assert!(!can_admit_count(i64::MAX - 1, 1, None));
        assert!(!can_admit_count(-1, 0, None));
        assert!(!can_admit_count(0, -1, None));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn configuration(root: &Path, max_bytes: u64, max_objects: u64) -> StateConfig {
        StateConfig::SharedFilesystem {
            root: root.into(),
            quotas: vec![PrefixQuota {
                storage_id: "storage".into(),
                prefix: "tenants/one".into(),
                max_bytes,
                max_objects,
            }],
            retention: vec![RetentionRule {
                storage_id: "storage".into(),
                prefix_pattern: "tenants/*/runs/*".into(),
                seconds: 5,
            }],
        }
    }

    fn root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn reservation(path: &str, bytes: u64) -> ReservationRecord {
        ReservationRecord {
            kind: ReservationKind::Upload,
            owner: "a".repeat(64),
            storage_id: "storage".into(),
            path: path.into(),
            size_bytes: bytes,
            sha256: "f".repeat(64),
            expires_at: 200,
            phase: ReservationPhase::Reserved,
        }
    }

    async fn initialized(config: &StateConfig) -> SharedState {
        let state = SharedState::open(config).unwrap().unwrap();
        let mut transaction = state.lock().await.unwrap();
        transaction.document.initialized = true;
        transaction.document.fingerprint = "b".repeat(64);
        transaction.commit().unwrap();
        drop(transaction);
        state
    }

    #[tokio::test]
    async fn filesystem_refuses_database_markers_even_with_a_restored_manifest() {
        let directory = root();
        let config = configuration(directory.path(), 10, 10);
        let state = initialized(&config).await;
        let manifest = directory.path().join("state.json");
        let original = std::fs::read(&manifest).unwrap();
        for name in ["sqlite-state.json", "postgres-state.json"] {
            let marker = directory.path().join(name);
            std::fs::write(&marker, b"recorded database migration").unwrap();
            assert!(matches!(state.lock().await, Err(HostedError::Config(_))));
            assert_eq!(std::fs::read(&manifest).unwrap(), original);
            std::fs::remove_file(marker).unwrap();
        }
        assert!(state.lock().await.is_ok());
    }

    #[tokio::test]
    async fn private_cursor_key_persists_across_replicas_and_rejects_missing_state() {
        let first_root = root();
        let config = configuration(first_root.path(), 10, 10);
        let first = initialized(&config).await;
        let key = {
            let transaction = first.lock().await.unwrap();
            assert!(format!("{:?}", transaction.document.cursor_key).contains("redacted"));
            *transaction.document.cursor_key.as_bytes()
        };
        let second = SharedState::open(&config).unwrap().unwrap();
        let transaction = second.lock().await.unwrap();
        assert_eq!(transaction.document.cursor_key.as_bytes(), &key);

        let mut serialized = serde_json::to_value(&transaction.document).unwrap();
        serialized.as_object_mut().unwrap().remove("cursor_key");
        assert!(serde_json::from_value::<StateDocument>(serialized).is_err());
        let mut invalid = transaction.document.clone();
        invalid.cursor_key = CursorKey([0; 32]);
        assert!(invalid.validate().is_err());
        drop(transaction);

        let other_root = root();
        let other = initialized(&configuration(other_root.path(), 10, 10)).await;
        let transaction = other.lock().await.unwrap();
        assert_ne!(transaction.document.cursor_key.as_bytes(), &key);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_replicas_reserve_atomically_before_staging() {
        let root = root();
        let config = configuration(root.path(), 10, 10);
        let first = initialized(&config).await;
        let second = SharedState::open(&config).unwrap().unwrap();
        let attempt = |state: SharedState, path: &'static str| async move {
            let id = Uuid::new_v4().to_string();
            let mut transaction = state.lock().await.unwrap();
            transaction.reserve(&id, reservation(path, 6), &Limits::default())?;
            transaction.commit()?;
            drop(transaction);
            // An allocation only occurs after its reservation is durable.
            state.create_stage(&id)?.write_all(b"123456").unwrap();
            Ok::<_, HostedError>(id)
        };
        let (left, right) = tokio::join!(
            attempt(first.clone(), "tenants/one/runs/run/first"),
            attempt(second, "tenants/one/runs/run/second"),
        );
        assert!(matches!(
            (&left, &right),
            (Ok(_), Err(HostedError::Limit)) | (Err(HostedError::Limit), Ok(_))
        ));
        let transaction = first.lock().await.unwrap();
        assert_eq!(transaction.document.reservations.len(), 1);
        assert_eq!(
            std::fs::read_dir(root.path().join("staging"))
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn quota_tenant_is_canonical_prefix_and_downloads_share_only_staging_budget() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        let mut transaction = state.lock().await.unwrap();
        let upload_id = Uuid::new_v4().to_string();
        transaction
            .reserve(
                &upload_id,
                reservation("tenants/one/file", 5),
                &Limits::default(),
            )
            .unwrap();
        let over = Uuid::new_v4().to_string();
        assert_eq!(
            transaction.reserve(
                &over,
                reservation("tenants/one/other", 0),
                &Limits::default()
            ),
            Err(HostedError::Limit)
        );
        transaction
            .reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one-extra/file", 100),
                &Limits::default(),
            )
            .unwrap();
        let mut download = reservation("tenants/one/file", 5);
        download.kind = ReservationKind::Download;
        download.sha256.clear();
        let download_id = Uuid::new_v4().to_string();
        transaction
            .reserve(&download_id, download, &Limits::default())
            .unwrap();
        assert_eq!(
            transaction.begin_publication(&download_id),
            Err(HostedError::Conflict)
        );
        let limits = Limits {
            principal_staging_bytes: 110,
            ..Default::default()
        };
        assert_eq!(
            transaction.reserve(&over, reservation("tenants/two/new", 1), &limits),
            Err(HostedError::Limit)
        );
        transaction.commit().unwrap();
    }

    #[tokio::test]
    async fn full_publication_collections_do_not_block_downloads() {
        for collection in ["objects", "receipts", "events"] {
            let root = root();
            let config = configuration(root.path(), u64::MAX, u64::MAX);
            let state = initialized(&config).await;
            let mut transaction = state.lock().await.unwrap();
            let id = Uuid::new_v4().to_string();
            let principal = crate::auth::Principal {
                issuer: "https://issuer.example".into(),
                subject: "alice".into(),
                tenant: "alpha".into(),
                client_id: "artifact-agent".into(),
                scopes: Default::default(),
                expires_at: 200,
            };
            let audit_identity = serde_json::json!({
                "issuer": principal.issuer,
                "subject": principal.subject,
                "tenant": principal.tenant,
                "client_id": principal.client_id,
            });
            let mut pending_upload = reservation("tenants/one/file", 1);
            pending_upload.owner = principal.owner_key();
            transaction
                .reserve(&id, pending_upload, &Limits::default())
                .unwrap();
            transaction.begin_publication(&id).unwrap();
            let object = transaction
                .complete_publication(&id, None, None, 100, true)
                .unwrap();
            let receipt = transaction.document.receipts[&id].clone();
            let event = transaction.document.events.values().next().unwrap().clone();
            let completed_grant = GrantRecord {
                owner: receipt.owner.clone(),
                canonical: "/Artifacts/tenants/one/file".into(),
                acting_for: None,
                expires_at: receipt.expires_at,
                kind: "completed".into(),
                data: serde_json::json!({
                    "audit_identity": audit_identity,
                    "size": 1,
                    "sha256": receipt.sha256,
                    "content_type": null,
                    "stage_key": null,
                    "status": "committed",
                    "identity": null,
                    "receipt": {"upload_id": id, "state": "committed", "path": "/Artifacts/tenants/one/file", "written_bytes": 1, "sha256": receipt.sha256, "content_type": "application/octet-stream", "overwrite": false}
                }),
            };
            transaction
                .document
                .grants
                .insert(id, completed_grant.clone());
            let capacity = if collection == "objects" {
                MAX_OBJECTS
            } else {
                MAX_TRANSIENT
            };
            for index in 1..capacity {
                let id = Uuid::new_v4().to_string();
                match collection {
                    "objects" => {
                        let mut object = object.clone();
                        object.publication_id = id;
                        object.path = format!("tenants/one/file-{index}");
                        transaction
                            .document
                            .objects
                            .insert(object_key(&object.storage_id, &object.path), object);
                    }
                    "receipts" => {
                        transaction
                            .document
                            .receipts
                            .insert(id.clone(), receipt.clone());
                        let mut grant = completed_grant.clone();
                        grant.data["receipt"]["upload_id"] = serde_json::json!(id);
                        transaction.document.grants.insert(id, grant);
                    }
                    "events" => {
                        let mut event = event.clone();
                        event.payload.event_id = id.clone();
                        transaction.document.events.insert(id, event);
                    }
                    _ => unreachable!(),
                }
            }
            transaction.document.validate().unwrap();
            let mut download = reservation("tenants/one/file", 1);
            download.owner = principal.owner_key();
            download.kind = ReservationKind::Download;
            let download_id = Uuid::new_v4().to_string();
            transaction
                .reserve(&download_id, download.clone(), &Limits::default())
                .unwrap_or_else(|error| {
                    panic!("{collection} capacity blocked a download: {error}")
                });
            transaction.document.grants.insert(
                download_id.clone(),
                GrantRecord {
                    owner: download.owner.clone(),
                    canonical: "/Artifacts/tenants/one/file".into(),
                    acting_for: None,
                    expires_at: download.expires_at,
                    kind: "download".into(),
                    data: serde_json::json!({
                        "audit_identity": audit_identity,
                        "size": 1,
                        "sha256": download.sha256,
                        "content_type": null,
                        "stage_key": null,
                        "status": "ready",
                        "identity": {"size": 1, "version": null, "etag": null, "local": null},
                        "receipt": null
                    }),
                },
            );
            // Exercise the durable commit too: a full set of completed grants
            // must leave room for the newly admitted active download grant.
            transaction.commit().unwrap();
            assert_eq!(
                transaction.reserve(
                    &Uuid::new_v4().to_string(),
                    reservation("tenants/one/new", 1),
                    &Limits::default(),
                ),
                Err(HostedError::Limit),
                "{collection} capacity must still block uploads",
            );
            assert_eq!(
                transaction.reserve(
                    &Uuid::new_v4().to_string(),
                    download,
                    &Limits {
                        max_grants: 1,
                        ..Limits::default()
                    },
                ),
                Err(HostedError::Limit),
                "downloads must still obey the transfer reservation budget",
            );
            if collection == "receipts" {
                transaction
                    .document
                    .grants
                    .insert(Uuid::new_v4().to_string(), completed_grant);
                assert_eq!(
                    transaction.document.validate(),
                    Err(HostedError::Unavailable),
                    "completed grant history remains bounded"
                );
            }
        }
    }

    #[tokio::test]
    async fn pending_download_does_not_consume_the_last_publication_slot() {
        let root = root();
        let config = configuration(root.path(), u64::MAX, u64::MAX);
        let state = initialized(&config).await;
        let mut transaction = state.lock().await.unwrap();
        let id = Uuid::new_v4().to_string();
        transaction
            .reserve(&id, reservation("tenants/one/file", 1), &Limits::default())
            .unwrap();
        transaction.begin_publication(&id).unwrap();
        transaction
            .complete_publication(&id, None, None, 100, false)
            .unwrap();
        let receipt = transaction.document.receipts[&id].clone();
        for _ in 1..MAX_TRANSIENT - 1 {
            transaction
                .document
                .receipts
                .insert(Uuid::new_v4().to_string(), receipt.clone());
        }
        let mut download = reservation("tenants/one/file", 1);
        download.kind = ReservationKind::Download;
        transaction
            .reserve(&Uuid::new_v4().to_string(), download, &Limits::default())
            .unwrap();
        transaction
            .reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/new", 1),
                &Limits::default(),
            )
            .unwrap();
        assert_eq!(
            transaction.reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/over", 1),
                &Limits::default()
            ),
            Err(HostedError::Limit)
        );
        transaction.commit().unwrap();
    }

    #[tokio::test]
    async fn outbox_pruning_expires_only_terminal_results() {
        let root = root();
        let config = configuration(root.path(), u64::MAX, u64::MAX);
        let state = initialized(&config).await;
        let mut transaction = state.lock().await.unwrap();
        let id = Uuid::new_v4().to_string();
        transaction
            .reserve(&id, reservation("tenants/one/file", 1), &Limits::default())
            .unwrap();
        transaction.begin_publication(&id).unwrap();
        transaction
            .complete_publication(&id, None, None, 100, true)
            .unwrap();
        let pending_id = transaction.document.events.keys().next().unwrap().clone();
        let pending = transaction.document.events[&pending_id].clone();
        let mut ids = Vec::new();
        for terminal in ["delivered", "failed", "leased"] {
            let mut event = pending.clone();
            let id = Uuid::new_v4().to_string();
            event.payload.event_id = id.clone();
            match terminal {
                "delivered" => event.delivered_at = Some(100),
                "failed" => event.failed_at = Some(100),
                "leased" => {
                    event.lease_id = Some(Uuid::new_v4().to_string());
                    event.leased_until = 100 + TERMINAL_EVENT_SECONDS + 10;
                }
                _ => unreachable!(),
            }
            transaction.document.events.insert(id.clone(), event);
            ids.push(id);
        }
        transaction.prune(99 + TERMINAL_EVENT_SECONDS);
        assert_eq!(transaction.document.events.len(), 4);
        transaction.prune(100 + TERMINAL_EVENT_SECONDS);
        assert!(!transaction.document.events.contains_key(&ids[0]));
        assert!(!transaction.document.events.contains_key(&ids[1]));
        assert!(transaction.document.events.contains_key(&pending_id));
        assert!(transaction.document.events.contains_key(&ids[2]));
        transaction.commit().unwrap();
    }

    #[tokio::test]
    async fn crash_recovery_keeps_publishing_quota_and_commits_one_receipt_and_event() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        let id = Uuid::new_v4().to_string();
        {
            let mut transaction = state.lock().await.unwrap();
            transaction
                .reserve(
                    &id,
                    reservation("tenants/one/runs/r1/file", 5),
                    &Limits::default(),
                )
                .unwrap();
            transaction.begin_publication(&id).unwrap();
            transaction.commit().unwrap();
        }
        drop(state);
        let restarted = SharedState::open(&config).unwrap().unwrap();
        let mut transaction = restarted.lock().await.unwrap();
        assert!(transaction.prune(1000).is_empty());
        assert_eq!(
            transaction.release_reservation(&id),
            Err(HostedError::Conflict)
        );
        assert_eq!(
            transaction.reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/new", 1),
                &Limits::default()
            ),
            Err(HostedError::Limit)
        );
        // The storage integration independently verifies/retries exact bytes
        // before it invokes this durable accounting transition.
        let object = transaction
            .complete_publication(
                &id,
                Some("version-1".into()),
                Some("etag".into()),
                100,
                true,
            )
            .unwrap();
        assert_eq!(object.expires_at, Some(105));
        assert_eq!(
            transaction
                .complete_publication(&id, None, None, 101, true)
                .unwrap_err(),
            HostedError::Conflict
        );
        assert_eq!(transaction.document.objects.len(), 1);
        assert_eq!(transaction.document.receipts.len(), 1);
        assert_eq!(transaction.document.events.len(), 1);
        assert!(transaction.document.reservations.is_empty());
        transaction.commit().unwrap();
        drop(transaction);
        let reread = restarted.lock().await.unwrap();
        assert_eq!(reread.document.events.len(), 1);
    }

    #[tokio::test]
    async fn logical_retention_precedes_deletion_and_quota_release() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        let id = Uuid::new_v4().to_string();
        let mut transaction = state.lock().await.unwrap();
        transaction
            .reserve(
                &id,
                reservation("tenants/one/runs/run/file", 5),
                &Limits::default(),
            )
            .unwrap();
        transaction.begin_publication(&id).unwrap();
        transaction
            .complete_publication(&id, Some("specific-version".into()), None, 100, false)
            .unwrap();
        assert!(transaction
            .ensure_object_live("storage", "tenants/one/runs/run/file", 104)
            .is_ok());
        assert_eq!(
            transaction.ensure_object_live("storage", "tenants/one/runs/run/file", 105),
            Err(HostedError::NotFound)
        );
        let expired = transaction.mark_expired_objects(105);
        assert_eq!(expired.len(), 1);
        transaction.commit().unwrap();
        assert_eq!(
            transaction.reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/new", 1),
                &Limits::default()
            ),
            Err(HostedError::Limit)
        );
        transaction.finish_deletion(&expired[0]).unwrap();
        transaction
            .reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/new", 5),
                &Limits::default(),
            )
            .unwrap();
        transaction.commit().unwrap();
    }

    #[tokio::test]
    async fn corrupted_or_missing_manifest_never_resets_usage() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        std::fs::write(root.path().join("state.json"), b"{\"schema_version\":999}").unwrap();
        assert!(matches!(state.lock().await, Err(HostedError::Unavailable)));
        std::fs::remove_file(root.path().join("state.json")).unwrap();
        assert!(matches!(state.lock().await, Err(HostedError::Unavailable)));
        assert!(!root.path().join("state.json").exists());
    }

    #[tokio::test]
    async fn restart_reclaims_only_abandoned_canonical_manifest_snapshots() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        let orphan = root.path().join(format!("snapshot-{}.tmp", Uuid::new_v4()));
        let mut file = open_regular(&orphan, true, true).unwrap();
        file.write_all(b"interrupted snapshot").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let unrelated = root.path().join("snapshot-operator-note.tmp");
        std::fs::write(&unrelated, b"do not remove unrelated files").unwrap();
        let transaction = state.lock().await.unwrap();
        assert!(!orphan.exists());
        assert!(unrelated.exists());
        assert!(transaction.document.initialized);
        drop(transaction);
        let mut file = open_regular(&orphan, true, true).unwrap();
        file.write_all(b"keep for diagnosis when manifest is corrupt")
            .unwrap();
        drop(file);
        std::fs::write(root.path().join("state.json"), b"corrupt").unwrap();
        assert!(state.lock().await.is_err());
        assert!(orphan.exists());
    }

    #[test]
    fn shared_staging_rejects_symlinks_hardlinks_and_noncanonical_ids() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = SharedState::open(&config).unwrap().unwrap();
        assert!(matches!(
            state.create_stage("../escape"),
            Err(HostedError::InvalidRequest)
        ));
        let outside = tempfile::NamedTempFile::new().unwrap();
        let symlink_id = Uuid::new_v4().to_string();
        std::os::unix::fs::symlink(outside.path(), state.stage_path(&symlink_id).unwrap()).unwrap();
        assert!(state.open_stage(&symlink_id).is_err());
        let linked_id = Uuid::new_v4().to_string();
        std::fs::hard_link(outside.path(), state.stage_path(&linked_id).unwrap()).unwrap();
        assert!(state.open_stage(&linked_id).is_err());
        let id = Uuid::new_v4().to_string();
        let mut stage = state.create_stage(&id).unwrap();
        stage.write_all(b"private").unwrap();
        stage.sync_all().unwrap();
        drop(stage);
        let mut bytes = Vec::new();
        state
            .open_stage(&id)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"private");
        state.remove_stage(&id).unwrap();
        assert!(matches!(state.open_stage(&id), Err(HostedError::NotFound)));
    }

    #[test]
    fn retention_pattern_is_segment_scoped_and_configuration_is_bounded() {
        assert!(pattern_matches("tenants/*/runs/*", "tenants/a/runs/1/file"));
        assert!(!pattern_matches("tenants/*/runs/*", "tenants/a/runs"));
        assert!(!pattern_matches(
            "tenants/*/runs/*",
            "tenants/a/users/b/runs/1"
        ));
        assert!(!valid_pattern("tenants/ab*/runs"));
        assert!(!valid_pattern("tenants/**/runs"));
        assert!(!valid_pattern("tenants/../runs"));
        assert!(StateConfig::Disabled.validate().is_ok());
        let config = configuration(Path::new("relative"), 10, 1);
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn killed_replica_releases_lock_but_retains_publication_intent() {
        let root = root();
        let config = configuration(root.path(), 5, 1);
        let state = initialized(&config).await;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("state::tests::crash_writer_child")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env("INFIMOUNT_TEST_STATE_CRASH_ROOT", root.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let marker = root.path().join("child-ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < deadline {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before committing its intent"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !marker.exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not commit its intent");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let mut transaction = state.lock().await.unwrap();
        assert_eq!(transaction.document.reservations.len(), 1);
        let record = transaction.document.reservations.values().next().unwrap();
        assert_eq!(record.phase, ReservationPhase::Publishing);
        assert!(transaction.prune(1000).is_empty());
        assert_eq!(
            transaction.reserve(
                &Uuid::new_v4().to_string(),
                reservation("tenants/one/new", 1),
                &Limits::default()
            ),
            Err(HostedError::Limit)
        );
    }

    #[test]
    fn crash_writer_child() {
        let Some(root) = std::env::var_os("INFIMOUNT_TEST_STATE_CRASH_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let config = configuration(&root, 5, 1);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let state = SharedState::open(&config).unwrap().unwrap();
            let mut transaction = state.lock().await.unwrap();
            let id = Uuid::new_v4().to_string();
            transaction
                .reserve(
                    &id,
                    reservation("tenants/one/runs/run/file", 5),
                    &Limits::default(),
                )
                .unwrap();
            transaction.begin_publication(&id).unwrap();
            transaction.commit().unwrap();
            std::fs::write(root.join("child-ready"), b"ready").unwrap();
            // The parent terminates this process while its OS lock is held.
            std::future::pending::<()>().await;
        });
    }
}
