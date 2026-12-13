# Persistent uploads and selected agent inputs

Infimount stores a user's uploaded originals once and lets that user select them
for different agents and conversations. An agent's editable workspace stays
private to that user and agent. The backing bucket or filesystem needs only the
Infimount service identity. It does not need a concept of application users.

| Files | Owner | Mutability | Visibility |
| --- | --- | --- | --- |
| User uploads | Issuer, tenant, user subject | Immutable original per file ID, explicit deletion | User's authenticated library UI |
| Selected inputs | User upload reference plus target agent | Read-only, pinned revision | Only explicitly selected aliases in that agent's trusted run/thread context |
| Agent working files | Issuer, tenant, user subject, agent ID | Compare-and-swap replacement and deletion | That user's particular agent across sessions |

The library does not automatically appear in every agent's file tree. Selecting
one input does not let that agent browse other uploads. Sharing an upload with a
second agent creates another reference, not another permanent content copy.
Cross-user and cross-tenant sharing are outside this contract.

## Gateway authorization

The trusted application gateway authenticates the user, resolves the owner tenant
and checks access to the target agent. It derives identity fields in server code.
Neither the browser's chosen file ID nor model arguments may choose a different
owner. Infimount independently checks the gateway's complete configured service
identity and allowed end-user issuer/tenant on every operation.

Library permissions are separate from workspace and artifact permissions:

| Operation | Token scope | Matching workspace delegate flag |
| --- | --- | --- |
| List, stat or read user uploads | `infimount:library:read` | `library_read: true` |
| Upload, complete, abort or delete originals | `infimount:library:write` | `library_write: true` |
| Read mutable agent files | `infimount:workspace:read` | `read: true` |
| Mutate agent files | `infimount:workspace:write` | `write: true` |

The two library flags default to false. Each permission requires both its token
scope and its configured delegate flag. Write permission does not imply read.
Existing agent scopes retain their exact JSON shape and lookup hashes.

Input selections are enforced by the trusted gateway's SDK view. They are not
signed bearer grants for a sandbox. Keep the broad library client, credential
callback and saved selection outside model-editable files and sandbox processes.
The gateway must recheck applicable user/agent permissions when restoring a run
and when supplying fresh tokens. A generic library browse tool must not be added
to an agent that should see only selected inputs.

## Upload, display, download and delete

`UserLibraryClient` in `infimount.library` uses the authenticated proxy upload
flow. It supplies exact size and SHA-256, completes publication, then returns:

| Field | Purpose |
| --- | --- |
| `file_id` | Stable opaque canonical UUID, independent of filename |
| `revision` | Immutable server-issued revision used for reads and deletion |
| `display_name` | Original printable basename for the UI |
| `size_bytes`, `sha256`, `content_type` | Verified content metadata |
| `created_at_unix_seconds` | Publication time |

The UI can show persisted uploads after a new login or conversation by calling
`list_files()`. `get_file(file_id)` retrieves one record. Download through
`read_file(file_id, revision=record.revision)`, which returns `UserFileContent`.
`delete_file(file_id, expected_revision=record.revision)` creates a tombstone and
removes the file from live listing. Render display names as text, not HTML, and
let the application's normal download response handle attachment headers.

Two uploads named `report.pdf` receive different IDs. A filename is metadata,
never a storage key or authorization boundary. Updating an original means a new
upload and a new ID. The API rejects replacement and also rejects reusing a
deleted ID. This prevents a saved attachment from silently changing meaning.

The API checks that upload metadata and its eventual completion receipt fit the
existing database record capacities before allocating an upload or accepting
file bytes. Metadata that cannot be stored returns HTTP 413. The check measures
the encoded record, including Unicode and JSON escaping, rather than imposing
a separate filename-length cap. Long names that fit can still commit and replay.

Applications may allocate `file_id` and `operation_id` before sending bytes.
For an ambiguous network failure, reuse both IDs with exactly the same name,
bytes and content type. The SDK attaches both IDs to `WorkspaceError` if it
allocated them. It never performs an automatic unconditional retry. Reusing an
operation ID with different accepted parameters conflicts. After receipt expiry,
reconcile the known file ID and its content metadata before starting a new upload.

Deleting an original prevents later selected reads. It cannot recall bytes that
were already read or copied into a running sandbox. Removing an attachment from
a conversation should remove its selection metadata, not delete the user's
original. The UI should make those distinct actions clear.

## Explicit selection and persistence

The gateway calls:

```python
selection = library.select_inputs(
    agent_scope,
    {"reference/report.pdf": uploaded.file_id},
)
saved_selection = selection.to_dict()
```

`select_inputs` resolves each selected file ID to its current immutable revision.
Persist `saved_selection` in the application's trusted run or thread metadata.
It contains only the target agent owner, library owner and selected
`(alias, file_id, revision)` records. It contains no service token or storage URL.
The application can store it next to its LangGraph thread/checkpoint records.
Infimount does not provide the application's conversation database.

On a later session, restore with `InputSelection.from_dict(saved_selection)` and
bind it through `library.inputs(selection, agent_scope=current_agent_scope)`.
The current target agent must match the saved agent, and both scopes must have
the same issuer, tenant and user. A reference selected for agent A cannot be
silently used as agent B's saved selection. The user may explicitly select the
same original for agent B in a separate selection.

Each selected read asks for the pinned revision. Missing or deleted originals
are unavailable. An unexpected newer revision conflicts. No operation resolves
the same alias to arbitrary new content. Aliases are confined relative file
paths. Duplicate aliases and overlapping file/directory aliases are rejected.

## DeepAgents integration

Use the same qualified DeepAgents version as the mutable workspace adapter.
Mount the selected input backend at a separate route:

```python
from collections.abc import Callable

from deepagents.backends import CompositeBackend
from infimount.deepagents import InfimountBackend, InfimountInputsBackend
from infimount.library import InputSelection, UserLibraryClient
from infimount.workspace import UserLibraryScope, WorkspaceClient, WorkspaceScope


def agent_file_backend(
    service_url: str,
    agent_scope: WorkspaceScope,
    token_provider: Callable[[], str],
    saved_selection: dict,
) -> CompositeBackend:
    library_scope = UserLibraryScope(
        agent_scope.user_issuer, agent_scope.tenant, agent_scope.user_subject,
    )
    library = UserLibraryClient(service_url, library_scope, token_provider)
    selection = InputSelection.from_dict(saved_selection)
    inputs = library.inputs(selection, agent_scope=agent_scope)
    workspace = WorkspaceClient(service_url, agent_scope, token_provider)
    return CompositeBackend(
        default=InfimountBackend(workspace),
        routes={"/inputs/": InfimountInputsBackend(inputs)},
    )
```

This function runs in trusted orchestration after current user/agent access is
verified. Pass its result to `create_deep_agent`. `/inputs/` exposes only selected
aliases and supports read, list, glob, grep and binary download. Write, edit,
delete and upload return permission denied without contacting the library.
The default route remains the mutable private agent workspace. Construct a new
backend for each independent run using the same persistent owner tuple.

The adapter rejects mounting a whole user-library `WorkspaceClient` as an agent
backend. Use `InfimountInputsBackend` with an explicit selection. These are
trusted Python objects, not a secure isolation boundary for arbitrary Python
execution inside the same process.

## Sandbox integration

`materialize_inputs(selected_client, sandbox, sandbox_root="/inputs")` from
`infimount.sandbox` copies the selected pinned bytes. Its async equivalent is
`amaterialize_inputs`. It returns an `InputMaterialization` receipt with per-file
outcomes, not a writable workspace snapshot. Passing it to `commit` is rejected.

The sandbox receives only its private paths and bytes. It can alter those local
copies if its filesystem allows it, but it has no write-back route to originals.
Use the existing mutable-workspace materialize/commit flow separately for
accepted agent outputs. The platform must isolate the sandbox directory by user
and run and must not reuse a directory containing another user's files.

## Wire contract

Library operations reuse authenticated `POST /workspace`. The scope is explicit:

```json
{
  "kind": "user_library",
  "user_issuer": "https://identity.example.com/realms/users",
  "tenant": "tenant-a",
  "user_subject": "opaque-user-subject"
}
```

No `agent_id`, physical root, bucket, session ID or `acting_for` field is accepted
in this scope. `path` is the UUID `file_id`, never the display name. Listing uses
an empty prefix and keyset pagination. Uploads require `display_name` and
`expected_revision: null`. Other transfer fields and endpoints follow the
[workspace HTTP contract](hosted-agent-workspaces.md#http-contract). Library
metadata responses add `display_name`. Agent responses retain their old shape.
Content and logical heads use the same selected metadata and storage providers
as the workspace profile. No additional database or cache is required.

## Qualification boundary

The SDK tests cover persistence across reconstructed clients, pagination,
owner isolation, immutable-ID reuse, exact retry IDs, explicit cross-agent
selection, revision pinning, credential-free manifest persistence, read-only
DeepAgents routes and sandbox copies. They run the actual pinned DeepAgents
protocol against a transport test double. Rust and hosted-process tests cover
the production authorization, storage and database contracts separately.

A proprietary application such as iQ Studio integrates through these public
APIs without exposing its source. Its acceptance test must exercise its actual
login, upload UI, saved conversations, membership revocation and sandbox launcher.
Infimount's repository tests cannot prove those application-specific decisions.
