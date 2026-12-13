//! Durable hosted transfer orchestration over shared, bounded state.
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use futures::{io::AsyncReadExt, StreamExt};
use infimount_core::hosted_io::{PinnedReader, StagedFile, STREAM_BUFFER_BYTES};
use infimount_mcp::McpOperation;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::audit::{ActingFor, Context as AuditContext};
use crate::auth::Principal;
use crate::delegation::DelegatedIssuer;
use crate::error::{HostedError, Result};
use crate::shared_io::SharedFile;
use crate::state::{
    GrantRecord, ReservationKind, ReservationPhase, ReservationRecord, SharedState, StateStore,
    StoreTransaction,
};
use crate::storage::{map_core, validate_content_type, ObjectIdentity, StoragePlane};

#[derive(Clone)]
pub(crate) struct SharedTransfers {
    storage: Arc<StoragePlane>,
    state: SharedState,
    issuer: Option<DelegatedIssuer>,
    reclaim_cursor: Arc<Mutex<Option<String>>>,
    stage_scan: Arc<Mutex<Option<std::fs::ReadDir>>>,
    recovery_cursor: Arc<Mutex<Option<String>>>,
    retention_cursor: Arc<Mutex<Option<String>>>,
}

#[derive(Clone, Copy)]
struct MaintenanceSchedule {
    lock_deadline: tokio::time::Instant,
    recovery_deadline: tokio::time::Instant,
    retention_deadline: tokio::time::Instant,
    attempt_timeout: Duration,
}

impl MaintenanceSchedule {
    fn new(timeout: Duration) -> Self {
        let start = tokio::time::Instant::now();
        let deadline = start + timeout;
        Self {
            lock_deadline: start + timeout / 4,
            recovery_deadline: start + timeout / 2,
            // Reserve the final eighth for returning before the caller's
            // overall timeout. Deadlines never slide after a slow attempt.
            retention_deadline: deadline - timeout / 8,
            attempt_timeout: timeout / 4,
        }
    }

    fn attempt_deadline(&self, phase_deadline: tokio::time::Instant) -> tokio::time::Instant {
        phase_deadline.min(tokio::time::Instant::now() + self.attempt_timeout)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferData {
    audit_identity: AuditIdentity,
    size: u64,
    sha256: String,
    content_type: Option<String>,
    stage_key: Option<String>,
    status: String,
    identity: Option<ObjectIdentity>,
    receipt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<WorkspaceTransfer>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceTransfer {
    scope: crate::workspace_auth::WorkspaceScope,
    mutation: crate::state::WorkspaceMutation,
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
    // Audit reconstruction deliberately has no scopes and an already expired
    // lifetime. It cannot authorize any caller or background storage operation.
    fn audit_only(&self) -> Principal {
        Principal {
            issuer: self.issuer.clone(),
            subject: self.subject.clone(),
            tenant: self.tenant.clone(),
            client_id: self.client_id.clone(),
            scopes: Default::default(),
            expires_at: 0,
        }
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
    fn finish(&mut self, result: Result<()>, bytes: u64) {
        if self.finished {
            return;
        }
        self.finished = true;
        AuditContext::new(&self.principal, self.acting_for.as_ref()).record(
            self.operation,
            result,
            Some(&self.path),
            bytes,
        );
    }
}

impl Drop for OperationAudit {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(Err(HostedError::Unavailable), 0);
        }
    }
}

impl SharedTransfers {
    pub(crate) fn new(
        storage: Arc<StoragePlane>,
        state: SharedState,
        issuer: Option<DelegatedIssuer>,
    ) -> Self {
        Self {
            storage,
            state,
            issuer,
            reclaim_cursor: Arc::new(Mutex::new(None)),
            stage_scan: Arc::new(Mutex::new(None)),
            recovery_cursor: Arc::new(Mutex::new(None)),
            retention_cursor: Arc::new(Mutex::new(None)),
        }
    }

    async fn owned(
        &self,
        tx: &mut StoreTransaction,
        principal: &Principal,
        id: &str,
    ) -> Result<GrantRecord> {
        principal.ensure_live()?;
        if Uuid::parse_str(id).is_err() {
            return Err(HostedError::NotFound);
        }
        let grant = tx.grant(id).await?.ok_or(HostedError::NotFound)?;
        if grant.owner != principal.owner_key() {
            return Err(HostedError::NotFound);
        }
        let publishing = self.validate_pair(tx, id, &grant).await?;
        if grant.expires_at <= crate::now_epoch_seconds() && !publishing {
            return Err(HostedError::NotFound);
        }
        Ok(grant)
    }

    async fn validate_pair(
        &self,
        tx: &mut StoreTransaction,
        id: &str,
        grant: &GrantRecord,
    ) -> Result<bool> {
        let (reservation, receipt) = if grant.kind == "completed" {
            (None, tx.receipt(id).await?)
        } else {
            (tx.reservation(id).await?, None)
        };
        validate_transfer_pair(
            self.storage.config(),
            id,
            grant,
            reservation.as_ref(),
            receipt.as_ref(),
        )
    }

    fn attribution(
        &self,
        _principal: &Principal,
        grant: &GrantRecord,
    ) -> Result<Option<ActingFor>> {
        grant
            .acting_for
            .as_deref()
            .map(ActingFor::from_stored)
            .transpose()
    }

    // Acquire inside the metadata write transaction, then keep this inode locked
    // through streaming and publication. Maintenance and competing operations
    // must take the same lock before touching a stage or releasing its quota.
    fn claim_stage(&self, id: &str, create: bool) -> Result<File> {
        let file = match self.state.open_stage(id) {
            Ok(file) => file,
            Err(HostedError::NotFound) if create => self.state.create_stage(id)?,
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(HostedError::Conflict),
            Err(_) => Err(HostedError::Unavailable),
        }
    }

    async fn discard_reserved(&self, id: &str, stage_lock: Option<File>) -> Result<()> {
        let mut tx = self.state.transaction().await?;
        if tx
            .reservation(id)
            .await?
            .is_some_and(|r| r.phase == ReservationPhase::Reserved)
        {
            // Mark the terminal transfer before releasing our inode lock.
            // A failed/canceled core writer can still hold a duplicate until
            // its last filesystem operation drains. Keep its quota charged.
            if let Some(mut grant) = tx.grant(id).await? {
                let mut data = decode(&grant)?;
                data.status = "discarding".into();
                grant.data = encode(&data)?;
                tx.put_grant(id, grant).await?;
            }
            drop(stage_lock);
            let file = match self.claim_stage(id, false) {
                Ok(file) => Some(file),
                Err(HostedError::NotFound) => None,
                Err(HostedError::Conflict) => return tx.commit().await,
                Err(error) => return Err(error),
            };
            self.state.remove_stage(id)?;
            tx.release_reservation(id).await?;
            tx.commit().await?;
            drop(file);
        }
        Ok(())
    }

    fn audit(
        &self,
        principal: &Principal,
        grant: &GrantRecord,
        operation: &'static str,
    ) -> Result<OperationAudit> {
        Ok(OperationAudit {
            principal: principal.clone(),
            acting_for: self.attribution(principal, grant)?,
            path: grant.canonical.clone(),
            operation,
            finished: false,
        })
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
        let grant = self.owned(&mut tx, principal, id).await?;
        *output = self.attribution(principal, &grant)?;
        if requested.is_some() && requested != output.as_ref() {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
    }

    fn authorize_grant(
        &self,
        principal: &Principal,
        grant: &GrantRecord,
    ) -> Result<crate::storage::AuthorizedObject> {
        let data = decode(grant)?;
        if let Some(workspace) = &data.workspace {
            let object = self.storage.authorize_workspace(
                principal,
                &workspace.scope,
                &workspace.mutation.revision,
                crate::workspace_auth::WorkspaceOperation::Write,
            )?;
            if object.canonical != grant.canonical
                || workspace.mutation.scope_key != workspace.scope.scope_key()
            {
                return Err(HostedError::Unavailable);
            }
            Ok(object)
        } else {
            self.storage
                .authorize(principal, &grant.canonical, McpOperation::Write)
        }
    }

    pub(crate) async fn ensure_workspace_scope(
        &self,
        principal: &Principal,
        scope: &crate::workspace_auth::WorkspaceScope,
        id: &str,
    ) -> Result<()> {
        let mut tx = self.state.read_transaction().await?;
        let grant = self.owned(&mut tx, principal, id).await?;
        let data = decode(&grant)?;
        if data
            .workspace
            .as_ref()
            .is_none_or(|workspace| &workspace.scope != scope)
        {
            return Err(HostedError::NotFound);
        }
        self.authorize_grant(principal, &grant)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_workspace_upload(
        &self,
        context: AuditContext<'_>,
        scope: &crate::workspace_auth::WorkspaceScope,
        path: &str,
        expected_revision: Option<&str>,
        operation_id: &str,
        size: u64,
        sha256: &str,
        content_type: Option<&str>,
        display_name: Option<&str>,
        expires_at: u64,
    ) -> Result<Value> {
        use crate::workspace_auth::{normalize_path, validate_revision, WorkspaceOperation};
        validate_revision(operation_id)?;
        if let Some(expected) = expected_revision {
            validate_revision(expected)?;
        }
        scope.validate_upload(path, expected_revision, display_name)?;
        let path = normalize_path(path)?;
        validate_content_type(content_type)?;
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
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
            let grant = self.owned(&mut tx, context.principal, operation_id).await?;
            let data = decode(&grant)?;
            let workspace = data.workspace.as_ref().ok_or(HostedError::Conflict)?;
            if &workspace.scope != scope
                || workspace.mutation.path != path
                || workspace.mutation.expected_revision.as_deref() != expected_revision
                || workspace.mutation.operation_id != operation_id
                || workspace.mutation.display_name.as_deref() != display_name
                || data.size != size
                || data.sha256 != sha256
                || data.content_type.as_deref() != content_type
            {
                return Err(HostedError::Conflict);
            }
            self.authorize_grant(context.principal, &grant)?;
            if grant.kind == "completed" {
                return completed_response(data);
            }
            if grant.kind != "upload" || data.status == "discarding" {
                return Err(HostedError::Conflict);
            }
            return Ok(workspace_upload_response(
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
        // The operation ID is caller-selected for retry. The revision is always
        // generated here so reusing an old operation ID can never repeat a CAS token.
        let mutation = crate::state::WorkspaceMutation {
            scope_key,
            path,
            display_name: display_name.map(str::to_owned),
            expected_revision: expected_revision.map(str::to_owned),
            operation_id: operation_id.to_owned(),
            revision: Uuid::new_v4().to_string(),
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
            audit_identity: AuditIdentity::from_principal(context.principal),
            size,
            sha256: sha256.to_owned(),
            content_type: content_type.map(str::to_owned),
            stage_key: None,
            status: "created".into(),
            identity: None,
            receipt: None,
            workspace: Some(WorkspaceTransfer {
                scope: scope.clone(),
                mutation,
            }),
        };
        let grant = GrantRecord {
            owner: context.principal.owner_key(),
            canonical: object.canonical,
            acting_for: context.acting_for.map(|value| value.as_str().to_owned()),
            expires_at,
            kind: "upload".into(),
            data: encode(&data)?,
        };
        publication_head.validate_completed_grant_metadata(&grant, false)?;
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
        Ok(workspace_upload_response(
            self.storage.config().public_url.as_str(),
            operation_id,
            &grant,
            &data,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_upload(
        &self,
        context: AuditContext<'_>,
        path: &str,
        size: u64,
        sha256: &str,
        content_type: Option<&str>,
        expires_at: u64,
        presigned: bool,
    ) -> Result<Value> {
        validate_content_type(content_type)?;
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(HostedError::InvalidRequest);
        }
        let object = self
            .storage
            .authorize(context.principal, path, McpOperation::Write)?;
        StoragePlane::check_content_type(&object, content_type)?;
        // Reject existing destinations before any private staging object exists.
        if self
            .storage
            .managed_identity(&object.storage.record.id, &object.relative)
            .await?
            .is_some()
        {
            return Err(HostedError::Conflict);
        }
        let id = Uuid::new_v4().to_string();
        let mut tx = self.state.transaction().await?;
        tx.reserve(
            &id,
            ReservationRecord {
                kind: ReservationKind::Upload,
                owner: context.principal.owner_key(),
                storage_id: object.storage.record.id.clone(),
                path: object.relative.clone(),
                size_bytes: size,
                sha256: sha256.into(),
                expires_at,
                phase: ReservationPhase::Reserved,
            },
            &self.storage.config().limits,
        )
        .await?;
        let stage_key = if presigned {
            Some(crate::presign::staging_key(expires_at, &id)?)
        } else {
            None
        };
        let data = TransferData {
            audit_identity: AuditIdentity::from_principal(context.principal),
            size,
            sha256: sha256.into(),
            content_type: content_type.map(str::to_owned),
            stage_key: stage_key.clone(),
            status: "created".into(),
            identity: None,
            receipt: None,
            workspace: None,
        };
        tx.put_grant(
            &id,
            GrantRecord {
                owner: context.principal.owner_key(),
                canonical: path.into(),
                acting_for: context.acting_for.map(|v| v.as_str().to_owned()),
                expires_at,
                kind: "upload".into(),
                data: encode(&data)?,
            },
        )
        .await?;
        tx.commit().await?;
        drop(tx);
        let mut response = json!({"upload_id":id,"url":format!("{}/uploads/{id}",self.storage.config().public_url),"method":"PUT","requires_authorization":true,"delivery":"proxy","expires_seconds":expires_at.saturating_sub(crate::now_epoch_seconds()),"expires_at_unix_seconds":expires_at,"size_bytes":size,"sha256":sha256,"state":"created"});
        if let Some(key) = stage_key {
            let ttl = expires_at.saturating_sub(crate::now_epoch_seconds());
            let signed = match self
                .storage
                .presign_upload(
                    context.principal,
                    path,
                    &key,
                    size,
                    sha256,
                    content_type,
                    ttl,
                )
                .await
            {
                Ok(signed) => signed,
                Err(error) => {
                    self.discard_reserved(&id, None).await?;
                    return Err(error);
                }
            };
            let actual_expires = signed.expires_at_epoch()?;
            let actual_ttl = actual_expires.saturating_sub(crate::now_epoch_seconds());
            if actual_ttl == 0 {
                self.discard_reserved(&id, None).await?;
                return Err(HostedError::NotFound);
            }
            response["expires_seconds"] = json!(actual_ttl);
            response["expires_at_unix_seconds"] = json!(actual_expires);
            response["url"] = json!(signed.url);
            response["headers"] = json!(signed.headers);
            response["requires_authorization"] = json!(false);
            response["delivery"] = json!("presigned");
            response["binding"] = json!(signed.binding);
            context.record_issuance("presign_upload", path, size, actual_ttl);
        }
        Ok(response)
    }

    pub(crate) async fn upload(
        &self,
        principal: &Principal,
        id: &str,
        body: Body,
    ) -> Result<Value> {
        let mut tx = self.state.transaction().await?;
        let mut grant = self.owned(&mut tx, principal, id).await?;
        let mut audit = self.audit(principal, &grant, "artifact_upload")?;
        // Preserve the actual result of every owned attempt. Drop is only the
        // cancellation fallback, not the record for an ordinary early denial.
        let result = async {
            self.authorize_grant(principal, &grant)?;
            let mut data = decode(&grant)?;
            if grant.kind != "upload"
                || data.stage_key.is_some()
                || !matches!(data.status.as_str(), "created" | "uploading")
            {
                return Err(HostedError::Conflict);
            }
            let stage_lock = self.claim_stage(id, true)?;
            data.status = "uploading".into();
            grant.data = encode(&data)?;
            tx.put_grant(id, grant.clone()).await?;
            tx.commit().await?;
            drop(tx);
            let result = async {
                let file = SharedFile::new(self.state.open_stage(id)?, self.state.clone());
                file.truncate(&stage_lock).await?;
                let mut digest = Sha256::new();
                let mut received = 0_u64;
                let mut stream = body.into_data_stream();
                while let Some(frame) = stream.next().await {
                    principal.ensure_live()?;
                    if crate::now_epoch_seconds() >= grant.expires_at {
                        return Err(HostedError::NotFound);
                    }
                    self.authorize_grant(principal, &grant)?;
                    let bytes = frame.map_err(|_| HostedError::InvalidRequest)?;
                    received = received.checked_add(bytes.len() as u64).ok_or(HostedError::Limit)?;
                    if received > data.size { return Err(HostedError::Limit); }
                    for chunk in bytes.chunks(STREAM_BUFFER_BYTES) {
                        file.write_all(&stage_lock, chunk).await?;
                        digest.update(chunk);
                    }
                }
                if received != data.size || format!("{:x}", digest.finalize()) != data.sha256 {
                    return Err(HostedError::Conflict);
                }
                file.sync_all(&stage_lock).await?;
                sync_staging(&self.state, &stage_lock).await?;
                let mut tx = self.state.transaction().await?;
                self.owned(&mut tx, principal, id).await?;
                data.status = "ready".into();
                grant.data = encode(&data)?;
                tx.put_grant(id, grant).await?;
                tx.commit().await?;
                Ok(json!({"upload_id":id,"state":"ready","received_bytes":received,"sha256":data.sha256}))
            }.await;
            if result.is_err() {
                self.discard_reserved(id, Some(stage_lock)).await?;
            }
            result
        }
        .await;
        audit.finish(
            result.as_ref().map(|_| ()).map_err(|e| *e),
            result
                .as_ref()
                .ok()
                .and_then(|r| r["received_bytes"].as_u64())
                .unwrap_or(0),
        );
        result
    }

    pub(crate) async fn write_file(
        &self,
        context: AuditContext<'_>,
        path: &str,
        content: &str,
        encoding: &str,
        content_type: Option<&str>,
        expires_at: u64,
    ) -> Result<Value> {
        let principal = context.principal;
        let cap = self.storage.config().limits.inline_bytes;
        let bytes = match encoding {
            "utf-8" if content.len() <= cap => content.as_bytes().to_vec(),
            "base64" if content.len() <= cap.div_ceil(3) * 4 => STANDARD
                .decode(content)
                .map_err(|_| HostedError::InvalidRequest)?,
            "utf-8" | "base64" => return Err(HostedError::Limit),
            _ => return Err(HostedError::InvalidRequest),
        };
        if bytes.len() > cap {
            return Err(HostedError::Limit);
        }
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let grant = self
            .create_upload(
                context,
                path,
                bytes.len() as u64,
                &hash,
                content_type,
                expires_at,
                false,
            )
            .await?;
        let id = grant["upload_id"].as_str().ok_or(HostedError::Internal)?;
        self.upload(principal, id, Body::from(bytes)).await?;
        let mut result = self.complete(principal, id).await?;
        result
            .as_object_mut()
            .ok_or(HostedError::Internal)?
            .remove("upload_id");
        result
            .as_object_mut()
            .ok_or(HostedError::Internal)?
            .remove("state");
        Ok(result)
    }

    async fn import_shared(
        &self,
        stage_lock: &File,
        id: &str,
        data: &TransferData,
    ) -> Result<StagedFile> {
        let file = self.state.open_stage(id)?;
        if file.metadata().map_err(|_| HostedError::Unavailable)?.len() != data.size {
            return Err(HostedError::Conflict);
        }
        let file = SharedFile::new(file, self.state.clone());
        let mut stage = StagedFile::temporary(data.size).map_err(map_core)?;
        stage.set_resource_retention(retain_stage(stage_lock, &self.state)?);
        loop {
            let buffer = file.read(stage_lock, STREAM_BUFFER_BYTES).await?;
            if buffer.is_empty() {
                break;
            }
            stage.write_chunk(&buffer).await.map_err(map_core)?;
        }
        stage.finish(Some(&data.sha256)).await.map_err(map_core)?;
        Ok(stage)
    }

    async fn persist_stage(&self, stage_lock: &File, id: &str, stage: &StagedFile) -> Result<()> {
        // Never replace the locked inode. All operations and the reaper use it
        // to keep this reservation charged while detached file work finishes.
        let file = SharedFile::new(self.state.open_stage(id)?, self.state.clone());
        file.truncate(stage_lock).await?;
        let mut reader = stage
            .reader_with_retention(0, stage.size(), retain_stage(stage_lock, &self.state)?)
            .map_err(map_core)?;
        let mut buffer = vec![0; STREAM_BUFFER_BYTES];
        let mut received = 0_u64;
        loop {
            let count = reader
                .read(&mut buffer)
                .await
                .map_err(|_| HostedError::Unavailable)?;
            if count == 0 {
                break;
            }
            received = received
                .checked_add(count as u64)
                .ok_or(HostedError::Limit)?;
            if received > stage.size() {
                return Err(HostedError::Conflict);
            }
            file.write_all(stage_lock, &buffer[..count]).await?;
        }
        if received != stage.size() {
            return Err(HostedError::Conflict);
        }
        file.sync_all(stage_lock).await?;
        sync_staging(&self.state, stage_lock).await
    }

    pub(crate) async fn complete(&self, principal: &Principal, id: &str) -> Result<Value> {
        // Establish ownership before inheriting audit metadata, then keep one
        // record across every admission attempt and any subsequent failure.
        let mut audit = None;
        let result = async {
            // Concurrent completion remains idempotent, but waiting for this one
            // transfer must never hold the metadata lock needed by other requests.
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut grant, mut data, stage_lock, publishing) = loop {
                let mut tx = self.state.transaction().await?;
                let grant = self.owned(&mut tx, principal, id).await?;
                if audit.is_none() {
                    audit = Some(self.audit(principal, &grant, "artifact_commit")?);
                }
                self.authorize_grant(principal, &grant)?;
                let data = decode(&grant)?;
                if grant.kind == "completed" {
                    return completed_response(data);
                }
                if grant.kind != "upload" || data.status == "discarding" {
                    return Err(HostedError::Conflict);
                }
                let publishing = tx
                    .reservation(id)
                    .await?
                    .is_some_and(|r| r.phase == ReservationPhase::Publishing);
                if !publishing && data.stage_key.is_none() && data.status == "created" {
                    return Err(HostedError::Conflict);
                }
                let stage_lock = match self.claim_stage(id, data.stage_key.is_some() || publishing)
                {
                    Ok(file) => file,
                    Err(HostedError::Conflict) if Instant::now() < deadline => {
                        drop(tx);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                break (grant, data, stage_lock, publishing);
            };
            let object = self.authorize_grant(principal, &grant)?;
            if publishing {
                return self.recover_publication(&stage_lock, id, true).await;
            }
            if let Some(key) = &data.stage_key {
                let (_, stage) = self
                    .storage
                    .import_presigned_upload(
                        principal,
                        &grant.canonical,
                        key,
                        data.size,
                        &data.sha256,
                        data.content_type.as_deref(),
                        retain_stage(&stage_lock, &self.state)?,
                    )
                    .await?;
                self.persist_stage(&stage_lock, id, &stage).await?;
                data.status = "ready".into();
                grant.data = encode(&data)?;
                let mut tx = self.state.transaction().await?;
                self.owned(&mut tx, principal, id).await?;
                tx.put_grant(id, grant.clone()).await?;
                tx.commit().await?;
            }
            if data.status != "ready" {
                return Err(HostedError::Conflict);
            }
            let mut stage = self.import_shared(&stage_lock, id, &data).await?;
            self.authorize_grant(principal, &grant)?;
            let mut tx = self.state.transaction().await?;
            self.owned(&mut tx, principal, id).await?;
            // This fsynced intent is the acceptance point. The inode lock keeps
            // another completer or recovery pass away until I/O finishes.
            tx.begin_publication(id).await?;
            tx.commit().await?;
            drop(tx);
            let commit = if data.workspace.is_some() {
                self.storage
                    .publish_managed_intent(
                        &object.storage.record.id,
                        &object.relative,
                        &mut stage,
                        data.content_type.as_deref(),
                    )
                    .await
            } else {
                self.storage
                    .commit_stage(
                        principal,
                        &object,
                        &mut stage,
                        data.content_type.as_deref(),
                        None,
                        retain_stage(&stage_lock, &self.state)?,
                    )
                    .await
            };
            if let Err(error) = commit {
                // Keep uncertain publication charged until exact-byte recovery.
                if error != HostedError::Conflict {
                    return Err(error);
                }
            }
            self.recover_publication(&stage_lock, id, false).await
        }
        .await;
        if let Some(audit) = audit.as_mut() {
            audit.finish(
                result.as_ref().map(|_| ()).map_err(|e| *e),
                result
                    .as_ref()
                    .ok()
                    .and_then(|r| r["written_bytes"].as_u64())
                    .unwrap_or(0),
            );
        }
        result
    }

    async fn recover_publication(
        &self,
        stage_lock: &File,
        id: &str,
        recovered: bool,
    ) -> Result<Value> {
        let mut tx = self.state.read_transaction().await?;
        let reservation = tx.reservation(id).await?.ok_or(HostedError::NotFound)?;
        if reservation.kind != ReservationKind::Upload
            || reservation.phase != ReservationPhase::Publishing
        {
            return Err(HostedError::Conflict);
        }
        let mut grant = tx.grant(id).await?.ok_or(HostedError::Unavailable)?;
        self.validate_pair(&mut tx, id, &grant).await?;
        let mut data = decode(&grant)?;
        let audit_principal = data.audit_identity.audit_only();
        if audit_principal.owner_key() != grant.owner {
            return Err(HostedError::Unavailable);
        }
        let attribution = self.attribution(&audit_principal, &grant)?;
        let audit_path = grant.canonical.clone();
        drop(tx);
        let mut identity = self
            .storage
            .managed_verify(
                &reservation.storage_id,
                &reservation.path,
                reservation.size_bytes,
                &reservation.sha256,
            )
            .await?;
        if identity.is_none() {
            let mut stage = self.import_shared(stage_lock, id, &data).await?;
            let result = self
                .storage
                .publish_managed_intent(
                    &reservation.storage_id,
                    &reservation.path,
                    &mut stage,
                    data.content_type.as_deref(),
                )
                .await;
            if let Err(error) = result {
                if error != HostedError::Conflict {
                    return Err(error);
                }
            }
            identity = self
                .storage
                .managed_verify(
                    &reservation.storage_id,
                    &reservation.path,
                    reservation.size_bytes,
                    &reservation.sha256,
                )
                .await?;
        }
        let identity = identity.ok_or(HostedError::Unavailable)?;
        let now = crate::now_epoch_seconds();
        let mut tx = self.state.transaction().await?;
        self.validate_pair(&mut tx, id, &grant).await?;
        if data.workspace.is_some() && identity.version.is_none() {
            return Err(HostedError::Unsupported);
        }
        let published = tx
            .complete_publication(
                id,
                identity.version,
                identity.etag,
                now,
                data.workspace.is_none() && self.storage.config().events.enabled(),
            )
            .await?;
        let mut applied = true;
        let response = if let Some(workspace) = &data.workspace {
            let grace = self
                .storage
                .config()
                .limits
                .grant_ttl_seconds
                .max(self.storage.config().limits.request_timeout_seconds);
            applied = tx
                .finalize_workspace(
                    &workspace.mutation,
                    &published,
                    data.content_type.as_deref(),
                    now,
                    now.saturating_add(grace),
                )
                .await?;
            if applied {
                let head = tx
                    .workspace_head(&workspace.mutation.scope_key, &workspace.mutation.path)
                    .await?
                    .ok_or(HostedError::Unavailable)?;
                let mut response = crate::workspace::head_response(&head);
                response["upload_id"] = json!(id);
                response["state"] = json!("committed");
                response["written_bytes"] = json!(data.size);
                response
            } else {
                json!({"upload_id":id,"state":"conflict","path":workspace.mutation.path})
            }
        } else {
            json!({"upload_id":id,"state":"committed","path":grant.canonical,"written_bytes":data.size,"sha256":data.sha256,"content_type":data.content_type.as_deref().unwrap_or("application/octet-stream"),"overwrite":false})
        };
        data.receipt = Some(response.clone());
        data.status = "committed".into();
        grant.kind = "completed".into();
        grant.expires_at = tx
            .receipt(id)
            .await?
            .ok_or(HostedError::Internal)?
            .expires_at;
        grant.data = encode(&data)?;
        tx.put_grant(id, grant).await?;
        tx.commit().await?;
        if recovered {
            AuditContext::new(&audit_principal, attribution.as_ref()).record(
                "artifact_recovery",
                Ok(()),
                Some(&audit_path),
                data.size,
            );
        }
        // A crash here leaves an orphan that maintenance removes by UUID.
        self.state.remove_stage(id)?;
        if !applied {
            return Err(HostedError::Conflict);
        }
        Ok(response)
    }

    pub(crate) async fn abort(&self, principal: &Principal, id: &str) -> Result<Value> {
        let mut tx = self.state.transaction().await?;
        let grant = self.owned(&mut tx, principal, id).await?;
        let mut audit = self.audit(principal, &grant, "artifact_abort")?;
        let result = async {
            self.authorize_grant(principal, &grant)?;
            let data = decode(&grant)?;
            if grant.kind != "upload"
                || tx
                    .reservation(id)
                    .await?
                    .is_none_or(|r| r.phase != ReservationPhase::Reserved)
            {
                return Err(HostedError::Conflict);
            }
            let stage_lock = self.claim_stage(id, true)?;
            drop(tx);
            if let Some(key) = &data.stage_key {
                self.storage
                    .seal_presigned_upload(principal, &grant.canonical, key)
                    .await?;
            }
            self.discard_reserved(id, Some(stage_lock)).await?;
            Ok(json!({"upload_id":id,"state":"aborted"}))
        }
        .await;
        audit.finish(result.as_ref().map(|_| ()).map_err(|e| *e), 0);
        result
    }

    pub(crate) async fn create_download(
        &self,
        context: AuditContext<'_>,
        path: &str,
        mut expires_at: u64,
        force_proxy: bool,
    ) -> Result<Value> {
        let source = self
            .storage
            .prepare_read(context.principal, path, true)
            .await?;
        let mut tx = self.state.transaction().await?;
        if let Some(deadline) = tx
            .ensure_object_live(
                &source.object.storage.record.id,
                &source.object.relative,
                crate::now_epoch_seconds(),
            )
            .await?
        {
            expires_at = expires_at.min(deadline);
        }
        let id = Uuid::new_v4().to_string();
        tx.reserve(
            &id,
            ReservationRecord {
                kind: ReservationKind::Download,
                owner: context.principal.owner_key(),
                storage_id: source.object.storage.record.id.clone(),
                path: source.object.relative.clone(),
                size_bytes: source.identity.size,
                sha256: String::new(),
                expires_at,
                phase: ReservationPhase::Reserved,
            },
            &self.storage.config().limits,
        )
        .await?;
        let mut data = TransferData {
            audit_identity: AuditIdentity::from_principal(context.principal),
            size: source.identity.size,
            sha256: String::new(),
            content_type: None,
            stage_key: None,
            status: "preparing".into(),
            identity: Some(source.identity.clone()),
            receipt: None,
            workspace: None,
        };
        let mut grant = GrantRecord {
            owner: context.principal.owner_key(),
            canonical: path.into(),
            acting_for: context.acting_for.map(|a| a.as_str().to_owned()),
            expires_at,
            kind: "download".into(),
            data: encode(&data)?,
        };
        let stage_lock = self.claim_stage(&id, true)?;
        tx.put_grant(&id, grant.clone()).await?;
        tx.commit().await?;
        drop(tx);
        let result = async {
            let mut stage = StagedFile::temporary(data.size).map_err(map_core)?;
            stage.set_resource_retention(retain_stage(&stage_lock, &self.state)?);
            let mut reader = source.reader(0,data.size).await?;
            let mut buffer = vec![0;STREAM_BUFFER_BYTES];
            loop {
                context.principal.ensure_live()?;
                if crate::now_epoch_seconds() >= expires_at { return Err(HostedError::NotFound); }
                let count = reader.read(&mut buffer).await.map_err(|_|HostedError::Unavailable)?;
                if count == 0 { break; }
                stage.write_chunk(&buffer[..count]).await.map_err(map_core)?;
            }
            stage.finish(None).await.map_err(map_core)?;
            self.storage.check_identity(context.principal,&source.object,&source.identity,true).await?;
            self.persist_stage(&stage_lock, &id,&stage).await?;
            data.sha256 = stage.sha256().ok_or(HostedError::Internal)?.into();
            data.status = "ready".into();
            let redeem_url = format!("{}/downloads/{id}",self.storage.config().public_url);
            let (url,delivery) = if let Some(issuer) = self.issuer.as_ref().filter(|_| !force_proxy) {
                let remaining = expires_at.saturating_sub(crate::now_epoch_seconds());
                if remaining == 0 { return Err(HostedError::NotFound); }
                let mut delegation_audit = self.audit(context.principal,&grant,"delegate_download")?;
                let result = issuer.issue(&id,&redeem_url,expires_at,Instant::now()+Duration::from_secs(remaining)).await;
                delegation_audit.finish(result.as_ref().map(|_|()).map_err(|e|*e),0);
                (result?,"delegated")
            } else { (redeem_url.clone(),"proxy") };
            context.principal.ensure_live()?;
            if crate::now_epoch_seconds() >= expires_at { return Err(HostedError::NotFound); }
            self.storage.check_identity(context.principal,&source.object,&source.identity,true).await?;
            let mut tx = self.state.transaction().await?;
            self.owned(&mut tx, context.principal, &id).await?;
            tx.ensure_object_live(&source.object.storage.record.id, &source.object.relative, crate::now_epoch_seconds()).await?;
            tx.update_reservation_digest(&id, &data.sha256).await?;
            grant.data = encode(&data)?;
            tx.put_grant(&id, grant).await?;
            tx.commit().await?;
            let mut response = json!({"download_id":id,"url":url,"delivery":delivery,"requires_authorization":true,"single_use":true,"expires_seconds":expires_at.saturating_sub(crate::now_epoch_seconds()),"expires_at_unix_seconds":expires_at,"size_bytes":data.size,"sha256":data.sha256,"content_type":"application/octet-stream"});
            if delivery == "delegated" { response["redeem_url"] = json!(redeem_url); response["authorization_audience"] = json!(self.storage.config().auth.audience); }
            Ok(response)
        }.await;
        if result.is_err() {
            self.discard_reserved(&id, Some(stage_lock)).await?;
        }
        result
    }

    pub(crate) async fn download(
        &self,
        principal: &Principal,
        id: &str,
        range: Option<&str>,
    ) -> Result<Response> {
        let mut tx = self.state.transaction().await?;
        let mut grant = self.owned(&mut tx, principal, id).await?;
        let mut audit = Some(self.audit(principal, &grant, "artifact_download")?);
        let result = async {
            let mut data = decode(&grant)?;
            if grant.kind != "download" || data.status != "ready" {
                return Err(HostedError::Conflict);
            }
            let durable_file = self.claim_stage(id, false)?;
            drop(tx);
            let source = self
                .storage
                .prepare_read(principal, &grant.canonical, true)
                .await?;
            if data.identity.as_ref() != Some(&source.identity) {
                return Err(HostedError::Conflict);
            }
            let (start, end, partial) = crate::transfers::parse_range(range, data.size)?;
            let mut stage = self.import_shared(&durable_file, id, &data).await?;
            principal.ensure_live()?;
            if crate::now_epoch_seconds() >= grant.expires_at {
                return Err(HostedError::NotFound);
            }
            self.storage
                .check_identity(principal, &source.object, &source.identity, true)
                .await?;
            let mut tx = self.state.transaction().await?;
            self.owned(&mut tx, principal, id).await?;
            tx.ensure_object_live(
                &source.object.storage.record.id,
                &source.object.relative,
                crate::now_epoch_seconds(),
            )
            .await?;
            data.status = "claimed".into();
            grant.data = encode(&data)?;
            tx.put_grant(id, grant.clone()).await?;
            tx.commit().await?;
            drop(tx);
            let cleanup = Arc::new(SharedCleanup {
                state: self.state.clone(),
                id: id.into(),
                file: Some(durable_file),
            });
            stage.set_resource_retention(Some(cleanup));
            let reader = stage
                .reader_with_retention(start, end, crate::transport::current_resource_lease())
                .map_err(map_core)?;
            let mut builder = Response::builder()
                .status(if partial {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                })
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"artifact.bin\"",
                )
                .header(header::CACHE_CONTROL, "private, no-store")
                .header("X-Content-Type-Options", "nosniff")
                .header("Referrer-Policy", "no-referrer")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, (end - start).to_string());
            if partial {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{size}", end - 1, size = data.size),
                );
            }
            let mut response = builder
                .body(Body::empty())
                .map_err(|_| HostedError::Internal)?;
            let state = SharedDownload {
                storage: self.storage.clone(),
                principal: principal.clone(),
                grant,
                reader,
                _stage: stage,
                remaining: end - start,
                sent: 0,
                audit: audit.take().ok_or(HostedError::Internal)?,
                deadline: Instant::now()
                    + Duration::from_secs(self.storage.config().limits.request_timeout_seconds),
            };
            let stream = futures::stream::try_unfold(state, |mut state| async move {
                if state.remaining == 0 {
                    state.audit.finish(Ok(()), state.sent);
                    return Ok::<_, io::Error>(None);
                }
                state.principal.ensure_live().map_err(io_error)?;
                if crate::now_epoch_seconds() >= state.grant.expires_at
                    || Instant::now() >= state.deadline
                {
                    return Err(io_error(HostedError::NotFound));
                }
                state
                    .storage
                    .authorize(&state.principal, &state.grant.canonical, McpOperation::Read)
                    .map_err(io_error)?;
                state
                    .storage
                    .authorize(
                        &state.principal,
                        &state.grant.canonical,
                        McpOperation::PresignDownloadLink,
                    )
                    .map_err(io_error)?;
                // The grant deadline was clamped to immutable retention at
                // issuance. Policy is fingerprinted across replicas, so these
                // checks do not need the global manifest lock per body chunk.
                let mut buffer = vec![0; state.remaining.min(STREAM_BUFFER_BYTES as u64) as usize];
                let count = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(state.deadline),
                    state.reader.read(&mut buffer),
                )
                .await
                .map_err(|_| io_error(HostedError::Unavailable))??;
                if count == 0 {
                    return Err(io_error(HostedError::Unavailable));
                }
                state.principal.ensure_live().map_err(io_error)?;
                if crate::now_epoch_seconds() >= state.grant.expires_at {
                    return Err(io_error(HostedError::NotFound));
                }
                buffer.truncate(count);
                state.remaining -= count as u64;
                state.sent += count as u64;
                if state.remaining == 0 {
                    state.audit.finish(Ok(()), state.sent);
                }
                Ok(Some((Bytes::from(buffer), state)))
            });
            *response.body_mut() = Body::from_stream(stream);
            Ok(response)
        }
        .await;
        if let (Err(error), Some(audit)) = (&result, audit.as_mut()) {
            audit.finish(Err(*error), 0);
        }
        result
    }

    pub(crate) async fn maintenance(&self) -> Result<()> {
        let schedule = MaintenanceSchedule::new(Duration::from_secs(
            self.storage.config().limits.request_timeout_seconds,
        ));
        // Provider stages have their own signed expiry and do not depend on
        // publication recovery succeeding. A conflicting destination or an
        // unavailable manifest must not strand unrelated expired S3 stages.
        let provider_cleanup = async {
            if matches!(&self.storage.config().delivery,crate::delegation::DeliveryConfig::Presigned{options} if options.uploads)
                || !self.storage.config().state.retention().is_empty()
                || self.storage.config().workspace.is_some()
            {
                self.storage
                    .sweep_presigned_staging(crate::now_epoch_seconds())
                    .await?;
            }
            Ok(())
        };
        let (state, provider) = tokio::join!(
            self.maintain_state(schedule),
            tokio::time::timeout_at(schedule.retention_deadline, provider_cleanup)
        );
        state.and(provider.unwrap_or(Err(HostedError::Unavailable)))
    }

    async fn maintain_state(&self, schedule: MaintenanceSchedule) -> Result<()> {
        // Each query returns a bounded batch. These scheduling cursors carry no
        // authority and advance past busy or broken entries so later work runs.
        let reclaim_after = self
            .reclaim_cursor
            .lock()
            .map_err(|_| HostedError::Unavailable)?
            .clone();
        let recovery_after = self
            .recovery_cursor
            .lock()
            .map_err(|_| HostedError::Unavailable)?
            .clone();
        let retention_after = self
            .retention_cursor
            .lock()
            .map_err(|_| HostedError::Unavailable)?
            .clone();
        let now = crate::now_epoch_seconds();
        let mut first_error = None;
        let (pending, expired_objects) = tokio::time::timeout_at(schedule.lock_deadline, async {
            let mut tx = self.state.transaction().await?;
            tx.prune(now, 128).await?;
            let reclaim = tx
                .reclaim_candidates(now, reclaim_after.as_deref(), 128)
                .await?;
            for id in reclaim {
                *self
                    .reclaim_cursor
                    .lock()
                    .map_err(|_| HostedError::Unavailable)? = Some(id.clone());
                // Preparing and claimed downloads retain their inode lease,
                // including detached workers. Only its absence permits release.
                let cleanup = async {
                    let file = match self.claim_stage(&id, false) {
                        Ok(file) => Some(file),
                        Err(HostedError::NotFound) => None,
                        Err(HostedError::Conflict) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    self.state.remove_stage(&id)?;
                    tx.release_reservation(&id).await?;
                    drop(file);
                    Ok(())
                }
                .await;
                if let Err(error) = cleanup {
                    first_error.get_or_insert(error);
                }
            }
            let pending = tx
                .publishing_candidates(recovery_after.as_deref(), 16)
                .await?;
            let expired = tx
                .mark_expired_objects(now, retention_after.as_deref(), 16)
                .await?;
            tx.commit().await?;
            Ok::<_, HostedError>((pending, expired))
        })
        .await
        .map_err(|_| HostedError::Unavailable)??;

        // The directory iterator survives between passes. A fixed prefix of
        // active or malformed files cannot hide later orphaned stages forever.
        let stage_ids = match self.stage_candidates(128, &mut first_error) {
            Ok(ids) => ids,
            Err(error) => {
                first_error.get_or_insert(error);
                Vec::new()
            }
        };
        if !stage_ids.is_empty() {
            let cleanup = tokio::time::timeout_at(schedule.lock_deadline, async {
                let mut tx = self.state.transaction().await?;
                let reserved = tx.reserved_ids(&stage_ids).await?;
                for id in stage_ids {
                    if reserved.contains(&id) {
                        continue;
                    }
                    let cleanup = (|| {
                        let _file = match self.claim_stage(&id, false) {
                            Ok(file) => file,
                            Err(HostedError::Conflict | HostedError::NotFound) => return Ok(()),
                            Err(error) => return Err(error),
                        };
                        self.state.remove_stage(&id)
                    })();
                    if let Err(error) = cleanup {
                        first_error.get_or_insert(error);
                    }
                }
                Ok::<_, HostedError>(())
            })
            .await
            .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = cleanup {
                first_error.get_or_insert(error);
            }
        }

        // Every provider operation runs outside the metadata transaction. A
        // cancelled attempt keeps its durable intent and stage ownership.
        for id in pending {
            if tokio::time::Instant::now() >= schedule.recovery_deadline {
                first_error.get_or_insert(HostedError::Unavailable);
                break;
            }
            *self
                .recovery_cursor
                .lock()
                .map_err(|_| HostedError::Unavailable)? = Some(id.clone());
            let recovery = tokio::time::timeout_at(
                schedule.attempt_deadline(schedule.recovery_deadline),
                async {
                    let mut tx = self.state.transaction().await?;
                    if !tx
                        .reservation(&id)
                        .await?
                        .is_some_and(|r| r.phase == ReservationPhase::Publishing)
                    {
                        return Ok(());
                    }
                    let stage_lock = match self.claim_stage(&id, true) {
                        Ok(file) => file,
                        Err(HostedError::Conflict) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    drop(tx);
                    self.recover_publication(&stage_lock, &id, true).await?;
                    Ok(())
                },
            )
            .await
            .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = recovery {
                first_error.get_or_insert(error);
            }
        }
        for (key, object) in expired_objects {
            if tokio::time::Instant::now() >= schedule.retention_deadline {
                first_error.get_or_insert(HostedError::Unavailable);
                break;
            }
            *self
                .retention_cursor
                .lock()
                .map_err(|_| HostedError::Unavailable)? = Some(key);
            let deletion = tokio::time::timeout_at(
                schedule.attempt_deadline(schedule.retention_deadline),
                async {
                    let mut tx = self.state.read_transaction().await?;
                    if !tx
                        .object(&object.storage_id, &object.path)
                        .await?
                        .is_some_and(|current| {
                            current.delete_pending
                                && current.publication_id == object.publication_id
                        })
                    {
                        return Ok(());
                    }
                    drop(tx);
                    self.storage
                        .delete_managed(
                            &object.storage_id,
                            &object.path,
                            object.version.as_deref(),
                            object.etag.as_deref(),
                        )
                        .await?;
                    let mut tx = self.state.transaction().await?;
                    if !tx
                        .object(&object.storage_id, &object.path)
                        .await?
                        .is_some_and(|current| {
                            current.delete_pending
                                && current.publication_id == object.publication_id
                        })
                    {
                        return Ok(());
                    }
                    tx.finish_deletion(&object).await?;
                    tx.commit().await
                },
            )
            .await
            .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = deletion {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn stage_candidates(
        &self,
        limit: usize,
        first_error: &mut Option<HostedError>,
    ) -> Result<Vec<String>> {
        let mut scan = self
            .stage_scan
            .lock()
            .map_err(|_| HostedError::Unavailable)?;
        if scan.is_none() {
            *scan = Some(
                std::fs::read_dir(self.state.root().join("staging"))
                    .map_err(|_| HostedError::Unavailable)?,
            );
        }
        let mut ids = Vec::new();
        for _ in 0..limit {
            let Some(entry) = scan.as_mut().and_then(Iterator::next) else {
                *scan = None;
                break;
            };
            match entry {
                Ok(entry) => {
                    let id = entry.file_name().to_string_lossy().into_owned();
                    if Uuid::parse_str(&id).is_ok() {
                        ids.push(id);
                    }
                }
                Err(_) => {
                    first_error.get_or_insert(HostedError::Unavailable);
                }
            }
        }
        Ok(ids)
    }
}

struct SharedCleanup {
    state: SharedState,
    id: String,
    file: Option<std::fs::File>,
}
impl Drop for SharedCleanup {
    fn drop(&mut self) {
        drop(self.file.take());
        let state = self.state.clone();
        let id = self.id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Ok(mut tx) = state.transaction().await {
                    if state.remove_stage(&id).is_ok() && tx.release_reservation(&id).await.is_ok()
                    {
                        let _ = tx.commit().await;
                    }
                }
            });
        }
    }
}

struct SharedDownload {
    storage: Arc<StoragePlane>,
    principal: Principal,
    grant: GrantRecord,
    reader: PinnedReader,
    _stage: StagedFile,
    remaining: u64,
    sent: u64,
    audit: OperationAudit,
    deadline: Instant,
}
fn io_error(error: HostedError) -> io::Error {
    io::Error::other(error.code())
}

fn workspace_upload_response(
    public_url: &str,
    id: &str,
    grant: &GrantRecord,
    data: &TransferData,
) -> Value {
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

fn completed_response(data: TransferData) -> Result<Value> {
    let response = data.receipt.ok_or(HostedError::Unavailable)?;
    if data.workspace.is_some() && response["state"] == "conflict" {
        return Err(HostedError::Conflict);
    }
    Ok(response)
}

fn encode(data: &TransferData) -> Result<Value> {
    serde_json::to_value(data).map_err(|_| HostedError::Internal)
}
fn decode(grant: &GrantRecord) -> Result<TransferData> {
    serde_json::from_value(grant.data.clone()).map_err(|_| HostedError::Unavailable)
}
// Runtime and offline migration share the same grant-to-ledger checks. Stored
// acting_for remains audit data and is never rechecked against current policy.
pub(crate) fn validate_transfer_pair(
    config: &crate::config::HostedConfig,
    id: &str,
    grant: &GrantRecord,
    reservation: Option<&ReservationRecord>,
    receipt: Option<&crate::state::PublicationReceipt>,
) -> Result<bool> {
    let data = decode(grant)?;
    if let Some(workspace) = &data.workspace {
        let policy = config.workspace.as_ref().ok_or(HostedError::Unavailable)?;
        let storage = config
            .storages
            .iter()
            .find(|storage| storage.record.id == policy.storage_id)
            .ok_or(HostedError::Unavailable)?;
        let path = policy
            .version_path(&workspace.scope, &workspace.mutation.revision)
            .map_err(|_| HostedError::Unavailable)?;
        if workspace.mutation.scope_key != workspace.scope.scope_key()
            || workspace.mutation.operation_id != id
            || crate::workspace_auth::normalize_path(&workspace.mutation.path).is_err()
            || workspace
                .mutation
                .expected_revision
                .as_deref()
                .is_some_and(|revision| crate::workspace_auth::validate_revision(revision).is_err())
            || grant.canonical != format!("/{}/{}", storage.record.name, path)
            || data.stage_key.is_some()
            || !matches!(grant.kind.as_str(), "upload" | "completed")
        {
            return Err(HostedError::Unavailable);
        }
    }
    if data.audit_identity.audit_only().owner_key() != grant.owner {
        return Err(HostedError::Unavailable);
    }
    if grant.kind == "completed" {
        let receipt = receipt.ok_or(HostedError::Unavailable)?;
        if receipt.owner != grant.owner
            || receipt.size_bytes != data.size
            || receipt.sha256 != data.sha256
            || data.status != "committed"
            || data.receipt.is_none()
        {
            return Err(HostedError::Unavailable);
        }
        return Ok(false);
    }
    let reservation = reservation.ok_or(HostedError::Unavailable)?;
    let storage = config
        .storages
        .iter()
        .find(|storage| storage.record.id == reservation.storage_id)
        .ok_or(HostedError::Unavailable)?;
    if reservation.owner != grant.owner
        || reservation.size_bytes != data.size
        || reservation.sha256 != data.sha256
        || grant.canonical != format!("/{}/{}", storage.record.name, reservation.path)
        || reservation.expires_at != grant.expires_at
        || !matches!(
            (grant.kind.as_str(), reservation.kind),
            ("upload", ReservationKind::Upload) | ("download", ReservationKind::Download)
        )
    {
        return Err(HostedError::Unavailable);
    }
    if let Some(key) = &data.stage_key {
        if key != &crate::presign::staging_key(grant.expires_at, id)? || grant.kind != "upload" {
            return Err(HostedError::Unavailable);
        }
    }
    if data
        .identity
        .as_ref()
        .is_some_and(|identity| identity.size != data.size)
    {
        return Err(HostedError::Unavailable);
    }
    Ok(reservation.phase == ReservationPhase::Publishing)
}

pub(crate) fn validate_import_pairs(
    document: &crate::state::StateDocument,
    config: &crate::config::HostedConfig,
) -> Result<()> {
    for (id, grant) in &document.grants {
        validate_transfer_pair(
            config,
            id,
            grant,
            document.reservations.get(id),
            document.receipts.get(id),
        )?;
    }
    for id in document.reservations.keys() {
        if document
            .grants
            .get(id)
            .is_none_or(|grant| grant.kind == "completed")
        {
            return Err(HostedError::Unavailable);
        }
    }
    for id in document.receipts.keys() {
        if document
            .grants
            .get(id)
            .is_none_or(|grant| grant.kind != "completed")
        {
            return Err(HostedError::Unavailable);
        }
    }
    Ok(())
}

fn retain_stage(stage_lock: &File, state: &SharedState) -> Result<Option<Arc<dyn Send + Sync>>> {
    Ok(Some(Arc::new((
        stage_lock
            .try_clone()
            .map_err(|_| HostedError::Unavailable)?,
        crate::transport::current_resource_lease(),
        state.clone(),
    ))))
}

async fn sync_staging(state: &SharedState, stage_lock: &File) -> Result<()> {
    let directory =
        std::fs::File::open(state.root().join("staging")).map_err(|_| HostedError::Unavailable)?;
    SharedFile::new(directory, state.clone())
        .sync_all(stage_lock)
        .await
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use crate::config::{HostedConfig, Limits, SecretRef};
    use crate::state::StateConfig;

    #[tokio::test]
    async fn bounded_orphan_cleanup_advances_past_busy_and_invalid_stages() {
        let directory = tempfile::tempdir().unwrap();
        let state_root = directory.path().join("state");
        std::fs::create_dir(&state_root).unwrap();
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let credential = directory.path().join("test-credential");
        std::fs::write(&credential, b"local-test-credential").unwrap();
        let mut config: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        for secret in config.storages[0].credentials.values_mut() {
            *secret = SecretRef::File {
                path: credential.clone(),
            };
        }
        config.state = StateConfig::SharedFilesystem {
            root: state_root,
            quotas: Vec::new(),
            retention: Vec::new(),
        };
        let storage = Arc::new(StoragePlane::new(Arc::new(config)).unwrap());
        let state = storage.shared().unwrap().clone();
        let transfers = SharedTransfers::new(storage, state.clone(), None);
        let mut tx = state.lock().await.unwrap();
        tx.document.initialized = true;
        tx.document.fingerprint = "a".repeat(64);
        tx.commit().unwrap();
        drop(tx);

        let busy_id = Uuid::new_v4().to_string();
        let busy = state.create_stage(&busy_id).unwrap();
        busy.try_lock().unwrap();
        let invalid_id = Uuid::new_v4().to_string();
        std::fs::create_dir(state.stage_path(&invalid_id).unwrap()).unwrap();
        let orphan_ids = (0..129)
            .map(|_| Uuid::new_v4().to_string())
            .collect::<Vec<_>>();
        for id in &orphan_ids {
            drop(state.create_stage(id).unwrap());
        }
        let _ = transfers
            .maintain_state(MaintenanceSchedule::new(Duration::from_secs(5)))
            .await;
        assert!(
            orphan_ids
                .iter()
                .any(|id| state.stage_path(id).unwrap().exists()),
            "one maintenance pass must stay within its directory batch"
        );
        for _ in 0..3 {
            let _ = transfers
                .maintain_state(MaintenanceSchedule::new(Duration::from_secs(5)))
                .await;
        }
        assert!(
            orphan_ids
                .iter()
                .all(|id| !state.stage_path(id).unwrap().exists()),
            "busy and malformed stages must not hide later orphaned files"
        );
        assert!(state.stage_path(&busy_id).unwrap().exists());
        assert!(state.stage_path(&invalid_id).unwrap().is_dir());
        drop(busy);
        for _ in 0..2 {
            let _ = transfers
                .maintain_state(MaintenanceSchedule::new(Duration::from_secs(5)))
                .await;
        }
        assert!(!state.stage_path(&busy_id).unwrap().exists());
    }

    #[tokio::test]
    async fn completion_scope_denial_audits_stored_attribution_without_consuming_the_grant() {
        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let state_root = directory.path().join("state");
        std::fs::create_dir(&state_root).unwrap();
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let credential = directory.path().join("test-credential");
        std::fs::write(&credential, b"local-test-credential").unwrap();
        let mut config: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        for secret in config.storages[0].credentials.values_mut() {
            *secret = SecretRef::File {
                path: credential.clone(),
            };
        }
        config.state = StateConfig::SharedFilesystem {
            root: state_root,
            quotas: Vec::new(),
            retention: Vec::new(),
        };
        // The original attribution remains accepted even after its service
        // client is removed from the current audit-only allowlist.
        assert!(config.audit.acting_for_clients.is_empty());
        let storage = Arc::new(StoragePlane::new(Arc::new(config)).unwrap());
        let state = storage.shared().unwrap().clone();
        let transfers = SharedTransfers::new(storage.clone(), state.clone(), None);
        let mut principal = Principal {
            issuer: "https://identity.example.com".into(),
            subject: "alice".into(),
            tenant: "alpha".into(),
            client_id: "artifact-agent".into(),
            scopes: ["infimount:create".into()].into(),
            expires_at: crate::now_epoch_seconds() + 3600,
        };
        let id = Uuid::new_v4().to_string();
        let path = "/Artifacts/tenants/alpha/users/alice/denied-commit-private.bin";
        let content = b"finished";
        let hash = format!("{:x}", Sha256::digest(content));
        storage
            .authorize(&principal, path, McpOperation::Write)
            .unwrap();
        let mut tx = state.lock().await.unwrap();
        tx.document.initialized = true;
        tx.document.fingerprint = "a".repeat(64);
        tx.reserve(
            &id,
            ReservationRecord {
                kind: ReservationKind::Upload,
                owner: principal.owner_key(),
                storage_id: "hosted-artifacts".into(),
                path: "tenants/alpha/users/alice/denied-commit-private.bin".into(),
                size_bytes: content.len() as u64,
                sha256: hash.clone(),
                expires_at: principal.expires_at,
                phase: ReservationPhase::Reserved,
            },
            &Limits::default(),
        )
        .unwrap();
        tx.document.grants.insert(
            id.clone(),
            GrantRecord {
                owner: principal.owner_key(),
                canonical: path.into(),
                acting_for: Some("accepted-audit-owner".into()),
                expires_at: principal.expires_at,
                kind: "upload".into(),
                data: encode(&TransferData {
                    audit_identity: AuditIdentity::from_principal(&principal),
                    size: content.len() as u64,
                    sha256: hash,
                    content_type: None,
                    stage_key: None,
                    status: "ready".into(),
                    identity: None,
                    receipt: None,
                    workspace: None,
                })
                .unwrap(),
            },
        );
        let mut stage = state.create_stage(&id).unwrap();
        stage.write_all(content).unwrap();
        stage.sync_all().unwrap();
        drop(stage);
        tx.commit().unwrap();
        drop(tx);
        // Scope changes do not change grant ownership. This must fail at the
        // write-authority check, before any provider request or publication.
        principal.scopes.clear();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = Capture(captured.clone());
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // Tokio's default test runtime stays on this thread. Keep one scoped
        // subscriber alive throughout the operation instead of replacing the
        // process-wide subscriber used by other audit tests.
        let _subscriber = tracing::subscriber::set_default(subscriber);
        assert_eq!(
            transfers.complete(&principal, &id).await.unwrap_err(),
            HostedError::Forbidden
        );
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let records = text
            .lines()
            .filter_map(|line| {
                let envelope: Value = serde_json::from_str(line).unwrap();
                envelope["fields"]["event"]
                    .as_str()
                    .map(|event| serde_json::from_str::<Value>(event).unwrap())
            })
            .filter(|event| event["operation"] == "artifact_commit")
            .collect::<Vec<_>>();
        assert_eq!(
            records.len(),
            1,
            "the denied completion must be audited once"
        );
        let event = &records[0];
        assert_eq!(event["decision"], "denied");
        assert_eq!(event["error_code"], "forbidden");
        assert_eq!(event["acting_for"], "accepted-audit-owner");
        assert_eq!(event["subject"], "alice");
        assert_eq!(event["client_id"], "artifact-agent");
        assert_eq!(
            event["path_sha256"],
            format!("{:x}", Sha256::digest(path.as_bytes()))
        );
        assert_eq!(event["bytes"], 0);
        assert!(!text.contains(path));
        assert!(!text.contains(&id));
        let tx = state.lock().await.unwrap();
        assert_eq!(
            tx.document.reservations[&id].phase,
            ReservationPhase::Reserved
        );
        assert_eq!(
            tx.document.reservations[&id].size_bytes,
            content.len() as u64
        );
        assert_eq!(decode(&tx.document.grants[&id]).unwrap().status, "ready");
        assert!(!tx.document.receipts.contains_key(&id));
        assert!(tx.document.objects.is_empty());
        assert!(tx.document.events.is_empty());
        assert_eq!(
            std::fs::read(state.stage_path(&id).unwrap()).unwrap(),
            content
        );
    }

    #[tokio::test]
    async fn failed_transfer_keeps_quota_until_retained_worker_lock_is_released() {
        for kind in [ReservationKind::Upload, ReservationKind::Download] {
            let directory = tempfile::tempdir().unwrap();
            let state_root = directory.path().join("state");
            std::fs::create_dir(&state_root).unwrap();
            std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();
            let credential = directory.path().join("test-credential");
            std::fs::write(&credential, b"local-test-credential").unwrap();
            let mut config: HostedConfig =
                serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json"))
                    .unwrap();
            for secret in config.storages[0].credentials.values_mut() {
                *secret = SecretRef::File {
                    path: credential.clone(),
                };
            }
            config.state = StateConfig::SharedFilesystem {
                root: state_root,
                quotas: Vec::new(),
                retention: Vec::new(),
            };
            // Construction and this cleanup-only scenario make no S3 request.
            let storage = Arc::new(StoragePlane::new(Arc::new(config)).unwrap());
            let state = storage.shared().unwrap().clone();
            let transfers = SharedTransfers::new(storage, state.clone(), None);
            let principal = Principal {
                issuer: "https://identity.example.com".into(),
                subject: "alice".into(),
                tenant: "alpha".into(),
                client_id: "artifact-agent".into(),
                scopes: Default::default(),
                expires_at: crate::now_epoch_seconds() + 3600,
            };
            let id = Uuid::new_v4().to_string();
            let hash = format!("{:x}", Sha256::digest(b"finished"));
            let reservation = ReservationRecord {
                kind,
                owner: principal.owner_key(),
                storage_id: "hosted-artifacts".into(),
                path: "tenants/alpha/users/alice/file".into(),
                size_bytes: 8,
                sha256: hash.clone(),
                expires_at: principal.expires_at,
                phase: ReservationPhase::Reserved,
            };
            let limits = Limits {
                staging_bytes: 16,
                principal_staging_bytes: 16,
                ..Limits::default()
            };
            let mut tx = state.lock().await.unwrap();
            tx.document.initialized = true;
            tx.document.fingerprint = "a".repeat(64);
            tx.reserve(&id, reservation.clone(), &limits).unwrap();
            tx.document.grants.insert(
                id.clone(),
                GrantRecord {
                    owner: principal.owner_key(),
                    canonical: "/Artifacts/tenants/alpha/users/alice/file".into(),
                    acting_for: None,
                    expires_at: principal.expires_at,
                    kind: if kind == ReservationKind::Upload {
                        "upload"
                    } else {
                        "download"
                    }
                    .into(),
                    data: encode(&TransferData {
                        audit_identity: AuditIdentity::from_principal(&principal),
                        size: 8,
                        sha256: hash,
                        content_type: None,
                        stage_key: None,
                        status: if kind == ReservationKind::Upload {
                            "uploading"
                        } else {
                            "preparing"
                        }
                        .into(),
                        identity: None,
                        receipt: None,
                        workspace: None,
                    })
                    .unwrap(),
                },
            );
            let stage_lock = transfers.claim_stage(&id, true).unwrap();
            tx.commit().unwrap();
            drop(tx);
            let mut worker_lock = stage_lock.try_clone().unwrap();
            let (finish, finish_requested) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                // A detached filesystem worker owns this duplicate after the
                // request reports an error, just as the production I/O helpers do.
                finish_requested.recv().unwrap();
                worker_lock.write_all(b"finished").unwrap();
            });
            transfers
                .discard_reserved(&id, Some(stage_lock))
                .await
                .unwrap();
            transfers
                .maintain_state(MaintenanceSchedule::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let mut replacement = reservation;
            replacement.path.push_str("-replacement");
            {
                let mut tx = state.lock().await.unwrap();
                assert_eq!(
                    decode(&tx.document.grants[&id]).unwrap().status,
                    "discarding"
                );
                assert!(state.stage_path(&id).unwrap().exists());
                assert_eq!(
                    tx.reserve(&Uuid::new_v4().to_string(), replacement.clone(), &limits),
                    Err(HostedError::Limit),
                    "an unfinished worker must retain the staging budget",
                );
            }
            finish.send(()).unwrap();
            worker.join().unwrap();
            transfers
                .maintain_state(MaintenanceSchedule::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let mut tx = state.lock().await.unwrap();
            assert!(!tx.document.reservations.contains_key(&id));
            assert!(!tx.document.grants.contains_key(&id));
            assert!(!state.stage_path(&id).unwrap().exists());
            tx.reserve(&Uuid::new_v4().to_string(), replacement, &limits)
                .unwrap();
        }
    }
}
