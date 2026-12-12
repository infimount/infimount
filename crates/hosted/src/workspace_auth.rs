//! Explicit gateway authority for persistent user and agent workspaces.
//!
//! The gateway authenticates users and checks their agent permissions before
//! asserting a scope. The assertion is accepted only from an operator-listed
//! service identity over the authenticated transport. It is not an end-user
//! token or an audit label. Models receive relative paths, never this authority.
use std::collections::HashSet;

use infimount_core::hosted_io::validate_relative_path;
use infimount_mcp::policy::{evaluate_storage_policy, McpOperation, PolicyDecision};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::Principal;
use crate::config::{canonical_prefix, https_url, valid_identity, HostedConfig};
use crate::error::{HostedError, Result};
use crate::state::StateConfig;

pub const READ_SCOPE: &str = "infimount:workspace:read";
pub const WRITE_SCOPE: &str = "infimount:workspace:write";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub storage_id: String,
    /// A private physical namespace, unavailable through ordinary artifact tools.
    pub prefix: String,
    pub delegates: Vec<WorkspaceDelegate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDelegate {
    pub issuer: String,
    pub subject: String,
    /// Tenant of the authenticated gateway service, not its end user.
    pub tenant: String,
    pub client_id: String,
    /// Authoritative end-user issuer and tenant asserted by this gateway.
    pub user_issuer: String,
    pub workspace_tenant: String,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
}

/// Trusted gateway context. It must never be populated from model tool input.
/// Session and run identifiers deliberately do not participate in ownership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceScope {
    pub user_issuer: String,
    pub tenant: String,
    pub user_subject: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOperation {
    Read,
    Write,
}

impl WorkspaceConfig {
    pub fn validate(&self, hosted: &HostedConfig) -> Result<()> {
        if !matches!(
            &hosted.state,
            StateConfig::Sqlite { .. } | StateConfig::Postgres { .. }
        ) {
            return Err(HostedError::Config(
                "workspaces require indexed SQLite or PostgreSQL state",
            ));
        }
        if !valid_identity(&self.storage_id)
            || !canonical_prefix(&self.prefix)
            || self.prefix.contains(['*', '?', '[', ']'])
            || self.prefix.split('/').any(|part| part.trim() != part)
            || self.delegates.is_empty()
        {
            return Err(HostedError::Config("workspace configuration is invalid"));
        }
        let storage = hosted
            .storages
            .iter()
            .find(|storage| storage.record.id == self.storage_id)
            .ok_or(HostedError::Config("workspace storage is not configured"))?;
        if storage.record.backend != "s3"
            || !storage.record.enabled
            || !storage.record.mcp_exposed
            || storage.record.read_only
        {
            return Err(HostedError::Config(
                "workspaces require enabled writable S3 storage",
            ));
        }
        // Actual revision paths are checked again at operation time. More
        // specific policy rules remain authoritative for those paths.
        for operation in [McpOperation::Read, McpOperation::Write] {
            let evaluation =
                evaluate_storage_policy(&storage.record, &self.prefix, operation, false, false)
                    .map_err(|_| HostedError::Config("workspace storage policy denies access"))?;
            if !matches!(evaluation.decision, PolicyDecision::Allow) {
                return Err(HostedError::Config(
                    "workspace storage policy requires unsupported confirmation",
                ));
            }
        }
        let mut delegates = HashSet::new();
        for delegate in &self.delegates {
            if delegate.issuer != hosted.auth.issuer
                || https_url(&delegate.issuer).is_err()
                || https_url(&delegate.user_issuer).is_err()
                || [
                    &delegate.subject,
                    &delegate.tenant,
                    &delegate.client_id,
                    &delegate.workspace_tenant,
                ]
                .into_iter()
                .any(|value| !valid_identity(value))
                || !(delegate.read || delegate.write)
                || !delegates.insert((
                    &delegate.issuer,
                    &delegate.subject,
                    &delegate.tenant,
                    &delegate.client_id,
                    &delegate.user_issuer,
                    &delegate.workspace_tenant,
                ))
            {
                return Err(HostedError::Config(
                    "workspace delegate is invalid or duplicated",
                ));
            }
        }
        Ok(())
    }

    /// Physical path relative to the configured storage. Callers cannot choose
    /// its tenant, user or agent components by supplying a logical file path.
    pub fn version_path(&self, scope: &WorkspaceScope, revision: &str) -> Result<String> {
        scope.validate()?;
        validate_revision(revision)?;
        Ok(format!(
            "{}/{}/{}",
            self.prefix,
            scope.version_prefix(),
            revision
        ))
    }
}

impl WorkspaceScope {
    pub fn validate(&self) -> Result<()> {
        if https_url(&self.user_issuer).is_err()
            || [&self.tenant, &self.user_subject, &self.agent_id]
                .into_iter()
                .any(|value| !valid_identity(value))
        {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
    }

    /// A stable lookup key, not proof of authority. Authorization must precede
    /// every lookup using this key.
    pub fn scope_key(&self) -> String {
        scoped_hash(
            b"infimount-workspace-owner-v1\0",
            &[
                &self.user_issuer,
                &self.tenant,
                &self.user_subject,
                &self.agent_id,
            ],
        )
    }

    pub fn version_prefix(&self) -> String {
        let tenant = scoped_hash(
            b"infimount-workspace-tenant-v1\0",
            &[&self.user_issuer, &self.tenant],
        );
        let user = scoped_hash(
            b"infimount-workspace-user-v1\0",
            &[&self.user_issuer, &self.tenant, &self.user_subject],
        );
        format!(
            "tenants/{tenant}/users/{user}/agents/{}/versions",
            self.scope_key()
        )
    }
}

/// Authenticate the actor and constrain the gateway's asserted scope. No
/// artifact grant, acting_for label or caller-provided physical path can widen
/// these permissions. The gateway remains responsible for user/agent membership.
pub fn authorize(
    config: &WorkspaceConfig,
    principal: &Principal,
    scope: &WorkspaceScope,
    operation: WorkspaceOperation,
) -> Result<()> {
    principal.ensure_live()?;
    scope.validate()?;
    let required_scope = match operation {
        WorkspaceOperation::Read => READ_SCOPE,
        WorkspaceOperation::Write => WRITE_SCOPE,
    };
    if !principal.has_scope(required_scope) {
        return Err(HostedError::Forbidden);
    }
    if config.delegates.iter().any(|delegate| {
        delegate.issuer == principal.issuer
            && delegate.subject == principal.subject
            && delegate.tenant == principal.tenant
            && delegate.client_id == principal.client_id
            && delegate.user_issuer == scope.user_issuer
            && delegate.workspace_tenant == scope.tenant
            && match operation {
                WorkspaceOperation::Read => delegate.read,
                WorkspaceOperation::Write => delegate.write,
            }
    }) {
        Ok(())
    } else {
        Err(HostedError::Forbidden)
    }
}

/// Validate one canonical relative file path. Reject aliases rather than
/// silently resolving traversal or decoding URL escapes.
pub fn normalize_path(path: &str) -> Result<String> {
    validate_path(path, false)
}

/// Empty string denotes the workspace root. Other directory paths have the
/// same canonical relative spelling as file paths.
pub fn validate_directory(path: &str) -> Result<String> {
    validate_path(path, true)
}

pub fn validate_revision(revision: &str) -> Result<()> {
    if Uuid::parse_str(revision)
        .ok()
        .is_some_and(|value| value.to_string() == revision)
    {
        Ok(())
    } else {
        Err(HostedError::InvalidRequest)
    }
}

fn validate_path(path: &str, allow_empty: bool) -> Result<String> {
    validate_relative_path(path, allow_empty).map_err(|_| HostedError::InvalidRequest)?;
    if path.trim() != path
        || path
            .split('/')
            .any(|part| part.trim() != part || matches!(part, ".infimount-hosted-stage"))
    {
        return Err(HostedError::InvalidRequest);
    }
    Ok(path.to_string())
}

fn scoped_hash(domain: &[u8], values: &[&str]) -> String {
    let mut digest = Sha256::new();
    digest.update(domain);
    for value in values {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delegate() -> WorkspaceDelegate {
        WorkspaceDelegate {
            issuer: "https://identity.example.com".into(),
            subject: "platform-service".into(),
            tenant: "platform".into(),
            client_id: "platform-gateway".into(),
            user_issuer: "https://identity.example.com/realms/users".into(),
            workspace_tenant: "tenant-a".into(),
            read: true,
            write: true,
        }
    }

    fn config() -> WorkspaceConfig {
        WorkspaceConfig {
            storage_id: "hosted-artifacts".into(),
            prefix: "workspaces".into(),
            delegates: vec![delegate()],
        }
    }

    fn scope() -> WorkspaceScope {
        WorkspaceScope {
            user_issuer: delegate().user_issuer,
            tenant: "tenant-a".into(),
            user_subject: "alice".into(),
            agent_id: "research-agent".into(),
        }
    }

    fn principal() -> Principal {
        let delegate = delegate();
        Principal {
            issuer: delegate.issuer,
            subject: delegate.subject,
            tenant: delegate.tenant,
            client_id: delegate.client_id,
            scopes: [READ_SCOPE.to_owned(), WRITE_SCOPE.to_owned()]
                .into_iter()
                .collect(),
            expires_at: crate::now_epoch_seconds() + 600,
        }
    }

    fn hosted() -> HostedConfig {
        let mut value: serde_json::Value = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-sqlite-s3.json"
        ))
        .unwrap();
        value["grants"] = json!([]);
        value["storages"][0]["record"]["mcp_policy"]["rules"][0]["prefix"] = json!("workspaces");
        value["workspace"] = serde_json::to_value(config()).unwrap();
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn explicitly_delegated_gateway_pins_owner_tenant_and_separate_permissions() {
        let mut config = config();
        let principal = principal();
        let scope = scope();
        assert_ne!(principal.tenant, scope.tenant);
        for operation in [WorkspaceOperation::Read, WorkspaceOperation::Write] {
            authorize(&config, &principal, &scope, operation).unwrap();
        }
        config.delegates[0].write = false;
        assert_eq!(
            authorize(&config, &principal, &scope, WorkspaceOperation::Write),
            Err(HostedError::Forbidden)
        );
        authorize(&config, &principal, &scope, WorkspaceOperation::Read).unwrap();
        config.delegates[0].read = false;
        config.delegates[0].write = true;
        assert_eq!(
            authorize(&config, &principal, &scope, WorkspaceOperation::Read),
            Err(HostedError::Forbidden)
        );
        authorize(&config, &principal, &scope, WorkspaceOperation::Write).unwrap();
    }

    #[test]
    fn full_verified_actor_identity_and_workspace_scope_are_required() {
        let config = config();
        let scope = scope();
        for field in 0..4 {
            let mut changed = principal();
            match field {
                0 => changed.issuer = "https://other.example.com".into(),
                1 => changed.subject = "other-service".into(),
                2 => changed.tenant = "other-platform".into(),
                _ => changed.client_id = "other-client".into(),
            }
            assert_eq!(
                authorize(&config, &changed, &scope, WorkspaceOperation::Read),
                Err(HostedError::Forbidden)
            );
        }
        for field in 0..2 {
            let mut changed = scope.clone();
            if field == 0 {
                changed.user_issuer = "https://other.example.com".into();
            } else {
                changed.tenant = "other-tenant".into();
            }
            assert_eq!(
                authorize(&config, &principal(), &changed, WorkspaceOperation::Read),
                Err(HostedError::Forbidden)
            );
        }
        let mut expired = principal();
        expired.expires_at = crate::now_epoch_seconds();
        assert_eq!(
            authorize(&config, &expired, &scope, WorkspaceOperation::Read),
            Err(HostedError::Unauthorized)
        );
    }

    #[test]
    fn artifact_scopes_and_audit_attribution_do_not_grant_workspace_access() {
        let config = config();
        let mut principal = principal();
        principal.scopes = ["infimount:read", "infimount:create", "infimount:download"]
            .into_iter()
            .map(String::from)
            .collect();
        for operation in [WorkspaceOperation::Read, WorkspaceOperation::Write] {
            assert_eq!(
                authorize(&config, &principal, &scope(), operation),
                Err(HostedError::Forbidden)
            );
        }
        let mut requested = serde_json::to_value(scope()).unwrap();
        requested["acting_for"] = json!("alice");
        assert!(serde_json::from_value::<WorkspaceScope>(requested).is_err());
    }

    #[test]
    fn workspace_read_and_write_token_scopes_do_not_imply_each_other() {
        let config = config();
        let scope = scope();
        for (granted, allowed, denied) in [
            (
                READ_SCOPE,
                WorkspaceOperation::Read,
                WorkspaceOperation::Write,
            ),
            (
                WRITE_SCOPE,
                WorkspaceOperation::Write,
                WorkspaceOperation::Read,
            ),
        ] {
            let mut principal = principal();
            principal.scopes = [granted.to_string()].into_iter().collect();
            authorize(&config, &principal, &scope, allowed).unwrap();
            assert_eq!(
                authorize(&config, &principal, &scope, denied),
                Err(HostedError::Forbidden)
            );
        }
    }

    #[test]
    fn owner_keys_separate_users_agents_tenants_and_issuers_without_session_ids() {
        let original = scope();
        let original_key = original.scope_key();
        assert_eq!(original_key.len(), 64);
        assert_eq!(original_key, scope().scope_key());
        for field in 0..4 {
            let mut changed = original.clone();
            match field {
                0 => changed.user_issuer = "https://other.example.com".into(),
                1 => changed.tenant = "tenant-b".into(),
                2 => changed.user_subject = "bob".into(),
                _ => changed.agent_id = "other-agent".into(),
            }
            assert_ne!(original_key, changed.scope_key());
            assert_ne!(original.version_prefix(), changed.version_prefix());
        }
        let mut joined_left = original.clone();
        joined_left.user_subject = "ab".into();
        joined_left.agent_id = "c".into();
        let mut joined_right = original;
        joined_right.user_subject = "a".into();
        joined_right.agent_id = "bc".into();
        assert_ne!(joined_left.scope_key(), joined_right.scope_key());
    }

    #[test]
    fn physical_paths_hash_opaque_identity_and_require_canonical_revisions() {
        let config = config();
        let mut scope = scope();
        scope.user_subject = "../../other/user".into();
        scope.agent_id = "agent/with/slashes".into();
        let revision = "10000000-0000-4000-8000-000000000001";
        let path = config.version_path(&scope, revision).unwrap();
        assert!(path.starts_with("workspaces/tenants/"));
        assert!(path.ends_with(&format!("/versions/{revision}")));
        assert!(!path.contains("other/user"));
        assert!(!path.contains("agent/with"));
        validate_relative_path(&path, false).unwrap();
        for invalid in [
            "",
            "../10000000-0000-4000-8000-000000000001",
            "10000000000040008000000000000001",
            "A0000000-0000-4000-8000-000000000001",
        ] {
            assert_eq!(
                config.version_path(&scope, invalid),
                Err(HostedError::InvalidRequest)
            );
        }
    }

    #[test]
    fn paths_reject_traversal_encoding_aliases_and_identity_fields() {
        assert_eq!(
            normalize_path("notes/report.md").unwrap(),
            "notes/report.md"
        );
        assert_eq!(validate_directory("").unwrap(), "");
        assert_eq!(validate_directory("notes").unwrap(), "notes");
        for path in [
            "",
            "/notes",
            "notes/",
            "notes//report",
            "notes/./report",
            "notes/../report",
            "../other",
            "notes\\report",
            "notes/%2e%2e/report",
            "notes/\0report",
            " notes",
            "notes /report",
            ".infimount-hosted-staging/secret",
            ".infimount-hosted-stage/secret",
        ] {
            assert_eq!(normalize_path(path), Err(HostedError::InvalidRequest));
        }
        for field in ["session_id", "run_id", "scope_key", "prefix"] {
            let mut requested = serde_json::to_value(scope()).unwrap();
            requested[field] = json!("caller-selected");
            assert!(serde_json::from_value::<WorkspaceScope>(requested).is_err());
        }
    }

    #[test]
    fn workspace_configuration_requires_indexed_storage_but_no_artifact_grant() {
        let config = hosted();
        assert!(config.grants.is_empty());
        config.validate().unwrap();
        for state in [
            json!({"mode":"disabled"}),
            json!({"mode":"shared_filesystem","root":"/data/state"}),
        ] {
            let mut changed = config.clone();
            changed.state = serde_json::from_value(state).unwrap();
            assert!(changed.validate().is_err());
        }
        let mut changed = config;
        changed.workspace = None;
        assert!(changed.validate().is_err());
    }

    #[test]
    fn workspace_config_rejects_unknown_storage_policy_and_delegate_broadening() {
        let config = hosted();
        for prefix in [
            "",
            "/",
            "../other",
            "workspaces/*",
            "workspaces%2f",
            "workspaces/",
        ] {
            let mut changed = config.clone();
            changed.workspace.as_mut().unwrap().prefix = prefix.into();
            assert!(changed.validate().is_err(), "{prefix}");
        }
        let mut changed = config.clone();
        changed.workspace.as_mut().unwrap().storage_id = "unknown".into();
        assert!(changed.validate().is_err());
        let mut changed = config.clone();
        changed.storages[0].record.read_only = true;
        assert!(changed.validate().is_err());
        let mut changed = config.clone();
        changed.storages[0].record.mcp_policy.rules.clear();
        assert!(changed.validate().is_err());
        let mut changed = config.clone();
        changed.storages[0].record.mcp_policy.rules[0]
            .confirmation_rules
            .as_mut()
            .unwrap()
            .require_for_write = true;
        assert!(changed.validate().is_err());
        let mut changed = config.clone();
        let workspace = changed.workspace.as_mut().unwrap();
        workspace.delegates.push(workspace.delegates[0].clone());
        assert!(changed.validate().is_err());
        for field in [
            "user_issuer",
            "workspace_tenant",
            "subject",
            "tenant",
            "client_id",
        ] {
            let mut value = serde_json::to_value(&config).unwrap();
            value["workspace"]["delegates"][0][field] = json!("");
            let changed: HostedConfig = serde_json::from_value(value).unwrap();
            assert!(changed.validate().is_err(), "{field}");
        }
        let mut changed = config;
        changed.workspace.as_mut().unwrap().delegates.clear();
        assert!(changed.validate().is_err());
    }

    #[test]
    fn disabled_workspace_configuration_preserves_serialized_legacy_policy() {
        let old: HostedConfig = serde_json::from_str(include_str!(
            "../../../deploy/hosted/example-sqlite-s3.json"
        ))
        .unwrap();
        assert!(old.workspace.is_none());
        let serialized = serde_json::to_value(&old).unwrap();
        assert!(serialized.get("workspace").is_none());
        let mut explicit_disabled = serialized.clone();
        explicit_disabled["workspace"] = serde_json::Value::Null;
        let explicit_disabled: HostedConfig = serde_json::from_value(explicit_disabled).unwrap();
        assert_eq!(
            serde_json::to_value(&explicit_disabled).unwrap(),
            serialized
        );
        assert_eq!(
            crate::storage::state_fingerprints(&old, true).unwrap(),
            crate::storage::state_fingerprints(&explicit_disabled, true).unwrap()
        );
    }
    #[test]
    fn workspace_authority_changes_are_bound_to_durable_policy() {
        let mut configured = hosted();
        let current = crate::storage::state_fingerprints(&configured, true).unwrap();
        let old = current.0.clone();
        for field in 0..4 {
            let mut changed = configured.clone();
            let workspace = changed.workspace.as_mut().unwrap();
            match field {
                0 => workspace.prefix = "different".into(),
                1 => workspace.delegates[0].workspace_tenant = "tenant-b".into(),
                2 => workspace.delegates[0].user_issuer = "https://other.example.com".into(),
                _ => workspace.delegates[0].write = false,
            }
            assert_ne!(
                current,
                crate::storage::state_fingerprints(&changed, true).unwrap()
            );
            assert!(!crate::storage::accepted_state_fingerprint(&changed, true, &old).unwrap());
        }
        configured.workspace = None;
        assert_ne!(
            current,
            crate::storage::state_fingerprints(&configured, true).unwrap()
        );
    }
}
