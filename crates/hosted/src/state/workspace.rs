//! Mutable logical heads over immutable, accounted publications.
//!
//! A null expected revision matches a path that has never existed. Tombstones
//! retain their revision so deletion and recreation cannot cause an ABA update.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::record_validation::{jsonb_text_bytes, Record};
use super::{object_key, valid_hash, CommittedObject, GrantRecord, MAX_PROVIDER_REFERENCE_BYTES};
use crate::config::{canonical_prefix, valid_identity};
use crate::error::{HostedError, Result};

// This is the persisted row representation budget in both SQL schemas, not a
// filename-length or cumulative workspace-capacity limit.
const WORKSPACE_HEAD_PAYLOAD_BYTES: usize = 32_768;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMutation {
    pub scope_key: String,
    pub path: String,
    pub expected_revision: Option<String>,
    pub revision: String,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceObjectRef {
    pub storage_id: String,
    pub path: String,
    pub publication_id: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceHead {
    pub scope_key: String,
    pub path: String,
    pub revision: String,
    pub operation_id: String,
    pub previous_revision: Option<String>,
    pub object: Option<WorkspaceObjectRef>,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

pub(super) fn valid_revision(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

pub(super) fn validate_location(scope_key: &str, path: &str) -> Result<()> {
    if !valid_hash(scope_key) || !canonical_prefix(path) {
        return Err(HostedError::InvalidRequest);
    }
    Ok(())
}

pub(super) fn head_key(scope_key: &str, path: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"infimount-workspace-head-v1\0");
    for value in [scope_key, path] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// The half-open lexical range covers descendants, not similarly named siblings.
pub(super) fn list_bounds(
    scope_key: &str,
    prefix: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<(String, Option<String>)> {
    if !valid_hash(scope_key)
        || limit == 0
        || limit > 4096
        || after.is_some_and(|path| !canonical_prefix(path))
    {
        return Err(HostedError::InvalidRequest);
    }
    if prefix.is_empty() {
        return Ok((String::new(), None));
    }
    let directory = prefix.strip_suffix('/').unwrap_or(prefix);
    if !canonical_prefix(directory) {
        return Err(HostedError::InvalidRequest);
    }
    Ok((format!("{directory}/"), Some(format!("{directory}0"))))
}

impl WorkspaceMutation {
    pub fn validate(&self) -> Result<()> {
        validate_location(&self.scope_key, &self.path)?;
        if let Some(name) = &self.display_name {
            crate::workspace_auth::validate_display_name(name)?;
        }
        if !valid_revision(&self.revision)
            || !valid_revision(&self.operation_id)
            || self
                .expected_revision
                .as_deref()
                .is_some_and(|revision| !valid_revision(revision) || revision == self.revision)
        {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
    }

    /// Reject metadata that cannot be committed before accepting an upload.
    /// PostgreSQL renders jsonb with separator spaces, so its persisted text is
    /// slightly larger than SQLite's compact JSON. Validate the stricter form
    /// for both backends, including the widest representable commit timestamp.
    pub(crate) fn validate_publication_metadata(
        &self,
        storage_id: &str,
        object_path: &str,
        size_bytes: u64,
        sha256: &str,
        content_type: Option<&str>,
    ) -> Result<WorkspaceHead> {
        let head = WorkspaceHead {
            scope_key: self.scope_key.clone(),
            path: self.path.clone(),
            revision: self.revision.clone(),
            operation_id: self.operation_id.clone(),
            previous_revision: self.expected_revision.clone(),
            display_name: self.display_name.clone(),
            object: Some(WorkspaceObjectRef {
                storage_id: storage_id.to_owned(),
                path: object_path.to_owned(),
                publication_id: self.operation_id.clone(),
                size_bytes,
                sha256: sha256.to_owned(),
                content_type: content_type.map(str::to_owned),
            }),
            updated_at: i64::MAX as u64,
        };
        head.validate_record()
            .map_err(|_| HostedError::InvalidRequest)?;
        let value = serde_json::to_value(&head).map_err(|_| HostedError::Internal)?;
        if jsonb_text_bytes(&value)? > WORKSPACE_HEAD_PAYLOAD_BYTES {
            return Err(HostedError::Limit);
        }
        Ok(head)
    }

    pub(super) fn matches(&self, current: Option<&WorkspaceHead>) -> bool {
        current.map(|head| head.revision.as_str()) == self.expected_revision.as_deref()
    }
}

impl WorkspaceHead {
    /// A completed grant retains the original mutation and its user-visible
    /// receipt. Check that larger future representation before reserving bytes.
    /// Portable transfers also persist opaque provider version/ETag strings, so
    /// reserve the worst JSON expansion allowed by their existing record bounds.
    pub(crate) fn validate_completed_grant_metadata(
        &self,
        grant: &GrantRecord,
        portable_identity: bool,
    ) -> Result<()> {
        let mut response = crate::workspace::head_response(self);
        response["upload_id"] = serde_json::json!(self.operation_id);
        response["state"] = serde_json::json!("committed");
        response["written_bytes"] = serde_json::json!(self.object.as_ref().map(|o| o.size_bytes));
        let mut completed = grant.clone();
        completed.kind = "completed".into();
        completed.expires_at = i64::MAX as u64;
        completed.data["receipt"] = response;
        completed.data["status"] = serde_json::json!("committed");
        if portable_identity {
            let escaped = "\u{1}".repeat(MAX_PROVIDER_REFERENCE_BYTES);
            completed.data["identity"] = serde_json::json!({
                "size": self.object.as_ref().map(|o| o.size_bytes),
                "version": escaped,
                "etag": escaped,
            });
        }
        completed.validate_record().map_err(|_| HostedError::Limit)
    }
}

impl WorkspaceObjectRef {
    pub(super) fn from_object(
        object: &CommittedObject,
        content_type: Option<&str>,
    ) -> Result<Self> {
        object.validate_record()?;
        crate::storage::validate_content_type(content_type)?;
        Ok(Self {
            storage_id: object.storage_id.clone(),
            path: object.path.clone(),
            publication_id: object.publication_id.clone(),
            size_bytes: object.size_bytes,
            sha256: object.sha256.clone(),
            content_type: content_type.map(str::to_owned),
        })
    }

    pub(super) fn key(&self) -> String {
        object_key(&self.storage_id, &self.path)
    }

    pub(super) fn matches(&self, object: &CommittedObject) -> bool {
        self.storage_id == object.storage_id
            && self.path == object.path
            && self.publication_id == object.publication_id
            && self.size_bytes == object.size_bytes
            && self.sha256 == object.sha256
    }
}

impl Record for WorkspaceHead {
    fn validate_record(&self) -> Result<()> {
        validate_location(&self.scope_key, &self.path).map_err(|_| HostedError::Unavailable)?;
        if let Some(name) = &self.display_name {
            crate::workspace_auth::validate_display_name(name)
                .map_err(|_| HostedError::Unavailable)?;
        }
        if !valid_revision(&self.revision)
            || !valid_revision(&self.operation_id)
            || self
                .previous_revision
                .as_deref()
                .is_some_and(|revision| !valid_revision(revision) || revision == self.revision)
            || self.updated_at == 0
        {
            return Err(HostedError::Unavailable);
        }
        i64::try_from(self.updated_at).map_err(|_| HostedError::Unavailable)?;
        if let Some(object) = &self.object {
            if !valid_identity(&object.storage_id)
                || !canonical_prefix(&object.path)
                || !valid_revision(&object.publication_id)
                || object.publication_id != self.operation_id
                || !valid_hash(&object.sha256)
            {
                return Err(HostedError::Unavailable);
            }
            i64::try_from(object.size_bytes).map_err(|_| HostedError::Unavailable)?;
            crate::storage::validate_content_type(object.content_type.as_deref())
                .map_err(|_| HostedError::Unavailable)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    fn mutation(name: &str) -> WorkspaceMutation {
        WorkspaceMutation {
            scope_key: "a".repeat(64),
            path: "b172d43c-f728-40c3-91e5-c7a93c5f809b".into(),
            expected_revision: None,
            revision: "cfbeab61-dbc3-4704-a4bb-b38dd91a25ce".into(),
            operation_id: "c2713be8-d67a-4fc7-93ac-432017646a1b".into(),
            display_name: Some(name.to_owned()),
        }
    }

    fn validate_name(name: &str) -> Result<()> {
        mutation(name)
            .validate_publication_metadata(
                "storage",
                "private/revision",
                5,
                &"b".repeat(64),
                Some("text/plain"),
            )
            .map(|_| ())
    }

    #[test]
    fn metadata_budget_tracks_both_sql_workspace_head_constraints() {
        let sqlite = include_str!("sqlite_schema.sql")
            .split("CREATE TABLE IF NOT EXISTS infimount_workspace_heads (")
            .nth(1)
            .unwrap();
        let postgres = include_str!("postgres_schema.sql")
            .split("CREATE TABLE IF NOT EXISTS infimount_state.workspace_heads (")
            .nth(1)
            .unwrap();
        assert!(sqlite.lines().nth(2).unwrap().contains(&format!(
            "length(CAST(payload AS BLOB)) <= {WORKSPACE_HEAD_PAYLOAD_BYTES}"
        )));
        assert!(postgres.lines().nth(2).unwrap().contains(&format!(
            "octet_length(payload::text) <= {WORKSPACE_HEAD_PAYLOAD_BYTES}"
        )));
    }

    #[test]
    fn jsonb_size_includes_nested_spaces_escaping_and_utf8() {
        let value = serde_json::json!({"text":"Résumé \"原始\"", "object":{"v":1}, "array":[1, 2]});
        let rendered =
            "{\"array\": [1, 2], \"object\": {\"v\": 1}, \"text\": \"Résumé \\\"原始\\\"\"}";
        assert_eq!(jsonb_text_bytes(&value).unwrap(), rendered.len());
    }

    #[test]
    fn publication_preflight_uses_persisted_bytes_not_filename_characters() {
        assert!(validate_name(&"report-".repeat(4_000)).is_ok());
        assert_eq!(validate_name(&"x".repeat(40_000)), Err(HostedError::Limit));
        assert_eq!(validate_name(&"原".repeat(12_000)), Err(HostedError::Limit));
        assert_eq!(validate_name(&"\"".repeat(20_000)), Err(HostedError::Limit));

        // Find the exact representational boundary rather than embedding a
        // second filename cap. One added byte must turn acceptance into 413.
        let mut lower = 1;
        let mut upper = WORKSPACE_HEAD_PAYLOAD_BYTES;
        while lower + 1 < upper {
            let candidate = (lower + upper) / 2;
            if validate_name(&"x".repeat(candidate)).is_ok() {
                lower = candidate;
            } else {
                upper = candidate;
            }
        }
        assert!(lower > 30_000);
        assert!(validate_name(&"x".repeat(lower)).is_ok());
        assert_eq!(validate_name(&"x".repeat(upper)), Err(HostedError::Limit));
    }

    #[test]
    fn completed_grants_use_the_full_sql_row_budget() {
        let mutation = mutation(&"report-".repeat(4_000));
        let head = mutation
            .validate_publication_metadata(
                "storage",
                "private/revision",
                5,
                &"b".repeat(64),
                Some("text/plain"),
            )
            .unwrap();
        let mut grant = GrantRecord {
            owner: "a".repeat(64),
            canonical: "/storage/private/revision".into(),
            acting_for: None,
            expires_at: 1,
            kind: "upload".into(),
            data: serde_json::json!({"workspace":{"mutation":mutation}, "status":"created"}),
        };
        // Both the original name and the completed receipt plus the largest
        // allowed provider references fit the existing complete SQL row.
        assert!(head
            .validate_completed_grant_metadata(&grant, false)
            .is_ok());
        assert!(head.validate_completed_grant_metadata(&grant, true).is_ok());
        grant.data["padding"] = serde_json::json!("x".repeat(70_000));
        assert!(
            grant.validate_record().is_ok(),
            "old 64KiB data-only limit remains"
        );
        assert_eq!(
            head.validate_completed_grant_metadata(&grant, true),
            Err(HostedError::Limit)
        );
        grant.data["padding"] =
            serde_json::json!("x".repeat(super::super::MAX_GRANT_PAYLOAD_BYTES));
        assert!(grant.validate_record().is_err());

        let sqlite = include_str!("sqlite_schema.sql")
            .split("CREATE TABLE IF NOT EXISTS infimount_grants (")
            .nth(1)
            .unwrap();
        let postgres = include_str!("postgres_schema.sql")
            .split("CREATE TABLE IF NOT EXISTS infimount_state.grants (")
            .nth(1)
            .unwrap();
        let budget = super::super::MAX_GRANT_PAYLOAD_BYTES;
        assert!(sqlite
            .lines()
            .nth(2)
            .unwrap()
            .contains(&format!("<= {budget}")));
        assert!(postgres
            .lines()
            .nth(2)
            .unwrap()
            .contains(&format!("<= {budget}")));
    }
}
