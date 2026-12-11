//! Record validation shared by durable per-record state backends.
use serde::{de::DeserializeOwned, Serialize};

use super::{
    valid_canonical, valid_hash, validate_id, CommittedObject, CursorRecord, GrantRecord,
    OutboxEvent, PublicationReceipt, ReservationRecord, MAX_EVENT_BYTES,
};
use crate::config::{canonical_prefix, valid_identity};
use crate::error::{HostedError, Result};

pub(super) trait Record: Serialize + DeserializeOwned {
    fn validate_record(&self) -> Result<()>;
}

fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| HostedError::Limit)
}

impl Record for GrantRecord {
    fn validate_record(&self) -> Result<()> {
        if !valid_hash(&self.owner)
            || !valid_canonical(&self.canonical)
            || self.expires_at == 0
            || !matches!(self.kind.as_str(), "upload" | "download" | "completed")
            || self.acting_for.as_ref().is_some_and(|value| {
                value.is_empty()
                    || value.len() > 128
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
            || serde_json::to_vec(&self.data).map_or(true, |bytes| bytes.len() > 64 * 1024)
        {
            return Err(HostedError::Unavailable);
        }
        integer(self.expires_at)?;
        Ok(())
    }
}

impl Record for ReservationRecord {
    fn validate_record(&self) -> Result<()> {
        self.validate()?;
        integer(self.size_bytes)?;
        integer(self.expires_at)?;
        Ok(())
    }
}

impl Record for CommittedObject {
    fn validate_record(&self) -> Result<()> {
        validate_id(&self.publication_id)?;
        if !valid_hash(&self.owner)
            || !valid_identity(&self.storage_id)
            || !canonical_prefix(&self.path)
            || !valid_hash(&self.sha256)
            || self.version.as_ref().is_some_and(|v| v.len() > 2048)
            || self.etag.as_ref().is_some_and(|v| v.len() > 2048)
        {
            return Err(HostedError::Unavailable);
        }
        integer(self.size_bytes)?;
        integer(self.committed_at)?;
        if let Some(expiry) = self.expires_at {
            integer(expiry)?;
        }
        Ok(())
    }
}

impl Record for PublicationReceipt {
    fn validate_record(&self) -> Result<()> {
        if !valid_hash(&self.owner) || !valid_hash(&self.object_key) || !valid_hash(&self.sha256) {
            return Err(HostedError::Unavailable);
        }
        integer(self.size_bytes)?;
        integer(self.committed_at)?;
        integer(self.expires_at)?;
        Ok(())
    }
}

impl Record for CursorRecord {
    fn validate_record(&self) -> Result<()> {
        if !valid_hash(&self.owner)
            || !valid_canonical(&self.canonical)
            || self.expires_at == 0
            || self
                .backend
                .as_ref()
                .is_some_and(|backend| backend.len() > 64 * 1024)
        {
            return Err(HostedError::Unavailable);
        }
        integer(self.expires_at)?;
        Ok(())
    }
}

impl Record for OutboxEvent {
    fn validate_record(&self) -> Result<()> {
        let payload = &self.payload;
        validate_id(&payload.event_id)?;
        if payload.schema_version != 1
            || payload.event_type != "artifact.published"
            || !valid_identity(&payload.object.storage_id)
            || !canonical_prefix(&payload.object.path)
            || !valid_hash(&payload.object.sha256)
            || self.attempts > 16
            || self
                .lease_id
                .as_deref()
                .is_some_and(|id| validate_id(id).is_err())
            || serde_json::to_vec(payload).map_or(true, |bytes| bytes.len() > MAX_EVENT_BYTES)
        {
            return Err(HostedError::Unavailable);
        }
        for number in [
            payload.published_at,
            payload.object.size_bytes,
            self.next_attempt_at,
            self.leased_until,
        ] {
            integer(number)?;
        }
        if let Some(time) = self.delivered_at {
            integer(time)?;
        }
        if let Some(time) = self.failed_at {
            integer(time)?;
        }
        Ok(())
    }
}
