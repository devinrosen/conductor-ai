//! `releases_milestone` of a run (#4716): the open milestone that a `release` run releases, the
//! same in a run list and in one run.

use std::collections::HashMap;

use rusqlite::Connection;

use crate::milestones::test_support::{store_synced, SeedMilestone};
use crate::milestones::ReleasedMilestone;
use crate::test_helpers::{create_test_conn, insert_test_repo};

/// Repo `r1` (`app`) with the open milestones 28 (`1.19.1`) and 29 (`2.0.0`), and repo `r2`
/// (`bare`) without any.
fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "app", "/tmp/app");
    insert_test_repo(&conn, "r2", "bare", "/tmp/bare");
    let milestones = [
        SeedMilestone::new("acme/app", 28, "1.19.1", None),
        SeedMilestone::new("acme/app", 29, "2.0.0", None),
    ];
    let at = "2026-12-24T12:00:00Z".parse().unwrap();
    store_synced(&conn, "r1", "acme/app", &milestones, &[], at);
    conn
}

/// A run of `workflow` on the repo `repo_id` with `inputs`. Returns its ID.
fn run(
    conn: &Connection,
    workflow: &str,
    repo_id: &str,
    dry_run: bool,
    parent: Option<&str>,
    inputs: &[(&str, &str)],
) -> String {
    let agent = crate::agent::AgentManager::new(conn)
        .create_run(None, "workflow", None)
        .unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        conn,
        workflow,
        None,
        None,
        Some(repo_id),
        &agent.id,
        dry_run,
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

/// `releases_milestone` of the run `id` read alone, and in the list of runs when it is listed.
fn released(conn: &Connection, id: &str) -> Option<ReleasedMilestone> {
    let one = crate::workflow::get_workflow_run(conn, id)
        .unwrap()
        .unwrap();
    let listed = crate::workflow::list_all_workflow_runs(conn, 100).unwrap();
    if let Some(listed) = listed.iter().find(|r| r.id == id) {
        assert_eq!(listed.releases_milestone, one.releases_milestone, "{id}");
    }
    one.releases_milestone
}

fn milestone(number: u64, title: &str) -> Option<ReleasedMilestone> {
    Some(ReleasedMilestone {
        repo: "app".into(),
        number,
        title: title.into(),
    })
}

#[test]
fn the_version_comes_from_the_version_input() {
    let conn = db();
    let inputs = [("version", "1.19.1"), ("feature_base_branch", "main")];
    let id = run(&conn, "release", "r1", false, None, &inputs);
    assert_eq!(released(&conn, &id), milestone(28, "1.19.1"));
}

#[test]
fn the_version_comes_from_the_base_branch_when_the_input_is_empty() {
    let conn = db();
    let inputs = [("version", ""), ("feature_base_branch", "release/2.0.0")];
    let id = run(&conn, "release", "r1", false, None, &inputs);
    assert_eq!(released(&conn, &id), milestone(29, "2.0.0"));
}

#[test]
fn another_workflow_releases_no_milestone() {
    let conn = db();
    let inputs = [("feature_base_branch", "release/1.19.1")];
    let id = run(&conn, "ticket-to-pr", "r1", false, None, &inputs);
    assert_eq!(released(&conn, &id), None);
}

#[test]
fn a_dry_run_releases_no_milestone() {
    let conn = db();
    let inputs = [("version", "1.19.1")];
    let id = run(&conn, "release", "r1", true, None, &inputs);
    assert_eq!(released(&conn, &id), None);
}

#[test]
fn a_child_run_releases_no_milestone() {
    let conn = db();
    let inputs = [("version", "1.19.1")];
    let parent = run(&conn, "release", "r1", false, None, &inputs);
    let child = run(&conn, "release", "r1", false, Some(&parent), &inputs);
    assert_eq!(released(&conn, &child), None);
    assert_eq!(released(&conn, &parent), milestone(28, "1.19.1"));
}

#[test]
fn a_closed_milestone_isnt_released() {
    let conn = db();
    let inputs = [("version", "1.19.1")];
    let id = run(&conn, "release", "r1", false, None, &inputs);
    assert_eq!(released(&conn, &id), milestone(28, "1.19.1"));
    // A sync that finds 28 closed stores only the open 29.
    let open = [SeedMilestone::new("acme/app", 29, "2.0.0", None)];
    let at = "2026-12-24T12:10:00Z".parse().unwrap();
    store_synced(&conn, "r1", "acme/app", &open, &[], at);
    assert_eq!(released(&conn, &id), None);
}

#[test]
fn a_repo_without_milestones_releases_none() {
    let conn = db();
    let inputs = [("version", "1.19.1")];
    let id = run(&conn, "release", "r2", false, None, &inputs);
    assert_eq!(released(&conn, &id), None);
}

#[test]
fn each_run_of_a_list_gets_its_own_repos_milestone() {
    let conn = db();
    let first = run(
        &conn,
        "release",
        "r1",
        false,
        None,
        &[("version", "1.19.1")],
    );
    let second = run(&conn, "release", "r1", false, None, &[("version", "2.0.0")]);
    let other = run(&conn, "release", "r2", false, None, &[("version", "2.0.0")]);
    let listed = crate::workflow::list_all_workflow_runs(&conn, 100).unwrap();
    let of = |id: &str| {
        let run = listed.iter().find(|r| r.id == id).unwrap();
        run.releases_milestone.clone()
    };
    assert_eq!(of(&first), milestone(28, "1.19.1"));
    assert_eq!(of(&second), milestone(29, "2.0.0"));
    assert_eq!(of(&other), None);
}
