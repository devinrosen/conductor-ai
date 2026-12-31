-- The closed-issue reads behind `GET /api/tickets/flow` (#4632). The three columns on `tickets`
-- (`filed_at`, `closed_at`, `closed_as`) are added by `add_ticket_flow` in migrations.rs, which
-- skips one that is there already. A ticket there before has NULL in all three until the next sync
-- of its GitHub source, and the flow counts no ticket with a NULL date.
--
-- One row per repo, written only after a read of its closed GitHub issues that read every page.
-- A failed read writes nothing.
CREATE TABLE IF NOT EXISTS ticket_closed_reads (
    repo_id       TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    -- RFC 3339: the first read's start less 26 weeks, where counting starts. Never updated.
    counting_from TEXT NOT NULL,
    -- RFC 3339: the start of the last read that succeeded, the route's `synced_at`.
    read_at       TEXT NOT NULL
);
