-- The API server's named keys (#4533, docs/design/server-keys.md). server_keys.rs has all SQL on
-- this table. The server doesn't check them yet.
--
-- Only a key's digest is stored, never the key. A revoked key keeps its row.
CREATE TABLE IF NOT EXISTS server_keys (
    -- ULID.
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    -- `person` may do everything, `machine` only read.
    role         TEXT NOT NULL CHECK (role IN ('person', 'machine')),
    -- SHA-256 of the whole key, prefix included, in lowercase hex.
    digest       TEXT NOT NULL UNIQUE,
    -- RFC 3339.
    created_at   TEXT NOT NULL,
    -- RFC 3339; NULL when never used.
    last_used_at TEXT,
    -- RFC 3339; NULL while the key is in use.
    revoked_at   TEXT
);

-- A name is unique among the keys in use; a revoked key's name can be used again.
CREATE UNIQUE INDEX IF NOT EXISTS idx_server_keys_name_in_use
    ON server_keys (name) WHERE revoked_at IS NULL;
