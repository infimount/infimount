//! Explicit, bounded configuration for the independent hosted process.
//!
//! No desktop registry, keyring, or ambient provider credential lookup is used.
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use infimount_core::{
    contains_plaintext_secrets, discover_secret_field_names, is_secret_field_name,
};
use infimount_mcp::policy::MCP_POLICY_VERSION;
use infimount_mcp::registry::{StorageRecord, STORAGE_RECORD_SCHEMA_VERSION};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::{HostedError, Result};

pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_SECRET_BYTES: usize = 64 * 1024;
const STAGING_SEGMENT: &str = ".infimount-hosted-staging";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedConfig {
    pub public_url: String,
    pub listen: SocketAddr,
    #[serde(default)]
    pub allow_non_loopback: bool,
    pub auth: AuthConfig,
    pub storages: Vec<StorageConfig>,
    pub grants: Vec<Grant>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub delivery: crate::delegation::DeliveryConfig,
    #[serde(default)]
    pub telemetry: crate::telemetry::TelemetryConfig,
    #[serde(default)]
    pub audit: crate::audit::AuditConfig,
    #[serde(default)]
    pub state: crate::state::StateConfig,
    #[serde(default)]
    pub events: crate::events::EventsConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<crate::workspace_auth::WorkspaceConfig>,
    /// An explicitly initialized PostgreSQL deployment with shared immutable
    /// workspace content. The state root is disposable, private pod scratch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replication: Option<ReplicationConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplicationConfig {
    pub deployment_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: String,
    #[serde(default = "default_token_lifetime")]
    pub max_token_lifetime_seconds: u64,
    #[serde(default = "default_jwks_cache")]
    pub jwks_cache_seconds: u64,
    #[serde(default = "default_jwks_refresh")]
    pub jwks_refresh_min_seconds: u64,
    /// Explicit service identities whose provider profile and tenant are pinned
    /// by the operator. Other tokens retain the strict RFC 9068 contract.
    #[serde(default)]
    pub service_clients: Vec<ServiceClientProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceClientProfile {
    pub profile: ServiceTokenProfile,
    pub subject: String,
    pub client_id: String,
    pub tenant: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTokenProfile {
    Rfc9068,
    Keycloak,
}

fn default_token_lifetime() -> u64 {
    3600
}
fn default_jwks_cache() -> u64 {
    300
}
fn default_jwks_refresh() -> u64 {
    30
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(deserialize_with = "deserialize_storage_record")]
    pub record: StorageRecord,
    #[serde(default)]
    pub credentials: BTreeMap<String, SecretRef>,
    #[serde(default)]
    pub dedicated_local: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SecretRef {
    Env { name: String },
    File { path: PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub issuer: String,
    pub subject: String,
    pub tenant: String,
    #[serde(default)]
    pub client_id: Option<String>,
    pub storage_id: String,
    pub prefix: String,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub create: bool,
    #[serde(default)]
    pub download: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub json_bytes: usize,
    pub inline_bytes: usize,
    pub transfer_bytes: usize,
    pub staging_bytes: usize,
    pub principal_staging_bytes: usize,
    pub chunk_bytes: usize,
    pub global_concurrency: usize,
    pub principal_concurrency: usize,
    pub max_grants: usize,
    pub max_grants_per_principal: usize,
    pub grant_ttl_seconds: u64,
    pub request_timeout_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            json_bytes: 6 * 1024 * 1024,
            inline_bytes: 4 * 1024 * 1024,
            transfer_bytes: 128 * 1024 * 1024,
            staging_bytes: 512 * 1024 * 1024,
            principal_staging_bytes: 128 * 1024 * 1024,
            chunk_bytes: 1024 * 1024,
            global_concurrency: 16,
            principal_concurrency: 4,
            max_grants: 256,
            max_grants_per_principal: 16,
            grant_ttl_seconds: 300,
            request_timeout_seconds: 60,
        }
    }
}

impl HostedConfig {
    pub fn from_file(path: &Path) -> Result<Self> {
        let bytes = read_bounded(path, MAX_CONFIG_BYTES)
            .map_err(|_| HostedError::Config("configuration file is unreadable or oversized"))?;
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|_| HostedError::Config("configuration JSON is invalid"))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let public = https_url(&self.public_url)?;
        if self.public_url != public.origin().ascii_serialization() {
            return Err(HostedError::Config(
                "public_url must be a canonical HTTPS origin",
            ));
        }
        if !self.listen.ip().is_loopback() && !self.allow_non_loopback {
            return Err(HostedError::Config(
                "non-loopback listen requires explicit opt-in",
            ));
        }
        self.auth.validate()?;
        if self.auth.audience != format!("{}/mcp", self.public_url) {
            return Err(HostedError::Config(
                "audience must equal public_url plus /mcp",
            ));
        }
        self.limits.validate()?;
        self.delivery.validate()?;
        self.telemetry.validate()?;
        self.audit.validate(&self.auth.issuer)?;
        self.state.validate()?;
        self.events.validate()?;
        if self.events.enabled() && !self.state.enabled() {
            return Err(HostedError::Config(
                "publish events require shared durable state",
            ));
        }
        if let crate::delegation::DeliveryConfig::Presigned { options } = &self.delivery {
            if options.uploads && !self.state.enabled() {
                return Err(HostedError::Config(
                    "presigned uploads require shared durable state",
                ));
            }
        }
        let managed_workspace_only = self.workspace.is_some()
            && self.grants.is_empty()
            && (self.state.is_sqlite() || self.state.is_postgres())
            && matches!(self.delivery, crate::delegation::DeliveryConfig::Proxy {})
            && !self.events.enabled();
        if self.state.enabled()
            && self.storages.iter().any(|storage| {
                storage.record.backend != "s3"
                    && !(managed_workspace_only && storage.record.backend == "local")
            })
        {
            return Err(HostedError::Config(
                "durable local content requires a proxy-only SQL workspace deployment",
            ));
        }
        if let Some(replication) = &self.replication {
            if !self.state.is_postgres()
                || !managed_workspace_only
                || !uuid::Uuid::parse_str(&replication.deployment_id)
                    .is_ok_and(|id| id.to_string() == replication.deployment_id)
            {
                return Err(HostedError::Config(
                    "replication requires PostgreSQL, a canonical deployment UUID, proxy workspaces, and no artifact grants or events",
                ));
            }
        }
        if self.storages.is_empty() {
            return Err(HostedError::Config("at least one storage is required"));
        }
        if self.grants.is_empty() && self.workspace.is_none() {
            return Err(HostedError::Config(
                "artifact grants or workspace authority are required",
            ));
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for storage in &self.storages {
            storage.validate()?;
            if !ids.insert(storage.record.id.as_str())
                || !names.insert(storage.record.name.as_str())
            {
                return Err(HostedError::Config("storage identities must be unique"));
            }
        }
        let mut grant_keys = HashSet::new();
        for grant in &self.grants {
            grant.validate()?;
            if grant.issuer != self.auth.issuer || !ids.contains(grant.storage_id.as_str()) {
                return Err(HostedError::Config(
                    "grant issuer or storage is not configured",
                ));
            }
            if !grant_keys.insert((
                &grant.issuer,
                &grant.subject,
                &grant.tenant,
                &grant.client_id,
                &grant.storage_id,
                &grant.prefix,
            )) {
                return Err(HostedError::Config("duplicate principal grant"));
            }
        }
        if self
            .state
            .quotas()
            .iter()
            .any(|rule| !ids.contains(rule.storage_id.as_str()))
            || self
                .state
                .retention()
                .iter()
                .any(|rule| !ids.contains(rule.storage_id.as_str()))
        {
            return Err(HostedError::Config(
                "shared state policy references unknown storage",
            ));
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate(self)?;
        }
        Ok(())
    }
}

impl AuthConfig {
    pub fn validate(&self) -> Result<()> {
        https_url(&self.issuer)?;
        https_url(&self.audience)?;
        https_url(&self.jwks_url)?;
        if !(60..=3600).contains(&self.max_token_lifetime_seconds)
            || !(30..=3600).contains(&self.jwks_cache_seconds)
            || !(5..=300).contains(&self.jwks_refresh_min_seconds)
            || self.jwks_refresh_min_seconds * 2 > self.jwks_cache_seconds
        {
            return Err(HostedError::Config(
                "authentication limits are outside the supported range",
            ));
        }
        let mut identities = HashSet::new();
        for client in &self.service_clients {
            if !valid_identity(&client.subject)
                || !valid_identity(&client.client_id)
                || !valid_identity(&client.tenant)
                || !identities.insert((&client.subject, &client.client_id))
            {
                return Err(HostedError::Config(
                    "service token identities must be valid and unique",
                ));
            }
        }
        Ok(())
    }
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        let inline_json_bytes = self
            .inline_bytes
            .div_ceil(3)
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_add(1024));
        if self.inline_bytes == 0
            || self.json_bytes < 1024
            // Inline JSON is buffered, so its configured envelope must fit a
            // Rust allocation and the base64 expansion must not wrap.
            || isize::try_from(self.json_bytes).is_err()
            || inline_json_bytes.is_none_or(|bytes| bytes > self.json_bytes)
            || self.transfer_bytes < self.inline_bytes
            || self.principal_staging_bytes < self.transfer_bytes
            || self.staging_bytes < self.principal_staging_bytes
            // Indexed accounting stores bytes in signed 64-bit counters.
            || i64::try_from(self.staging_bytes).is_err()
            || self.chunk_bytes == 0
            || self.chunk_bytes > self.transfer_bytes
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.global_concurrency)
            || self.principal_concurrency == 0
            || self.principal_concurrency > self.global_concurrency
            || self.max_grants == 0
            || i64::try_from(self.max_grants).is_err()
            || self.max_grants_per_principal == 0
            || self.max_grants_per_principal > self.max_grants
            || !(1..=900).contains(&self.grant_ttl_seconds)
            || !(1..=300).contains(&self.request_timeout_seconds)
        {
            return Err(HostedError::Config(
                "resource limits are outside the supported range",
            ));
        }
        Ok(())
    }
}

impl StorageConfig {
    pub fn validate(&self) -> Result<()> {
        let record = &self.record;
        if !valid_identity(&record.id)
            || !valid_identity(&record.name)
            || record.name.len() > 255
            || matches!(
                record.name.as_str(),
                "." | ".." | ".infimount-hosted-stage" | ".infimount-hosted-staging"
            )
            || record.name.contains(['/', '\\', '%'])
            || record.schema_version != STORAGE_RECORD_SCHEMA_VERSION
            || record.revision == 0
            || record.secret_ref.is_some()
            || !record.secret_fields.is_empty()
            || record.mcp_policy.version != MCP_POLICY_VERSION
            || !record.mcp_policy.allowed_paths.is_empty()
        {
            return Err(HostedError::Config(
                "storage record identity or schema is invalid",
            ));
        }
        let config = record
            .config
            .as_object()
            .ok_or(HostedError::Config("storage config must be an object"))?;
        let secret_names = discover_secret_field_names();
        if contains_plaintext_secrets(&record.config, &secret_names) {
            return Err(HostedError::Config(
                "credentials must use explicit secret references",
            ));
        }
        if config.values().any(|value| {
            value
                .as_str()
                .is_none_or(|value| value.len() > 4096 || value.chars().any(char::is_control))
        }) {
            return Err(HostedError::Config(
                "storage config values must be bounded strings",
            ));
        }
        for rule in &record.mcp_policy.rules {
            if !valid_identity(&rule.id)
                || (!rule.prefix.is_empty() && !canonical_prefix(&rule.prefix))
            {
                return Err(HostedError::Config("policy prefixes must be canonical"));
            }
        }
        for prefix in &record.mcp_policy.denied_paths {
            if !prefix.is_empty() && !canonical_prefix(prefix) {
                return Err(HostedError::Config("policy prefixes must be canonical"));
            }
        }
        match record.backend.as_str() {
            "local" => {
                if !self.dedicated_local
                    || !self.credentials.is_empty()
                    || config.keys().any(|key| key != "root")
                {
                    return Err(HostedError::Config(
                        "local storage requires a dedicated root",
                    ));
                }
                let root =
                    config
                        .get("root")
                        .and_then(Value::as_str)
                        .ok_or(HostedError::Config(
                            "local storage requires an absolute root",
                        ))?;
                if !Path::new(root).is_absolute() || root == "/" || root.contains('\0') {
                    return Err(HostedError::Config(
                        "local storage requires an absolute dedicated root",
                    ));
                }
            }
            "s3" => {
                if self.dedicated_local
                    || config.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            "bucket" | "bucketName" | "region" | "endpoint"
                        )
                    })
                    || self.credentials.len() != 2
                    || !self.credentials.contains_key("accessKeyId")
                    || !self.credentials.contains_key("secretAccessKey")
                {
                    return Err(HostedError::Config(
                        "S3 storage requires explicit access key references",
                    ));
                }
                let bucket = config.get("bucket");
                let bucket_name = config.get("bucketName");
                if bucket
                    .or(bucket_name)
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.is_empty() || value.trim() != value)
                    || matches!((bucket, bucket_name), (Some(left), Some(right)) if left != right)
                {
                    return Err(HostedError::Config(
                        "S3 storage requires one unambiguous explicit bucket",
                    ));
                }
                if ["region", "endpoint"].into_iter().any(|field| {
                    config
                        .get(field)
                        .and_then(Value::as_str)
                        .is_none_or(|value| value.is_empty() || value.trim() != value)
                }) {
                    return Err(HostedError::Config(
                        "S3 storage requires an explicit region and endpoint",
                    ));
                }
                if let Some(endpoint) = config.get("endpoint") {
                    let endpoint = endpoint
                        .as_str()
                        .ok_or(HostedError::Config("S3 endpoint is invalid"))?;
                    let url = reqwest::Url::parse(endpoint)
                        .map_err(|_| HostedError::Config("S3 endpoint is invalid"))?;
                    let loopback = url.host_str().is_some_and(|host| {
                        host == "localhost"
                            || host
                                .parse::<std::net::IpAddr>()
                                .is_ok_and(|ip| ip.is_loopback())
                    });
                    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
                        || !url.username().is_empty()
                        || url.password().is_some()
                        || url.query().is_some()
                        || url.fragment().is_some()
                    {
                        return Err(HostedError::Config(
                            "S3 endpoint requires HTTPS outside loopback",
                        ));
                    }
                }
            }
            _ => {
                return Err(HostedError::Config(
                    "hosted storage backend is not qualified",
                ))
            }
        }
        for (field, secret) in &self.credentials {
            if !is_secret_field_name(field, &secret_names) || config.contains_key(field) {
                return Err(HostedError::Config(
                    "credential reference field is invalid or duplicated",
                ));
            }
            secret.validate()?;
        }
        Ok(())
    }

    pub fn resolved_record(&self) -> Result<StorageRecord> {
        self.validate()?;
        let mut record = self.record.clone();
        let config = record
            .config
            .as_object_mut()
            .ok_or(HostedError::Config("storage config must be an object"))?;
        for (name, secret) in &self.credentials {
            config.insert(name.clone(), Value::String(secret.resolve()?));
        }
        Ok(record)
    }
}

impl SecretRef {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Env { name }
                if !name.is_empty()
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
            {
                Ok(())
            }
            Self::File { path } if path.is_absolute() => Ok(()),
            _ => Err(HostedError::Config("secret reference is invalid")),
        }
    }

    pub(crate) fn resolve(&self) -> Result<String> {
        self.validate()?;
        let bytes = match self {
            Self::Env { name } => std::env::var(name)
                .map(String::into_bytes)
                .map_err(|_| HostedError::Config("referenced credential is unavailable"))?,
            Self::File { path } => read_bounded(path, MAX_SECRET_BYTES)
                .map_err(|_| HostedError::Config("referenced credential is unavailable"))?,
        };
        if bytes.is_empty() || bytes.len() > MAX_SECRET_BYTES {
            return Err(HostedError::Config(
                "referenced credential is empty or oversized",
            ));
        }
        let value = String::from_utf8(bytes)
            .map_err(|_| HostedError::Config("referenced credential is not UTF-8"))?;
        let value = value.trim_end_matches(['\r', '\n']).to_string();
        if value.is_empty() || value.contains('\0') {
            return Err(HostedError::Config("referenced credential is invalid"));
        }
        Ok(value)
    }
}

impl Grant {
    fn validate(&self) -> Result<()> {
        if !valid_identity(&self.subject)
            || !valid_identity(&self.tenant)
            || self
                .client_id
                .as_deref()
                .is_some_and(|value| !valid_identity(value))
            || !canonical_prefix(&self.prefix)
            || !(self.read || self.create || self.download)
        {
            return Err(HostedError::Config("principal grant is invalid"));
        }
        Ok(())
    }
}

pub(crate) fn valid_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

pub(crate) fn canonical_prefix(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 2048
        && value.trim() == value
        && !value.contains(['\\', '%'])
        && !value.chars().any(char::is_control)
        && value.split('/').all(|segment| {
            !segment.is_empty()
                && segment.len() <= 255
                && segment != "."
                && segment != ".."
                && segment != STAGING_SEGMENT
                && segment != ".infimount-hosted-stage"
        })
}

pub(crate) fn https_url(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value)
        .map_err(|_| HostedError::Config("absolute HTTPS URL required"))?;
    if value.len() > 2048
        || value.trim() != value
        || url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(HostedError::Config(
            "absolute HTTPS URL without credentials or query required",
        ));
    }
    Ok(url)
}

fn read_bounded(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("regular file required"));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::other("file exceeds limit"));
    }
    Ok(bytes)
}

fn reject_unknown(value: &Value, allowed: &[&str]) -> std::result::Result<(), &'static str> {
    let map = value.as_object().ok_or("object required")?;
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("unknown configuration field");
    }
    Ok(())
}

fn check_confirmation_fields(value: &Value) -> std::result::Result<(), &'static str> {
    reject_unknown(
        value,
        &[
            "require_for_write",
            "require_for_overwrite",
            "require_for_delete",
            "require_for_version_delete",
            "require_for_presign",
            "require_for_cross_storage_copy",
        ],
    )
}

fn deserialize_storage_record<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<StorageRecord, D::Error> {
    // Desktop's legacy structs accept unknown fields for migration. Hosted
    // startup rejects typos rather than silently weakening a configured rule.
    let value = Value::deserialize(deserializer)?;
    let validate = || -> std::result::Result<(), &'static str> {
        reject_unknown(
            &value,
            &[
                "schema_version",
                "id",
                "name",
                "backend",
                "config",
                "secret_ref",
                "secret_fields",
                "enabled",
                "mcp_exposed",
                "read_only",
                "mcp_policy",
                "revision",
                "created_at",
                "updated_at",
            ],
        )?;
        if let Some(policy) = value.get("mcp_policy") {
            reject_unknown(
                policy,
                &[
                    "version",
                    "default_access",
                    "rules",
                    "denied_paths",
                    "confirmation_rules",
                    "allowed_paths",
                ],
            )?;
            if let Some(confirmations) = policy.get("confirmation_rules") {
                check_confirmation_fields(confirmations)?;
            }
            if let Some(rules) = policy.get("rules").and_then(Value::as_array) {
                for rule in rules {
                    reject_unknown(
                        rule,
                        &["id", "prefix", "access", "source", "confirmation_rules"],
                    )?;
                    if let Some(source) = rule.get("source") {
                        reject_unknown(source, &["kind", "workspace_id"])?;
                    }
                    if let Some(confirmations) = rule
                        .get("confirmation_rules")
                        .filter(|value| !value.is_null())
                    {
                        check_confirmation_fields(confirmations)?;
                    }
                }
            }
        }
        Ok(())
    };
    validate().map_err(serde::de::Error::custom)?;
    serde_json::from_value(value).map_err(|_| serde::de::Error::custom("invalid storage record"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn fixture(root: &Path) -> HostedConfig {
        let mut record =
            StorageRecord::new("Artifacts".into(), "local".into(), json!({"root":root}));
        record.id = "storage-a".into();
        record.mcp_exposed = true;
        HostedConfig {
            public_url: "https://storage.example.test".into(),
            listen: "127.0.0.1:8080".parse().unwrap(),
            allow_non_loopback: false,
            auth: crate::auth::test_support::config(),
            storages: vec![StorageConfig {
                record,
                credentials: BTreeMap::new(),
                dedicated_local: true,
            }],
            grants: vec![Grant {
                issuer: "https://issuer.example.test".into(),
                subject: "alice".into(),
                tenant: "tenant-a".into(),
                client_id: Some("agent".into()),
                storage_id: "storage-a".into(),
                prefix: "tenant-a/alice".into(),
                read: true,
                create: false,
                download: false,
            }],
            limits: Limits::default(),
            delivery: Default::default(),
            telemetry: Default::default(),
            audit: Default::default(),
            state: Default::default(),
            events: Default::default(),
            workspace: None,
            replication: None,
        }
    }

    #[test]
    fn canonical_configuration_round_trips_without_desktop_state() {
        let dir = TempDir::new().unwrap();
        let config = fixture(dir.path());
        config.validate().unwrap();
        let path = dir.path().join("hosted.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let loaded = HostedConfig::from_file(&path).unwrap();
        assert_eq!(loaded.grants[0].prefix, "tenant-a/alice");
        assert_eq!(
            loaded.storages[0].resolved_record().unwrap().secret_ref,
            None
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let mut old_configuration = serde_json::to_value(config).unwrap();
        old_configuration.as_object_mut().unwrap().remove("audit");
        let old: HostedConfig = serde_json::from_value(old_configuration).unwrap();
        assert!(old.audit.acting_for_clients.is_empty());
        old.validate().unwrap();
    }

    #[test]
    fn configuration_collections_have_no_legacy_count_ceiling() {
        let dir = TempDir::new().unwrap();
        let mut config = fixture(dir.path());
        let storage = config.storages[0].clone();
        config.storages = (0..65)
            .map(|index| {
                let mut storage = storage.clone();
                storage.record.id = format!("storage-{index}");
                storage.record.name = format!("Artifacts {index}");
                storage
            })
            .collect();
        let grant = config.grants[0].clone();
        config.grants = (0..1025)
            .map(|index| {
                let mut grant = grant.clone();
                grant.storage_id = "storage-0".into();
                grant.subject = format!("user-{index}");
                grant.prefix = format!("tenant-a/user-{index}");
                grant
            })
            .collect();
        config.auth.service_clients = (0..1025)
            .map(|index| ServiceClientProfile {
                profile: ServiceTokenProfile::Keycloak,
                subject: format!("service-{index}"),
                client_id: format!("client-{index}"),
                tenant: "tenant-a".into(),
            })
            .collect();

        let bytes = serde_json::to_vec(&config).unwrap();
        assert!(bytes.len() < MAX_CONFIG_BYTES);
        let path = dir.path().join("hosted.json");
        std::fs::write(&path, bytes).unwrap();
        let loaded = HostedConfig::from_file(&path).unwrap();
        assert_eq!(loaded.storages.len(), 65);
        assert_eq!(loaded.grants.len(), 1025);
        assert_eq!(loaded.auth.service_clients.len(), 1025);

        let mut invalid = config.clone();
        invalid.storages[64].record.id = config.storages[0].record.id.clone();
        assert!(invalid.validate().is_err());
        let mut invalid = config.clone();
        invalid.grants[1024] = config.grants[0].clone();
        assert!(invalid.validate().is_err());
        let mut invalid = config.clone();
        invalid.grants[1024].subject = "invalid\nsubject".into();
        assert!(invalid.validate().is_err());
        let mut invalid = config.clone();
        invalid.auth.service_clients[1024] = config.auth.service_clients[0].clone();
        assert!(invalid.validate().is_err());
        let mut invalid = config.clone();
        invalid.auth.service_clients[1024].tenant = "invalid\ntenant".into();
        assert!(invalid.validate().is_err());
        let mut invalid = config.clone();
        invalid.storages.clear();
        assert!(invalid.validate().is_err());
        config.grants.clear();
        assert!(config.validate().is_err());
    }

    #[test]
    fn checked_in_deployment_examples_match_the_actual_schema() {
        for example in [
            include_str!("../../../deploy/hosted/example-local.json"),
            include_str!("../../../deploy/hosted/example-s3.json"),
        ] {
            let config: HostedConfig = serde_json::from_str(example).unwrap();
            config.validate().unwrap();
            assert_eq!(config.grants.len(), 2);
            assert_ne!(config.grants[0].tenant, config.grants[1].tenant);
            assert_ne!(config.grants[0].prefix, config.grants[1].prefix);
        }
    }

    #[test]
    fn indexed_state_examples_are_interchangeable_without_changing_authority() {
        let sqlite: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-sqlite-s3.json"
        ))
        .unwrap();
        let postgres: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-postgres-s3.json"
        ))
        .unwrap();
        sqlite.validate().unwrap();
        postgres.validate().unwrap();
        assert!(sqlite.state.is_sqlite());
        assert!(postgres.state.is_postgres());
        assert_eq!(
            crate::storage::state_fingerprints(&sqlite, true).unwrap(),
            crate::storage::state_fingerprints(&postgres, true).unwrap()
        );
        let mut changed = serde_json::to_value(sqlite).unwrap();
        changed["state"]["capacities"]["max_receipts"] = json!(100_001);
        let changed: HostedConfig = serde_json::from_value(changed).unwrap();
        assert_eq!(
            crate::storage::state_fingerprints(&changed, true)
                .unwrap()
                .0,
            crate::storage::state_fingerprints(&postgres, true)
                .unwrap()
                .0
        );
        let mut legacy = serde_json::to_value(fixture(TempDir::new().unwrap().path())).unwrap();
        legacy.as_object_mut().unwrap().remove("state");
        let legacy: HostedConfig = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.state.enabled());
    }

    #[test]
    fn s3_rejects_root_instead_of_silently_ignoring_a_namespace_boundary() {
        let mut config: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        config.validate().unwrap();
        config.storages[0].record.config["root"] = json!("tenant-boundary");
        assert!(config.validate().is_err());
    }

    #[test]
    fn s3_requires_explicit_destination_without_ambient_fallback() {
        let initial: HostedConfig =
            serde_json::from_str(include_str!("../../../deploy/hosted/example-s3.json")).unwrap();
        for field in ["bucket", "region", "endpoint"] {
            let mut config = initial.clone();
            config.storages[0]
                .record
                .config
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(config.validate().is_err());
            for value in ["", " ", " padded "] {
                config.storages[0].record.config[field] = json!(value);
                assert!(config.validate().is_err());
            }
        }
        let mut config = initial;
        config.storages[0].record.config["bucketName"] = json!("conflicting-bucket");
        assert!(config.validate().is_err());
        config.storages[0].record.config["bucketName"] =
            config.storages[0].record.config["bucket"].clone();
        assert!(config.validate().is_ok());
        config.storages[0]
            .record
            .config
            .as_object_mut()
            .unwrap()
            .remove("bucket");
        assert!(config.validate().is_ok());
        config.storages[0].record.config["bucketName"] = json!("");
        assert!(config.validate().is_err());
    }

    #[test]
    fn unknown_fields_fail_at_every_authority_boundary() {
        let dir = TempDir::new().unwrap();
        let initial = serde_json::to_value(fixture(dir.path())).unwrap();
        for path in [
            "",
            "/auth",
            "/limits",
            "/audit",
            "/storages/0",
            "/storages/0/record",
            "/storages/0/record/mcp_policy",
            "/storages/0/record/mcp_policy/confirmation_rules",
            "/grants/0",
        ] {
            let mut value = initial.clone();
            value
                .pointer_mut(path)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("typo_allow_all".into(), json!(true));
            assert!(
                serde_json::from_value::<HostedConfig>(value).is_err(),
                "accepted unknown field at {path}"
            );
        }
        let unknown_secret = json!({"kind":"file", "path":"/etc/credentials", "fallback":"allow"});
        assert!(serde_json::from_value::<SecretRef>(unknown_secret).is_err());
    }

    #[test]
    fn rejects_noncanonical_grants_and_untrusted_storage_records() {
        let dir = TempDir::new().unwrap();
        for prefix in [
            "",
            "/alice",
            "alice/",
            "alice//data",
            "alice/../bob",
            "alice/./data",
            "alice%2fbob",
            "alice\\bob",
            "alice/.infimount-hosted-staging/data",
            "alice/.infimount-hosted-stage/data",
            "alice/\0data",
            " alice",
        ] {
            let mut config = fixture(dir.path());
            config.grants[0].prefix = prefix.into();
            assert!(config.validate().is_err(), "accepted unsafe prefix");
        }
        let mut unicode = fixture(dir.path());
        unicode.grants[0].prefix = "tenant-a/中文/😀".into();
        assert!(unicode.validate().is_ok());
        let mut config = fixture(dir.path());
        config.storages[0].record.secret_ref = Some("storage/desktop-keychain".into());
        assert!(config.validate().is_err());
        config.storages[0].record.secret_ref = None;
        config.storages[0].record.config["password"] = json!("do-not-expose-this");
        let error = config.validate().unwrap_err();
        assert!(!error.to_string().contains("do-not-expose-this"));
        let mut config = fixture(dir.path());
        config.storages[0].dedicated_local = false;
        assert!(config.validate().is_err());
        let mut config = fixture(dir.path());
        config.storages.push(config.storages[0].clone());
        assert!(config.validate().is_err());
        let mut config = fixture(dir.path());
        config.grants[0].storage_id = "unconfigured".into();
        assert!(config.validate().is_err());
        let mut config = fixture(dir.path());
        config.grants.push(config.grants[0].clone());
        assert!(config.validate().is_err());
    }

    #[test]
    fn external_listener_and_resource_audience_require_exact_configuration() {
        let dir = TempDir::new().unwrap();
        let mut config = fixture(dir.path());
        config.listen = "0.0.0.0:8080".parse().unwrap();
        assert!(config.validate().is_err());
        config.allow_non_loopback = true;
        assert!(config.validate().is_ok());
        for public in [
            "http://storage.example.test",
            "https://storage.example.test/",
            "https://storage.example.test/app",
            "https://user:password@storage.example.test",
            "https://storage.example.test?token=secret",
        ] {
            config.public_url = public.into();
            assert!(config.validate().is_err());
        }
        let mut config = fixture(dir.path());
        config.auth.audience = "https://storage.example.test/other".into();
        assert!(config.validate().is_err());
        config.auth = crate::auth::test_support::config();
        config.auth.jwks_url = "http://127.0.0.1/jwks".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn quotas_bound_inline_memory_and_aggregate_staging() {
        let mut limits = Limits::default();
        limits.validate().unwrap();
        limits.inline_bytes = limits.json_bytes;
        assert!(limits.validate().is_err());
        limits = Limits::default();
        limits.json_bytes = limits.inline_bytes;
        assert!(limits.validate().is_err());
        limits = Limits::default();
        limits.principal_staging_bytes = limits.transfer_bytes - 1;
        assert!(limits.validate().is_err());
        limits = Limits::default();
        limits.staging_bytes = limits.principal_staging_bytes - 1;
        assert!(limits.validate().is_err());
        limits = Limits::default();
        limits.principal_concurrency = limits.global_concurrency + 1;
        assert!(limits.validate().is_err());
        limits = Limits::default();
        limits.grant_ttl_seconds = 901;
        assert!(limits.validate().is_err());
    }

    #[test]
    fn inline_budgets_can_exceed_previous_product_ceilings() {
        let mut limits = Limits {
            inline_bytes: 8 * 1024 * 1024,
            json_bytes: 12 * 1024 * 1024,
            ..Limits::default()
        };
        limits.validate().unwrap();
        limits.json_bytes = limits.inline_bytes.div_ceil(3) * 4 + 1024;
        limits.validate().unwrap();
        limits.json_bytes -= 1;
        assert!(limits.validate().is_err());
    }

    #[test]
    fn inline_budgets_reject_envelope_overflow_and_unrepresentable_buffers() {
        // Exercise both base64 multiplication and envelope addition overflow.
        for inline_bytes in [usize::MAX, (usize::MAX / 4) * 3] {
            let limits = Limits {
                inline_bytes,
                json_bytes: usize::MAX,
                transfer_bytes: usize::MAX,
                principal_staging_bytes: usize::MAX,
                staging_bytes: usize::MAX,
                ..Limits::default()
            };
            assert!(limits.validate().is_err());
        }
        let limits = Limits {
            json_bytes: isize::MAX as usize + 1,
            ..Limits::default()
        };
        assert!(limits.validate().is_err());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn streamed_resource_budgets_can_exceed_previous_product_ceilings() {
        let gib = 1024 * 1024 * 1024;
        let limits = Limits {
            transfer_bytes: 2 * gib,
            principal_staging_bytes: 4 * gib,
            staging_bytes: 8 * gib,
            chunk_bytes: 8 * 1024 * 1024,
            global_concurrency: 128,
            principal_concurrency: 96,
            ..Limits::default()
        };
        limits.validate().unwrap();

        // These are representation boundaries, not capacity claims or buffers.
        let limits = Limits {
            transfer_bytes: i64::MAX as usize,
            principal_staging_bytes: i64::MAX as usize,
            staging_bytes: i64::MAX as usize,
            global_concurrency: tokio::sync::Semaphore::MAX_PERMITS,
            ..Limits::default()
        };
        limits.validate().unwrap();
        assert_eq!(
            tokio::sync::Semaphore::new(limits.global_concurrency).available_permits(),
            limits.global_concurrency
        );
    }

    #[test]
    fn resource_budgets_reject_primitive_overflow_and_keep_finite_admission() {
        for global_concurrency in [0, tokio::sync::Semaphore::MAX_PERMITS + 1] {
            let limits = Limits {
                global_concurrency,
                ..Limits::default()
            };
            assert!(limits.validate().is_err());
        }
        if let Ok(staging_bytes) = usize::try_from(i64::MAX as u64 + 1) {
            let limits = Limits {
                staging_bytes,
                ..Limits::default()
            };
            assert!(limits.validate().is_err());
        }
        for chunk_bytes in [0, Limits::default().transfer_bytes + 1] {
            let limits = Limits {
                chunk_bytes,
                ..Limits::default()
            };
            assert!(limits.validate().is_err());
        }
        let limits = Limits {
            max_grants: 4097,
            ..Limits::default()
        };
        limits.validate().unwrap();
        let limits = Limits {
            max_grants: 0,
            ..Limits::default()
        };
        assert!(limits.validate().is_err());
        if let Ok(max_grants) = usize::try_from(i64::MAX as u64) {
            let limits = Limits {
                max_grants,
                max_grants_per_principal: max_grants,
                ..Limits::default()
            };
            limits.validate().unwrap();
        }
        if let Ok(max_grants) = usize::try_from(i64::MAX as u64 + 1) {
            let limits = Limits {
                max_grants,
                ..Limits::default()
            };
            assert!(limits.validate().is_err());
        }
    }

    #[test]
    fn secret_files_are_bounded_and_only_resolved_into_operator_config() {
        let dir = TempDir::new().unwrap();
        let access = dir.path().join("access");
        let secret = dir.path().join("secret");
        std::fs::write(&access, "synthetic-access\n").unwrap();
        std::fs::write(&secret, "synthetic-private\n").unwrap();
        let record = StorageRecord::new(
            "S3".into(),
            "s3".into(),
            json!({"bucket":"fixture", "region":"us-east-1", "endpoint":"http://127.0.0.1:9000"}),
        );
        let storage = StorageConfig {
            record,
            dedicated_local: false,
            credentials: BTreeMap::from([
                ("accessKeyId".into(), SecretRef::File { path: access }),
                (
                    "secretAccessKey".into(),
                    SecretRef::File {
                        path: secret.clone(),
                    },
                ),
            ]),
        };
        let resolved = storage.resolved_record().unwrap();
        assert_eq!(resolved.config["accessKeyId"], "synthetic-access");
        assert_eq!(resolved.config["secretAccessKey"], "synthetic-private");
        assert!(storage.record.config.get("secretAccessKey").is_none());
        let serialized = serde_json::to_string(&storage).unwrap();
        assert!(!serialized.contains("synthetic-private"));
        std::fs::write(&secret, vec![b'x'; MAX_SECRET_BYTES + 1]).unwrap();
        assert!(storage.resolved_record().is_err());
        std::fs::remove_file(&secret).unwrap();
        assert!(storage.resolved_record().is_err());
    }

    #[test]
    fn oversize_configuration_fails_without_parsing_or_echoing_input() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("large.json");
        std::fs::write(&path, vec![b'x'; MAX_CONFIG_BYTES + 1]).unwrap();
        assert!(matches!(
            HostedConfig::from_file(&path),
            Err(HostedError::Config(_))
        ));
        std::fs::write(
            &path,
            br#"{"sensitive":"fixture-private-token","listen":oops}"#,
        )
        .unwrap();
        let error = match HostedConfig::from_file(&path) {
            Err(error) => error,
            Ok(_) => panic!("accepted malformed config"),
        };
        assert!(!error.to_string().contains("fixture-private-token"));
    }
}
