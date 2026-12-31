-- Which workflow runs take their places in which pool, as set live (#4086). workflow: a name, or
-- '*' for every workflow. repo_id: NULL for every repo. pool: NULL for none. until: when the row
-- stops counting; NULL means until it is removed.
CREATE TABLE IF NOT EXISTS queue_pool_assignments (
    id         TEXT PRIMARY KEY,
    workflow   TEXT NOT NULL,
    repo_id    TEXT REFERENCES repos(id) ON DELETE CASCADE,
    runs       TEXT NOT NULL CHECK (runs IN ('queue','outside')),
    pool       TEXT,
    until      TEXT,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_queue_pool_assignments_target
    ON queue_pool_assignments(workflow, COALESCE(repo_id, ''), runs);
-- The own size of each pool that an assignment made. The config doesn't know these pools.
CREATE TABLE IF NOT EXISTS queue_pool_sizes (
    pool     TEXT PRIMARY KEY,
    capacity INTEGER NOT NULL
);
-- Top-level runs only. place_pool: the pool a run takes its places in from start to end; NULL is
-- none. started_by: 'queue' or 'outside'; NULL for a run from before this column.
ALTER TABLE workflow_runs ADD COLUMN place_pool TEXT;
ALTER TABLE workflow_runs ADD COLUMN started_by TEXT;
