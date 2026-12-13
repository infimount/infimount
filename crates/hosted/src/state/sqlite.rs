//! Indexed metadata for one process with durable local Linux staging.
//!
//! The state facade owns the local state.lock lifetime guard. BEGIN IMMEDIATE
//! serializes short metadata mutations while WAL readers retain snapshots.
//! Provider I/O, streaming and hashing stay outside database transactions.
//! The bundled SQLite library owns all live database and sidecar file access.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
};
use sqlx::types::Json;
use sqlx::{ConnectOptions, Row, Sqlite, SqliteConnection, SqlitePool, Transaction};
use uuid::Uuid;

use super::record_validation::Record;
use super::store::{EventLease, StoreMetadata};
use super::workspace::{head_key, list_bounds, validate_location};
use super::{
    can_admit_count, object_key, pattern_matches, valid_hash, validate_id, within, CommittedObject,
    CursorKey, CursorRecord, GrantRecord, ObjectReference, OutboxEvent, PublicationReceipt,
    PublishEvent, ReservationKind, ReservationPhase, ReservationRecord, StateConfig, StateDocument,
    RECEIPT_SECONDS, TERMINAL_EVENT_SECONDS,
};
use super::{WorkspaceHead, WorkspaceMutation, WorkspaceObjectRef};
use crate::config::Limits;
use crate::error::{HostedError, Result};

const SCHEMA: &str = include_str!("sqlite_schema.sql");
const BATCH_MAX: usize = 4096;

/// Fixed record kinds for a bounded, consistent offline migration stream.
#[derive(Clone, Copy)]
pub(super) enum SnapshotKind {
    Grants,
    Reservations,
    Objects,
    Receipts,
    Cursors,
    Events,
    WorkspaceHeads,
}

#[derive(Clone)]
pub(crate) struct SqliteStore {
    pool: SqlitePool,
    config: StateConfig,
    binding: String,
    emit_events: bool,
}

pub struct SqliteTransaction {
    transaction: Option<Transaction<'static, Sqlite>>,
    config: StateConfig,
    metadata: StoreMetadata,
    usage: Usage,
    write: bool,
    emit_events: bool,
}

#[derive(Default, Clone)]
struct Usage {
    reservations: i64,
    reserved_bytes: i64,
    pending_uploads: i64,
    objects: i64,
    receipts: i64,
    events: i64,
    cursors: i64,
    active_grants: i64,
    completed_grants: i64,
}

impl Usage {
    fn from_row(row: &SqliteRow) -> Result<Self> {
        let value = Self {
            reservations: row.try_get("reservation_count").map_err(db_error)?,
            reserved_bytes: row.try_get("reserved_bytes").map_err(db_error)?,
            pending_uploads: row.try_get("pending_uploads").map_err(db_error)?,
            objects: row.try_get("object_count").map_err(db_error)?,
            receipts: row.try_get("receipt_count").map_err(db_error)?,
            events: row.try_get("event_count").map_err(db_error)?,
            cursors: row.try_get("cursor_count").map_err(db_error)?,
            active_grants: row.try_get("active_grant_count").map_err(db_error)?,
            completed_grants: row.try_get("completed_grant_count").map_err(db_error)?,
        };
        if [
            value.reservations,
            value.reserved_bytes,
            value.pending_uploads,
            value.objects,
            value.receipts,
            value.events,
            value.cursors,
            value.active_grants,
            value.completed_grants,
        ]
        .into_iter()
        .any(|count| count < 0)
        {
            return Err(HostedError::Unavailable);
        }
        Ok(value)
    }

    fn empty(&self) -> bool {
        self.reservations == 0
            && self.reserved_bytes == 0
            && self.pending_uploads == 0
            && self.objects == 0
            && self.receipts == 0
            && self.events == 0
            && self.cursors == 0
            && self.active_grants == 0
            && self.completed_grants == 0
    }
}

impl SqliteStore {
    pub(crate) async fn connect(
        config: &StateConfig,
        binding: &str,
        allow_create: bool,
        emit_events: bool,
    ) -> Result<Self> {
        config.validate()?;
        validate_id(binding)?;
        let StateConfig::Sqlite { root, .. } = config else {
            return Err(HostedError::Config(
                "SQLite state configuration is required",
            ));
        };
        let database = prepare_database(root, allow_create)?;
        let options = SqliteConnectOptions::new()
            .filename(&database)
            // The private file is created and synced before the SQLite VFS
            // opens it. An absent activated database must never be recreated.
            .create_if_missing(false)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .shared_cache(false)
            .busy_timeout(Duration::from_secs(5))
            .pragma("trusted_schema", "OFF")
            .pragma("temp_store", "MEMORY")
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .map_err(db_error)?;
        let setup = async {
            if allow_create {
                let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
                sqlx::Executor::execute(&mut *transaction, SCHEMA)
                    .await
                    .map_err(db_error)?;
                let key = CursorKey::generate();
                let inserted = sqlx::query("INSERT INTO infimount_metadata(singleton,schema_version,binding,fingerprint,initialized,cursor_key) SELECT true,3,?1,'',false,?2 WHERE NOT EXISTS(SELECT 1 FROM infimount_metadata WHERE singleton)")
                    .bind(binding).bind(key.as_bytes().as_slice()).execute(&mut *transaction).await.map_err(db_error)?.rows_affected();
                if inserted == 1 {
                    for quota in config.quotas() {
                        sqlx::query("INSERT INTO infimount_quota_usage(storage_id,prefix_key,prefix) VALUES(?1,?2,?3)")
                            .bind(&quota.storage_id).bind(object_key(&quota.storage_id, &quota.prefix))
                            .bind(&quota.prefix).execute(&mut *transaction).await.map_err(db_error)?;
                    }
                }
                transaction.commit().await.map_err(db_error)?;
            }
            upgrade_schema(&pool, binding).await?;
            let row = sqlx::query("SELECT * FROM infimount_metadata WHERE singleton")
                .fetch_optional(&pool)
                .await
                .map_err(db_error)?
                .ok_or(HostedError::Unavailable)?;
            validate_metadata(&row, binding)?;
            let usage = Usage::from_row(&row)?;
            validate_usage(&usage, emit_events)?;
            Ok(())
        }.await;
        if let Err(error) = setup {
            pool.close().await;
            return Err(error);
        }
        Ok(Self {
            pool,
            config: config.clone(),
            binding: binding.into(),
            emit_events,
        })
    }

    /// Migration must drain workers before releasing the local lifetime lock.
    pub(super) async fn close(&self) {
        self.pool.close().await;
    }

    pub(crate) async fn transaction(&self, write: bool) -> Result<SqliteTransaction> {
        let mut transaction = if write {
            self.pool.begin_with("BEGIN IMMEDIATE").await
        } else {
            self.pool.begin().await
        }
        .map_err(db_error)?;
        let row = sqlx::query("SELECT * FROM infimount_metadata WHERE singleton")
            .fetch_optional(&mut *transaction)
            .await
            .map_err(db_error)?
            .ok_or(HostedError::Unavailable)?;
        let metadata = validate_metadata(&row, &self.binding)?;
        let usage = Usage::from_row(&row)?;
        validate_usage(&usage, self.emit_events)?;
        Ok(SqliteTransaction {
            transaction: Some(transaction),
            config: self.config.clone(),
            metadata,
            usage,
            write,
            emit_events: self.emit_events,
        })
    }

    pub(crate) async fn migration_hash(&self) -> Result<Option<String>> {
        let row =
            sqlx::query("SELECT binding,migration_hash FROM infimount_metadata WHERE singleton")
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?
                .ok_or(HostedError::Unavailable)?;
        if row.try_get::<String, _>("binding").map_err(db_error)? != self.binding {
            return Err(HostedError::Unavailable);
        }
        let hash: Option<String> = row.try_get("migration_hash").map_err(db_error)?;
        if hash.as_deref().is_some_and(|hash| !valid_hash(hash)) {
            return Err(HostedError::Unavailable);
        }
        Ok(hash)
    }

    /// Only the offline importer calls this after retiring the JSON manifest
    /// durably under the lifetime local lock. The exact archive hash makes a
    /// lost commit acknowledgement safely resumable without a second import.
    pub(crate) async fn import(&self, document: &StateDocument, source_sha256: &str) -> Result<()> {
        document.validate()?;
        if !valid_hash(source_sha256) {
            return Err(HostedError::InvalidRequest);
        }
        let mut transaction = self.transaction(true).await?;
        let hash: Option<String> =
            sqlx::query_scalar("SELECT migration_hash FROM infimount_metadata WHERE singleton")
                .fetch_one(transaction.connection()?)
                .await
                .map_err(db_error)?;
        if let Some(hash) = hash {
            return if hash == source_sha256 {
                Ok(())
            } else {
                Err(HostedError::Conflict)
            };
        }
        if transaction.metadata.initialized
            || !transaction.metadata.fingerprint.is_empty()
            || !transaction.usage.empty()
        {
            return Err(HostedError::Conflict);
        }
        // The row counters are not enough to prove an import target is empty.
        let populated: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM infimount_grants) OR EXISTS(SELECT 1 FROM infimount_reservations) OR EXISTS(SELECT 1 FROM infimount_objects) OR EXISTS(SELECT 1 FROM infimount_receipts) OR EXISTS(SELECT 1 FROM infimount_cursors) OR EXISTS(SELECT 1 FROM infimount_events) OR EXISTS(SELECT 1 FROM infimount_target_claims) OR EXISTS(SELECT 1 FROM infimount_principal_usage) OR EXISTS(SELECT 1 FROM infimount_workspace_heads)")
            .fetch_one(transaction.connection()?).await.map_err(db_error)?;
        if populated {
            return Err(HostedError::Conflict);
        }
        // Validation and reconstruction happen before any imported row is visible.
        let mut principal_usage: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
        let mut quota_usage: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
        for quota in self.config.quotas() {
            quota_usage.insert((quota.storage_id.clone(), quota.prefix.clone()), (0, 0));
        }
        for (id, record) in &document.reservations {
            validate_id(id)?;
            record.validate_record()?;
            let grant = document.grants.get(id).ok_or(HostedError::Unavailable)?;
            if grant.owner != record.owner || grant.kind != kind(record.kind) {
                return Err(HostedError::Unavailable);
            }
            let usage = principal_usage.entry(record.owner.clone()).or_default();
            bump(&mut usage.0, 1)?;
            bump(&mut usage.1, integer(record.size_bytes)?)?;
            bump(&mut transaction.usage.reservations, 1)?;
            bump(
                &mut transaction.usage.reserved_bytes,
                integer(record.size_bytes)?,
            )?;
            if record.kind == ReservationKind::Upload {
                bump(&mut transaction.usage.pending_uploads, 1)?;
                add_import_quota(
                    &mut quota_usage,
                    &record.storage_id,
                    &record.path,
                    record.size_bytes,
                )?;
                transaction
                    .claim_target(id, &record.storage_id, &record.path)
                    .await?;
            }
            insert_record(
                transaction.connection()?,
                "INSERT INTO infimount_reservations(id,payload) VALUES(?1,?2)",
                id,
                record,
            )
            .await?;
        }
        for (key, object) in &document.objects {
            object.validate_record()?;
            add_import_quota(
                &mut quota_usage,
                &object.storage_id,
                &object.path,
                object.size_bytes,
            )?;
            transaction
                .claim_target(&object.publication_id, &object.storage_id, &object.path)
                .await?;
            insert_record(
                transaction.connection()?,
                "INSERT INTO infimount_objects(object_key,payload) VALUES(?1,?2)",
                key,
                object,
            )
            .await?;
            bump(&mut transaction.usage.objects, 1)?;
        }
        for (id, grant) in &document.grants {
            transaction.put_grant(id, grant.clone()).await?;
        }
        for (id, cursor) in &document.cursors {
            cursor.validate_record()?;
            insert_record(
                transaction.connection()?,
                "INSERT INTO infimount_cursors(id,payload) VALUES(?1,?2)",
                id,
                cursor,
            )
            .await?;
            bump(
                &mut principal_usage.entry(cursor.owner.clone()).or_default().2,
                1,
            )?;
            bump(&mut transaction.usage.cursors, 1)?;
        }
        for (id, receipt) in &document.receipts {
            receipt.validate_record()?;
            insert_record(
                transaction.connection()?,
                "INSERT INTO infimount_receipts(id,payload) VALUES(?1,?2)",
                id,
                receipt,
            )
            .await?;
            bump(&mut transaction.usage.receipts, 1)?;
        }
        for (id, event) in &document.events {
            event.validate_record()?;
            insert_record(
                transaction.connection()?,
                "INSERT INTO infimount_events(id,payload) VALUES(?1,?2)",
                id,
                event,
            )
            .await?;
            bump(&mut transaction.usage.events, 1)?;
        }
        for (owner, (count, bytes, cursors)) in principal_usage {
            sqlx::query("INSERT INTO infimount_principal_usage(owner,reservation_count,reserved_bytes,cursor_count) VALUES(?1,?2,?3,?4)")
                .bind(owner).bind(count).bind(bytes).bind(cursors).execute(transaction.connection()?).await.map_err(db_error)?;
        }
        for ((storage, prefix), (bytes, objects)) in quota_usage {
            let affected = sqlx::query("UPDATE infimount_quota_usage SET bytes=?3,objects=?4 WHERE storage_id=?1 AND prefix_key=?2")
                .bind(&storage).bind(object_key(&storage, &prefix)).bind(bytes).bind(objects)
                .execute(transaction.connection()?).await.map_err(db_error)?.rows_affected();
            if affected != 1 {
                return Err(HostedError::Unavailable);
            }
        }
        transaction.metadata = StoreMetadata {
            initialized: document.initialized,
            fingerprint: document.fingerprint.clone(),
            cursor_key: document.cursor_key.clone(),
        };
        validate_usage(&transaction.usage, self.emit_events)?;
        sqlx::query("UPDATE infimount_metadata SET migration_hash=?1 WHERE singleton")
            .bind(source_sha256)
            .execute(transaction.connection()?)
            .await
            .map_err(db_error)?;
        transaction.commit().await
    }
}

impl SqliteTransaction {
    fn connection(&mut self) -> Result<&mut SqliteConnection> {
        self.transaction
            .as_deref_mut()
            .ok_or(HostedError::Unavailable)
    }

    fn writable(&self) -> Result<()> {
        if self.write && self.transaction.is_some() {
            Ok(())
        } else {
            Err(HostedError::Unavailable)
        }
    }

    pub(crate) async fn workspace_head(
        &mut self,
        scope_key: &str,
        path: &str,
    ) -> Result<Option<WorkspaceHead>> {
        validate_location(scope_key, path)?;
        sqlx::query(
            "SELECT head_key,object_key,payload FROM infimount_workspace_heads WHERE head_key=?1",
        )
        .bind(head_key(scope_key, path))
        .fetch_optional(self.connection()?)
        .await
        .map_err(db_error)?
        .map(decode_workspace_head)
        .transpose()
    }

    pub(crate) async fn workspace_list(
        &mut self,
        scope_key: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkspaceHead>> {
        let (lower, upper) = list_bounds(scope_key, prefix, after, limit)?;
        let rows = if let Some(upper) = upper {
            // A bounded exact lookup plus an indexed descendant range avoids
            // scanning similarly named siblings between the two ranges.
            let exact = lower.strip_suffix('/').ok_or(HostedError::InvalidRequest)?;
            sqlx::query("SELECT head_key,object_key,payload,path FROM infimount_workspace_heads WHERE scope_key=?1 AND path=?2 AND path>?5 UNION ALL SELECT head_key,object_key,payload,path FROM infimount_workspace_heads WHERE scope_key=?1 AND path>=?3 AND path<?4 AND path>?5 ORDER BY path LIMIT ?6")
                .bind(scope_key)
                .bind(exact)
                .bind(&lower)
                .bind(upper)
                .bind(after.unwrap_or(""))
                .bind(limit as i64)
                .fetch_all(self.connection()?)
                .await
                .map_err(db_error)?
        } else {
            sqlx::query("SELECT head_key,object_key,payload FROM infimount_workspace_heads WHERE scope_key=?1 AND path>?2 ORDER BY path LIMIT ?3")
                .bind(scope_key)
                .bind(after.unwrap_or(""))
                .bind(limit as i64)
                .fetch_all(self.connection()?)
                .await
                .map_err(db_error)?
        };
        rows.into_iter().map(decode_workspace_head).collect()
    }

    /// Runs in the publication transaction. A CAS loss is a committed outcome:
    /// the caller must persist its conflict receipt before surfacing Conflict.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finalize_workspace(
        &mut self,
        mutation: &WorkspaceMutation,
        published: &CommittedObject,
        content_type: Option<&str>,
        now: u64,
        retire_at: u64,
    ) -> Result<bool> {
        self.writable()?;
        mutation.validate()?;
        integer(now)?;
        integer(retire_at)?;
        if now == 0 || retire_at <= now {
            return Err(HostedError::InvalidRequest);
        }
        let reference = WorkspaceObjectRef::from_object(published, content_type)?;
        if published.publication_id != mutation.operation_id {
            return Err(HostedError::InvalidRequest);
        }
        if published
            .version
            .as_deref()
            .is_none_or(|version| version.is_empty() || version == "null")
        {
            return Err(HostedError::Unsupported);
        }
        let current = self
            .workspace_head(&mutation.scope_key, &mutation.path)
            .await?;
        if let Some(head) = &current {
            if head.operation_id == mutation.operation_id
                && head.previous_revision == mutation.expected_revision
            {
                if head.object.as_ref() == Some(&reference) {
                    return Ok(true);
                }
                // An operation ID can collide with a metadata-only deletion.
                // The bytes are already published, so commit their retirement
                // and a conflict receipt instead of stranding Publishing intent.
                // A different record for the same physical key still fails
                // closed in retire_workspace_object while that key is pinned.
                self.retire_workspace_object(&reference, retire_at).await?;
                return Ok(false);
            }
        }
        if !mutation.matches(current.as_ref())
            || self
                .workspace_path_conflict(&mutation.scope_key, &mutation.path)
                .await?
        {
            self.retire_workspace_object(&reference, retire_at).await?;
            return Ok(false);
        }
        let mut object = self
            .object(&reference.storage_id, &reference.path)
            .await?
            .ok_or(HostedError::Unavailable)?;
        if !reference.matches(&object) || object.delete_pending {
            return Err(HostedError::Unavailable);
        }
        object.expires_at = None;
        insert_record(
            self.connection()?,
            "UPDATE infimount_objects SET payload=?2 WHERE object_key=?1",
            &reference.key(),
            &object,
        )
        .await?;
        let head = WorkspaceHead {
            scope_key: mutation.scope_key.clone(),
            path: mutation.path.clone(),
            revision: mutation.revision.clone(),
            operation_id: mutation.operation_id.clone(),
            previous_revision: mutation.expected_revision.clone(),
            display_name: mutation.display_name.clone(),
            object: Some(reference.clone()),
            updated_at: now,
        };
        self.put_workspace_head(&head).await?;
        if let Some(previous) = current.and_then(|head| head.object) {
            if previous.key() != reference.key() {
                self.retire_workspace_object(&previous, retire_at).await?;
            }
        }
        Ok(true)
    }

    pub(crate) async fn delete_workspace(
        &mut self,
        mutation: &WorkspaceMutation,
        now: u64,
        retire_at: u64,
    ) -> Result<bool> {
        self.writable()?;
        mutation.validate()?;
        integer(now)?;
        integer(retire_at)?;
        if now == 0 || retire_at <= now {
            return Err(HostedError::InvalidRequest);
        }
        let current = self
            .workspace_head(&mutation.scope_key, &mutation.path)
            .await?;
        if let Some(head) = &current {
            if head.operation_id == mutation.operation_id
                && head.previous_revision == mutation.expected_revision
            {
                return if head.object.is_none() {
                    Ok(true)
                } else {
                    Err(HostedError::Conflict)
                };
            }
        }
        if !mutation.matches(current.as_ref()) {
            return Ok(false);
        }
        self.put_workspace_head(&WorkspaceHead {
            scope_key: mutation.scope_key.clone(),
            path: mutation.path.clone(),
            revision: mutation.revision.clone(),
            operation_id: mutation.operation_id.clone(),
            previous_revision: mutation.expected_revision.clone(),
            display_name: current.as_ref().and_then(|head| head.display_name.clone()),
            object: None,
            updated_at: now,
        })
        .await?;
        if let Some(previous) = current.and_then(|head| head.object) {
            self.retire_workspace_object(&previous, retire_at).await?;
        }
        Ok(true)
    }

    async fn workspace_path_conflict(&mut self, scope_key: &str, path: &str) -> Result<bool> {
        let ancestors = path
            .match_indices('/')
            .map(|(end, _)| path[..end].to_owned())
            .collect::<Vec<_>>();
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM infimount_workspace_heads WHERE scope_key=?1 AND object_key IS NOT NULL AND path IN (SELECT value FROM json_each(?2))) OR EXISTS(SELECT 1 FROM infimount_workspace_heads WHERE scope_key=?1 AND object_key IS NOT NULL AND path>=?3 AND path<?4)")
            .bind(scope_key)
            .bind(Json(ancestors))
            .bind(format!("{path}/"))
            .bind(format!("{path}0"))
            .fetch_one(self.connection()?)
            .await
            .map_err(db_error)
    }

    async fn put_workspace_head(&mut self, head: &WorkspaceHead) -> Result<()> {
        self.writable()?;
        head.validate_record()?;
        sqlx::query("INSERT INTO infimount_workspace_heads(head_key,payload,object_key) VALUES(?1,?2,?3) ON CONFLICT(head_key) DO UPDATE SET payload=excluded.payload,object_key=excluded.object_key")
            .bind(head_key(&head.scope_key, &head.path))
            .bind(Json(head))
            .bind(head.object.as_ref().map(WorkspaceObjectRef::key))
            .execute(self.connection()?)
            .await
            .map_err(db_error)?;
        Ok(())
    }

    async fn retire_workspace_object(
        &mut self,
        reference: &WorkspaceObjectRef,
        retire_at: u64,
    ) -> Result<()> {
        let key = reference.key();
        let pinned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM infimount_workspace_heads WHERE object_key=?1)",
        )
        .bind(&key)
        .fetch_one(self.connection()?)
        .await
        .map_err(db_error)?;
        if pinned {
            return Err(HostedError::Conflict);
        }
        let mut object = self
            .object(&reference.storage_id, &reference.path)
            .await?
            .ok_or(HostedError::Unavailable)?;
        if !reference.matches(&object) || object.delete_pending {
            return Err(HostedError::Unavailable);
        }
        // Keep accounting until verified physical deletion. The retirement
        // deadline also protects download grants issued before this replacement.
        object.expires_at = Some(retire_at);
        insert_record(
            self.connection()?,
            "UPDATE infimount_objects SET payload=?2 WHERE object_key=?1",
            &key,
            &object,
        )
        .await
    }

    pub(crate) async fn metadata(&mut self) -> Result<StoreMetadata> {
        Ok(StoreMetadata {
            initialized: self.metadata.initialized,
            fingerprint: self.metadata.fingerprint.clone(),
            cursor_key: self.metadata.cursor_key.clone(),
        })
    }

    /// Export under the same read snapshot for the entire offline migration.
    /// Historical rows are streamed in bounded pages and validated individually.
    pub(super) async fn snapshot_batch(
        &mut self,
        kind: SnapshotKind,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, serde_json::Value)>> {
        if self.write || limit == 0 || limit > 128 {
            return Err(HostedError::InvalidRequest);
        }
        let query = match kind {
            SnapshotKind::Grants => "SELECT id AS record_key,payload FROM infimount_grants WHERE id>?1 ORDER BY id LIMIT ?2",
            SnapshotKind::Reservations => "SELECT id AS record_key,payload FROM infimount_reservations WHERE id>?1 ORDER BY id LIMIT ?2",
            SnapshotKind::Objects => "SELECT object_key AS record_key,payload FROM infimount_objects WHERE object_key>?1 ORDER BY object_key LIMIT ?2",
            SnapshotKind::Receipts => "SELECT id AS record_key,payload FROM infimount_receipts WHERE id>?1 ORDER BY id LIMIT ?2",
            SnapshotKind::Cursors => "SELECT id AS record_key,payload FROM infimount_cursors WHERE id>?1 ORDER BY id LIMIT ?2",
            SnapshotKind::Events => "SELECT id AS record_key,payload FROM infimount_events WHERE id>?1 ORDER BY id LIMIT ?2",
            SnapshotKind::WorkspaceHeads => "SELECT head_key AS record_key,head_key,object_key,payload FROM infimount_workspace_heads WHERE head_key>?1 ORDER BY head_key LIMIT ?2",
        };
        let rows = sqlx::query(query)
            .bind(after.unwrap_or(""))
            .bind(limit as i64)
            .fetch_all(self.connection()?)
            .await
            .map_err(db_error)?;
        let mut output = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.try_get("record_key").map_err(db_error)?;
            if matches!(kind, SnapshotKind::Objects | SnapshotKind::WorkspaceHeads) {
                if !valid_hash(&key) {
                    return Err(HostedError::Unavailable);
                }
            } else {
                validate_id(&key)?;
            }
            let value = match kind {
                SnapshotKind::Grants => serde_json::to_value(decode_record::<GrantRecord>(row)?),
                SnapshotKind::Reservations => {
                    serde_json::to_value(decode_record::<ReservationRecord>(row)?)
                }
                SnapshotKind::Objects => {
                    let object: CommittedObject = decode_record(row)?;
                    if key != object_key(&object.storage_id, &object.path) {
                        return Err(HostedError::Unavailable);
                    }
                    serde_json::to_value(object)
                }
                SnapshotKind::Receipts => {
                    serde_json::to_value(decode_record::<PublicationReceipt>(row)?)
                }
                SnapshotKind::Cursors => serde_json::to_value(decode_record::<CursorRecord>(row)?),
                SnapshotKind::Events => {
                    let event: OutboxEvent = decode_record(row)?;
                    if key != event.payload.event_id {
                        return Err(HostedError::Unavailable);
                    }
                    serde_json::to_value(event)
                }
                SnapshotKind::WorkspaceHeads => {
                    let head = decode_workspace_head(row)?;
                    if let Some(reference) = &head.object {
                        let object = self
                            .object(&reference.storage_id, &reference.path)
                            .await?
                            .ok_or(HostedError::Unavailable)?;
                        if !reference.matches(&object)
                            || object.delete_pending
                            || object.expires_at.is_some()
                        {
                            return Err(HostedError::Unavailable);
                        }
                    }
                    serde_json::to_value(head)
                }
            }
            .map_err(|_| HostedError::Unavailable)?;
            output.push((key, value));
        }
        Ok(output)
    }

    pub(crate) async fn initialize(&mut self, fingerprint: &str) -> Result<()> {
        self.writable()?;
        if !valid_hash(fingerprint) {
            return Err(HostedError::InvalidRequest);
        }
        if self.metadata.initialized {
            return Err(HostedError::Conflict);
        }
        self.metadata.fingerprint = fingerprint.into();
        self.metadata.initialized = true;
        Ok(())
    }

    pub(crate) async fn set_fingerprint(&mut self, fingerprint: &str) -> Result<()> {
        self.writable()?;
        if !valid_hash(fingerprint) {
            return Err(HostedError::InvalidRequest);
        }
        self.metadata.fingerprint = fingerprint.into();
        Ok(())
    }

    pub(crate) async fn grant(&mut self, id: &str) -> Result<Option<GrantRecord>> {
        validate_id(id)?;
        get_record(
            self.connection()?,
            "SELECT payload FROM infimount_grants WHERE id=?1",
            id,
        )
        .await
    }

    pub(crate) async fn reservation(&mut self, id: &str) -> Result<Option<ReservationRecord>> {
        validate_id(id)?;
        get_record(
            self.connection()?,
            "SELECT payload FROM infimount_reservations WHERE id=?1",
            id,
        )
        .await
    }

    pub(crate) async fn receipt(&mut self, id: &str) -> Result<Option<PublicationReceipt>> {
        validate_id(id)?;
        get_record(
            self.connection()?,
            "SELECT payload FROM infimount_receipts WHERE id=?1",
            id,
        )
        .await
    }

    pub(crate) async fn object(
        &mut self,
        storage_id: &str,
        path: &str,
    ) -> Result<Option<CommittedObject>> {
        let key = object_key(storage_id, path);
        let object: Option<CommittedObject> = get_record(
            self.connection()?,
            "SELECT payload FROM infimount_objects WHERE object_key=?1",
            &key,
        )
        .await?;
        if object
            .as_ref()
            .is_some_and(|object| object.storage_id != storage_id || object.path != path)
        {
            return Err(HostedError::Unavailable);
        }
        Ok(object)
    }

    pub(crate) async fn put_grant(&mut self, id: &str, record: GrantRecord) -> Result<()> {
        self.writable()?;
        validate_id(id)?;
        record.validate_record()?;
        let old = self.grant(id).await?;
        let mut active = self.usage.active_grants;
        let mut completed = self.usage.completed_grants;
        if let Some(old) = old {
            bump(
                if old.kind == "completed" {
                    &mut completed
                } else {
                    &mut active
                },
                -1,
            )?;
        }
        bump(
            if record.kind == "completed" {
                &mut completed
            } else {
                &mut active
            },
            1,
        )?;
        // Admission budgets are checked by reserve before a new live grant.
        // Updates and imports preserve already accepted state without a legacy
        // JSON snapshot count ceiling.
        insert_record(self.connection()?, "INSERT INTO infimount_grants(id,payload) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET payload=EXCLUDED.payload", id, &record).await?;
        self.usage.active_grants = active;
        self.usage.completed_grants = completed;
        Ok(())
    }

    async fn remove_grant(&mut self, id: &str) -> Result<()> {
        let row = sqlx::query("DELETE FROM infimount_grants WHERE id=?1 RETURNING kind")
            .bind(id)
            .fetch_optional(self.connection()?)
            .await
            .map_err(db_error)?;
        if let Some(row) = row {
            let kind: String = row.try_get("kind").map_err(db_error)?;
            bump(
                if kind == "completed" {
                    &mut self.usage.completed_grants
                } else {
                    &mut self.usage.active_grants
                },
                -1,
            )?;
        }
        Ok(())
    }

    pub(crate) async fn update_reservation_digest(&mut self, id: &str, sha256: &str) -> Result<()> {
        self.writable()?;
        if !valid_hash(sha256) {
            return Err(HostedError::InvalidRequest);
        }
        let mut record = self.reservation(id).await?.ok_or(HostedError::NotFound)?;
        record.sha256 = sha256.into();
        insert_record(
            self.connection()?,
            "UPDATE infimount_reservations SET payload=?2 WHERE id=?1",
            id,
            &record,
        )
        .await
    }

    async fn claim_target(&mut self, id: &str, storage_id: &str, path: &str) -> Result<()> {
        sqlx::query("INSERT INTO infimount_target_claims(object_key,publication_id) VALUES(?1,?2)")
            .bind(object_key(storage_id, path))
            .bind(id)
            .execute(self.connection()?)
            .await
            .map_err(db_error)?;
        Ok(())
    }

    pub(crate) async fn reserve(
        &mut self,
        id: &str,
        record: ReservationRecord,
        limits: &Limits,
    ) -> Result<()> {
        self.writable()?;
        validate_id(id)?;
        record.validate_record()?;
        if !self.metadata.initialized {
            return Err(HostedError::Unavailable);
        }
        if self.reservation(id).await?.is_some() || self.receipt(id).await?.is_some() {
            return Err(HostedError::Conflict);
        }
        // Preserve the filesystem backend's conflict priority without claiming
        // anything before the remaining quota and capacity checks succeed.
        if record.kind == ReservationKind::Upload {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM infimount_target_claims WHERE object_key=?1)",
            )
            .bind(object_key(&record.storage_id, &record.path))
            .fetch_one(self.connection()?)
            .await
            .map_err(db_error)?;
            if exists {
                return Err(HostedError::Conflict);
            }
        }
        if record.phase != ReservationPhase::Reserved
            || record.size_bytes > limits.transfer_bytes as u64
            || self.usage.reservations
                >= i64::try_from(limits.max_grants).map_err(|_| HostedError::Limit)?
        {
            return Err(HostedError::Limit);
        }
        let size = integer(record.size_bytes)?;
        let new_bytes = self
            .usage
            .reserved_bytes
            .checked_add(size)
            .ok_or(HostedError::Limit)?;
        if new_bytes
            .checked_mul(2)
            .is_none_or(|bytes| bytes > limits.staging_bytes as i64)
        {
            return Err(HostedError::Limit);
        }
        let principal = sqlx::query(
            "SELECT reservation_count,reserved_bytes FROM infimount_principal_usage WHERE owner=?1",
        )
        .bind(&record.owner)
        .fetch_optional(self.connection()?)
        .await
        .map_err(db_error)?;
        let (principal_count, principal_bytes) = match principal {
            Some(row) => (
                row.try_get::<i64, _>("reservation_count")
                    .map_err(db_error)?,
                row.try_get::<i64, _>("reserved_bytes").map_err(db_error)?,
            ),
            None => (0, 0),
        };
        if principal_count
            >= i64::try_from(limits.max_grants_per_principal).map_err(|_| HostedError::Limit)?
            || principal_bytes
                .checked_add(size)
                .and_then(|bytes| bytes.checked_mul(2))
                .is_none_or(|bytes| bytes > limits.principal_staging_bytes as i64)
        {
            return Err(HostedError::Limit);
        }
        if record.kind == ReservationKind::Upload {
            let capacities = self.config.capacities().ok_or(HostedError::Internal)?;
            // Capacity controls only admission. Later completion, recovery and
            // reads remain available if an operator lowers a configured limit.
            if !can_admit_count(
                self.usage.objects,
                self.usage.pending_uploads,
                capacities.max_objects,
            ) || !can_admit_count(
                self.usage.receipts,
                self.usage.pending_uploads,
                capacities.max_receipts,
            ) || !can_admit_count(
                self.usage.completed_grants,
                self.usage.pending_uploads,
                capacities.max_receipts,
            ) || (self.emit_events
                && !can_admit_count(
                    self.usage.events,
                    self.usage.pending_uploads,
                    capacities.max_events,
                ))
            {
                return Err(HostedError::Limit);
            }
            let quotas = self
                .config
                .quotas()
                .iter()
                .filter(|quota| {
                    quota.storage_id == record.storage_id && within(&record.path, &quota.prefix)
                })
                .cloned()
                .collect::<Vec<_>>();
            for quota in quotas {
                let row = sqlx::query("SELECT bytes,objects,prefix FROM infimount_quota_usage WHERE storage_id=?1 AND prefix_key=?2")
                    .bind(&quota.storage_id).bind(object_key(&quota.storage_id, &quota.prefix))
                    .fetch_optional(self.connection()?).await.map_err(db_error)?.ok_or(HostedError::Unavailable)?;
                let bytes: i64 = row.try_get("bytes").map_err(db_error)?;
                let objects: i64 = row.try_get("objects").map_err(db_error)?;
                if row.try_get::<String, _>("prefix").map_err(db_error)? != quota.prefix {
                    return Err(HostedError::Unavailable);
                }
                if bytes
                    .checked_add(size)
                    .is_none_or(|bytes| bytes > integer(quota.max_bytes).unwrap_or(0))
                    || objects
                        .checked_add(1)
                        .is_none_or(|objects| objects > integer(quota.max_objects).unwrap_or(0))
                {
                    return Err(HostedError::Limit);
                }
            }
            self.claim_target(id, &record.storage_id, &record.path)
                .await?;
        }
        insert_record(
            self.connection()?,
            "INSERT INTO infimount_reservations(id,payload) VALUES(?1,?2)",
            id,
            &record,
        )
        .await?;
        sqlx::query("INSERT INTO infimount_principal_usage(owner,reservation_count,reserved_bytes,cursor_count) VALUES(?1,1,?2,0) ON CONFLICT(owner) DO UPDATE SET reservation_count=infimount_principal_usage.reservation_count+1,reserved_bytes=infimount_principal_usage.reserved_bytes+?2")
            .bind(&record.owner).bind(size).execute(self.connection()?).await.map_err(db_error)?;
        if record.kind == ReservationKind::Upload {
            self.change_quota(&record.storage_id, &record.path, size, 1)
                .await?;
            bump(&mut self.usage.pending_uploads, 1)?;
        }
        bump(&mut self.usage.reservations, 1)?;
        self.usage.reserved_bytes = new_bytes;
        Ok(())
    }

    async fn change_quota(
        &mut self,
        storage_id: &str,
        path: &str,
        bytes: i64,
        objects: i64,
    ) -> Result<()> {
        let quotas = self
            .config
            .quotas()
            .iter()
            .filter(|quota| quota.storage_id == storage_id && within(path, &quota.prefix))
            .cloned()
            .collect::<Vec<_>>();
        for quota in quotas {
            let count = sqlx::query("UPDATE infimount_quota_usage SET bytes=bytes+?3,objects=objects+?4 WHERE storage_id=?1 AND prefix_key=?2 AND prefix=?5")
                .bind(&quota.storage_id).bind(object_key(&quota.storage_id, &quota.prefix))
                .bind(bytes).bind(objects).bind(&quota.prefix).execute(self.connection()?).await.map_err(db_error)?.rows_affected();
            if count != 1 {
                return Err(HostedError::Unavailable);
            }
        }
        Ok(())
    }

    async fn release_staging_usage(&mut self, record: &ReservationRecord) -> Result<()> {
        let size = integer(record.size_bytes)?;
        let count = sqlx::query("UPDATE infimount_principal_usage SET reservation_count=reservation_count-1,reserved_bytes=reserved_bytes-?2 WHERE owner=?1")
            .bind(&record.owner).bind(size).execute(self.connection()?).await.map_err(db_error)?.rows_affected();
        if count != 1 {
            return Err(HostedError::Unavailable);
        }
        self.remove_empty_principal(&record.owner).await?;
        bump(&mut self.usage.reservations, -1)?;
        bump(&mut self.usage.reserved_bytes, -size)?;
        if record.kind == ReservationKind::Upload {
            bump(&mut self.usage.pending_uploads, -1)?;
        }
        Ok(())
    }

    async fn remove_empty_principal(&mut self, owner: &str) -> Result<()> {
        sqlx::query("DELETE FROM infimount_principal_usage WHERE owner=?1 AND reservation_count=0 AND reserved_bytes=0 AND cursor_count=0")
            .bind(owner).execute(self.connection()?).await.map_err(db_error)?;
        Ok(())
    }

    pub(crate) async fn begin_publication(&mut self, id: &str) -> Result<()> {
        self.writable()?;
        let mut record = self.reservation(id).await?.ok_or(HostedError::NotFound)?;
        if record.kind != ReservationKind::Upload || record.phase != ReservationPhase::Reserved {
            return Err(HostedError::Conflict);
        }
        record.phase = ReservationPhase::Publishing;
        insert_record(
            self.connection()?,
            "UPDATE infimount_reservations SET payload=?2 WHERE id=?1",
            id,
            &record,
        )
        .await
    }

    pub(crate) async fn complete_publication(
        &mut self,
        id: &str,
        version: Option<String>,
        etag: Option<String>,
        now: u64,
        emit_event: bool,
    ) -> Result<CommittedObject> {
        self.writable()?;
        if emit_event && !self.emit_events {
            return Err(HostedError::Unavailable);
        }
        if self.receipt(id).await?.is_some() {
            return Err(HostedError::Conflict);
        }
        let record = self.reservation(id).await?.ok_or(HostedError::NotFound)?;
        if record.kind != ReservationKind::Upload || record.phase != ReservationPhase::Publishing {
            return Err(HostedError::Conflict);
        }
        // Future records were reserved at admission. Completion only checks
        // representability, so a subsequently lowered cap cannot strand intent.
        if !can_admit_count(self.usage.objects, 0, None)
            || !can_admit_count(self.usage.receipts, 0, None)
            || (emit_event && !can_admit_count(self.usage.events, 0, None))
        {
            return Err(HostedError::Limit);
        }
        let key = object_key(&record.storage_id, &record.path);
        let claimed: Option<String> = sqlx::query_scalar(
            "SELECT publication_id FROM infimount_target_claims WHERE object_key=?1",
        )
        .bind(&key)
        .fetch_optional(self.connection()?)
        .await
        .map_err(db_error)?;
        if claimed.as_deref() != Some(id) {
            return Err(HostedError::Unavailable);
        }
        if self
            .object(&record.storage_id, &record.path)
            .await?
            .is_some()
        {
            return Err(HostedError::Conflict);
        }
        let expires_at = self
            .config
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
        let receipt = PublicationReceipt {
            owner: record.owner.clone(),
            object_key: key.clone(),
            size_bytes: record.size_bytes,
            sha256: record.sha256.clone(),
            committed_at: now,
            expires_at: now.saturating_add(RECEIPT_SECONDS),
        };
        let event = if emit_event {
            Some(OutboxEvent {
                payload: PublishEvent {
                    schema_version: 1,
                    event_id: Uuid::new_v4().to_string(),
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
            })
        } else {
            None
        };
        object.validate_record()?;
        receipt.validate_record()?;
        if let Some(event) = &event {
            event.validate_record()?;
        }
        insert_record(
            self.connection()?,
            "INSERT INTO infimount_objects(object_key,payload) VALUES(?1,?2)",
            &key,
            &object,
        )
        .await?;
        insert_record(
            self.connection()?,
            "INSERT INTO infimount_receipts(id,payload) VALUES(?1,?2)",
            id,
            &receipt,
        )
        .await?;
        if let Some(event) = event {
            insert_record(
                self.connection()?,
                "INSERT INTO infimount_events(id,payload) VALUES(?1,?2)",
                &event.payload.event_id,
                &event,
            )
            .await?;
            bump(&mut self.usage.events, 1)?;
        }
        sqlx::query("DELETE FROM infimount_reservations WHERE id=?1")
            .bind(id)
            .execute(self.connection()?)
            .await
            .map_err(db_error)?;
        self.release_staging_usage(&record).await?;
        self.remove_grant(id).await?;
        // All prefix quota charges continue unchanged while Reserved becomes an
        // object. Only confirmed physical deletion releases those counters.
        bump(&mut self.usage.objects, 1)?;
        bump(&mut self.usage.receipts, 1)?;
        Ok(object)
    }

    pub(crate) async fn release_reservation(&mut self, id: &str) -> Result<()> {
        self.writable()?;
        if let Some(record) = self.reservation(id).await? {
            if record.phase == ReservationPhase::Publishing {
                return Err(HostedError::Conflict);
            }
            sqlx::query("DELETE FROM infimount_reservations WHERE id=?1")
                .bind(id)
                .execute(self.connection()?)
                .await
                .map_err(db_error)?;
            self.release_staging_usage(&record).await?;
            if record.kind == ReservationKind::Upload {
                self.change_quota(
                    &record.storage_id,
                    &record.path,
                    -integer(record.size_bytes)?,
                    -1,
                )
                .await?;
                let count = sqlx::query(
                    "DELETE FROM infimount_target_claims WHERE object_key=?1 AND publication_id=?2",
                )
                .bind(object_key(&record.storage_id, &record.path))
                .bind(id)
                .execute(self.connection()?)
                .await
                .map_err(db_error)?
                .rows_affected();
                if count != 1 {
                    return Err(HostedError::Unavailable);
                }
            }
        }
        self.remove_grant(id).await
    }

    pub(crate) async fn finish_deletion(&mut self, object: &CommittedObject) -> Result<()> {
        self.writable()?;
        object.validate_record()?;
        let current = self
            .object(&object.storage_id, &object.path)
            .await?
            .ok_or(HostedError::NotFound)?;
        if !current.delete_pending || current.publication_id != object.publication_id {
            return Err(HostedError::Conflict);
        }
        let key = object_key(&current.storage_id, &current.path);
        let removed = sqlx::query("DELETE FROM infimount_objects WHERE object_key=?1 AND publication_id=?2 AND delete_pending")
            .bind(&key).bind(&current.publication_id).execute(self.connection()?).await.map_err(db_error)?.rows_affected();
        if removed != 1 {
            return Err(HostedError::Conflict);
        }
        self.change_quota(
            &current.storage_id,
            &current.path,
            -integer(current.size_bytes)?,
            -1,
        )
        .await?;
        let removed = sqlx::query(
            "DELETE FROM infimount_target_claims WHERE object_key=?1 AND publication_id=?2",
        )
        .bind(&key)
        .bind(&current.publication_id)
        .execute(self.connection()?)
        .await
        .map_err(db_error)?
        .rows_affected();
        if removed != 1 {
            return Err(HostedError::Unavailable);
        }
        bump(&mut self.usage.objects, -1)?;
        Ok(())
    }

    pub(crate) async fn ensure_object_live(
        &mut self,
        storage_id: &str,
        path: &str,
        now: u64,
    ) -> Result<Option<u64>> {
        let object = self.object(storage_id, path).await?;
        if object.as_ref().is_some_and(|object| {
            object.delete_pending || object.expires_at.is_some_and(|expiry| expiry <= now)
        }) {
            return Err(HostedError::NotFound);
        }
        Ok(object.and_then(|object| object.expires_at))
    }

    pub(crate) async fn hidden_paths(
        &mut self,
        storage_id: &str,
        paths: &[String],
        now: u64,
    ) -> Result<BTreeSet<String>> {
        if paths.len() > BATCH_MAX {
            return Err(HostedError::Limit);
        }
        let keys = paths
            .iter()
            .map(|path| object_key(storage_id, path))
            .collect::<Vec<_>>();
        let rows =
            sqlx::query("SELECT payload FROM infimount_objects WHERE object_key IN (SELECT value FROM json_each(?1))")
                .bind(Json(keys))
                .fetch_all(self.connection()?)
                .await
                .map_err(db_error)?;
        let mut hidden = BTreeSet::new();
        for row in rows {
            let object: CommittedObject = decode_record(row)?;
            if object.storage_id != storage_id || !paths.contains(&object.path) {
                return Err(HostedError::Unavailable);
            }
            if object.delete_pending || object.expires_at.is_some_and(|expiry| expiry <= now) {
                hidden.insert(object.path);
            }
        }
        Ok(hidden)
    }

    pub(crate) async fn claim_cursor(
        &mut self,
        id: &str,
        owner: &str,
        canonical: &str,
        revision: u64,
        now: u64,
    ) -> Result<CursorRecord> {
        self.writable()?;
        validate_id(id)?;
        let cursor: CursorRecord = get_record(
            self.connection()?,
            "SELECT payload FROM infimount_cursors WHERE id=?1",
            id,
        )
        .await?
        .ok_or(HostedError::NotFound)?;
        if cursor.owner != owner
            || cursor.canonical != canonical
            || cursor.revision != revision
            || cursor.expires_at <= now
        {
            return Err(HostedError::NotFound);
        }
        sqlx::query("DELETE FROM infimount_cursors WHERE id=?1")
            .bind(id)
            .execute(self.connection()?)
            .await
            .map_err(db_error)?;
        self.release_cursor_usage(&cursor.owner).await?;
        Ok(cursor)
    }

    pub(crate) async fn insert_cursor(
        &mut self,
        id: &str,
        cursor: CursorRecord,
        limits: &Limits,
        now: u64,
    ) -> Result<()> {
        self.writable()?;
        validate_id(id)?;
        cursor.validate_record()?;
        if cursor.expires_at <= now
            || self.usage.cursors
                >= i64::try_from(limits.max_grants).map_err(|_| HostedError::Limit)?
        {
            return Err(HostedError::Limit);
        }
        let owned: Option<i64> =
            sqlx::query_scalar("SELECT cursor_count FROM infimount_principal_usage WHERE owner=?1")
                .bind(&cursor.owner)
                .fetch_optional(self.connection()?)
                .await
                .map_err(db_error)?;
        if owned.unwrap_or(0)
            >= i64::try_from(limits.max_grants_per_principal).map_err(|_| HostedError::Limit)?
        {
            return Err(HostedError::Limit);
        }
        insert_record(
            self.connection()?,
            "INSERT INTO infimount_cursors(id,payload) VALUES(?1,?2)",
            id,
            &cursor,
        )
        .await?;
        sqlx::query("INSERT INTO infimount_principal_usage(owner,cursor_count) VALUES(?1,1) ON CONFLICT(owner) DO UPDATE SET cursor_count=infimount_principal_usage.cursor_count+1")
            .bind(&cursor.owner).execute(self.connection()?).await.map_err(db_error)?;
        bump(&mut self.usage.cursors, 1)?;
        Ok(())
    }

    async fn release_cursor_usage(&mut self, owner: &str) -> Result<()> {
        let changed = sqlx::query(
            "UPDATE infimount_principal_usage SET cursor_count=cursor_count-1 WHERE owner=?1",
        )
        .bind(owner)
        .execute(self.connection()?)
        .await
        .map_err(db_error)?
        .rows_affected();
        if changed != 1 {
            return Err(HostedError::Unavailable);
        }
        self.remove_empty_principal(owner).await?;
        bump(&mut self.usage.cursors, -1)?;
        Ok(())
    }

    pub(crate) async fn prune(&mut self, now: u64, batch: usize) -> Result<()> {
        self.writable()?;
        let now = integer(now)?;
        let limit = batch.min(BATCH_MAX) as i64;
        let rows = sqlx::query("DELETE FROM infimount_cursors WHERE id IN (SELECT id FROM infimount_cursors WHERE expires_at<=?1 ORDER BY expires_at,id LIMIT ?2) RETURNING payload")
            .bind(now).bind(limit).fetch_all(self.connection()?).await.map_err(db_error)?;
        for row in rows {
            let cursor: CursorRecord = decode_record(row)?;
            self.release_cursor_usage(&cursor.owner).await?;
        }
        let receipt_ids: Vec<String> = sqlx::query_scalar("DELETE FROM infimount_receipts WHERE id IN (SELECT id FROM infimount_receipts WHERE expires_at<=?1 ORDER BY expires_at,id LIMIT ?2) RETURNING id")
            .bind(now).bind(limit).fetch_all(self.connection()?).await.map_err(db_error)?;
        bump(&mut self.usage.receipts, -(receipt_ids.len() as i64))?;
        // Completed grants and their owner-bound receipts disappear together.
        // An independently limited grant sweep can otherwise strand half a pair.
        let removed =
            sqlx::query("DELETE FROM infimount_grants WHERE id IN (SELECT value FROM json_each(?1)) AND kind='completed'")
                .bind(Json(&receipt_ids))
                .execute(self.connection()?)
                .await
                .map_err(db_error)?
                .rows_affected();
        bump(&mut self.usage.completed_grants, -integer(removed)?)?;
        let rows = sqlx::query("DELETE FROM infimount_grants WHERE id IN (SELECT g.id FROM infimount_grants g WHERE expires_at<=?1 AND kind<>'completed' AND NOT EXISTS(SELECT 1 FROM infimount_reservations r WHERE r.id=g.id) ORDER BY expires_at,id LIMIT ?2) RETURNING kind")
            .bind(now).bind(limit).fetch_all(self.connection()?).await.map_err(db_error)?;
        for row in rows {
            let kind: String = row.try_get("kind").map_err(db_error)?;
            bump(
                if kind == "completed" {
                    &mut self.usage.completed_grants
                } else {
                    &mut self.usage.active_grants
                },
                -1,
            )?;
        }
        if now >= TERMINAL_EVENT_SECONDS as i64 {
            let count = sqlx::query("DELETE FROM infimount_events WHERE id IN (SELECT id FROM infimount_events WHERE (delivered_at IS NOT NULL OR failed_at IS NOT NULL) AND coalesce(delivered_at,failed_at)<=?1 AND leased_until<=?2 ORDER BY coalesce(delivered_at,failed_at),id LIMIT ?3)")
                .bind(now - TERMINAL_EVENT_SECONDS as i64).bind(now).bind(limit)
                .execute(self.connection()?).await.map_err(db_error)?.rows_affected();
            bump(&mut self.usage.events, -integer(count)?)?;
        }
        Ok(())
    }

    pub(crate) async fn reclaim_candidates(
        &mut self,
        now: u64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let now = integer(now)?;
        let limit = limit.min(BATCH_MAX);
        let after = after.unwrap_or("");
        let mut ids: Vec<String> = sqlx::query_scalar("SELECT r.id FROM infimount_reservations r LEFT JOIN infimount_grants g ON g.id=r.id WHERE r.phase='reserved' AND r.id>?2 AND (r.expires_at<=?1 OR g.status='discarding' OR (g.kind='download' AND g.status IN ('preparing','claimed'))) ORDER BY r.id LIMIT ?3")
            .bind(now).bind(after).bind(limit as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
        if ids.len() < limit && !after.is_empty() {
            let tail: Vec<String> = sqlx::query_scalar("SELECT r.id FROM infimount_reservations r LEFT JOIN infimount_grants g ON g.id=r.id WHERE r.phase='reserved' AND r.id<=?2 AND (r.expires_at<=?1 OR g.status='discarding' OR (g.kind='download' AND g.status IN ('preparing','claimed'))) ORDER BY r.id LIMIT ?3")
                .bind(now).bind(after).bind((limit - ids.len()) as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
            ids.extend(tail);
        }
        for id in &ids {
            validate_id(id)?;
        }
        Ok(ids)
    }

    pub(crate) async fn publishing_candidates(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let limit = limit.min(BATCH_MAX);
        let after = after.unwrap_or("");
        let mut ids: Vec<String> = sqlx::query_scalar("SELECT id FROM infimount_reservations WHERE phase='publishing' AND kind='upload' AND id>?1 ORDER BY id LIMIT ?2")
            .bind(after).bind(limit as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
        if ids.len() < limit && !after.is_empty() {
            let tail: Vec<String> = sqlx::query_scalar("SELECT id FROM infimount_reservations WHERE phase='publishing' AND kind='upload' AND id<=?1 ORDER BY id LIMIT ?2")
                .bind(after).bind((limit - ids.len()) as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
            ids.extend(tail);
        }
        for id in &ids {
            validate_id(id)?;
        }
        Ok(ids)
    }

    pub(crate) async fn mark_expired_objects(
        &mut self,
        now: u64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, CommittedObject)>> {
        self.writable()?;
        let now = integer(now)?;
        let limit = limit.min(BATCH_MAX);
        let after = after.unwrap_or("");
        // Schedule a bounded batch by expiry, then rotate through the pending
        // queue by key. A failed deletion cannot hide new expiries, and neither
        // query scans the full unexpired object history to satisfy an OR filter.
        let newly_expired = sqlx::query("SELECT object_key,payload FROM infimount_objects WHERE NOT delete_pending AND expires_at<=?1 ORDER BY expires_at,object_key LIMIT ?2")
            .bind(now).bind(limit as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
        for row in newly_expired {
            let key: String = row.try_get("object_key").map_err(db_error)?;
            let mut object: CommittedObject = decode_record(row)?;
            if key != object_key(&object.storage_id, &object.path) {
                return Err(HostedError::Unavailable);
            }
            object.delete_pending = true;
            insert_record(
                self.connection()?,
                "UPDATE infimount_objects SET payload=?2 WHERE object_key=?1",
                &key,
                &object,
            )
            .await?;
        }
        let mut rows = sqlx::query("SELECT object_key,payload FROM infimount_objects WHERE delete_pending AND object_key>?1 ORDER BY object_key LIMIT ?2")
            .bind(after).bind(limit as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
        if rows.len() < limit && !after.is_empty() {
            let tail = sqlx::query("SELECT object_key,payload FROM infimount_objects WHERE delete_pending AND object_key<=?1 ORDER BY object_key LIMIT ?2")
                .bind(after).bind((limit - rows.len()) as i64).fetch_all(self.connection()?).await.map_err(db_error)?;
            rows.extend(tail);
        }
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.try_get("object_key").map_err(db_error)?;
            let object: CommittedObject = decode_record(row)?;
            if key != object_key(&object.storage_id, &object.path) || !object.delete_pending {
                return Err(HostedError::Unavailable);
            }
            result.push((key, object));
        }
        Ok(result)
    }

    pub(crate) async fn reserved_ids(&mut self, ids: &[String]) -> Result<BTreeSet<String>> {
        if ids.len() > BATCH_MAX {
            return Err(HostedError::Limit);
        }
        for id in ids {
            validate_id(id)?;
        }
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM infimount_reservations WHERE id IN (SELECT value FROM json_each(?1))",
        )
        .bind(Json(ids))
        .fetch_all(self.connection()?)
        .await
        .map_err(db_error)?;
        Ok(ids.into_iter().collect())
    }

    pub(crate) async fn lease_event(
        &mut self,
        now: u64,
        lease_id: &str,
        lease_seconds: u64,
        max_attempts: u32,
    ) -> Result<EventLease> {
        self.writable()?;
        validate_id(lease_id)?;
        if !(1..=16).contains(&max_attempts) {
            return Err(HostedError::InvalidRequest);
        }
        let now_integer = integer(now)?;
        let exhausted = sqlx::query("SELECT id,payload FROM infimount_events WHERE delivered_at IS NULL AND failed_at IS NULL AND leased_until<=?1 AND attempts>=?2 ORDER BY attempts,leased_until,id LIMIT 128")
            .bind(now_integer).bind(max_attempts as i32).fetch_all(self.connection()?).await.map_err(db_error)?;
        let mut changed = !exhausted.is_empty();
        for row in exhausted {
            let id: String = row.try_get("id").map_err(db_error)?;
            let mut event: OutboxEvent = decode_record(row)?;
            if event.payload.event_id != id {
                return Err(HostedError::Unavailable);
            }
            event.failed_at = Some(now);
            event.lease_id = None;
            insert_record(
                self.connection()?,
                "UPDATE infimount_events SET payload=?2 WHERE id=?1",
                &id,
                &event,
            )
            .await?;
        }
        let selected = sqlx::query("SELECT id,payload FROM infimount_events WHERE delivered_at IS NULL AND failed_at IS NULL AND leased_until<=?1 AND next_attempt_at<=?1 AND attempts<?2 ORDER BY next_attempt_at,leased_until,id LIMIT 1")
            .bind(now_integer).bind(max_attempts as i32).fetch_optional(self.connection()?).await.map_err(db_error)?;
        let payload = if let Some(row) = selected {
            let id: String = row.try_get("id").map_err(db_error)?;
            let mut event: OutboxEvent = decode_record(row)?;
            if event.payload.event_id != id {
                return Err(HostedError::Unavailable);
            }
            event.attempts += 1;
            event.lease_id = Some(lease_id.into());
            event.leased_until = now.saturating_add(lease_seconds);
            event.validate_record()?;
            insert_record(
                self.connection()?,
                "UPDATE infimount_events SET payload=?2 WHERE id=?1",
                &id,
                &event,
            )
            .await?;
            changed = true;
            Some(event.payload)
        } else {
            None
        };
        Ok(EventLease { payload, changed })
    }

    pub(crate) async fn acknowledge_event(
        &mut self,
        event_id: &str,
        lease_id: &str,
        delivered: bool,
        observed_at: u64,
        max_attempts: u32,
        retry_seconds: u64,
    ) -> Result<bool> {
        self.writable()?;
        validate_id(event_id)?;
        validate_id(lease_id)?;
        if !(1..=16).contains(&max_attempts) {
            return Err(HostedError::InvalidRequest);
        }
        let Some(mut event): Option<OutboxEvent> = get_record(
            self.connection()?,
            "SELECT payload FROM infimount_events WHERE id=?1",
            event_id,
        )
        .await?
        else {
            return Ok(false);
        };
        if event.payload.event_id != event_id {
            return Err(HostedError::Unavailable);
        }
        if delivered || event.delivered_at.is_some() {
            event.delivered_at.get_or_insert(observed_at);
            event.failed_at = None;
            event.lease_id = None;
            event.leased_until = 0;
        } else {
            if event.lease_id.as_deref() != Some(lease_id) {
                return Ok(false);
            }
            event.lease_id = None;
            event.leased_until = 0;
            if event.attempts >= max_attempts {
                event.failed_at = Some(observed_at);
            } else {
                let multiplier = 1_u64
                    .checked_shl(event.attempts.saturating_sub(1))
                    .unwrap_or(u64::MAX);
                event.next_attempt_at =
                    observed_at.saturating_add(retry_seconds.saturating_mul(multiplier).min(300));
            }
        }
        insert_record(
            self.connection()?,
            "UPDATE infimount_events SET payload=?2 WHERE id=?1",
            event_id,
            &event,
        )
        .await?;
        Ok(true)
    }

    pub(crate) async fn commit(&mut self) -> Result<()> {
        if self.write {
            validate_usage(&self.usage, self.emit_events)?;
            let metadata = &self.metadata;
            let usage = &self.usage;
            let query = sqlx::query("UPDATE infimount_metadata SET generation=generation+1,fingerprint=?1,initialized=?2,cursor_key=?3,reservation_count=?4,reserved_bytes=?5,pending_uploads=?6,object_count=?7,receipt_count=?8,event_count=?9,cursor_count=?10,active_grant_count=?11,completed_grant_count=?12 WHERE singleton")
                .bind(&metadata.fingerprint).bind(metadata.initialized).bind(metadata.cursor_key.as_bytes().as_slice())
                .bind(usage.reservations).bind(usage.reserved_bytes).bind(usage.pending_uploads)
                .bind(usage.objects).bind(usage.receipts).bind(usage.events).bind(usage.cursors)
                .bind(usage.active_grants).bind(usage.completed_grants);
            let transaction = self.transaction.as_mut().ok_or(HostedError::Unavailable)?;
            if query
                .execute(&mut **transaction)
                .await
                .map_err(db_error)?
                .rows_affected()
                != 1
            {
                return Err(HostedError::Unavailable);
            }
        }
        self.transaction
            .take()
            .ok_or(HostedError::Unavailable)?
            .commit()
            .await
            .map_err(db_error)
    }
}

/// The local lifetime lock excludes another hosted process during this upgrade.
/// Rebuilding only the metadata table changes its version CHECK atomically and
/// preserves every counter, source binding and cursor secret. Older binaries
/// reject version three before they can ignore library metadata or newer state.
async fn upgrade_schema(pool: &SqlitePool, binding: &str) -> Result<()> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let row = sqlx::query("SELECT * FROM infimount_metadata WHERE singleton")
        .fetch_optional(&mut *transaction)
        .await
        .map_err(db_error)?
        .ok_or(HostedError::Unavailable)?;
    let version: i32 = row.try_get("schema_version").map_err(db_error)?;
    if matches!(version, 1 | 2) {
        validate_metadata_version(&row, binding, version)?;
        sqlx::query("ALTER TABLE infimount_metadata RENAME TO infimount_metadata_v1")
            .execute(&mut *transaction)
            .await
            .map_err(db_error)?;
        sqlx::Executor::execute(&mut *transaction, SCHEMA)
            .await
            .map_err(db_error)?;
        sqlx::query("INSERT INTO infimount_metadata(singleton,schema_version,binding,fingerprint,initialized,cursor_key,migration_hash,generation,reservation_count,reserved_bytes,pending_uploads,object_count,receipt_count,event_count,cursor_count,active_grant_count,completed_grant_count) SELECT singleton,3,binding,fingerprint,initialized,cursor_key,migration_hash,generation,reservation_count,reserved_bytes,pending_uploads,object_count,receipt_count,event_count,cursor_count,active_grant_count,completed_grant_count FROM infimount_metadata_v1")
            .execute(&mut *transaction)
            .await
            .map_err(db_error)?;
        sqlx::query("DROP TABLE infimount_metadata_v1")
            .execute(&mut *transaction)
            .await
            .map_err(db_error)?;
    } else {
        validate_metadata(&row, binding)?;
    }
    transaction.commit().await.map_err(db_error)
}

fn validate_metadata(row: &SqliteRow, binding: &str) -> Result<StoreMetadata> {
    validate_metadata_version(row, binding, 3)
}

fn validate_metadata_version(
    row: &SqliteRow,
    binding: &str,
    version: i32,
) -> Result<StoreMetadata> {
    if row.try_get::<i32, _>("schema_version").map_err(db_error)? != version
        || row.try_get::<String, _>("binding").map_err(db_error)? != binding
    {
        return Err(HostedError::Unavailable);
    }
    let fingerprint: String = row.try_get("fingerprint").map_err(db_error)?;
    let initialized: bool = row.try_get("initialized").map_err(db_error)?;
    let bytes: Vec<u8> = row.try_get("cursor_key").map_err(db_error)?;
    let key: [u8; 32] = bytes.try_into().map_err(|_| HostedError::Unavailable)?;
    if key.iter().all(|byte| *byte == 0)
        || ((initialized || !fingerprint.is_empty()) && !valid_hash(&fingerprint))
    {
        return Err(HostedError::Unavailable);
    }
    Ok(StoreMetadata {
        fingerprint,
        initialized,
        cursor_key: CursorKey(key),
    })
}

/// Counter integrity is independent of optional admission policy. Existing
/// records must remain readable and recoverable when that policy is tightened.
fn validate_usage(usage: &Usage, emit_events: bool) -> Result<()> {
    if usage.objects.checked_add(usage.pending_uploads).is_none()
        || usage.receipts.checked_add(usage.pending_uploads).is_none()
        || usage
            .completed_grants
            .checked_add(usage.pending_uploads)
            .is_none()
        || (emit_events && usage.events.checked_add(usage.pending_uploads).is_none())
    {
        return Err(HostedError::Limit);
    }
    Ok(())
}

fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| HostedError::Limit)
}

fn bump(value: &mut i64, amount: i64) -> Result<()> {
    *value = value
        .checked_add(amount)
        .filter(|value| *value >= 0)
        .ok_or(HostedError::Unavailable)?;
    Ok(())
}

fn kind(kind: ReservationKind) -> &'static str {
    match kind {
        ReservationKind::Upload => "upload",
        ReservationKind::Download => "download",
    }
}

fn db_error(error: sqlx::Error) -> HostedError {
    // SQLite detail fields can include local paths and record payloads.
    // Keep both public and operator logs independent of the driver's message.
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        HostedError::Conflict
    } else {
        HostedError::Unavailable
    }
}

#[cfg(target_os = "linux")]
fn prepare_database(root: &Path, allow_create: bool) -> Result<PathBuf> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // Do not open/close an existing SQLite inode here. A close outside the
    // SQLite VFS could cancel another connection's process-wide POSIX locks.
    let root_metadata = std::fs::symlink_metadata(root).map_err(|_| HostedError::Unavailable)?;
    let uid = unsafe { libc::geteuid() };
    if !root_metadata.is_dir() || root_metadata.mode() & 0o077 != 0 || root_metadata.uid() != uid {
        return Err(HostedError::Unavailable);
    }
    let database = root.join("state.sqlite3");
    let mut exists = false;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = root.join(format!("state.sqlite3{suffix}"));
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.is_file()
                    || metadata.uid() != uid
                    || metadata.mode() & 0o077 != 0
                    || metadata.nlink() != 1
                    || (!suffix.is_empty() && !exists)
                {
                    return Err(HostedError::Unavailable);
                }
                if suffix.is_empty() {
                    exists = true;
                    if !allow_create && metadata.len() == 0 {
                        return Err(HostedError::Unavailable);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(HostedError::Unavailable),
        }
    }
    if !exists {
        if !allow_create {
            return Err(HostedError::Unavailable);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&database)
            .map_err(|_| HostedError::Unavailable)?;
        file.sync_all().map_err(|_| HostedError::Unavailable)?;
        drop(file);
        super::open_directory(root)?
            .sync_all()
            .map_err(|_| HostedError::Unavailable)?;
    }
    Ok(database)
}

#[cfg(not(target_os = "linux"))]
fn prepare_database(_: &Path, _: bool) -> Result<PathBuf> {
    Err(HostedError::Unsupported)
}

async fn get_record<T: Record>(
    connection: &mut SqliteConnection,
    query: &'static str,
    id: &str,
) -> Result<Option<T>> {
    let row = sqlx::query(query)
        .bind(id)
        .fetch_optional(connection)
        .await
        .map_err(db_error)?;
    row.map(decode_record).transpose()
}

fn decode_workspace_head(row: SqliteRow) -> Result<WorkspaceHead> {
    let key: String = row.try_get("head_key").map_err(db_error)?;
    let object: Option<String> = row.try_get("object_key").map_err(db_error)?;
    let head: WorkspaceHead = decode_record(row)?;
    if key != head_key(&head.scope_key, &head.path)
        || object != head.object.as_ref().map(WorkspaceObjectRef::key)
    {
        return Err(HostedError::Unavailable);
    }
    Ok(head)
}

fn decode_record<T: Record>(row: SqliteRow) -> Result<T> {
    let Json(value): Json<serde_json::Value> = row.try_get("payload").map_err(db_error)?;
    if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > 128 * 1024) {
        return Err(HostedError::Unavailable);
    }
    let record: T = serde_json::from_value(value).map_err(|_| HostedError::Unavailable)?;
    record.validate_record()?;
    Ok(record)
}

async fn insert_record<T: Record>(
    connection: &mut SqliteConnection,
    query: &'static str,
    id: &str,
    record: &T,
) -> Result<()> {
    record.validate_record()?;
    if sqlx::query(query)
        .bind(id)
        .bind(Json(record))
        .execute(connection)
        .await
        .map_err(db_error)?
        .rows_affected()
        != 1
    {
        return Err(HostedError::Unavailable);
    }
    Ok(())
}

fn add_import_quota(
    usage: &mut BTreeMap<(String, String), (i64, i64)>,
    storage: &str,
    path: &str,
    bytes: u64,
) -> Result<()> {
    for ((quota_storage, prefix), (used_bytes, objects)) in usage {
        if quota_storage == storage && within(path, prefix) {
            bump(used_bytes, integer(bytes)?)?;
            bump(objects, 1)?;
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::state::{PrefixQuota, RetentionRule, StateCapacities};
    use std::io::Write;

    const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn reservation(path: &str, bytes: u64) -> ReservationRecord {
        ReservationRecord {
            kind: ReservationKind::Upload,
            owner: OWNER.into(),
            storage_id: "storage".into(),
            path: path.into(),
            size_bytes: bytes,
            sha256: DIGEST.into(),
            expires_at: 1000,
            phase: ReservationPhase::Reserved,
        }
    }

    fn grant(path: &str) -> GrantRecord {
        GrantRecord {
            owner: OWNER.into(),
            canonical: format!("/Artifacts/{path}"),
            acting_for: Some("test_user".into()),
            expires_at: 1000,
            kind: "upload".into(),
            data: serde_json::json!({"status":"ready"}),
        }
    }

    fn completed_grant(path: &str, now: u64) -> GrantRecord {
        let mut grant = grant(path);
        grant.kind = "completed".into();
        grant.expires_at = now + RECEIPT_SECONDS;
        grant.data = serde_json::json!({"status":"committed"});
        grant
    }

    async fn admit(store: &SqliteStore, id: &str, path: &str, bytes: u64) -> Result<()> {
        let mut transaction = store.transaction(true).await?;
        transaction
            .reserve(id, reservation(path, bytes), &Limits::default())
            .await?;
        transaction.put_grant(id, grant(path)).await?;
        transaction.commit().await
    }

    async fn publish(
        store: &SqliteStore,
        id: &str,
        path: &str,
        now: u64,
    ) -> Result<CommittedObject> {
        let mut transaction = store.transaction(true).await?;
        let object = transaction
            .complete_publication(
                id,
                Some("exact-version".into()),
                Some("etag".into()),
                now,
                store.emit_events,
            )
            .await?;
        transaction
            .put_grant(id, completed_grant(path, now))
            .await?;
        transaction.commit().await?;
        Ok(object)
    }

    async fn initialize(store: &SqliteStore) {
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.initialize(OWNER).await.unwrap();
        transaction.commit().await.unwrap();
    }

    fn private_root() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn basic_config(root: &Path) -> StateConfig {
        StateConfig::Sqlite {
            root: root.to_path_buf(),
            quotas: Vec::new(),
            retention: Vec::new(),
            capacities: StateCapacities::default(),
        }
    }

    fn private_file(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
    }

    #[tokio::test]
    async fn sqlite_bundled_engine_enforces_durable_connection_settings() {
        let root = private_root();
        let config = basic_config(root.path());
        let store = SqliteStore::connect(&config, &Uuid::new_v4().to_string(), true, false)
            .await
            .unwrap();
        let version: String = sqlx::query_scalar("SELECT sqlite_version()")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let numbers = version
            .split('.')
            .map(|number| number.parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        assert!(
            numbers.as_slice() >= [3, 54, 1].as_slice(),
            "bundled SQLite must include the qualified fixes: {version}"
        );
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        for (query, expected) in [
            ("PRAGMA synchronous", 2_i64),
            ("PRAGMA foreign_keys", 1),
            ("PRAGMA trusted_schema", 0),
            ("PRAGMA busy_timeout", 5000),
        ] {
            let value: i64 = sqlx::query_scalar(query)
                .fetch_one(&store.pool)
                .await
                .unwrap();
            assert_eq!(value, expected, "{query}");
        }
        store.close().await;
    }

    #[tokio::test]
    async fn sqlite_refuses_links_unsafe_files_and_orphan_sidecars() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        for suffix in ["", "-wal", "-shm", "-journal"] {
            let root = private_root();
            let config = basic_config(root.path());
            let sentinel = root.path().join("sentinel");
            private_file(&sentinel, b"preserve private bytes");
            let target = root.path().join(format!("state.sqlite3{suffix}"));
            if !suffix.is_empty() {
                private_file(&root.path().join("state.sqlite3"), b"");
            }
            symlink(&sentinel, &target).unwrap();
            assert!(
                SqliteStore::connect(&config, &Uuid::new_v4().to_string(), true, false)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve private bytes");
            std::fs::remove_file(&target).unwrap();
            std::fs::hard_link(&sentinel, &target).unwrap();
            assert!(
                SqliteStore::connect(&config, &Uuid::new_v4().to_string(), true, false)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve private bytes");
            std::fs::remove_file(&target).unwrap();
            private_file(&target, b"");
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                SqliteStore::connect(&config, &Uuid::new_v4().to_string(), true, false)
                    .await
                    .is_err()
            );
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let root = private_root();
            let config = basic_config(root.path());
            private_file(
                &root.path().join(format!("state.sqlite3{suffix}")),
                b"orphan",
            );
            assert!(
                SqliteStore::connect(&config, &Uuid::new_v4().to_string(), true, false)
                    .await
                    .is_err()
            );
            assert!(!root.path().join("state.sqlite3").exists());
        }
        let root = private_root();
        let config = basic_config(root.path());
        private_file(&root.path().join("state.sqlite3"), b"");
        assert!(
            SqliteStore::connect(&config, &Uuid::new_v4().to_string(), false, false)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::metadata(root.path().join("state.sqlite3"))
                .unwrap()
                .len(),
            0
        );
    }

    fn reset_database(root: &Path) {
        // Only disposable test files, with every SQLx pool closed first.
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = root.join(format!("state.sqlite3{suffix}"));
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("cannot reset disposable SQLite fixture: {error}"),
            }
        }
    }

    /// All operations use the bundled production engine and durable local files.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_atomicity_recovery_and_large_history() {
        let root = private_root();
        let mut config = StateConfig::Sqlite {
            root: root.path().to_path_buf(),
            quotas: vec![
                PrefixQuota {
                    storage_id: "storage".into(),
                    prefix: "tenant".into(),
                    max_bytes: 12,
                    max_objects: 4,
                },
                PrefixQuota {
                    storage_id: "storage".into(),
                    prefix: "tenant/a".into(),
                    max_bytes: 6,
                    max_objects: 1,
                },
            ],
            retention: vec![RetentionRule {
                storage_id: "storage".into(),
                prefix_pattern: "tenant/*".into(),
                seconds: 5,
            }],
            capacities: StateCapacities::default(),
        };
        let binding = Uuid::new_v4().to_string();
        assert!(SqliteStore::connect(&config, &binding, false, true)
            .await
            .is_err());
        let store = SqliteStore::connect(&config, &binding, true, true)
            .await
            .unwrap();
        initialize(&store).await;
        assert!(
            SqliteStore::connect(&config, &Uuid::new_v4().to_string(), false, true)
                .await
                .is_err()
        );

        // Competing admissions serialize all overlapping quotas atomically.
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let (a, b) = tokio::join!(
            admit(&store, &first, "tenant/a/first", 4),
            admit(&store, &second, "tenant/a/second", 4)
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].into_iter().filter(|ok| *ok).count(),
            1
        );
        assert!(matches!(
            (a, b),
            (Ok(()), Err(HostedError::Limit)) | (Err(HostedError::Limit), Ok(()))
        ));
        let (winner, winner_path) = if a.is_ok() {
            (&first, "tenant/a/first")
        } else {
            (&second, "tenant/a/second")
        };
        let transaction = store.transaction(false).await.unwrap();
        assert_eq!(transaction.usage.reservations, 1);
        assert_eq!(transaction.usage.reserved_bytes, 4);
        drop(transaction);
        assert_eq!(
            admit(&store, &Uuid::new_v4().to_string(), winner_path, 1).await,
            Err(HostedError::Conflict)
        );

        // Cancellation rolls back both the reservation and every counter.
        let abandoned = Uuid::new_v4().to_string();
        {
            let mut transaction = store.transaction(true).await.unwrap();
            transaction
                .reserve(
                    &abandoned,
                    reservation("tenant/b/abandoned", 4),
                    &Limits::default(),
                )
                .await
                .unwrap();
            transaction
                .put_grant(&abandoned, grant("tenant/b/abandoned"))
                .await
                .unwrap();
        }
        let mut transaction = store.transaction(false).await.unwrap();
        assert!(transaction.reservation(&abandoned).await.unwrap().is_none());
        assert_eq!(transaction.usage.reserved_bytes, 4);
        drop(transaction);

        // A held metadata write lock must not block a point read/readiness.
        let mut writer = store.transaction(true).await.unwrap();
        let reader = tokio::time::timeout(Duration::from_secs(1), store.transaction(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reader.usage.reservations, 1);
        drop(reader);
        writer.begin_publication(winner).await.unwrap();
        writer.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.prune(2000, 128).await.unwrap();
        assert!(transaction
            .reclaim_candidates(2000, None, 128)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            transaction.release_reservation(winner).await,
            Err(HostedError::Conflict)
        );
        transaction.commit().await.unwrap();

        // Concurrent completion creates one object, one receipt and one event.
        let (a, b) = tokio::join!(
            publish(&store, winner, winner_path, 100),
            publish(&store, winner, winner_path, 100)
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].into_iter().filter(|ok| *ok).count(),
            1
        );
        assert!(matches!(
            (&a, &b),
            (Ok(_), Err(HostedError::Conflict)) | (Err(HostedError::Conflict), Ok(_))
        ));
        let published = a.or(b).unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        assert_eq!(
            (
                transaction.usage.objects,
                transaction.usage.receipts,
                transaction.usage.events
            ),
            (1, 1, 1)
        );
        assert_eq!(transaction.usage.reserved_bytes, 0);
        assert_eq!(
            transaction
                .ensure_object_live("storage", winner_path, 105)
                .await,
            Err(HostedError::NotFound)
        );
        drop(transaction);

        // Exact-version deletion is the only operation that releases quota.
        let mut transaction = store.transaction(true).await.unwrap();
        let due = transaction
            .mark_expired_objects(105, None, 16)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        transaction.commit().await.unwrap();
        let mut stale = published.clone();
        stale.publication_id = Uuid::new_v4().to_string();
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(
            transaction.finish_deletion(&stale).await,
            Err(HostedError::Conflict)
        );
        drop(transaction);
        assert_eq!(
            admit(&store, &Uuid::new_v4().to_string(), "tenant/a/blocked", 1).await,
            Err(HostedError::Limit)
        );
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.finish_deletion(&due[0].1).await.unwrap();
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        assert!(transaction.receipt(winner).await.unwrap().is_some());
        drop(transaction);
        let download_id = Uuid::new_v4().to_string();
        let mut download = reservation("tenant/b/download", 1);
        download.kind = ReservationKind::Download;
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .reserve(&download_id, download, &Limits::default())
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.release_reservation(&download_id).await.unwrap();
        transaction.commit().await.unwrap();

        // Stable event IDs survive retries. A stale negative acknowledgement
        // cannot affect a newer lease, while a positive delivery always wins.
        let lease_one = Uuid::new_v4().to_string();
        let lease_two = Uuid::new_v4().to_string();
        let mut transaction = store.transaction(true).await.unwrap();
        let lease = transaction
            .lease_event(200, &lease_one, 10, 2)
            .await
            .unwrap();
        let event_id = lease.payload.unwrap().event_id;
        assert!(lease.changed);
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(!transaction
            .acknowledge_event(&event_id, &lease_two, false, 200, 2, 5)
            .await
            .unwrap());
        assert!(transaction
            .acknowledge_event(&event_id, &lease_one, false, 200, 2, 5)
            .await
            .unwrap());
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .lease_event(204, &lease_two, 10, 2)
            .await
            .unwrap()
            .payload
            .is_none());
        let lease = transaction
            .lease_event(205, &lease_two, 10, 2)
            .await
            .unwrap();
        assert_eq!(lease.payload.unwrap().event_id, event_id);
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .acknowledge_event(&event_id, &lease_one, true, 206, 2, 5)
            .await
            .unwrap());
        transaction.commit().await.unwrap();

        // A cursor is bound to owner, namespace and revision and is single-use.
        let cursor_id = Uuid::new_v4().to_string();
        let cursor = CursorRecord {
            owner: OWNER.into(),
            canonical: "/Artifacts/tenant".into(),
            revision: 1,
            expires_at: 1000,
            backend: Some("opaque".into()),
            offset: 0,
        };
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .insert_cursor(&cursor_id, cursor.clone(), &Limits::default(), 100)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(
            transaction
                .claim_cursor(&cursor_id, DIGEST, &cursor.canonical, 1, 100)
                .await
                .unwrap_err(),
            HostedError::NotFound
        );
        assert_eq!(
            transaction
                .claim_cursor(&cursor_id, OWNER, &cursor.canonical, 1, 100)
                .await
                .unwrap()
                .backend,
            cursor.backend
        );
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(matches!(
            transaction
                .claim_cursor(&cursor_id, OWNER, &cursor.canonical, 1, 100)
                .await,
            Err(HostedError::NotFound)
        ));
        transaction.prune(100 + RECEIPT_SECONDS, 1).await.unwrap();
        assert!(transaction.receipt(winner).await.unwrap().is_none());
        assert!(transaction.grant(winner).await.unwrap().is_none());
        transaction
            .prune(206 + TERMINAL_EVENT_SECONDS, 1)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        store.pool.close().await;

        // A resumable offline import preserves accepted intent, counters and
        // the private cursor key, and never merges two initialized stores.
        reset_database(root.path());
        let store = SqliteStore::connect(&config, &binding, true, true)
            .await
            .unwrap();
        let mut document = StateDocument {
            initialized: true,
            fingerprint: OWNER.into(),
            ..StateDocument::default()
        };
        let id = Uuid::new_v4().to_string();
        let mut intent = reservation("tenant/a/imported", 4);
        intent.phase = ReservationPhase::Publishing;
        document.reservations.insert(id.clone(), intent);
        document
            .grants
            .insert(id.clone(), grant("tenant/a/imported"));
        document.cursors.insert(Uuid::new_v4().to_string(), cursor);
        let cursor_key = *document.cursor_key.as_bytes();
        store.import(&document, DIGEST).await.unwrap();
        store.import(&document, DIGEST).await.unwrap();
        assert_eq!(
            store.import(&document, OWNER).await,
            Err(HostedError::Conflict)
        );
        assert_eq!(
            store.migration_hash().await.unwrap().as_deref(),
            Some(DIGEST)
        );
        let mut transaction = store.transaction(false).await.unwrap();
        assert_eq!(
            transaction.metadata().await.unwrap().cursor_key.as_bytes(),
            &cursor_key
        );
        assert_eq!(transaction.usage.reserved_bytes, 4);
        assert_eq!(
            transaction.reservation(&id).await.unwrap().unwrap().phase,
            ReservationPhase::Publishing
        );
        drop(transaction);
        store.pool.close().await;

        // History beyond both JSON caps must leave constant-size admission and
        // indexed reads available. Fixture construction is deliberately bulk
        // SQL rather than 50,000 serialized service requests.
        reset_database(root.path());
        if let StateConfig::Sqlite {
            quotas,
            retention,
            capacities,
            ..
        } = &mut config
        {
            quotas.clear();
            retention.clear();
            capacities.max_events = Some(1);
        }
        let store = SqliteStore::connect(&config, &binding, true, false)
            .await
            .unwrap();
        initialize(&store).await;
        seed_history(&store, 50_000, 5_000).await;
        let new_id = Uuid::new_v4().to_string();
        admit(&store, &new_id, "tenant/new", 1).await.unwrap();
        // Disabled events must not constrain publications even with cap one.
        admit(&store, &Uuid::new_v4().to_string(), "tenant/another", 1)
            .await
            .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.begin_publication(&new_id).await.unwrap();
        transaction.commit().await.unwrap();
        publish(&store, &new_id, "tenant/new", 100).await.unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        assert_eq!(transaction.usage.objects, 50_001);
        assert_eq!(transaction.usage.receipts, 5_001);
        assert_eq!(transaction.usage.events, 0);
        assert!(transaction
            .object("storage", "history/49999")
            .await
            .unwrap()
            .is_some());
        drop(transaction);
        let plan = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT payload FROM infimount_objects WHERE object_key=?1",
        )
        .bind(object_key("storage", "history/49999"))
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|row| {
                row.try_get::<String, _>("detail")
                    .unwrap()
                    .contains("SEARCH infimount_objects USING INDEX")
            }),
            "point reads must retain an indexed plan"
        );
        let mut snapshot = store.transaction(false).await.unwrap();
        let old = snapshot
            .snapshot_batch(SnapshotKind::Reservations, None, 128)
            .await
            .unwrap();
        assert_eq!(old.len(), 1);
        admit(
            &store,
            &Uuid::new_v4().to_string(),
            "tenant/after-snapshot",
            1,
        )
        .await
        .unwrap();
        assert_eq!(
            snapshot
                .snapshot_batch(SnapshotKind::Reservations, None, 128)
                .await
                .unwrap()
                .len(),
            1
        );
        let mut current = store.transaction(false).await.unwrap();
        assert_eq!(
            current
                .snapshot_batch(SnapshotKind::Reservations, None, 128)
                .await
                .unwrap()
                .len(),
            2
        );
        let page = snapshot
            .snapshot_batch(SnapshotKind::Objects, None, 128)
            .await
            .unwrap();
        assert_eq!(page.len(), 128);
        assert!(page.windows(2).all(|rows| rows[0].0 < rows[1].0));
        let next = snapshot
            .snapshot_batch(SnapshotKind::Objects, Some(&page[127].0), 128)
            .await
            .unwrap();
        assert_eq!(next.len(), 128);
        assert!(next[0].0 > page[127].0);
        assert!(matches!(
            snapshot
                .snapshot_batch(SnapshotKind::Objects, None, 129)
                .await,
            Err(HostedError::InvalidRequest)
        ));
        snapshot.commit().await.unwrap();
        current.commit().await.unwrap();
        store.close().await;
        let reopened = SqliteStore::connect(&config, &binding, false, false)
            .await
            .unwrap();
        let transaction = reopened.transaction(false).await.unwrap();
        assert_eq!(transaction.usage.objects, 50_001);
        assert_eq!(transaction.usage.receipts, 5_001);
        assert_eq!(transaction.usage.reservations, 2);
        drop(transaction);
        reopened.close().await;
    }

    #[tokio::test]
    async fn sqlite_capacity_changes_do_not_strand_accepted_work() {
        for field in 0..3 {
            let root = private_root();
            verify_admission_only_capacity(
                basic_config(root.path()),
                &Uuid::new_v4().to_string(),
                field,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn sqlite_prior_schemas_preserve_authority_and_counters() {
        for version in [1, 2] {
            verify_prior_schema_upgrade(version).await;
        }
    }

    async fn verify_prior_schema_upgrade(version: i32) {
        let root = private_root();
        let config = basic_config(root.path());
        let binding = Uuid::new_v4().to_string();
        let database = prepare_database(root.path(), true).unwrap();
        let options = SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(false);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::Executor::execute(
            &pool,
            if version == 1 {
                include_str!("testdata/sqlite_schema_v1.sql")
            } else {
                include_str!("testdata/sqlite_schema_v2.sql")
            },
        )
        .await
        .unwrap();
        let key = vec![7_u8; 32];
        sqlx::query("INSERT INTO infimount_metadata(singleton,schema_version,binding,fingerprint,initialized,cursor_key,object_count) VALUES(1,?4,?1,?2,1,?3,1)")
            .bind(&binding).bind(OWNER).bind(&key).bind(version).execute(&pool).await.unwrap();
        let id = Uuid::new_v4().to_string();
        let object = CommittedObject {
            publication_id: id.clone(),
            owner: OWNER.into(),
            storage_id: "storage".into(),
            path: "legacy/file".into(),
            size_bytes: 3,
            sha256: DIGEST.into(),
            committed_at: 100,
            expires_at: None,
            version: Some("v1".into()),
            etag: None,
            delete_pending: false,
        };
        sqlx::query("INSERT INTO infimount_target_claims(object_key,publication_id) VALUES(?1,?2)")
            .bind(object_key("storage", "legacy/file"))
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO infimount_objects(object_key,payload) VALUES(?1,?2)")
            .bind(object_key("storage", "legacy/file"))
            .bind(Json(&object))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = SqliteStore::connect(&config, &binding, false, false)
            .await
            .unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        assert_eq!(transaction.usage.objects, 1);
        assert_eq!(
            transaction.metadata.cursor_key.as_bytes().as_slice(),
            key.as_slice()
        );
        assert_eq!(transaction.metadata.fingerprint, OWNER);
        assert!(transaction
            .object("storage", "legacy/file")
            .await
            .unwrap()
            .is_some());
        assert!(transaction
            .workspace_head(OWNER, "new/path")
            .await
            .unwrap()
            .is_none());
        drop(transaction);
        let row = sqlx::query("SELECT * FROM infimount_metadata WHERE singleton")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(row.try_get::<i32, _>("schema_version").unwrap(), 3);
        assert!(validate_metadata_version(&row, &binding, version).is_err());
        store.pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_workspace_cas_retention_and_restart() {
        let root = private_root();
        verify_workspace(basic_config(root.path()), &Uuid::new_v4().to_string()).await;
    }

    fn workspace_mutation(path: &str, expected_revision: Option<&str>) -> WorkspaceMutation {
        WorkspaceMutation {
            scope_key: OWNER.into(),
            path: path.into(),
            display_name: None,
            expected_revision: expected_revision.map(str::to_owned),
            revision: Uuid::new_v4().to_string(),
            operation_id: Uuid::new_v4().to_string(),
        }
    }

    async fn publish_workspace(
        store: &SqliteStore,
        mutation: &WorkspaceMutation,
        physical: &str,
        now: u64,
    ) -> (bool, CommittedObject) {
        admit(store, &mutation.operation_id, physical, 3)
            .await
            .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .begin_publication(&mutation.operation_id)
            .await
            .unwrap();
        let object = transaction
            .complete_publication(
                &mutation.operation_id,
                Some("exact-version".into()),
                Some("etag".into()),
                now,
                false,
            )
            .await
            .unwrap();
        let applied = transaction
            .finalize_workspace(mutation, &object, Some("text/plain"), now, now + 100)
            .await
            .unwrap();
        transaction
            .put_grant(&mutation.operation_id, completed_grant(physical, now))
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        (applied, object)
    }

    async fn verify_workspace(mut config: StateConfig, binding: &str) {
        match &mut config {
            StateConfig::Sqlite {
                quotas,
                retention,
                capacities,
                ..
            }
            | StateConfig::Postgres {
                quotas,
                retention,
                capacities,
                ..
            } => {
                quotas.clear();
                *capacities = crate::state::StateCapacities::default();
                *retention = vec![RetentionRule {
                    storage_id: "storage".into(),
                    prefix_pattern: "revisions/one".into(),
                    seconds: 1,
                }];
            }
            _ => unreachable!(),
        }
        let store = SqliteStore::connect(&config, binding, true, true)
            .await
            .unwrap();
        initialize(&store).await;
        let first = workspace_mutation("notes.txt", None);
        let (applied, object) = publish_workspace(&store, &first, "revisions/one", 100).await;
        assert!(applied);
        assert_eq!(object.expires_at, Some(101));
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(
            transaction
                .object("storage", "revisions/one")
                .await
                .unwrap()
                .unwrap()
                .expires_at,
            None
        );
        assert!(transaction
            .mark_expired_objects(500, None, 100)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            transaction.usage.events, 0,
            "workspace publication must not emit an artifact event"
        );
        let mut replay = first.clone();
        replay.revision = Uuid::new_v4().to_string();
        assert!(transaction
            .finalize_workspace(&replay, &object, Some("text/plain"), 101, 201,)
            .await
            .unwrap());
        assert_eq!(
            transaction
                .workspace_head(OWNER, "notes.txt")
                .await
                .unwrap()
                .unwrap()
                .revision,
            first.revision
        );
        transaction.commit().await.unwrap();

        // Two publications using the same base cannot silently overwrite.
        let second = workspace_mutation("notes.txt", Some(&first.revision));
        let loser = workspace_mutation("notes.txt", Some(&first.revision));
        assert!(
            publish_workspace(&store, &second, "revisions/two", 110)
                .await
                .0
        );
        assert!(
            !publish_workspace(&store, &loser, "revisions/loser", 111)
                .await
                .0
        );
        let mut transaction = store.transaction(false).await.unwrap();
        assert_eq!(
            transaction
                .workspace_head(OWNER, "notes.txt")
                .await
                .unwrap()
                .unwrap()
                .revision,
            second.revision
        );
        assert_eq!(
            transaction
                .object("storage", "revisions/one")
                .await
                .unwrap()
                .unwrap()
                .expires_at,
            Some(210)
        );
        assert_eq!(
            transaction
                .object("storage", "revisions/loser")
                .await
                .unwrap()
                .unwrap()
                .expires_at,
            Some(211)
        );
        assert!(transaction
            .workspace_head(DIGEST, "notes.txt")
            .await
            .unwrap()
            .is_none());
        drop(transaction);

        let deletion = workspace_mutation("notes.txt", Some(&second.revision));
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .delete_workspace(&deletion, 120, 220)
            .await
            .unwrap());
        transaction.commit().await.unwrap();
        let mut replay = deletion.clone();
        replay.revision = Uuid::new_v4().to_string();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .delete_workspace(&replay, 121, 221)
            .await
            .unwrap());
        assert_eq!(
            transaction
                .workspace_head(OWNER, "notes.txt")
                .await
                .unwrap()
                .unwrap()
                .revision,
            deletion.revision
        );
        transaction.commit().await.unwrap();
        // Absence before any creation does not match a deletion tombstone.
        let stale_create = workspace_mutation("notes.txt", None);
        assert!(
            !publish_workspace(&store, &stale_create, "revisions/stale", 122)
                .await
                .0
        );
        let recreate = workspace_mutation("notes.txt", Some(&deletion.revision));
        assert!(
            publish_workspace(&store, &recreate, "revisions/recreated", 123)
                .await
                .0
        );
        let mut delete_again = workspace_mutation("notes.txt", Some(&recreate.revision));
        delete_again.operation_id = deletion.operation_id.clone();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .delete_workspace(&delete_again, 124, 224)
            .await
            .unwrap());
        assert_ne!(
            transaction
                .workspace_head(OWNER, "notes.txt")
                .await
                .unwrap()
                .unwrap()
                .revision,
            deletion.revision
        );
        transaction.commit().await.unwrap();

        // File ancestors and descendants cannot both exist. Tombstones above
        // did not reserve a directory or permanently block a later recreation.
        let parent = workspace_mutation("a", None);
        assert!(
            publish_workspace(&store, &parent, "revisions/parent", 130)
                .await
                .0
        );
        let child = workspace_mutation("a/b", None);
        assert!(
            !publish_workspace(&store, &child, "revisions/child", 131)
                .await
                .0
        );
        let nested = workspace_mutation("c/d", None);
        assert!(
            publish_workspace(&store, &nested, "revisions/nested", 132)
                .await
                .0
        );
        let ancestor = workspace_mutation("c", None);
        assert!(
            !publish_workspace(&store, &ancestor, "revisions/ancestor", 133)
                .await
                .0
        );

        store.pool.close().await;
        let store = SqliteStore::connect(&config, binding, false, true)
            .await
            .unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        let tombstone = transaction
            .workspace_head(OWNER, "notes.txt")
            .await
            .unwrap()
            .unwrap();
        assert!(tombstone.object.is_none());
        assert_eq!(tombstone.revision, delete_again.revision);
        let first_page = transaction
            .workspace_list(OWNER, "", None, 1)
            .await
            .unwrap();
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].path, "a");
        let next_page = transaction
            .workspace_list(OWNER, "", Some("a"), 1)
            .await
            .unwrap();
        assert_eq!(next_page.len(), 1);
        assert_eq!(next_page[0].path, "c/d");
        assert_eq!(
            transaction
                .workspace_list(OWNER, "c", None, 10)
                .await
                .unwrap()[0]
                .path,
            "c/d"
        );
        let exact_page = transaction
            .workspace_list(OWNER, "a", None, 10)
            .await
            .unwrap();
        assert_eq!(exact_page[0].path, "a");
        let deleted_page = transaction
            .workspace_list(OWNER, "notes.txt", None, 10)
            .await
            .unwrap();
        assert_eq!(deleted_page.len(), 1);
        assert!(deleted_page[0].object.is_none());
        let tombstone_page = transaction
            .workspace_list(OWNER, "", Some("c/d"), 1)
            .await
            .unwrap();
        assert_eq!(tombstone_page[0].path, "notes.txt");
        assert!(transaction
            .workspace_list(DIGEST, "", None, 10)
            .await
            .unwrap()
            .is_empty());
        let exported = transaction
            .snapshot_batch(SnapshotKind::WorkspaceHeads, None, 128)
            .await
            .unwrap();
        assert_eq!(exported.len(), 3);
        assert!(exported.windows(2).all(|rows| rows[0].0 < rows[1].0));
        assert!(exported
            .iter()
            .any(|(_, value)| value["path"] == "notes.txt" && value["object"].is_null()));
        drop(transaction);

        let mut transaction = store.transaction(true).await.unwrap();
        let due = transaction
            .mark_expired_objects(1000, None, 100)
            .await
            .unwrap();
        assert_eq!(due.len(), 7);
        // Publication accounting still includes the retired bytes until actual
        // provider deletion has been confirmed by the maintenance caller.
        assert_eq!(transaction.usage.objects, 9);
        for (_, object) in due {
            transaction.finish_deletion(&object).await.unwrap();
        }
        assert_eq!(transaction.usage.objects, 2);
        transaction.commit().await.unwrap();

        // An upload may already be in Publishing when another mutation reuses
        // its operation ID. Even if the request layer rejects that reuse, a
        // durable replay collision must finish accounting for published bytes.
        let base = workspace_mutation("operation-collision", None);
        assert!(
            publish_workspace(&store, &base, "revisions/collision-base", 1100)
                .await
                .0
        );
        let pending = workspace_mutation("operation-collision", Some(&base.revision));
        admit(
            &store,
            &pending.operation_id,
            "revisions/collision-upload",
            3,
        )
        .await
        .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .begin_publication(&pending.operation_id)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        let mut deletion = workspace_mutation("operation-collision", Some(&base.revision));
        deletion.operation_id = pending.operation_id.clone();
        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .delete_workspace(&deletion, 1110, 1210)
            .await
            .unwrap());
        transaction.commit().await.unwrap();

        let mut transaction = store.transaction(true).await.unwrap();
        let published = transaction
            .complete_publication(
                &pending.operation_id,
                Some("exact-version".into()),
                Some("etag".into()),
                1120,
                false,
            )
            .await
            .unwrap();
        assert!(!transaction
            .finalize_workspace(&pending, &published, Some("text/plain"), 1120, 1220)
            .await
            .unwrap());
        let mut receipt = completed_grant("revisions/collision-upload", 1120);
        receipt.data["receipt"] = serde_json::json!({"state":"conflict"});
        transaction
            .put_grant(&pending.operation_id, receipt)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        let mut transaction = store.transaction(true).await.unwrap();
        assert!(transaction
            .reservation(&pending.operation_id)
            .await
            .unwrap()
            .is_none());
        assert!(transaction
            .receipt(&pending.operation_id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            transaction
                .workspace_head(OWNER, "operation-collision")
                .await
                .unwrap()
                .unwrap()
                .revision,
            deletion.revision
        );
        assert_eq!(
            transaction
                .object("storage", "revisions/collision-upload")
                .await
                .unwrap()
                .unwrap()
                .expires_at,
            Some(1220)
        );
        let retired = transaction
            .mark_expired_objects(1220, None, 100)
            .await
            .unwrap();
        assert_eq!(retired.len(), 2);
        for (_, object) in retired {
            transaction.finish_deletion(&object).await.unwrap();
        }
        assert_eq!(transaction.usage.objects, 2);
        transaction.commit().await.unwrap();
        store.pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_transient_budgets_cross_legacy_count_boundary() {
        let root = private_root();
        let config = basic_config(root.path());
        let binding = Uuid::new_v4().to_string();
        verify_configured_transient_limits(config, &binding).await;
    }

    async fn seed_transient_rows(store: &SqliteStore, count: usize) {
        let mut transaction = store.transaction(true).await.unwrap();
        for start in (0..count).step_by(256) {
            let records = (start..(start + 256).min(count))
                .map(|index| {
                    let id = Uuid::from_u128(index as u128 + 1).to_string();
                    let path = format!("transient/{index}");
                    let mut reservation = reservation(&path, 1);
                    reservation.kind = ReservationKind::Download;
                    let mut grant = grant(&path);
                    grant.kind = "download".into();
                    let cursor_id = Uuid::from_u128(index as u128 + 10_000).to_string();
                    let cursor = transient_cursor(OWNER);
                    (id, reservation, grant, cursor_id, cursor)
                })
                .collect::<Vec<_>>();
            let mut reservations = sqlx::QueryBuilder::<Sqlite>::new(
                "INSERT INTO infimount_reservations(id,payload) ",
            );
            reservations.push_values(&records, |mut row, (id, record, _, _, _)| {
                row.push_bind(id).push_bind(Json(record));
            });
            reservations
                .build()
                .execute(transaction.connection().unwrap())
                .await
                .unwrap();
            let mut grants =
                sqlx::QueryBuilder::<Sqlite>::new("INSERT INTO infimount_grants(id,payload) ");
            grants.push_values(&records, |mut row, (id, _, record, _, _)| {
                row.push_bind(id).push_bind(Json(record));
            });
            grants
                .build()
                .execute(transaction.connection().unwrap())
                .await
                .unwrap();
            let mut cursors =
                sqlx::QueryBuilder::<Sqlite>::new("INSERT INTO infimount_cursors(id,payload) ");
            cursors.push_values(&records, |mut row, (_, _, _, id, record)| {
                row.push_bind(id).push_bind(Json(record));
            });
            cursors
                .build()
                .execute(transaction.connection().unwrap())
                .await
                .unwrap();
        }
        let count = i64::try_from(count).unwrap();
        sqlx::query("INSERT INTO infimount_principal_usage(owner,reservation_count,reserved_bytes,cursor_count) VALUES(?1,?2,?2,?2)")
            .bind(OWNER)
            .bind(count)
            .execute(transaction.connection().unwrap())
            .await
            .unwrap();
        transaction.usage.reservations = count;
        transaction.usage.reserved_bytes = count;
        transaction.usage.active_grants = count;
        transaction.usage.cursors = count;
        transaction.commit().await.unwrap();
    }

    fn transient_cursor(owner: &str) -> CursorRecord {
        CursorRecord {
            owner: owner.into(),
            canonical: "/Artifacts/transient".into(),
            revision: 1,
            expires_at: 1000,
            backend: None,
            offset: 0,
        }
    }

    async fn admit_transient_download(
        store: &SqliteStore,
        id: &str,
        owner: &str,
        limits: &Limits,
    ) -> Result<()> {
        let mut transaction = store.transaction(true).await?;
        let mut reservation = reservation("transient/extra", 1);
        reservation.owner = owner.into();
        reservation.kind = ReservationKind::Download;
        let mut grant = grant("transient/extra");
        grant.owner = owner.into();
        grant.kind = "download".into();
        transaction.reserve(id, reservation, limits).await?;
        transaction.put_grant(id, grant).await?;
        transaction.commit().await
    }

    async fn verify_configured_transient_limits(mut config: StateConfig, binding: &str) {
        match &mut config {
            StateConfig::Sqlite {
                quotas,
                retention,
                capacities,
                ..
            }
            | StateConfig::Postgres {
                quotas,
                retention,
                capacities,
                ..
            } => {
                quotas.clear();
                retention.clear();
                *capacities = crate::state::StateCapacities::default();
            }
            _ => unreachable!(),
        }
        let limits = Limits {
            max_grants: 4098,
            max_grants_per_principal: 4097,
            ..Limits::default()
        };
        limits.validate().unwrap();
        let store = SqliteStore::connect(&config, binding, true, false)
            .await
            .unwrap();
        initialize(&store).await;
        // A small bulk fixture exercises the former boundary without thousands
        // of network calls, stage files, or separately committed transactions.
        seed_transient_rows(&store, 4096).await;

        let admitted = Uuid::new_v4().to_string();
        admit_transient_download(&store, &admitted, OWNER, &limits)
            .await
            .unwrap();
        assert_eq!(
            admit_transient_download(&store, &Uuid::new_v4().to_string(), OWNER, &limits).await,
            Err(HostedError::Limit),
            "the configured per-principal reservation budget still applies"
        );
        admit_transient_download(&store, &Uuid::new_v4().to_string(), DIGEST, &limits)
            .await
            .unwrap();
        assert_eq!(
            admit_transient_download(&store, &Uuid::new_v4().to_string(), DIGEST, &limits).await,
            Err(HostedError::Limit),
            "the configured global reservation budget still applies"
        );

        let cursor_id = Uuid::new_v4().to_string();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .insert_cursor(&cursor_id, transient_cursor(OWNER), &limits, 100)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(
            transaction
                .insert_cursor(
                    &Uuid::new_v4().to_string(),
                    transient_cursor(OWNER),
                    &limits,
                    100,
                )
                .await,
            Err(HostedError::Limit),
            "the configured per-principal cursor budget still applies"
        );
        drop(transaction);
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .insert_cursor(
                &Uuid::new_v4().to_string(),
                transient_cursor(DIGEST),
                &limits,
                100,
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(
            transaction
                .insert_cursor(
                    &Uuid::new_v4().to_string(),
                    transient_cursor(DIGEST),
                    &limits,
                    100,
                )
                .await,
            Err(HostedError::Limit),
            "the configured global cursor budget still applies"
        );
        drop(transaction);
        store.pool.close().await;

        let store = SqliteStore::connect(&config, binding, false, false)
            .await
            .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(transaction.usage.reservations, 4098);
        assert_eq!(transaction.usage.active_grants, 4098);
        assert_eq!(transaction.usage.cursors, 4098);
        assert!(transaction.grant(&admitted).await.unwrap().is_some());
        transaction.release_reservation(&admitted).await.unwrap();
        transaction
            .claim_cursor(&cursor_id, OWNER, "/Artifacts/transient", 1, 100)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        // Lower budgets affect only new admission. Existing state remains
        // readable and reclaimable, and releasing capacity permits new work.
        let lowered = Limits {
            max_grants: 1,
            max_grants_per_principal: 1,
            ..Limits::default()
        };
        assert_eq!(
            admit_transient_download(&store, &Uuid::new_v4().to_string(), OWNER, &lowered).await,
            Err(HostedError::Limit)
        );
        admit_transient_download(&store, &Uuid::new_v4().to_string(), OWNER, &limits)
            .await
            .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction
            .insert_cursor(
                &Uuid::new_v4().to_string(),
                transient_cursor(OWNER),
                &limits,
                100,
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        store.pool.close().await;
    }

    fn set_publication_capacity(config: &mut StateConfig, field: usize, value: Option<u64>) {
        let StateConfig::Sqlite { capacities, .. } = config else {
            unreachable!();
        };
        *capacities = StateCapacities::default();
        match field {
            0 => capacities.max_objects = value,
            1 => capacities.max_receipts = value,
            2 => capacities.max_events = value,
            _ => unreachable!(),
        }
    }

    async fn verify_admission_only_capacity(mut config: StateConfig, binding: &str, field: usize) {
        set_publication_capacity(&mut config, field, Some(2));
        let store = SqliteStore::connect(&config, binding, true, true)
            .await
            .unwrap();
        initialize(&store).await;
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let third = Uuid::new_v4().to_string();
        admit(&store, &first, "capacity/first", 1).await.unwrap();
        admit(&store, &second, "capacity/second", 1).await.unwrap();
        assert_eq!(
            admit(&store, &third, "capacity/third", 1).await,
            Err(HostedError::Limit)
        );
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.begin_publication(&first).await.unwrap();
        transaction.commit().await.unwrap();
        publish(&store, &first, "capacity/first", 100)
            .await
            .unwrap();
        let mut transaction = store.transaction(true).await.unwrap();
        transaction.begin_publication(&second).await.unwrap();
        transaction.commit().await.unwrap();
        store.pool.close().await;

        // A lower admission cap must not make reads, an accepted publication,
        // durable events or housekeeping unavailable after restart.
        set_publication_capacity(&mut config, field, Some(1));
        let store = SqliteStore::connect(&config, binding, false, true)
            .await
            .unwrap();
        let mut transaction = store.transaction(false).await.unwrap();
        assert!(transaction
            .object("storage", "capacity/first")
            .await
            .unwrap()
            .is_some());
        assert!(transaction.receipt(&first).await.unwrap().is_some());
        assert_eq!(
            transaction.publishing_candidates(None, 10).await.unwrap(),
            vec![second.clone()]
        );
        transaction.commit().await.unwrap();
        publish(&store, &second, "capacity/second", 100)
            .await
            .unwrap();
        assert_eq!(
            admit(&store, &third, "capacity/third", 1).await,
            Err(HostedError::Limit)
        );
        let mut transaction = store.transaction(true).await.unwrap();
        assert_eq!(transaction.usage.objects, 2);
        assert_eq!(transaction.usage.receipts, 2);
        assert_eq!(transaction.usage.completed_grants, 2);
        assert_eq!(transaction.usage.events, 2);
        for _ in 0..2 {
            let lease = Uuid::new_v4().to_string();
            let event = transaction
                .lease_event(100, &lease, 30, 3)
                .await
                .unwrap()
                .payload
                .unwrap();
            assert!(transaction
                .acknowledge_event(&event.event_id, &lease, true, 100, 3, 1)
                .await
                .unwrap());
        }
        transaction.prune(100 + RECEIPT_SECONDS, 10).await.unwrap();
        assert_eq!(transaction.usage.receipts, 0);
        assert_eq!(transaction.usage.completed_grants, 0);
        assert_eq!(transaction.usage.events, 0);
        transaction.commit().await.unwrap();
        store.pool.close().await;

        set_publication_capacity(&mut config, field, None);
        let store = SqliteStore::connect(&config, binding, false, true)
            .await
            .unwrap();
        admit(&store, &third, "capacity/third", 1).await.unwrap();
        store.pool.close().await;
    }

    async fn seed_history(store: &SqliteStore, objects: usize, receipts: usize) {
        let mut transaction = store.transaction(true).await.unwrap();
        for start in (0..objects).step_by(500) {
            let records = (start..(start + 500).min(objects))
                .map(|index| {
                    let id = Uuid::new_v4().to_string();
                    let path = format!("history/{index}");
                    let object = CommittedObject {
                        publication_id: id.clone(),
                        owner: OWNER.into(),
                        storage_id: "storage".into(),
                        path: path.clone(),
                        size_bytes: 1,
                        sha256: DIGEST.into(),
                        committed_at: 100,
                        expires_at: None,
                        version: Some("version".into()),
                        etag: None,
                        delete_pending: false,
                    };
                    (index, object_key("storage", &path), id, path, object)
                })
                .collect::<Vec<_>>();
            let mut claims = sqlx::QueryBuilder::<Sqlite>::new(
                "INSERT INTO infimount_target_claims(object_key,publication_id) ",
            );
            claims.push_values(&records, |mut row, (_, key, id, _, _)| {
                row.push_bind(key).push_bind(id);
            });
            claims
                .build()
                .execute(transaction.connection().unwrap())
                .await
                .unwrap();
            let mut inserts = sqlx::QueryBuilder::<Sqlite>::new(
                "INSERT INTO infimount_objects(object_key,payload) ",
            );
            inserts.push_values(&records, |mut row, (_, key, _, _, object)| {
                row.push_bind(key).push_bind(Json(object));
            });
            inserts
                .build()
                .execute(transaction.connection().unwrap())
                .await
                .unwrap();
            for (index, key, id, path, _) in records {
                if index < receipts {
                    let receipt = PublicationReceipt {
                        owner: OWNER.into(),
                        object_key: key,
                        size_bytes: 1,
                        sha256: DIGEST.into(),
                        committed_at: 100,
                        expires_at: 100 + RECEIPT_SECONDS,
                    };
                    insert_record(
                        transaction.connection().unwrap(),
                        "INSERT INTO infimount_receipts(id,payload) VALUES(?1,?2)",
                        &id,
                        &receipt,
                    )
                    .await
                    .unwrap();
                    transaction
                        .put_grant(&id, completed_grant(&path, 100))
                        .await
                        .unwrap();
                }
            }
        }
        transaction.usage.objects = objects as i64;
        transaction.usage.receipts = receipts as i64;
        transaction.commit().await.unwrap();
        sqlx::raw_sql("ANALYZE infimount_objects")
            .execute(&store.pool)
            .await
            .unwrap();
    }
}
