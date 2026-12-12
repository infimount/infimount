//! Bounded, private transfer format for offline metadata-engine migration.
//!
//! This file is an immutable migration source, not a runtime state backend. A
//! complete digest is bound to the local migration marker before importing.
use std::io::{BufRead, BufReader, BufWriter};

use super::postgres_local::{lock_stages, read_private};
use super::record_validation::Record;
use super::sqlite::{SnapshotKind, SqliteStore, SqliteTransaction};
use super::*;
use crate::config::HostedConfig;

pub(super) const SQLITE_EXPORT: &str = "state.sqlite-export.jsonl";
const MAX_LINE_BYTES: usize = 132 * 1024;
const BATCH: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotHeader {
    pub schema_version: u32,
    pub binding: String,
    pub fingerprint: String,
    pub initialized: bool,
    pub cursor_key: CursorKey,
}

impl SnapshotHeader {
    fn validate(&self, binding: &str, fingerprint: &str) -> Result<()> {
        validate_id(&self.binding)?;
        if !matches!(self.schema_version, 1 | 2)
            || self.binding != binding
            || self.fingerprint != fingerprint
            || !valid_hash(&self.fingerprint)
            || !self.initialized
        {
            return Err(HostedError::Config(
                "SQLite export binding or policy does not match the migration",
            ));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum SnapshotRecord {
    Header {
        header: SnapshotHeader,
    },
    Grant {
        id: String,
        payload: GrantRecord,
    },
    Reservation {
        id: String,
        payload: ReservationRecord,
    },
    Object {
        id: String,
        payload: CommittedObject,
    },
    Receipt {
        id: String,
        payload: PublicationReceipt,
    },
    Cursor {
        id: String,
        payload: CursorRecord,
    },
    Event {
        id: String,
        payload: OutboxEvent,
    },
    WorkspaceHead {
        id: String,
        payload: WorkspaceHead,
    },
}

impl SnapshotRecord {
    fn ordered_key(&self) -> Result<(usize, &str)> {
        let (kind, id) = match self {
            Self::Header { .. } => return Err(HostedError::Unavailable),
            Self::Grant { id, payload } => {
                payload.validate_record()?;
                (0, id)
            }
            Self::Reservation { id, payload } => {
                payload.validate_record()?;
                (1, id)
            }
            Self::Object { id, payload } => {
                payload.validate_record()?;
                if id != &object_key(&payload.storage_id, &payload.path) {
                    return Err(HostedError::Unavailable);
                }
                (2, id)
            }
            Self::Receipt { id, payload } => {
                payload.validate_record()?;
                (3, id)
            }
            Self::Cursor { id, payload } => {
                payload.validate_record()?;
                (4, id)
            }
            Self::Event { id, payload } => {
                payload.validate_record()?;
                if id != &payload.payload.event_id {
                    return Err(HostedError::Unavailable);
                }
                (5, id)
            }
            Self::WorkspaceHead { id, payload } => {
                payload.validate_record()?;
                if id != &super::workspace::head_key(&payload.scope_key, &payload.path) {
                    return Err(HostedError::Unavailable);
                }
                (6, id)
            }
        };
        if kind == 2 || kind == 6 {
            if !valid_hash(id) {
                return Err(HostedError::Unavailable);
            }
        } else {
            validate_id(id)?;
        }
        Ok((kind, id))
    }
}

pub(super) struct SnapshotReader {
    reader: BufReader<File>,
    digest: Sha256,
    expected_hash: String,
    last: Option<(usize, String)>,
    finished: bool,
    pub header: SnapshotHeader,
}

impl SnapshotReader {
    pub(super) fn open(
        path: &Path,
        expected_hash: &str,
        binding: &str,
        fingerprint: &str,
    ) -> Result<Self> {
        if !valid_hash(expected_hash) {
            return Err(HostedError::Unavailable);
        }
        let file = open_regular(path, false, false)?;
        require_private_file(&file)?;
        let mut reader = BufReader::new(file);
        let first = read_line(&mut reader)?.ok_or(HostedError::Unavailable)?;
        let SnapshotRecord::Header { header } =
            serde_json::from_slice(&first).map_err(|_| HostedError::Unavailable)?
        else {
            return Err(HostedError::Unavailable);
        };
        header.validate(binding, fingerprint)?;
        let mut digest = Sha256::new();
        digest.update(&first);
        Ok(Self {
            reader,
            digest,
            expected_hash: expected_hash.into(),
            last: None,
            finished: false,
            header,
        })
    }

    pub(super) fn next(&mut self) -> Result<Option<SnapshotRecord>> {
        if self.finished {
            return Ok(None);
        }
        let Some(line) = read_line(&mut self.reader)? else {
            if format!("{:x}", self.digest.clone().finalize()) != self.expected_hash {
                return Err(HostedError::Config(
                    "SQLite migration export differs from the recorded source hash",
                ));
            }
            self.finished = true;
            return Ok(None);
        };
        self.digest.update(&line);
        let record: SnapshotRecord =
            serde_json::from_slice(&line).map_err(|_| HostedError::Unavailable)?;
        if self.header.schema_version == 1
            && matches!(&record, SnapshotRecord::WorkspaceHead { .. })
        {
            return Err(HostedError::Unavailable);
        }
        let (kind, id) = record.ordered_key()?;
        if self
            .last
            .as_ref()
            .is_some_and(|(prior, key)| kind < *prior || (kind == *prior && id <= key.as_str()))
        {
            return Err(HostedError::Unavailable);
        }
        self.last = Some((kind, id.into()));
        Ok(Some(record))
    }

    pub(super) fn verify(mut self) -> Result<()> {
        while self.next()?.is_some() {}
        Ok(())
    }
}

fn read_line(reader: &mut BufReader<File>) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let count = reader
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|_| HostedError::Unavailable)?;
    if count == 0 {
        return Ok(None);
    }
    if count > MAX_LINE_BYTES || !line.ends_with(b"\n") {
        return Err(HostedError::Unavailable);
    }
    Ok(Some(line))
}

fn write_line(
    writer: &mut BufWriter<File>,
    digest: &mut Sha256,
    record: &SnapshotRecord,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(record).map_err(|_| HostedError::Internal)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_LINE_BYTES {
        return Err(HostedError::Limit);
    }
    writer
        .write_all(&bytes)
        .map_err(|_| HostedError::Unavailable)?;
    digest.update(&bytes);
    Ok(())
}

pub(super) struct PreparedSnapshot {
    pub hash: String,
    // Stage locks remain held through target commit and local activation.
    pub _stages: Vec<File>,
}

pub(super) async fn export_sqlite(
    state: &SharedState,
    store: &SqliteStore,
    binding: &str,
    fingerprint: &str,
    config: &HostedConfig,
) -> Result<PreparedSnapshot> {
    let mut transaction = store.transaction(false).await?;
    let metadata = transaction.metadata().await?;
    if !crate::storage::accepted_state_fingerprint(config, true, &metadata.fingerprint)? {
        return Err(HostedError::Config(
            "SQLite state policy differs from the migration configuration",
        ));
    }
    let header = SnapshotHeader {
        schema_version: 2,
        binding: binding.into(),
        fingerprint: fingerprint.into(),
        initialized: metadata.initialized,
        cursor_key: metadata.cursor_key,
    };
    header.validate(binding, fingerprint)?;

    // Reservations are independently bounded at 4,096. Do this before creating
    // an immutable export so an unfinished worker cannot strand the source.
    let mut stages_document = StateDocument::default();
    let mut after = None;
    loop {
        let batch = transaction
            .snapshot_batch(SnapshotKind::Reservations, after.as_deref(), BATCH)
            .await?;
        if batch.is_empty() {
            break;
        }
        for (id, payload) in batch {
            let reservation: ReservationRecord =
                serde_json::from_value(payload).map_err(|_| HostedError::Unavailable)?;
            reservation.validate_record()?;
            after = Some(id.clone());
            stages_document.reservations.insert(id, reservation);
            if stages_document.reservations.len() > MAX_TRANSIENT {
                return Err(HostedError::Limit);
            }
        }
    }
    let stages = lock_stages(state, &stages_document)?;
    let temporary = state
        .root()
        .join(format!("sqlite-export-{}.tmp", Uuid::new_v4()));
    let result = async {
        let file = open_regular(&temporary, true, true)?;
        require_private_file(&file)?;
        let mut writer = BufWriter::new(file);
        let mut digest = Sha256::new();
        write_line(&mut writer, &mut digest, &SnapshotRecord::Header { header })?;
        for kind in [
            SnapshotKind::Grants,
            SnapshotKind::Reservations,
            SnapshotKind::Objects,
            SnapshotKind::Receipts,
            SnapshotKind::Cursors,
            SnapshotKind::Events,
            SnapshotKind::WorkspaceHeads,
        ] {
            let mut after = None;
            loop {
                let batch = transaction
                    .snapshot_batch(kind, after.as_deref(), BATCH)
                    .await?;
                if batch.is_empty() {
                    break;
                }
                for (id, payload) in batch {
                    after = Some(id.clone());
                    let record = export_record(&mut transaction, kind, id, payload, config).await?;
                    record.ordered_key()?;
                    write_line(&mut writer, &mut digest, &record)?;
                }
            }
        }
        transaction.commit().await?;
        writer.flush().map_err(|_| HostedError::Unavailable)?;
        writer
            .get_ref()
            .sync_all()
            .map_err(|_| HostedError::Unavailable)?;
        drop(writer);
        std::fs::rename(&temporary, state.root().join(SQLITE_EXPORT))
            .map_err(|_| HostedError::Unavailable)?;
        state
            .inner
            .directory
            .sync_all()
            .map_err(|_| HostedError::Unavailable)?;
        Ok::<_, HostedError>(format!("{:x}", digest.finalize()))
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(PreparedSnapshot {
        hash: result?,
        _stages: stages,
    })
}

async fn export_record(
    transaction: &mut SqliteTransaction,
    kind: SnapshotKind,
    id: String,
    value: Value,
    config: &HostedConfig,
) -> Result<SnapshotRecord> {
    Ok(match kind {
        SnapshotKind::Grants => {
            let grant: GrantRecord =
                serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?;
            let reservation = transaction.reservation(&id).await?;
            let receipt = transaction.receipt(&id).await?;
            crate::shared_transfers::validate_transfer_pair(
                config,
                &id,
                &grant,
                reservation.as_ref(),
                receipt.as_ref(),
            )?;
            SnapshotRecord::Grant { id, payload: grant }
        }
        SnapshotKind::Reservations => {
            if transaction
                .grant(&id)
                .await?
                .is_none_or(|grant| grant.kind == "completed")
            {
                return Err(HostedError::Unavailable);
            }
            SnapshotRecord::Reservation {
                id,
                payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
            }
        }
        SnapshotKind::Objects => SnapshotRecord::Object {
            id,
            payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
        },
        SnapshotKind::Receipts => {
            if transaction
                .grant(&id)
                .await?
                .is_none_or(|grant| grant.kind != "completed")
            {
                return Err(HostedError::Unavailable);
            }
            SnapshotRecord::Receipt {
                id,
                payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
            }
        }
        SnapshotKind::Cursors => SnapshotRecord::Cursor {
            id,
            payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
        },
        SnapshotKind::Events => SnapshotRecord::Event {
            id,
            payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
        },
        SnapshotKind::WorkspaceHeads => SnapshotRecord::WorkspaceHead {
            id,
            payload: serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?,
        },
    })
}

pub(super) fn lock_export_stages(
    state: &SharedState,
    hash: &str,
    binding: &str,
    fingerprint: &str,
) -> Result<Vec<File>> {
    let mut reader = SnapshotReader::open(
        &state.root().join(SQLITE_EXPORT),
        hash,
        binding,
        fingerprint,
    )?;
    let mut document = StateDocument::default();
    while let Some(record) = reader.next()? {
        if let SnapshotRecord::Reservation { id, payload } = record {
            document.reservations.insert(id, payload);
            if document.reservations.len() > MAX_TRANSIENT {
                return Err(HostedError::Limit);
            }
        }
    }
    lock_stages(state, &document)
}

// Marker writes are shared by both local engines. SQLite data and WAL files
// are never opened by this helper, even while a database connection is live.
pub(super) fn write_marker_file<T: Serialize>(
    state: &SharedState,
    name: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| HostedError::Internal)?;
    if bytes.len() > 4096 {
        return Err(HostedError::Limit);
    }
    let temporary = state
        .root()
        .join(format!("state-marker-{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = open_regular(&temporary, true, true)?;
        require_private_file(&file)?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| HostedError::Unavailable)?;
        std::fs::rename(&temporary, state.root().join(name))
            .map_err(|_| HostedError::Unavailable)?;
        state
            .inner
            .directory
            .sync_all()
            .map_err(|_| HostedError::Unavailable)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(super) fn read_marker_file<T: serde::de::DeserializeOwned>(
    state: &SharedState,
    name: &str,
) -> Result<Option<T>> {
    let bytes = match read_private(&state.root().join(name), 4096) {
        Ok(bytes) => bytes,
        Err(HostedError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| HostedError::Unavailable)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn source(records: &[SnapshotRecord]) -> (tempfile::NamedTempFile, String, String, String) {
        source_version(records, 1)
    }

    fn source_version(
        records: &[SnapshotRecord],
        schema_version: u32,
    ) -> (tempfile::NamedTempFile, String, String, String) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let binding = Uuid::new_v4().to_string();
        let fingerprint = "a".repeat(64);
        let mut writer = BufWriter::new(file.reopen().unwrap());
        let mut digest = Sha256::new();
        write_line(
            &mut writer,
            &mut digest,
            &SnapshotRecord::Header {
                header: SnapshotHeader {
                    schema_version,
                    binding: binding.clone(),
                    fingerprint: fingerprint.clone(),
                    initialized: true,
                    cursor_key: CursorKey::generate(),
                },
            },
        )
        .unwrap();
        for record in records {
            write_line(&mut writer, &mut digest, record).unwrap();
        }
        writer.flush().unwrap();
        drop(writer);
        (
            file,
            binding,
            fingerprint,
            format!("{:x}", digest.finalize()),
        )
    }

    fn object(path: &str) -> SnapshotRecord {
        SnapshotRecord::Object {
            id: object_key("storage", path),
            payload: CommittedObject {
                publication_id: Uuid::new_v4().to_string(),
                owner: "b".repeat(64),
                storage_id: "storage".into(),
                path: path.into(),
                size_bytes: 4,
                sha256: "c".repeat(64),
                version: Some("version-1".into()),
                etag: Some("etag-1".into()),
                committed_at: 100,
                expires_at: None,
                delete_pending: false,
            },
        }
    }

    #[test]
    fn migration_v2_preserves_workspace_tombstones_and_rejects_v1_downgrade() {
        let mutation = WorkspaceMutation {
            scope_key: "a".repeat(64),
            path: "notes.txt".into(),
            expected_revision: Some(Uuid::new_v4().to_string()),
            revision: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
        };
        let head = WorkspaceHead {
            scope_key: mutation.scope_key,
            path: mutation.path,
            revision: mutation.revision,
            operation_id: mutation.operation_id,
            previous_revision: mutation.expected_revision,
            object: None,
            updated_at: 100,
        };
        let record = SnapshotRecord::WorkspaceHead {
            id: super::super::workspace::head_key(&head.scope_key, &head.path),
            payload: head.clone(),
        };
        let (file, binding, fingerprint, hash) = source_version(&[record], 2);
        let mut reader = SnapshotReader::open(file.path(), &hash, &binding, &fingerprint).unwrap();
        let Some(SnapshotRecord::WorkspaceHead { payload, .. }) = reader.next().unwrap() else {
            panic!("the workspace tombstone must survive the migration stream");
        };
        assert_eq!(payload, head);
        assert!(reader.next().unwrap().is_none());

        let record = SnapshotRecord::WorkspaceHead {
            id: super::super::workspace::head_key(&head.scope_key, &head.path),
            payload: head,
        };
        let (file, binding, fingerprint, hash) = source_version(&[record], 1);
        assert!(
            SnapshotReader::open(file.path(), &hash, &binding, &fingerprint)
                .unwrap()
                .verify()
                .is_err()
        );
    }

    #[test]
    fn migration_reader_binds_source_policy_and_entire_stream() {
        let (mut file, binding, fingerprint, hash) = source(&[object("tenant/report")]);
        SnapshotReader::open(file.path(), &hash, &binding, &fingerprint)
            .unwrap()
            .verify()
            .unwrap();
        assert!(SnapshotReader::open(
            file.path(),
            &hash,
            &Uuid::new_v4().to_string(),
            &fingerprint
        )
        .is_err());
        assert!(SnapshotReader::open(file.path(), &hash, &binding, &"d".repeat(64)).is_err());

        // A syntactically valid changed version must invalidate the bound
        // source, even though all records still decode successfully.
        let bytes = std::fs::read_to_string(file.path())
            .unwrap()
            .replace("version-1", "version-2");
        file.as_file_mut().set_len(0).unwrap();
        file.as_file_mut().write_all(bytes.as_bytes()).unwrap();
        assert!(
            SnapshotReader::open(file.path(), &hash, &binding, &fingerprint)
                .unwrap()
                .verify()
                .is_err()
        );
    }

    #[test]
    fn migration_reader_rejects_duplicate_records_even_with_matching_hash() {
        let record = object("tenant/report");
        let duplicate = object("tenant/report");
        let (file, binding, fingerprint, hash) = source(&[record, duplicate]);
        assert!(
            SnapshotReader::open(file.path(), &hash, &binding, &fingerprint)
                .unwrap()
                .verify()
                .is_err()
        );
    }
}
