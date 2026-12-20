-- What `queue wait` reported about a step that takes longer than usual (#4003), so that watchers
-- don't repeat each other. slow_reported_at: set once per step, also by a stalled report.
-- stalled_last_change_at: the step's last progress when it was reported as stalled. Progress after
-- it makes a new stall worth reporting again.
CREATE TABLE IF NOT EXISTS step_delay_reports (
    step_id                TEXT PRIMARY KEY REFERENCES workflow_run_steps(id) ON DELETE CASCADE,
    slow_reported_at       TEXT,
    stalled_reported_at    TEXT,
    stalled_last_change_at TEXT
);
