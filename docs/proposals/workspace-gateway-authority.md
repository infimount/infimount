# Trusted gateway authority for agent workspaces

## Ownership and trust

A workspace belongs to the tuple:

`(user issuer, tenant, user subject, agent ID)`

The subject is the identity provider's stable opaque subject. A display name,
email address, session ID, run ID or OAuth client ID does not identify a
workspace. The same user and agent resume the same files across sessions.
Different users, agents, tenants and issuers get separate metadata keys and
physical revision prefixes.

The gateway is the user authorization boundary. It verifies the user's access
token, resolves tenant membership, checks permission to run the selected agent,
and supplies one immutable scope to the workspace backend. Scheduled work derives
its owner from trusted stored job records and checks applicable current
permissions. Scope must not come from model arguments, a browser-selected root
or an audit attribution value.

Infimount independently authenticates the gateway service and permits only
operator-listed delegation. Each entry pins the complete gateway issuer,
subject, service tenant and client ID, plus the permitted user issuer and
workspace tenant. The service tenant and workspace tenant are separate:
a gateway in a platform tenant can serve an explicitly listed customer tenant.
Serving another tenant requires another explicit delegation entry.

The trusted gateway assertion is transmitted over authenticated TLS. It is not
an independently verified end-user token. The existing Keycloak service-account
profile is unchanged. Keycloak user tokens remain for the gateway to validate.
A separate signed assertion would need its own qualified contract if it crosses
an intermediary that may modify its scope.

## Permissions and storage

Workspace reads require both `infimount:workspace:read` on the gateway's token
and read permission on the matching delegate. Mutations similarly require
`infimount:workspace:write` and write permission. Neither scope implies
the other. Existing artifact scopes do not grant workspace mutation authority.
The optional `acting_for` field remains audit-only.

The workspace configuration selects one enabled writable S3 storage and a
private canonical prefix. SQLite or PostgreSQL indexed state is required.
The storage policy must allow reads and create-only revision writes without
interactive confirmation. More specific storage policy remains authoritative
when a revision is accessed.

The namespace uses hashed tenant, user and agent components. A logical path such
as `notes/report.md` never becomes an ownership component. Revisions use
canonical UUIDs beneath the private physical namespace. Ordinary artifact
tools must not expose that namespace.

A scoped backend is useful only if broad credentials remain outside model and
sandbox control. The gateway must not expose an additional generic storage tool
that bypasses the scoped backend using the same broad service credential.
Sandboxes receive selected input files and return candidate changes. The
trusted host commits those changes against their captured base revisions.

## Integration qualification

The Infimount tests cover exact gateway matching, tenant and issuer constraints,
independent read/write permissions, immutable owner-key separation, canonical
paths and configuration policy. They do not prove an external application's
membership decisions.

An actual gateway integration must verify resumed sessions, denied cross-user
and cross-agent access, revoked membership, scheduled owner resolution and
sandbox output commits. No live iQ Studio wiring is claimed without its source,
configuration and end-to-end evidence.

This authority contract does not change the hosted service's single-process
deployment boundary. PostgreSQL metadata alone does not make local transfer
staging available to another host.
