//! Explicit S3 bearer transfers. Signatures and URLs are never diagnostic data.
//!
//! The ordinary OpenDAL presigned write API does not carry an exact content
//! length or a SHA-256 checksum. This module signs those headers with the same
//! pinned Reqsign implementation used by OpenDAL. Credentials are explicit and
//! no environment, instance-metadata or filesystem credential chain is used.
use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::{header, HeaderMap, Method, Request};
use base64::{engine::general_purpose::STANDARD, Engine};
use infimount_mcp::StorageRecord;
use opendal::{raw::PresignedRequest, Operator};
use reqsign_aws_v4::{Credential, RequestSigner};
use reqsign_core::SignRequest;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{HostedError, Result};
use crate::storage::map_storage;

pub(crate) const STAGING_PREFIX: &str = ".infimount-hosted-staging/";
const MAX_SIGNED_URL_BYTES: usize = 16 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresignConfig {
    pub max_ttl_seconds: u64,
    pub uploads: bool,
    /// A deployment assertion backed by the provider conformance test. Merely
    /// understanding the S3 API does not prove signature or checksum enforcement.
    pub provider_qualified: bool,
}

impl Default for PresignConfig {
    fn default() -> Self {
        Self {
            max_ttl_seconds: 300,
            uploads: false,
            provider_qualified: false,
        }
    }
}

impl PresignConfig {
    pub fn validate(&self) -> Result<()> {
        if !(1..=900).contains(&self.max_ttl_seconds) {
            return Err(HostedError::Config(
                "presigned transfer TTL must be between 1 and 900 seconds",
            ));
        }
        if !self.provider_qualified {
            return Err(HostedError::Config(
                "presigned delivery requires explicit provider qualification",
            ));
        }
        Ok(())
    }
}

/// Only return this value to the authorized requester. It deliberately has no
/// Debug implementation because its URL is a reusable bearer capability.
#[derive(Clone, Serialize)]
pub(crate) struct SignedTransfer {
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub binding: &'static str,
}

impl SignedTransfer {
    pub(crate) fn expires_at_epoch(&self) -> Result<u64> {
        let url = reqwest::Url::parse(&self.url).map_err(|_| HostedError::Unsupported)?;
        let query = url.query_pairs().collect::<BTreeMap<_, _>>();
        let date = query.get("X-Amz-Date").ok_or(HostedError::Unsupported)?;
        if date.len() != 16
            || !date.is_ascii()
            || date.as_bytes()[8] != b'T'
            || date.as_bytes()[15] != b'Z'
            || !date
                .bytes()
                .enumerate()
                .all(|(index, byte)| index == 8 || index == 15 || byte.is_ascii_digit())
        {
            return Err(HostedError::Unsupported);
        }
        let timestamp = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &date[..4],
            &date[4..6],
            &date[6..8],
            &date[9..11],
            &date[11..13],
            &date[13..15]
        )
        .parse::<reqsign_core::time::Timestamp>()
        .map_err(|_| HostedError::Unsupported)?
        .as_second();
        let start = u64::try_from(timestamp).map_err(|_| HostedError::Unsupported)?;
        let ttl = query
            .get("X-Amz-Expires")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|ttl| (1..=900).contains(ttl))
            .ok_or(HostedError::Unsupported)?;
        start.checked_add(ttl).ok_or(HostedError::Unsupported)
    }

    pub(crate) fn ensure_expires_by(&self, deadline: u64) -> Result<()> {
        let expiry = self.expires_at_epoch()?;
        if expiry > deadline || crate::now_epoch_seconds() >= expiry {
            return Err(HostedError::NotFound);
        }
        Ok(())
    }

    pub(crate) fn from_opendal(request: PresignedRequest, binding: &'static str) -> Result<Self> {
        Self::from_parts(
            request.uri().to_string(),
            request.method(),
            request.header(),
            binding,
        )
    }

    fn from_parts(
        url: String,
        method: &Method,
        headers: &HeaderMap,
        binding: &'static str,
    ) -> Result<Self> {
        if url.len() > MAX_SIGNED_URL_BYTES
            || headers.contains_key(header::AUTHORIZATION)
            || headers.len() > 16
        {
            return Err(HostedError::Unsupported);
        }
        let parsed = reqwest::Url::parse(&url).map_err(|_| HostedError::Unsupported)?;
        let loopback = parsed.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
        if (parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback))
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(HostedError::Unsupported);
        }
        let query = parsed.query_pairs().collect::<BTreeMap<_, _>>();
        if query.get("X-Amz-Algorithm").map(|v| v.as_ref()) != Some("AWS4-HMAC-SHA256")
            || query.get("X-Amz-Signature").is_none_or(|v| v.len() != 64)
            || query
                .get("X-Amz-Expires")
                .and_then(|v| v.parse::<u64>().ok())
                .is_none_or(|ttl| !(1..=900).contains(&ttl))
        {
            return Err(HostedError::Unsupported);
        }
        let signed_headers = query
            .get("X-Amz-SignedHeaders")
            .ok_or(HostedError::Unsupported)?
            .split(';')
            .collect::<Vec<_>>();
        let mut result = BTreeMap::new();
        for (name, value) in headers {
            // HTTP clients generate Host from the URL. Browsers cannot set it.
            if name == header::HOST {
                continue;
            }
            let value = value.to_str().map_err(|_| HostedError::Unsupported)?;
            if value.len() > 4096 || !signed_headers.contains(&name.as_str()) {
                return Err(HostedError::Unsupported);
            }
            result.insert(name.to_string(), value.to_owned());
        }
        if signed_headers
            .iter()
            .any(|name| *name != "host" && !result.contains_key(*name))
        {
            return Err(HostedError::Unsupported);
        }
        Ok(Self {
            url,
            method: method.to_string(),
            headers: result,
            binding,
        })
    }
}

pub(crate) fn staging_key(expires_epoch: u64, id: &str) -> Result<String> {
    let uuid = Uuid::parse_str(id).map_err(|_| HostedError::InvalidRequest)?;
    if uuid.hyphenated().to_string() != id
        || uuid.get_version() != Some(uuid::Version::Random)
        || expires_epoch == 0
    {
        return Err(HostedError::InvalidRequest);
    }
    Ok(format!("{STAGING_PREFIX}{expires_epoch:020}/{id}"))
}

pub(crate) fn staging_expiry(key: &str) -> Result<u64> {
    let suffix = key
        .strip_prefix(STAGING_PREFIX)
        .ok_or(HostedError::InvalidRequest)?;
    let (epoch, id) = suffix.split_once('/').ok_or(HostedError::InvalidRequest)?;
    if epoch.len() != 20 || !epoch.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(HostedError::InvalidRequest);
    }
    let epoch = epoch.parse().map_err(|_| HostedError::InvalidRequest)?;
    if staging_key(epoch, id)? != key {
        return Err(HostedError::InvalidRequest);
    }
    Ok(epoch)
}

fn checksum_base64(hex: &str) -> Result<String> {
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(HostedError::InvalidRequest);
    }
    let mut bytes = [0; 32];
    for (index, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .map_err(|_| HostedError::InvalidRequest)?;
    }
    Ok(STANDARD.encode(bytes))
}

pub(crate) struct S3Presigner {
    signer: RequestSigner,
    credential: Credential,
}

impl S3Presigner {
    pub(crate) fn from_record(record: &StorageRecord) -> Result<Self> {
        if record.backend != "s3" {
            return Err(HostedError::Unsupported);
        }
        let field = |name| {
            record.config[name]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or(HostedError::Config(
                    "explicit S3 signer configuration missing",
                ))
        };
        Ok(Self {
            signer: RequestSigner::new("s3", field("region")?),
            credential: Credential {
                access_key_id: field("accessKeyId")?.to_owned(),
                secret_access_key: field("secretAccessKey")?.to_owned(),
                ..Credential::default()
            },
        })
    }

    async fn unsigned_url(&self, operator: &Operator, key: &str) -> Result<reqwest::Url> {
        // Reuse OpenDAL's endpoint, bucket addressing and path escaping. The
        // configured endpoint has no query. This S3 PUT has only SigV4 query
        // parameters, which are removed before signing the complete request.
        let request = operator
            .presign_write(key, Duration::from_secs(1))
            .await
            .map_err(map_storage)?;
        let mut url = reqwest::Url::parse(&request.uri().to_string())
            .map_err(|_| HostedError::Unsupported)?;
        if url
            .query_pairs()
            .any(|(name, _)| !name.starts_with("X-Amz-"))
        {
            return Err(HostedError::Unsupported);
        }
        url.set_query(None);
        Ok(url)
    }

    pub(crate) async fn upload(
        &self,
        operator: &Operator,
        stage_key: &str,
        size: u64,
        sha256: &str,
        ttl_seconds: u64,
    ) -> Result<SignedTransfer> {
        let expiry = staging_expiry(stage_key)?;
        if !(1..=900).contains(&ttl_seconds) {
            return Err(HostedError::InvalidRequest);
        }
        let url = self.unsigned_url(operator, stage_key).await?;
        let ttl_seconds = ttl_seconds.min(expiry.saturating_sub(crate::now_epoch_seconds()));
        if ttl_seconds == 0 {
            return Err(HostedError::NotFound);
        }
        let mut parts = Request::put(url.as_str())
            .header(header::CONTENT_LENGTH, size)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::IF_NONE_MATCH, "*")
            .header("x-amz-checksum-sha256", checksum_base64(sha256)?)
            .body(())
            .map_err(|_| HostedError::InvalidRequest)?
            .into_parts()
            .0;
        self.signer
            .sign_request(
                &opendal::raw::reqsign_context(),
                &mut parts,
                Some(&self.credential),
                Some(Duration::from_secs(ttl_seconds)),
            )
            .await
            .map_err(|_| HostedError::Unavailable)?;
        let signed = SignedTransfer::from_parts(
            parts.uri.to_string(),
            &parts.method,
            &parts.headers,
            "length_sha256_create_only_stage",
        )?;
        // Even a wall-clock second boundary crossed during signing must not
        // make the reusable capability outlive its durable grant record.
        signed.ensure_expires_by(expiry)?;
        Ok(signed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_signer() -> (Operator, S3Presigner) {
        let operator = Operator::new(
            opendal::services::S3::default()
                .bucket("presign-fixture")
                .region("us-east-1")
                .endpoint("http://127.0.0.1:9")
                .access_key_id("synthetic-access-key")
                .secret_access_key("synthetic-secret-key")
                .disable_config_load()
                .disable_ec2_metadata(),
        )
        .unwrap();
        let signer = S3Presigner {
            signer: RequestSigner::new("s3", "us-east-1"),
            credential: Credential {
                access_key_id: "synthetic-access-key".into(),
                secret_access_key: "synthetic-secret-key".into(),
                ..Credential::default()
            },
        };
        (operator, signer)
    }

    #[tokio::test]
    async fn put_capability_signs_every_byte_and_publication_constraint() {
        let (operator, signer) = fixture_signer();
        let key = staging_key(
            crate::now_epoch_seconds() + 60,
            "c12b85f2-b3ae-4ef8-bc4d-48c4d5891b75",
        )
        .unwrap();
        let signed = signer
            .upload(
                &operator,
                &key,
                0,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                30,
            )
            .await
            .unwrap();
        let url = reqwest::Url::parse(&signed.url).unwrap();
        let query = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(signed.method, "PUT");
        assert_eq!(url.path(), format!("/presign-fixture/{key}"));
        assert_eq!(query["X-Amz-Expires"], "30");
        assert_eq!(
            query["X-Amz-SignedHeaders"],
            "content-length;content-type;host;if-none-match;x-amz-checksum-sha256"
        );
        assert_eq!(signed.headers["content-length"], "0");
        assert_eq!(signed.headers["if-none-match"], "*");
        assert_eq!(signed.headers["content-type"], "application/octet-stream");
        assert_eq!(
            signed.headers["x-amz-checksum-sha256"],
            "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
        assert!(!signed.headers.contains_key("authorization"));
        assert!(!signed.headers.contains_key("host"));
        assert!(!signed.url.contains("synthetic-secret-key"));
        assert!(signed
            .ensure_expires_by(crate::now_epoch_seconds() + 60)
            .is_ok());
        assert_eq!(signed.ensure_expires_by(1), Err(HostedError::NotFound));
        assert!(signed.expires_at_epoch().unwrap() > crate::now_epoch_seconds());

        // The response contract may not omit a required signed header, even
        // when its URL and signature are otherwise syntactically valid.
        assert!(matches!(
            SignedTransfer::from_parts(
                signed.url.clone(),
                &Method::PUT,
                &HeaderMap::new(),
                signed.binding
            ),
            Err(HostedError::Unsupported)
        ));
        assert!(matches!(
            signer
                .upload(&operator, "tenants/t1/final.bin", 0, &"0".repeat(64), 30)
                .await,
            Err(HostedError::InvalidRequest)
        ));
        assert!(matches!(
            signer
                .upload(&operator, &key, 0, &"0".repeat(64), 901)
                .await,
            Err(HostedError::InvalidRequest)
        ));
    }

    #[test]
    fn canonical_private_stage_keys_and_explicit_provider_qualification() {
        let id = "c12b85f2-b3ae-4ef8-bc4d-48c4d5891b75";
        let key = staging_key(1_800_000_000, id).unwrap();
        assert_eq!(staging_expiry(&key).unwrap(), 1_800_000_000);
        for invalid in [
            "tenants/t1/published",
            ".infimount-hosted-staging/1800000000/c12b85f2-b3ae-4ef8-bc4d-48c4d5891b75",
            ".infimount-hosted-staging/00000000001800000000/../published",
            ".infimount-hosted-staging/00000000001800000000/C12B85F2-B3AE-4EF8-BC4D-48C4D5891B75",
        ] {
            assert_eq!(staging_expiry(invalid), Err(HostedError::InvalidRequest));
        }
        assert!(PresignConfig::default().validate().is_err());
        assert!(PresignConfig {
            provider_qualified: true,
            ..PresignConfig::default()
        }
        .validate()
        .is_ok());
        assert!(PresignConfig {
            max_ttl_seconds: 901,
            provider_qualified: true,
            ..PresignConfig::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn checksums_are_exact_sha256_and_not_arbitrary_header_text() {
        assert_eq!(
            checksum_base64("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
                .unwrap(),
            "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
        for invalid in ["", "a", &"G".repeat(64), &"a".repeat(65)] {
            assert_eq!(checksum_base64(invalid), Err(HostedError::InvalidRequest));
        }
    }
}
