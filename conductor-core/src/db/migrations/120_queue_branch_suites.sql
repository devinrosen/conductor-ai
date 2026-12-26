-- The device suites on a base branch (#4491): what `[queue.branch_suites]` in a repo's
-- pipeline.toml keeps between the queue runner's decisions and across a restart. queue/
-- branch_suites.rs has all SQL on both tables. Neither is a workflow table.

-- One row for each repo and base branch the suites have run on or counted merges into.
CREATE TABLE IF NOT EXISTS queue_branch_suites (
    repo_id              TEXT NOT NULL,
    base_branch          TEXT NOT NULL,
    -- The commit of the last run that passed, or that a person accepted. NULL until then.
    last_good_sha        TEXT,
    -- RFC 3339.
    last_good_at         TEXT,
    -- passed or accepted.
    last_good_kind       TEXT,
    -- 1 after `--accept`: the suites run again after the next merge.
    run_after_next_merge INTEGER NOT NULL DEFAULT 0,
    -- The run going on, or finished and not yet settled. NULL when none.
    run_id               TEXT,
    run_sha              TEXT,
    -- The run's FEATURE_BASE_BRANCH: the last good commit. Empty when none was known.
    run_since_sha        TEXT,
    -- The largest seq of queue_branch_suite_merges the run's commit contains.
    run_through_seq      INTEGER,
    -- 1, or 2 for the rerun after a failure and for `--run`.
    attempt              INTEGER NOT NULL DEFAULT 0,
    -- runner, person or agent.
    requested_by         TEXT,
    -- The last run that finished, and how: passed, failed or not_run.
    last_run_id          TEXT,
    last_run_sha         TEXT,
    last_result          TEXT,
    last_run_at          TEXT,
    -- JSON array of the failing checks and tests of the last failed run.
    last_failures        TEXT,
    -- RFC 3339: a run that never got to its checks is started again only after this.
    retry_after          TEXT,
    -- The hold of the queue's merges into the base: set when the suites failed twice.
    held_at              TEXT,
    held_sha             TEXT,
    -- JSON array of the failing checks and tests.
    held_failures        TEXT,
    PRIMARY KEY (repo_id, base_branch)
);
CREATE INDEX IF NOT EXISTS idx_queue_branch_suites_run_id ON queue_branch_suites(run_id);

-- The queue's merges into a matching base since the last good commit: the count is the rows.
CREATE TABLE IF NOT EXISTS queue_branch_suite_merges (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id     TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    -- The queue item. Not a foreign key: the item may be removed later.
    item_id     TEXT NOT NULL,
    -- The item's ticket label, such as #4491.
    ticket      TEXT,
    pr_number   INTEGER,
    -- RFC 3339.
    merged_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_queue_branch_suite_merges_base
    ON queue_branch_suite_merges(repo_id, base_branch, seq);
