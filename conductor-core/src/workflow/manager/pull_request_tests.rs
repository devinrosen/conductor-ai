//! `pull_request` of a run (#4794): the PR a run is about, from its `pr_number` input, its
//! script steps' output or its child runs in the same repo; the same in a run list and in one
//! run.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusqlite::Connection;

use super::queries::{fill_pull_requests, get_workflow_run_unenriched};
use crate::test_helpers::{
    create_test_conn, drop_test_wf_run_steps, insert_test_repo, insert_test_wf_step,
};
use crate::workflow::{ConductorWorkflowRun, RunPullRequest};

/// Repos `r1` and `r2` on github.com/test/repo, and `r3` on another host.
fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "app", "/tmp/app");
    insert_test_repo(&conn, "r2", "other", "/tmp/other");
    insert_test_repo(&conn, "r3", "elsewhere", "/tmp/elsewhere");
    conn.execute(
        "UPDATE repos SET remote_url = 'https://gitlab.com/test/repo.git' WHERE id = 'r3'",
        [],
    )
    .unwrap();
    conn
}

/// A run on the repo `repo_id` (none for `None`) with `inputs`. Returns its ID.
fn run(
    conn: &Connection,
    repo_id: Option<&str>,
    parent: Option<&str>,
    inputs: &[(&str, &str)],
) -> String {
    let agent = crate::agent::AgentManager::new(conn)
        .create_run(None, "workflow", None)
        .unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        conn,
        "release",
        None,
        None,
        repo_id,
        &agent.id,
        false,
        "manual",
        None,
        parent,
        None,
    )
    .unwrap();
    let inputs: HashMap<String, String> = inputs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    crate::workflow::set_workflow_run_inputs(conn, &run.id, &inputs).unwrap();
    run.id.clone()
}

/// A completed step `id` of `role` in the run `run_id`, with `output` as its structured output,
/// ended at `ended`.
fn step(conn: &Connection, id: &str, run_id: &str, role: &str, output: &str, ended: &str) {
    insert_test_wf_step(
        conn,
        id,
        run_id,
        id,
        role,
        "completed",
        0,
        "2026-12-24T10:00:00Z",
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?2, ended_at = ?3 WHERE id = ?1",
        rusqlite::params![id, output, ended],
    )
    .unwrap();
}

/// `pull_request` of the run `id` read alone, and in the list of runs when it is listed.
fn pr_of(conn: &Connection, id: &str) -> Option<RunPullRequest> {
    let one = crate::workflow::get_workflow_run(conn, id)
        .unwrap()
        .unwrap();
    let listed = crate::workflow::list_all_workflow_runs(conn, 100).unwrap();
    if let Some(listed) = listed.iter().find(|r| r.id == id) {
        assert_eq!(listed.pull_request, one.pull_request, "{id}");
    }
    one.pull_request
}

fn pr(number: u64) -> Option<RunPullRequest> {
    Some(RunPullRequest {
        number,
        url: format!("https://github.com/test/repo/pull/{number}"),
    })
}

#[test]
fn the_pr_comes_from_the_pr_number_input() {
    let conn = db();
    let id = run(&conn, Some("r1"), None, &[("pr_number", "42")]);
    assert_eq!(pr_of(&conn, &id), pr(42));
}

#[test]
fn the_pr_comes_from_a_script_steps_output() {
    let conn = db();
    let text = run(&conn, Some("r1"), None, &[]);
    step(
        &conn,
        "s1",
        &text,
        "script",
        r#"{"pr_number": "77", "pr_url": "https://example.com/elsewhere"}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &text), pr(77));

    let number = run(&conn, Some("r1"), None, &[]);
    step(
        &conn,
        "s2",
        &number,
        "script",
        r#"{"pr_number": 78}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &number), pr(78));
}

#[test]
fn the_newest_of_two_script_steps_gives_the_pr() {
    let conn = db();
    let id = run(&conn, Some("r1"), None, &[]);
    step(
        &conn,
        "newer",
        &id,
        "script",
        r#"{"pr_number": "6"}"#,
        "2026-12-24T11:00:00Z",
    );
    step(
        &conn,
        "older",
        &id,
        "script",
        r#"{"pr_number": "5"}"#,
        "2026-12-24T10:00:00Z",
    );
    assert_eq!(pr_of(&conn, &id), pr(6));
}

#[test]
fn an_agent_steps_pr_number_is_not_read() {
    let conn = db();
    let id = run(&conn, Some("r1"), None, &[]);
    step(
        &conn,
        "a1",
        &id,
        "actor",
        r#"{"pr_number": "9"}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &id), None);
}

#[test]
fn a_child_runs_pr_is_its_parents_and_the_nearer_level_wins() {
    let conn = db();
    let parent = run(&conn, Some("r1"), None, &[]);
    let child = run(&conn, Some("r1"), Some(&parent), &[]);
    step(
        &conn,
        "c1",
        &child,
        "script",
        r#"{"pr_number": "11"}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &parent), pr(11));

    let top = run(&conn, Some("r1"), None, &[]);
    let near = run(&conn, Some("r1"), Some(&top), &[("pr_number", "12")]);
    run(&conn, Some("r1"), Some(&near), &[("pr_number", "13")]);
    assert_eq!(pr_of(&conn, &top), pr(12));
}

#[test]
fn a_child_run_in_another_repo_is_not_read() {
    let conn = db();
    let parent = run(&conn, Some("r1"), None, &[]);
    let child = run(&conn, Some("r2"), Some(&parent), &[("pr_number", "14")]);
    assert_eq!(pr_of(&conn, &parent), None);
    assert_eq!(pr_of(&conn, &child), pr(14));
}

#[test]
fn an_empty_or_unfilled_input_is_passed_over() {
    let conn = db();
    let empty = run(&conn, Some("r1"), None, &[("pr_number", "")]);
    assert_eq!(pr_of(&conn, &empty), None);
    step(
        &conn,
        "s1",
        &empty,
        "script",
        r#"{"pr_number": "21"}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &empty), pr(21));

    let unfilled = run(&conn, Some("r1"), None, &[("pr_number", "{{pr_number}}")]);
    assert_eq!(pr_of(&conn, &unfilled), None);
    let zero = run(&conn, Some("r1"), None, &[("pr_number", "0")]);
    assert_eq!(pr_of(&conn, &zero), None);
}

#[test]
fn a_repo_not_on_github_has_no_pr() {
    let conn = db();
    let id = run(&conn, Some("r3"), None, &[("pr_number", "42")]);
    assert_eq!(pr_of(&conn, &id), None);
}

#[test]
fn a_run_without_a_pr_has_none() {
    let conn = db();
    let id = run(&conn, Some("r1"), None, &[("ticket_id", "7")]);
    step(
        &conn,
        "s1",
        &id,
        "script",
        r#"{"other": "1"}"#,
        "2026-12-24T10:01:00Z",
    );
    assert_eq!(pr_of(&conn, &id), None);
    let no_repo = run(&conn, None, None, &[("pr_number", "42")]);
    assert_eq!(pr_of(&conn, &no_repo), None);
}

#[test]
fn a_failed_read_leaves_null() {
    let conn = db();
    let id = run(&conn, Some("r1"), None, &[("pr_number", "42")]);
    let mut runs = vec![get_workflow_run_unenriched(&conn, &id).unwrap().unwrap()];
    drop_test_wf_run_steps(&conn);
    fill_pull_requests(&conn, &mut runs);
    assert_eq!(runs[0].pull_request, None);
}

/// `count` root runs, each with a child run whose script step names PR 100 + its index.
fn roots_with_children(conn: &Connection, count: usize) -> Vec<ConductorWorkflowRun> {
    (0..count)
        .map(|at| {
            let root = run(conn, Some("r1"), None, &[]);
            let child = run(conn, Some("r1"), Some(&root), &[]);
            let output = format!(r#"{{"pr_number": "{}"}}"#, 100 + at);
            step(
                conn,
                &format!("s{count}-{at}"),
                &child,
                "script",
                &output,
                "2026-12-24T10:01:00Z",
            );
            get_workflow_run_unenriched(conn, &root).unwrap().unwrap()
        })
        .collect()
}

/// Statements `fill_pull_requests` takes for `runs`.
fn statements(conn: &Connection, runs: &mut [ConductorWorkflowRun]) -> u64 {
    let sink = Arc::new(AtomicU64::new(0));
    crate::db::with_statement_sink(&sink, || fill_pull_requests(conn, runs));
    sink.load(Ordering::Relaxed)
}

#[test]
fn one_run_and_twenty_runs_take_the_same_number_of_statements() {
    let conn = db();
    let mut one = roots_with_children(&conn, 1);
    let mut twenty = roots_with_children(&conn, 20);
    let for_one = statements(&conn, &mut one);
    let for_twenty = statements(&conn, &mut twenty);
    assert_eq!(for_one, for_twenty);
    assert_eq!(for_twenty, 1);
    assert_eq!(one[0].pull_request, pr(100));
    for (at, run) in twenty.iter().enumerate() {
        assert_eq!(run.pull_request, pr(100 + at as u64), "{at}");
    }
    assert_eq!(statements(&conn, &mut []), 0);
}
