//! Bounded startup checks against the actual configured S3 service.
use std::time::Duration;

use futures::TryStreamExt;
use opendal::{ErrorKind, Operator};
use uuid::Uuid;

use crate::error::{HostedError, Result};
use crate::storage::map_storage;

#[cfg(test)]
mod tests;

const PROBE_BYTES: &[u8] = b"infimount conditional create probe";
const REPLACEMENT_BYTES: &[u8] = b"this replacement must be rejected";
const MAX_PROBE_VERSIONS: usize = 16;

/// A capability bit describes the S3 client, not the server. Check the actual
/// bucket before accepting writes. Durable accounting cannot replace provider
/// atomicity against an out-of-band writer or an uncertain publication result.
pub(crate) async fn qualify_create(operator: &Operator) -> Result<()> {
    let key =
        crate::presign::staging_key(crate::now_epoch_seconds() + 60, &Uuid::new_v4().to_string())?;
    let qualified = async {
        operator
            .write_with(&key, PROBE_BYTES)
            .if_not_exists(true)
            .await
            .map_err(map_storage)?;
        match operator
            .write_with(&key, REPLACEMENT_BYTES)
            .if_not_exists(true)
            .await
        {
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::AlreadyExists | ErrorKind::ConditionNotMatch
                ) => {}
            Err(error) => return Err(map_storage(error)),
            Ok(_) => {
                return Err(HostedError::Config(
                    "writable S3 storage must enforce conditional create (If-None-Match: *)",
                ));
            }
        }
        // A rejection alone does not prove that the original object survived.
        let metadata = operator.stat(&key).await.map_err(map_storage)?;
        if metadata.content_length() != PROBE_BYTES.len() as u64 {
            return Err(HostedError::Config(
                "S3 conditional create changed an existing object",
            ));
        }
        let bytes = operator
            .read_with(&key)
            .range(0..PROBE_BYTES.len() as u64)
            .await
            .map_err(map_storage)?;
        if bytes.to_vec() != PROBE_BYTES {
            return Err(HostedError::Config(
                "S3 conditional create changed an existing object",
            ));
        }
        Ok(())
    };
    let result = tokio::time::timeout(Duration::from_secs(15), qualified)
        .await
        .map_err(|_| HostedError::Unavailable)
        .and_then(|result| result);
    // Cleanup is independent of the qualification result, including timeout.
    // A process crash or a write completing after this deadline still needs a
    // private-prefix lifecycle rule. The expiring key also permits stage sweeps.
    tokio::time::timeout(Duration::from_secs(10), cleanup_probe(operator, &key))
        .await
        .map_err(|_| HostedError::Unavailable)??;
    result
}

async fn probe_versions(operator: &Operator, key: &str) -> Result<Vec<Option<String>>> {
    let mut entries = operator
        .lister_with(key)
        .recursive(true)
        .versions(true)
        .deleted(true)
        .limit(MAX_PROBE_VERSIONS)
        .await
        .map_err(map_storage)?;
    let mut versions = Vec::new();
    let mut count = 0;
    while let Some(entry) = entries.try_next().await.map_err(map_storage)? {
        count += 1;
        if count > MAX_PROBE_VERSIONS {
            return Err(HostedError::Limit);
        }
        if entry.path() == key && !entry.metadata().is_dir() {
            versions.push(entry.metadata().version().map(str::to_owned));
        }
    }
    Ok(versions)
}

/// Remove only this random probe's exact versions and delete markers. Never
/// fall back to a bare DELETE after a failed version listing: that can retain
/// the bytes and merely add a marker in a versioned or suspended bucket.
pub(crate) async fn cleanup_probe(operator: &Operator, key: &str) -> Result<()> {
    for version in probe_versions(operator, key).await? {
        let mut request = operator.delete_with(key);
        if let Some(version) = &version {
            // The literal "null" is an exact version in suspended buckets.
            request = request.version(version);
        }
        request.await.map_err(map_storage)?;
    }
    if !probe_versions(operator, key).await?.is_empty() {
        return Err(HostedError::Unavailable);
    }
    match operator.stat(key).await {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(map_storage(error)),
        Ok(_) => Err(HostedError::Unavailable),
    }
}
