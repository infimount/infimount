//! Typed metadata transactions shared by filesystem, SQLite and PostgreSQL.
//!
//! The filesystem backend retains its bounded snapshot format. Production
//! callers use this interface so PostgreSQL never needs to materialize that
//! snapshot for an ordinary transfer, listing, readiness check or maintenance.
use std::collections::BTreeSet;

use super::{WorkspaceHead, WorkspaceMutation};
use crate::config::Limits;
use crate::error::{HostedError, Result};

use super::{
    object_key, CommittedObject, CursorKey, CursorRecord, GrantRecord, PublicationReceipt,
    PublishEvent, ReservationPhase, ReservationRecord, StateTransaction,
};

#[derive(Clone)]
pub struct StoreMetadata {
    pub initialized: bool,
    pub fingerprint: String,
    pub cursor_key: CursorKey,
}

pub struct EventLease {
    pub payload: Option<PublishEvent>,
    pub changed: bool,
}

pub enum StoreTransaction {
    Filesystem(StateTransaction),
    Postgres(super::postgres::PgTransaction),
    Sqlite(super::sqlite::SqliteTransaction),
}

impl StoreTransaction {
    pub async fn workspace_head(
        &mut self,
        scope_key: &str,
        path: &str,
    ) -> Result<Option<WorkspaceHead>> {
        match self {
            Self::Filesystem(_) => Err(HostedError::Unsupported),
            Self::Postgres(tx) => tx.workspace_head(scope_key, path).await,
            Self::Sqlite(tx) => tx.workspace_head(scope_key, path).await,
        }
    }

    pub async fn workspace_list(
        &mut self,
        scope_key: &str,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkspaceHead>> {
        match self {
            Self::Filesystem(_) => Err(HostedError::Unsupported),
            Self::Postgres(tx) => tx.workspace_list(scope_key, prefix, after, limit).await,
            Self::Sqlite(tx) => tx.workspace_list(scope_key, prefix, after, limit).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finalize_workspace(
        &mut self,
        mutation: &WorkspaceMutation,
        published: &CommittedObject,
        content_type: Option<&str>,
        now: u64,
        retire_at: u64,
    ) -> Result<bool> {
        match self {
            Self::Filesystem(_) => Err(HostedError::Unsupported),
            Self::Postgres(tx) => {
                tx.finalize_workspace(mutation, published, content_type, now, retire_at)
                    .await
            }
            Self::Sqlite(tx) => {
                tx.finalize_workspace(mutation, published, content_type, now, retire_at)
                    .await
            }
        }
    }

    pub async fn delete_workspace(
        &mut self,
        mutation: &WorkspaceMutation,
        now: u64,
        retire_at: u64,
    ) -> Result<bool> {
        match self {
            Self::Filesystem(_) => Err(HostedError::Unsupported),
            Self::Postgres(tx) => tx.delete_workspace(mutation, now, retire_at).await,
            Self::Sqlite(tx) => tx.delete_workspace(mutation, now, retire_at).await,
        }
    }

    pub async fn metadata(&mut self) -> Result<StoreMetadata> {
        match self {
            Self::Filesystem(tx) => Ok(StoreMetadata {
                initialized: tx.document.initialized,
                fingerprint: tx.document.fingerprint.clone(),
                cursor_key: tx.document.cursor_key.clone(),
            }),
            Self::Postgres(tx) => tx.metadata().await,
            Self::Sqlite(tx) => tx.metadata().await,
        }
    }

    pub async fn initialize(&mut self, fingerprint: &str) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                if tx.document.initialized || !super::valid_hash(fingerprint) {
                    return Err(HostedError::Conflict);
                }
                tx.document.fingerprint = fingerprint.into();
                tx.document.initialized = true;
                Ok(())
            }
            Self::Postgres(tx) => tx.initialize(fingerprint).await,
            Self::Sqlite(tx) => tx.initialize(fingerprint).await,
        }
    }

    pub async fn set_fingerprint(&mut self, fingerprint: &str) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                if !super::valid_hash(fingerprint) {
                    return Err(HostedError::InvalidRequest);
                }
                tx.document.fingerprint = fingerprint.into();
                Ok(())
            }
            Self::Postgres(tx) => tx.set_fingerprint(fingerprint).await,
            Self::Sqlite(tx) => tx.set_fingerprint(fingerprint).await,
        }
    }

    pub async fn grant(&mut self, id: &str) -> Result<Option<GrantRecord>> {
        match self {
            Self::Filesystem(tx) => Ok(tx.document.grants.get(id).cloned()),
            Self::Postgres(tx) => tx.grant(id).await,
            Self::Sqlite(tx) => tx.grant(id).await,
        }
    }

    pub async fn reservation(&mut self, id: &str) -> Result<Option<ReservationRecord>> {
        match self {
            Self::Filesystem(tx) => Ok(tx.document.reservations.get(id).cloned()),
            Self::Postgres(tx) => tx.reservation(id).await,
            Self::Sqlite(tx) => tx.reservation(id).await,
        }
    }

    pub async fn receipt(&mut self, id: &str) -> Result<Option<PublicationReceipt>> {
        match self {
            Self::Filesystem(tx) => Ok(tx.document.receipts.get(id).cloned()),
            Self::Postgres(tx) => tx.receipt(id).await,
            Self::Sqlite(tx) => tx.receipt(id).await,
        }
    }

    pub async fn object(
        &mut self,
        storage_id: &str,
        path: &str,
    ) -> Result<Option<CommittedObject>> {
        match self {
            Self::Filesystem(tx) => Ok(tx
                .document
                .objects
                .get(&object_key(storage_id, path))
                .cloned()),
            Self::Postgres(tx) => tx.object(storage_id, path).await,
            Self::Sqlite(tx) => tx.object(storage_id, path).await,
        }
    }

    pub async fn put_grant(&mut self, id: &str, grant: GrantRecord) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                super::validate_id(id)?;
                tx.document.grants.insert(id.into(), grant);
                Ok(())
            }
            Self::Postgres(tx) => tx.put_grant(id, grant).await,
            Self::Sqlite(tx) => tx.put_grant(id, grant).await,
        }
    }

    pub async fn update_reservation_digest(&mut self, id: &str, sha256: &str) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                if !super::valid_hash(sha256) {
                    return Err(HostedError::InvalidRequest);
                }
                tx.document
                    .reservations
                    .get_mut(id)
                    .ok_or(HostedError::NotFound)?
                    .sha256 = sha256.into();
                Ok(())
            }
            Self::Postgres(tx) => tx.update_reservation_digest(id, sha256).await,
            Self::Sqlite(tx) => tx.update_reservation_digest(id, sha256).await,
        }
    }

    pub async fn reserve(
        &mut self,
        id: &str,
        record: ReservationRecord,
        limits: &Limits,
    ) -> Result<()> {
        match self {
            Self::Filesystem(tx) => tx.reserve(id, record, limits),
            Self::Postgres(tx) => tx.reserve(id, record, limits).await,
            Self::Sqlite(tx) => tx.reserve(id, record, limits).await,
        }
    }

    pub async fn begin_publication(&mut self, id: &str) -> Result<()> {
        match self {
            Self::Filesystem(tx) => tx.begin_publication(id),
            Self::Postgres(tx) => tx.begin_publication(id).await,
            Self::Sqlite(tx) => tx.begin_publication(id).await,
        }
    }

    pub async fn complete_publication(
        &mut self,
        id: &str,
        version: Option<String>,
        etag: Option<String>,
        now: u64,
        emit_event: bool,
    ) -> Result<CommittedObject> {
        match self {
            Self::Filesystem(tx) => tx.complete_publication(id, version, etag, now, emit_event),
            Self::Postgres(tx) => {
                tx.complete_publication(id, version, etag, now, emit_event)
                    .await
            }
            Self::Sqlite(tx) => {
                tx.complete_publication(id, version, etag, now, emit_event)
                    .await
            }
        }
    }

    pub async fn release_reservation(&mut self, id: &str) -> Result<()> {
        match self {
            Self::Filesystem(tx) => tx.release_reservation(id),
            Self::Postgres(tx) => tx.release_reservation(id).await,
            Self::Sqlite(tx) => tx.release_reservation(id).await,
        }
    }

    pub async fn finish_deletion(&mut self, object: &CommittedObject) -> Result<()> {
        match self {
            Self::Filesystem(tx) => tx.finish_deletion(object),
            Self::Postgres(tx) => tx.finish_deletion(object).await,
            Self::Sqlite(tx) => tx.finish_deletion(object).await,
        }
    }

    /// Return the logical retention deadline, refusing expired or deleting data.
    pub async fn ensure_object_live(
        &mut self,
        storage_id: &str,
        path: &str,
        now: u64,
    ) -> Result<Option<u64>> {
        match self {
            Self::Filesystem(tx) => {
                tx.ensure_object_live(storage_id, path, now)?;
                Ok(tx
                    .document
                    .objects
                    .get(&object_key(storage_id, path))
                    .and_then(|object| object.expires_at))
            }
            Self::Postgres(tx) => tx.ensure_object_live(storage_id, path, now).await,
            Self::Sqlite(tx) => tx.ensure_object_live(storage_id, path, now).await,
        }
    }

    pub async fn hidden_paths(
        &mut self,
        storage_id: &str,
        paths: &[String],
        now: u64,
    ) -> Result<BTreeSet<String>> {
        match self {
            Self::Filesystem(tx) => Ok(paths
                .iter()
                .filter(|path| tx.ensure_object_live(storage_id, path, now).is_err())
                .cloned()
                .collect()),
            Self::Postgres(tx) => tx.hidden_paths(storage_id, paths, now).await,
            Self::Sqlite(tx) => tx.hidden_paths(storage_id, paths, now).await,
        }
    }

    pub async fn claim_cursor(
        &mut self,
        id: &str,
        owner: &str,
        canonical: &str,
        revision: u64,
        now: u64,
    ) -> Result<CursorRecord> {
        match self {
            Self::Filesystem(tx) => {
                tx.document
                    .cursors
                    .retain(|_, cursor| cursor.expires_at > now);
                let cursor = tx.document.cursors.get(id).ok_or(HostedError::NotFound)?;
                if cursor.owner != owner
                    || cursor.canonical != canonical
                    || cursor.revision != revision
                {
                    return Err(HostedError::NotFound);
                }
                tx.document.cursors.remove(id).ok_or(HostedError::NotFound)
            }
            Self::Postgres(tx) => tx.claim_cursor(id, owner, canonical, revision, now).await,
            Self::Sqlite(tx) => tx.claim_cursor(id, owner, canonical, revision, now).await,
        }
    }

    pub async fn insert_cursor(
        &mut self,
        id: &str,
        cursor: CursorRecord,
        limits: &Limits,
        now: u64,
    ) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                super::validate_id(id)?;
                tx.document
                    .cursors
                    .retain(|_, cursor| cursor.expires_at > now);
                if tx.document.cursors.len() >= limits.max_grants
                    || tx
                        .document
                        .cursors
                        .values()
                        .filter(|old| old.owner == cursor.owner)
                        .count()
                        >= limits.max_grants_per_principal
                {
                    return Err(HostedError::Limit);
                }
                if tx.document.cursors.contains_key(id) {
                    return Err(HostedError::Conflict);
                }
                tx.document.cursors.insert(id.into(), cursor);
                Ok(())
            }
            Self::Postgres(tx) => tx.insert_cursor(id, cursor, limits, now).await,
            Self::Sqlite(tx) => tx.insert_cursor(id, cursor, limits, now).await,
        }
    }

    /// Prune only terminal metadata. Reservation release still requires a
    /// successful local stage claim and removal by the transfer coordinator.
    pub async fn prune(&mut self, now: u64, batch: usize) -> Result<()> {
        match self {
            Self::Filesystem(tx) => {
                // Legacy collections retain their existing fixed bounds and
                // snapshot semantics. The database uses indexed bounded deletes.
                let _ = tx.prune(now);
                Ok(())
            }
            Self::Postgres(tx) => tx.prune(now, batch).await,
            Self::Sqlite(tx) => tx.prune(now, batch).await,
        }
    }

    pub async fn reclaim_candidates(
        &mut self,
        now: u64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        match self {
            Self::Filesystem(tx) => {
                let ids = tx
                    .document
                    .reservations
                    .iter()
                    .filter(|(id, reservation)| {
                        reservation.phase == ReservationPhase::Reserved
                            && (reservation.expires_at <= now
                                || tx.document.grants.get(*id).is_some_and(|grant| {
                                    let status = grant
                                        .data
                                        .get("status")
                                        .and_then(serde_json::Value::as_str);
                                    status == Some("discarding")
                                        || (grant.kind == "download"
                                            && matches!(status, Some("preparing" | "claimed")))
                                }))
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                Ok(round_robin(ids, after, limit))
            }
            Self::Postgres(tx) => tx.reclaim_candidates(now, after, limit).await,
            Self::Sqlite(tx) => tx.reclaim_candidates(now, after, limit).await,
        }
    }

    pub async fn publishing_candidates(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        match self {
            Self::Filesystem(tx) => {
                let ids = tx
                    .document
                    .reservations
                    .iter()
                    .filter(|(_, record)| record.phase == ReservationPhase::Publishing)
                    .map(|(id, _)| id.clone())
                    .collect();
                Ok(round_robin(ids, after, limit))
            }
            Self::Postgres(tx) => tx.publishing_candidates(after, limit).await,
            Self::Sqlite(tx) => tx.publishing_candidates(after, limit).await,
        }
    }

    pub async fn mark_expired_objects(
        &mut self,
        now: u64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, CommittedObject)>> {
        match self {
            Self::Filesystem(tx) => {
                let keys = tx
                    .document
                    .objects
                    .iter()
                    .filter(|(_, object)| {
                        object.delete_pending
                            || object.expires_at.is_some_and(|expires| expires <= now)
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                Ok(round_robin(keys, after, limit)
                    .into_iter()
                    .map(|key| {
                        let object = tx
                            .document
                            .objects
                            .get_mut(&key)
                            .expect("selected object exists under the transaction lock");
                        object.delete_pending = true;
                        (key, object.clone())
                    })
                    .collect())
            }
            Self::Postgres(tx) => tx.mark_expired_objects(now, after, limit).await,
            Self::Sqlite(tx) => tx.mark_expired_objects(now, after, limit).await,
        }
    }

    pub async fn reserved_ids(&mut self, ids: &[String]) -> Result<BTreeSet<String>> {
        match self {
            Self::Filesystem(tx) => Ok(ids
                .iter()
                .filter(|id| tx.document.reservations.contains_key(*id))
                .cloned()
                .collect()),
            Self::Postgres(tx) => tx.reserved_ids(ids).await,
            Self::Sqlite(tx) => tx.reserved_ids(ids).await,
        }
    }

    pub async fn lease_event(
        &mut self,
        now: u64,
        lease_id: &str,
        lease_seconds: u64,
        max_attempts: u32,
    ) -> Result<EventLease> {
        match self {
            Self::Filesystem(tx) => {
                let mut changed = false;
                for event in tx.document.events.values_mut() {
                    if event.delivered_at.is_none()
                        && event.failed_at.is_none()
                        && event.leased_until <= now
                        && event.attempts >= max_attempts
                    {
                        event.failed_at = Some(now);
                        event.lease_id = None;
                        changed = true;
                        tracing::warn!(operation = "publish_notification", event_id = %event.payload.event_id,
                            result = "exhausted", "notification attempts exhausted");
                    }
                }
                let selected = tx.document.events.values_mut().find(|event| {
                    event.delivered_at.is_none()
                        && event.failed_at.is_none()
                        && event.leased_until <= now
                        && event.next_attempt_at <= now
                        && event.attempts < max_attempts
                });
                let payload = selected.map(|event| {
                    event.attempts += 1;
                    event.lease_id = Some(lease_id.into());
                    event.leased_until = now.saturating_add(lease_seconds);
                    changed = true;
                    event.payload.clone()
                });
                Ok(EventLease { payload, changed })
            }
            Self::Postgres(tx) => {
                tx.lease_event(now, lease_id, lease_seconds, max_attempts)
                    .await
            }
            Self::Sqlite(tx) => {
                tx.lease_event(now, lease_id, lease_seconds, max_attempts)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn acknowledge_event(
        &mut self,
        event_id: &str,
        lease_id: &str,
        delivered: bool,
        observed_at: u64,
        max_attempts: u32,
        retry_seconds: u64,
    ) -> Result<bool> {
        match self {
            Self::Filesystem(tx) => {
                let Some(event) = tx.document.events.get_mut(event_id) else {
                    return Ok(false);
                };
                if delivered || event.delivered_at.is_some() {
                    event.delivered_at.get_or_insert(observed_at);
                    event.failed_at = None;
                    event.lease_id = None;
                    event.leased_until = 0;
                    return Ok(true);
                }
                if event.lease_id.as_deref() != Some(lease_id) {
                    return Ok(false);
                }
                event.lease_id = None;
                event.leased_until = 0;
                if event.attempts >= max_attempts {
                    event.failed_at = Some(observed_at);
                    tracing::warn!(operation = "publish_notification", event_id = %event.payload.event_id,
                        result = "exhausted", "notification attempts exhausted");
                } else {
                    let multiplier = 1_u64
                        .checked_shl(event.attempts.saturating_sub(1))
                        .unwrap_or(u64::MAX);
                    event.next_attempt_at = observed_at
                        .saturating_add(retry_seconds.saturating_mul(multiplier).min(300));
                }
                Ok(true)
            }
            Self::Postgres(tx) => {
                tx.acknowledge_event(
                    event_id,
                    lease_id,
                    delivered,
                    observed_at,
                    max_attempts,
                    retry_seconds,
                )
                .await
            }
            Self::Sqlite(tx) => {
                tx.acknowledge_event(
                    event_id,
                    lease_id,
                    delivered,
                    observed_at,
                    max_attempts,
                    retry_seconds,
                )
                .await
            }
        }
    }

    pub async fn commit(&mut self) -> Result<()> {
        match self {
            Self::Filesystem(tx) => tx.commit(),
            Self::Postgres(tx) => tx.commit().await,
            Self::Sqlite(tx) => tx.commit().await,
        }
    }
}

fn round_robin(mut ids: Vec<String>, after: Option<&str>, limit: usize) -> Vec<String> {
    if let Some(after) = after {
        let offset = ids.partition_point(|id| id.as_str() <= after);
        ids.rotate_left(offset);
    }
    ids.truncate(limit);
    ids
}
