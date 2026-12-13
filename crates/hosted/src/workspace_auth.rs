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
pub const LIBRARY_READ_SCOPE: &str = "infimount:library:read";
pub const LIBRARY_WRITE_SCOPE: &str = "infimount:library:write";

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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub library_read: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub library_write: bool,
}

/// Trusted gateway context. It must never be populated from model tool input.
/// Session and run identifiers deliberately do not participate in ownership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkspaceScope {
    Agent(AgentWorkspaceScope),
    UserLibrary(UserLibraryScope),
}

/// The legacy wire shape and hash are intentionally unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentWorkspaceScope {
    pub user_issuer: String,
    pub tenant: String,
    pub user_subject: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserLibraryScope {
    pub kind: UserLibraryKind,
    pub user_issuer: String,
    pub tenant: String,
    pub user_subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserLibraryKind {
    #[serde(rename = "user_library")]
    UserLibrary,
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
        if !matches!(storage.record.backend.as_str(), "s3" | "local")
            || !storage.record.enabled
            || !storage.record.mcp_exposed
            || storage.record.read_only
        {
            return Err(HostedError::Config(
                "workspaces require enabled writable S3 or local storage",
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
                || !(delegate.read
                    || delegate.write
                    || delegate.library_read
                    || delegate.library_write)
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
    pub fn is_library(&self) -> bool {
        matches!(self, Self::UserLibrary(_))
    }

    pub fn user_issuer(&self) -> &str {
        match self {
            Self::Agent(scope) => &scope.user_issuer,
            Self::UserLibrary(scope) => &scope.user_issuer,
        }
    }

    pub fn tenant(&self) -> &str {
        match self {
            Self::Agent(scope) => &scope.tenant,
            Self::UserLibrary(scope) => &scope.tenant,
        }
    }

    pub fn user_subject(&self) -> &str {
        match self {
            Self::Agent(scope) => &scope.user_subject,
            Self::UserLibrary(scope) => &scope.user_subject,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if https_url(self.user_issuer()).is_err()
            || [self.tenant(), self.user_subject()]
                .into_iter()
                .any(|value| !valid_identity(value))
            || matches!(self, Self::Agent(scope) if !valid_identity(&scope.agent_id))
        {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
    }

    /// A stable lookup key, not proof of authority. Authorization must precede
    /// every lookup using this key.
    pub fn scope_key(&self) -> String {
        match self {
            Self::Agent(scope) => scoped_hash(
                b"infimount-workspace-owner-v1\0",
                &[
                    &scope.user_issuer,
                    &scope.tenant,
                    &scope.user_subject,
                    &scope.agent_id,
                ],
            ),
            Self::UserLibrary(scope) => scoped_hash(
                b"infimount-user-library-owner-v1\0",
                &[&scope.user_issuer, &scope.tenant, &scope.user_subject],
            ),
        }
    }

    pub fn version_prefix(&self) -> String {
        let tenant = scoped_hash(
            b"infimount-workspace-tenant-v1\0",
            &[self.user_issuer(), self.tenant()],
        );
        let user = scoped_hash(
            b"infimount-workspace-user-v1\0",
            &[self.user_issuer(), self.tenant(), self.user_subject()],
        );
        if self.is_library() {
            format!("tenants/{tenant}/users/{user}/library/versions")
        } else {
            format!(
                "tenants/{tenant}/users/{user}/agents/{}/versions",
                self.scope_key()
            )
        }
    }

    /// A library key is an opaque immutable file ID, never a display filename.
    pub fn validate_file_path(&self, path: &str) -> Result<String> {
        let path = normalize_path(path)?;
        if self.is_library() {
            validate_revision(&path)?;
        }
        Ok(path)
    }

    pub fn validate_upload(
        &self,
        path: &str,
        expected_revision: Option<&str>,
        display_name: Option<&str>,
    ) -> Result<()> {
        self.validate_file_path(path)?;
        if self.is_library() {
            if expected_revision.is_some() {
                return Err(HostedError::InvalidRequest);
            }
            validate_display_name(display_name.ok_or(HostedError::InvalidRequest)?)?;
        } else if display_name.is_some() {
            return Err(HostedError::InvalidRequest);
        }
        Ok(())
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
    let required_scope = match (scope.is_library(), operation) {
        (false, WorkspaceOperation::Read) => READ_SCOPE,
        (false, WorkspaceOperation::Write) => WRITE_SCOPE,
        (true, WorkspaceOperation::Read) => LIBRARY_READ_SCOPE,
        (true, WorkspaceOperation::Write) => LIBRARY_WRITE_SCOPE,
    };
    if !principal.has_scope(required_scope) {
        return Err(HostedError::Forbidden);
    }
    if config.delegates.iter().any(|delegate| {
        delegate.issuer == principal.issuer
            && delegate.subject == principal.subject
            && delegate.tenant == principal.tenant
            && delegate.client_id == principal.client_id
            && delegate.user_issuer == scope.user_issuer()
            && delegate.workspace_tenant == scope.tenant()
            && match (scope.is_library(), operation) {
                (false, WorkspaceOperation::Read) => delegate.read,
                (false, WorkspaceOperation::Write) => delegate.write,
                (true, WorkspaceOperation::Read) => delegate.library_read,
                (true, WorkspaceOperation::Write) => delegate.library_write,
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

pub fn validate_display_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.trim() != name
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        Err(HostedError::InvalidRequest)
    } else {
        Ok(())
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
            library_read: false,
            library_write: false,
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
        WorkspaceScope::Agent(AgentWorkspaceScope {
            user_issuer: delegate().user_issuer,
            tenant: "tenant-a".into(),
            user_subject: "alice".into(),
            agent_id: "research-agent".into(),
        })
    }

    fn agent_mut(scope: &mut WorkspaceScope) -> &mut AgentWorkspaceScope {
        match scope {
            WorkspaceScope::Agent(scope) => scope,
            WorkspaceScope::UserLibrary(_) => panic!("expected agent scope"),
        }
    }

    fn library() -> WorkspaceScope {
        WorkspaceScope::UserLibrary(UserLibraryScope {
            kind: UserLibraryKind::UserLibrary,
            user_issuer: scope().user_issuer().into(),
            tenant: scope().tenant().into(),
            user_subject: scope().user_subject().into(),
        })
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
        assert_ne!(principal.tenant, scope.tenant());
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
                agent_mut(&mut changed).user_issuer = "https://other.example.com".into();
            } else {
                agent_mut(&mut changed).tenant = "other-tenant".into();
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
    fn library_authority_is_explicit_and_independent_of_agent_authority() {
        let mut config = config();
        let mut principal = principal();
        let library = library();
        // Neither existing workspace permission nor the new token scope alone
        // grants access to all of a user's uploads.
        assert_eq!(
            authorize(&config, &principal, &library, WorkspaceOperation::Read),
            Err(HostedError::Forbidden)
        );
        principal.scopes.insert(LIBRARY_READ_SCOPE.into());
        assert_eq!(
            authorize(&config, &principal, &library, WorkspaceOperation::Read),
            Err(HostedError::Forbidden)
        );
        config.delegates[0].library_read = true;
        config.delegates[0].library_write = true;
        authorize(&config, &principal, &library, WorkspaceOperation::Read).unwrap();
        assert_eq!(
            authorize(&config, &principal, &library, WorkspaceOperation::Write),
            Err(HostedError::Forbidden)
        );
        principal.scopes = [LIBRARY_WRITE_SCOPE.into()].into_iter().collect();
        authorize(&config, &principal, &library, WorkspaceOperation::Write).unwrap();
        assert_eq!(
            authorize(&config, &principal, &library, WorkspaceOperation::Read),
            Err(HostedError::Forbidden)
        );
        assert_eq!(
            authorize(&config, &principal, &scope(), WorkspaceOperation::Write),
            Err(HostedError::Forbidden)
        );
        for field in ["user_issuer", "tenant"] {
            let mut changed = serde_json::to_value(&library).unwrap();
            changed[field] = json!(if field == "tenant" {
                "other-tenant"
            } else {
                "https://other.example.com"
            });
            let changed = serde_json::from_value(changed).unwrap();
            assert_eq!(
                authorize(&config, &principal, &changed, WorkspaceOperation::Write),
                Err(HostedError::Forbidden)
            );
        }
    }

    #[test]
    fn legacy_wire_identity_and_hash_remain_exact_and_library_is_unambiguous() {
        let original = scope();
        let legacy = json!({
            "user_issuer":"https://identity.example.com/realms/users",
            "tenant":"tenant-a","user_subject":"alice","agent_id":"research-agent",
        });
        assert_eq!(serde_json::to_value(&original).unwrap(), legacy);
        assert_eq!(
            serde_json::from_value::<WorkspaceScope>(legacy).unwrap(),
            original
        );
        assert_eq!(
            original.scope_key(),
            "ecb509d8ba6c0baf3bc4406afa6f49629def86dfeb7ef9249c725f54c66ff434"
        );
        let library = library();
        assert_ne!(original.scope_key(), library.scope_key());
        assert!(library.version_prefix().ends_with("/library/versions"));
        let wire = serde_json::to_value(&library).unwrap();
        assert_eq!(wire["kind"], "user_library");
        assert!(wire.get("agent_id").is_none());
        for field in ["agent_id", "acting_for", "prefix", "run_id"] {
            let mut ambiguous = wire.clone();
            ambiguous[field] = json!("untrusted");
            assert!(serde_json::from_value::<WorkspaceScope>(ambiguous).is_err());
        }
        let mut missing_kind = wire.clone();
        missing_kind.as_object_mut().unwrap().remove("kind");
        assert!(serde_json::from_value::<WorkspaceScope>(missing_kind).is_err());
        let mut unknown_kind = wire;
        unknown_kind["kind"] = json!("shared");
        assert!(serde_json::from_value::<WorkspaceScope>(unknown_kind).is_err());
    }

    #[test]
    fn user_uploads_require_immutable_ids_and_separate_display_names() {
        let library = library();
        let file_id = "10000000-0000-4000-8000-000000000001";
        library
            .validate_upload(file_id, None, Some("Quarterly report.pdf"))
            .unwrap();
        for path in ["report.pdf", "nested/report.pdf", "../file", "library"] {
            assert!(library.validate_file_path(path).is_err());
        }
        assert!(library
            .validate_upload(file_id, Some(file_id), Some("report.pdf"))
            .is_err());
        assert!(library.validate_upload(file_id, None, None).is_err());
        for name in [
            "",
            ".",
            "..",
            "../report.pdf",
            "a/b",
            "a\\b",
            "\nreport",
            "report ",
        ] {
            assert!(library.validate_upload(file_id, None, Some(name)).is_err());
        }
        scope()
            .validate_upload("notes/report.md", Some(file_id), None)
            .unwrap();
        assert!(scope()
            .validate_upload("notes/report.md", None, Some("report.md"))
            .is_err());
    }

    #[test]
    fn library_permissions_default_off_without_changing_legacy_policy_json() {
        let old = serde_json::to_value(delegate()).unwrap();
        assert!(old.get("library_read").is_none());
        assert!(old.get("library_write").is_none());
        let parsed: WorkspaceDelegate = serde_json::from_value(old.clone()).unwrap();
        assert!(!parsed.library_read && !parsed.library_write);
        assert_eq!(serde_json::to_value(parsed).unwrap(), old);
        let mut configured = hosted();
        let delegate = &mut configured.workspace.as_mut().unwrap().delegates[0];
        delegate.read = false;
        delegate.write = false;
        delegate.library_read = true;
        configured.validate().unwrap();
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
                0 => agent_mut(&mut changed).user_issuer = "https://other.example.com".into(),
                1 => agent_mut(&mut changed).tenant = "tenant-b".into(),
                2 => agent_mut(&mut changed).user_subject = "bob".into(),
                _ => agent_mut(&mut changed).agent_id = "other-agent".into(),
            }
            assert_ne!(original_key, changed.scope_key());
            assert_ne!(original.version_prefix(), changed.version_prefix());
        }
        let mut joined_left = original.clone();
        agent_mut(&mut joined_left).user_subject = "ab".into();
        agent_mut(&mut joined_left).agent_id = "c".into();
        let mut joined_right = original;
        agent_mut(&mut joined_right).user_subject = "a".into();
        agent_mut(&mut joined_right).agent_id = "bc".into();
        assert_ne!(joined_left.scope_key(), joined_right.scope_key());
    }

    #[test]
    fn physical_paths_hash_opaque_identity_and_require_canonical_revisions() {
        let config = config();
        let mut scope = scope();
        agent_mut(&mut scope).user_subject = "../../other/user".into();
        agent_mut(&mut scope).agent_id = "agent/with/slashes".into();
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
