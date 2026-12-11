//! Private local SQLite ownership and offline legacy-manifest import.
use super::migration::{read_marker_file, write_marker_file};
use super::postgres_local::{
    exists, fence_legacy, lifetime_lock, lock_stages, read_document, validate_source,
};
use super::*;
use crate::config::HostedConfig;

pub(super) const MARKER: &str = "sqlite-state.json";
const ARCHIVE: &str = "state.pre-sqlite.json";

pub(super) struct LocalSqlite {
    store: sqlite::SqliteStore,
    // Retained by SharedState through detached filesystem workers.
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
    phase: Phase,
    source_sha256: Option<String>,
    fingerprint: Option<String>,
}

impl Marker {
    fn validate(&self) -> Result<()> {
        validate_id(&self.binding)?;
        if self.schema_version != 1
            || self
                .source_sha256
                .as_deref()
                .is_some_and(|s| !valid_hash(s))
            || self.fingerprint.as_deref().is_some_and(|s| !valid_hash(s))
            || self.source_sha256.is_some() != self.fingerprint.is_some()
            || (self.phase == Phase::Migrating && self.source_sha256.is_none())
            || (self.phase == Phase::Fresh && self.source_sha256.is_some())
        {
            return Err(HostedError::Unavailable);
        }
        Ok(())
    }
}

fn read_marker(state: &SharedState) -> Result<Option<Marker>> {
    let marker: Option<Marker> = read_marker_file(state, MARKER)?;
    if let Some(marker) = &marker {
        marker.validate()?;
    }
    Ok(marker)
}

fn write_marker(state: &SharedState, marker: &Marker) -> Result<()> {
    marker.validate()?;
    write_marker_file(state, MARKER, marker)
}

fn reject_postgres(state: &SharedState) -> Result<()> {
    if exists(&state.root().join("postgres-state.json"))?
        || exists(&state.root().join("state.pre-postgres.json"))?
    {
        return Err(HostedError::Config(
            "local state is bound to a PostgreSQL deployment or migration",
        ));
    }
    Ok(())
}

fn database_files_present(state: &SharedState) -> Result<bool> {
    for name in ["state.sqlite3", "state.sqlite3-wal", "state.sqlite3-shm"] {
        if exists(&state.root().join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl SharedState {
    pub(super) async fn sqlite_store(&self) -> Result<&sqlite::SqliteStore> {
        let local = self
            .inner
            .sqlite
            .get_or_try_init(|| async {
                let mut lock = lifetime_lock(self).await?;
                reject_postgres(self)?;
                if exists(&self.root().join("state.json"))? {
                    return Err(HostedError::Config(
                        "run migrate-state offline before using SQLite state",
                    ));
                }
                let mut marker = match read_marker(self)? {
                    Some(marker) => marker,
                    None => {
                        if lock.metadata().map_err(|_| HostedError::Unavailable)?.len() != 0
                            || exists(&self.root().join(ARCHIVE))?
                            || database_files_present(self)?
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
                            phase: Phase::Fresh,
                            source_sha256: None,
                            fingerprint: None,
                        };
                        write_marker(self, &marker)?;
                        marker
                    }
                };
                if marker.phase == Phase::Migrating {
                    return Err(HostedError::Config(
                        "finish the interrupted offline migrate-state command before serving",
                    ));
                }
                fence_legacy(&mut lock)?;
                let allow_create = marker.phase == Phase::Fresh;
                let store = sqlite::SqliteStore::connect(
                    self.config(),
                    &marker.binding,
                    allow_create,
                    self.inner.emit_events,
                )
                .await?;
                if let Some(hash) = &marker.source_sha256 {
                    if store.migration_hash().await?.as_ref() != Some(hash) {
                        store.close().await;
                        return Err(HostedError::Unavailable);
                    }
                }
                if allow_create {
                    marker.phase = Phase::Active;
                    if let Err(error) = write_marker(self, &marker) {
                        store.close().await;
                        return Err(error);
                    }
                }
                Ok::<_, HostedError>(LocalSqlite { store, _lock: lock })
            })
            .await?;
        Ok(&local.store)
    }
}

pub(super) fn active_binding(state: &SharedState) -> Result<String> {
    let marker = read_marker(state)?.ok_or(HostedError::Config(
        "SQLite source has no durable local binding",
    ))?;
    if marker.phase != Phase::Active {
        return Err(HostedError::Config(
            "finish SQLite initialization or migration before changing engines",
        ));
    }
    Ok(marker.binding)
}

/// Open an already stopped SQLite source while the caller owns state.lock.
/// PostgreSQL's target configuration supplies the unchanged policy/capacities.
pub(super) async fn source_store(
    state: &SharedState,
    config: &HostedConfig,
) -> Result<sqlite::SqliteStore> {
    let marker = read_marker(state)?.ok_or(HostedError::Unavailable)?;
    if marker.phase != Phase::Active {
        return Err(HostedError::Config("SQLite source is not active"));
    }
    let source_config = StateConfig::Sqlite {
        root: state.root().to_owned(),
        quotas: config.state.quotas().to_vec(),
        retention: config.state.retention().to_vec(),
        capacities: config
            .state
            .capacities()
            .ok_or(HostedError::Internal)?
            .clone(),
    };
    let store = sqlite::SqliteStore::connect(
        &source_config,
        &marker.binding,
        false,
        config.events.enabled(),
    )
    .await?;
    if let Some(hash) = marker.source_sha256 {
        if store.migration_hash().await?.as_ref() != Some(&hash) {
            store.close().await;
            return Err(HostedError::Unavailable);
        }
    }
    Ok(store)
}

/// Import a stopped legacy JSON deployment. The old manifest is retired before
/// commit, preserving the fail-closed behavior of the PostgreSQL importer.
pub async fn migrate_to_sqlite(config: &HostedConfig) -> Result<()> {
    config.validate()?;
    if !config.state.is_sqlite() {
        return Err(HostedError::Config(
            "migrate-state requires state.mode sqlite",
        ));
    }
    let state = SharedState::open_with_events(&config.state, config.events.enabled())?
        .ok_or(HostedError::Internal)?;
    let mut lock = lifetime_lock(&state).await?;
    reject_postgres(&state)?;
    let (fingerprint, _) = crate::storage::state_fingerprints(config, true)?;
    let mut stages = None;
    let mut marker = match read_marker(&state)? {
        Some(marker) => {
            if marker.fingerprint.as_ref() != Some(&fingerprint)
                || marker.source_sha256.is_none()
                || marker.phase == Phase::Fresh
            {
                return Err(HostedError::Config(
                    "SQLite policy differs from the recorded migration",
                ));
            }
            marker
        }
        None => {
            if exists(&state.root().join(ARCHIVE))?
                || exists(&state.root().join("state.sqlite3"))?
                || exists(&state.root().join("state.sqlite3-wal"))?
                || exists(&state.root().join("state.sqlite3-shm"))?
            {
                return Err(HostedError::Config(
                    "an unbound SQLite source already exists",
                ));
            }
            let (document, hash) = read_document(&state.root().join("state.json"))?;
            validate_source(&document, config)?;
            stages = Some(lock_stages(&state, &document)?);
            let marker = Marker {
                schema_version: 1,
                binding: Uuid::new_v4().to_string(),
                phase: Phase::Migrating,
                source_sha256: Some(hash),
                fingerprint: Some(fingerprint.clone()),
            };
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
    let store = sqlite::SqliteStore::connect(
        &config.state,
        &marker.binding,
        marker.phase != Phase::Active,
        config.events.enabled(),
    )
    .await?;
    let result = async {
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
        write_marker(&state, &marker)
    }
    .await;
    store.close().await;
    result
}
