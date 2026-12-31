-- What runkon-flow's schema version 8 adds to the workflow tables, which conductor owns and
-- migrates itself (#4282): workflow_step_usage, one row of tokens and cost per agent step
-- attempt, and its run_id index, as in runkon-flow's CANONICAL_SCHEMA_DDL. Then
-- runkon_flow_schema_versions as runkon-flow's SCHEMA_HISTORY_DDL has it, with version 8
-- recorded, so runkon's SchemaStore::schema_version reads the tables as current.
CREATE TABLE IF NOT EXISTS workflow_step_usage (
    id                 TEXT    PRIMARY KEY,
    run_id             TEXT    NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_id            TEXT    NOT NULL,
    attempt            INTEGER NOT NULL,
    model              TEXT,
    input_tokens       INTEGER,
    output_tokens      INTEGER,
    cache_read_tokens  INTEGER,
    cache_write_tokens INTEGER,
    cost_usd           REAL,
    recorded_at        TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_step_usage_run
    ON workflow_step_usage(run_id);
CREATE TABLE IF NOT EXISTS runkon_flow_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL DEFAULT (datetime('now'))
);
INSERT OR IGNORE INTO runkon_flow_schema_versions (version, description)
    VALUES (8, 'add workflow_step_usage, each agent step attempt''s tokens and cost (#415)');
