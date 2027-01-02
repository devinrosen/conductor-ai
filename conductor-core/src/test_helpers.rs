use runkon_pool::{Holder, PoolKey};
use rusqlite::Connection;

use std::path::{Path, PathBuf};

use crate::db;
use crate::tickets::TicketInput;

pub use conductor_base::test_helpers::*;

pub mod golden;
pub mod queue_fixture;

/// A person key named `name` in the database file `db`, made as `conductor server key create`
/// makes it. Returns the secret.
pub fn make_person_key(db: &Path, name: &str) -> String {
    make_key(db, name, crate::server_keys::KeyRole::Person)
}

/// A machine key named `name` in the database file `db`. The first key in use must be a person
/// key, so make one of those first. Returns the secret.
pub fn make_machine_key(db: &Path, name: &str) -> String {
    make_key(db, name, crate::server_keys::KeyRole::Machine)
}

/// A key named `name` with `role` in the database file `db`, made as `conductor server key
/// create` makes it. Returns the secret.
pub fn make_key(db: &Path, name: &str, role: crate::server_keys::KeyRole) -> String {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::create(
        &conn,
        name,
        role,
        &crate::queue::Caller::person(),
        chrono::Utc::now(),
    )
    .unwrap()
    .secret
}

/// Revoke the key named `name` in the database file `db`, as `conductor server key revoke` does.
pub fn revoke_key(db: &Path, name: &str) {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::revoke(
        &conn,
        name,
        &crate::queue::Caller::person(),
        chrono::Utc::now(),
    )
    .unwrap();
}

/// Store `token` as a key in the database file `db`, as the server does at its start: then the
/// database has had a key, and every caller needs one.
pub fn adopt_token_key(db: &Path, token: &str) {
    let conn = db::open_database(db).unwrap();
    crate::server_keys::adopt_token(&conn, token, chrono::Utc::now()).unwrap();
}

/// `[queue.agent]` with the values of the built-in `night` watch mode (#3999).
pub const NIGHT_POLICY: &str = "[queue.agent]\nanswer_holds = true\n\
    answer_gates = [\"plan\", \"review_stop\", \"pipeline\", \"removed_tests\"]\nretry = true\n\
    fixes = { attempts = 1, longest = \"1h\" }\ncost_cap_usd = 20\n";

/// The `blocked_on` JSON of a run paused by `by` in the run `run_id`, before `step` (#4501).
pub fn paused_by(run_id: &str, by: &str, step: &str, since: &str) -> String {
    serde_json::to_string(&crate::workflow::WaitingOn::Paused {
        run_id: run_id.into(),
        by: by.into(),
        reason: None,
        step: step.into(),
        since: since.into(),
    })
    .unwrap()
}

/// `(status, blocked_on)` of the workflow run `id` (#4501).
pub fn status_and_wait(conn: &Connection, id: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT status, blocked_on FROM workflow_runs WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// Write `body` as `<checkout>/.conductor/pipeline.toml`.
pub fn write_pipeline_toml(checkout: &Path, body: &str) {
    std::fs::create_dir_all(checkout.join(".conductor")).unwrap();
    std::fs::write(checkout.join(".conductor/pipeline.toml"), body).unwrap();
}

/// Set the watch mode `name` of the built-in modes, until it is changed (#3999).
pub fn set_watch_mode(conn: &Connection, name: &str) {
    let modes = crate::queue::watch::WatchModes::default();
    crate::queue::watch::modes::store_mode(conn, &modes, name, None, chrono::Utc::now()).unwrap();
}

/// Let an agent do what `night` allows in the repo `repo_id` (#3999): its registered checkout
/// becomes `checkout`, whose `pipeline.toml` gets [`NIGHT_POLICY`], and the mode is `night`.
pub fn let_agents_act(conn: &Connection, repo_id: &str, checkout: &Path) {
    write_pipeline_toml(checkout, NIGHT_POLICY);
    conn.execute(
        "UPDATE repos SET local_path = ?2 WHERE id = ?1",
        rusqlite::params![repo_id, checkout.to_str().unwrap()],
    )
    .unwrap();
    set_watch_mode(conn, "night");
}

/// Insert a single worktree row. `id`, `repo_id`, `slug`, and `path` are parameterised;
/// other fields use test defaults (`branch = 'feat/test'`, `status = 'active'`).
/// Record that ticket `from` blocks ticket `to` (a `blocks` row in `ticket_dependencies`).
pub fn insert_blocks_edge(conn: &Connection, from: &str, to: &str) {
    conn.execute(
        "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) \
         VALUES (?1, ?2, 'blocks')",
        [from, to],
    )
    .unwrap();
}

/// Seed a workflow run on `worktree_id` with the given status, optional parent run and
/// `feature_base_branch` input. Returns the run ID.
pub fn seed_workflow_run_on_worktree(
    conn: &Connection,
    worktree_id: &str,
    workflow_name: &str,
    status: crate::workflow::WorkflowRunStatus,
    parent_workflow_run_id: Option<&str>,
    base: Option<&str>,
) -> String {
    let agent = crate::agent::AgentManager::new(conn)
        .create_run(Some(worktree_id), "workflow", None)
        .unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        conn,
        workflow_name,
        Some(worktree_id),
        None,
        None,
        &agent.id,
        false,
        "manual",
        None,
        parent_workflow_run_id,
        None,
    )
    .unwrap();
    if let Some(b) = base {
        let inputs =
            std::collections::HashMap::from([("feature_base_branch".to_string(), b.to_string())]);
        crate::workflow::set_workflow_run_inputs(conn, &run.id, &inputs).unwrap();
    }
    conn.execute(
        "UPDATE workflow_runs SET status = :s WHERE id = :id",
        rusqlite::named_params! { ":s": status.to_string(), ":id": run.id },
    )
    .unwrap();
    run.id.clone()
}

/// Insert a single agent_run row with `status = 'running'`.
pub fn insert_test_agent_run(conn: &Connection, id: &str, worktree_id: &str) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at) \
         VALUES (:id, :worktree_id, 'test', 'running', '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":worktree_id": worktree_id },
    )
    .unwrap();
}

/// Fields of an `agent_runs` row for [`insert_test_agent_run_with`]. `repo_id` is `r1`.
pub struct TestAgentRun<'a> {
    pub id: &'a str,
    pub worktree_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub status: &'a str,
    pub runtime: &'a str,
    pub parent_run_id: Option<&'a str>,
    pub started_at: &'a str,
}

/// Insert an `agent_runs` row on repo `r1` with the given shape: the one place tests build
/// headless (`runtime = 'claude'`) and interactive/takeover rows.
pub fn insert_test_agent_run_with(conn: &Connection, run: &TestAgentRun<'_>) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, repo_id, session_id, prompt, status, \
         started_at, runtime, parent_run_id) VALUES (?1, ?2, 'r1', ?3, 'p', ?4, ?5, ?6, ?7)",
        rusqlite::params![
            run.id,
            run.worktree_id,
            run.session_id,
            run.status,
            run.started_at,
            run.runtime,
            run.parent_run_id
        ],
    )
    .unwrap();
}

/// Insert a completed `agent_runs` row that cost `cost` USD, under the run `parent_run_id`.
/// It has no worktree, so tests can use it with foreign keys on. All rows start and end at
/// the same times, so only `cost` tells them apart.
pub fn insert_test_costed_agent_run(conn: &Connection, id: &str, parent_run_id: &str, cost: f64) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, \
         cost_usd, parent_run_id) VALUES (?1, NULL, 'p', 'completed', \
         '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', ?2, ?3)",
        rusqlite::params![id, cost, parent_run_id],
    )
    .unwrap();
}

/// Insert a plan step for `run_id`, as conductor did before 0.30.0. Nothing writes plans any
/// more, so this is how tests build an old run that has one.
pub fn insert_test_plan_step(
    conn: &Connection,
    run_id: &str,
    position: i64,
    description: &str,
    status: crate::agent::StepStatus,
) {
    conn.execute(
        "INSERT INTO agent_run_steps (id, run_id, position, description, status) \
         VALUES (:id, :run_id, :position, :description, :status)",
        rusqlite::named_params! {
            ":id": crate::new_id(),
            ":run_id": run_id,
            ":position": position,
            ":description": description,
            ":status": status,
        },
    )
    .unwrap();
}

/// Opens an in-memory SQLite database with migrations applied and a test repo + worktree inserted.
///
/// Provides:
/// - repo `r1` (slug `test-repo`)
/// - worktree `w1` (slug `feat-test`, branch `feat/test`, status `active`)
pub fn setup_db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
    insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
    conn
}

/// Asserts that `sql` looks up `workflow_run_steps` by run and not by status, on a database
/// without statistics, as conductor's are (#4339). The parameters of `sql` stay unbound: the plan
/// doesn't depend on them.
pub fn assert_steps_looked_up_by_run(conn: &Connection, sql: &str) {
    let has_statistics: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_statistics, "the database has statistics");

    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan: Vec<String> = stmt
        .raw_query()
        .mapped(|r| r.get(3))
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let uses = |index: &str| plan.iter().any(|l| l.contains(index));
    assert!(uses("idx_workflow_run_steps_run "), "{sql}: {plan:?}");
    assert!(!uses("idx_steps_status_gate"), "{sql}: {plan:?}");
}

/// runkon's wake counter (`runkon_wake`), which a write raises when it can let queue work start.
pub fn wake_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count FROM runkon_wake WHERE id = 1", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// Make every later raise of runkon's wake counter fail, until the trigger `fail_wake` is dropped.
pub fn fail_wake_raises(conn: &Connection) {
    conn.execute_batch(
        "CREATE TRIGGER fail_wake BEFORE UPDATE ON runkon_wake \
         BEGIN SELECT RAISE(ABORT, 'no wake'); END",
    )
    .unwrap();
}

/// Insert a `workflow_runs` row with test defaults. Turns foreign keys off because
/// `parent_run_id` points at a placeholder agent run.
pub fn insert_test_wf_run(
    conn: &Connection,
    id: &str,
    name: &str,
    status: &str,
    error: Option<&str>,
) {
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO workflow_runs \
         (id, workflow_name, parent_run_id, status, dry_run, trigger, started_at, iteration, error) \
         VALUES (?1, ?2, 'agent', ?3, 0, 'manual', '2026-01-01T00:00:00Z', 0, ?4)",
        rusqlite::params![id, name, status, error],
    )
    .unwrap();
}

/// Put the run `id` under the run `parent` (if any) and in the worktree `worktree_id`.
pub fn place_test_wf_run(conn: &Connection, id: &str, parent: Option<&str>, worktree_id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2, worktree_id = ?3 WHERE id = ?1",
        rusqlite::params![id, parent, worktree_id],
    )
    .unwrap();
}

/// Make the run `id` wait on `blocked_on` (JSON), asked to pause by `paused_by` when given.
pub fn set_test_wf_run_wait(
    conn: &Connection,
    id: &str,
    blocked_on: Option<&str>,
    paused_by: Option<&str>,
) {
    conn.execute(
        "UPDATE workflow_runs SET blocked_on = ?2, pause_requested_by = ?3, \
         pause_requested_at = CASE WHEN ?3 IS NULL THEN NULL ELSE '2027-01-01T00:00:00Z' END \
         WHERE id = ?1",
        rusqlite::params![id, blocked_on, paused_by],
    )
    .unwrap();
}

/// Put the run `id` in the repo `repo_id`.
pub fn set_test_wf_run_repo(conn: &Connection, id: &str, repo_id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET repo_id = ?2 WHERE id = ?1",
        rusqlite::params![id, repo_id],
    )
    .unwrap();
}

/// Set when the run `id` started and when it ended, if it has.
pub fn set_test_wf_run_times(conn: &Connection, id: &str, started: &str, ended: Option<&str>) {
    conn.execute(
        "UPDATE workflow_runs SET started_at = ?2, ended_at = ?3 WHERE id = ?1",
        rusqlite::params![id, started, ended],
    )
    .unwrap();
}

/// Set when the step `id` ended.
pub fn end_test_wf_step(conn: &Connection, id: &str, ended: &str) {
    conn.execute(
        "UPDATE workflow_run_steps SET ended_at = ?2 WHERE id = ?1",
        [id, ended],
    )
    .unwrap();
}

/// Give the run `id` a snapshot of its workflow, which a resume needs.
pub fn make_test_wf_run_resumable(conn: &Connection, id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = '{}' WHERE id = ?1",
        [id],
    )
    .unwrap();
}

/// Drop the `workflow_run_steps` table, so a read of the steps fails.
pub fn drop_test_wf_run_steps(conn: &Connection) {
    conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE workflow_run_steps;")
        .unwrap();
}

/// The IDs of all `workflow_runs` rows, in order.
pub fn test_wf_run_ids(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT id FROM workflow_runs ORDER BY id")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

/// Insert a `workflow_run_steps` row; `error` fills both `step_error` and `result_text`.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_wf_step(
    conn: &Connection,
    id: &str,
    run_id: &str,
    name: &str,
    role: &str,
    status: &str,
    position: i64,
    started: &str,
    child_run_id: Option<&str>,
    error: Option<&str>,
) {
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, started_at, child_run_id, step_error, result_text) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        rusqlite::params![id, run_id, name, role, position, status, started, child_run_id, error],
    )
    .unwrap();
}

/// [`insert_test_wf_step`] for a completed step with `markers_out` and `structured_output`.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_step_output(
    conn: &Connection,
    id: &str,
    run_id: &str,
    name: &str,
    role: &str,
    position: i64,
    started: &str,
    markers: &str,
    output: &str,
) {
    insert_test_wf_step(
        conn,
        id,
        run_id,
        name,
        role,
        "completed",
        position,
        started,
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET markers_out = ?2, structured_output = ?3 WHERE id = ?1",
        rusqlite::params![id, markers, output],
    )
    .unwrap();
}

/// The recorded shape of a `fix-failed-verification` run `fix`, a child of the existing run
/// `root`, that was interrupted between the fix commit and the push: `check-acceptance-fix`
/// recorded `fix_head` on top of `head_sha`, and the `verify` step ended without a result.
pub fn insert_interrupted_fix_run(
    conn: &Connection,
    root: &str,
    fix: &str,
    head_sha: &str,
    fix_head: &str,
) {
    insert_test_wf_run(
        conn,
        fix,
        "fix-failed-verification",
        "failed",
        Some("Step failed"),
    );
    let inputs = serde_json::json!({
        "head_sha": head_sha, "pr_number": "7", "base_branch": "main",
        "first_verification": "{\"failed_criteria\":[]}", "linked_issues": "3",
        "person_note": "", "sent_back": "",
    });
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2, inputs = ?3 WHERE id = ?1",
        rusqlite::params![fix, root, inputs.to_string()],
    )
    .unwrap();
    let commits = serde_json::json!([{"sha": fix_head, "subject": "fix: the failed criterion"}]);
    let recorded = serde_json::json!({
        "markers": [], "context": "safe",
        "fix_report": "{\"fixes\":[],\"test_changes\":[],\"summary\":\"s\"}",
        "fix_head": fix_head, "fix_commits": commits.to_string(),
    });
    insert_test_step_output(
        conn,
        &format!("{fix}-check"),
        fix,
        "check-acceptance-fix",
        "script",
        1,
        "2026-01-01T00:00:01Z",
        "[]",
        &recorded.to_string(),
    );
    insert_test_wf_step(
        conn,
        &format!("{fix}-verify"),
        fix,
        "workflow:verify",
        "workflow",
        "failed",
        2,
        "2026-01-01T00:00:02Z",
        None,
        Some("interrupted"),
    );
}

/// The output of a `review-stop` that stopped on PR `pr` at `head`, showing one finding of
/// review 55.
pub fn test_review_stop_output(pr: u64, head: &str, incomplete: &str) -> String {
    serde_json::json!({
        "markers": ["stop_for_review"],
        "context": "c",
        "review_stop_pr": pr.to_string(),
        "review_stop_head": head,
        "review_stop_review_id": "55",
        "review_stop_incomplete": incomplete,
        "review_stop_findings": [{
            "reviewer": "Performance", "file": "src/a.rs", "line": 10,
            "severity": "warning", "message": "allocates"
        }],
    })
    .to_string()
}

/// The `review-stop` script step that stopped `run_id`, with `output`.
pub fn insert_test_review_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "review-stop",
        "script",
        position,
        started,
        r#"["stop_for_review"]"#,
        output,
    );
}

/// The `pushback-disputed` script step before `iterate-pr`'s pushback gate, with `output`
/// (it records the same fields as `review-stop`, [`test_review_stop_output`]).
pub fn insert_test_pushback_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "pushback-disputed",
        "script",
        position,
        started,
        r#"["needs_human"]"#,
        output,
    );
}

/// The `merge-gate` script step before `prepare-merge`'s `human_review` gate, with `output` (with
/// sign-off findings it records the same fields as `review-stop`, [`test_review_stop_output`]).
pub fn insert_test_merge_gate_stop(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    output: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        "merge-gate",
        "script",
        position,
        started,
        r#"["ask_person"]"#,
        output,
    );
}

/// A `human_approval` gate row. `approved_at` is set only by an approval.
#[allow(clippy::too_many_arguments)]
pub fn insert_test_approval_gate(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_gate(
        conn,
        "human_approval",
        id,
        run_id,
        position,
        started,
        status,
        approved_by,
        approved_at,
        note,
    );
}

/// A `human_review` gate row, as [`insert_test_approval_gate`].
#[allow(clippy::too_many_arguments)]
pub fn insert_test_pushback_gate(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_gate(
        conn,
        "human_review",
        id,
        run_id,
        position,
        started,
        status,
        approved_by,
        approved_at,
        note,
    );
}

#[allow(clippy::too_many_arguments)]
fn insert_test_gate(
    conn: &Connection,
    gate: &str,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    status: &str,
    approved_by: Option<&str>,
    approved_at: Option<&str>,
    note: Option<&str>,
) {
    insert_test_wf_step(
        conn, id, run_id, gate, "gate", status, position, started, None, None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = ?5, gate_approved_by = ?2, \
         gate_approved_at = ?3, gate_feedback = ?4 WHERE id = ?1",
        rusqlite::params![id, approved_by, approved_at, note, gate],
    )
    .unwrap();
}

/// The `record-review-acceptance` script step that posted the review stop's acceptance.
pub fn insert_test_acceptance_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(
        conn,
        "record-review-acceptance",
        id,
        run_id,
        position,
        started,
    );
}

/// The `record-pushback-acceptance` script step, after the pushback gate.
pub fn insert_test_pushback_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(
        conn,
        "record-pushback-acceptance",
        id,
        run_id,
        position,
        started,
    );
}

/// The `record-approval` script step, after an approved merge gate that asked about findings.
pub fn insert_test_merge_record(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_record(conn, "record-approval", id, run_id, position, started);
}

/// The output of a `merge-gate` that asked a person to sign off the withheld review of PR `pr`
/// at `head` (#4649); `asked` false is a gate that asked only about something else.
pub fn test_withheld_gate_output(pr: u64, head: &str, asked: bool) -> String {
    let (pr, head) = if asked {
        (pr.to_string(), head.to_string())
    } else {
        (String::new(), String::new())
    };
    serde_json::json!({
        "markers": ["ask_person"],
        "context": "c",
        "asked_sign_off": asked.to_string(),
        "sign_off_pr": pr,
        "sign_off_head": head,
        "review_stop_pr": "", "review_stop_head": "", "review_stop_review_id": "",
        "review_stop_incomplete": "", "review_stop_findings": [], "review_stop_sign_offs": [],
    })
    .to_string()
}

/// The `record-approval` script step after an approved merge gate, as `record-gate-answer.sh`
/// records an answer it posted, with the head it signed off (empty when it asked for none).
pub fn insert_test_merge_answer(
    conn: &Connection,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
    signed_off_sha: &str,
) {
    let output = serde_json::json!({
        "markers": ["answer_recorded"],
        "signed_off_sha": signed_off_sha,
        "accepted_findings_sha": "",
        "accepted_tests": [],
        "context": "c",
    })
    .to_string();
    insert_test_step_output(
        conn,
        id,
        run_id,
        "record-approval",
        "script",
        position,
        started,
        r#"["answer_recorded"]"#,
        &output,
    );
}

/// One record of a removed test a person accepted, as `record-review-acceptance` (`via`
/// `review_stop`), `record-pushback-acceptance` (`pushback`), `record-approval` (`merge_gate`,
/// #4381) and `accepted-tests` (`reply`) write it (#4312).
pub fn test_accepted_test(name: &str, via: &str, commit: &str) -> serde_json::Value {
    serde_json::json!({
        "file": "src/gates.rs", "name": name, "kind": "removed", "count": 1,
        "accepted_by": "devin", "accepted_at": "2026-01-01T00:05:30Z",
        "via": via, "commit": commit,
    })
}

/// Give a record step ([`insert_test_acceptance_record`], [`insert_test_pushback_record`],
/// [`insert_test_merge_record`]) the tests its acceptance covers.
pub fn set_test_accepted_tests(conn: &Connection, step_id: &str, tests: &[serde_json::Value]) {
    let output = serde_json::json!({ "accepted_tests": tests }).to_string();
    let changed = conn
        .execute(
            "UPDATE workflow_run_steps SET structured_output = ?2 WHERE id = ?1",
            rusqlite::params![step_id, output],
        )
        .unwrap();
    assert_eq!(changed, 1, "no step {step_id}");
}

/// The `accepted-tests` script step of a review-pr run of PR `pr`, with what replies accepted.
pub fn insert_test_reply_acceptances(
    conn: &Connection,
    id: &str,
    run_id: &str,
    pr: u64,
    started: &str,
    tests: &[serde_json::Value],
) {
    let output = serde_json::json!({
        "markers": [], "context": "c", "accepted_tests": [], "open_tests": [],
        "accepted_tests_listed": "true", "accepted_tests_pr": pr.to_string(),
        "reply_acceptances": tests,
    });
    insert_test_step_output(
        conn,
        id,
        run_id,
        "accepted-tests",
        "script",
        9,
        started,
        "[]",
        &output.to_string(),
    );
}

fn insert_test_record(
    conn: &Connection,
    step: &str,
    id: &str,
    run_id: &str,
    position: i64,
    started: &str,
) {
    insert_test_step_output(
        conn,
        id,
        run_id,
        step,
        "script",
        position,
        started,
        r#"["acceptance_recorded"]"#,
        "{}",
    );
}

/// Which run of a queue item holds the gate that [`seed_item_at_gate`] opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateIn {
    TicketRun,
    /// A child of the ticket run.
    ChildRun,
    MergeRun,
}

impl GateIn {
    pub const ALL: [GateIn; 3] = [GateIn::TicketRun, GateIn::ChildRun, GateIn::MergeRun];
}

/// Queue ticket `ticket` of `repo_id`, whose run waits at the `human_review` gate `gate-<ticket>`
/// in the run `place` says. Live engines drive its runs, so nothing reaps them. Returns the ID of
/// the run that holds the gate.
pub fn seed_item_at_gate(conn: &Connection, repo_id: &str, ticket: &str, place: GateIn) -> String {
    use crate::queue::{self, QueueState};
    let (own, child) = (format!("run-{ticket}"), format!("child-{ticket}"));
    let merge = format!("merge-{ticket}");
    for (id, workflow, parent) in [
        (&own, "ticket-to-pr", None),
        (&child, "iterate-pr", Some(&own)),
        (&merge, "verify-and-merge", None),
    ] {
        insert_test_wf_run(conn, id, workflow, "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?2, \
             lease_until = datetime('now', '+1 hour') WHERE id = ?1",
            rusqlite::params![id, parent],
        )
        .unwrap();
    }
    let holder = match place {
        GateIn::TicketRun => &own,
        GateIn::ChildRun => &child,
        GateIn::MergeRun => &merge,
    };
    insert_test_pushback_gate(
        conn,
        &format!("gate-{ticket}"),
        holder,
        1,
        "2026-01-01T00:00:00Z",
        "waiting",
        None,
        None,
        None,
    );
    let item = queue::insert_item(conn, repo_id, ticket);
    queue::edit_item(conn, &item, |item| {
        item.workflow_run_id = Some(own.clone());
        if place == GateIn::MergeRun {
            item.state = QueueState::Merging;
            item.merge_run_id = Some(merge.clone());
        } else {
            item.state = QueueState::Gated;
        }
    })
    .unwrap();
    holder.clone()
}

/// Queue two new tickets of `repo_id` as a live runner (this process) leaves them when no slot
/// is free: the first item `gated` with `run_id` as its run, the second `running` with a place in
/// the `agent` pool, which has one. Returns both item ids.
pub fn seed_full_queue(conn: &Connection, repo_id: &str, run_id: &str) -> (String, String) {
    use crate::queue::{self, runkon::item::AGENT_POOL};
    let (held, busy) = queue_two_tickets(conn, repo_id);
    queue::edit_item(conn, &held, |item| {
        item.state = queue::QueueState::Gated;
        item.workflow_run_id = Some(run_id.to_string());
    })
    .unwrap();
    queue::set_state(conn, &busy, queue::QueueState::Running, None).unwrap();
    queue::fill_pool(conn, &PoolKey::new(AGENT_POOL), &item_holder(&busy));
    queue::seed_runner(conn, std::process::id(), "test", chrono::Duration::hours(1));
    (held, busy)
}

/// Queue two new tickets of `repo_id` with two merges under way: the first item `merging` with
/// `run_id` as its `verify-and-merge` run, the second `merging` with no run recorded yet, and the
/// place in the pool they share. Returns both item ids.
pub fn seed_busy_merge_lane(conn: &Connection, repo_id: &str, run_id: &str) -> (String, String) {
    use crate::queue::{self, runkon::merge_pool};
    let (held, busy) = queue_two_tickets(conn, repo_id);
    queue::edit_item(conn, &held, |item| {
        item.state = queue::QueueState::Merging;
        item.merge_run_id = Some(run_id.to_string());
    })
    .unwrap();
    queue::set_state(conn, &busy, queue::QueueState::Merging, None).unwrap();
    let slug = queue::get_item(conn, &busy).unwrap().repo_slug;
    queue::fill_pool(conn, &merge_pool(&slug, "main"), &item_holder(&busy));
    // The run's own definition, which has to have the step that lets it give its place up.
    let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
    let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
        [run_id, &serde_json::to_string(&def).unwrap()],
    )
    .unwrap();
    (held, busy)
}

/// A queue item whose run is being started, as the holder of a place.
fn item_holder(item_id: &str) -> Holder {
    Holder::queue_item(item_id, "start")
}

fn queue_two_tickets(conn: &Connection, repo_id: &str) -> (String, String) {
    let config = crate::config::Config::default();
    let repo = crate::repo::RepoManager::new(conn, &config)
        .get_by_id(repo_id)
        .unwrap();
    let syncer = crate::tickets::TicketSyncer::new(conn);
    let tickets: Vec<_> = ["901", "902"]
        .iter()
        .map(|n| {
            syncer
                .upsert_tickets(repo_id, &[make_ticket(n, "queued")])
                .unwrap();
            syncer.get_by_source_id(repo_id, n).unwrap()
        })
        .collect();
    let items = crate::queue::add_items(conn, &repo, &tickets, "main", "ticket-to-pr")
        .unwrap()
        .added;
    (items[0].id.clone(), items[1].id.clone())
}

pub fn make_ticket(source_id: &str, title: &str) -> TicketInput {
    TicketInput {
        source_type: "github".to_string(),
        source_id: source_id.to_string(),
        title: title.to_string(),
        body: String::new(),
        state: "open".to_string(),
        labels: vec![],
        assignee: None,
        priority: None,
        url: String::new(),
        raw_json: None,
        label_details: vec![],
        blocked_by: vec![],
        children: vec![],
        parent: None,
        github_deps: None,
        issue_dates: None,
    }
}

/// A [`GithubDirectory`](crate::repo::GithubDirectory) that never runs `gh` (#4586): the owners
/// and repos it is given, or, when `failing` is set, `gh`'s error.
#[derive(Debug, Clone, Default)]
pub struct StubGithub {
    pub owners: crate::repo::GithubOwners,
    pub repos: Vec<crate::github::DiscoveredRepo>,
    /// The message of `gh`'s failure, for every call.
    pub failing: Option<String>,
}

impl StubGithub {
    /// A directory whose every call fails as `gh` with `message`.
    pub fn failing(message: &str) -> Self {
        StubGithub {
            failing: Some(message.to_string()),
            ..Self::default()
        }
    }

    fn fail(&self) -> crate::error::Result<()> {
        match &self.failing {
            Some(message) => Err(crate::error::ConductorError::GhCli(
                crate::error::SubprocessFailure::from_message("gh", message.clone()),
            )),
            None => Ok(()),
        }
    }
}

impl crate::repo::GithubDirectory for StubGithub {
    fn owners(&self) -> crate::error::Result<crate::repo::GithubOwners> {
        self.fail()?;
        Ok(self.owners.clone())
    }

    fn repos(
        &self,
        _owner: Option<&str>,
        limit: usize,
    ) -> crate::error::Result<Vec<crate::github::DiscoveredRepo>> {
        self.fail()?;
        Ok(self.repos.iter().take(limit).cloned().collect())
    }
}

/// A [`TicketFetch`](crate::tickets::TicketFetch) that never runs `gh`: GitHub sources return the
/// tickets given for their repo (`owner/name`), or none, and the repos given as failing fail. A
/// non-GitHub source returns none. It counts the fetches, and runs `during_fetch` inside each one
/// with the source's `owner/name`, so a test can hold a fetch open or probe the database then.
///
/// `Send + Sync`, so a server test can hand it to the API's ticket syncs.
///
/// The read of a GitHub source's closed issues goes through the real pager
/// ([`read_closed_issues`](crate::github::read_closed_issues)) with the pages given by
/// [`with_closed_page`](Self::with_closed_page) and [`failing_closed_page`](Self::failing_closed_page),
/// or one empty page when none is given.
#[derive(Default)]
pub struct StubTicketFetch {
    tickets: std::collections::HashMap<String, Vec<String>>,
    filed: std::collections::HashMap<(String, String), String>,
    failing: std::collections::HashMap<String, String>,
    closed_pages: std::collections::HashMap<String, Vec<ClosedPage>>,
    closed_since: std::sync::Mutex<Vec<chrono::DateTime<chrono::Utc>>>,
    closed_pages_read: std::sync::atomic::AtomicUsize,
    fetches: std::sync::atomic::AtomicUsize,
    #[allow(clippy::type_complexity)]
    during_fetch: Option<Box<dyn Fn(&str) + Send + Sync>>,
}

/// A page of [`StubTicketFetch`]'s closed issues: their nodes, or the error the page fails with.
type ClosedPage = std::result::Result<Vec<serde_json::Value>, String>;

/// The node of one closed issue as GitHub's GraphQL answers it in a page of
/// [`StubTicketFetch::with_closed_page`]: filed at `created_at`, closed at `closed_at` with the
/// `stateReason` `reason` (`None` for an old issue without one), labelled `labels`.
pub fn closed_issue_node(
    number: u64,
    created_at: &str,
    closed_at: &str,
    reason: Option<&str>,
    labels: &[&str],
) -> serde_json::Value {
    let labels: Vec<serde_json::Value> = labels
        .iter()
        .map(|l| serde_json::json!({ "name": l, "color": "ededed" }))
        .collect();
    serde_json::json!({
        "number": number,
        "title": format!("ticket {number}"),
        "body": "",
        "url": format!("https://github.com/o/r/issues/{number}"),
        "createdAt": created_at,
        "closedAt": closed_at,
        "stateReason": reason,
        "labels": { "nodes": labels },
        "assignees": { "nodes": [] },
    })
}

impl StubTicketFetch {
    /// `repo` (`owner/name`) has the open tickets `numbers`, each titled `ticket <n>`.
    pub fn with_tickets(mut self, repo: &str, numbers: &[&str]) -> Self {
        let numbers = numbers.iter().map(|n| n.to_string());
        self.tickets
            .entry(repo.to_string())
            .or_default()
            .extend(numbers);
        self
    }

    /// The open ticket `number` of `repo` (`owner/name`) was filed at `filed_at` (RFC 3339).
    pub fn filed(mut self, repo: &str, number: &str, filed_at: &str) -> Self {
        self.filed
            .insert((repo.to_string(), number.to_string()), filed_at.to_string());
        self
    }

    /// The read of the closed issues of `repo` (`owner/name`) has one page more, with `nodes`
    /// (see [`closed_issue_node`]).
    pub fn with_closed_page(mut self, repo: &str, nodes: Vec<serde_json::Value>) -> Self {
        self.closed_pages
            .entry(repo.to_string())
            .or_default()
            .push(Ok(nodes));
        self
    }

    /// The read of the closed issues of `repo` (`owner/name`) has one page more, which fails with
    /// `message`.
    pub fn failing_closed_page(mut self, repo: &str, message: &str) -> Self {
        self.closed_pages
            .entry(repo.to_string())
            .or_default()
            .push(Err(message.to_string()));
        self
    }

    /// The `since` of each read of closed issues, in order.
    pub fn closed_since(&self) -> Vec<chrono::DateTime<chrono::Utc>> {
        self.closed_since.lock().unwrap().clone()
    }

    /// How many pages of closed issues were asked for.
    pub fn closed_pages_read(&self) -> usize {
        self.closed_pages_read
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The fetch of `repo` (`owner/name`) fails with `message`.
    pub fn failing(mut self, repo: &str, message: &str) -> Self {
        self.failing.insert(repo.to_string(), message.to_string());
        self
    }

    /// Run `hook` inside each fetch, before it returns, with the source's `owner/name`.
    pub fn during_fetch(mut self, hook: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.during_fetch = Some(Box::new(hook));
        self
    }

    /// How many fetches were made.
    pub fn fetches(&self) -> usize {
        self.fetches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::tickets::TicketFetch for StubTicketFetch {
    fn token(&self, _config: &crate::config::Config, _repo_owner: &str) -> Option<String> {
        None
    }

    fn current_remote(
        &self,
        _conn: &Connection,
        repo: crate::tickets::RepoTarget<'_>,
        _token: Option<&str>,
    ) -> String {
        repo.remote_url.to_string()
    }

    fn fetch(
        &self,
        source: &crate::ticket_source::TicketSource,
        _token: Option<&str>,
    ) -> crate::error::Result<Vec<TicketInput>> {
        self.fetches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let crate::ticket_source::TicketSource::GitHub(cfg) = source else {
            return Ok(Vec::new());
        };
        let name = format!("{}/{}", cfg.owner, cfg.repo);
        if let Some(hook) = &self.during_fetch {
            hook(&name);
        }
        if let Some(message) = self.failing.get(&name) {
            return Err(crate::error::ConductorError::TicketSync(message.clone()));
        }
        let numbers = self
            .tickets
            .get(&name)
            .map(Vec::as_slice)
            .unwrap_or_default();
        Ok(numbers
            .iter()
            .map(|n| TicketInput {
                // As the open sync does: an open issue has no closing date.
                issue_dates: Some(crate::tickets::IssueDates {
                    filed_at: self.filed.get(&(name.clone(), n.clone())).cloned(),
                    closed_at: None,
                    closed_as: None,
                }),
                ..make_ticket(n, &format!("ticket {n}"))
            })
            .collect())
    }

    fn fetch_closed(
        &self,
        source: &crate::ticket_source::TicketSource,
        since: chrono::DateTime<chrono::Utc>,
        _token: Option<&str>,
    ) -> crate::error::Result<Vec<TicketInput>> {
        let crate::ticket_source::TicketSource::GitHub(cfg) = source else {
            return Ok(Vec::new());
        };
        self.closed_since.lock().unwrap().push(since);
        let name = format!("{}/{}", cfg.owner, cfg.repo);
        let empty = vec![Ok(Vec::new())];
        let pages = match self.closed_pages.get(&name) {
            Some(pages) if !pages.is_empty() => pages,
            _ => &empty,
        };
        crate::github::read_closed_issues(|after| {
            self.closed_pages_read
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let index: usize = after.map_or(0, |c| c.parse().unwrap());
            let nodes = pages[index]
                .clone()
                .map_err(crate::error::ConductorError::TicketSync)?;
            let more = index + 1 < pages.len();
            Ok(serde_json::json!({ "data": { "repository": { "issues": {
                "pageInfo": {
                    "hasNextPage": more,
                    "endCursor": more.then(|| (index + 1).to_string()),
                },
                "nodes": nodes,
            } } } }))
        })
    }
}

/// Build a `ProviderContext` for item-provider unit tests.
pub fn make_provider_ctx<'a>(
    conn: &'a rusqlite::Connection,
    config: &'a crate::config::Config,
) -> crate::workflow::item_provider::ProviderContext<'a> {
    crate::workflow::item_provider::ProviderContext { conn, config }
}

/// Create an agent run attached to worktree `w1` and return its id.
///
/// Used in tests that need a parent run id before creating workflow runs.
pub fn make_agent_parent_id(conn: &Connection) -> String {
    let agent_mgr = crate::agent::AgentManager::new(conn);
    agent_mgr
        .create_run(Some("w1"), "workflow", None)
        .unwrap()
        .id
}

/// Create a workflow run + foreach step and return the step id.
///
/// Suitable for tests that need a fan-out step to attach items to (e.g. dependency edge tests).
pub fn make_foreach_step(conn: &Connection) -> String {
    let parent_id = make_agent_parent_id(conn);
    let run = crate::workflow::create_workflow_run(
        conn,
        "test-wf",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();
    crate::workflow::insert_step(conn, &run.id, "foreach-step", "foreach", false, 0, 0).unwrap()
}

/// `setup_db()` + an agent_run `ar1` attached to worktree `w1`.
///
/// Provides everything in `setup_db()` plus:
/// - agent_run `ar1` (worktree `w1`, status `running`)
pub fn setup_db_with_agent_run() -> Connection {
    let conn = setup_db();
    insert_test_agent_run(&conn, "ar1", "w1");
    conn
}

/// A workflow step seeded by [`seed_step_with_agent_run`].
pub struct SeededStep {
    pub step_id: String,
    pub child_run_id: String,
    pub log_path: std::path::PathBuf,
}

/// Insert a step of `wf_run_id` linked to a new agent run whose log file holds `log`
/// and whose stored `result_text` is `stored_result`. The caller removes `log_path`.
/// Needs a worktree `w1` (see [`setup_db`]).
#[allow(clippy::too_many_arguments)]
pub fn seed_step_with_agent_run(
    conn: &Connection,
    wf_run_id: &str,
    step_name: &str,
    iteration: i64,
    status: crate::workflow::WorkflowStepStatus,
    step_error: Option<&str>,
    stored_result: Option<&str>,
    log: &str,
) -> SeededStep {
    let mgr = crate::agent::AgentManager::new(conn);
    let child = mgr.create_run(Some("w1"), "child", None).unwrap();
    let log_path = ensure_agent_log_dir().join(format!("test-seed-{}.log", child.id));
    std::fs::write(&log_path, log).unwrap();
    mgr.update_run_log_file(&child.id, log_path.to_str().unwrap())
        .unwrap();
    if stored_result.is_some() {
        mgr.update_run_completed(
            &child.id,
            None,
            stored_result,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    }
    let step_id =
        crate::workflow::insert_step(conn, wf_run_id, step_name, "actor", false, 0, iteration)
            .unwrap();
    crate::workflow::update_step_status_full(
        conn,
        &step_id,
        status,
        Some(&child.id),
        None,
        None,
        None,
        None,
        None,
        step_error,
    )
    .unwrap();
    SeededStep {
        step_id,
        child_run_id: child.id,
        log_path,
    }
}

/// Returns the agent log dir, creating it if necessary.
pub fn ensure_agent_log_dir() -> std::path::PathBuf {
    let dir = crate::config::agent_log_dir();
    std::fs::create_dir_all(&dir).ok();
    dir
}

/// A Claude session's permission request, made as the session hook makes it (#4802): a
/// SessionStart of session `session_id` in the worktree at `cwd`, then a PermissionRequest for
/// `Bash` received at `since`. Returns the session's agent run ID and the feedback request's ID.
pub fn make_session_permission_request(
    conn: &Connection,
    session_id: &str,
    cwd: &str,
    since: &str,
) -> (String, String) {
    use crate::session::hook::{apply_hook_event, HookEnv, HookEvent, HookOutcome};
    let hook = |name: &str, extra: serde_json::Value, at: &str| {
        let mut v = serde_json::json!({
            "hook_event_name": name,
            "session_id": session_id,
            "cwd": cwd,
        });
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        let env = HookEnv {
            attended: true,
            claude_pid: None,
            tmux_pane: None,
        };
        match apply_hook_event(conn, &HookEvent::from_payload(&v, env, at.to_string())).unwrap() {
            HookOutcome::Applied { run_id } => run_id,
            HookOutcome::Ignored(why) => panic!("the hook ignored {name}: {why}"),
        }
    };
    hook(
        "SessionStart",
        serde_json::json!({"source": "startup"}),
        since,
    );
    let run_id = hook(
        "PermissionRequest",
        serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "rm -rf x"}}),
        since,
    );
    let feedback_id = conn
        .query_row(
            "SELECT id FROM feedback_requests WHERE run_id = ?1 AND status = 'pending'",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap();
    (run_id, feedback_id)
}

/// Make the existing agent run `run_id` a Claude session waiting for a permission: its runtime
/// becomes `interactive` and its status `waiting_for_feedback`, and a pending `feedback_requests`
/// row asks `prompt` at `at`, with the columns the session hook writes. Returns the request's id.
/// For tests that seed runs by hand, where [`make_session_permission_request`] would need a
/// worktree path.
pub fn insert_pending_request(conn: &Connection, run_id: &str, prompt: &str, at: &str) -> String {
    conn.execute(
        "UPDATE agent_runs SET runtime = ?2, status = 'waiting_for_feedback' WHERE id = ?1",
        rusqlite::params![run_id, crate::agent::INTERACTIVE_RUNTIME],
    )
    .unwrap();
    let id = crate::new_id();
    conn.execute(
        "INSERT INTO feedback_requests (id, run_id, prompt, status, created_at, feedback_type) \
         VALUES (?1, ?2, ?3, 'pending', ?4, 'text')",
        rusqlite::params![id, run_id, prompt, at],
    )
    .unwrap();
    id
}

/// A pending `feedback_requests` row on the headless agent run `run_id`, as an agent's question
/// from before 0.56.0 left it: the run is `waiting_for_feedback`, its runtime unchanged. Returns
/// the request's id.
pub fn insert_pre_upgrade_question(
    conn: &Connection,
    run_id: &str,
    prompt: &str,
    at: &str,
) -> String {
    conn.execute(
        "UPDATE agent_runs SET status = 'waiting_for_feedback' WHERE id = ?1",
        [run_id],
    )
    .unwrap();
    let id = crate::new_id();
    conn.execute(
        "INSERT INTO feedback_requests (id, run_id, prompt, status, created_at, feedback_type) \
         VALUES (?1, ?2, ?3, 'pending', ?4, 'text')",
        rusqlite::params![id, run_id, prompt, at],
    )
    .unwrap();
    id
}

/// Create `<home>/conductor.db` with repo `r1`/`hook-repo` and an active
/// worktree `w1`/`hook-wt` at `/tmp/ws/hook-wt` (session-hook test fixture).
pub fn seed_hook_db(home: &std::path::Path) -> Connection {
    let conn = open_test_db_file(&home.join("conductor.db"));
    insert_test_repo(&conn, "r1", "hook-repo", "/tmp/hook-repo");
    insert_test_worktree(&conn, "w1", "r1", "hook-wt", "/tmp/ws/hook-wt");
    conn
}

/// Write a minimal `verify-and-merge` definition under `dir`, with or without the `sign_off`
/// input (templates older than 1.5.0 lack it), so queue tests can load it.
pub fn write_merge_def(dir: &std::path::Path, with_sign_off: bool) {
    write_merge_def_with_inputs(
        dir,
        if with_sign_off {
            "sign_off default = \"false\""
        } else {
            "confirm boolean"
        },
    );
}

/// [`write_merge_def`] with both `sign_off` and `ask_sign_off`, as templates since 1.9.0 have.
pub fn write_merge_def_that_asks(dir: &std::path::Path) {
    write_merge_def_with_inputs(
        dir,
        "sign_off default = \"false\"\n    ask_sign_off default = \"false\"",
    );
}

fn write_merge_def_with_inputs(dir: &std::path::Path, input: &str) {
    let wf_dir = dir.join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("verify-and-merge.wf"),
        format!(
            "workflow verify-and-merge {{\n  meta {{\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    {input}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
        ),
    )
    .unwrap();
}

/// `git init` in `dir` and add an `origin` remote pointing at `url`.
pub fn checkout_with_origin(dir: &Path, url: &str) {
    git_fixture(dir, &["init", "-q"]);
    git_fixture(dir, &["remote", "add", "origin", url]);
}

/// Build `<root>/<name>.git`, a bare repo cloned from a one-commit seed work tree
/// at `<root>/seed`. Returns the bare repo's path.
pub fn bare_remote_with_commit(root: &Path, name: &str) -> String {
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git_fixture(&seed, &["init", "-q"]);
    git_fixture(&seed, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let bare = root.join(format!("{name}.git"));
    let bare_str = bare.to_string_lossy().to_string();
    git_fixture(root, &["clone", "-q", "--bare", "seed", &bare_str]);
    bare_str
}

/// A checkout at `<root>/checkout` that lags its bare origin `<root>/origin.git` (#3979): the
/// checkout's `main` pins pipeline base `0.32.0` and has a `qualify-ticket-comment` without the
/// `queue_blockers` input; a later commit on origin (pushed from `<root>/other`) pins `0.33.1`
/// and adds the input. The checkout also tracks `notes.txt`, for a test to dirty. Returns the
/// checkout's path.
pub fn lagging_checkout(root: &Path) -> PathBuf {
    let def = |blockers: &str| {
        format!(
            "workflow qualify-ticket-comment {{\n  meta {{\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"ticket\"]\n  }}\n  inputs {{\n    \
             ticket_id required{blockers}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
        )
    };
    let def_path = ".conductor/workflows/qualify-ticket-comment.wf";
    let bare = bare_remote_with_commit(root, "origin");
    git_fixture(root, &["clone", "-q", &bare, "checkout"]);
    let checkout = root.join("checkout");
    write_fixture(&checkout, ".conductor/pipeline.toml", "base = \"0.32.0\"\n");
    write_fixture(&checkout, def_path, def(""));
    write_fixture(&checkout, "notes.txt", "notes\n");
    git_fixture(&checkout, &["add", "-A"]);
    git_fixture(&checkout, &["commit", "-q", "-m", "pin 0.32.0"]);
    git_fixture(&checkout, &["push", "-q", "origin", "HEAD:main"]);

    git_fixture(root, &["clone", "-q", &bare, "other"]);
    let other = root.join("other");
    write_fixture(&other, ".conductor/pipeline.toml", "base = \"0.33.1\"\n");
    write_fixture(&other, def_path, def("\n    queue_blockers default = \"\""));
    git_fixture(&other, &["add", "-A"]);
    git_fixture(&other, &["commit", "-q", "-m", "pin 0.33.1"]);
    git_fixture(&other, &["push", "-q", "origin", "HEAD:main"]);
    checkout
}

/// The commit `rev` names in the repo at `dir`.
pub fn git_rev(dir: &Path, rev: &str) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", rev])
        .output()
        .unwrap();
    assert!(out.status.success(), "git rev-parse {rev}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The worktree repo-layer scenarios (#3568), shared by every artifact loader. `write` puts
/// one artifact whose content is the given marker under `<root>/.conductor/<subdir>`, and
/// `load(worktree, checkout, base)` returns the marker of the copy a lookup finds.
///
/// A worktree with its own `.conductor/` but no copy falls through to the base, past a stale
/// checkout copy; one without `.conductor/` still finds the checkout's copy.
pub fn assert_worktree_layer_order(
    subdir: &str,
    write: impl Fn(&Path, &str),
    load: impl Fn(&Path, &Path, &Path) -> String,
) {
    let tree = |marker: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor").join(subdir)).unwrap();
        if let Some(m) = marker {
            write(dir.path(), m);
        }
        dir
    };

    let (checkout, wt, base) = (tree(Some("stale")), tree(None), tree(Some("base")));
    assert_eq!(
        load(wt.path(), checkout.path(), base.path()),
        "base",
        "the base copy must win over a stale checkout copy"
    );

    let bare_wt = tempfile::tempdir().unwrap();
    assert_eq!(
        load(bare_wt.path(), checkout.path(), base.path()),
        "stale",
        "a worktree without .conductor/ still finds the checkout's copy"
    );
}

/// Registers a private repo `secret-app` (acme/secret-app) and a public one `open-lib`
/// (devco/open-lib), and returns a visibility source that says so.
pub fn register_private_and_public(
    conn: &Connection,
    config: &crate::config::Config,
) -> crate::private_names::FixedVisibility {
    use crate::private_names::{FixedVisibility, RepoVisibility};
    let mgr = crate::repo::RepoManager::new(conn, config);
    mgr.register(
        "secret-app",
        "/tmp/secret-app",
        "git@github.com:acme/secret-app.git",
        None,
    )
    .expect("register private repo");
    mgr.register(
        "open-lib",
        "/tmp/open-lib",
        "https://github.com/devco/open-lib",
        None,
    )
    .expect("register public repo");
    FixedVisibility::default()
        .with("acme/secret-app", RepoVisibility::Private)
        .with("devco/open-lib", RepoVisibility::Public)
}

/// `conductor-base`'s [`isolate_conductor_home`](conductor_base::test_helpers::isolate_conductor_home),
/// which points `CONDUCTOR_HOME` and `TMPDIR` at temp folders of this process, so that tests never
/// touch the real `~/.conductor` (#3172). Xcode's real DerivedData folder is turned off as well,
/// whatever `CONDUCTOR_HOME` is (#4333).
///
/// Call from a `#[ctor::ctor]` in every test binary (use [`isolate_test_home!`]).
pub fn isolate_conductor_home() {
    crate::worktree::derived_data::turn_off_default_dir();
    conductor_base::test_helpers::isolate_conductor_home();
}

/// Install the `CONDUCTOR_HOME` isolation hook (ctor + dtor) in a test binary.
/// Requires the `test-helpers` feature of `conductor-core`.
#[macro_export]
macro_rules! isolate_test_home {
    () => {
        mod test_home_init {
            #[$crate::test_helpers::__ctor::ctor(crate_path = $crate::test_helpers::__ctor)]
            fn init() {
                $crate::test_helpers::isolate_conductor_home();
            }

            #[$crate::test_helpers::__ctor::dtor(crate_path = $crate::test_helpers::__ctor)]
            fn fini() {
                $crate::test_helpers::cleanup_isolated_conductor_home();
            }
        }
    };
}

#[cfg(test)]
mod isolate_home_tests {
    use std::path::PathBuf;

    /// The ctor hook ran for this test binary: `CONDUCTOR_HOME` is set, is not
    /// the real home, and exists on disk.
    #[test]
    fn hook_sets_isolated_home() {
        let home = PathBuf::from(std::env::var_os("CONDUCTOR_HOME").expect("CONDUCTOR_HOME set"));
        assert_ne!(
            Some(home.clone()),
            dirs::home_dir().map(|h| h.join(".conductor"))
        );
        assert!(home.is_dir());
    }

    /// The ctor hook removes an inherited `CONDUCTOR_DB_PATH`, also when `CONDUCTOR_HOME` is
    /// already isolated. Checked in a child process that runs only this test, because other
    /// tests in this process set the variable.
    #[test]
    fn hook_clears_inherited_db_path() {
        const CHILD: &str = "CONDUCTOR_TEST_DB_PATH_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(std::env::var_os("CONDUCTOR_DB_PATH"), None);
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_helpers::isolate_home_tests::hook_clears_inherited_db_path",
            ])
            .env(CHILD, "1")
            .env("CONDUCTOR_DB_PATH", "/nonexistent/inherited.db")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    fn schema_dump(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        rows
    }

    /// The template comes from `conductor-base`'s stand-in for [`db`]: its steps must make the
    /// schema that the real ones make.
    #[test]
    fn template_matches_fresh_migration() {
        let fresh = Connection::open_in_memory().unwrap();
        db::migrations::run(&fresh).unwrap();
        let copy = create_test_conn();
        assert_eq!(schema_dump(&copy), schema_dump(&fresh));
        let version: i64 = copy
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, db::migrations::LATEST_SCHEMA_VERSION as i64);
    }
}
