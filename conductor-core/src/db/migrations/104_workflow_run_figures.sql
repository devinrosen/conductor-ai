-- What a finished run cost and took, and how that ranks among its workflow's recent runs (#4009).
-- tree_cost_usd: the recorded cost of the run and its child runs. The older total_cost_usd is a
-- different column, for the cost-spike notification (#4057). active_duration_ms: wall time less
-- the waits for a person, a queue slot or a usage limit. figures_ended_at: the ended_at the
-- figures were computed for, so they count only while it equals ended_at.
ALTER TABLE workflow_runs ADD COLUMN tree_cost_usd REAL;
ALTER TABLE workflow_runs ADD COLUMN active_duration_ms INTEGER;
ALTER TABLE workflow_runs ADD COLUMN cost_percentile REAL;
ALTER TABLE workflow_runs ADD COLUMN duration_percentile REAL;
ALTER TABLE workflow_runs ADD COLUMN figures_ended_at TEXT;
-- Waits that no step row shows. ended_at is NULL while the run waits.
-- Migration 110 rebuilds this table; `without_old_shape_parts` leaves the marked part out for a
-- table that has its new shape already.
-- <old shape>
CREATE TABLE IF NOT EXISTS workflow_run_waits (
    id              TEXT PRIMARY KEY,
    workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('slot','usage_limit')),
    started_at      TEXT NOT NULL,
    ended_at        TEXT
);
CREATE INDEX IF NOT EXISTS idx_workflow_run_waits_run ON workflow_run_waits(workflow_run_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_workflow_run_waits_open
    ON workflow_run_waits(workflow_run_id, kind) WHERE ended_at IS NULL;
-- </old shape>
-- Holds every column the ranking reads. They sit behind the large definition_snapshot in the
-- table, so reading them there would walk each run's snapshot.
CREATE INDEX IF NOT EXISTS idx_workflow_runs_figures ON workflow_runs(
    workflow_name, started_at, parent_workflow_run_id, status, dry_run, ended_at,
    figures_ended_at, tree_cost_usd, active_duration_ms, id
);
