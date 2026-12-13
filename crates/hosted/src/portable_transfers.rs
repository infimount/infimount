//! Workspace transfers whose acknowledged bytes survive loss of any replica.
//!
//! Scratch files are disposable. A PUT is acknowledged only after its exact
//! bytes exist at the immutable, server-generated provider revision and Ready
//! is committed to PostgreSQL. Completion changes only SQL metadata. Abort and
//! expiry commit a terminal state before fencing provider writers, and release
//! accounting only after that permanent fence has been installed.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use futures::StreamExt;
use infimount_core::hosted_io::StagedFile;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit::{ActingFor, Context as AuditContext};
use crate::auth::Principal;
use crate::error::{HostedError, Result};
use crate::state::{
    object_key, CommittedObject, GrantRecord, PublicationReceipt, ReservationKind,
    ReservationPhase, ReservationRecord, SharedState, StateStore, StoreTransaction,
    WorkspaceMutation, MAX_PROVIDER_REFERENCE_BYTES,
};
use crate::storage::{map_core, validate_content_type, ObjectIdentity, StoragePlane};
use crate::workspace_auth::{validate_revision, WorkspaceOperation, WorkspaceScope};

const PROTOCOL: &str = "portable_workspace_v1";
// This bounds work in one maintenance turn, not admitted transfers or objects.
const MAINTENANCE_BATCH: usize = 128;

#[derive(Clone)]
pub(crate) struct PortableTransfers {
    storage: Arc<StoragePlane>,
    state: SharedState,
    reclaim_cursor: Arc<Mutex<Option<String>>>,
    retention_cursor: Arc<Mutex<Option<String>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Created,
    Uploading,
    Ready,
    Discarding,
    Committed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferData {
    protocol: String,
    audit_identity: AuditIdentity,
    size: u64,
    sha256: String,
    content_type: Option<String>,
    status: Status,
    identity: Option<ObjectIdentity>,
    receipt: Option<Value>,
    workspace: WorkspaceTransfer,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceTransfer {
    scope: WorkspaceScope,
    mutation: WorkspaceMutation,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditIdentity {
    issuer: String,
    subject: String,
    tenant: String,
    client_id: String,
}

impl AuditIdentity {
    fn from_principal(principal: &Principal) -> Self {
        Self {
            issuer: principal.issuer.clone(),
            subject: principal.subject.clone(),
            tenant: principal.tenant.clone(),
            client_id: principal.client_id.clone(),
        }
    }

    fn owner_key(&self) -> String {
        // This reconstruction has no authority. It only checks stored audit
        // identity against the cryptographic owner key in the grant ledger.
        Principal {
            issuer: self.issuer.clone(),
            subject: self.subject.clone(),
            tenant: self.tenant.clone(),
            client_id: self.client_id.clone(),
            scopes: Default::default(),
            expires_at: 0,
        }
        .owner_key()
    }
}

struct OperationAudit {
    principal: Principal,
    acting_for: Option<ActingFor>,
    path: String,
    operation: &'static str,
    finished: bool,
}

impl OperationAudit {
    fn new(principal: &Principal, grant: &GrantRecord, operation: &'static str) -> Result<Self> {
        Ok(Self {
            principal: principal.clone(),
            acting_for: attribution(grant)?,
            path: grant.canonical.clone(),
            operation,
            finished: false,
        })
    }

    fn finish(&mut self, result: Result<()>, bytes: u64) {
        if !self.finished {
            self.finished = true;
            AuditContext::new(&self.principal, self.acting_for.as_ref()).record(
                self.operation,
                result,
                Some(&self.path),
                bytes,
            );
        }
    }
}

impl Drop for OperationAudit {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(Err(HostedError::Unavailable), 0);
        }
    }
}

impl PortableTransfers {
    pub(crate) fn new(storage: Arc<StoragePlane>, state: SharedState) -> Self {
        Self {
            storage,
            state,
            reclaim_cursor: Arc::new(Mutex::new(None)),
            retention_cursor: Arc::new(Mutex::new(None)),
        }
    }

    async fn owned(
        &self,
        tx: &mut StoreTransaction,
        principal: &Principal,
        id: &str,
    ) -> Result<(GrantRecord, TransferData)> {
        principal.ensure_live()?;
        if validate_revision(id).is_err() {
            return Err(HostedError::NotFound);
        }
        let grant = tx.grant(id).await?.ok_or(HostedError::NotFound)?;
        if grant.owner != principal.owner_key() || grant.expires_at <= crate::now_epoch_seconds() {
            return Err(HostedError::NotFound);
        }
        let data = self.validate_pair(tx, id, &grant).await?;
        Ok((grant, data))
    }

    async fn validate_pair(
        &self,
        tx: &mut StoreTransaction,
        id: &str,
        grant: &GrantRecord,
    ) -> Result<TransferData> {
        let data = decode(grant)?;
        let (reservation, receipt) = if grant.kind == "completed" {
            (None, tx.receipt(id).await?)
        } else {
            (tx.reservation(id).await?, None)
        };
        validate_pair(
            self.storage.config(),
            id,
            grant,
            &data,
            reservation.as_ref(),
            receipt.as_ref(),
        )?;
        Ok(data)
    }

    fn authorize_grant(
        &self,
        principal: &Principal,
        grant: &GrantRecord,
        data: &TransferData,
    ) -> Result<crate::storage::AuthorizedObject> {
        let object = self.storage.authorize_workspace(
            principal,
            &data.workspace.scope,
            &data.workspace.mutation.revision,
            WorkspaceOperation::Write,
        )?;
        if object.canonical != grant.canonical {
            return Err(HostedError::Unavailable);
        }
        Ok(object)
    }

    pub(crate) async fn resolve_attribution(
        &self,
        principal: &Principal,
        id: &str,
        requested: Option<&ActingFor>,
        output: &mut Option<ActingFor>,
    ) -> Result<()> {
        *output = None;
        let mut tx = self.state.read_transaction().await?;
        let (grant, _) = self.owned(&mut tx, principal, id).await?;
        *output = attribution(&grant)?;
        if requested.is_some() && requested != output.as_ref() {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) async fn ensure_workspace_scope(
        &self,
        principal: &Principal,
        scope: &WorkspaceScope,
        id: &str,
    ) -> Result<()> {
        let mut tx = self.state.read_transaction().await?;
        let (grant, data) = self.owned(&mut tx, principal, id).await?;
        if &data.workspace.scope != scope {
            return Err(HostedError::NotFound);
        }
        self.authorize_grant(principal, &grant, &data)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_workspace_upload(
        &self,
        context: AuditContext<'_>,
        scope: &WorkspaceScope,
        path: &str,
        expected_revision: Option<&str>,
        operation_id: &str,
        size: u64,
        sha256: &str,
        content_type: Option<&str>,
        display_name: Option<&str>,
        expires_at: u64,
    ) -> Result<Value> {
        validate_revision(operation_id)?;
        if let Some(expected) = expected_revision {
            validate_revision(expected)?;
        }
        let path = scope.validate_file_path(path)?;
        scope.validate_upload(&path, expected_revision, display_name)?;
        validate_content_type(content_type)?;
        if !valid_digest(sha256) {
            return Err(HostedError::InvalidRequest);
        }
        let config = self
            .storage
            .config()
            .workspace
            .as_ref()
            .ok_or(HostedError::NotFound)?;
        crate::workspace_auth::authorize(
            config,
            context.principal,
            scope,
            WorkspaceOperation::Write,
        )?;
        let mut tx = self.state.transaction().await?;
        if tx.grant(operation_id).await?.is_some() {
            let (grant, data) = self.owned(&mut tx, context.principal, operation_id).await?;
            if &data.workspace.scope != scope
                || data.workspace.mutation.path != path
                || data.workspace.mutation.expected_revision.as_deref() != expected_revision
                || data.workspace.mutation.operation_id != operation_id
                || data.workspace.mutation.display_name.as_deref() != display_name
                || data.size != size
                || data.sha256 != sha256
                || data.content_type.as_deref() != content_type
            {
                return Err(HostedError::Conflict);
            }
            self.authorize_grant(context.principal, &grant, &data)?;
            if grant.kind == "completed" {
                return completed_response(&data);
            }
            if data.status == Status::Discarding {
                return Err(HostedError::Conflict);
            }
            return Ok(upload_response(
                self.storage.config().public_url.as_str(),
                operation_id,
                &grant,
                &data,
            ));
        }
        if tx.receipt(operation_id).await?.is_some() {
            return Err(HostedError::Conflict);
        }
        let scope_key = scope.scope_key();
        let head = tx.workspace_head(&scope_key, &path).await?;
        if head.as_ref().map(|head| head.revision.as_str()) != expected_revision {
            return Err(HostedError::Conflict);
        }
        if let Some(head) = &head {
            self.storage.authorize_workspace(
                context.principal,
                scope,
                &head.revision,
                WorkspaceOperation::Write,
            )?;
        }
        let mutation = WorkspaceMutation {
            scope_key,
            path,
            expected_revision: expected_revision.map(str::to_owned),
            revision: Uuid::new_v4().to_string(),
            operation_id: operation_id.to_owned(),
            display_name: display_name.map(str::to_owned),
        };
        let object = self.storage.authorize_workspace(
            context.principal,
            scope,
            &mutation.revision,
            WorkspaceOperation::Write,
        )?;
        StoragePlane::check_content_type(&object, content_type)?;
        let publication_head = mutation.validate_publication_metadata(
            &object.storage.record.id,
            &object.relative,
            size,
            sha256,
            content_type,
        )?;
        let data = TransferData {
            protocol: PROTOCOL.to_owned(),
            audit_identity: AuditIdentity::from_principal(context.principal),
            size,
            sha256: sha256.to_owned(),
            content_type: content_type.map(str::to_owned),
            status: Status::Created,
            identity: None,
            receipt: None,
            workspace: WorkspaceTransfer {
                scope: scope.clone(),
                mutation,
            },
        };
        let grant = GrantRecord {
            owner: context.principal.owner_key(),
            canonical: object.canonical,
            acting_for: context.acting_for.map(|value| value.as_str().to_owned()),
            expires_at,
            kind: "upload".into(),
            data: encode(&data)?,
        };
        publication_head.validate_completed_grant_metadata(&grant, true)?;
        tx.reserve(
            operation_id,
            ReservationRecord {
                kind: ReservationKind::Upload,
                owner: context.principal.owner_key(),
                storage_id: object.storage.record.id.clone(),
                path: object.relative,
                size_bytes: size,
                sha256: sha256.to_owned(),
                expires_at,
                phase: ReservationPhase::Reserved,
            },
            &self.storage.config().limits,
        )
        .await?;
        tx.put_grant(operation_id, grant.clone()).await?;
        tx.commit().await?;
        Ok(upload_response(
            self.storage.config().public_url.as_str(),
            operation_id,
            &grant,
            &data,
        ))
    }

    pub(crate) async fn upload(
        &self,
        principal: &Principal,
        id: &str,
        body: Body,
    ) -> Result<Value> {
        let mut tx = self.state.transaction().await?;
        let (mut grant, mut data) = self.owned(&mut tx, principal, id).await?;
        let mut audit = OperationAudit::new(principal, &grant, "artifact_upload")?;
        let result = async {
            let object = self.authorize_grant(principal, &grant, &data)?;
            require_writable_generation(&data, &data)?;
            if data.status == Status::Ready {
                return Ok(ready_response(id, &data));
            }
            data.status = Status::Uploading;
            grant.data = encode(&data)?;
            tx.put_grant(id, grant.clone()).await?;
            tx.commit().await?;
            drop(tx);

            let mut stage = StagedFile::temporary(data.size).map_err(map_core)?;
            stage.set_resource_retention(crate::transport::current_resource_lease());
            let mut received = 0_u64;
            let mut stream = body.into_data_stream();
            while let Some(frame) = stream.next().await {
                principal.ensure_live()?;
                if crate::now_epoch_seconds() >= grant.expires_at {
                    return Err(HostedError::NotFound);
                }
                self.authorize_grant(principal, &grant, &data)?;
                let bytes = frame.map_err(|_| HostedError::InvalidRequest)?;
                received = received
                    .checked_add(bytes.len() as u64)
                    .ok_or(HostedError::Limit)?;
                if received > data.size {
                    return Err(HostedError::Limit);
                }
                stage.write_chunk(&bytes).await.map_err(map_core)?;
            }
            if received != data.size {
                return Err(HostedError::Conflict);
            }
            stage.finish(None).await.map_err(map_core)?;
            if stage.sha256() != Some(data.sha256.as_str()) {
                return Err(HostedError::Conflict);
            }
            self.authorize_grant(principal, &grant, &data)?;
            let published = self
                .storage
                .publish_managed_intent(
                    &object.storage.record.id,
                    &object.relative,
                    &mut stage,
                    data.content_type.as_deref(),
                )
                .await;
            if let Err(error) = published {
                if error != HostedError::Conflict {
                    return Err(error);
                }
            }
            // A retry or concurrent identical PUT may have won create-only.
            // Pin and hash that exact revision before accepting it as Ready.
            let identity = self
                .storage
                .managed_verify(
                    &object.storage.record.id,
                    &object.relative,
                    data.size,
                    &data.sha256,
                )
                .await?
                .ok_or(HostedError::Unavailable)?;
            require_durable_identity(&identity, data.size)?;

            let mut tx = self.state.transaction().await?;
            let (mut current_grant, mut current) = self.owned(&mut tx, principal, id).await?;
            self.authorize_grant(principal, &current_grant, &current)?;
            require_writable_generation(&current, &data)?;
            if current.status == Status::Ready {
                return Ok(ready_response(id, &current));
            }
            current.status = Status::Ready;
            current.identity = Some(identity);
            current_grant.data = encode(&current)?;
            tx.put_grant(id, current_grant).await?;
            tx.commit().await?;
            Ok(ready_response(id, &current))
        }
        .await;
        audit.finish(
            result.as_ref().map(|_| ()).map_err(|error| *error),
            result
                .as_ref()
                .ok()
                .and_then(|value| value["received_bytes"].as_u64())
                .unwrap_or(0),
        );
        result
    }

    pub(crate) async fn complete(&self, principal: &Principal, id: &str) -> Result<Value> {
        let mut tx = self.state.transaction().await?;
        let (mut grant, mut data) = self.owned(&mut tx, principal, id).await?;
        let mut audit = OperationAudit::new(principal, &grant, "artifact_commit")?;
        let result = async {
            self.authorize_grant(principal, &grant, &data)?;
            if grant.kind == "completed" {
                return completed_response(&data);
            }
            if data.status != Status::Ready {
                return Err(HostedError::Conflict);
            }
            let identity = data.identity.as_ref().ok_or(HostedError::Unavailable)?;
            require_durable_identity(identity, data.size)?;
            // There is no provider I/O and no separately committed Publishing
            // state in this transaction. Another replica sees all or none of
            // the publication, quota conversion, head CAS and durable receipt.
            tx.begin_publication(id).await?;
            let now = crate::now_epoch_seconds();
            let published = tx
                .complete_publication(
                    id,
                    identity.version.clone(),
                    identity.etag.clone(),
                    now,
                    false,
                )
                .await?;
            let grace = self
                .storage
                .config()
                .limits
                .grant_ttl_seconds
                .max(self.storage.config().limits.request_timeout_seconds);
            let applied = tx
                .finalize_workspace(
                    &data.workspace.mutation,
                    &published,
                    data.content_type.as_deref(),
                    now,
                    now.saturating_add(grace),
                )
                .await?;
            let response = if applied {
                let head = tx
                    .workspace_head(
                        &data.workspace.mutation.scope_key,
                        &data.workspace.mutation.path,
                    )
                    .await?
                    .ok_or(HostedError::Unavailable)?;
                let mut response = crate::workspace::head_response(&head);
                response["upload_id"] = json!(id);
                response["state"] = json!("committed");
                response["written_bytes"] = json!(data.size);
                response
            } else {
                json!({"upload_id":id,"state":"conflict","path":data.workspace.mutation.path})
            };
            data.receipt = Some(response.clone());
            data.status = Status::Committed;
            grant.kind = "completed".into();
            grant.expires_at = tx
                .receipt(id)
                .await?
                .ok_or(HostedError::Unavailable)?
                .expires_at;
            grant.data = encode(&data)?;
            tx.put_grant(id, grant).await?;
            tx.commit().await?;
            if !applied {
                return Err(HostedError::Conflict);
            }
            Ok(response)
        }
        .await;
        audit.finish(
            result.as_ref().map(|_| ()).map_err(|error| *error),
            result
                .as_ref()
                .ok()
                .and_then(|value| value["written_bytes"].as_u64())
                .unwrap_or(0),
        );
        result
    }

    pub(crate) async fn abort(&self, principal: &Principal, id: &str) -> Result<Value> {
        let mut tx = self.state.transaction().await?;
        let (mut grant, mut data) = self.owned(&mut tx, principal, id).await?;
        let mut audit = OperationAudit::new(principal, &grant, "artifact_abort")?;
        let result = async {
            self.authorize_grant(principal, &grant, &data)?;
            if grant.kind != "upload" {
                return Err(HostedError::Conflict);
            }
            let reservation = tx.reservation(id).await?.ok_or(HostedError::Unavailable)?;
            data.status = Status::Discarding;
            grant.data = encode(&data)?;
            tx.put_grant(id, grant).await?;
            tx.commit().await?;
            drop(tx);
            self.finish_discard(id, &data, &reservation).await?;
            Ok(json!({"upload_id":id,"state":"aborted"}))
        }
        .await;
        audit.finish(result.as_ref().map(|_| ()).map_err(|error| *error), 0);
        result
    }

    async fn finish_discard(
        &self,
        id: &str,
        attempted: &TransferData,
        reservation: &ReservationRecord,
    ) -> Result<()> {
        // A live permanent empty object rejects every late create-only writer.
        // Removing just a version or installing an S3 delete marker would not.
        self.storage
            .fence_managed_revision(&reservation.storage_id, &reservation.path)
            .await?;
        let mut tx = self.state.transaction().await?;
        let Some(grant) = tx.grant(id).await? else {
            return Ok(());
        };
        let current = self.validate_pair(&mut tx, id, &grant).await?;
        if !same_generation(&current, attempted) {
            // An earlier sweeper finished and the caller reused its operation
            // ID. The new server revision has a different key and reservation.
            return Ok(());
        }
        if current.status != Status::Discarding || grant.kind != "upload" {
            return Err(HostedError::Unavailable);
        }
        tx.release_reservation(id).await?;
        tx.commit().await
    }

    async fn reclaim(&self, id: &str, now: u64) -> Result<()> {
        let mut tx = self.state.transaction().await?;
        let Some(reservation) = tx.reservation(id).await? else {
            return Ok(());
        };
        let mut grant = tx.grant(id).await?.ok_or(HostedError::Unavailable)?;
        let mut data = self.validate_pair(&mut tx, id, &grant).await?;
        if reservation.expires_at > now && data.status != Status::Discarding {
            return Ok(());
        }
        data.status = Status::Discarding;
        grant.data = encode(&data)?;
        tx.put_grant(id, grant).await?;
        tx.commit().await?;
        drop(tx);
        self.finish_discard(id, &data, &reservation).await
    }

    async fn retire(&self, object: &CommittedObject) -> Result<()> {
        self.storage
            .fence_managed_revision(&object.storage_id, &object.path)
            .await?;
        let mut tx = self.state.transaction().await?;
        let Some(current) = tx.object(&object.storage_id, &object.path).await? else {
            return Ok(());
        };
        if current.publication_id != object.publication_id || !current.delete_pending {
            return Err(HostedError::Conflict);
        }
        tx.finish_deletion(object).await?;
        tx.commit().await
    }

    pub(crate) async fn maintenance(&self) -> Result<()> {
        let timeout = Duration::from_secs(self.storage.config().limits.request_timeout_seconds);
        let start = tokio::time::Instant::now();
        let deadline = start + timeout - timeout / 8;
        let attempt_timeout = timeout / 4;
        let reclaim_after = cursor(&self.reclaim_cursor)?;
        let retention_after = cursor(&self.retention_cursor)?;
        let now = crate::now_epoch_seconds();
        let mut tx = self.state.transaction().await?;
        tx.prune(now, MAINTENANCE_BATCH).await?;
        let reclaim = tx
            .reclaim_candidates(now, reclaim_after.as_deref(), MAINTENANCE_BATCH)
            .await?;
        let retired = tx
            .mark_expired_objects(now, retention_after.as_deref(), MAINTENANCE_BATCH)
            .await?;
        tx.commit().await?;
        drop(tx);
        let mut first_error = None;
        let mut cleanup_failures = 0_u64;
        for id in reclaim {
            if tokio::time::Instant::now() >= start + timeout / 2 {
                break;
            }
            set_cursor(&self.reclaim_cursor, id.clone())?;
            let attempt_deadline =
                (start + timeout / 2).min(tokio::time::Instant::now() + attempt_timeout);
            let result = tokio::time::timeout_at(attempt_deadline, self.reclaim(&id, now))
                .await
                .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = result {
                first_error.get_or_insert(error);
                cleanup_failures += 1;
            }
        }
        for (key, object) in retired {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            set_cursor(&self.retention_cursor, key)?;
            let attempt_deadline = deadline.min(tokio::time::Instant::now() + attempt_timeout);
            let result = tokio::time::timeout_at(attempt_deadline, self.retire(&object))
                .await
                .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = result {
                first_error.get_or_insert(error);
                cleanup_failures += 1;
            }
        }
        // Startup qualification probes occupy a separate expiring namespace.
        // The permanent workspace fences above never enter this sweep.
        if tokio::time::Instant::now() < deadline {
            let result =
                tokio::time::timeout_at(deadline, self.storage.sweep_presigned_staging(now))
                    .await
                    .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = result {
                first_error.get_or_insert(error);
                cleanup_failures += 1;
            }
        }
        if let Some(error) = first_error {
            // A retained/locked version or one malformed cleanup entry does
            // not make unrelated workspace operations unavailable. Its durable
            // accounting remains charged and the cursor rotates past it. The
            // initial metadata transaction above still fails closed, and the
            // independent readiness probes check current database/provider I/O.
            tracing::warn!(
                cleanup_failures,
                error_code = error.code(),
                "portable workspace cleanup will retry"
            );
        }
        Ok(())
    }
}

fn validate_pair(
    config: &crate::config::HostedConfig,
    id: &str,
    grant: &GrantRecord,
    data: &TransferData,
    reservation: Option<&ReservationRecord>,
    receipt: Option<&PublicationReceipt>,
) -> Result<()> {
    let workspace = &data.workspace;
    let policy = config.workspace.as_ref().ok_or(HostedError::Unavailable)?;
    let storage = config
        .storages
        .iter()
        .find(|storage| storage.record.id == policy.storage_id)
        .ok_or(HostedError::Unavailable)?;
    let path = policy
        .version_path(&workspace.scope, &workspace.mutation.revision)
        .map_err(|_| HostedError::Unavailable)?;
    workspace
        .mutation
        .validate()
        .map_err(|_| HostedError::Unavailable)?;
    workspace
        .scope
        .validate_upload(
            &workspace.mutation.path,
            workspace.mutation.expected_revision.as_deref(),
            workspace.mutation.display_name.as_deref(),
        )
        .map_err(|_| HostedError::Unavailable)?;
    validate_content_type(data.content_type.as_deref()).map_err(|_| HostedError::Unavailable)?;
    if data.protocol != PROTOCOL
        || !valid_digest(&data.sha256)
        || data.audit_identity.owner_key() != grant.owner
        || workspace.mutation.scope_key != workspace.scope.scope_key()
        || workspace.mutation.operation_id != id
        || grant.canonical != format!("/{}/{}", storage.record.name, path)
    {
        return Err(HostedError::Unavailable);
    }
    if let Some(identity) = &data.identity {
        require_durable_identity(identity, data.size)?;
    }
    if matches!(data.status, Status::Ready | Status::Committed) && data.identity.is_none() {
        return Err(HostedError::Unavailable);
    }
    if grant.kind == "completed" {
        let receipt = receipt.ok_or(HostedError::Unavailable)?;
        if data.status != Status::Committed
            || data.receipt.is_none()
            || receipt.owner != grant.owner
            || receipt.object_key != object_key(&policy.storage_id, &path)
            || receipt.size_bytes != data.size
            || receipt.sha256 != data.sha256
            || receipt.expires_at != grant.expires_at
        {
            return Err(HostedError::Unavailable);
        }
        return Ok(());
    }
    let reservation = reservation.ok_or(HostedError::Unavailable)?;
    if grant.kind != "upload"
        || data.status == Status::Committed
        || data.receipt.is_some()
        || reservation.kind != ReservationKind::Upload
        || reservation.phase != ReservationPhase::Reserved
        || reservation.owner != grant.owner
        || reservation.storage_id != policy.storage_id
        || reservation.path != path
        || reservation.size_bytes != data.size
        || reservation.sha256 != data.sha256
        || reservation.expires_at != grant.expires_at
    {
        return Err(HostedError::Unavailable);
    }
    Ok(())
}

fn same_generation(current: &TransferData, attempted: &TransferData) -> bool {
    current.protocol == attempted.protocol
        && current.workspace == attempted.workspace
        && current.size == attempted.size
        && current.sha256 == attempted.sha256
        && current.content_type == attempted.content_type
}

fn require_writable_generation(current: &TransferData, attempted: &TransferData) -> Result<()> {
    if !same_generation(current, attempted)
        || !matches!(
            current.status,
            Status::Created | Status::Uploading | Status::Ready
        )
    {
        return Err(HostedError::Conflict);
    }
    Ok(())
}

fn require_durable_identity(identity: &ObjectIdentity, size: u64) -> Result<()> {
    if identity.size != size
        || identity.version.as_deref().is_none_or(|value| {
            value.is_empty() || value == "null" || value.len() > MAX_PROVIDER_REFERENCE_BYTES
        })
        || identity
            .etag
            .as_ref()
            .is_some_and(|value| value.len() > MAX_PROVIDER_REFERENCE_BYTES)
    {
        return Err(HostedError::Unavailable);
    }
    Ok(())
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn attribution(grant: &GrantRecord) -> Result<Option<ActingFor>> {
    grant
        .acting_for
        .as_deref()
        .map(ActingFor::from_stored)
        .transpose()
}

fn encode(data: &TransferData) -> Result<Value> {
    serde_json::to_value(data).map_err(|_| HostedError::Internal)
}

fn decode(grant: &GrantRecord) -> Result<TransferData> {
    serde_json::from_value(grant.data.clone()).map_err(|_| HostedError::Unavailable)
}

fn upload_response(public_url: &str, id: &str, grant: &GrantRecord, data: &TransferData) -> Value {
    json!({
        "upload_id":id,
        "url":format!("{public_url}/uploads/{id}"),
        "method":"PUT",
        "requires_authorization":true,
        "delivery":"proxy",
        "expires_seconds":grant.expires_at.saturating_sub(crate::now_epoch_seconds()),
        "expires_at_unix_seconds":grant.expires_at,
        "size_bytes":data.size,
        "sha256":data.sha256,
        "state":data.status
    })
}

fn ready_response(id: &str, data: &TransferData) -> Value {
    json!({"upload_id":id,"state":"ready","received_bytes":data.size,"sha256":data.sha256})
}

fn completed_response(data: &TransferData) -> Result<Value> {
    let response = data.receipt.as_ref().ok_or(HostedError::Unavailable)?;
    if response["state"] == "conflict" {
        return Err(HostedError::Conflict);
    }
    Ok(response.clone())
}

fn cursor(value: &Mutex<Option<String>>) -> Result<Option<String>> {
    Ok(value.lock().map_err(|_| HostedError::Unavailable)?.clone())
}

fn set_cursor(value: &Mutex<Option<String>>, next: String) -> Result<()> {
    *value.lock().map_err(|_| HostedError::Unavailable)? = Some(next);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> TransferData {
        let scope: WorkspaceScope = serde_json::from_value(json!({
            "user_issuer":"https://login.example.test/realms/users",
            "tenant":"tenant-a",
            "user_subject":"user-a",
            "agent_id":"agent-a"
        }))
        .unwrap();
        let principal = Principal {
            issuer: "https://login.example.test/realms/services".into(),
            subject: "gateway".into(),
            tenant: "service-tenant".into(),
            client_id: "gateway".into(),
            scopes: Default::default(),
            expires_at: 10,
        };
        TransferData {
            protocol: PROTOCOL.into(),
            audit_identity: AuditIdentity::from_principal(&principal),
            size: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            content_type: None,
            status: Status::Uploading,
            identity: None,
            receipt: None,
            workspace: WorkspaceTransfer {
                mutation: WorkspaceMutation {
                    scope_key: scope.scope_key(),
                    path: "notes.txt".into(),
                    expected_revision: None,
                    revision: Uuid::new_v4().to_string(),
                    operation_id: Uuid::new_v4().to_string(),
                    display_name: None,
                },
                scope,
            },
        }
    }

    #[test]
    fn late_zero_byte_writer_cannot_reactivate_a_terminal_revision() {
        let attempted = data();
        // Provider fencing also produces zero bytes. Matching size and digest
        // can never override the terminal SQL state, even for an empty upload.
        for terminal in [Status::Discarding, Status::Committed] {
            let mut current = attempted.clone();
            current.status = terminal;
            assert_eq!(
                require_writable_generation(&current, &attempted),
                Err(HostedError::Conflict)
            );
        }
    }

    #[test]
    fn released_operation_id_cannot_accept_an_older_generation() {
        let attempted = data();
        let mut replacement = attempted.clone();
        replacement.workspace.mutation.revision = Uuid::new_v4().to_string();
        replacement.status = Status::Created;
        assert_eq!(
            replacement.workspace.mutation.operation_id,
            attempted.workspace.mutation.operation_id
        );
        assert_eq!(
            require_writable_generation(&replacement, &attempted),
            Err(HostedError::Conflict)
        );
        assert!(!same_generation(&replacement, &attempted));
    }

    #[test]
    fn concurrent_identical_provider_publications_share_one_generation() {
        let attempted = data();
        let mut current = attempted.clone();
        current.status = Status::Ready;
        assert!(require_writable_generation(&current, &attempted).is_ok());
        current.sha256 = "1".repeat(64);
        assert_eq!(
            require_writable_generation(&current, &attempted),
            Err(HostedError::Conflict)
        );
    }

    #[test]
    fn ready_requires_a_durable_provider_reference() {
        for version in [None, Some(""), Some("null")] {
            let identity: ObjectIdentity = serde_json::from_value(json!({
                "size":0,"version":version,"etag":"ephemeral-etag"
            }))
            .unwrap();
            assert_eq!(
                require_durable_identity(&identity, 0),
                Err(HostedError::Unavailable)
            );
        }
        let identity: ObjectIdentity = serde_json::from_value(json!({
            "size":0,"version":"provider-reference","etag":null
        }))
        .unwrap();
        assert!(require_durable_identity(&identity, 0).is_ok());
        for field in ["version", "etag"] {
            let mut value = json!({"size":0,"version":"durable-reference","etag":null});
            value[field] = json!("x".repeat(MAX_PROVIDER_REFERENCE_BYTES));
            let identity: ObjectIdentity = serde_json::from_value(value.clone()).unwrap();
            assert!(require_durable_identity(&identity, 0).is_ok());
            value[field] = json!("x".repeat(MAX_PROVIDER_REFERENCE_BYTES + 1));
            let identity: ObjectIdentity = serde_json::from_value(value).unwrap();
            assert_eq!(
                require_durable_identity(&identity, 0),
                Err(HostedError::Unavailable)
            );
        }
    }
}
