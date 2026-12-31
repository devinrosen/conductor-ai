-- Agent steps stopped at their turn limit (#4089). workflow/turn_limit.rs has all SQL on both
-- tables.
--
-- step_turn_limits: the turn limit a person (or an agent) gave one agent step of one run with
-- `--max-turns` on `queue retry` or `workflow resume`. The agent executor uses it ahead of the
-- step's `max_turns` in the `.wf` file and the config, for every attempt of that step in that run.
-- An explicit retry or resume of the run replaces the run's rows; the runner's own resumes leave
-- them, so the limit survives a restart of the runner or the engine.
CREATE TABLE IF NOT EXISTS step_turn_limits (
    workflow_run_id TEXT NOT NULL,
    -- The step's name, as its rows and `--from-step` have it.
    step_name       TEXT NOT NULL,
    max_turns       INTEGER NOT NULL CHECK (max_turns >= 1),
    -- `person` or `agent`.
    set_by          TEXT NOT NULL,
    -- RFC 3339.
    set_at          TEXT NOT NULL,
    PRIMARY KEY (workflow_run_id, step_name)
);

-- turn_limit_stops: one row per attempt of an agent step that stopped at its turn limit, with the
-- worktree's state then (a git tree object). When the attempt before it of the same step
-- occurrence stopped too, the diff columns say what changed in the worktree between the two
-- stops; they are NULL otherwise, and when git couldn't tell.
CREATE TABLE IF NOT EXISTS turn_limit_stops (
    id              TEXT PRIMARY KEY,
    workflow_run_id TEXT NOT NULL,
    -- The failed attempt's row in workflow_run_steps.
    step_id         TEXT NOT NULL,
    step_name       TEXT NOT NULL,
    iteration       INTEGER NOT NULL DEFAULT 0,
    turns           INTEGER NOT NULL,
    turn_limit      INTEGER NOT NULL,
    -- The worktree's tree, untracked files included; NULL when git couldn't make it.
    tree            TEXT,
    -- 1 when the attempt before it of the same step occurrence stopped at its limit too.
    follows_stop    INTEGER NOT NULL DEFAULT 0,
    changed_files   INTEGER,
    insertions      INTEGER,
    deletions       INTEGER,
    -- A JSON array of the first changed paths.
    files           TEXT,
    -- RFC 3339.
    stopped_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_turn_limit_stops_run ON turn_limit_stops (workflow_run_id, step_name);
CREATE INDEX IF NOT EXISTS idx_turn_limit_stops_step ON turn_limit_stops (step_id);
