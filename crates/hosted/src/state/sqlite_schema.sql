-- Version 3. Indexed embedded metadata. BEGIN IMMEDIATE serializes mutations,
-- while WAL readers retain snapshots. The service lifetime lock owns local
-- staging. Database, WAL and shared-memory sidecars stay on local Linux storage.

CREATE TABLE IF NOT EXISTS infimount_metadata (
    singleton INTEGER PRIMARY KEY DEFAULT 1 CHECK (singleton = 1),
    schema_version INTEGER NOT NULL CHECK (schema_version = 3),
    binding TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    initialized INTEGER NOT NULL,
    cursor_key BLOB NOT NULL CHECK (length(cursor_key) = 32),
    migration_hash TEXT,
    generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    reservation_count INTEGER NOT NULL DEFAULT 0 CHECK (reservation_count >= 0),
    reserved_bytes INTEGER NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    pending_uploads INTEGER NOT NULL DEFAULT 0 CHECK (pending_uploads >= 0),
    object_count INTEGER NOT NULL DEFAULT 0 CHECK (object_count >= 0),
    receipt_count INTEGER NOT NULL DEFAULT 0 CHECK (receipt_count >= 0),
    event_count INTEGER NOT NULL DEFAULT 0 CHECK (event_count >= 0),
    cursor_count INTEGER NOT NULL DEFAULT 0 CHECK (cursor_count >= 0),
    active_grant_count INTEGER NOT NULL DEFAULT 0 CHECK (active_grant_count >= 0),
    completed_grant_count INTEGER NOT NULL DEFAULT 0 CHECK (completed_grant_count >= 0)
) STRICT;

CREATE TABLE IF NOT EXISTS infimount_grants (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 131072),
    owner TEXT GENERATED ALWAYS AS (json_extract(payload,'$.owner')) STORED NOT NULL,
    kind TEXT GENERATED ALWAYS AS (json_extract(payload,'$.kind')) STORED NOT NULL,
    status TEXT GENERATED ALWAYS AS (json_extract(payload,'$.data.status')) STORED,
    expires_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.expires_at')) STORED NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS grants_active_expiry ON infimount_grants(expires_at, id)
    WHERE kind <> 'completed';
CREATE INDEX IF NOT EXISTS grants_reclaim ON infimount_grants(kind, status, id);

CREATE TABLE IF NOT EXISTS infimount_reservations (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 16384),
    owner TEXT GENERATED ALWAYS AS (json_extract(payload,'$.owner')) STORED NOT NULL,
    kind TEXT GENERATED ALWAYS AS (json_extract(payload,'$.kind')) STORED NOT NULL,
    phase TEXT GENERATED ALWAYS AS (json_extract(payload,'$.phase')) STORED NOT NULL,
    expires_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.expires_at')) STORED NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS reservations_expiry ON infimount_reservations(phase, expires_at, id);
CREATE INDEX IF NOT EXISTS reservations_phase_id ON infimount_reservations(phase, id);

-- A path has one claim from reservation until confirmed physical deletion.
-- object_key is the existing domain-separated SHA-256 storage/path identity.
CREATE TABLE IF NOT EXISTS infimount_target_claims (
    object_key TEXT PRIMARY KEY,
    publication_id TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE IF NOT EXISTS infimount_objects (
    object_key TEXT PRIMARY KEY REFERENCES infimount_target_claims(object_key),
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 32768),
    publication_id TEXT GENERATED ALWAYS AS (json_extract(payload,'$.publication_id')) STORED NOT NULL UNIQUE,
    expires_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.expires_at')) STORED,
    delete_pending INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.delete_pending')) STORED NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS objects_expiry ON infimount_objects(expires_at, object_key)
    WHERE expires_at IS NOT NULL AND NOT delete_pending;
CREATE INDEX IF NOT EXISTS objects_pending ON infimount_objects(object_key)
    WHERE delete_pending;

CREATE TABLE IF NOT EXISTS infimount_receipts (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 16384),
    expires_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.expires_at')) STORED NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS receipts_expiry ON infimount_receipts(expires_at, id);

CREATE TABLE IF NOT EXISTS infimount_cursors (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 131072),
    owner TEXT GENERATED ALWAYS AS (json_extract(payload,'$.owner')) STORED NOT NULL,
    expires_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.expires_at')) STORED NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS cursors_expiry ON infimount_cursors(expires_at, id);

CREATE TABLE IF NOT EXISTS infimount_events (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 32768),
    attempts INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.attempts')) STORED NOT NULL,
    next_attempt_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.next_attempt_at')) STORED NOT NULL,
    leased_until INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.leased_until')) STORED NOT NULL,
    delivered_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.delivered_at')) STORED,
    failed_at INTEGER GENERATED ALWAYS AS (json_extract(payload,'$.failed_at')) STORED
) STRICT;
CREATE INDEX IF NOT EXISTS events_due ON infimount_events(next_attempt_at, leased_until, id)
    WHERE delivered_at IS NULL AND failed_at IS NULL;
CREATE INDEX IF NOT EXISTS events_exhausted ON infimount_events(attempts, leased_until, id)
    WHERE delivered_at IS NULL AND failed_at IS NULL;
CREATE INDEX IF NOT EXISTS events_terminal ON infimount_events((coalesce(delivered_at, failed_at)), id)
    WHERE delivered_at IS NOT NULL OR failed_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS infimount_principal_usage (
    owner TEXT PRIMARY KEY,
    reservation_count INTEGER NOT NULL DEFAULT 0 CHECK (reservation_count >= 0),
    reserved_bytes INTEGER NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    cursor_count INTEGER NOT NULL DEFAULT 0 CHECK (cursor_count >= 0)
) STRICT;

CREATE TABLE IF NOT EXISTS infimount_quota_usage (
    storage_id TEXT NOT NULL,
    prefix_key TEXT NOT NULL,
    prefix TEXT NOT NULL,
    bytes INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    objects INTEGER NOT NULL DEFAULT 0 CHECK (objects >= 0),
    PRIMARY KEY(storage_id, prefix_key)
) STRICT;


-- Logical workspace heads are independent of the immutable artifact namespace.
-- A current head pins one accounted object. Tombstones keep their CAS revision.
CREATE TABLE IF NOT EXISTS infimount_workspace_heads (
    head_key TEXT PRIMARY KEY,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND length(CAST(payload AS BLOB)) <= 32768),
    scope_key TEXT GENERATED ALWAYS AS (json_extract(payload,'$.scope_key')) STORED NOT NULL,
    path TEXT GENERATED ALWAYS AS (json_extract(payload,'$.path')) STORED NOT NULL,
    object_key TEXT UNIQUE REFERENCES infimount_objects(object_key),
    UNIQUE(scope_key, path),
    CHECK ((object_key IS NULL) = (json_type(payload,'$.object') = 'null'))
) STRICT;
CREATE INDEX IF NOT EXISTS workspace_live_paths ON infimount_workspace_heads(scope_key, path)
    WHERE object_key IS NOT NULL;
