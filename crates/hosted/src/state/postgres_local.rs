//! One-process ownership of local stage files and offline JSON migration.
//!
//! Retiring state.json before the database import is committed prevents older
//! filesystem-backed binaries from restarting against stale quota accounting.
use super::*;
use crate::config::HostedConfig;

const MARKER: &str = "postgres-state.json";
const ARCHIVE: &str = "state.pre-postgres.json";
const MAX_MARKER_BYTES: usize = 4096;

pub(super) struct LocalPostgres {
    store: postgres::PgStore,
    // Kept until the last SharedState clone goes away, including workers.
    _lock: File,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Fresh,
    Migrating,
    Active,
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
                let mut lock = lifetime_lock(self).await?;
                if exists(&self.root().join("state.json"))? {
                    return Err(HostedError::Config(
                        "run migrate-state offline before using PostgreSQL state",
                    ));
                }
                let target = target_identity(self.config())?;
                let mut marker = match read_marker(self)? {
                    Some(marker) => marker,
                    None => {
                        if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() != 0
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
                Ok::<_, HostedError>(LocalPostgres { store, _lock: lock })
            })
            .await?;
        Ok(&local.store)
    }
}

/// Import one stopped filesystem deployment into an empty PostgreSQL database.
/// This never starts providers, an HTTP listener, or authentication discovery.
pub async fn migrate_to_postgres(config: &HostedConfig) -> Result<()> {
    config.validate()?;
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
    let mut stages = None;
    let mut marker = match read_marker(&state)? {
        Some(marker) => {
            if marker.target != target
                || marker.fingerprint.as_ref() != Some(&fingerprint)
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
    document.fingerprint = fingerprint;
    store.import(&document, &hash).await?;
    if store.migration_hash().await?.as_ref() != Some(&hash) {
        return Err(HostedError::Unavailable);
    }
    marker.phase = Phase::Active;
    write_marker(&state, &marker)?;
    Ok(())
}

fn validate_source(document: &StateDocument, config: &HostedConfig) -> Result<()> {
    document.validate()?;
    let (current, legacy) = crate::storage::state_fingerprints(config, false)?;
    if !document.initialized || (document.fingerprint != current && document.fingerprint != legacy)
    {
        return Err(HostedError::Config(
            "filesystem state policy differs from the migration configuration",
        ));
    }
    crate::shared_transfers::validate_import_pairs(document, config)
}

fn lock_stages(state: &SharedState, document: &StateDocument) -> Result<Vec<File>> {
    let mut locked = Vec::new();
    let mut found = std::collections::BTreeSet::new();
    for entry in
        std::fs::read_dir(state.root().join("staging")).map_err(|_| HostedError::Unavailable)?
    {
        let entry = entry.map_err(|_| HostedError::Unavailable)?;
        if locked.len() >= MAX_TRANSIENT * 2 {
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

async fn lifetime_lock(state: &SharedState) -> Result<File> {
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

fn fence_legacy(lock: &mut File) -> Result<()> {
    if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() == 0 {
        lock.write_all(b"infimount-postgres-state-v1\n")
            .and_then(|()| lock.sync_all())
            .map_err(|_| HostedError::Unavailable)?;
    }
    Ok(())
}

fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(HostedError::Unavailable),
    }
}

fn read_document(path: &Path) -> Result<(StateDocument, String)> {
    let bytes = read_private(path, MAX_STATE_BYTES)?;
    let document: StateDocument =
        serde_json::from_slice(&bytes).map_err(|_| HostedError::Unavailable)?;
    document.validate()?;
    Ok((document, format!("{:x}", Sha256::digest(bytes))))
}

fn read_private(path: &Path, limit: usize) -> Result<Vec<u8>> {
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
