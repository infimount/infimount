//! Bounded structured audit records for collection by the deployment operator.
//! Never log raw requests, file contents, credentials, grants, or backend errors.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::auth::Principal;
use crate::error::{HostedError, Result};

pub const MAX_ACTING_FOR_BYTES: usize = 128;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditConfig {
    pub acting_for_clients: Vec<ServiceClient>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceClient {
    pub issuer: String,
    pub subject: String,
    pub tenant: String,
    pub client_id: String,
}

impl ServiceClient {
    fn matches(&self, principal: &Principal) -> bool {
        self.issuer == principal.issuer
            && self.subject == principal.subject
            && self.tenant == principal.tenant
            && self.client_id == principal.client_id
    }
}

impl AuditConfig {
    pub fn validate(&self, issuer: &str) -> Result<()> {
        let mut identities = HashSet::new();
        for client in &self.acting_for_clients {
            if client.issuer != issuer
                || crate::config::https_url(&client.issuer).is_err()
                || [&client.subject, &client.tenant, &client.client_id]
                    .into_iter()
                    .any(|value| !crate::config::valid_identity(value))
                || !identities.insert(client)
            {
                return Err(HostedError::Config(
                    "audit service identity is invalid or duplicated",
                ));
            }
        }
        Ok(())
    }

    /// Remove and accept a new assertion from an explicitly trusted platform.
    /// Rejected input must not be passed to audit serialization.
    pub(crate) fn extract(
        &self,
        principal: &Principal,
        arguments: &mut Map<String, Value>,
    ) -> Result<Option<ActingFor>> {
        let Some(attribution) = ActingFor::extract_requested(arguments)? else {
            return Ok(None);
        };
        if !self
            .acting_for_clients
            .iter()
            .any(|client| client.matches(principal))
        {
            return Err(HostedError::Forbidden);
        }
        Ok(Some(attribution))
    }
}

/// A bounded audit attribution value. Parsing does not establish trust. Only
/// an allowlisted assertion or an owned grant supplies accepted audit metadata,
/// never an authenticated principal, grant owner or quota key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActingFor(String);

impl ActingFor {
    /// Remove the common argument before strict per-tool decoding. A missing
    /// value is different from explicit null. Grant-bound callers must compare
    /// this request with an owned grant before emitting its stored attribution.
    pub(crate) fn extract_requested(arguments: &mut Map<String, Value>) -> Result<Option<Self>> {
        let Some(value) = arguments.remove("acting_for") else {
            return Ok(None);
        };
        let value = value.as_str().ok_or(HostedError::InvalidRequest)?;
        Self::parse(value).map(Some)
    }

    fn parse(value: &str) -> Result<Self> {
        if value.is_empty()
            || value.len() > MAX_ACTING_FOR_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(HostedError::InvalidRequest);
        }
        Ok(Self(value.to_owned()))
    }

    /// Restore accepted issuance metadata after proving the grant's owner.
    /// Changes to the allowlist govern new assertions, not stored audit data.
    pub(crate) fn from_stored(value: &str) -> Result<Self> {
        Self::parse(value).map_err(|_| HostedError::Unavailable)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Context<'a> {
    pub principal: &'a Principal,
    pub acting_for: Option<&'a ActingFor>,
}

impl<'a> Context<'a> {
    pub fn new(principal: &'a Principal, acting_for: Option<&'a ActingFor>) -> Self {
        Self {
            principal,
            acting_for,
        }
    }

    pub fn record(
        self,
        operation: &'static str,
        result: Result<()>,
        path: Option<&str>,
        bytes: u64,
    ) {
        emit(
            AuditEvent::new(Some(self.principal), operation, result, path, bytes)
                .with_attribution(self.acting_for),
            result,
        );
    }

    pub(crate) fn record_issuance(
        self,
        operation: &'static str,
        path: &str,
        bytes: u64,
        ttl_seconds: u64,
    ) {
        let mut event = AuditEvent::new(Some(self.principal), operation, Ok(()), Some(path), bytes)
            .with_attribution(self.acting_for);
        event.ttl_seconds = Some(ttl_seconds);
        emit(event, Ok(()));
    }
}

#[derive(Serialize)]
pub struct AuditEvent<'a> {
    pub event_id: String,
    pub timestamp_unix_seconds: u64,
    pub operation: &'a str,
    pub issuer: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub tenant: Option<&'a str>,
    pub client_id: Option<&'a str>,
    pub acting_for: Option<&'a str>,
    pub decision: &'static str,
    pub error_code: Option<&'static str>,
    pub path_sha256: Option<String>,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
}

impl<'a> AuditEvent<'a> {
    pub fn new(
        principal: Option<&'a Principal>,
        operation: &'static str,
        result: Result<()>,
        path: Option<&str>,
        bytes: u64,
    ) -> Self {
        Self {
            event_id: uuid::Uuid::new_v4().to_string(),
            timestamp_unix_seconds: crate::now_epoch_seconds(),
            operation,
            issuer: principal.map(|principal| principal.issuer.as_str()),
            subject: principal.map(|principal| principal.subject.as_str()),
            tenant: principal.map(|principal| principal.tenant.as_str()),
            client_id: principal.map(|principal| principal.client_id.as_str()),
            acting_for: None,
            decision: if result.is_ok() { "allowed" } else { "denied" },
            error_code: result.err().map(|error| error.code()),
            path_sha256: path.map(|path| format!("{:x}", Sha256::digest(path.as_bytes()))),
            bytes,
            ttl_seconds: None,
        }
    }

    pub(crate) fn with_attribution(mut self, acting_for: Option<&'a ActingFor>) -> Self {
        self.acting_for = acting_for.map(|value| value.0.as_str());
        self
    }
}

pub fn record(
    principal: Option<&Principal>,
    operation: &'static str,
    result: Result<()>,
    path: Option<&str>,
    bytes: u64,
) {
    emit(
        AuditEvent::new(principal, operation, result, path, bytes),
        result,
    );
}

fn emit(event: AuditEvent<'_>, result: Result<()>) {
    crate::metrics::record(event.operation, result.is_ok(), event.bytes);
    // Fields are serialized as one JSON value inside the structured tracing
    // envelope. This preserves quoted identity strings without log injection.
    if let Ok(serialized) = serde_json::to_string(&event) {
        tracing::info!(target: "infimount_hosted::audit", event = %serialized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn principal() -> Principal {
        Principal {
            issuer: "https://issuer.example.test".into(),
            subject: "platform-service".into(),
            tenant: "platform".into(),
            client_id: "gateway".into(),
            scopes: ["infimount:read".into()].into(),
            expires_at: u64::MAX,
        }
    }

    fn config(principal: &Principal) -> AuditConfig {
        AuditConfig {
            acting_for_clients: vec![ServiceClient {
                issuer: principal.issuer.clone(),
                subject: principal.subject.clone(),
                tenant: principal.tenant.clone(),
                client_id: principal.client_id.clone(),
            }],
        }
    }

    fn arguments(value: Value) -> Map<String, Value> {
        json!({"acting_for":value,"path":"/artifacts/report.bin"})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn attribution_is_disabled_by_default_and_pins_every_identity_component() {
        let principal = principal();
        assert_eq!(
            AuditConfig::default().extract(&principal, &mut Map::new()),
            Ok(None)
        );
        assert_eq!(
            AuditConfig::default().extract(&principal, &mut arguments(json!("u1"))),
            Err(HostedError::Forbidden)
        );
        let configured = config(&principal);
        for component in 0..4 {
            let mut other = principal.clone();
            match component {
                0 => other.issuer.push_str("/other"),
                1 => other.subject.push_str("-other"),
                2 => other.tenant.push_str("-other"),
                _ => other.client_id.push_str("-other"),
            }
            assert_eq!(
                configured.extract(&other, &mut arguments(json!("u1"))),
                Err(HostedError::Forbidden)
            );
        }
        let mut input = arguments(json!("User_01-test"));
        let accepted = configured.extract(&principal, &mut input).unwrap().unwrap();
        assert_eq!(accepted.0, "User_01-test");
        assert_eq!(
            input,
            json!({"path":"/artifacts/report.bin"})
                .as_object()
                .unwrap()
                .clone()
        );
    }

    #[test]
    fn attribution_values_are_strictly_bounded_without_normalization_or_null_fallback() {
        let principal = principal();
        let configured = config(&principal);
        for value in [
            Value::Null,
            json!(0),
            json!(true),
            json!([]),
            json!({}),
            json!(""),
            json!(" leading"),
            json!("trailing "),
            json!("two words"),
            json!("line\nbreak"),
            json!("a\0b"),
            json!("用户"),
            json!("u/a"),
            json!("u\\a"),
            json!("u%2fa"),
            json!("user.name"),
            json!("\"quoted\""),
            json!("x".repeat(MAX_ACTING_FOR_BYTES + 1)),
        ] {
            let mut input = arguments(value);
            let mut requested = input.clone();
            assert_eq!(
                ActingFor::extract_requested(&mut requested),
                Err(HostedError::InvalidRequest)
            );
            assert!(!requested.contains_key("acting_for"));
            assert_eq!(
                configured.extract(&principal, &mut input),
                Err(HostedError::InvalidRequest)
            );
            assert!(!input.contains_key("acting_for"));
        }
        assert!(configured
            .extract(
                &principal,
                &mut arguments(json!("x".repeat(MAX_ACTING_FOR_BYTES)))
            )
            .is_ok());
    }

    #[test]
    fn grant_attribution_requests_do_not_accept_new_assertions() {
        assert_eq!(ActingFor::extract_requested(&mut Map::new()), Ok(None));
        let mut input = arguments(json!("User_01-test"));
        let requested = ActingFor::extract_requested(&mut input).unwrap();
        assert_eq!(
            requested,
            Some(ActingFor::from_stored("User_01-test").unwrap())
        );
        assert_eq!(
            input,
            json!({"path":"/artifacts/report.bin"})
                .as_object()
                .unwrap()
                .clone()
        );
        assert_eq!(
            AuditConfig::default().extract(&principal(), &mut arguments(json!("User_01-test"))),
            Err(HostedError::Forbidden)
        );
    }

    #[test]
    fn audit_configuration_rejects_invalid_duplicate_or_ambiguous_identities() {
        let principal = principal();
        let original = config(&principal);
        original.validate(&principal.issuer).unwrap();
        for value in ["", " padded ", "control\n", &"x".repeat(513)] {
            for component in 0..3 {
                let mut changed = original.clone();
                match component {
                    0 => changed.acting_for_clients[0].subject = value.into(),
                    1 => changed.acting_for_clients[0].tenant = value.into(),
                    _ => changed.acting_for_clients[0].client_id = value.into(),
                }
                assert!(changed.validate(&principal.issuer).is_err());
            }
        }
        let mut duplicate = original.clone();
        duplicate
            .acting_for_clients
            .push(duplicate.acting_for_clients[0].clone());
        assert!(duplicate.validate(&principal.issuer).is_err());
        assert!(original.validate("https://different.example.test").is_err());
        let mut unknown = serde_json::to_value(&original).unwrap();
        unknown["acting_for_clients"][0]["allow_all_subjects"] = json!(true);
        assert!(serde_json::from_value::<AuditConfig>(unknown).is_err());
        assert!(serde_json::from_value::<AuditConfig>(json!({"typo":true})).is_err());
    }

    #[test]
    fn audit_client_collection_has_no_legacy_count_ceiling() {
        let mut principal = principal();
        let mut configured = AuditConfig {
            acting_for_clients: (0..1025)
                .map(|index| ServiceClient {
                    issuer: principal.issuer.clone(),
                    subject: format!("service-{index}"),
                    tenant: principal.tenant.clone(),
                    client_id: format!("client-{index}"),
                })
                .collect(),
        };
        configured.validate(&principal.issuer).unwrap();
        principal.subject = "service-1024".into();
        principal.client_id = "client-1024".into();
        let accepted = configured
            .extract(&principal, &mut arguments(json!("user-1")))
            .unwrap()
            .unwrap();
        assert_eq!(accepted.as_str(), "user-1");
        principal.tenant = "another-tenant".into();
        assert_eq!(
            configured.extract(&principal, &mut arguments(json!("user-1"))),
            Err(HostedError::Forbidden)
        );
        configured.acting_for_clients[1024] = configured.acting_for_clients[0].clone();
        assert!(configured.validate(&principal.issuer).is_err());
    }

    #[test]
    fn attributed_audit_preserves_verified_principal_and_hashes_private_path() {
        let principal = principal();
        let actor = config(&principal)
            .extract(&principal, &mut arguments(json!("opaque_u1")))
            .unwrap();
        let event = AuditEvent::new(
            Some(&principal),
            "read_file",
            Err(HostedError::Forbidden),
            Some("/private/filename"),
            0,
        )
        .with_attribution(actor.as_ref());
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(value["acting_for"], "opaque_u1");
        assert_eq!(value["subject"], principal.subject);
        assert_eq!(value["tenant"], principal.tenant);
        assert_eq!(value["client_id"], principal.client_id);
        assert_eq!(value["error_code"], "forbidden");
        assert!(!value.to_string().contains("/private/filename"));
    }

    #[test]
    fn rejected_input_is_not_copied_into_audit_records() {
        let secret_path = "/Reports/private-name?access_token=never-log-this";
        let event = AuditEvent::new(
            None,
            "http_request",
            Err(HostedError::Forbidden),
            Some(secret_path),
            0,
        );
        let value = serde_json::to_value(event).unwrap();
        let text = value.to_string();
        assert!(!text.contains("private-name"));
        assert!(!text.contains("never-log-this"));
        assert_eq!(value["decision"], "denied");
        assert_eq!(value["error_code"], "forbidden");
        assert_eq!(value["path_sha256"].as_str().unwrap().len(), 64);
        assert!(value["subject"].is_null());
        assert!(value["acting_for"].is_null());
    }
}
