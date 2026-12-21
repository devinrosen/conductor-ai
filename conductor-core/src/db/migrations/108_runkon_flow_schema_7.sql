-- What runkon-flow's schema versions 4 to 7 add to the workflow tables, which conductor owns and
-- migrates itself (#4100). Columns and indexes as in runkon-flow's CANONICAL_SCHEMA_DDL and
-- docs/storage/workflow-tables.md. The wake counter, runkon_wake (v7), comes from
-- runkon_pool::create_wake_table in migrations.rs.
-- v4: a running script step's newest progress line and the time of its last output.
ALTER TABLE workflow_run_steps ADD COLUMN progress TEXT;
ALTER TABLE workflow_run_steps ADD COLUMN last_output_at TEXT;
-- v6: the file a script step's attempt runs and its layer.
ALTER TABLE workflow_run_steps ADD COLUMN script_file TEXT;
ALTER TABLE workflow_run_steps ADD COLUMN script_layer TEXT;
-- v5: the indexes RunStore::list_runs reads by.
CREATE INDEX IF NOT EXISTS idx_workflow_runs_workflow_name_id
    ON workflow_runs(workflow_name, id);
CREATE INDEX IF NOT EXISTS idx_workflow_runs_parent_id
    ON workflow_runs(parent_workflow_run_id, id);
CREATE INDEX IF NOT EXISTS idx_workflow_runs_status_id
    ON workflow_runs(status, id);
