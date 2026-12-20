-- A database that conductor 0.35.0 (ab75ceb5) made, as `sqlite3 conductor.db .dump` prints it, for
-- `a_database_of_0_35_opens_with_its_queue_unchanged` in `runkon/tests.rs`. Don't edit it: what it
-- proves is that a newer conductor reads what that release wrote.
--
-- Made with the released binary in a fresh CONDUCTOR_HOME, with CONDUCTOR_DB_PATH unset and a `gh`
-- that finds no PR:
--   1. `conductor repo register` of an empty git repo as `alpha`, and tickets 1 to 5 inserted with
--      sqlite3.
--   2. `conductor queue add alpha 1 --no-check`, then `conductor queue run` until the runner failed
--      ticket 1 (the repo has no `ticket-to-pr`), then `conductor queue stop`.
--   3. `conductor queue add alpha 2 3 4` and `conductor queue add alpha 5 --first`.
--   4. With sqlite3: the sizes set live (`runkon_pool_specs.override_capacity`), the answers of two
--      ticket checks (`runkon_queue_results`) and the park of ticket 3, which its check held.
--      `conductor queue status --json` of 0.35.0 then showed all of it.
-- Local paths are replaced with `/nonexistent/...`.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE _conductor_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
INSERT INTO _conductor_meta VALUES('schema_version','104');
INSERT INTO _conductor_meta VALUES('queue_copied_to_runkon','2026-12-20T01:56:30.309981+00:00');
INSERT INTO _conductor_meta VALUES('queue_runner_notes','{"hold_until":null,"hold_message":null,"last_error":null}');
CREATE TABLE repos (
    id          TEXT PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    local_path  TEXT NOT NULL,
    remote_url  TEXT NOT NULL,
    workspace_dir  TEXT NOT NULL,
    created_at  TEXT NOT NULL
, allow_agent_issue_creation INTEGER NOT NULL DEFAULT 0, runtime_overrides TEXT);
INSERT INTO repos VALUES('01MA8JMKWKST1JD4XMBPYV0SGZ','alpha','/nonexistent/alpha','https://github.com/test/alpha.git','/nonexistent/workspaces','2026-12-20T01:56:38.931875+00:00',0,NULL);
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
INSERT INTO tickets VALUES('01KTEST00000000000000000T1','01MA8JMKWKST1JD4XMBPYV0SGZ','github','1','ticket 1','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/1','2026-12-19T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T2','01MA8JMKWKST1JD4XMBPYV0SGZ','github','2','ticket 2','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/2','2026-12-19T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T3','01MA8JMKWKST1JD4XMBPYV0SGZ','github','3','ticket 3','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/3','2026-12-19T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T4','01MA8JMKWKST1JD4XMBPYV0SGZ','github','4','ticket 4','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/4','2026-12-19T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T5','01MA8JMKWKST1JD4XMBPYV0SGZ','github','5','ticket 5','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/5','2026-12-19T10:00:00+00:00','{}',NULL,NULL);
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
CREATE TABLE queue_runner (
    id                    INTEGER PRIMARY KEY CHECK (id = 1),
    pid                   INTEGER,
    started_at            TEXT,
    heartbeat_at          TEXT,
    build                 TEXT,
    stop_requested_at     TEXT,
    admission_hold_until  TEXT,
    admission_message     TEXT,
    last_error            TEXT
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
, workflow_title TEXT, owner_token TEXT, lease_until TEXT, generation  INTEGER NOT NULL DEFAULT 0, usage_admission TEXT, resume_after TEXT, resume_waiter_pid INTEGER, usage_limit_resumes INTEGER NOT NULL DEFAULT 0, pipeline_base_version TEXT, pipeline_base_sha256 TEXT, pipeline_overrides TEXT, tree_cost_usd REAL, active_duration_ms INTEGER, cost_percentile REAL, duration_percentile REAL, figures_ended_at TEXT);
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
, step_error TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER, cost_usd REAL, num_turns INTEGER, duration_ms INTEGER);
CREATE TABLE IF NOT EXISTS "queue_items" (
    id              TEXT PRIMARY KEY,
    repo_id         TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    ticket_id       TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    base_branch     TEXT NOT NULL,
    workflow        TEXT NOT NULL DEFAULT 'ticket-to-pr',
    position        INTEGER NOT NULL,
    state           TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
                      ('pending', 'ready', 'running', 'gated', 'approved', 'merging',
                       'merged', 'parked', 'failed', 'cancelled','closed')),
    workflow_run_id TEXT REFERENCES workflow_runs(id) ON DELETE SET NULL,
    worktree_id     TEXT REFERENCES worktrees(id) ON DELETE SET NULL,
    pr_number       INTEGER,
    parked_reason   TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
, merge_run_id TEXT REFERENCES workflow_runs(id) ON DELETE SET NULL, sign_off TEXT CHECK (sign_off IN ('needed', 'given')), parked_from TEXT CHECK (parked_from IN ('run', 'merge', 'dependency')), parked_on TEXT REFERENCES queue_items(id) ON DELETE SET NULL, resume_from_step TEXT, already_fixed TEXT, after_item_id TEXT, after_ticket_id TEXT, after_action TEXT, fixing_note TEXT, fixing_since TEXT, fixing_until TEXT, check_state TEXT, check_run_id TEXT, check_note TEXT, check_fingerprint TEXT, hold_item_id TEXT, hold_ticket_id TEXT, hold_ended TEXT);
CREATE TABLE ticket_checks (
    ticket_id   TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    verdict     TEXT NOT NULL CHECK (verdict IN ('ready','not_ready')),
    questions   TEXT,
    run_id      TEXT,
    checked_at  TEXT NOT NULL
);
CREATE TABLE workflow_run_waits (
    id              TEXT PRIMARY KEY,
    workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('slot','usage_limit')),
    started_at      TEXT NOT NULL,
    ended_at        TEXT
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
INSERT INTO runkon_queue_items VALUES('01MA8JMKYEK4M635DV3684W43Y',1,'{"base_branch":"main","repo_id":"01MA8JMKWKST1JD4XMBPYV0SGZ","ticket_id":"01KTEST00000000000000000T1","unblocked":true,"workflow":"ticket-to-pr"}','["run","merge"]','in_phase','run','{"state":"in_phase","name":"run","step":{"kind":"waiting"},"run_id":null,"resume":null}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T1"}}]',3,1,5,'2026-12-20T01:56:38.990044Z','2026-12-20T01:57:16.295302Z','01KTEST00000000000000000T1');
INSERT INTO runkon_queue_items VALUES('01MA8JNRBP3RYVF96BHWC5NFPR',2,'{"base_branch":"main","repo_id":"01MA8JMKWKST1JD4XMBPYV0SGZ","ticket_id":"01KTEST00000000000000000T2","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T2"}}]',3,0,2,'2026-12-20T01:57:16.279004Z','2026-12-20T01:57:16.295302Z','01KTEST00000000000000000T2');
INSERT INTO runkon_queue_items VALUES('01MA8JNRBPKDAB8EX6SSENQ0YD',3,'{"base_branch":"main","repo_id":"01MA8JMKWKST1JD4XMBPYV0SGZ","ticket_id":"01KTEST00000000000000000T3","workflow":"ticket-to-pr"}','["check","run","merge"]','in_phase','check','{"state":"in_phase","name":"check","step":{"kind":"waiting"},"run_id":null,"resume":null,"memo":{"fingerprint":"f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1"}}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T3"}}]',3,0,3,'2026-12-20T01:57:16.279004Z','2026-12-20T01:58:00.000000Z','01KTEST00000000000000000T3');
INSERT INTO runkon_queue_items VALUES('01MA8JNRBQQTANB4AX2NVAMSXJ',4,'{"base_branch":"main","repo_id":"01MA8JMKWKST1JD4XMBPYV0SGZ","ticket_id":"01KTEST00000000000000000T4","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T4"}}]',3,0,2,'2026-12-20T01:57:16.279004Z','2026-12-20T01:57:16.295302Z','01KTEST00000000000000000T4');
INSERT INTO runkon_queue_items VALUES('01MA8JNRC7CPY0Z1MPTM5MKZ3P',0,'{"base_branch":"main","repo_id":"01MA8JMKWKST1JD4XMBPYV0SGZ","ticket_id":"01KTEST00000000000000000T5","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T5"}}]',3,0,1,'2026-12-20T01:57:16.295302Z','2026-12-20T01:57:16.295302Z','01KTEST00000000000000000T5');
CREATE TABLE runkon_queue_parks (
    item_id     TEXT NOT NULL PRIMARY KEY
                REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    reason_kind TEXT NOT NULL,
    reason      TEXT NOT NULL,
    options     TEXT NOT NULL,
    since       TEXT NOT NULL,
    being_fixed TEXT
);
INSERT INTO runkon_queue_parks VALUES('01MA8JMKYEK4M635DV3684W43Y','failed','{"error":"couldn''t start: admission check for alpha#1: workflow error: Workflow ''ticket-to-pr'' not found in any of the configured workflow directories","phase":"run","reason":"failed","run_id":null}','[{"option":"run_phase_again"},{"option":"start_over"},{"option":"close_as_done"}]','2026-12-20T01:56:39.014792Z',NULL);
INSERT INTO runkon_queue_parks VALUES('01MA8JNRBPKDAB8EX6SSENQ0YD','needs_person','{"kind":"not_ready","message":"Which repos does this cover?\nIs a migration allowed?","phase":"check","reason":"needs_person","run_id":null}','[{"option":"run_phase_again"}]','2026-12-20T01:58:00.000000Z',NULL);
CREATE TABLE runkon_queue_after (
    item_id       TEXT NOT NULL PRIMARY KEY
                  REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    after_item_id TEXT NOT NULL,
    then_option   TEXT,
    since         TEXT NOT NULL
);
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
CREATE TABLE runkon_queue_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL
);
INSERT INTO runkon_queue_schema_versions VALUES(1,'queue tables','2026-12-20T01:56:30.308536Z');
INSERT INTO runkon_queue_schema_versions VALUES(2,'runner tables','2026-12-20T01:56:30.308547Z');
INSERT INTO runkon_queue_schema_versions VALUES(3,'runner pause','2026-12-20T01:56:30.308550Z');
INSERT INTO runkon_queue_schema_versions VALUES(4,'remembered results','2026-12-20T01:56:30.308551Z');
INSERT INTO runkon_queue_schema_versions VALUES(5,'gate deaths','2026-12-20T01:56:30.308552Z');
INSERT INTO runkon_queue_schema_versions VALUES(6,'started runs under a pause, stop delivery, dropped holds','2026-12-20T01:56:30.308553Z');
INSERT INTO runkon_queue_schema_versions VALUES(7,'unique keys','2026-12-20T01:56:30.308554Z');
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
    drop_holds_requested INTEGER NOT NULL DEFAULT 0 CHECK (drop_holds_requested IN (0, 1))
);
INSERT INTO runkon_queue_runner VALUES('runner','01MA8JMKZ656R7MK99HZTKX3M1','64900 0.35.0 ab75ceb5','01MA8JMKZ6DAPP5Y9DKBMN67CC',1,'2026-12-20T01:56:39.014257Z','2026-12-20T01:57:09.039552Z','2026-12-20T01:58:09.039552Z','2026-12-20T01:57:09.039903Z',0,'[]',0,0);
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
INSERT INTO runkon_queue_results VALUES('01KTEST00000000000000000T3','check','f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1','park','{"kind":"not_ready","outcome":"park","reason":"Which repos does this cover?\nIs a migration allowed?"}',NULL,'2026-12-20T01:58:00.000000Z');
INSERT INTO runkon_queue_results VALUES('01KTEST00000000000000000T4','check','f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1','advance','{"note":"looked at the ticket","outcome":"advance"}',NULL,'2026-12-20T01:59:00.000000Z');
CREATE TABLE runkon_queue_gate_deaths (
    run_id      TEXT NOT NULL PRIMARY KEY,
    state       TEXT NOT NULL CHECK (state IN ('waiting', 'resumed')),
    recorded_at TEXT NOT NULL
);
CREATE TABLE runkon_pool_places (
    pool        TEXT    NOT NULL,
    holder_kind TEXT    NOT NULL CHECK (holder_kind IN ('run', 'queue_item')),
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
    holder_kind   TEXT    NOT NULL CHECK (holder_kind IN ('run', 'queue_item')),
    holder_id     TEXT    NOT NULL,
    holder_part   TEXT    NOT NULL,
    priority      INTEGER NOT NULL,
    waiting_since TEXT    NOT NULL,
    PRIMARY KEY (pool, holder_kind, holder_id)
);
CREATE TABLE runkon_pool_schema_versions (
    version     INTEGER PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL
);
INSERT INTO runkon_pool_schema_versions VALUES(1,'pool tables','2026-12-20T01:56:30.309436Z');
INSERT INTO runkon_pool_schema_versions VALUES(2,'pool capacities','2026-12-20T01:56:30.309444Z');
CREATE TABLE runkon_pool_specs (
    key               TEXT    NOT NULL PRIMARY KEY,
    default_capacity  INTEGER CHECK (default_capacity BETWEEN 0 AND 4294967295),
    override_capacity INTEGER CHECK (override_capacity BETWEEN 0 AND 4294967295),
    CHECK (default_capacity IS NOT NULL OR override_capacity IS NOT NULL)
);
INSERT INTO runkon_pool_specs VALUES('check',1,NULL);
INSERT INTO runkon_pool_specs VALUES('agent',1,3);
INSERT INTO runkon_pool_specs VALUES('merge:*',1,NULL);
INSERT INTO runkon_pool_specs VALUES('merge:alpha/main',NULL,0);
INSERT INTO runkon_pool_specs VALUES('simulator',1,2);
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
CREATE UNIQUE INDEX idx_queue_items_active_ticket ON queue_items(ticket_id) WHERE state != 'cancelled';
CREATE INDEX idx_queue_items_position ON queue_items(position);
CREATE INDEX idx_queue_items_state ON queue_items(state);
CREATE INDEX idx_workflow_run_waits_run ON workflow_run_waits(workflow_run_id);
CREATE UNIQUE INDEX idx_workflow_run_waits_open
    ON workflow_run_waits(workflow_run_id, kind) WHERE ended_at IS NULL;
CREATE INDEX idx_workflow_runs_figures ON workflow_runs(
    workflow_name, started_at, parent_workflow_run_id, status, dry_run, ended_at,
    figures_ended_at, tree_cost_usd, active_duration_ms, id
);
CREATE INDEX idx_runkon_queue_items_order
    ON runkon_queue_items (position, id);
CREATE UNIQUE INDEX idx_runkon_queue_items_unique_key
    ON runkon_queue_items (unique_key)
    WHERE unique_key IS NOT NULL AND phase_state <> 'done';
CREATE INDEX idx_runkon_queue_after_after_item_id
    ON runkon_queue_after (after_item_id);
CREATE INDEX idx_runkon_queue_claims_lease_until
    ON runkon_queue_claims (lease_until);
CREATE INDEX idx_runkon_pool_places_lease_until
    ON runkon_pool_places (lease_until);
CREATE INDEX idx_runkon_pool_waiters_grant_order
    ON runkon_pool_waiters (pool, priority, waiting_since);
COMMIT;
