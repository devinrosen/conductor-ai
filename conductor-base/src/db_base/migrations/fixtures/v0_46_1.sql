-- A database that conductor 0.46.1 (f1d41a7e) made, as `sqlite3 conductor.db .dump` prints it, for
-- `database_of_0_46_1` in `conductor-core/src/test_helpers.rs`. Don't edit it: what it
-- proves is that a newer conductor reads what that release wrote.
--
-- Made with the released binary in a fresh CONDUCTOR_HOME, with CONDUCTOR_DB_PATH unset:
--   1. The database of `v0_42_0.sql` (see its header) loaded with sqlite3, and opened once with
--      `conductor repo list`, which migrated it to schema 116 and runkon-flow schema 10.
--   2. With sqlite3 and foreign keys on, rows that cover the workflow tables: a ticket and a
--      worktree; a waiting run with trigger 'hook' and its child run (parent_workflow_run_id),
--      each with its agent_runs row and non-null conductor columns (worktree_id, ticket_id,
--      model, costs, tokens); a foreach step with a fan-out item, an actor step with a
--      subprocess_pid and a cost, a waiting gate step; a workflow_step_usage row and a
--      workflow_run_waits row.
-- Local paths are replaced with `/nonexistent/...`. The dump has no `unistr(...)` literals.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE _conductor_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
INSERT INTO _conductor_meta VALUES('queue_copied_to_runkon','2026-12-23T21:02:01.516322+00:00');
INSERT INTO _conductor_meta VALUES('queue_actions_since','2026-12-26T12:16:34.926Z');
INSERT INTO _conductor_meta VALUES('schema_version','116');
CREATE TABLE repos (
    id          TEXT PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    local_path  TEXT NOT NULL,
    remote_url  TEXT NOT NULL,
    workspace_dir  TEXT NOT NULL,
    created_at  TEXT NOT NULL
, allow_agent_issue_creation INTEGER NOT NULL DEFAULT 0, runtime_overrides TEXT);
INSERT INTO repos VALUES('01MAJBC97WK7MXY3DV0E8FTYFZ','alpha','/nonexistent/alpha','https://github.com/example/alpha.git','/nonexistent/ws','2026-12-23T21:02:10.172963+00:00',0,NULL);
CREATE TABLE worktrees (
    id          TEXT PRIMARY KEY,
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    slug        TEXT NOT NULL,
    branch      TEXT NOT NULL,
    path        TEXT NOT NULL,
    ticket_id   TEXT REFERENCES tickets(id) ON DELETE SET NULL,
    status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'merged', 'abandoned')),
    created_at  TEXT NOT NULL, completed_at TEXT, model TEXT, base_branch TEXT,
    UNIQUE(repo_id, slug)
);
INSERT INTO worktrees VALUES('01MAPFIXTUREWORKTREE000001','01MAJBC97WK7MXY3DV0E8FTYFZ','feat-7-fixture','feat/7-fixture','/nonexistent/ws/alpha/feat-7-fixture','01MAPFIXTURETICKET00000001','active','2026-12-26T10:00:01Z',NULL,NULL,NULL);
CREATE TABLE agent_run_events (
    id         TEXT PRIMARY KEY,
    run_id     TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    summary    TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT,
    metadata   TEXT
);
CREATE TABLE agent_created_issues (
    id           TEXT PRIMARY KEY,
    agent_run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    repo_id      TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    source_type  TEXT NOT NULL DEFAULT 'github',
    source_id    TEXT NOT NULL,
    title        TEXT NOT NULL,
    url          TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL
);
CREATE TABLE agent_run_steps (
    id            TEXT PRIMARY KEY,
    run_id        TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    position      INTEGER NOT NULL,
    description   TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'in_progress', 'completed', 'failed')),
    started_at    TEXT,
    completed_at  TEXT
);
CREATE TABLE feedback_requests (
    id          TEXT PRIMARY KEY,
    run_id      TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    prompt      TEXT NOT NULL,
    response    TEXT,
    status      TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'responded', 'dismissed')),
    created_at  TEXT NOT NULL,
    responded_at TEXT
, feedback_type TEXT NOT NULL DEFAULT 'text', options_json TEXT, timeout_secs INTEGER, dedup_key TEXT);
CREATE TABLE ticket_labels (
    ticket_id TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    label     TEXT NOT NULL,
    color     TEXT,
    PRIMARY KEY (ticket_id, label)
);
CREATE TABLE IF NOT EXISTS "tickets" (
    id          TEXT PRIMARY KEY,
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    source_type TEXT NOT NULL,
    source_id   TEXT NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL DEFAULT '',
    state       TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'in_progress', 'closed')),
    labels      TEXT NOT NULL DEFAULT '[]',
    assignee    TEXT,
    priority    TEXT,
    url         TEXT NOT NULL DEFAULT '',
    synced_at   TEXT NOT NULL,
    raw_json    TEXT NOT NULL DEFAULT '{}', workflow TEXT, agent_map TEXT,
    UNIQUE(repo_id, source_type, source_id)
);
INSERT INTO tickets VALUES('01MAPFIXTURETICKET00000001','01MAJBC97WK7MXY3DV0E8FTYFZ','github','7','Fixture ticket','','open','[]',NULL,NULL,'','2026-12-26T10:00:00Z','{}',NULL,NULL);
CREATE TABLE IF NOT EXISTS "repo_issue_sources" (
    id          TEXT PRIMARY KEY,
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    source_type TEXT NOT NULL,
    config_json TEXT NOT NULL
);
CREATE TABLE notification_log (
  entity_id   TEXT NOT NULL,
  event_type  TEXT NOT NULL,
  fired_at    TEXT NOT NULL,
  PRIMARY KEY (entity_id, event_type)
);
CREATE TABLE push_subscriptions (
    id TEXT NOT NULL PRIMARY KEY,
    endpoint TEXT NOT NULL UNIQUE,
    p256dh TEXT NOT NULL,
    auth TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE conversations (
  id             TEXT PRIMARY KEY,
  scope          TEXT NOT NULL CHECK (scope IN ('repo', 'worktree')),
  scope_id       TEXT NOT NULL,
  title          TEXT,
  created_at     TEXT NOT NULL,
  last_active_at TEXT NOT NULL
);
CREATE TABLE ticket_dependencies (
    from_ticket_id TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    to_ticket_id   TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    dep_type       TEXT NOT NULL DEFAULT 'blocks' CHECK (dep_type IN ('blocks', 'parent_of')), origin TEXT NOT NULL DEFAULT 'declared'
    CHECK (origin IN ('declared', 'github_relation', 'github_body')),
    PRIMARY KEY (from_ticket_id, to_ticket_id, dep_type)
);
CREATE TABLE IF NOT EXISTS "workflow_run_step_fan_out_items" (
    id            TEXT PRIMARY KEY,
    step_run_id   TEXT NOT NULL REFERENCES workflow_run_steps(id) ON DELETE CASCADE,
    item_type     TEXT NOT NULL CHECK (item_type IN ('ticket', 'repo', 'workflow_run', 'worktree')),
    item_id       TEXT NOT NULL,
    item_ref      TEXT NOT NULL,
    child_run_id  TEXT,
    status        TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'running', 'completed', 'failed', 'skipped')),
    dispatched_at TEXT,
    completed_at  TEXT, context TEXT,
    UNIQUE (step_run_id, item_type, item_id)
);
INSERT INTO workflow_run_step_fan_out_items VALUES('01MAPFIXTUREFANOUTITEM0001','01MAPFIXTURESTEPFOREACH001','ticket','01MAPFIXTURETICKET00000001','#7','01MAPFIXTURECHILDRUN000001','completed','2026-12-26T10:02:00Z','2026-12-26T10:02:30Z','{"n":1}');
CREATE TABLE IF NOT EXISTS "agent_runs" (
    id                          TEXT PRIMARY KEY,
    worktree_id                 TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
    session_id                  TEXT,
    prompt                      TEXT NOT NULL,
    status                      TEXT NOT NULL DEFAULT 'running'
                                CHECK (status IN ('running','completed','failed','cancelled','waiting_for_feedback','idle')),
    result_text                 TEXT,
    cost_usd                    REAL,
    num_turns                   INTEGER,
    duration_ms                 INTEGER,
    started_at                  TEXT NOT NULL,
    ended_at                    TEXT,
    log_file                    TEXT,
    model                       TEXT,
    plan                        TEXT,
    parent_run_id               TEXT REFERENCES "agent_runs"(id) ON DELETE SET NULL,
    input_tokens                INTEGER,
    output_tokens               INTEGER,
    cache_read_input_tokens     INTEGER,
    cache_creation_input_tokens INTEGER,
    bot_name                    TEXT,
    repo_id                     TEXT REFERENCES repos(id),
    conversation_id             TEXT REFERENCES conversations(id),
    subprocess_pid              INTEGER,
    runtime                     TEXT NOT NULL DEFAULT 'claude',
    idle_since                  TEXT,
    subprocess_started_at       TEXT,
    tmux_pane                   TEXT,
    transcript_path             TEXT,
    transcript_offset           INTEGER
, usage_estimated INTEGER);
INSERT INTO agent_runs VALUES('01MAJBC9NTJ8E8J3TVPMCKAAF9',NULL,NULL,'Workflow: fixture-ok — ','completed','Workflow ''fixture-ok'' completed',NULL,NULL,51,'2026-12-23T21:02:10.618680+00:00','2026-12-23T21:02:10.676010+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAJBCBQ1YHT7J1WYDQ07AMKD',NULL,NULL,'Workflow: fixture-fail — ','failed','Workflow ''fixture-fail'' failed',NULL,NULL,NULL,'2026-12-23T21:02:12.705157+00:00','2026-12-23T21:02:12.804316+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAGFIXTUREHEADLESS000001',NULL,'session-1','Fix the bug','completed','Done',0.419999999999999984,3,60000,'2026-12-23T03:00:00.000000+00:00','2026-12-23T03:01:00.000000+00:00',NULL,'claude-opus-5-6',NULL,NULL,1200,340,NULL,NULL,NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAGFIXTUREINTERACTIVE001',NULL,'session-1','Fix the bug','idle',NULL,NULL,NULL,NULL,'2026-12-23T03:02:00.000000+00:00',NULL,NULL,NULL,NULL,'01MAGFIXTUREHEADLESS000001',NULL,NULL,NULL,NULL,NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,NULL,'interactive','2026-12-23T03:05:00.000000+00:00',NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAPFIXTUREPARENTAGENT001','01MAPFIXTUREWORKTREE000001',NULL,'workflow parent','running',NULL,NULL,NULL,NULL,'2026-12-26T10:01:00Z',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAPFIXTURECHILDAGENT0001','01MAPFIXTUREWORKTREE000001',NULL,'workflow child','running',NULL,NULL,NULL,NULL,'2026-12-26T10:02:00Z',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
CREATE TABLE usage_readings (
    id                     TEXT PRIMARY KEY,
    observed_at            TEXT NOT NULL,
    agent_run_id           TEXT REFERENCES agent_runs(id) ON DELETE SET NULL,
    five_hour_utilization  REAL,
    five_hour_resets_at    TEXT,
    seven_day_utilization  REAL,
    seven_day_resets_at    TEXT,
    status                 TEXT,
    raw                    TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS "workflow_runs" (
    id                                TEXT PRIMARY KEY,
    workflow_name                     TEXT NOT NULL,
    worktree_id                       TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
    parent_run_id                     TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    status                            TEXT NOT NULL DEFAULT 'pending'
                                      CHECK (status IN ('pending','running','waiting','completed','failed','cancelled','needs_resume','cancelling','stopped')),
    dry_run                           INTEGER NOT NULL DEFAULT 0,
    trigger                           TEXT NOT NULL DEFAULT 'manual'
                                      CHECK (trigger IN ('manual','pr','scheduled','hook')),
    started_at                        TEXT NOT NULL,
    ended_at                          TEXT,
    result_summary                    TEXT,
    definition_snapshot               TEXT,
    inputs                            TEXT,
    ticket_id                         TEXT REFERENCES tickets(id),
    repo_id                           TEXT REFERENCES repos(id),
    parent_workflow_run_id            TEXT REFERENCES "workflow_runs"(id),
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
    dismissed                         INTEGER NOT NULL DEFAULT 0
, workflow_title TEXT, owner_token TEXT, lease_until TEXT, generation  INTEGER NOT NULL DEFAULT 0, usage_admission TEXT, resume_after TEXT, resume_waiter_pid INTEGER, usage_limit_resumes INTEGER NOT NULL DEFAULT 0, pipeline_base_version TEXT, pipeline_base_sha256 TEXT, pipeline_overrides TEXT, tree_cost_usd REAL, active_duration_ms INTEGER, cost_percentile REAL, duration_percentile REAL, figures_ended_at TEXT, place_pool TEXT, started_by TEXT, pause_requested_by TEXT, pause_reason TEXT, pause_requested_at TEXT);
INSERT INTO workflow_runs VALUES('01MAJBC9NVGJX2HSC58NF8RM53','fixture-ok',NULL,'01MAJBC9NTJ8E8J3TVPMCKAAF9','completed',0,'manual','2026-12-23T21:02:10.619036+00:00','2026-12-23T21:02:10.674801+00:00',replace('Workflow ''fixture-ok'': 1/1 steps completed\n  [ok] check\nStatus: SUCCESS','\n',char(10)),'{"name":"fixture-ok","title":null,"description":"","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"check","run":".conductor/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-ok.wf"}','{"repo_path":"/nonexistent/alpha","repo_name":"alpha","repo_id":"01MAJBC97WK7MXY3DV0E8FTYFZ"}',NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,55,NULL,NULL,NULL,0,NULL,'01MAJBC9NWQKM3Z76C1AEC1ESP','2026-12-23 21:02:40',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-ok","repo_id":"01MAJBC97WK7MXY3DV0E8FTYFZ","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-23T21:02:10.611377+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,55,NULL,NULL,'2026-12-23T21:02:10.674801+00:00',NULL,'outside',NULL,NULL,NULL);
INSERT INTO workflow_runs VALUES('01MAJBCBQ1YHT7J1WYDQ07AMKE','fixture-fail',NULL,'01MAJBCBQ1YHT7J1WYDQ07AMKD','failed',0,'manual','2026-12-23T21:02:12.705557+00:00','2026-12-23T21:02:12.803557+00:00',replace('Workflow ''fixture-fail'': 0/1 steps completed, 1 failed\n  [FAIL] check\nStatus: FAILED\nError: workflow error: Step ''check'' failed after 1 attempts','\n',char(10)),'{"name":"fixture-fail","title":null,"description":"","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"check","run":".conductor/fail.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-fail.wf"}','{"repo_path":"/nonexistent/alpha","repo_name":"alpha","repo_id":"01MAJBC97WK7MXY3DV0E8FTYFZ"}',NULL,'01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,98,NULL,'workflow error: Step ''check'' failed after 1 attempts',NULL,0,NULL,'01MAJBCBQ2E9ARB6TNBJ4YG25S','2026-12-23 21:02:42',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-fail","repo_id":"01MAJBC97WK7MXY3DV0E8FTYFZ","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-23T21:02:12.696980+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,98,NULL,NULL,'2026-12-23T21:02:12.803557+00:00',NULL,'outside',NULL,NULL,NULL);
INSERT INTO workflow_runs VALUES('01MAPFIXTUREPARENTRUN00001','fixture-gate','01MAPFIXTUREWORKTREE000001','01MAPFIXTUREPARENTAGENT001','waiting',0,'hook','2026-12-26T10:01:00Z',NULL,NULL,NULL,'{"ticket":"7"}','01MAPFIXTURETICKET00000001','01MAJBC97WK7MXY3DV0E8FTYFZ',NULL,'alpha/feat-7-fixture',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,0.419999999999999984,NULL,'claude-sonnet-5-6',NULL,'2026-12-26T10:03:00Z',0,'Fixture gate',NULL,NULL,0,NULL,NULL,NULL,0,'0.46.1',NULL,NULL,0.839999999999999968,NULL,NULL,NULL,NULL,NULL,'cli',NULL,NULL,NULL);
INSERT INTO workflow_runs VALUES('01MAPFIXTURECHILDRUN000001','fixture-child','01MAPFIXTUREWORKTREE000001','01MAPFIXTURECHILDAGENT0001','completed',0,'manual','2026-12-26T10:02:00Z','2026-12-26T10:02:30Z',NULL,NULL,NULL,'01MAPFIXTURETICKET00000001','01MAJBC97WK7MXY3DV0E8FTYFZ','01MAPFIXTUREPARENTRUN00001',NULL,NULL,0,NULL,1200,340,NULL,NULL,NULL,0.419999999999999984,NULL,'claude-haiku-5-5',NULL,NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
CREATE TABLE IF NOT EXISTS "workflow_run_steps" (
    id                TEXT PRIMARY KEY,
    workflow_run_id   TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_name         TEXT NOT NULL,
    role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script','foreach','loop')),
    can_commit        INTEGER NOT NULL DEFAULT 0,
    condition_expr    TEXT,
    status            TEXT NOT NULL DEFAULT 'pending'
                      CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out','stopped')),
    child_run_id      TEXT,
    position          INTEGER NOT NULL,
    started_at        TEXT,
    ended_at          TEXT,
    result_text       TEXT,
    condition_met     INTEGER,
    iteration         INTEGER NOT NULL DEFAULT 0,
    parallel_group_id TEXT,
    context_out       TEXT,
    markers_out       TEXT,
    retry_count       INTEGER NOT NULL DEFAULT 0,
    gate_type         TEXT,
    gate_prompt       TEXT,
    gate_timeout      TEXT,
    gate_approved_by  TEXT,
    gate_approved_at  TEXT,
    gate_feedback     TEXT,
    structured_output TEXT,
    output_file       TEXT,
    gate_options      TEXT,
    gate_selections   TEXT,
    subprocess_pid    INTEGER,
    fan_out_total     INTEGER,
    fan_out_completed INTEGER NOT NULL DEFAULT 0,
    fan_out_failed    INTEGER NOT NULL DEFAULT 0,
    fan_out_skipped   INTEGER NOT NULL DEFAULT 0
, step_error TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER, cost_usd REAL, num_turns INTEGER, duration_ms INTEGER, progress TEXT, last_output_at TEXT, script_file TEXT, script_layer TEXT);
INSERT INTO workflow_run_steps VALUES('01MAJBC9NW0QAKMHCNDSNPFKRJ','01MAJBC9NVGJX2HSC58NF8RM53','check','script',0,NULL,'completed',NULL,0,'2026-12-23T21:02:10.620540+00:00','2026-12-23T21:02:10.674524+00:00','Script ''check'' completed',NULL,0,NULL,replace('ok\n','\n',char(10)),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAJBC9NVGJX2HSC58NF8RM53/scripts/check-0-01MAJBC9NW0QAKMHCNDSNPFKRJ.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-23T21:02:10.673561+00:00','/nonexistent/alpha/.conductor/ok.sh','worktree');
INSERT INTO workflow_run_steps VALUES('01MAJBCBQ2DYYA8331P46QSHD7','01MAJBCBQ1YHT7J1WYDQ07AMKE','check','script',0,NULL,'failed',NULL,0,'2026-12-23T21:02:12.706930+00:00','2026-12-23T21:02:12.803225+00:00','Script ''check'' exited with code 1',NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,'Script ''check'' exited with code 1',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/alpha/.conductor/fail.sh','worktree');
INSERT INTO workflow_run_steps VALUES('01MAPFIXTURESTEPFOREACH001','01MAPFIXTUREPARENTRUN00001','each-ticket','foreach',0,NULL,'completed',NULL,0,'2026-12-26T10:01:05Z','2026-12-26T10:02:31Z',NULL,NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,1,1,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAPFIXTURESTEPACTOR00001','01MAPFIXTURECHILDRUN000001','implement','actor',0,NULL,'completed','01MAPFIXTURECHILDAGENT0001',0,'2026-12-26T10:02:01Z','2026-12-26T10:02:29Z',NULL,NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,4242,NULL,0,0,0,NULL,1200,340,NULL,NULL,0.419999999999999984,3,28000,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAPFIXTURESTEPGATE000001','01MAPFIXTUREPARENTRUN00001','approve','gate',0,NULL,'waiting',NULL,1,'2026-12-26T10:02:32Z',NULL,NULL,NULL,0,NULL,NULL,NULL,0,'human_approval','Merge it?','24h',NULL,NULL,NULL,NULL,NULL,'["yes","no"]',NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
CREATE TABLE step_delay_reports (
    step_id                TEXT PRIMARY KEY REFERENCES workflow_run_steps(id) ON DELETE CASCADE,
    slow_reported_at       TEXT,
    stalled_reported_at    TEXT,
    stalled_last_change_at TEXT
);
CREATE TABLE queue_pool_assignments (
    id         TEXT PRIMARY KEY,
    workflow   TEXT NOT NULL,
    repo_id    TEXT REFERENCES repos(id) ON DELETE CASCADE,
    runs       TEXT NOT NULL CHECK (runs IN ('queue','outside')),
    pool       TEXT,
    until      TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE queue_pool_sizes (
    pool     TEXT PRIMARY KEY,
    capacity INTEGER NOT NULL
);
CREATE TABLE runkon_wake (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    count INTEGER NOT NULL
);
INSERT INTO runkon_wake VALUES(1,2);
CREATE TABLE workflow_step_usage (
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
INSERT INTO workflow_step_usage VALUES('01MAPFIXTUREUSAGE000000001','01MAPFIXTURECHILDRUN000001','01MAPFIXTURESTEPACTOR00001',1,'claude-haiku-5-5',1200,340,100,50,0.419999999999999984,'2026-12-26T10:02:29Z');
CREATE TABLE runkon_flow_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL DEFAULT (datetime('now'))
);
INSERT INTO runkon_flow_schema_versions VALUES(8,'add workflow_step_usage, each agent step attempt''s tokens and cost (#415)','2026-12-23 21:02:01');
INSERT INTO runkon_flow_schema_versions VALUES(9,'add workflow_run_waits, pool waits and the gap before a resume (#393)','2026-12-23 21:02:01');
INSERT INTO runkon_flow_schema_versions VALUES(10,'add workflow_runs.pause_requested_by, pause_reason and pause_requested_at (#447)','2026-12-26 12:16:34');
CREATE TABLE workflow_run_waits (
    id         TEXT PRIMARY KEY,
    run_id     TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_id    TEXT,
    kind       TEXT NOT NULL,
    detail     TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT
);
INSERT INTO workflow_run_waits VALUES('01MAPFIXTUREWAIT0000000001','01MAPFIXTURECHILDRUN000001','01MAPFIXTURESTEPACTOR00001','pool','agents','2026-12-26T10:02:00Z','2026-12-26T10:02:01Z');
CREATE TABLE conductor_usage_waits (
    id         TEXT PRIMARY KEY,
    run_id     TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    started_at TEXT NOT NULL,
    ended_at   TEXT
);
CREATE TABLE runkon_queue_items (
    id               TEXT    NOT NULL PRIMARY KEY,
    position         INTEGER NOT NULL,
    payload          TEXT    NOT NULL,
    phases           TEXT    NOT NULL,
    phase_state      TEXT    NOT NULL CHECK (phase_state IN ('pending', 'in_phase', 'done')),
    phase_name       TEXT,
    phase            TEXT    NOT NULL,
    depends_on       TEXT    NOT NULL,
    max_attempts     INTEGER NOT NULL CHECK (max_attempts >= 1),
    claim_generation INTEGER NOT NULL,
    revision         INTEGER NOT NULL,
    created_at       TEXT    NOT NULL,
    updated_at       TEXT    NOT NULL,
    unique_key       TEXT,
    CHECK ((phase_state = 'in_phase') = (phase_name IS NOT NULL))
);
CREATE TABLE runkon_queue_parks (
    item_id     TEXT NOT NULL PRIMARY KEY
                REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    reason_kind TEXT NOT NULL,
    reason      TEXT NOT NULL,
    options     TEXT NOT NULL,
    since       TEXT NOT NULL,
    being_fixed TEXT
);
CREATE TABLE runkon_queue_after (
    item_id       TEXT NOT NULL PRIMARY KEY
                  REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    after_item_id TEXT NOT NULL,
    then_option   TEXT,
    since         TEXT NOT NULL
, phase TEXT);
CREATE TABLE runkon_queue_claims (
    item_id       TEXT    NOT NULL PRIMARY KEY
                  REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    claimant_kind TEXT    NOT NULL CHECK (claimant_kind IN ('person', 'agent')),
    claimant_id   TEXT    NOT NULL,
    token         TEXT    NOT NULL UNIQUE,
    generation    INTEGER NOT NULL,
    lease_until   TEXT    NOT NULL,
    since         TEXT    NOT NULL,
    run_id        TEXT
);
CREATE TABLE runkon_queue_attempts (
    item_id       TEXT    NOT NULL
                  REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    ordinal       INTEGER NOT NULL,
    claimant_kind TEXT    NOT NULL CHECK (claimant_kind IN ('person', 'agent')),
    claimant_id   TEXT    NOT NULL,
    run_id        TEXT,
    started       TEXT    NOT NULL,
    ended         TEXT    NOT NULL,
    end_kind      TEXT    NOT NULL CHECK (end_kind IN ('failed', 'expired')),
    why           TEXT,
    PRIMARY KEY (item_id, ordinal),
    CHECK ((end_kind = 'failed') = (why IS NOT NULL))
);
CREATE TABLE runkon_queue_base_conflicts (
    item_id TEXT NOT NULL PRIMARY KEY
            REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    files   TEXT NOT NULL,
    since   TEXT NOT NULL
);
CREATE TABLE runkon_queue_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL
);
INSERT INTO runkon_queue_schema_versions VALUES(1,'queue tables','2026-12-23T21:02:01.598223Z');
INSERT INTO runkon_queue_schema_versions VALUES(2,'runner tables','2026-12-23T21:02:01.598236Z');
INSERT INTO runkon_queue_schema_versions VALUES(3,'runner pause','2026-12-23T21:02:01.598238Z');
INSERT INTO runkon_queue_schema_versions VALUES(4,'remembered results','2026-12-23T21:02:01.598239Z');
INSERT INTO runkon_queue_schema_versions VALUES(5,'gate deaths','2026-12-23T21:02:01.598241Z');
INSERT INTO runkon_queue_schema_versions VALUES(6,'started runs under a pause, stop delivery, dropped holds','2026-12-23T21:02:01.598242Z');
INSERT INTO runkon_queue_schema_versions VALUES(7,'unique keys','2026-12-23T21:02:01.598243Z');
INSERT INTO runkon_queue_schema_versions VALUES(8,'start holds','2026-12-23T21:02:01.598244Z');
INSERT INTO runkon_queue_schema_versions VALUES(9,'the wake counter','2026-12-23T21:02:01.598245Z');
INSERT INTO runkon_queue_schema_versions VALUES(10,'base conflicts','2026-12-23T21:02:01.598246Z');
INSERT INTO runkon_queue_schema_versions VALUES(11,'hold log','2026-12-23T21:02:01.598247Z');
INSERT INTO runkon_queue_schema_versions VALUES(12,'after hold phase','2026-12-26T12:16:34.930492Z');
INSERT INTO runkon_queue_schema_versions VALUES(13,'send-backs','2026-12-26T12:16:34.930495Z');
CREATE TABLE runkon_queue_runner (
    id             TEXT    NOT NULL PRIMARY KEY CHECK (id = 'runner'),
    runner_id      TEXT    NOT NULL,
    label          TEXT    NOT NULL,
    token          TEXT    NOT NULL,
    generation     INTEGER NOT NULL,
    started_at     TEXT    NOT NULL,
    heartbeat_at   TEXT    NOT NULL,
    lease_until    TEXT    NOT NULL,
    stopped_at     TEXT,
    stop_requested INTEGER NOT NULL CHECK (stop_requested IN (0, 1)),
    holds          TEXT    NOT NULL,
    stop_delivered INTEGER NOT NULL DEFAULT 0 CHECK (stop_delivered IN (0, 1)),
    drop_holds_requested INTEGER NOT NULL DEFAULT 0 CHECK (drop_holds_requested IN (0, 1)),
    start_holds    TEXT    NOT NULL DEFAULT '[]'
);
CREATE TABLE runkon_queue_run_resumes (
    run_id          TEXT    NOT NULL PRIMARY KEY,
    resumes         INTEGER NOT NULL CHECK (resumes >= 0),
    last_resumed_at TEXT    NOT NULL
);
CREATE TABLE runkon_queue_runner_pause (
    id     TEXT NOT NULL PRIMARY KEY CHECK (id = 'pause'),
    reason TEXT NOT NULL,
    since  TEXT NOT NULL,
    until  TEXT,
    allow  TEXT NOT NULL CHECK (allow IN ('nothing', 'finish_phases')),
    allow_started_runs INTEGER NOT NULL DEFAULT 0 CHECK (allow_started_runs IN (0, 1))
);
CREATE TABLE runkon_queue_results (
    subject      TEXT NOT NULL,
    phase        TEXT NOT NULL,
    fingerprint  TEXT NOT NULL,
    outcome_kind TEXT NOT NULL,
    outcome      TEXT NOT NULL,
    run_id       TEXT,
    recorded_at  TEXT NOT NULL,
    PRIMARY KEY (subject, phase)
);
CREATE TABLE runkon_queue_gate_deaths (
    run_id      TEXT NOT NULL PRIMARY KEY,
    state       TEXT NOT NULL CHECK (state IN ('waiting', 'resumed')),
    recorded_at TEXT NOT NULL
);
CREATE TABLE runkon_queue_hold_log (
    id       TEXT NOT NULL PRIMARY KEY,
    pool     TEXT NOT NULL,
    reason   TEXT NOT NULL,
    since    TEXT NOT NULL,
    ended_at TEXT
);
CREATE TABLE runkon_pool_places (
    pool        TEXT    NOT NULL,
    holder_kind TEXT    NOT NULL CHECK (holder_kind IN ('run', 'queue_item', 'process')),
    holder_id   TEXT    NOT NULL,
    holder_part TEXT    NOT NULL,
    token       TEXT    NOT NULL,
    generation  INTEGER NOT NULL,
    lease_until TEXT    NOT NULL,
    granted_at  TEXT    NOT NULL,
    PRIMARY KEY (pool, holder_kind, holder_id)
);
CREATE TABLE runkon_pool_waiters (
    pool          TEXT    NOT NULL,
    holder_kind   TEXT    NOT NULL CHECK (holder_kind IN ('run', 'queue_item', 'process')),
    holder_id     TEXT    NOT NULL,
    holder_part   TEXT    NOT NULL,
    priority      INTEGER NOT NULL,
    waiting_since TEXT    NOT NULL,
    lease_until   TEXT,
    PRIMARY KEY (pool, holder_kind, holder_id)
);
CREATE TABLE runkon_pool_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL
);
INSERT INTO runkon_pool_schema_versions VALUES(1,'pool tables','2026-12-23T21:02:01.598776Z');
INSERT INTO runkon_pool_schema_versions VALUES(2,'pool capacities','2026-12-23T21:02:01.598785Z');
INSERT INTO runkon_pool_schema_versions VALUES(3,'capacity time limits','2026-12-23T21:02:01.598787Z');
INSERT INTO runkon_pool_schema_versions VALUES(4,'the wake counter','2026-12-23T21:02:01.598788Z');
INSERT INTO runkon_pool_schema_versions VALUES(5,'unlimited and external pools','2026-12-23T21:02:01.598790Z');
INSERT INTO runkon_pool_schema_versions VALUES(6,'process holders and waiter leases','2026-12-23T21:02:01.598791Z');
CREATE TABLE runkon_pool_specs (
    key               TEXT    NOT NULL PRIMARY KEY,
    default_capacity  INTEGER CHECK (default_capacity BETWEEN 0 AND 4294967295),
    override_capacity INTEGER CHECK (override_capacity BETWEEN 0 AND 4294967295),
    override_until    TEXT,
    unlimited         INTEGER NOT NULL DEFAULT 0 CHECK (unlimited IN (0, 1)),
    external          INTEGER NOT NULL DEFAULT 0 CHECK (external IN (0, 1)),
    CHECK (default_capacity IS NOT NULL OR override_capacity IS NOT NULL)
);
CREATE TABLE ticket_unresolved_blockers (
    -- The blocked ticket.
    ticket_id      TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    -- `owner/name#N` in lowercase, `part k`, or `unreadable link`.
    reference      TEXT NOT NULL,
    origin         TEXT NOT NULL CHECK (origin IN ('github_relation', 'github_body')),
    -- Why it wasn't resolved.
    cause          TEXT NOT NULL CHECK (cause IN ('repo_not_registered', 'not_synced',
                       'no_part_header', 'no_matching_part', 'unreadable')),
    -- The blocker's state on GitHub at the last sync of the blocked ticket.
    state          TEXT NOT NULL CHECK (state IN ('open', 'completed', 'not_planned',
                       'not_an_issue', 'unknown')),
    -- Why the state is `unknown`.
    state_error    TEXT,
    title          TEXT,
    synced_at      TEXT NOT NULL,
    -- When a person started the ticket without this blocker (`queue approve`).
    passed_over_at TEXT,
    PRIMARY KEY (ticket_id, reference)
);
CREATE TABLE milestone_syncs (
    repo_id      TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    -- `owner/name` as GitHub gave it at the last sync, which follows a rename.
    github_repo  TEXT,
    -- The start of the last sync that worked: the stored milestones are at least that new.
    synced_at    TEXT,
    -- The start of the last sync, also one that failed.
    attempted_at TEXT,
    -- When a sync was last asked for: the queue does after a merge.
    requested_at TEXT,
    -- Why the last sync failed.
    error        TEXT
);
CREATE TABLE milestones (
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number      INTEGER NOT NULL,
    title       TEXT NOT NULL,
    description TEXT,
    url         TEXT NOT NULL,
    PRIMARY KEY (repo_id, number)
);
CREATE TABLE milestone_tickets (
    repo_id          TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number           INTEGER NOT NULL,
    milestone_number INTEGER NOT NULL,
    title            TEXT NOT NULL,
    body             TEXT NOT NULL,
    url              TEXT NOT NULL,
    state            TEXT NOT NULL CHECK (state IN ('open', 'done', 'not_planned')),
    -- JSON: `[{"name", "color"}]`.
    labels           TEXT NOT NULL,
    -- It has the `umbrella` label, or a synced ticket names it as its umbrella. The tickets here
    -- that do are in `part_of`.
    umbrella         INTEGER NOT NULL,
    -- The umbrella in its own `Part k/M of #U` header, as `owner/name#U` in lowercase.
    part_of          TEXT,
    PRIMARY KEY (repo_id, number)
);
CREATE TABLE milestone_ticket_blockers (
    repo_id       TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    -- The blocked ticket.
    ticket_number INTEGER NOT NULL,
    -- `owner/name#N` in lowercase, `part k`, or `unreadable link`.
    reference     TEXT NOT NULL,
    -- Its place in the ticket's list.
    position      INTEGER NOT NULL,
    -- `owner/name` and number of the blocker. NULL when nothing says which issue it is.
    github_repo   TEXT,
    number        INTEGER,
    title         TEXT,
    state         TEXT NOT NULL CHECK (state IN ('open', 'done', 'not_planned', 'unknown')),
    -- The title of its milestone.
    milestone     TEXT,
    -- Why the state is `unknown`.
    error         TEXT,
    PRIMARY KEY (repo_id, ticket_number, reference)
);
CREATE TABLE conductor_queue_pause (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    except_tickets    TEXT NOT NULL DEFAULT '[]',
    paused_runs       TEXT NOT NULL DEFAULT '[]',
    reason            TEXT,
    since             TEXT,
    until             TEXT,
    let_merges_finish INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE queue_actions (
    -- ULID.
    id        TEXT PRIMARY KEY,
    -- RFC 3339.
    at        TEXT NOT NULL,
    actor     TEXT NOT NULL CHECK (actor IN ('person', 'agent')),
    -- gate_approve, gate_reject, approve, retry, fixing, fixing_clear or recheck.
    kind      TEXT NOT NULL,
    -- The repo of the item, or of the gate's run.
    repo_id   TEXT,
    -- The queue item, when there is one. Not a foreign key: the item may be removed later.
    item_id   TEXT,
    -- The item's ticket at the time.
    ticket    TEXT,
    -- A gate answer: the run that holds the gate, and its step.
    run_id    TEXT,
    step_id   TEXT,
    step_name TEXT,
    -- What the action was within its kind: the retry's action, the approval's outcome.
    detail    TEXT,
    -- The gate's feedback or the fixing note. NULL when none was given.
    note      TEXT
);
CREATE TABLE runkon_queue_send_backs (
    item_id    TEXT    NOT NULL
               REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    ordinal    INTEGER NOT NULL,
    from_phase TEXT    NOT NULL,
    to_phase   TEXT    NOT NULL,
    run_id     TEXT,
    at         TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    text       TEXT    NOT NULL,
    details    TEXT,
    start      TEXT    NOT NULL CHECK (start IN ('continue', 'fresh')),
    counted    INTEGER NOT NULL CHECK (counted IN (0, 1)),
    PRIMARY KEY (item_id, ordinal)
);
CREATE INDEX idx_agent_run_events_run_id ON agent_run_events(run_id);
CREATE INDEX idx_agent_run_steps_run_id ON agent_run_steps(run_id);
CREATE INDEX idx_feedback_requests_run_id ON feedback_requests(run_id);
CREATE INDEX idx_feedback_requests_status_run_id ON feedback_requests(status, run_id);
CREATE INDEX idx_worktrees_repo_base_branch ON worktrees(repo_id, base_branch);
CREATE INDEX idx_push_subscriptions_endpoint ON push_subscriptions(endpoint);
CREATE INDEX idx_conversations_scope ON conversations(scope, scope_id);
CREATE INDEX idx_ticket_dependencies_to ON ticket_dependencies(to_ticket_id);
CREATE INDEX idx_ticket_dependencies_from ON ticket_dependencies(from_ticket_id);
CREATE INDEX idx_fan_out_items_step ON workflow_run_step_fan_out_items(step_run_id, status);
CREATE INDEX idx_agent_runs_parent ON agent_runs(parent_run_id);
CREATE INDEX idx_agent_runs_worktree ON agent_runs(worktree_id);
CREATE INDEX idx_agent_runs_repo_id ON agent_runs(repo_id);
CREATE INDEX idx_agent_runs_worktree_started ON agent_runs(worktree_id, started_at);
CREATE INDEX idx_agent_runs_conversation_id ON agent_runs(conversation_id);
CREATE UNIQUE INDEX idx_feedback_requests_dedup_key ON feedback_requests(dedup_key) WHERE dedup_key IS NOT NULL;
CREATE INDEX idx_agent_runs_session_runtime ON agent_runs(session_id, runtime, started_at) WHERE session_id IS NOT NULL;
CREATE INDEX idx_usage_readings_observed_at ON usage_readings(observed_at);
CREATE INDEX idx_usage_readings_agent_run ON usage_readings(agent_run_id, observed_at);
CREATE INDEX idx_workflow_runs_worktree   ON workflow_runs(worktree_id);
CREATE INDEX idx_workflow_runs_parent     ON workflow_runs(parent_run_id);
CREATE INDEX idx_workflow_runs_ticket     ON workflow_runs(ticket_id);
CREATE INDEX idx_workflow_runs_repo       ON workflow_runs(repo_id);
CREATE INDEX idx_workflow_runs_parent_wf  ON workflow_runs(parent_workflow_run_id);
CREATE INDEX idx_workflow_run_steps_run
  ON workflow_run_steps(workflow_run_id);
CREATE INDEX idx_workflow_run_steps_status_gate
  ON workflow_run_steps(status, gate_type);
CREATE INDEX idx_workflow_run_steps_child_run_id
    ON workflow_run_steps(child_run_id);
CREATE INDEX idx_workflow_runs_figures ON workflow_runs(
    workflow_name, started_at, parent_workflow_run_id, status, dry_run, ended_at,
    figures_ended_at, tree_cost_usd, active_duration_ms, id
);
CREATE UNIQUE INDEX idx_queue_pool_assignments_target
    ON queue_pool_assignments(workflow, COALESCE(repo_id, ''), runs);
CREATE INDEX idx_workflow_runs_workflow_name_id
    ON workflow_runs(workflow_name, id);
CREATE INDEX idx_workflow_runs_parent_id
    ON workflow_runs(parent_workflow_run_id, id);
CREATE INDEX idx_workflow_runs_status_id
    ON workflow_runs(status, id);
CREATE INDEX idx_workflow_step_usage_run
    ON workflow_step_usage(run_id);
CREATE INDEX idx_workflow_run_waits_run
    ON workflow_run_waits(run_id);
CREATE INDEX idx_conductor_usage_waits_run
    ON conductor_usage_waits(run_id);
CREATE UNIQUE INDEX idx_conductor_usage_waits_open
    ON conductor_usage_waits(run_id) WHERE ended_at IS NULL;
CREATE INDEX idx_runkon_queue_items_order
    ON runkon_queue_items (position, id);
CREATE UNIQUE INDEX idx_runkon_queue_items_unique_key
    ON runkon_queue_items (unique_key)
    WHERE unique_key IS NOT NULL AND phase_state <> 'done';
CREATE INDEX idx_runkon_queue_after_after_item_id
    ON runkon_queue_after (after_item_id);
CREATE INDEX idx_runkon_queue_claims_lease_until
    ON runkon_queue_claims (lease_until);
CREATE INDEX idx_runkon_queue_hold_log_pool_since
    ON runkon_queue_hold_log (pool, since);
CREATE INDEX idx_runkon_pool_places_lease_until
    ON runkon_pool_places (lease_until);
CREATE INDEX idx_runkon_pool_waiters_grant_order
    ON runkon_pool_waiters (pool, priority, waiting_since);
CREATE INDEX idx_agent_runs_transcript
    ON agent_runs(runtime, status) WHERE transcript_path IS NOT NULL;
CREATE INDEX idx_agent_runs_active ON agent_runs(status, started_at)
    WHERE status IN ('running', 'waiting_for_feedback', 'idle');
CREATE INDEX idx_agent_runs_started ON agent_runs(started_at);
CREATE INDEX idx_agent_runs_cost_ended ON agent_runs(ended_at)
    WHERE cost_usd IS NOT NULL;
CREATE INDEX idx_agent_runs_takeover ON agent_runs(runtime, started_at)
    WHERE runtime = 'interactive' AND parent_run_id IS NOT NULL;
CREATE INDEX idx_workflow_runs_started ON workflow_runs(started_at);
CREATE INDEX idx_queue_actions_at ON queue_actions(at);
CREATE INDEX idx_queue_actions_run_step ON queue_actions(run_id, step_id);
CREATE INDEX idx_workflow_run_steps_gate_approved_at ON workflow_run_steps(gate_approved_at) WHERE gate_approved_at IS NOT NULL;
COMMIT;
