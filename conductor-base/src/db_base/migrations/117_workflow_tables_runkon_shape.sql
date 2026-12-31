-- Migration 117: conductor's last migration of the workflow tables (#4418). It rebuilds
-- workflow_runs and workflow_run_steps in runkon-flow's shape, and runkon-flow's own migration
-- runs after it at every open. `rebuild_workflow_tables_to` in migrations.rs runs each
-- `CREATE TABLE IF NOT EXISTS <t>` below as `CREATE TABLE <t>_new`, copies the rows into it and
-- renames it, and then runs the statements after `<after rebuild>`. Applied as it is, the file
-- changes no table, as `gen-schema-diagram` applies it.
--
-- Every column is kept, in conductor's order. runkon-flow's columns take runkon-flow's
-- definition: its CHECKs on status and role (which add 'agent'), with its values in its order
-- on one line each, no CHECK on trigger, and its NOT NULL and defaults. Conductor's foreign
-- keys and ON DELETE CASCADE stay.

CREATE TABLE IF NOT EXISTS workflow_runs (
    id                                TEXT    PRIMARY KEY,
    workflow_name                     TEXT    NOT NULL,
    worktree_id                       TEXT    REFERENCES worktrees(id) ON DELETE CASCADE,
    parent_run_id                     TEXT    REFERENCES agent_runs(id) ON DELETE CASCADE,
    status                            TEXT    NOT NULL DEFAULT 'pending'
                                          CHECK (status IN ('pending','running','completed','failed','cancelled','waiting','needs_resume','cancelling','stopped')),
    dry_run                           INTEGER NOT NULL DEFAULT 0,
    trigger                           TEXT    NOT NULL DEFAULT '',
    started_at                        TEXT    NOT NULL DEFAULT (datetime('now')),
    ended_at                          TEXT,
    result_summary                    TEXT,
    definition_snapshot               TEXT,
    inputs                            TEXT,
    ticket_id                         TEXT    REFERENCES tickets(id),
    repo_id                           TEXT    REFERENCES repos(id),
    parent_workflow_run_id            TEXT    REFERENCES workflow_runs(id),
    target_label                      TEXT,
    default_bot_name                  TEXT,
    iteration                         INTEGER NOT NULL DEFAULT 0,
    blocked_on                        TEXT,
    total_input_tokens                INTEGER,
    total_output_tokens               INTEGER,
    total_cache_read_input_tokens     INTEGER,
    total_cache_creation_input_tokens INTEGER,
    total_turns                       INTEGER,
    total_cost_usd                    REAL,
    total_duration_ms                 INTEGER,
    model                             TEXT,
    error                             TEXT,
    last_heartbeat                    TEXT,
    dismissed                         INTEGER NOT NULL DEFAULT 0,
    workflow_title                    TEXT,
    owner_token                       TEXT,
    lease_until                       TEXT,
    generation                        INTEGER NOT NULL DEFAULT 0,
    usage_admission                   TEXT,
    resume_after                      TEXT,
    resume_waiter_pid                 INTEGER,
    usage_limit_resumes               INTEGER NOT NULL DEFAULT 0,
    pipeline_base_version             TEXT,
    pipeline_base_sha256              TEXT,
    pipeline_overrides                TEXT,
    tree_cost_usd                     REAL,
    active_duration_ms                INTEGER,
    cost_percentile                   REAL,
    duration_percentile               REAL,
    figures_ended_at                  TEXT,
    place_pool                        TEXT,
    started_by                        TEXT,
    pause_requested_by                TEXT,
    pause_reason                      TEXT,
    pause_requested_at                TEXT
);

CREATE TABLE IF NOT EXISTS workflow_run_steps (
    id                          TEXT    PRIMARY KEY,
    workflow_run_id             TEXT    NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_name                   TEXT    NOT NULL DEFAULT '',
    role                        TEXT    NOT NULL DEFAULT 'agent'
                                    CHECK (role IN ('actor','reviewer','gate','workflow','script','foreach','agent','loop')),
    can_commit                  INTEGER NOT NULL DEFAULT 0,
    condition_expr              TEXT,
    status                      TEXT    NOT NULL DEFAULT 'pending'
                                    CHECK (status IN ('pending','running','completed','failed','skipped','waiting','timed_out','stopped')),
    child_run_id                TEXT,
    position                    INTEGER NOT NULL DEFAULT 0,
    started_at                  TEXT,
    ended_at                    TEXT,
    result_text                 TEXT,
    condition_met               INTEGER,
    iteration                   INTEGER NOT NULL DEFAULT 0,
    parallel_group_id           TEXT,
    context_out                 TEXT,
    markers_out                 TEXT,
    retry_count                 INTEGER NOT NULL DEFAULT 0,
    gate_type                   TEXT,
    gate_prompt                 TEXT,
    gate_timeout                TEXT,
    gate_approved_by            TEXT,
    gate_approved_at            TEXT,
    gate_feedback               TEXT,
    structured_output           TEXT,
    output_file                 TEXT,
    gate_options                TEXT,
    gate_selections             TEXT,
    subprocess_pid              INTEGER,
    fan_out_total               INTEGER,
    fan_out_completed           INTEGER,
    fan_out_failed              INTEGER,
    fan_out_skipped             INTEGER,
    step_error                  TEXT,
    input_tokens                INTEGER,
    output_tokens               INTEGER,
    cache_read_input_tokens     INTEGER,
    cache_creation_input_tokens INTEGER,
    cost_usd                    REAL,
    num_turns                   INTEGER,
    duration_ms                 INTEGER,
    progress                    TEXT,
    last_output_at              TEXT,
    script_file                 TEXT,
    script_layer                TEXT
);

-- <after rebuild>
-- Conductor's indexes that cover the same columns in the same order as runkon-flow's.
DROP INDEX IF EXISTS idx_workflow_run_steps_status_gate;
DROP INDEX IF EXISTS idx_workflow_runs_parent_wf;

-- runkon-flow's indexes, with its names and definitions, so its migration finds them.
CREATE INDEX IF NOT EXISTS idx_workflow_runs_status
    ON workflow_runs(status);

CREATE INDEX IF NOT EXISTS idx_workflow_runs_parent_workflow_run_id
    ON workflow_runs(parent_workflow_run_id);

CREATE INDEX IF NOT EXISTS idx_steps_status_gate
    ON workflow_run_steps(status, gate_type);
