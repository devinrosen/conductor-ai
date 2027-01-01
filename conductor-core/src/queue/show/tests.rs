use chrono::Duration;
use rusqlite::Connection;
use serde_json::Value;

use super::*;
use crate::config::Config;
use crate::queue::check::{upsert_verdict, StoredVerdict, Verdict};
use crate::queue::{edit_item, get_item, insert_item, park_item, ParkedFrom, QueueState};
use crate::test_helpers::queue_fixture::check;
use crate::test_helpers::{
    create_test_conn, insert_test_pushback_gate, insert_test_repo, insert_test_step_output,
    insert_test_wf_run, insert_test_wf_step, t0,
};

/// A database with the repo `alpha`.
fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent");
    conn
}

/// `queue show <spec> --json` and its text at `now`.
fn show_at(conn: &Connection, spec: &str, now: DateTime<Utc>) -> (Value, String) {
    let show = show_item(conn, &Config::default(), spec, now).unwrap();
    (show_json(&show), format_show(&show))
}

fn show(conn: &Connection, spec: &str) -> (Value, String) {
    show_at(conn, spec, t0())
}

/// A run `id` of `workflow` in `status` under `parent`, with a live lease.
fn run(conn: &Connection, id: &str, workflow: &str, status: &str, parent: Option<&str>) {
    insert_test_wf_run(conn, id, workflow, status, None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2, \
         lease_until = datetime('now', '+1 hour') WHERE id = ?1",
        rusqlite::params![id, parent],
    )
    .unwrap();
}

#[test]
fn a_held_check_shows_every_question_in_full() {
    let conn = db();
    let item = insert_item(&conn, "r1", "1");
    park_item(
        &conn,
        &item,
        "not ready: the first question",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    edit_item(&conn, &item, |item| {
        item.check = Some(check(CheckState::Held));
    })
    .unwrap();
    let long = format!("1. Which API does it use? {}", "x".repeat(1_500));
    let questions = format!("{long}\n2. Which version?");
    assert!(long.chars().count() > 1_000);
    let ticket_id = get_item(&conn, &item).unwrap().ticket_id;
    upsert_verdict(
        &conn,
        &ticket_id,
        &StoredVerdict {
            fingerprint: "fp".into(),
            verdict: Verdict::NotReady,
            questions: Some(questions.clone()),
            run_id: None,
            checked_at: t0().to_rfc3339(),
        },
    )
    .unwrap();

    let (json, text) = show(&conn, "alpha#1");
    assert_eq!(json["shown_state"], "not-ready");
    assert_eq!(json["waits"]["kind"], "check");
    assert_eq!(json["waits"]["questions"], questions.as_str());
    assert!(text.contains(&long), "{text}");
    assert!(text.contains("2. Which version?"), "{text}");
    let commands: Vec<&str> = json["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    assert_eq!(
        commands,
        [
            "conductor queue answer alpha#1 --body <answer>",
            "conductor queue recheck alpha#1",
            "conductor queue approve alpha#1",
        ]
    );
    assert!(json["failure"].is_null());
}

#[test]
fn a_gate_two_runs_deep_shows_its_prompt_run_step_and_commands() {
    let conn = db();
    run(&conn, "run-2", "ticket-to-pr", "waiting", None);
    run(&conn, "child-2", "iterate-pr", "waiting", Some("run-2"));
    run(&conn, "grand-2", "fix-ci", "waiting", Some("child-2"));
    insert_test_pushback_gate(
        &conn,
        "gate-2",
        "grand-2",
        1,
        "2026-01-01T00:00:00Z",
        "waiting",
        None,
        None,
        None,
    );
    let prompt = format!("Check the fix, then approve.\n{}", "p".repeat(1_200));
    conn.execute(
        "UPDATE workflow_run_steps SET gate_prompt = ?2 WHERE id = ?1",
        rusqlite::params!["gate-2", prompt],
    )
    .unwrap();
    let item = insert_item(&conn, "r1", "2");
    edit_item(&conn, &item, |item| {
        item.workflow_run_id = Some("run-2".into());
        item.state = QueueState::Gated;
    })
    .unwrap();

    let (json, text) = show(&conn, "alpha#2");
    let waits = &json["waits"];
    assert_eq!(waits["kind"], "gate");
    assert_eq!(waits["run_id"], "grand-2");
    assert_eq!(waits["step_id"], "gate-2");
    assert_eq!(waits["prompt"], prompt.as_str());
    let path: Vec<&str> = waits["path"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(path, ["run-2", "child-2", "grand-2"]);
    let approve = "conductor workflow gate-approve grand-2 --step-id gate-2";
    let reject = "conductor workflow gate-reject grand-2 --step-id gate-2";
    assert_eq!(json["next"][0]["command"], approve);
    assert_eq!(json["next"][1]["command"], reject);

    assert!(text.contains("Run: grand-2"), "{text}");
    assert!(text.contains("Step: gate-2"), "{text}");
    for line in prompt.lines() {
        assert!(text.contains(line), "{text}");
    }
    assert!(text.contains(approve) && text.contains(reject), "{text}");
    assert!(
        text.contains("ticket-to-pr (run-2) › iterate-pr (child-2) › fix-ci (grand-2)"),
        "{text}"
    );
}

/// A failure three runs deep: `run-3` calls `child-3`, which calls `grand-3`, whose step `build`
/// failed with `error`.
fn failed_three_deep(conn: &Connection, error: &str) -> String {
    for (id, workflow) in [
        ("run-3", "ticket-to-pr"),
        ("child-3", "iterate-pr"),
        ("grand-3", "verify"),
    ] {
        insert_test_wf_run(conn, id, workflow, "failed", None);
    }
    let started = "2026-01-01T00:00:01Z";
    insert_test_wf_step(
        conn,
        "s1",
        "run-3",
        "workflow:iterate-pr",
        "workflow",
        "failed",
        0,
        started,
        Some("child-3"),
        Some("Sub-workflow 'iterate-pr' failed"),
    );
    insert_test_wf_step(
        conn,
        "s2",
        "child-3",
        "workflow:verify",
        "workflow",
        "failed",
        0,
        started,
        Some("grand-3"),
        Some("Sub-workflow 'verify' failed"),
    );
    insert_test_wf_step(
        conn,
        "s3",
        "grand-3",
        "build",
        "script",
        "failed",
        0,
        started,
        None,
        Some(error),
    );
    let item = insert_item(conn, "r1", "3");
    park_item(
        conn,
        &item,
        "failed at build",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    edit_item(conn, &item, |item| {
        item.workflow_run_id = Some("run-3".into());
    })
    .unwrap();
    item
}

#[test]
fn a_failure_three_runs_deep_shows_each_level_and_the_last_steps_error() {
    let conn = db();
    let error = "exited 1:\nerror[E0425]: cannot find value `x`\n  --> src/lib.rs:3:5";
    failed_three_deep(&conn, error);

    let (json, text) = show(&conn, "alpha#3");
    let chain: Vec<(&str, &str)> = json["failure"]["chain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["run_id"].as_str().unwrap(),
                l["step_name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        chain,
        [
            ("run-3", "workflow:iterate-pr"),
            ("child-3", "workflow:verify"),
            ("grand-3", "build"),
        ]
    );
    // The whole error, line breaks and all, not the chain's one line.
    assert_eq!(json["failure"]["error"], error);
    for line in [
        "ticket-to-pr › workflow:iterate-pr (run run-3)",
        "iterate-pr › workflow:verify (run child-3)",
        "verify › build (run grand-3)",
        "error[E0425]: cannot find value `x`",
        "--> src/lib.rs:3:5",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
}

#[test]
fn an_error_over_4000_characters_is_cut_in_the_text_only() {
    let conn = db();
    let error = format!("{}{}", "a".repeat(ERROR_TEXT_MAX_CHARS), "b".repeat(500));
    failed_three_deep(&conn, &error);

    let (json, text) = show(&conn, "alpha#3");
    assert_eq!(json["failure"]["error"], error.as_str());
    assert!(text.contains(&"a".repeat(ERROR_TEXT_MAX_CHARS)), "{text}");
    assert!(!text.contains("bb"), "{text}");
    assert!(text.contains("500 more characters"), "{text}");
}

#[test]
fn a_running_item_shows_the_path_of_runs_with_each_current_step() {
    let conn = db();
    run(&conn, "run-4", "ticket-to-pr", "running", None);
    run(&conn, "child-4", "iterate-pr", "running", Some("run-4"));
    insert_test_wf_step(
        &conn,
        "plan",
        "run-4",
        "plan",
        "actor",
        "completed",
        0,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    insert_test_wf_step(
        &conn,
        "call",
        "run-4",
        "workflow:iterate-pr",
        "workflow",
        "running",
        1,
        "2026-01-01T00:00:00Z",
        Some("child-4"),
        None,
    );
    insert_test_wf_step(
        &conn,
        "impl",
        "child-4",
        "implement",
        "actor",
        "running",
        0,
        "2026-01-01T00:05:00Z",
        None,
        None,
    );
    let item = insert_item(&conn, "r1", "4");
    edit_item(&conn, &item, |item| {
        item.workflow_run_id = Some("run-4".into());
        item.state = QueueState::Running;
    })
    .unwrap();

    let now = t0() + Duration::minutes(10);
    let (json, text) = show_at(&conn, "alpha#4", now);
    let running: Vec<(&str, &str, i64)> = json["running"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["run_id"].as_str().unwrap(),
                l["step_name"].as_str().unwrap(),
                l["running_secs"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        running,
        [
            ("run-4", "workflow:iterate-pr", 600),
            ("child-4", "implement", 300),
        ]
    );
    assert!(
        text.contains("ticket-to-pr › workflow:iterate-pr"),
        "{text}"
    );
    assert!(text.contains("iterate-pr › implement"), "{text}");
}

#[test]
fn a_review_that_asks_for_changes_shows_each_blocking_finding() {
    let conn = db();
    insert_test_wf_run(&conn, "run-5", "ticket-to-pr", "completed", None);
    insert_test_wf_run(&conn, "rev-5", "review-pr", "completed", None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run-5', \
         inputs = '{\"pr_number\":\"7\"}' WHERE id = 'rev-5'",
        [],
    )
    .unwrap();
    let aggregate = serde_json::json!({
        "markers": [],
        "context": "c",
        "blocking_findings": [
            {"severity": "high", "file": "src/a.rs", "line": 3, "reviewer": "Security",
             "message": "the token is logged"},
            {"severity": "high", "file": "src/b.rs", "line": 40, "reviewer": "Architecture",
             "message": "the lock is held across the call"},
        ],
        "overall_approved": false,
    });
    let submit = serde_json::json!({
        "markers": [],
        "context": "c",
        "event": "REQUEST_CHANGES",
        "overall_approved": false,
        "reviewed_sha": "abc1234",
    });
    for (id, name, output) in [
        ("agg", "review-aggregator", aggregate),
        ("sub", "submit-review", submit),
    ] {
        insert_test_step_output(
            &conn,
            id,
            "rev-5",
            name,
            "actor",
            0,
            "2026-01-01T00:00:00Z",
            "[]",
            &output.to_string(),
        );
    }
    let item = insert_item(&conn, "r1", "5");
    edit_item(&conn, &item, |item| {
        item.workflow_run_id = Some("run-5".into());
        item.pr_number = Some(7);
        item.state = QueueState::Approved;
    })
    .unwrap();

    let (json, text) = show(&conn, "alpha#5");
    let review = &json["review"];
    assert_eq!(review["run_id"], "rev-5");
    assert_eq!(review["event"], "REQUEST_CHANGES");
    assert_eq!(review["commit"], "abc1234");
    let blocking: Vec<(&str, u64, &str)> = review["blocking"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["file"].as_str().unwrap(),
                f["line"].as_u64().unwrap(),
                f["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        blocking,
        [
            ("src/a.rs", 3, "the token is logged"),
            ("src/b.rs", 40, "the lock is held across the call"),
        ]
    );
    assert!(
        text.contains("Review: REQUEST_CHANGES at abc1234"),
        "{text}"
    );
    assert!(text.contains("src/a.rs:3: the token is logged"), "{text}");
    assert!(
        text.contains("src/b.rs:40: the lock is held across the call"),
        "{text}"
    );
}

#[test]
fn an_unknown_ticket_is_an_error() {
    let conn = db();
    let err = show_item(&conn, &Config::default(), "alpha#404", t0()).unwrap_err();
    assert!(err.to_string().contains("no queue item matches"), "{err}");
}

#[test]
fn showing_an_item_writes_nothing() {
    let conn = db();
    failed_three_deep(&conn, "boom");
    let changes = conn.total_changes();
    show(&conn, "alpha#3");
    assert_eq!(conn.total_changes(), changes);
}

/// #4766: after the merge checks refused a branch that isn't the PR head, `queue show` recommended
/// the same retry, which can't pass. Pushing or dropping the commits comes first now, and the
/// retry after it says why it waits for that.
#[test]
fn a_branch_the_merge_checks_refused_recommends_the_push_before_the_retry() {
    use crate::test_helpers::{git_fixture, insert_test_worktree, write_fixture};
    let conn = db();
    let dir = tempfile::tempdir().unwrap();
    git_fixture(dir.path(), &["init", "-q"]);
    write_fixture(dir.path(), "a.txt", "a\n");
    git_fixture(dir.path(), &["add", "-A"]);
    git_fixture(dir.path(), &["commit", "-q", "-m", "a hand commit"]);
    let path = dir.path().to_str().unwrap();
    insert_test_worktree(&conn, "w1", "r1", "feat-3", path);
    let item = insert_item(&conn, "r1", "3");
    park_item(
        &conn,
        &item,
        "not merged: local branch (bbbbbbb) is not the PR head (aaaaaaa): it has 1 commit that \
         PR #7 lacks (bbbbbbb a hand commit); push them or drop them in the worktree, then retry",
        ParkedFrom::Merge,
        None,
        None,
        None,
    )
    .unwrap();
    edit_item(&conn, &item, |item| {
        item.worktree_id = Some("w1".into());
    })
    .unwrap();

    let (json, text) = show(&conn, "alpha#3");
    let next = json["next"].as_array().unwrap();
    assert_eq!(
        next[0]["command"],
        format!("git -C '{path}' push origin HEAD:'feat/test'")
    );
    assert_eq!(next[0]["recommended"], true);
    assert!(next[0]["does"]
        .as_str()
        .unwrap()
        .contains("To drop them instead"));
    assert_eq!(next[1]["command"], "conductor queue retry alpha#3");
    assert_eq!(next[1]["recommended"], false);
    let does = next[1]["does"].as_str().unwrap();
    assert!(
        does.contains("refuse until the local branch is the PR head"),
        "{does}"
    );
    assert!(text.contains("push origin HEAD:'feat/test'"), "{text}");

    // Pushed by hand since: the plain retry is the one to run again.
    git_fixture(
        dir.path(),
        &["update-ref", "refs/remotes/origin/feat/test", "HEAD"],
    );
    let (json, _) = show(&conn, "alpha#3");
    assert_eq!(json["next"][0]["command"], "conductor queue retry alpha#3");
    assert_eq!(json["next"][0]["recommended"], true);
    assert_eq!(
        json["next"][0]["does"],
        "Runs the merge checks again and merges the PR if they pass."
    );
}

#[test]
fn a_script_that_waits_for_a_person_shows_its_message() {
    let conn = db();
    run(&conn, "run-5", "ticket-to-pr", "running", None);
    insert_test_wf_step(
        &conn,
        "verify",
        "run-5",
        "verify",
        "script",
        "running",
        0,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 'verify'",
        [r#"{"kind":"person","message":"Allow access in the dialog on this Mac","since_at":"2026-12-31T18:02:11Z"}"#],
    )
    .unwrap();
    let item = insert_item(&conn, "r1", "5");
    edit_item(&conn, &item, |item| {
        item.workflow_run_id = Some("run-5".into());
        item.state = QueueState::Running;
    })
    .unwrap();

    let (json, text) = show(&conn, "alpha#5");
    assert_eq!(
        json["waits"],
        serde_json::json!({
            "kind": "script_wait",
            "label": "Script waits for you",
            "message": "Allow access in the dialog on this Mac",
            "run_id": "run-5",
            "since": "2026-12-31T18:02:11Z",
        }),
        "{json}"
    );
    assert!(
        text.contains("Waits for: you. Script waits for you, since 2026-12-31T18:02:11Z"),
        "{text}"
    );
    assert!(
        text.contains("  Message: Allow access in the dialog on this Mac"),
        "{text}"
    );
}
