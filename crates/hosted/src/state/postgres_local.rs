//! PostgreSQL bindings for standalone stages and portable workspace replicas.
//!
//! Retiring state.json before the database import is committed prevents older
//! filesystem-backed binaries from restarting against stale quota accounting.
use super::record_validation::Record;
use super::*;
use crate::config::HostedConfig;

const MARKER: &str = "postgres-state.json";
const ARCHIVE: &str = "state.pre-postgres.json";
const MAX_MARKER_BYTES: usize = 4096;

pub(super) struct LocalPostgres {
    store: postgres::PgStore,
    // Standalone transfers retain their local inode ownership until the last
    // worker goes away. Portable transfers never acknowledge local stage data.
    _lock: Option<File>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Fresh,
    Migrating,
    Active,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SourceKind {
    #[default]
    Json,
    Sqlite,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    schema_version: u32,
    binding: String,
    target: String,
    phase: Phase,
    source_sha256: Option<String>,
    fingerprint: Option<String>,
    #[serde(default)]
    source_kind: SourceKind,
}

impl Marker {
    fn validate(&self) -> Result<()> {
        validate_id(&self.binding)?;
        if self.schema_version != 1
            || !valid_hash(&self.target)
            || self
                .source_sha256
                .as_deref()
                .is_some_and(|hash| !valid_hash(hash))
            || self
                .fingerprint
                .as_deref()
                .is_some_and(|hash| !valid_hash(hash))
            || self.source_sha256.is_some() != self.fingerprint.is_some()
            || (self.phase == Phase::Migrating && self.source_sha256.is_none())
            || (self.phase == Phase::Fresh && self.source_sha256.is_some())
            || (self.source_kind == SourceKind::Sqlite && self.source_sha256.is_none())
        {
            return Err(HostedError::Unavailable);
        }
        Ok(())
    }
}

impl SharedState {
    pub(super) async fn postgres_store(&self) -> Result<&postgres::PgStore> {
        let local = self
            .inner
            .postgres
            .get_or_try_init(|| async {
                if let Some(replication) = &self.inner.replication {
                    require_disposable_root(self)?;
                    // A serving replica may only open an explicitly initialized
                    // deployment. An empty/replaced database must not silently
                    // discard the ledger for existing provider objects.
                    let store = postgres::PgStore::open_replicated(
                        self.config(),
                        &replication.deployment_id,
                        self.inner.emit_events,
                        false,
                    )
                    .await?;
                    return Ok::<_, HostedError>(LocalPostgres { store, _lock: None });
                }
                let mut lock = lifetime_lock(self).await?;
                if exists(&self.root().join("state.json"))? {
                    return Err(HostedError::Config(
                        "run migrate-state offline before using PostgreSQL state",
                    ));
                }
                let target = target_identity(self.config())?;
                let sqlite_present = exists(&self.root().join(super::sqlite_local::MARKER))?
                    || exists(&self.root().join("state.sqlite3"))?
                    || exists(&self.root().join("state.sqlite3-wal"))?
                    || exists(&self.root().join("state.sqlite3-shm"))?;
                let mut marker = match read_marker(self)? {
                    Some(marker) => marker,
                    None => {
                        if sqlite_present
                            || lock.metadata().map_err(|_| HostedError::Unavailable)?.len() != 0
                            || exists(&self.root().join(ARCHIVE))?
                            || std::fs::read_dir(self.root().join("staging"))
                                .map_err(|_| HostedError::Unavailable)?
                                .next()
                                .is_some()
                        {
                            return Err(HostedError::Config(
                                "existing local state requires an explicit offline migration",
                            ));
                        }
                        let marker = Marker {
                            schema_version: 1,
                            binding: Uuid::new_v4().to_string(),
                            target: target.clone(),
                            phase: Phase::Fresh,
                            source_sha256: None,
                            fingerprint: None,
                            source_kind: SourceKind::Json,
                        };
                        write_marker(self, &marker)?;
                        marker
                    }
                };
                if marker.target != target {
                    return Err(HostedError::Config(
                        "PostgreSQL target differs from the local state binding",
                    ));
                }
                if sqlite_present && marker.source_kind != SourceKind::Sqlite {
                    return Err(HostedError::Config(
                        "SQLite state requires an explicit offline PostgreSQL migration",
                    ));
                }
                if marker.source_kind == SourceKind::Sqlite
                    && super::sqlite_local::active_binding(self)? != marker.binding
                {
                    return Err(HostedError::Unavailable);
                }
                if marker.phase == Phase::Migrating {
                    return Err(HostedError::Config(
                        "finish the interrupted offline migrate-state command before serving",
                    ));
                }
                fence_legacy(&mut lock)?;
                let allow_create = marker.phase == Phase::Fresh;
                let store = postgres::PgStore::connect(
                    self.config(),
                    &marker.binding,
                    allow_create,
                    self.inner.emit_events,
                )
                .await?;
                if let Some(hash) = &marker.source_sha256 {
                    if store.migration_hash().await?.as_ref() != Some(hash) {
                        return Err(HostedError::Unavailable);
                    }
                }
                if allow_create {
                    marker.phase = Phase::Active;
                    write_marker(self, &marker)?;
                }
                Ok::<_, HostedError>(LocalPostgres {
                    store,
                    _lock: Some(lock),
                })
            })
            .await?;
        Ok(&local.store)
    }
}

fn require_disposable_root(state: &SharedState) -> Result<()> {
    for name in [
        MARKER,
        ARCHIVE,
        "state.json",
        super::sqlite_local::MARKER,
        "state.sqlite3",
        "state.sqlite3-wal",
        "state.sqlite3-shm",
    ] {
        if exists(&state.root().join(name))? {
            return Err(HostedError::Config(
                "replicated workspaces require a disposable runtime root, not existing local state",
            ));
        }
    }
    let lock = open_regular(&state.root().join("state.lock"), false, false)?;
    if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() != 0
        || std::fs::read_dir(state.root().join("staging"))
            .map_err(|_| HostedError::Unavailable)?
            .next()
            .transpose()
            .map_err(|_| HostedError::Unavailable)?
            .is_some()
    {
        return Err(HostedError::Config(
            "replicated workspaces cannot adopt local transfer stages",
        ));
    }
    Ok(())
}

/// Import one stopped filesystem deployment into an empty PostgreSQL database.
/// This never starts providers, an HTTP listener, or authentication discovery.
pub async fn migrate_to_postgres(config: &HostedConfig) -> Result<()> {
    config.validate()?;
    if config.replication.is_some() {
        return Err(HostedError::Config(
            "migrate-state cannot convert local transfers into replicated workspaces",
        ));
    }
    if !config.state.is_postgres() {
        return Err(HostedError::Config(
            "migrate-state requires state.mode postgres",
        ));
    }
    let state = SharedState::open_with_events(&config.state, config.events.enabled())?
        .ok_or(HostedError::Internal)?;
    let mut lock = lifetime_lock(&state).await?;
    let target = target_identity(&config.state)?;
    let (fingerprint, _) = crate::storage::state_fingerprints(config, true)?;
    if exists(&state.root().join(super::sqlite_local::MARKER))?
        || read_marker(&state)?.is_some_and(|marker| marker.source_kind == SourceKind::Sqlite)
    {
        return migrate_sqlite_to_postgres(&state, config, &mut lock, target, fingerprint).await;
    }
    if exists(&state.root().join("state.sqlite3"))?
        || exists(&state.root().join("state.sqlite3-wal"))?
        || exists(&state.root().join("state.sqlite3-shm"))?
    {
        return Err(HostedError::Config(
            "SQLite source has no durable local binding",
        ));
    }
    let mut stages = None;
    let mut marker = match read_marker(&state)? {
        Some(marker) => {
            if marker.target != target
                || marker.source_kind != SourceKind::Json
                || !crate::storage::accepted_state_fingerprint(
                    config,
                    true,
                    marker.fingerprint.as_deref().unwrap_or(""),
                )?
                || marker.source_sha256.is_none()
                || marker.phase == Phase::Fresh
            {
                return Err(HostedError::Config(
                    "migration target or policy differs from the recorded migration",
                ));
            }
            marker
        }
        None => {
            if exists(&state.root().join(ARCHIVE))? {
                return Err(HostedError::Config(
                    "an unbound migration archive already exists",
                ));
            }
            let (document, source_sha256) = read_document(&state.root().join("state.json"))?;
            validate_source(&document, config)?;
            // Refuse a live detached worker before recording an immutable
            // source hash. It can still finish and update the old manifest.
            stages = Some(lock_stages(&state, &document)?);
            let marker = Marker {
                schema_version: 1,
                binding: Uuid::new_v4().to_string(),
                target,
                phase: Phase::Migrating,
                source_sha256: Some(source_sha256),
                fingerprint: Some(fingerprint.clone()),
                source_kind: SourceKind::Json,
            };
            // Both files remain durable if interrupted before retirement.
            write_marker(&state, &marker)?;
            marker
        }
    };
    let manifest = state.root().join("state.json");
    let archive = state.root().join(ARCHIVE);
    let source = if exists(&manifest)? {
        if marker.phase == Phase::Active || exists(&archive)? {
            return Err(HostedError::Config(
                "migration has conflicting source manifests",
            ));
        }
        &manifest
    } else {
        &archive
    };
    let (mut document, hash) = read_document(source)?;
    if marker.source_sha256.as_ref() != Some(&hash) {
        return Err(HostedError::Config(
            "migration source changed after it was recorded",
        ));
    }
    validate_source(&document, config)?;
    // Keep every inode lock through import so a still-running old transfer is
    // detected even though it no longer holds the global metadata lock.
    if stages.is_none() && marker.phase != Phase::Active {
        stages = Some(lock_stages(&state, &document)?);
    }
    let _stages = stages;
    fence_legacy(&mut lock)?;
    if source == &manifest {
        std::fs::rename(&manifest, &archive).map_err(|_| HostedError::Unavailable)?;
        state
            .inner
            .directory
            .sync_all()
            .map_err(|_| HostedError::Unavailable)?;
    }
    let store = postgres::PgStore::connect(
        &config.state,
        &marker.binding,
        marker.phase != Phase::Active,
        config.events.enabled(),
    )
    .await?;
    if marker.phase == Phase::Active {
        if store.migration_hash().await?.as_ref() != Some(&hash) {
            return Err(HostedError::Unavailable);
        }
        return Ok(());
    }
    document.fingerprint = marker.fingerprint.clone().ok_or(HostedError::Unavailable)?;
    store.import(&document, &hash).await?;
    if store.migration_hash().await?.as_ref() != Some(&hash) {
        return Err(HostedError::Unavailable);
    }
    marker.phase = Phase::Active;
    write_marker(&state, &marker)?;
    Ok(())
}

async fn migrate_sqlite_to_postgres(
    state: &SharedState,
    config: &HostedConfig,
    lock: &mut File,
    target: String,
    fingerprint: String,
) -> Result<()> {
    use super::migration::{export_sqlite, lock_export_stages, SnapshotReader, SQLITE_EXPORT};
    if exists(&state.root().join("state.json"))? || exists(&state.root().join(ARCHIVE))? {
        return Err(HostedError::Config(
            "SQLite migration has conflicting legacy source files",
        ));
    }
    let binding = super::sqlite_local::active_binding(state)?;
    let mut stages = None;
    let mut prepared_target = None;
    let mut marker = match read_marker(state)? {
        Some(marker) => {
            if marker.source_kind != SourceKind::Sqlite
                || marker.binding != binding
                || marker.target != target
                || !crate::storage::accepted_state_fingerprint(
                    config,
                    true,
                    marker.fingerprint.as_deref().unwrap_or(""),
                )?
                || marker.source_sha256.is_none()
                || marker.phase == Phase::Fresh
            {
                return Err(HostedError::Config(
                    "SQLite migration source, target or policy differs from its marker",
                ));
            }
            marker
        }
        None => {
            let store = super::sqlite_local::source_store(state, config).await?;
            let export = export_sqlite(state, &store, &binding, &fingerprint, config).await;
            store.close().await;
            let prepared = export?;
            // Verify an available, empty target before fencing an otherwise
            // usable source. A failed connection leaves SQLite authoritative.
            let target_store =
                postgres::PgStore::connect(&config.state, &binding, true, config.events.enabled())
                    .await?;
            target_store.ensure_empty_import_target().await?;
            let marker = Marker {
                schema_version: 1,
                binding,
                target,
                phase: Phase::Migrating,
                source_sha256: Some(prepared.hash),
                fingerprint: Some(fingerprint.clone()),
                source_kind: SourceKind::Sqlite,
            };
            // Every SQLite startup refuses this marker, including after a
            // crash before or after the target transaction commits.
            write_marker(state, &marker)?;
            stages = Some(prepared._stages);
            prepared_target = Some(target_store);
            marker
        }
    };
    // An interrupted export is immutable and still contains its recorded
    // historical policy hash. Authenticate it above, then resume exactly it.
    let fingerprint = marker.fingerprint.clone().ok_or(HostedError::Unavailable)?;
    let hash = marker
        .source_sha256
        .as_deref()
        .ok_or(HostedError::Unavailable)?;
    if marker.phase != Phase::Active && stages.is_none() {
        stages = Some(lock_export_stages(
            state,
            hash,
            &marker.binding,
            &fingerprint,
        )?);
    }
    let _stages = stages;
    fence_legacy(lock)?;
    let store = match prepared_target {
        Some(store) => store,
        None => {
            postgres::PgStore::connect(
                &config.state,
                &marker.binding,
                marker.phase != Phase::Active,
                config.events.enabled(),
            )
            .await?
        }
    };
    let source = SnapshotReader::open(
        &state.root().join(SQLITE_EXPORT),
        hash,
        &marker.binding,
        &fingerprint,
    )?;
    if marker.phase == Phase::Active {
        source.verify()?;
        if store.migration_hash().await?.as_deref() != Some(hash) {
            return Err(HostedError::Unavailable);
        }
        return Ok(());
    }
    store.import_snapshot(source, hash).await?;
    if store.migration_hash().await?.as_deref() != Some(hash) {
        return Err(HostedError::Unavailable);
    }
    marker.phase = Phase::Active;
    write_marker(state, &marker)
}

pub(super) fn validate_source(document: &StateDocument, config: &HostedConfig) -> Result<()> {
    document.validate()?;
    let (current, legacy) = crate::storage::state_fingerprints(config, false)?;
    if !document.initialized || (document.fingerprint != current && document.fingerprint != legacy)
    {
        return Err(HostedError::Config(
            "filesystem state policy differs from the migration configuration",
        ));
    }
    crate::shared_transfers::validate_import_pairs(document, config)?;
    // Validate representation before binding the source or retiring it.
    // Optional admission caps apply to new reservations, not existing data.
    for record in document.grants.values() {
        record.validate_record()?;
    }
    for record in document.reservations.values() {
        record.validate_record()?;
    }
    for record in document.objects.values() {
        record.validate_record()?;
    }
    for record in document.receipts.values() {
        record.validate_record()?;
    }
    for record in document.cursors.values() {
        record.validate_record()?;
    }
    for record in document.events.values() {
        record.validate_record()?;
    }
    Ok(())
}

pub(super) fn lock_stages(state: &SharedState, document: &StateDocument) -> Result<Vec<File>> {
    lock_stages_with_limit(state, document, Some(MAX_TRANSIENT * 2))
}

/// SQL migration preserves all admitted stages. Its bounded metadata pages do
/// not impose the legacy JSON document's cumulative transfer count ceiling.
pub(super) fn lock_indexed_stages(
    state: &SharedState,
    document: &StateDocument,
) -> Result<Vec<File>> {
    lock_stages_with_limit(state, document, None)
}

fn lock_stages_with_limit(
    state: &SharedState,
    document: &StateDocument,
    max_stages: Option<usize>,
) -> Result<Vec<File>> {
    let mut locked = Vec::new();
    let mut found = std::collections::BTreeSet::new();
    for entry in
        std::fs::read_dir(state.root().join("staging")).map_err(|_| HostedError::Unavailable)?
    {
        let entry = entry.map_err(|_| HostedError::Unavailable)?;
        if max_stages.is_some_and(|limit| locked.len() >= limit) {
            return Err(HostedError::Limit);
        }
        let id = entry
            .file_name()
            .into_string()
            .map_err(|_| HostedError::Unavailable)?;
        validate_id(&id)?;
        let file = state.open_stage(&id)?;
        file.try_lock()
            .map_err(|_| HostedError::Config("stop all transfers before migrating local state"))?;
        if let Some(reservation) = document.reservations.get(&id) {
            if reservation.phase == ReservationPhase::Publishing
                && file.metadata().map_err(|_| HostedError::Unavailable)?.len()
                    != reservation.size_bytes
            {
                return Err(HostedError::Config(
                    "a publishing stage is incomplete, recover it before migration",
                ));
            }
        }
        found.insert(id);
        locked.push(file);
    }
    if document.reservations.iter().any(|(id, reservation)| {
        reservation.phase == ReservationPhase::Publishing && !found.contains(id)
    }) {
        return Err(HostedError::Config(
            "a publishing stage is missing, recover it before migration",
        ));
    }
    Ok(locked)
}

pub(super) async fn lifetime_lock(state: &SharedState) -> Result<File> {
    let lock = open_regular(&state.root().join("state.lock"), false, false)?;
    require_private_file(&lock)?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(_) => {
                return Err(HostedError::Config(
                    "local state is already owned by a running service",
                ))
            }
        }
    }
}

pub(super) fn fence_legacy(lock: &mut File) -> Result<()> {
    if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() == 0 {
        lock.write_all(b"infimount-durable-state-v1\n")
            .and_then(|()| lock.sync_all())
            .map_err(|_| HostedError::Unavailable)?;
    }
    Ok(())
}

pub(super) fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(HostedError::Unavailable),
    }
}

pub(super) fn read_document(path: &Path) -> Result<(StateDocument, String)> {
    let bytes = read_private(path, MAX_STATE_BYTES)?;
    let document: StateDocument =
        serde_json::from_slice(&bytes).map_err(|_| HostedError::Unavailable)?;
    document.validate()?;
    Ok((document, format!("{:x}", Sha256::digest(bytes))))
}

pub(super) fn read_private(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = open_regular(path, false, false)?;
    require_private_file(&file)?;
    if file.metadata().map_err(|_| HostedError::Unavailable)?.len() > limit as u64 {
        return Err(HostedError::Unavailable);
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| HostedError::Unavailable)?;
    if bytes.len() > limit {
        return Err(HostedError::Unavailable);
    }
    Ok(bytes)
}

fn read_marker(state: &SharedState) -> Result<Option<Marker>> {
    let bytes = match read_private(&state.root().join(MARKER), MAX_MARKER_BYTES) {
        Ok(bytes) => bytes,
        Err(HostedError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    let marker: Marker = serde_json::from_slice(&bytes).map_err(|_| HostedError::Unavailable)?;
    marker.validate()?;
    Ok(Some(marker))
}

fn write_marker(state: &SharedState, marker: &Marker) -> Result<()> {
    marker.validate()?;
    let bytes = serde_json::to_vec(marker).map_err(|_| HostedError::Internal)?;
    let temporary = state
        .root()
        .join(format!("postgres-marker-{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = open_regular(&temporary, true, true)?;
        require_private_file(&file)?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| HostedError::Unavailable)?;
        std::fs::rename(&temporary, state.root().join(MARKER))
            .map_err(|_| HostedError::Unavailable)?;
        state
            .inner
            .directory
            .sync_all()
            .map_err(|_| HostedError::Unavailable)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

// Persist no credentials. This prevents changing targets after an ambiguous
// migration commit, while allowing the database password or TLS CA to rotate.
fn target_identity(config: &StateConfig) -> Result<String> {
    let StateConfig::Postgres {
        connection,
        ca_cert,
        ..
    } = config
    else {
        return Err(HostedError::Internal);
    };
    let connection = connection.resolve()?;
    // Validate transport authority before persisting a new local binding or
    // retiring a legacy manifest. This performs no network I/O.
    postgres::connection_options(&connection, ca_cert.as_deref())?;
    let url = reqwest::Url::parse(&connection)
        .map_err(|_| HostedError::Config("invalid PostgreSQL connection URL"))?;
    let host = url
        .host_str()
        .ok_or(HostedError::Config("PostgreSQL host is required"))?;
    let mut digest = Sha256::new();
    digest.update(b"infimount-postgres-target-v1\0");
    for part in [
        host,
        &url.port().unwrap_or(5432).to_string(),
        url.username(),
        url.path(),
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}
