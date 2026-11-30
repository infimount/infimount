//! Durable hosted transfer orchestration over shared, bounded state.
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
    GrantRecord, ReservationKind, ReservationPhase, ReservationRecord, SharedState,
    StateTransaction,
};
use crate::storage::{map_core, validate_content_type, ObjectIdentity, StoragePlane};

#[derive(Clone)]
pub(crate) struct SharedTransfers {
    storage: Arc<StoragePlane>,
    state: SharedState,
    issuer: Option<DelegatedIssuer>,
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
            recovery_cursor: Arc::new(Mutex::new(None)),
            retention_cursor: Arc::new(Mutex::new(None)),
        }
    }

    fn owned(&self, tx: &StateTransaction, principal: &Principal, id: &str) -> Result<GrantRecord> {
        principal.ensure_live()?;
        if Uuid::parse_str(id).is_err() {
            return Err(HostedError::NotFound);
        }
        let grant = tx.document.grants.get(id).ok_or(HostedError::NotFound)?;
        if grant.owner != principal.owner_key() {
            return Err(HostedError::NotFound);
        }
        self.validate_pair(tx, id, grant)?;
        let publishing = tx
            .document
            .reservations
            .get(id)
            .is_some_and(|r| r.phase == ReservationPhase::Publishing);
        if grant.expires_at <= crate::now_epoch_seconds() && !publishing {
            return Err(HostedError::NotFound);
        }
        Ok(grant.clone())
    }

    fn validate_pair(&self, tx: &StateTransaction, id: &str, grant: &GrantRecord) -> Result<()> {
        let data = decode(grant)?;
        if data.audit_identity.audit_only().owner_key() != grant.owner {
            return Err(HostedError::Unavailable);
        }
        if grant.kind == "completed" {
            let receipt = tx
                .document
                .receipts
                .get(id)
                .ok_or(HostedError::Unavailable)?;
            if receipt.owner != grant.owner
                || receipt.size_bytes != data.size
                || receipt.sha256 != data.sha256
                || data.status != "committed"
                || data.receipt.is_none()
            {
                return Err(HostedError::Unavailable);
            }
            return Ok(());
        }
        let reservation = tx
            .document
            .reservations
            .get(id)
            .ok_or(HostedError::Unavailable)?;
        let storage = self
            .storage
            .config()
            .storages
            .iter()
            .find(|s| s.record.id == reservation.storage_id)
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
            if key != &crate::presign::staging_key(grant.expires_at, id)? || grant.kind != "upload"
            {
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
        Ok(())
    }

    fn attribution(&self, principal: &Principal, grant: &GrantRecord) -> Result<Option<ActingFor>> {
        let mut args = serde_json::Map::new();
        if let Some(value) = &grant.acting_for {
            args.insert("acting_for".into(), json!(value));
        }
        self.storage.config().audit.extract(principal, &mut args)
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
        let tx = self.state.lock().await?;
        let grant = self.owned(&tx, principal, id)?;
        *output = self.attribution(principal, &grant)?;
        if requested.is_some() && requested != output.as_ref() {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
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
        let id = Uuid::new_v4().to_string();
        let mut tx = self.state.lock().await?;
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
        )?;
        // Reject existing destinations before any private staging object exists.
        if self
            .storage
            .managed_identity(&object.storage.record.id, &object.relative)
            .await?
            .is_some()
        {
            return Err(HostedError::Conflict);
        }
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
        };
        tx.document.grants.insert(
            id.clone(),
            GrantRecord {
                owner: context.principal.owner_key(),
                canonical: path.into(),
                acting_for: context.acting_for.map(|v| v.as_str().to_owned()),
                expires_at,
                kind: "upload".into(),
                data: encode(&data)?,
            },
        );
        tx.commit()?;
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
                    tx.release_reservation(&id)?;
                    tx.commit()?;
                    return Err(error);
                }
            };
            response["url"] = json!(signed.url);
            response["headers"] = json!(signed.headers);
            response["requires_authorization"] = json!(false);
            response["delivery"] = json!("presigned");
            response["binding"] = json!(signed.binding);
            context.record_issuance("presign_upload", path, size, ttl);
        }
        Ok(response)
    }

    pub(crate) async fn upload(
        &self,
        principal: &Principal,
        id: &str,
        body: Body,
    ) -> Result<Value> {
        let mut tx = self.state.lock().await?;
        let mut grant = self.owned(&tx, principal, id)?;
        let mut audit = self.audit(principal, &grant, "artifact_upload")?;
        let mut started = false;
        let result = async {
            self.storage.authorize(principal, &grant.canonical, McpOperation::Write)?;
            let mut data = decode(&grant)?;
            if grant.kind != "upload" || data.stage_key.is_some() || !matches!(data.status.as_str(), "created" | "uploading") { return Err(HostedError::Conflict); }
            if data.status == "uploading" { self.state.remove_stage(id)?; }
            data.status = "uploading".into();
            grant.data = encode(&data)?;
            tx.document.grants.insert(id.into(), grant.clone());
            tx.commit()?;
            started = true;
            let file = SharedFile::new(self.state.create_stage(id)?);
            let mut digest = Sha256::new();
            let mut received = 0_u64;
            let mut stream = body.into_data_stream();
            while let Some(frame) = stream.next().await {
                principal.ensure_live()?;
                if crate::now_epoch_seconds() >= grant.expires_at { return Err(HostedError::NotFound); }
                self.storage.authorize(principal, &grant.canonical, McpOperation::Write)?;
                let bytes = frame.map_err(|_| HostedError::InvalidRequest)?;
                received = received.checked_add(bytes.len() as u64).ok_or(HostedError::Limit)?;
                if received > data.size { return Err(HostedError::Limit); }
                for chunk in bytes.chunks(STREAM_BUFFER_BYTES) {
                    file.write_all(&tx, chunk).await?;
                    digest.update(chunk);
                }
            }
            if received != data.size || format!("{:x}",digest.finalize()) != data.sha256 { return Err(HostedError::Conflict); }
            file.sync_all(&tx).await?;
            sync_staging(&self.state, &tx).await?;
            principal.ensure_live()?;
            if crate::now_epoch_seconds() >= grant.expires_at { return Err(HostedError::NotFound); }
            data.status = "ready".into();
            grant.data = encode(&data)?;
            tx.document.grants.insert(id.into(), grant);
            tx.commit()?;
            Ok(json!({"upload_id":id,"state":"ready","received_bytes":received,"sha256":data.sha256}))
        }.await;
        if started
            && result.is_err()
            && tx
                .document
                .reservations
                .get(id)
                .is_some_and(|r| r.phase == ReservationPhase::Reserved)
        {
            self.state.remove_stage(id)?;
            tx.release_reservation(id)?;
            tx.commit()?;
        }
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
        tx: &StateTransaction,
        id: &str,
        data: &TransferData,
    ) -> Result<StagedFile> {
        let file = self.state.open_stage(id)?;
        if file.metadata().map_err(|_| HostedError::Unavailable)?.len() != data.size {
            return Err(HostedError::Conflict);
        }
        let file = SharedFile::new(file);
        let mut stage = StagedFile::temporary(data.size).map_err(map_core)?;
        // The core staging writer can also outlive cancellation. Retain the
        // shared transaction until its last accepted chunk has drained.
        stage.set_resource_retention(Some(Arc::new((
            tx.retain_io_lock()?,
            crate::transport::current_resource_lease(),
        ))));
        loop {
            let buffer = file.read(tx, STREAM_BUFFER_BYTES).await?;
            if buffer.is_empty() {
                break;
            }
            stage.write_chunk(&buffer).await.map_err(map_core)?;
        }
        stage.finish(Some(&data.sha256)).await.map_err(map_core)?;
        // finish() joined the writer. A returned download snapshot must not
        // retain the global state lock for the whole response body.
        stage.set_resource_retention(crate::transport::current_resource_lease());
        Ok(stage)
    }

    async fn persist_stage(
        &self,
        tx: &StateTransaction,
        id: &str,
        stage: &StagedFile,
    ) -> Result<()> {
        self.state.remove_stage(id)?;
        let file = SharedFile::new(self.state.create_stage(id)?);
        let retained = Some(Arc::new((
            tx.retain_io_lock()?,
            crate::transport::current_resource_lease(),
        )) as Arc<dyn Send + Sync>);
        let mut reader = stage
            .reader_with_retention(0, stage.size(), retained)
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
            file.write_all(tx, &buffer[..count]).await?;
        }
        if received != stage.size() {
            return Err(HostedError::Conflict);
        }
        file.sync_all(tx).await?;
        sync_staging(&self.state, tx).await
    }

    pub(crate) async fn complete(&self, principal: &Principal, id: &str) -> Result<Value> {
        let mut tx = self.state.lock().await?;
        let mut grant = self.owned(&tx, principal, id)?;
        let mut audit = self.audit(principal, &grant, "artifact_commit")?;
        let result = async {
            let object =
                self.storage
                    .authorize(principal, &grant.canonical, McpOperation::Write)?;
            let mut data = decode(&grant)?;
            if grant.kind == "completed" {
                return data.receipt.ok_or(HostedError::Unavailable);
            }
            if grant.kind != "upload" {
                return Err(HostedError::Conflict);
            }
            if tx
                .document
                .reservations
                .get(id)
                .is_some_and(|r| r.phase == ReservationPhase::Publishing)
            {
                return self.recover_publication(&mut tx, id, true).await;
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
                        Some(Arc::new((
                            tx.retain_io_lock()?,
                            crate::transport::current_resource_lease(),
                        ))),
                    )
                    .await?;
                self.persist_stage(&tx, id, &stage).await?;
                data.status = "ready".into();
                grant.data = encode(&data)?;
                tx.document.grants.insert(id.into(), grant.clone());
                tx.commit()?;
            }
            if data.status != "ready" {
                return Err(HostedError::Conflict);
            }
            let mut stage = self.import_shared(&tx, id, &data).await?;
            principal.ensure_live()?;
            if crate::now_epoch_seconds() >= grant.expires_at {
                return Err(HostedError::NotFound);
            }
            self.storage
                .authorize(principal, &grant.canonical, McpOperation::Write)?;
            // This fsynced intent is the acceptance point. A restart may finish
            // the same immutable create-only publication, never a new write.
            tx.begin_publication(id)?;
            tx.commit()?;
            let commit = self
                .storage
                .commit_stage(
                    principal,
                    &object,
                    &mut stage,
                    data.content_type.as_deref(),
                    None,
                    crate::transport::current_resource_lease(),
                )
                .await;
            if let Err(error) = commit {
                // Do not release an uncertain reservation. Even a cancelled
                // HTTP response can race a successfully persisted S3 write.
                if error != HostedError::Conflict {
                    return Err(error);
                }
            }
            self.recover_publication(&mut tx, id, false).await
        }
        .await;
        audit.finish(
            result.as_ref().map(|_| ()).map_err(|e| *e),
            result
                .as_ref()
                .ok()
                .and_then(|r| r["written_bytes"].as_u64())
                .unwrap_or(0),
        );
        result
    }

    async fn recover_publication(
        &self,
        tx: &mut StateTransaction,
        id: &str,
        recovered: bool,
    ) -> Result<Value> {
        let reservation = tx
            .document
            .reservations
            .get(id)
            .cloned()
            .ok_or(HostedError::NotFound)?;
        if reservation.kind != ReservationKind::Upload
            || reservation.phase != ReservationPhase::Publishing
        {
            return Err(HostedError::Conflict);
        }
        let mut grant = tx
            .document
            .grants
            .get(id)
            .cloned()
            .ok_or(HostedError::Unavailable)?;
        self.validate_pair(tx, id, &grant)?;
        let mut data = decode(&grant)?;
        let audit_principal = data.audit_identity.audit_only();
        if audit_principal.owner_key() != grant.owner {
            return Err(HostedError::Unavailable);
        }
        let attribution = self.attribution(&audit_principal, &grant)?;
        let audit_path = grant.canonical.clone();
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
            let mut stage = self.import_shared(tx, id, &data).await?;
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
        tx.complete_publication(
            id,
            identity.version,
            identity.etag,
            now,
            self.storage.config().events.enabled(),
        )?;
        let response = json!({"upload_id":id,"state":"committed","path":grant.canonical,"written_bytes":data.size,"sha256":data.sha256,"content_type":data.content_type.as_deref().unwrap_or("application/octet-stream"),"overwrite":false});
        data.receipt = Some(response.clone());
        data.status = "committed".into();
        grant.kind = "completed".into();
        grant.expires_at = tx
            .document
            .receipts
            .get(id)
            .ok_or(HostedError::Internal)?
            .expires_at;
        grant.data = encode(&data)?;
        tx.document.grants.insert(id.into(), grant);
        tx.commit()?;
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
        Ok(response)
    }

    pub(crate) async fn abort(&self, principal: &Principal, id: &str) -> Result<Value> {
        let mut tx = self.state.lock().await?;
        let grant = self.owned(&tx, principal, id)?;
        let mut audit = self.audit(principal, &grant, "artifact_abort")?;
        let result = async {
            self.storage
                .authorize(principal, &grant.canonical, McpOperation::Write)?;
            let data = decode(&grant)?;
            if grant.kind != "upload"
                || tx
                    .document
                    .reservations
                    .get(id)
                    .is_none_or(|r| r.phase != ReservationPhase::Reserved)
            {
                return Err(HostedError::Conflict);
            }
            if let Some(key) = &data.stage_key {
                self.storage
                    .seal_presigned_upload(principal, &grant.canonical, key)
                    .await?;
            }
            self.state.remove_stage(id)?;
            tx.release_reservation(id)?;
            tx.commit()?;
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
        let mut tx = self.state.lock().await?;
        tx.ensure_object_live(
            &source.object.storage.record.id,
            &source.object.relative,
            crate::now_epoch_seconds(),
        )?;
        if let Some(deadline) = tx
            .document
            .objects
            .get(&crate::state::object_key(
                &source.object.storage.record.id,
                &source.object.relative,
            ))
            .and_then(|o| o.expires_at)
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
        )?;
        let mut data = TransferData {
            audit_identity: AuditIdentity::from_principal(context.principal),
            size: source.identity.size,
            sha256: String::new(),
            content_type: None,
            stage_key: None,
            status: "preparing".into(),
            identity: Some(source.identity.clone()),
            receipt: None,
        };
        let mut grant = GrantRecord {
            owner: context.principal.owner_key(),
            canonical: path.into(),
            acting_for: context.acting_for.map(|a| a.as_str().to_owned()),
            expires_at,
            kind: "download".into(),
            data: encode(&data)?,
        };
        tx.document.grants.insert(id.clone(), grant.clone());
        tx.commit()?;
        let result = async {
            let mut stage = StagedFile::temporary(data.size).map_err(map_core)?;
            stage.set_resource_retention(Some(Arc::new((tx.retain_io_lock()?, crate::transport::current_resource_lease()))));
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
            self.persist_stage(&tx, &id,&stage).await?;
            data.sha256 = stage.sha256().ok_or(HostedError::Internal)?.into();
            tx.document.reservations.get_mut(&id).ok_or(HostedError::Internal)?.sha256=data.sha256.clone();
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
            grant.data = encode(&data)?;
            tx.document.grants.insert(id.clone(),grant);
            tx.commit()?;
            let mut response = json!({"download_id":id,"url":url,"delivery":delivery,"requires_authorization":true,"single_use":true,"expires_seconds":expires_at.saturating_sub(crate::now_epoch_seconds()),"expires_at_unix_seconds":expires_at,"size_bytes":data.size,"sha256":data.sha256,"content_type":"application/octet-stream"});
            if delivery == "delegated" { response["redeem_url"] = json!(redeem_url); response["authorization_audience"] = json!(self.storage.config().auth.audience); }
            Ok(response)
        }.await;
        if result.is_err() {
            self.state.remove_stage(&id)?;
            tx.release_reservation(&id)?;
            tx.commit()?;
        }
        result
    }

    pub(crate) async fn download(
        &self,
        principal: &Principal,
        id: &str,
        range: Option<&str>,
    ) -> Result<Response> {
        let mut tx = self.state.lock().await?;
        let mut grant = self.owned(&tx, principal, id)?;
        let mut audit = Some(self.audit(principal, &grant, "artifact_download")?);
        let result = async {
            let mut data = decode(&grant)?;
            if grant.kind != "download" || data.status != "ready" {
                return Err(HostedError::Conflict);
            }
            let source = self
                .storage
                .prepare_read(principal, &grant.canonical, true)
                .await?;
            tx.ensure_object_live(
                &source.object.storage.record.id,
                &source.object.relative,
                crate::now_epoch_seconds(),
            )?;
            if data.identity.as_ref() != Some(&source.identity) {
                return Err(HostedError::Conflict);
            }
            let (start, end, partial) = crate::transfers::parse_range(range, data.size)?;
            let durable_file = self.state.open_stage(id)?;
            durable_file.try_lock().map_err(|_| HostedError::Conflict)?;
            let mut stage = self.import_shared(&tx, id, &data).await?;
            principal.ensure_live()?;
            if crate::now_epoch_seconds() >= grant.expires_at {
                return Err(HostedError::NotFound);
            }
            data.status = "claimed".into();
            grant.data = encode(&data)?;
            tx.document.grants.insert(id.into(), grant.clone());
            tx.commit()?;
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
        // The ordinary lock wait permits five seconds. The maintenance budget
        // can be only one second, so every lock acquisition is bounded by the
        // same absolute schedule as the network work it protects.
        let mut tx = tokio::time::timeout_at(schedule.lock_deadline, self.state.lock())
            .await
            .map_err(|_| HostedError::Unavailable)??;
        let now = crate::now_epoch_seconds();
        let mut first_error = None;
        // A preparation future retains the global lock, including any detached
        // file worker. A returned body instead retains the snapshot inode lock.
        // Once both are absent, a preparing/claimed download was abandoned and
        // can be reclaimed immediately, including after replica SIGKILL.
        let abandoned_downloads = tx
            .document
            .grants
            .iter()
            .filter_map(|(id, grant)| {
                if grant.kind != "download" {
                    return None;
                }
                Some(decode(grant).map(|data| (id.clone(), data.status)))
            })
            .collect::<Result<Vec<_>>>()?;
        for (id, status) in abandoned_downloads {
            if !matches!(status.as_str(), "preparing" | "claimed") {
                continue;
            }
            let file = match self.state.open_stage(&id) {
                Ok(file) => Some(file),
                Err(HostedError::NotFound) => None,
                Err(error) => return Err(error),
            };
            if file.as_ref().is_some_and(|file| file.try_lock().is_err()) {
                continue;
            }
            self.state.remove_stage(&id)?;
            tx.release_reservation(&id)?;
        }
        let expired = tx.prune(now);
        for id in expired {
            let file = match self.state.open_stage(&id) {
                Ok(file) => Some(file),
                Err(HostedError::NotFound) => None,
                Err(error) => return Err(error),
            };
            if file.as_ref().is_some_and(|file| file.try_lock().is_err()) {
                continue;
            }
            self.state.remove_stage(&id)?;
            tx.release_reservation(&id)?;
        }
        let mut expired_objects = tx
            .mark_expired_objects(now)
            .into_iter()
            .map(|object| {
                (
                    crate::state::object_key(&object.storage_id, &object.path),
                    object,
                )
            })
            .collect::<Vec<_>>();
        tx.commit()?;
        // Remove fsynced stages left after a committed receipt, and interrupted
        // snapshots with no reservation. Active readers hold an inode lock.
        for entry in std::fs::read_dir(self.state.root().join("staging"))
            .map_err(|_| HostedError::Unavailable)?
            .take(4096)
        {
            let entry = entry.map_err(|_| HostedError::Unavailable)?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if Uuid::parse_str(&id).is_err() || tx.document.reservations.contains_key(&id) {
                continue;
            }
            let file = self.state.open_stage(&id)?;
            if file.try_lock().is_ok() {
                self.state.remove_stage(&id)?;
            }
        }
        // Run cheap local cleanup before network recovery. Rotate the bounded
        // batch so a set of permanently conflicted intents cannot monopolize
        // every pass. This cursor schedules work and carries no authority.
        let mut pending = tx
            .document
            .reservations
            .iter()
            .filter(|(_, r)| r.phase == ReservationPhase::Publishing)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        // Each network attempt opens and validates its own transaction. A
        // failed or cancelled attempt may have renamed the manifest before a
        // later fsync failed, so never reuse its in-memory document. Detached
        // file workers retain the old lock until their OS operation finishes.
        drop(tx);
        let last = self
            .recovery_cursor
            .lock()
            .map_err(|_| HostedError::Unavailable)?
            .clone();
        if let Some(last) = last {
            let offset = pending.partition_point(|id| id <= &last);
            pending.rotate_left(offset);
        }
        for id in pending.into_iter().take(16) {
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
                    let mut tx = self.state.lock().await?;
                    if tx
                        .document
                        .reservations
                        .get(&id)
                        .is_some_and(|r| r.phase == ReservationPhase::Publishing)
                    {
                        self.recover_publication(&mut tx, &id, true).await?;
                    }
                    Ok(())
                },
            )
            .await
            .unwrap_or(Err(HostedError::Unavailable));
            if let Err(error) = recovery {
                first_error.get_or_insert(error);
            }
        }
        let last = self
            .retention_cursor
            .lock()
            .map_err(|_| HostedError::Unavailable)?
            .clone();
        if let Some(last) = last {
            // mark_expired_objects preserves the document's object-key order.
            let offset = expired_objects.partition_point(|(key, _)| key <= &last);
            expired_objects.rotate_left(offset);
        }
        for (key, object) in expired_objects.into_iter().take(16) {
            if tokio::time::Instant::now() >= schedule.retention_deadline {
                first_error.get_or_insert(HostedError::Unavailable);
                break;
            }
            *self
                .retention_cursor
                .lock()
                .map_err(|_| HostedError::Unavailable)? = Some(key.clone());
            let deletion = tokio::time::timeout_at(
                schedule.attempt_deadline(schedule.retention_deadline),
                async {
                    let mut tx = self.state.lock().await?;
                    if !tx.document.objects.get(&key).is_some_and(|current| {
                        current.delete_pending && current.publication_id == object.publication_id
                    }) {
                        return Ok(());
                    }
                    self.storage
                        .delete_managed(
                            &object.storage_id,
                            &object.path,
                            object.version.as_deref(),
                            object.etag.as_deref(),
                        )
                        .await?;
                    tx.finish_deletion(&object)?;
                    tx.commit()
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
                if let Ok(mut tx) = state.lock().await {
                    if state.remove_stage(&id).is_ok() && tx.release_reservation(&id).is_ok() {
                        let _ = tx.commit();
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

fn encode(data: &TransferData) -> Result<Value> {
    serde_json::to_value(data).map_err(|_| HostedError::Internal)
}
fn decode(grant: &GrantRecord) -> Result<TransferData> {
    serde_json::from_value(grant.data.clone()).map_err(|_| HostedError::Unavailable)
}
async fn sync_staging(state: &SharedState, tx: &StateTransaction) -> Result<()> {
    let directory =
        std::fs::File::open(state.root().join("staging")).map_err(|_| HostedError::Unavailable)?;
    SharedFile::new(directory).sync_all(tx).await
}
