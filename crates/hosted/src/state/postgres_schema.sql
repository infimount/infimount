-- Version 3. Qualified tables hold immutable publication generations, workspace
-- heads, library metadata and accounting. Standalone stages retain a local
-- binding. Portable workspace replicas use one stable deployment binding and
-- the shared content retirement-fence protocol.
CREATE SCHEMA IF NOT EXISTS infimount_state;

CREATE TABLE IF NOT EXISTS infimount_state.metadata (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    schema_version integer NOT NULL CHECK (schema_version = 3),
    binding text NOT NULL,
    fingerprint text NOT NULL,
    initialized boolean NOT NULL,
    cursor_key bytea NOT NULL CHECK (octet_length(cursor_key) = 32),
    migration_hash text,
    generation bigint NOT NULL DEFAULT 0 CHECK (generation >= 0),
    reservation_count bigint NOT NULL DEFAULT 0 CHECK (reservation_count >= 0),
    reserved_bytes bigint NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    pending_uploads bigint NOT NULL DEFAULT 0 CHECK (pending_uploads >= 0),
    object_count bigint NOT NULL DEFAULT 0 CHECK (object_count >= 0),
    receipt_count bigint NOT NULL DEFAULT 0 CHECK (receipt_count >= 0),
    event_count bigint NOT NULL DEFAULT 0 CHECK (event_count >= 0),
    cursor_count bigint NOT NULL DEFAULT 0 CHECK (cursor_count >= 0),
    active_grant_count bigint NOT NULL DEFAULT 0 CHECK (active_grant_count >= 0),
    completed_grant_count bigint NOT NULL DEFAULT 0 CHECK (completed_grant_count >= 0)
);

CREATE TABLE IF NOT EXISTS infimount_state.grants (
    id text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 131072),
    owner text GENERATED ALWAYS AS (payload->>'owner') STORED NOT NULL,
    kind text GENERATED ALWAYS AS (payload->>'kind') STORED NOT NULL,
    status text GENERATED ALWAYS AS (payload->'data'->>'status') STORED,
    expires_at bigint GENERATED ALWAYS AS ((payload->>'expires_at')::bigint) STORED NOT NULL
);
CREATE INDEX IF NOT EXISTS grants_active_expiry ON infimount_state.grants(expires_at, id)
    WHERE kind <> 'completed';
CREATE INDEX IF NOT EXISTS grants_reclaim ON infimount_state.grants(kind, status, id);

CREATE TABLE IF NOT EXISTS infimount_state.reservations (
    id text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 16384),
    owner text GENERATED ALWAYS AS (payload->>'owner') STORED NOT NULL,
    kind text GENERATED ALWAYS AS (payload->>'kind') STORED NOT NULL,
    phase text GENERATED ALWAYS AS (payload->>'phase') STORED NOT NULL,
    expires_at bigint GENERATED ALWAYS AS ((payload->>'expires_at')::bigint) STORED NOT NULL
);
CREATE INDEX IF NOT EXISTS reservations_expiry ON infimount_state.reservations(phase, expires_at, id);
CREATE INDEX IF NOT EXISTS reservations_phase_id ON infimount_state.reservations(phase, id);

-- A path has one claim from reservation until confirmed physical deletion.
-- object_key is the existing domain-separated SHA-256 storage/path identity.
CREATE TABLE IF NOT EXISTS infimount_state.target_claims (
    object_key text PRIMARY KEY,
    publication_id text NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS infimount_state.objects (
    object_key text PRIMARY KEY REFERENCES infimount_state.target_claims(object_key),
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 32768),
    publication_id text GENERATED ALWAYS AS (payload->>'publication_id') STORED NOT NULL UNIQUE,
    expires_at bigint GENERATED ALWAYS AS ((payload->>'expires_at')::bigint) STORED,
    delete_pending boolean GENERATED ALWAYS AS ((payload->>'delete_pending')::boolean) STORED NOT NULL
);
CREATE INDEX IF NOT EXISTS objects_expiry ON infimount_state.objects(expires_at, object_key)
    WHERE expires_at IS NOT NULL AND NOT delete_pending;
CREATE INDEX IF NOT EXISTS objects_pending ON infimount_state.objects(object_key)
    WHERE delete_pending;

CREATE TABLE IF NOT EXISTS infimount_state.receipts (
    id text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 16384),
    expires_at bigint GENERATED ALWAYS AS ((payload->>'expires_at')::bigint) STORED NOT NULL
);
CREATE INDEX IF NOT EXISTS receipts_expiry ON infimount_state.receipts(expires_at, id);

CREATE TABLE IF NOT EXISTS infimount_state.cursors (
    id text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 131072),
    owner text GENERATED ALWAYS AS (payload->>'owner') STORED NOT NULL,
    expires_at bigint GENERATED ALWAYS AS ((payload->>'expires_at')::bigint) STORED NOT NULL
);
CREATE INDEX IF NOT EXISTS cursors_expiry ON infimount_state.cursors(expires_at, id);

CREATE TABLE IF NOT EXISTS infimount_state.events (
    id text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 32768),
    attempts integer GENERATED ALWAYS AS ((payload->>'attempts')::integer) STORED NOT NULL,
    next_attempt_at bigint GENERATED ALWAYS AS ((payload->>'next_attempt_at')::bigint) STORED NOT NULL,
    leased_until bigint GENERATED ALWAYS AS ((payload->>'leased_until')::bigint) STORED NOT NULL,
    delivered_at bigint GENERATED ALWAYS AS ((payload->>'delivered_at')::bigint) STORED,
    failed_at bigint GENERATED ALWAYS AS ((payload->>'failed_at')::bigint) STORED
);
CREATE INDEX IF NOT EXISTS events_due ON infimount_state.events(next_attempt_at, leased_until, id)
    WHERE delivered_at IS NULL AND failed_at IS NULL;
CREATE INDEX IF NOT EXISTS events_exhausted ON infimount_state.events(attempts, leased_until, id)
    WHERE delivered_at IS NULL AND failed_at IS NULL;
CREATE INDEX IF NOT EXISTS events_terminal ON infimount_state.events((coalesce(delivered_at, failed_at)), id)
    WHERE delivered_at IS NOT NULL OR failed_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS infimount_state.principal_usage (
    owner text PRIMARY KEY,
    reservation_count bigint NOT NULL DEFAULT 0 CHECK (reservation_count >= 0),
    reserved_bytes bigint NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    cursor_count bigint NOT NULL DEFAULT 0 CHECK (cursor_count >= 0)
);

CREATE TABLE IF NOT EXISTS infimount_state.quota_usage (
    storage_id text NOT NULL,
    prefix_key text NOT NULL,
    prefix text NOT NULL,
    bytes bigint NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    objects bigint NOT NULL DEFAULT 0 CHECK (objects >= 0),
    PRIMARY KEY(storage_id, prefix_key)
);


-- Current workspace heads pin an accounted object. Deletions retain tombstones.
-- C collation keeps path keysets and directory ranges byte ordered on all hosts.
CREATE TABLE IF NOT EXISTS infimount_state.workspace_heads (
    head_key text PRIMARY KEY,
    payload jsonb NOT NULL CHECK (octet_length(payload::text) <= 32768),
    scope_key text GENERATED ALWAYS AS (payload->>'scope_key') STORED NOT NULL,
    path text COLLATE "C" GENERATED ALWAYS AS (payload->>'path') STORED NOT NULL,
    object_key text UNIQUE REFERENCES infimount_state.objects(object_key),
    UNIQUE(scope_key, path),
    CHECK ((object_key IS NULL) = (payload->'object' = 'null'::jsonb))
);
CREATE INDEX IF NOT EXISTS workspace_live_paths ON infimount_state.workspace_heads(scope_key, path)
    WHERE object_key IS NOT NULL;
