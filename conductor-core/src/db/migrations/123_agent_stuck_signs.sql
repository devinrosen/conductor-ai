-- Signs that an agent step is stuck (#4090). workflow/stuck_signs.rs has all SQL on this table.
--
-- One row per step occurrence (run, step name, iteration) and sign, the first time the sign was
-- seen. A sign only warns: the agent goes on. An attempt that goes on after a stop at the turn
-- limit is a new step row of the same occurrence, so it adds no row.
CREATE TABLE IF NOT EXISTS agent_stuck_signs (
    workflow_run_id TEXT NOT NULL,
    -- The step's name, as its rows have it.
    step_name       TEXT NOT NULL,
    iteration       INTEGER NOT NULL DEFAULT 0,
    -- `no_change`: no change to the worktree in `[agents] stuck_no_change_turns` turns.
    sign            TEXT NOT NULL,
    -- The attempt (step row) that saw it, and its agent run.
    step_id         TEXT NOT NULL,
    agent_run_id    TEXT,
    -- What was seen, for a person.
    detail          TEXT NOT NULL,
    -- The agent's turn when it was seen.
    turn            INTEGER NOT NULL,
    -- RFC 3339.
    seen_at         TEXT NOT NULL,
    -- RFC 3339; set when `queue wait` returned it, so several watchers return it once.
    reported_at     TEXT,
    PRIMARY KEY (workflow_run_id, step_name, iteration, sign)
);

CREATE INDEX IF NOT EXISTS idx_agent_stuck_signs_step ON agent_stuck_signs (step_id);
