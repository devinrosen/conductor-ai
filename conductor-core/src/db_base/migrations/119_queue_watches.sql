-- Who watches the queue, and what a person was told of (#4473).
--
-- queue_watches: one row for each `queue wait`, from the CLI or the MCP, while it runs and for a
-- day after it returned. queue/watch/watchers.rs has all SQL on the table; the rule of what is in
-- an agent's hands (queue/watch/hands.rs) reads it.
CREATE TABLE IF NOT EXISTS queue_watches (
    -- ULID.
    id               TEXT PRIMARY KEY,
    -- RFC 3339.
    started_at       TEXT NOT NULL,
    -- Who started the wait.
    actor            TEXT NOT NULL CHECK (actor IN ('person', 'agent')),
    -- The process that waits: the CLI's, or the MCP server's.
    pid              INTEGER NOT NULL,
    -- A JSON array of the repo IDs the wait covers; empty for every repo.
    repo_ids         TEXT NOT NULL DEFAULT '[]',
    -- A JSON array of the queue item IDs its `--ignore` named.
    ignored_item_ids TEXT NOT NULL DEFAULT '[]',
    -- RFC 3339; NULL while it runs.
    returned_at      TEXT,
    -- What it returned: the wait's outcome, or `error`.
    outcome          TEXT
);
CREATE INDEX IF NOT EXISTS idx_queue_watches_started_at ON queue_watches(started_at);
CREATE INDEX IF NOT EXISTS idx_queue_watches_returned_at ON queue_watches(returned_at);

-- needs_you_notices: each request a person was told of with `needs_you.waiting`, so it is told of
-- once across processes and restarts, and `needs_you.done` fires once when it is gone. All SQL on
-- the table is in notify/needs_you.rs.
CREATE TABLE IF NOT EXISTS needs_you_notices (
    -- The request's key: `gate|<step id>`, `question|<agent run id>` or `item|<id>|<kind>`.
    key           TEXT PRIMARY KEY,
    -- The request's kind.
    kind          TEXT NOT NULL,
    -- A JSON object of the event's fields, which `needs_you.done` repeats.
    fields        TEXT NOT NULL DEFAULT '{}',
    left_by_agent INTEGER NOT NULL DEFAULT 0,
    -- RFC 3339: when it was told of.
    waiting_at    TEXT NOT NULL,
    -- RFC 3339: when it was seen gone; NULL while it waits.
    done_at       TEXT
);
CREATE INDEX IF NOT EXISTS idx_needs_you_notices_done_at ON needs_you_notices(done_at);
