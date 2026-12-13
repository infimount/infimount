//! Trusted gateway API for durable user and agent workspaces.
//!
//! Logical heads live in the indexed metadata store. File contents are immutable
//! storage revisions. Agent mutations compare a server-issued revision. User
//! library originals are create-only opaque IDs, with separate display names.
//! The default artifact MCP surface stays unchanged.
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit::Context as AuditContext;
use crate::auth::Principal;
use crate::error::{HostedError, Result};
use crate::state::{StateStore, WorkspaceHead, WorkspaceMutation};
use crate::storage::StoragePlane;
use crate::transfers::TransferManager;
use crate::workspace_auth::{
    self, validate_directory, validate_revision, WorkspaceOperation, WorkspaceScope,
};

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkspaceRequest {
    Stat {
        scope: WorkspaceScope,
        path: String,
    },
    List {
        scope: WorkspaceScope,
        #[serde(default)]
        prefix: String,
        after: Option<String>,
        #[serde(default = "default_page")]
        limit: usize,
        #[serde(default)]
        include_deleted: bool,
    },
    Read {
        scope: WorkspaceScope,
        path: String,
        #[serde(default)]
        offset: u64,
        length: Option<u64>,
        revision: Option<String>,
    },
    CreateUpload {
        scope: WorkspaceScope,
        path: String,
        expected_revision: Option<String>,
        operation_id: String,
        size_bytes: u64,
        sha256: String,
        content_type: Option<String>,
        display_name: Option<String>,
    },
    CompleteUpload {
        scope: WorkspaceScope,
        upload_id: String,
    },
    AbortUpload {
        scope: WorkspaceScope,
        upload_id: String,
    },
    Delete {
        scope: WorkspaceScope,
        path: String,
        expected_revision: String,
        operation_id: String,
    },
}

fn default_page() -> usize {
    200
}

impl WorkspaceRequest {
    fn context(&self) -> (&WorkspaceScope, WorkspaceOperation, &'static str, &str) {
        match self {
            Self::Stat { scope, path } => (scope, WorkspaceOperation::Read, "workspace_stat", path),
            Self::List { scope, prefix, .. } => {
                (scope, WorkspaceOperation::Read, "workspace_list", prefix)
            }
            Self::Read { scope, path, .. } => {
                (scope, WorkspaceOperation::Read, "workspace_read", path)
            }
            Self::CreateUpload { scope, path, .. } => (
                scope,
                WorkspaceOperation::Write,
                "workspace_create_upload",
                path,
            ),
            Self::CompleteUpload { scope, upload_id } => (
                scope,
                WorkspaceOperation::Write,
                "workspace_complete",
                upload_id,
            ),
            Self::AbortUpload { scope, upload_id } => (
                scope,
                WorkspaceOperation::Write,
                "workspace_abort",
                upload_id,
            ),
            Self::Delete { scope, path, .. } => {
                (scope, WorkspaceOperation::Write, "workspace_delete", path)
            }
        }
    }
}

struct WorkspaceAudit {
    principal: Principal,
    operation: &'static str,
    path: String,
    finished: bool,
}

impl WorkspaceAudit {
    fn finish(&mut self, result: Result<()>, bytes: u64) {
        if !self.finished {
            self.finished = true;
            AuditContext::new(&self.principal, None).record(
                self.operation,
                result,
                Some(&self.path),
                bytes,
            );
        }
    }
}

impl Drop for WorkspaceAudit {
    fn drop(&mut self) {
        self.finish(Err(HostedError::Unavailable), 0);
    }
}

pub(crate) async fn handle(
    storage: &Arc<StoragePlane>,
    transfers: &Arc<TransferManager>,
    principal: &Principal,
    request: WorkspaceRequest,
) -> Result<Value> {
    let (scope, operation, audit_operation, path) = request.context();
    let scope = scope.clone();
    let mut audit = WorkspaceAudit {
        principal: principal.clone(),
        operation: audit_operation,
        path: format!("/workspace/{}/{}", scope.scope_key(), path),
        finished: false,
    };
    let result = async {
        let config = storage
            .config()
            .workspace
            .as_ref()
            .ok_or(HostedError::NotFound)?;
        workspace_auth::authorize(config, principal, &scope, operation)?;
        execute(storage, transfers, principal, request).await
    }
    .await;
    audit.finish(
        result.as_ref().map(|_| ()).map_err(|error| *error),
        result
            .as_ref()
            .ok()
            .and_then(|value| {
                value["read_bytes"]
                    .as_u64()
                    .or_else(|| value["written_bytes"].as_u64())
            })
            .unwrap_or(0),
    );
    result
}

async fn execute(
    storage: &Arc<StoragePlane>,
    transfers: &Arc<TransferManager>,
    principal: &Principal,
    request: WorkspaceRequest,
) -> Result<Value> {
    let shared = storage.shared().ok_or(HostedError::Unsupported)?;
    match request {
        WorkspaceRequest::Stat { scope, path } => {
            let path = scope.validate_file_path(&path)?;
            let mut tx = shared.read_transaction().await?;
            let head = tx.workspace_head(&scope.scope_key(), &path).await?;
            if let Some(head) = &head {
                storage.authorize_workspace(
                    principal,
                    &scope,
                    &head.revision,
                    WorkspaceOperation::Read,
                )?;
            }
            Ok(head
                .as_ref()
                .map_or_else(|| absent_response(&path), head_response))
        }
        WorkspaceRequest::List {
            scope,
            prefix,
            after,
            limit,
            include_deleted,
        } => {
            let prefix = validate_directory(&prefix)?;
            if scope.is_library() && !prefix.is_empty() {
                return Err(HostedError::InvalidRequest);
            }
            if limit == 0 || limit > 200 {
                return Err(HostedError::InvalidRequest);
            }
            if let Some(after) = &after {
                scope.validate_file_path(after)?;
            }
            let mut tx = shared.read_transaction().await?;
            let heads = tx
                .workspace_list(&scope.scope_key(), &prefix, after.as_deref(), limit)
                .await?;
            // The continuation advances over tombstones and denied entries too.
            // This bounds each request without imposing a total workspace limit.
            let next_after = if heads.len() == limit {
                heads.last().map(|head| head.path.clone())
            } else {
                None
            };
            let mut entries = Vec::new();
            for head in heads {
                if !include_deleted && head.object.is_none() {
                    continue;
                }
                match storage.authorize_workspace(
                    principal,
                    &scope,
                    &head.revision,
                    WorkspaceOperation::Read,
                ) {
                    Ok(_) => entries.push(head_response(&head)),
                    Err(HostedError::Forbidden | HostedError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            principal.ensure_live()?;
            Ok(json!({"entries":entries,"next_after":next_after}))
        }
        WorkspaceRequest::Read {
            scope,
            path,
            offset,
            length,
            revision,
        } => {
            let path = scope.validate_file_path(&path)?;
            if let Some(revision) = &revision {
                validate_revision(revision)?;
            }
            let mut tx = shared.read_transaction().await?;
            let head = tx
                .workspace_head(&scope.scope_key(), &path)
                .await?
                .ok_or(HostedError::NotFound)?;
            let reference = head.object.as_ref().ok_or(HostedError::NotFound)?;
            if revision
                .as_ref()
                .is_some_and(|revision| revision != &head.revision)
            {
                return Err(HostedError::Conflict);
            }
            let object = tx
                .object(&reference.storage_id, &reference.path)
                .await?
                .ok_or(HostedError::Unavailable)?;
            if object.publication_id != reference.publication_id
                || object.size_bytes != reference.size_bytes
                || object.sha256 != reference.sha256
                || object.delete_pending
                || object.expires_at.is_some()
            {
                return Err(HostedError::Unavailable);
            }
            drop(tx);
            let bytes = storage
                .read_workspace_revision(
                    principal,
                    &scope,
                    &head.revision,
                    &object,
                    offset,
                    length.unwrap_or(storage.config().limits.inline_bytes as u64),
                )
                .await?;
            let end = offset
                .checked_add(bytes.len() as u64)
                .ok_or(HostedError::Limit)?;
            let mut response = head_response(&head);
            response["content"] = json!(STANDARD.encode(&bytes));
            response["encoding"] = json!("base64");
            response["read_bytes"] = json!(bytes.len());
            response["offset"] = json!(offset);
            response["next_offset"] = if end < object.size_bytes {
                json!(end)
            } else {
                Value::Null
            };
            Ok(response)
        }
        WorkspaceRequest::CreateUpload {
            scope,
            path,
            expected_revision,
            operation_id,
            size_bytes,
            sha256,
            content_type,
            display_name,
        } => {
            transfers
                .create_workspace_upload(
                    principal,
                    &scope,
                    &path,
                    expected_revision.as_deref(),
                    &operation_id,
                    size_bytes,
                    &sha256,
                    content_type.as_deref(),
                    display_name.as_deref(),
                )
                .await
        }
        WorkspaceRequest::CompleteUpload { scope, upload_id } => {
            transfers
                .ensure_workspace_scope(principal, &scope, &upload_id)
                .await?;
            transfers.complete_upload(principal, &upload_id).await
        }
        WorkspaceRequest::AbortUpload { scope, upload_id } => {
            transfers
                .ensure_workspace_scope(principal, &scope, &upload_id)
                .await?;
            transfers.abort_upload(principal, &upload_id).await
        }
        WorkspaceRequest::Delete {
            scope,
            path,
            expected_revision,
            operation_id,
        } => {
            let path = scope.validate_file_path(&path)?;
            validate_revision(&expected_revision)?;
            validate_revision(&operation_id)?;
            let mutation = WorkspaceMutation {
                scope_key: scope.scope_key(),
                path,
                expected_revision: Some(expected_revision),
                operation_id,
                revision: Uuid::new_v4().to_string(),
                display_name: None,
            };
            let mut tx = shared.transaction().await?;
            // Upload operation IDs already bind durable publication intent.
            // A delete must not reuse one and replace its accepted outcome.
            if tx.grant(&mutation.operation_id).await?.is_some()
                || tx.receipt(&mutation.operation_id).await?.is_some()
                || tx.reservation(&mutation.operation_id).await?.is_some()
            {
                return Err(HostedError::Conflict);
            }
            let head = tx
                .workspace_head(&mutation.scope_key, &mutation.path)
                .await?
                .ok_or(HostedError::NotFound)?;
            storage.authorize_workspace(
                principal,
                &scope,
                &head.revision,
                WorkspaceOperation::Write,
            )?;
            let replay = head.operation_id == mutation.operation_id
                && head.previous_revision == mutation.expected_revision
                && head.object.is_none();
            if !replay && head.object.is_none() {
                return Err(HostedError::NotFound);
            }
            let now = crate::now_epoch_seconds();
            let grace = storage
                .config()
                .limits
                .grant_ttl_seconds
                .max(storage.config().limits.request_timeout_seconds);
            if !tx
                .delete_workspace(&mutation, now, now.saturating_add(grace))
                .await?
            {
                return Err(HostedError::Conflict);
            }
            let deleted = tx
                .workspace_head(&mutation.scope_key, &mutation.path)
                .await?
                .ok_or(HostedError::Unavailable)?;
            tx.commit().await?;
            Ok(head_response(&deleted))
        }
    }
}

pub(crate) fn head_response(head: &WorkspaceHead) -> Value {
    let mut response = absent_response(&head.path);
    response["revision"] = json!(head.revision);
    response["updated_at_unix_seconds"] = json!(head.updated_at);
    if let Some(display_name) = &head.display_name {
        response["display_name"] = json!(display_name);
    }
    if let Some(object) = &head.object {
        response["exists"] = json!(true);
        response["size_bytes"] = json!(object.size_bytes);
        response["sha256"] = json!(object.sha256);
        response["content_type"] = json!(object
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream"));
    }
    response
}

fn absent_response(path: &str) -> Value {
    json!({
        "path":path,
        "exists":false,
        "revision":null,
        "size_bytes":0,
        "sha256":null,
        "content_type":null,
        "updated_at_unix_seconds":null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Value {
        json!({
            "user_issuer":"https://identity.example.test/realms/iq",
            "tenant":"tenant-a","user_subject":"alice","agent_id":"research",
        })
    }

    #[test]
    fn workspace_wire_requires_fixed_explicit_scope_and_rejects_unknown_fields() {
        let mut request = json!({"operation":"stat","scope":scope(),"path":"notes/a.md"});
        assert!(serde_json::from_value::<WorkspaceRequest>(request.clone()).is_ok());
        request["physical_path"] = json!("/Artifacts/other");
        assert!(serde_json::from_value::<WorkspaceRequest>(request).is_err());
        for operation in ["stat", "list", "read", "delete", "complete_upload"] {
            assert!(serde_json::from_value::<WorkspaceRequest>(
                json!({"operation":operation,"path":"notes/a.md"}),
            )
            .is_err());
        }
    }

    #[test]
    fn absent_response_keeps_tombstone_and_unknown_distinguishable() {
        assert_eq!(absent_response("file")["revision"], Value::Null);
        assert_eq!(absent_response("file")["exists"], false);
        assert_eq!(absent_response("file")["size_bytes"], 0);
    }
}
