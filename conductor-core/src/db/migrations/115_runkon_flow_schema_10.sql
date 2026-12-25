-- Brings the workflow tables, which conductor owns and migrates itself, to runkon-flow's schema
-- version 10 (#3911): the pause asked for a run tree, on its root run (runkon#447). Each column is
-- added only when the table lacks it (`add_runkon_flow_schema_10`), so a re-run is a no-op.
ALTER TABLE workflow_runs ADD COLUMN pause_requested_by TEXT;
ALTER TABLE workflow_runs ADD COLUMN pause_reason TEXT;
ALTER TABLE workflow_runs ADD COLUMN pause_requested_at TEXT;
INSERT OR IGNORE INTO runkon_flow_schema_versions (version, description)
    VALUES (10, 'add workflow_runs.pause_requested_by, pause_reason and pause_requested_at (#447)');
-- What conductor adds to the queue pause (#3911), which runkon's pause doesn't hold, in one row at
-- most. A non-empty `except_tickets` (a JSON array of ticket references) makes it a pause of
-- conductor's own, which holds every other item through the host's start check, with its `reason`,
-- `since`, `until` and `let_merges_finish`. Without it, runkon's pause is the one in force.
-- `paused_runs` (a JSON array of run ids) are the runs `queue pause --in-flight` paused, which
-- `queue resume` resumes.
CREATE TABLE IF NOT EXISTS conductor_queue_pause (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    except_tickets    TEXT NOT NULL DEFAULT '[]',
    paused_runs       TEXT NOT NULL DEFAULT '[]',
    reason            TEXT,
    since             TEXT,
    until             TEXT,
    let_merges_finish INTEGER NOT NULL DEFAULT 0
);
