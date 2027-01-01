use chrono::Duration;
use serde_json::json;

use super::*;
use crate::queue::{edit_item, insert_item, park_item, seed_runner, set_state, ParkedFrom};
use crate::test_helpers::{
    create_test_conn, insert_test_repo, insert_test_wf_run, insert_test_wf_step,
    insert_test_worktree, t0,
};

/// The definition of a workflow whose only step is `body`.
fn definition(body: &str) -> String {
    let source = format!(
        "workflow wf {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n  {body}\n}}\n"
    );
    let def = crate::workflow::parse_workflow_str(&source, "<test>").unwrap();
    serde_json::to_string(&def).unwrap()
}

/// A run `id` with `status` in the worktree `w1`, with a failed step `verify`.
fn add_run(conn: &Connection, id: &str, status: &str) {
    insert_test_wf_run(conn, id, "wf", status, None);
    let at = "2026-01-01T00:00:01Z";
    let step = format!("{id}-verify");
    insert_test_wf_step(
        conn, &step, id, "verify", "script", "failed", 0, at, None, None,
    );
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = 'w1', repo_id = 'r1', definition_snapshot = ?2 \
         WHERE id = ?1",
        [id, &definition("script verify { run = \"verify.sh\" }")],
    )
    .unwrap();
}

/// A database with the run `run1`, as `status`.
fn with_run(status: &str) -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent");
    insert_test_worktree(&conn, "w1", "r1", "one", "/nonexistent/one");
    add_run(&conn, "run1", status);
    conn
}

/// Change the run `run1` with the SQL `set`.
fn set(conn: &Connection, set: &str) {
    let sql = format!("UPDATE workflow_runs SET {set} WHERE id = 'run1'");
    assert_eq!(conn.execute(&sql, []).unwrap(), 1);
}

fn no_probe() -> Config {
    let mut config = Config::default();
    config.usage.probe = false;
    config
}

fn resume(
    conn: &Connection,
    run_id: &str,
    options: &ResumeOptions,
) -> std::result::Result<ResumedRun, ResumeError> {
    resume_run_at(conn, &no_probe(), run_id, options, t0())
}

/// What the caller is told to start.
fn allowed(conn: &Connection, run_id: &str, options: &ResumeOptions) -> ResumeStart {
    match resume(conn, run_id, options).unwrap() {
        ResumedRun::Caller(start) => *start,
        other => panic!("not the caller's to resume: {other:?}"),
    }
}

/// The reason and the words of the refusal, which left the run `run1` as it was.
fn refused(conn: &Connection, run_id: &str, options: &ResumeOptions) -> (ResumeRefusal, String) {
    let before = run_status(conn);
    let refusal = match resume(conn, run_id, options).unwrap_err() {
        ResumeError::Refused { reason, message } => (reason, message),
        ResumeError::Failed(e) => panic!("not a refusal: {e}"),
    };
    assert_eq!(run_status(conn), before);
    refusal
}

fn run_status(conn: &Connection) -> WorkflowRunStatus {
    get_workflow_run(conn, "run1")
        .unwrap()
        .unwrap()
        .status
        .clone()
}

fn plain() -> ResumeOptions {
    ResumeOptions::default()
}

fn from_step(step: &str) -> ResumeOptions {
    ResumeOptions {
        step: Some(step.into()),
        ..plain()
    }
}

#[test]
fn a_failed_or_stopped_run_is_the_callers_to_resume_with_what_was_asked() {
    for status in ["failed", "stopped", "needs_resume"] {
        let conn = with_run(status);
        let start = allowed(&conn, "run1", &plain());
        assert_eq!(start.run_id, "run1", "{status}");
        assert_eq!(start.options, plain());
        // No agent runs, so the usage check lets it through; its decision goes with the start.
        assert!(matches!(start.usage_admission, UsageAdmission::Admitted(_)));
    }

    let conn = with_run("failed");
    let start = allowed(&conn, "run1", &from_step("verify"));
    assert_eq!(start.options.step.as_deref(), Some("verify"));
    let options = ResumeOptions {
        model: Some("opus".into()),
        runtime: Some("claude".into()),
        restart: true,
        ..plain()
    };
    let start = allowed(&conn, "run1", &options);
    assert_eq!(start.options.model.as_deref(), Some("opus"));
    assert_eq!(start.options.runtime.as_deref(), Some("claude"));
    assert!(start.options.restart);
}

#[test]
fn a_running_run_is_resumed_only_when_its_engine_is_gone() {
    let conn = with_run("running");
    let lease = |secs: i64| (t0() + Duration::seconds(secs)).format("%Y-%m-%d %H:%M:%S");
    let ran_out = format!("owner_token = 'engine', lease_until = '{}'", lease(-60));
    set(&conn, &ran_out);
    assert_eq!(allowed(&conn, "run1", &plain()).run_id, "run1");

    for held in [
        // A live engine.
        format!("owner_token = 'engine', lease_until = '{}'", lease(60)),
        // Just started or resumed, and not taken by its engine yet.
        format!("owner_token = NULL, lease_until = '{}'", lease(60)),
        "owner_token = NULL, lease_until = NULL".to_string(),
    ] {
        set(&conn, &held);
        let (reason, message) = refused(&conn, "run1", &plain());
        assert_eq!(reason, ResumeRefusal::Held, "{held}");
        assert!(message.contains("already running"), "{message}");
    }
}

#[test]
fn a_waiting_run_that_a_live_engine_holds_is_refused() {
    let conn = with_run("waiting");
    set(
        &conn,
        "owner_token = 'engine', lease_until = datetime('now', '+60 seconds')",
    );
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::Held);
    assert!(message.contains("it is waiting"), "{message}");
}

#[test]
fn an_ended_a_cancelling_and_a_dismissed_run_are_refused() {
    for (status, reason, says) in [
        ("completed", ResumeRefusal::Final, "a completed"),
        ("cancelled", ResumeRefusal::Final, "a cancelled"),
        (
            "cancelling",
            ResumeRefusal::BeingCancelled,
            "being cancelled",
        ),
    ] {
        let conn = with_run(status);
        let (refused_as, message) = refused(&conn, "run1", &plain());
        assert_eq!(refused_as, reason, "{status}");
        assert!(message.contains(says), "{message}");
    }

    // Before the usage check, which would fail to read this definition.
    let conn = with_run("failed");
    set(&conn, "dismissed = 1, definition_snapshot = 'no JSON'");
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::Dismissed);
    assert!(message.contains("--undo"), "{message}");
}

#[test]
fn a_run_that_could_only_fail_again_is_refused() {
    let conn = with_run("failed");
    let (reason, message) = refused(&conn, "run1", &from_step("nope"));
    assert_eq!(reason, ResumeRefusal::StepNotFound);
    assert_eq!(message, "Step 'nope' not found in workflow run 'run1'");

    let both = ResumeOptions {
        restart: true,
        ..from_step("verify")
    };
    let (reason, message) = refused(&conn, "run1", &both);
    assert_eq!(reason, ResumeRefusal::RestartWithStep);
    assert!(message.contains("--restart and --from-step together"));

    set(&conn, "definition_snapshot = NULL");
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::NoSnapshot);
    assert!(message.contains("no definition snapshot"), "{message}");

    set(&conn, "worktree_id = NULL, repo_id = NULL");
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::NoTarget);
    assert!(message.contains("ephemeral"), "{message}");
}

#[test]
fn a_missing_run_and_a_broken_definition_are_errors() {
    let conn = with_run("failed");
    let error = resume(&conn, "nope", &plain()).unwrap_err();
    assert!(
        matches!(
            &error,
            ResumeError::Failed(ConductorError::WorkflowRunNotFound { id }) if id == "nope"
        ),
        "{error}"
    );

    set(&conn, "definition_snapshot = 'no JSON'");
    let error = resume(&conn, "run1", &plain()).unwrap_err();
    assert!(matches!(&error, ResumeError::Failed(_)), "{error:?}");
    assert!(
        error.to_string().contains("Failed to deserialize"),
        "{error}"
    );
}

/// The refusal keeps its numbers, which the API answers with.
#[test]
fn a_run_that_does_not_fit_in_the_usage_window_is_refused_unless_forced() {
    let conn = with_run("failed");
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?1",
        [definition("call developer")],
    )
    .unwrap();
    let now = t0();
    let resets = (now + Duration::days(3)).timestamp();
    let reading = crate::usage::parse_rate_limit_event(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "allowed",
            "unifiedWindows": {"seven_day": {"utilization": 0.99, "resetsAt": resets}},
        },
    }))
    .unwrap();
    crate::usage::record_reading(&conn, None, &reading, now).unwrap();

    let error = resume_run_at(&conn, &no_probe(), "run1", &plain(), now).unwrap_err();
    let ResumeError::Failed(ConductorError::UsageAdmissionRefused(decision)) = error else {
        panic!("not refused for the usage: {error}");
    };
    assert!(!decision.admitted);

    let force = ResumeOptions {
        force: true,
        ..plain()
    };
    let start = match resume_run_at(&conn, &no_probe(), "run1", &force, now).unwrap() {
        ResumedRun::Caller(start) => start,
        other => panic!("not the caller's to resume: {other:?}"),
    };
    match start.usage_admission {
        UsageAdmission::Admitted(decision) => assert!(decision.forced),
        other => panic!("the forced start has no decision: {other:?}"),
    }
}

#[test]
fn a_child_run_resumes_the_root_of_its_tree() {
    let conn = with_run("failed");
    add_run(&conn, "child", "failed");
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child'",
        [],
    )
    .unwrap();
    assert_eq!(allowed(&conn, "child", &plain()).run_id, "run1");

    set(&conn, "status = 'completed'");
    let (reason, _) = refused(&conn, "child", &plain());
    assert_eq!(reason, ResumeRefusal::Final);
}

/// Mark the run `id` as refused on purpose (#4077), as post-verification.sh's stop leaves it.
fn refuse_run(conn: &Connection, id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET status = 'stopped', error = 'refused: QA merges release PRs' \
         WHERE id = ?1",
        [id],
    )
    .unwrap();
}

#[test]
fn a_refused_run_is_refused_with_its_reason_even_on_restart() {
    let conn = with_run("stopped");
    refuse_run(&conn, "run1");
    let restart = ResumeOptions {
        restart: true,
        ..plain()
    };
    for options in [plain(), from_step("verify"), restart] {
        let (reason, message) = refused(&conn, "run1", &options);
        assert_eq!(reason, ResumeRefusal::Refused);
        assert!(
            message.contains("refused on purpose: QA merges release PRs"),
            "{message}"
        );
    }
}

#[test]
fn a_refused_root_is_refused_when_resumed_by_its_childs_id() {
    let conn = with_run("stopped");
    add_run(&conn, "child", "stopped");
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child'",
        [],
    )
    .unwrap();
    refuse_run(&conn, "run1");
    let (reason, message) = refused(&conn, "child", &plain());
    assert_eq!(reason, ResumeRefusal::Refused);
    assert!(message.contains("QA merges release PRs"), "{message}");
}

#[test]
fn another_stopped_run_still_resumes() {
    let conn = with_run("stopped");
    set(&conn, "error = 'not merged: verification failed: x'");
    assert_eq!(allowed(&conn, "run1", &plain()).run_id, "run1");
}

/// [`with_run`] with `run1` as a stopped `prepare-merge`, and the item of ticket 1 of `alpha`
/// preparing in its worktree with the newer `prepare-merge` `run2` (#4799). Returns the item.
fn replaced() -> (Connection, String) {
    let conn = with_run("stopped");
    set(&conn, "workflow_name = 'prepare-merge', error = 'stopped'");
    add_run(&conn, "run2", "running");
    conn.execute(
        "UPDATE workflow_runs SET workflow_name = 'prepare-merge', \
         started_at = '2026-01-01T01:00:00Z' WHERE id = 'run2'",
        [],
    )
    .unwrap();
    let id = insert_item(&conn, "r1", "1");
    edit_item(&conn, &id, |item| {
        item.state = QueueState::Preparing;
        item.worktree_id = Some("w1".into());
        item.prepare_run_id = Some("run2".into());
    })
    .unwrap();
    (conn, id)
}

/// `run1`'s status, error and end.
fn run_as_it_is(conn: &Connection) -> (WorkflowRunStatus, Option<String>, Option<String>) {
    let run = get_workflow_run(conn, "run1").unwrap().unwrap();
    (run.status.clone(), run.error.clone(), run.ended_at.clone())
}

const REPLACED: &str =
    "Cannot resume workflow run run1: run run2 of queue item alpha#1 replaced it.";

#[test]
fn a_replaced_run_is_refused_plain_from_a_step_on_restart_and_forced() {
    let (conn, id) = replaced();
    let restart = ResumeOptions {
        restart: true,
        ..plain()
    };
    let force = ResumeOptions {
        force: true,
        ..plain()
    };
    let run_before = run_as_it_is(&conn);
    let item_before = get_item(&conn, &id).unwrap();
    for options in [plain(), from_step("verify"), restart, force] {
        let (reason, message) = refused(&conn, "run1", &options);
        assert_eq!(reason, ResumeRefusal::Replaced, "{options:?}");
        assert_eq!(message, REPLACED, "{options:?}");
        assert_eq!(run_as_it_is(&conn), run_before, "{options:?}");
        assert_eq!(get_item(&conn, &id).unwrap(), item_before, "{options:?}");
    }
}

#[test]
fn a_child_of_a_replaced_run_is_refused() {
    let (conn, _) = replaced();
    add_run(&conn, "child", "failed");
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child'",
        [],
    )
    .unwrap();
    let (reason, message) = refused(&conn, "child", &plain());
    assert_eq!(reason, ResumeRefusal::Replaced);
    assert_eq!(message, REPLACED);
}

#[test]
fn a_stopped_review_pr_in_a_queue_items_worktree_still_resumes() {
    let (conn, _) = replaced();
    set(&conn, "workflow_name = 'review-pr'");
    assert_eq!(allowed(&conn, "run1", &plain()).run_id, "run1");
}

/// [`with_run`], as the failed run of a queue item that failed too. Returns the item.
fn queued() -> (Connection, String) {
    let conn = with_run("failed");
    let id = insert_item(&conn, "r1", "1");
    park_item(&conn, &id, "it failed", ParkedFrom::Run, None, None, None).unwrap();
    edit_item(&conn, &id, |item| {
        item.workflow_run_id = Some("run1".into());
        item.worktree_id = Some("w1".into());
    })
    .unwrap();
    (conn, id)
}

#[test]
fn the_queue_runner_resumes_the_run_of_a_failed_item() {
    for (options, live) in [(plain(), false), (from_step("verify"), true)] {
        let (conn, id) = queued();
        if live {
            seed_runner(&conn, std::process::id(), "test", Duration::hours(1));
        }
        match resume(&conn, "run1", &options).unwrap() {
            ResumedRun::Runner { item, runner_live } => {
                assert_eq!(item, "alpha#1");
                assert_eq!(runner_live, live);
            }
            other => panic!("not the runner's to resume: {other:?}"),
        }
        let item = get_item(&conn, &id).unwrap();
        assert_ne!(item.state, QueueState::Parked);
        assert_eq!(item.workflow_run_id.as_deref(), Some("run1"));
        assert_eq!(item.resume_from_step.as_deref(), Some("verify"));
        assert_eq!(run_status(&conn), WorkflowRunStatus::Failed);
    }
    let message = resumed_by_runner("alpha#1", false);
    assert!(message.contains("conductor queue run"), "{message}");
    assert!(!resumed_by_runner("alpha#1", true).contains("conductor queue run"));
}

#[test]
fn the_queue_runner_resumes_the_run_of_a_failed_item_that_replaced_an_older_one() {
    let (conn, id) = queued();
    let workflow = get_item(&conn, &id).unwrap().workflow;
    add_run(&conn, "run0", "failed");
    conn.execute(
        "UPDATE workflow_runs SET workflow_name = ?1, started_at = '2025-12-31T23:00:00Z' \
         WHERE id = 'run0'",
        [&workflow],
    )
    .unwrap();
    set(&conn, &format!("workflow_name = '{workflow}'"));
    let replaced_by = get_workflow_run(&conn, "run0")
        .unwrap()
        .unwrap()
        .replaced_by;
    assert_eq!(replaced_by.map(|r| r.run_id).as_deref(), Some("run1"));

    match resume(&conn, "run1", &plain()).unwrap() {
        ResumedRun::Runner { item, .. } => assert_eq!(item, "alpha#1"),
        other => panic!("not the runner's to resume: {other:?}"),
    }
    let item = get_item(&conn, &id).unwrap();
    assert_ne!(item.state, QueueState::Parked);
    assert_eq!(item.workflow_run_id.as_deref(), Some("run1"));
}

#[test]
fn a_queue_items_refused_run_is_refused_with_its_reason() {
    let (conn, id) = queued();
    refuse_run(&conn, "run1");
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::Refused);
    assert!(message.contains("QA merges release PRs"), "{message}");
    assert_eq!(get_item(&conn, &id).unwrap().state, QueueState::Parked);
}

#[test]
fn a_queued_run_is_resumed_by_the_queues_rules_only() {
    let refused_for_queue = |conn: &Connection, options: &ResumeOptions, says: &str| {
        let (reason, message) = refused(conn, "run1", options);
        assert_eq!(reason, ResumeRefusal::Queued);
        assert!(message.contains(says), "{message}");
        assert!(message.contains("queue item alpha#1"), "{message}");
        let retry = "conductor queue retry alpha#1";
        assert!(message.contains(retry), "{message}");
    };
    let (conn, id) = queued();
    let model = ResumeOptions {
        model: Some("opus".into()),
        ..plain()
    };
    let restart = ResumeOptions {
        restart: true,
        ..plain()
    };
    let force = ResumeOptions {
        force: true,
        ..plain()
    };
    for options in [model, restart, force] {
        refused_for_queue(&conn, &options, "takes no model");
    }
    refused_for_queue(&conn, &from_step("nope"), "step 'nope' not found");
    assert_eq!(get_item(&conn, &id).unwrap().state, QueueState::Parked);

    set_state(&conn, &id, QueueState::Running, None).unwrap();
    refused_for_queue(&conn, &plain(), "while the item is failed");
}

/// The item of [`queued`], running, whose run waits for a usage reset with the waiter `pid`.
/// Returns the item and the reset as the refusal shows it.
fn waiting_for_reset(pid: Option<u32>) -> (Connection, String, String) {
    let (conn, id) = queued();
    set_state(&conn, &id, QueueState::Running, None).unwrap();
    let reset = t0() + Duration::hours(2);
    conn.execute(
        "UPDATE workflow_runs SET resume_after = ?1, resume_waiter_pid = ?2 WHERE id = 'run1'",
        rusqlite::params![reset.to_rfc3339(), pid],
    )
    .unwrap();
    (conn, id, crate::usage::admission::local_time(&reset))
}

#[test]
fn a_queued_run_that_waits_for_a_usage_reset_is_refused_with_the_reset_and_the_way_around() {
    let by_itself = "It resumes by itself after";
    for pid in [Some(std::process::id()), None] {
        let (conn, _, reset) = waiting_for_reset(pid);
        add_run(&conn, "child", "failed");
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'child'",
            [],
        )
        .unwrap();
        // The commands name the root, also when its child was asked for.
        for run in ["run1", "child"] {
            let (reason, message) = refused(&conn, run, &plain());
            assert_eq!(reason, ResumeRefusal::Queued);
            for says in [
                "queue item alpha#1",
                reset.as_str(),
                "`conductor workflow cancel run1`",
                "`conductor queue retry alpha#1 --from-step verify`",
            ] {
                assert!(message.contains(says), "{says}: {message}");
            }
            assert_eq!(message.contains(by_itself), pid.is_some(), "{message}");
            assert_eq!(
                message.contains("nothing resumes the run by itself"),
                pid.is_none(),
                "{message}"
            );
        }
    }
}

#[test]
fn a_merge_run_that_waits_for_a_usage_reset_is_refused_with_a_retry_that_runs_it_again() {
    let (conn, id, reset) = waiting_for_reset(None);
    edit_item(&conn, &id, |item| {
        item.state = QueueState::Merging;
        item.workflow_run_id = Some("ticket-run".into());
        item.merge_run_id = Some("run1".into());
    })
    .unwrap();
    let (reason, message) = refused(&conn, "run1", &plain());
    assert_eq!(reason, ResumeRefusal::Queued);
    for says in [
        reset.as_str(),
        "`conductor workflow cancel run1`",
        "`conductor queue retry alpha#1`",
        "runs the merge again",
    ] {
        assert!(message.contains(says), "{says}: {message}");
    }
    assert!(!message.contains("--from-step"), "{message}");
}

#[test]
fn the_other_refusals_of_a_queued_run_dont_offer_to_cancel_it() {
    let (conn, _, _) = waiting_for_reset(None);
    let force = ResumeOptions {
        force: true,
        ..plain()
    };
    let (_, message) = refused(&conn, "run1", &force);
    assert!(message.contains("takes no model"), "{message}");
    assert!(!message.contains("workflow cancel"), "{message}");

    // No reset is recorded.
    set(&conn, "resume_after = NULL");
    let (_, message) = refused(&conn, "run1", &plain());
    assert!(message.contains("while the item is failed"), "{message}");
    assert!(!message.contains("workflow cancel"), "{message}");
}

#[test]
fn a_cancel_ends_a_run_that_nothing_holds_and_leaves_one_an_engine_holds() {
    let conn = with_run("running");
    set(
        &conn,
        "owner_token = 'engine', lease_until = datetime('now', '+60 seconds')",
    );
    cancel_through_ops(&conn, "run1", "enough").unwrap();
    assert_eq!(run_status(&conn), WorkflowRunStatus::Cancelling);

    set(&conn, "lease_until = datetime('now', '-60 seconds')");
    cancel_through_ops(&conn, "run1", "enough").unwrap();
    assert_eq!(run_status(&conn), WorkflowRunStatus::Cancelled);
    let run = get_workflow_run(&conn, "run1").unwrap().unwrap();
    assert_eq!(run.error.as_deref(), Some("enough"));

    assert!(cancel_through_ops(&conn, "run1", "again").is_err());
}

#[test]
fn a_runner_resume_gives_the_message_for_the_person_instead_of_a_start() {
    let runner = ResumedRun::Runner {
        item: "repo#7".into(),
        runner_live: false,
    };
    let message = runner.into_caller().unwrap_err();
    assert_eq!(message, resumed_by_runner("repo#7", false));
    assert!(message.contains("repo#7"));

    let conn = with_run("failed");
    let resumed = resume(&conn, "run1", &plain()).unwrap();
    assert_eq!(resumed.into_caller().unwrap().run_id, "run1");
}

/// A run tree for [`tree_hold`]: the root `run1`, and each of `children` (`(id, status)`) under it.
/// Every run is set with `sql`, which may use `?1` for its id.
fn tree(children: &[(&str, &str)]) -> Connection {
    let conn = with_run("failed");
    for (id, status) in children {
        add_run(&conn, id, status);
        crate::test_helpers::place_test_wf_run(&conn, id, Some("run1"), "w1");
    }
    conn
}

/// Set the run `id` with the SQL `set`.
fn set_run(conn: &Connection, id: &str, set: &str) {
    let sql = format!("UPDATE workflow_runs SET {set} WHERE id = ?1");
    assert_eq!(conn.execute(&sql, [id]).unwrap(), 1);
}

/// `owner_token` and `lease_until` of an engine whose lease runs out `secs` after [`t0`], and an
/// `ended_at` of `ended_ago` seconds before it.
fn ended_under_lease(secs: i64, ended_ago: i64) -> String {
    format!(
        "owner_token = 'old-engine', lease_until = '{}', ended_at = '{}'",
        (t0() + Duration::seconds(secs)).to_rfc3339(),
        (t0() - Duration::seconds(ended_ago)).to_rfc3339(),
    )
}

/// A live lease of the engine `engine`, an hour after [`t0`].
fn live_lease(engine: &str) -> String {
    format!(
        "owner_token = '{engine}', lease_until = '{}'",
        (t0() + Duration::hours(1)).to_rfc3339()
    )
}

#[test]
fn an_ended_tree_under_a_live_lease_isnt_held_and_waits_only_just_after_its_end() {
    let conn = tree(&[("child", "failed")]);
    // Ended 94 s ago, with leases that run out in two minutes, as in #4570.
    for id in ["run1", "child"] {
        set_run(&conn, id, &ended_under_lease(120, 94));
    }
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
    assert!(!tree_is_held(&conn, "run1", t0()).unwrap());

    // The child ended just now: its engine may still be finishing.
    set_run(&conn, "child", &ended_under_lease(120, 2));
    assert_eq!(
        tree_hold(&conn, "run1", t0()).unwrap(),
        TreeHold::Finishing {
            run: "child".into()
        }
    );
    assert!(!tree_is_held(&conn, "run1", t0()).unwrap());
    // Past the window it is free, and so it is once the lease ran out.
    let later = t0() + Duration::seconds(ENDED_ENGINE_SETTLE_SECS);
    assert_eq!(tree_hold(&conn, "run1", later).unwrap(), TreeHold::Free);
    set_run(&conn, "child", &ended_under_lease(-1, 2));
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
    // An ended run without an owner, or without an end time, gives no wait.
    set_run(&conn, "child", &ended_under_lease(120, 2));
    set_run(&conn, "child", "owner_token = NULL");
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
    set_run(&conn, "child", &ended_under_lease(120, 2));
    set_run(&conn, "child", "ended_at = NULL");
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
}

#[test]
fn a_failed_child_beside_a_running_sibling_counts_as_held() {
    let conn = tree(&[("failed-child", "failed"), ("sibling", "running")]);
    set_run(
        &conn,
        "run1",
        "status = 'waiting', owner_token = NULL, lease_until = NULL",
    );
    set_run(&conn, "failed-child", &ended_under_lease(120, 2));
    set_run(&conn, "sibling", &live_lease("sibling-engine"));
    // A live run wins over one whose engine is finishing.
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Live);
    assert!(tree_is_held(&conn, "run1", t0()).unwrap());

    // Once the sibling has completed, nothing holds the tree.
    set_run(&conn, "sibling", &ended_under_lease(120, 600));
    set_run(&conn, "sibling", "status = 'completed'");
    set_run(&conn, "failed-child", &ended_under_lease(120, 600));
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
    assert!(!tree_is_held(&conn, "run1", t0()).unwrap());
}

#[test]
fn a_run_that_hasnt_ended_is_held_by_a_live_lease_or_a_starts_grace_lease() {
    // A cancelling run whose engine still holds it.
    let conn = with_run("cancelling");
    set(&conn, &live_lease("engine"));
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Live);

    // A running run just started, under the grace lease with no owner.
    set(
        &conn,
        &format!(
            "status = 'running', owner_token = NULL, lease_until = '{}'",
            (t0() + Duration::seconds(60)).to_rfc3339()
        ),
    );
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Live);

    // A waiting run whose lease ran out isn't held.
    set(
        &conn,
        &format!(
            "status = 'waiting', owner_token = 'engine', lease_until = '{}'",
            (t0() - Duration::seconds(60)).to_rfc3339()
        ),
    );
    assert_eq!(tree_hold(&conn, "run1", t0()).unwrap(), TreeHold::Free);
}

// --- `--max-turns` (#4089) ---

/// [`with_run`], whose definition has the agent step `implement` before the script `verify`.
fn with_agent_step(conn: &Connection) {
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?1 WHERE id = 'run1'",
        [definition(
            "call implement\n  script verify { run = \"verify.sh\" }",
        )],
    )
    .unwrap();
}

fn with_turns(step: Option<&str>, max_turns: u32) -> ResumeOptions {
    ResumeOptions {
        step: step.map(str::to_string),
        max_turns: Some(max_turns),
        ..plain()
    }
}

fn given(conn: &Connection, step: &str) -> Option<u32> {
    crate::workflow::turn_limit::step_turn_limit(conn, "run1", step).unwrap()
}

/// The words of a refused `--max-turns`, which wrote nothing.
fn invalid(conn: &Connection, options: &ResumeOptions) -> String {
    match resume(conn, "run1", options).unwrap_err() {
        ResumeError::Failed(ConductorError::InvalidInput(message)) => message,
        other => panic!("not a refused --max-turns: {other}"),
    }
}

#[test]
fn a_resume_with_max_turns_gives_that_step_the_limit_and_one_without_clears_it() {
    let conn = with_run("failed");
    with_agent_step(&conn);
    insert_test_wf_step(
        &conn,
        "run1-implement",
        "run1",
        "implement",
        "actor",
        "failed",
        0,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    let start = allowed(&conn, "run1", &with_turns(Some("implement"), 500));
    assert_eq!(start.options.max_turns, Some(500));
    assert_eq!(start.options.step.as_deref(), Some("implement"));
    assert_eq!(given(&conn, "implement"), Some(500));
    assert_eq!(given(&conn, "verify"), None, "the step after has its own");

    allowed(&conn, "run1", &from_step("implement"));
    assert_eq!(given(&conn, "implement"), None, "the usual limit again");
}

#[test]
fn a_resume_with_max_turns_is_refused_without_a_step_with_0_and_for_a_step_that_isnt_an_agents() {
    use crate::workflow::turn_limit::{MAX_TURNS_AT_LEAST_ONE, MAX_TURNS_NEEDS_STEP};

    let conn = with_run("failed");
    with_agent_step(&conn);
    assert_eq!(invalid(&conn, &with_turns(None, 500)), MAX_TURNS_NEEDS_STEP);
    assert_eq!(
        invalid(&conn, &with_turns(Some("implement"), 0)),
        MAX_TURNS_AT_LEAST_ONE
    );
    let script = invalid(&conn, &with_turns(Some("verify"), 500));
    assert!(script.contains("verify is a script step"), "{script}");
    let restart = ResumeOptions {
        restart: true,
        max_turns: Some(500),
        ..plain()
    };
    assert!(invalid(&conn, &restart).contains("--restart"));
    assert_eq!(given(&conn, "implement"), None);
    assert_eq!(run_status(&conn), WorkflowRunStatus::Failed);
}

#[test]
fn a_queue_items_run_takes_no_max_turns_and_is_pointed_to_queue_retry() {
    let (conn, id) = queued();
    with_agent_step(&conn);
    let (reason, message) = refused(&conn, "run1", &with_turns(Some("implement"), 500));
    assert_eq!(reason, ResumeRefusal::Queued);
    assert!(message.contains("max turns"), "{message}");
    assert!(message.contains("--max-turns"), "{message}");
    assert_eq!(given(&conn, "implement"), None);
    assert_eq!(get_item(&conn, &id).unwrap().state, QueueState::Parked);
}
