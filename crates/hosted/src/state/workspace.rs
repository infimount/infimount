//! Mutable logical heads over immutable, accounted publications.
//!
//! A null expected revision matches a path that has never existed. Tombstones
//! retain their revision so deletion and recreation cannot cause an ABA update.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::record_validation::Record;
use super::{object_key, valid_hash, CommittedObject};
use crate::config::{canonical_prefix, valid_identity};
use crate::error::{HostedError, Result};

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

    pub(super) fn matches(&self, current: Option<&WorkspaceHead>) -> bool {
        current.map(|head| head.revision.as_str()) == self.expected_revision.as_deref()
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
