-- The releases queued with `conductor queue add <repo> --release X.Y.Z` (#4454). The queue runner
-- starts the `release` workflow of one once its milestone is done, and follows its run. The column
-- `until_conductor` on `conductor_queue_pause` (the version of conductor whose install ends the
-- pause) is added by `add_queue_releases` in migrations.rs, which skips it when it is there.
CREATE TABLE IF NOT EXISTS queue_releases (
    -- A ULID.
    id         TEXT PRIMARY KEY,
    repo_id    TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    -- The release: its branch is `release/<version>`.
    version    TEXT NOT NULL,
    -- `waiting` for its milestone, `running` its run, `failed` (see `reason`), or `done` once it
    -- shipped. A `done` row is kept, so that the release isn't queued again.
    state      TEXT NOT NULL CHECK (state IN ('waiting', 'running', 'failed', 'done')),
    -- The `release` run the runner started; NULL before it starts, and when its worktree was
    -- refused.
    run_id     TEXT,
    -- Why it failed, for `failed`.
    reason     TEXT,
    -- RFC 3339: when it was queued, when its run started and when it failed or shipped.
    added_at   TEXT NOT NULL,
    started_at TEXT,
    ended_at   TEXT,
    UNIQUE (repo_id, version)
);
