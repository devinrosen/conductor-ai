-- A database that conductor 0.36.0 (33c2a65b) made, as `sqlite3 conductor.db .dump` prints it, for
-- `database_of_0_36` in `conductor-core/src/test_helpers.rs`. Don't edit it: what it
-- proves is that a newer conductor reads what that release wrote.
--
-- Made with the released binary in a fresh CONDUCTOR_HOME, with CONDUCTOR_DB_PATH unset:
--   1. `conductor repo register` of a git repo as `alpha`, holding four script-only workflows:
--      fixture-ok, fixture-fail, fixture-parent (`call workflow fixture-ok`) and fixture-gate (a
--      `human_approval` gate with `timeout = none`).
--   2. `conductor workflow run <wf> --repo alpha --wait`: fixture-ok (completed), fixture-fail
--      (failed), fixture-parent (completed, with its completed child), fixture-ok again,
--      fixture-ok --dry-run, and fixture-gate, which waits at its gate. Its engine was still
--      holding the run when the database was dumped.
--   3. Tickets 1 to 5 inserted with sqlite3. `conductor queue add alpha 1 --no-check`, then
--      `conductor queue run` until the runner failed ticket 1 (the repo has no `ticket-to-pr`),
--      then `conductor queue stop`.
--   4. `conductor queue add alpha 2 3 4`, `conductor queue add alpha 5 --first --no-check`,
--      `conductor queue hold alpha#4 --after alpha#2`, `conductor queue pool set agent 3` and
--      `conductor queue fixing alpha#1 --note "looking at it"`.
--   5. With sqlite3: the answers of two ticket checks (`runkon_queue_results`), the park of
--      ticket 3, which its check held, and `dismissed = 1` on the second fixture-ok run, as the
--      CLI has no command that dismisses a run. `conductor queue status` of 0.36.0 then showed the
--      queue.
-- Local paths are replaced with `/nonexistent/...`, and the `usage_readings` row that
-- `queue pool set agent` recorded is left out.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE _conductor_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
INSERT INTO _conductor_meta VALUES('queue_copied_to_runkon','2026-12-21T02:12:39.741409+00:00');
INSERT INTO _conductor_meta VALUES('schema_version','107');
INSERT INTO _conductor_meta VALUES('queue_runner_notes','{"hold_until":null,"hold_message":null,"last_error":null}');
INSERT INTO _conductor_meta VALUES('queue_stopped_at','2026-12-21T02:13:27.334771+00:00');
CREATE TABLE repos (
    id          TEXT PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    local_path  TEXT NOT NULL,
    remote_url  TEXT NOT NULL,
    workspace_dir  TEXT NOT NULL,
    created_at  TEXT NOT NULL
, allow_agent_issue_creation INTEGER NOT NULL DEFAULT 0, runtime_overrides TEXT);
INSERT INTO repos VALUES('01MAB5YS7M0JQ1N005AF80JW4Y','alpha','/nonexistent/alpha','https://github.com/test/alpha.git','/nonexistent/home/workspaces/alpha','2026-12-21T02:12:43.892729+00:00',0,NULL);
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
INSERT INTO tickets VALUES('01KTEST00000000000000000T1','01MAB5YS7M0JQ1N005AF80JW4Y','github','1','ticket 1','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/1','2026-12-20T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T2','01MAB5YS7M0JQ1N005AF80JW4Y','github','2','ticket 2','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/2','2026-12-20T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T3','01MAB5YS7M0JQ1N005AF80JW4Y','github','3','ticket 3','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/3','2026-12-20T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T4','01MAB5YS7M0JQ1N005AF80JW4Y','github','4','ticket 4','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/4','2026-12-20T10:00:00+00:00','{}',NULL,NULL);
INSERT INTO tickets VALUES('01KTEST00000000000000000T5','01MAB5YS7M0JQ1N005AF80JW4Y','github','5','ticket 5','','open','[]',NULL,NULL,'https://github.com/test/alpha/issues/5','2026-12-20T10:00:00+00:00','{}',NULL,NULL);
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
INSERT INTO agent_runs VALUES('01MAB5YWYAR5XFF3N95JBD7S24',NULL,NULL,'Workflow: fixture-ok — A script that succeeds','completed','Workflow ''fixture-ok'' completed',NULL,NULL,49,'2026-12-21T02:12:47.690368+00:00','2026-12-21T02:12:47.744476+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5YYZESGGT3WY49E9YCQW8',NULL,NULL,'Workflow: fixture-fail — A script that fails','failed','Workflow ''fixture-fail'' failed',NULL,NULL,NULL,'2026-12-21T02:12:49.774914+00:00','2026-12-21T02:12:49.860956+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5Z110FC16AGG8BQ2WR74K',NULL,NULL,'Workflow: fixture-parent — Runs fixture-ok as a child','completed','Workflow ''fixture-parent'' completed',NULL,NULL,11,'2026-12-21T02:12:51.872356+00:00','2026-12-21T02:12:51.892820+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5Z11AE0H410QTZDP3NB2B',NULL,NULL,'Workflow: fixture-ok — A script that succeeds','completed','Workflow ''fixture-ok'' completed',NULL,NULL,6,'2026-12-21T02:12:51.882836+00:00','2026-12-21T02:12:51.892073+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5Z35213RRC2YM5TVQ57SG',NULL,NULL,'Workflow: fixture-ok — A script that succeeds','completed','Workflow ''fixture-ok'' completed',NULL,NULL,12,'2026-12-21T02:12:54.050552+00:00','2026-12-21T02:12:54.071763+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5Z6VR4FQNPCXBK9YXY98H',NULL,NULL,'Workflow: fixture-ok — A script that succeeds','completed','Workflow ''fixture-ok'' completed',NULL,NULL,0,'2026-12-21T02:12:57.848890+00:00','2026-12-21T02:12:57.851020+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO agent_runs VALUES('01MAB5Z8WQQEBH3D2A29SDHQRE',NULL,NULL,'Workflow: fixture-gate — Waits at a gate','running',NULL,NULL,NULL,NULL,'2026-12-21T02:12:59.927337+00:00',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'claude',NULL,NULL,NULL,NULL,NULL,NULL);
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
, workflow_title TEXT, owner_token TEXT, lease_until TEXT, generation  INTEGER NOT NULL DEFAULT 0, usage_admission TEXT, resume_after TEXT, resume_waiter_pid INTEGER, usage_limit_resumes INTEGER NOT NULL DEFAULT 0, pipeline_base_version TEXT, pipeline_base_sha256 TEXT, pipeline_overrides TEXT, tree_cost_usd REAL, active_duration_ms INTEGER, cost_percentile REAL, duration_percentile REAL, figures_ended_at TEXT, place_pool TEXT, started_by TEXT);
INSERT INTO workflow_runs VALUES('01MAB5YWYAR5XFF3N95JBD7S25','fixture-ok',NULL,'01MAB5YWYAR5XFF3N95JBD7S24','completed',0,'manual','2026-12-21T02:12:47.690658+00:00','2026-12-21T02:12:47.743872+00:00',unistr('Workflow ''fixture-ok'': 1/1 steps completed\u000a  [ok] say-ok\u000aStatus: SUCCESS'),'{"name":"fixture-ok","title":null,"description":"A script that succeeds","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"say-ok","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-ok.wf"}','{"repo_path":"/nonexistent/alpha","repo_name":"alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,'01MAB5YWYB3PW3B5MAM5AQQGF6','2026-12-21 02:13:17',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-ok","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-21T02:12:47.683006+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,53,NULL,NULL,'2026-12-21T02:12:47.743872+00:00',NULL,'outside');
INSERT INTO workflow_runs VALUES('01MAB5YYZFZR0BQ1TBE4BGNNRX','fixture-fail',NULL,'01MAB5YYZESGGT3WY49E9YCQW8','failed',0,'manual','2026-12-21T02:12:49.775281+00:00','2026-12-21T02:12:49.860172+00:00',unistr('Workflow ''fixture-fail'': 0/1 steps completed, 1 failed\u000a  [FAIL] break\u000aStatus: FAILED\u000aError: workflow error: Step ''break'' failed after 1 attempts'),'{"name":"fixture-fail","title":null,"description":"A script that fails","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"break","run":".conductor/scripts/fail.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-fail.wf"}','{"repo_name":"alpha","repo_path":"/nonexistent/alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'workflow error: Step ''break'' failed after 1 attempts',NULL,0,NULL,'01MAB5YYZG1FKAXN7AVDP1V20F','2026-12-21 02:13:19',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-fail","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-21T02:12:49.767487+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,84,NULL,NULL,'2026-12-21T02:12:49.860172+00:00',NULL,'outside');
INSERT INTO workflow_runs VALUES('01MAB5Z110FC16AGG8BQ2WR74M','fixture-parent',NULL,'01MAB5Z110FC16AGG8BQ2WR74K','completed',0,'manual','2026-12-21T02:12:51.872608+00:00','2026-12-21T02:12:51.892385+00:00',unistr('Workflow ''fixture-parent'': 2/2 steps completed\u000a  [ok] before\u000a  [ok] workflow:fixture-ok\u000aStatus: SUCCESS'),'{"name":"fixture-parent","title":null,"description":"Runs fixture-ok as a child","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"before","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null},{"type":"call_workflow","workflow":"fixture-ok","inputs":{},"retries":0,"on_fail":null,"as_identity":null,"optional":false,"on_child_stop":"stop","resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-parent.wf"}','{"repo_path":"/nonexistent/alpha","repo_name":"alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,'01MAB5Z111KGPZGY688G8HYMYQ','2026-12-21 02:13:21',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-parent","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-21T02:12:51.863605+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,19,NULL,NULL,'2026-12-21T02:12:51.892385+00:00',NULL,'outside');
INSERT INTO workflow_runs VALUES('01MAB5Z11AE0H410QTZDP3NB2C','fixture-ok',NULL,'01MAB5Z11AE0H410QTZDP3NB2B','completed',0,'manual','2026-12-21T02:12:51.882986+00:00','2026-12-21T02:12:51.891590+00:00',unistr('Workflow ''fixture-ok'': 1/1 steps completed\u000a  [ok] say-ok\u000aStatus: SUCCESS'),'{"name":"fixture-ok","title":null,"description":"A script that succeeds","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"say-ok","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-ok.wf"}','{"repo_name":"alpha","repo_path":"/nonexistent/alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y','01MAB5Z110FC16AGG8BQ2WR74M','alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,'01MAB5Z11BPFKD2QHQ7EA4N8Q2','2026-12-21 02:13:21',1,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,8,NULL,NULL,'2026-12-21T02:12:51.891590+00:00',NULL,NULL);
INSERT INTO workflow_runs VALUES('01MAB5Z35213RRC2YM5TVQ57SH','fixture-ok',NULL,'01MAB5Z35213RRC2YM5TVQ57SG','completed',0,'manual','2026-12-21T02:12:54.050927+00:00','2026-12-21T02:12:54.070825+00:00',unistr('Workflow ''fixture-ok'': 1/1 steps completed\u000a  [ok] say-ok\u000aStatus: SUCCESS'),'{"name":"fixture-ok","title":null,"description":"A script that succeeds","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"say-ok","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-ok.wf"}','{"repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","repo_path":"/nonexistent/alpha","repo_name":"alpha"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,1,NULL,'01MAB5Z35441V4SAZWJZATS12S','2026-12-21 02:13:24',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-ok","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-21T02:12:54.041579+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,19,NULL,NULL,'2026-12-21T02:12:54.070825+00:00',NULL,'outside');
INSERT INTO workflow_runs VALUES('01MAB5Z6VSSVZG7F5TFN7VJZ32','fixture-ok',NULL,'01MAB5Z6VR4FQNPCXBK9YXY98H','completed',1,'manual','2026-12-21T02:12:57.849259+00:00','2026-12-21T02:12:57.850622+00:00',unistr('Workflow ''fixture-ok'': 1/1 steps completed\u000a  [ok] say-ok\u000aStatus: SUCCESS'),'{"name":"fixture-ok","title":null,"description":"A script that succeeds","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"say-ok","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-ok.wf"}','{"repo_name":"alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","repo_path":"/nonexistent/alpha"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,'01MAB5Z6VT7N031Y27A44PYR93','2026-12-21 02:13:27',1,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,1,NULL,NULL,'2026-12-21T02:12:57.850622+00:00',NULL,NULL);
INSERT INTO workflow_runs VALUES('01MAB5Z8WQQEBH3D2A29SDHQRF','fixture-gate',NULL,'01MAB5Z8WQQEBH3D2A29SDHQRE','waiting',0,'manual','2026-12-21T02:12:59.927655+00:00',NULL,NULL,'{"name":"fixture-gate","title":null,"description":"Waits at a gate","trigger":"manual","targets":["repo"],"group":null,"inputs":[],"body":[{"type":"script","name":"before","run":".conductor/scripts/ok.sh","env":{},"timeout":null,"retries":0,"on_fail":null,"as_identity":null,"resource":null},{"type":"gate","name":"human_approval","gate_type":"human_approval","prompt":"Go on?","min_approvals":1,"approval_mode":"min_approvals","timeout_secs":null,"on_timeout":"fail","on_reject":"fail","as_identity":null,"options":null}],"always":[],"source_path":"/nonexistent/alpha/.conductor/workflows/fixture-gate.wf"}','{"repo_path":"/nonexistent/alpha","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","repo_name":"alpha"}',NULL,'01MAB5YS7M0JQ1N005AF80JW4Y',NULL,'alpha',NULL,0,'{"type":"person","run_id":"01MAB5Z8WQQEBH3D2A29SDHQRF","step_id":"01MAB5Z8X2SZA2GEGEG8J21GR1","gate_name":"human_approval","kind":"human_approval","prompt":"Go on?","options":[],"approvals_needed":null,"since":"2026-12-21T02:12:59.938053+00:00"}',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,'01MAB5Z8WRG8KDED8JD1YN5GYP','2026-12-21 02:14:29',1,'{"admitted":true,"forced":false,"reason":"no_agent_steps","workflow":"fixture-gate","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","size":{"cost_usd":0.0,"duration_secs":0,"samples":0,"source":"default"},"five_hour":null,"seven_day":null,"checked_at":"2026-12-21T02:12:59.919510+00:00","probed":false,"probe_error":null,"message":"no agent steps, so the run uses no Claude usage"}',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'outside');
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
INSERT INTO workflow_run_steps VALUES('01MAB5YWYBP0TDWENFNGJK0AHN','01MAB5YWYAR5XFF3N95JBD7S25','say-ok','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:47.691908+00:00','2026-12-21T02:12:47.743576+00:00','Script ''say-ok'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5YWYAR5XFF3N95JBD7S25/scripts/say-ok-0-01MAB5YWYBP0TDWENFNGJK0AHN.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5YYZGCR8TK8F5CQ2K18AV','01MAB5YYZFZR0BQ1TBE4BGNNRX','break','script',0,NULL,'failed',NULL,0,'2026-12-21T02:12:49.776959+00:00','2026-12-21T02:12:49.859871+00:00',unistr('Script ''break'' exited with code 3\u000abroken'),NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5YYZFZR0BQ1TBE4BGNNRX/scripts/break-0-01MAB5YYZGCR8TK8F5CQ2K18AV.log',NULL,NULL,NULL,NULL,0,0,0,unistr('Script ''break'' exited with code 3\u000abroken'),NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z111R2JCY9CSV9926BY6','01MAB5Z110FC16AGG8BQ2WR74M','before','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:51.873864+00:00','2026-12-21T02:12:51.881813+00:00','Script ''before'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5Z110FC16AGG8BQ2WR74M/scripts/before-0-01MAB5Z111R2JCY9CSV9926BY6.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z11AV4059JQBKWSMK3V1','01MAB5Z110FC16AGG8BQ2WR74M','workflow:fixture-ok','workflow',0,NULL,'completed','01MAB5Z11AE0H410QTZDP3NB2C',1,'2026-12-21T02:12:51.882022+00:00','2026-12-21T02:12:51.892273+00:00','Sub-workflow ''fixture-ok'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z11BH66TDBJ6CWTF9PDY','01MAB5Z11AE0H410QTZDP3NB2C','say-ok','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:51.883836+00:00','2026-12-21T02:12:51.891414+00:00','Script ''say-ok'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5Z11AE0H410QTZDP3NB2C/scripts/say-ok-0-01MAB5Z11BH66TDBJ6CWTF9PDY.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z3555FAGN3Z4DJ6FPR20','01MAB5Z35213RRC2YM5TVQ57SH','say-ok','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:54.053616+00:00','2026-12-21T02:12:54.070406+00:00','Script ''say-ok'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5Z35213RRC2YM5TVQ57SH/scripts/say-ok-0-01MAB5Z3555FAGN3Z4DJ6FPR20.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z6VTN35ZSKTAWJ261QR4','01MAB5Z6VSSVZG7F5TFN7VJZ32','say-ok','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:57.850262+00:00','2026-12-21T02:12:57.850417+00:00','dry-run: script not executed',NULL,0,NULL,NULL,NULL,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z8WSKYN7VH6XQD91SNSA','01MAB5Z8WQQEBH3D2A29SDHQRF','before','script',0,NULL,'completed',NULL,0,'2026-12-21T02:12:59.929035+00:00','2026-12-21T02:12:59.937872+00:00','Script ''before'' completed',NULL,0,NULL,unistr('ok\u000a'),'[]',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'/nonexistent/home/workflow-logs/01MAB5Z8WQQEBH3D2A29SDHQRF/scripts/before-0-01MAB5Z8WSKYN7VH6XQD91SNSA.log',NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO workflow_run_steps VALUES('01MAB5Z8X2SZA2GEGEG8J21GR1','01MAB5Z8WQQEBH3D2A29SDHQRF','human_approval','gate',0,NULL,'waiting',NULL,1,'2026-12-21T02:12:59.938193+00:00',NULL,NULL,NULL,0,NULL,NULL,NULL,0,'human_approval','Go on?',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL);
CREATE TABLE workflow_run_waits (
    id              TEXT PRIMARY KEY,
    workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('slot','usage_limit')),
    started_at      TEXT NOT NULL,
    ended_at        TEXT
);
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
INSERT INTO runkon_queue_items VALUES('01MAB5ZVQF0ZXGZHSAG6RR8G6C',1,'{"base_branch":"main","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","ticket_id":"01KTEST00000000000000000T1","unblocked":true,"workflow":"ticket-to-pr"}','["run","merge"]','in_phase','run','{"state":"in_phase","name":"run","step":{"kind":"waiting"},"run_id":null,"resume":null}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T1"}}]',3,1,6,'2026-12-21T02:13:19.215860Z','2026-12-21T02:13:54.744294Z','01KTEST00000000000000000T1');
INSERT INTO runkon_queue_items VALUES('01MAB60F79HJKHAT74FAM3Q8Q2',2,'{"base_branch":"main","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","ticket_id":"01KTEST00000000000000000T2","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T2"}}]',3,0,2,'2026-12-21T02:13:39.177677Z','2026-12-21T02:13:39.976931Z','01KTEST00000000000000000T2');
INSERT INTO runkon_queue_items VALUES('01MAB60F79HRFN48KDGE1KAYED',3,'{"base_branch":"main","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","ticket_id":"01KTEST00000000000000000T3","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T3"}}]',3,0,2,'2026-12-21T02:13:39.177677Z','2026-12-21T02:13:39.976931Z','01KTEST00000000000000000T3');
INSERT INTO runkon_queue_items VALUES('01MAB60F79JAW8BS67WNGKG44S',4,'{"base_branch":"main","hold":{"item_id":"01MAB60F79HJKHAT74FAM3Q8Q2","ticket_id":"01KTEST00000000000000000T2"},"repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","ticket_id":"01KTEST00000000000000000T4","workflow":"ticket-to-pr"}','["check","run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T4"}}]',3,0,3,'2026-12-21T02:13:39.177677Z','2026-12-21T02:13:40.177167Z','01KTEST00000000000000000T4');
INSERT INTO runkon_queue_items VALUES('01MAB60G08307SM4XTYJ2JVBES',0,'{"base_branch":"main","repo_id":"01MAB5YS7M0JQ1N005AF80JW4Y","ticket_id":"01KTEST00000000000000000T5","unblocked":true,"workflow":"ticket-to-pr"}','["run","merge"]','pending',NULL,'{"state":"pending"}','[{"external":{"kind":"ticket_blockers","id":"01KTEST00000000000000000T5"}}]',3,0,2,'2026-12-21T02:13:39.976931Z','2026-12-21T02:13:54.970705Z','01KTEST00000000000000000T5');
CREATE TABLE runkon_queue_parks (
    item_id     TEXT NOT NULL PRIMARY KEY
                REFERENCES runkon_queue_items (id) ON DELETE CASCADE,
    reason_kind TEXT NOT NULL,
    reason      TEXT NOT NULL,
    options     TEXT NOT NULL,
    since       TEXT NOT NULL,
    being_fixed TEXT
);
INSERT INTO runkon_queue_parks VALUES('01MAB60F79HRFN48KDGE1KAYED','needs_person','{"kind":"not_ready","message":"Which repos does this cover?\nIs a migration allowed?","phase":"check","reason":"needs_person","run_id":null}','[{"option":"run_phase_again"}]','2026-12-21T02:20:00.000000Z',NULL);
INSERT INTO runkon_queue_parks VALUES('01MAB5ZVQF0ZXGZHSAG6RR8G6C','failed','{"error":"couldn''t start: admission check for alpha#1: workflow error: Workflow ''ticket-to-pr'' not found in any of the configured workflow directories","phase":"run","reason":"failed","run_id":null}','[{"option":"run_phase_again"},{"option":"start_over"},{"option":"close_as_done"}]','2026-12-21T02:13:24.052397Z','{"note":"looking at it","by":null,"since":"2026-12-21T02:13:54.744294Z","until":"2026-12-21T06:13:54.744294Z"}');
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
INSERT INTO runkon_queue_schema_versions VALUES(1,'queue tables','2026-12-21T02:12:39.806396Z');
INSERT INTO runkon_queue_schema_versions VALUES(2,'runner tables','2026-12-21T02:12:39.806413Z');
INSERT INTO runkon_queue_schema_versions VALUES(3,'runner pause','2026-12-21T02:12:39.806415Z');
INSERT INTO runkon_queue_schema_versions VALUES(4,'remembered results','2026-12-21T02:12:39.806416Z');
INSERT INTO runkon_queue_schema_versions VALUES(5,'gate deaths','2026-12-21T02:12:39.806417Z');
INSERT INTO runkon_queue_schema_versions VALUES(6,'started runs under a pause, stop delivery, dropped holds','2026-12-21T02:12:39.806419Z');
INSERT INTO runkon_queue_schema_versions VALUES(7,'unique keys','2026-12-21T02:12:39.806420Z');
INSERT INTO runkon_queue_schema_versions VALUES(8,'start holds','2026-12-21T02:12:39.806421Z');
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
INSERT INTO runkon_queue_runner VALUES('runner','01MAB600EK3RW8FDYHME9S828D','24787 0.36.0 33c2a65b','01MAB600EKG1ENGKQ3RJCWM6HR',1,'2026-12-21T02:13:24.051671Z','2026-12-21T02:13:34.059569Z','2026-12-21T02:14:34.059569Z','2026-12-21T02:13:34.060322Z',0,'[]',0,0,'[]');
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
INSERT INTO runkon_queue_results VALUES('01KTEST00000000000000000T3','check','f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1','park','{"kind":"not_ready","outcome":"park","reason":"Which repos does this cover?\nIs a migration allowed?"}',NULL,'2026-12-21T02:20:00.000000Z');
INSERT INTO runkon_queue_results VALUES('01KTEST00000000000000000T4','check','f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1','advance','{"note":"looked at the ticket","outcome":"advance"}',NULL,'2026-12-21T02:21:00.000000Z');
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
INSERT INTO runkon_pool_schema_versions VALUES(1,'pool tables','2026-12-21T02:12:39.806815Z');
INSERT INTO runkon_pool_schema_versions VALUES(2,'pool capacities','2026-12-21T02:12:39.806826Z');
INSERT INTO runkon_pool_schema_versions VALUES(3,'capacity time limits','2026-12-21T02:12:39.806829Z');
CREATE TABLE runkon_pool_specs (
    key               TEXT    NOT NULL PRIMARY KEY,
    default_capacity  INTEGER CHECK (default_capacity BETWEEN 0 AND 4294967295),
    override_capacity INTEGER CHECK (override_capacity BETWEEN 0 AND 4294967295),
    override_until    TEXT,
    CHECK (default_capacity IS NOT NULL OR override_capacity IS NOT NULL)
);
INSERT INTO runkon_pool_specs VALUES('check',1,NULL,NULL);
INSERT INTO runkon_pool_specs VALUES('agent',1,3,NULL);
INSERT INTO runkon_pool_specs VALUES('merge:*',1,NULL,NULL);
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
CREATE INDEX idx_workflow_run_waits_run ON workflow_run_waits(workflow_run_id);
CREATE UNIQUE INDEX idx_workflow_run_waits_open
    ON workflow_run_waits(workflow_run_id, kind) WHERE ended_at IS NULL;
CREATE INDEX idx_workflow_runs_figures ON workflow_runs(
    workflow_name, started_at, parent_workflow_run_id, status, dry_run, ended_at,
    figures_ended_at, tree_cost_usd, active_duration_ms, id
);
CREATE UNIQUE INDEX idx_queue_pool_assignments_target
    ON queue_pool_assignments(workflow, COALESCE(repo_id, ''), runs);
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
