-- Indexes for the statements that read all agent runs or workflow runs (#4348). Each partial one
-- is small, and SQLite uses it only for a statement that repeats its predicate, so the statements
-- named here do.

-- Active runs: idle sessions (notify/session_idle.rs), the reaper (agent/manager/orphans.rs), the
-- counts per repo (agent/manager/aggregation.rs), the run list by an active status. Not over every
-- run: SQLite would then search other statements by `status`, which most of the table shares.
CREATE INDEX IF NOT EXISTS idx_agent_runs_active ON agent_runs(status, started_at)
    WHERE status IN ('running', 'waiting_for_feedback', 'idle');
-- The run list, newest first (agent/manager/queries.rs, list_agent_runs).
CREATE INDEX IF NOT EXISTS idx_agent_runs_started ON agent_runs(started_at);
-- The usage rate: the costs of the last days (usage/rate.rs).
CREATE INDEX IF NOT EXISTS idx_agent_runs_cost_ended ON agent_runs(ended_at)
    WHERE cost_usd IS NOT NULL;
-- Sessions taken over from a headless run (session/takeover.rs).
CREATE INDEX IF NOT EXISTS idx_agent_runs_takeover ON agent_runs(runtime, started_at)
    WHERE runtime = 'interactive' AND parent_run_id IS NOT NULL;
-- The newest runs of every repo (workflow/manager/queries.rs, list_all_workflow_runs).
CREATE INDEX IF NOT EXISTS idx_workflow_runs_started ON workflow_runs(started_at);
