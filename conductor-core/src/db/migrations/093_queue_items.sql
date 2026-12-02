-- The machine-wide milestone queue (#3494, part 1 of #3146). One queue, so no queue table.
CREATE TABLE queue_items (
    id              TEXT PRIMARY KEY,
    repo_id         TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    ticket_id       TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    base_branch     TEXT NOT NULL,
    workflow        TEXT NOT NULL DEFAULT 'ticket-to-pr',
    position        INTEGER NOT NULL,
    state           TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
                      ('pending', 'ready', 'running', 'gated', 'approved', 'merging',
                       'merged', 'parked', 'failed', 'cancelled')),
    workflow_run_id TEXT REFERENCES workflow_runs(id) ON DELETE SET NULL,
    worktree_id     TEXT REFERENCES worktrees(id) ON DELETE SET NULL,
    pr_number       INTEGER,
    parked_reason   TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

-- A ticket has at most one live item; a cancelled one doesn't count.
CREATE UNIQUE INDEX idx_queue_items_active_ticket ON queue_items(ticket_id) WHERE state != 'cancelled';
CREATE INDEX idx_queue_items_position ON queue_items(position);
CREATE INDEX idx_queue_items_state ON queue_items(state);
