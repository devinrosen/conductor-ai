-- Brings the workflow tables, which conductor owns and migrates itself, to runkon-flow's schema
-- version 9 (#4286): workflow_run_waits in the shape of runkon-flow's CANONICAL_SCHEMA_DDL, where
-- its store records a run's waits for a pool place, for an outside source and the gap before a
-- resume. Migration 104 made conductor's own table of that name. Its rows are kept: a `slot` wait
-- is a `pool` wait for the `agent` pool, and a `usage_limit` wait moves to conductor_usage_waits,
-- because runkon-flow's reader refuses a kind it doesn't know.
--
-- `add_runkon_flow_schema_9` leaves the two marked parts out when the table has the new shape.
-- <old shape>
ALTER TABLE workflow_run_waits RENAME TO workflow_run_waits_old;
-- </old shape>
CREATE TABLE IF NOT EXISTS workflow_run_waits (
    id         TEXT PRIMARY KEY,
    run_id     TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_id    TEXT,
    kind       TEXT NOT NULL,
    detail     TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT
);
-- From the moment a usage limit ended a run until its resume. ended_at is NULL until then.
CREATE TABLE IF NOT EXISTS conductor_usage_waits (
    id         TEXT PRIMARY KEY,
    run_id     TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    started_at TEXT NOT NULL,
    ended_at   TEXT
);
-- <old shape>
INSERT INTO workflow_run_waits (id, run_id, step_id, kind, detail, started_at, ended_at)
    SELECT id, workflow_run_id, NULL, 'pool', 'agent', started_at, ended_at
    FROM workflow_run_waits_old WHERE kind = 'slot';
INSERT INTO conductor_usage_waits (id, run_id, started_at, ended_at)
    SELECT id, workflow_run_id, started_at, ended_at
    FROM workflow_run_waits_old WHERE kind = 'usage_limit';
-- Its indexes go with it, so that their names are free.
DROP TABLE workflow_run_waits_old;
-- </old shape>
CREATE INDEX IF NOT EXISTS idx_workflow_run_waits_run
    ON workflow_run_waits(run_id);
CREATE INDEX IF NOT EXISTS idx_conductor_usage_waits_run
    ON conductor_usage_waits(run_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_conductor_usage_waits_open
    ON conductor_usage_waits(run_id) WHERE ended_at IS NULL;
INSERT OR IGNORE INTO runkon_flow_schema_versions (version, description)
    VALUES (9, 'add workflow_run_waits, pool waits and the gap before a resume (#393)');
