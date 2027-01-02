//! `replaced_by` of a run (#4799): the newer run of its queue item that took over, the same in a
//! run list and in one run.

use rusqlite::Connection;

use crate::queue::{edit_item, get_item, insert_item, QueueItem, QueueState};
use crate::test_helpers::{
    create_test_conn, insert_test_repo, insert_test_wf_run, insert_test_worktree,
};
use crate::waits::WaitSource;
use crate::workflow::RunReplacement;

/// Repo `r1` (`alpha`) with the worktree `w1`, and the item of ticket 1 in it. Returns the item.
fn db() -> (Connection, String) {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent");
    insert_test_worktree(&conn, "w1", "r1", "one", "/nonexistent/one");
    let id = insert_item(&conn, "r1", "1");
    (conn, id)
}

/// A root run `id` of `workflow`, as `status`, started at `hour`:00 in the worktree `w1`.
fn run(conn: &Connection, id: &str, workflow: &str, status: &str, hour: u32) {
    insert_test_wf_run(conn, id, workflow, status, None);
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = 'w1', repo_id = 'r1', started_at = ?2 \
         WHERE id = ?1",
        rusqlite::params![id, format!("2026-01-01T{hour:02}:00:00Z")],
    )
    .unwrap();
}

/// Put the item `id` in `state`, in the worktree `w1`, with what `runs` records.
fn item(conn: &Connection, id: &str, state: QueueState, runs: impl Fn(&mut QueueItem)) {
    edit_item(conn, id, |item| {
        item.state = state;
        item.worktree_id = Some("w1".into());
        runs(item);
    })
    .unwrap();
}

/// `replaced_by` of the run `id` read alone, and in the list of runs when it is listed.
fn replaced_by(conn: &Connection, id: &str) -> Option<String> {
    let one = crate::workflow::get_workflow_run(conn, id)
        .unwrap()
        .unwrap();
    let listed = crate::workflow::list_all_workflow_runs(conn, 100).unwrap();
    if let Some(listed) = listed.iter().find(|r| r.id == id) {
        assert_eq!(listed.replaced_by, one.replaced_by, "{id}");
    }
    one.replaced_by.map(|RunReplacement { run_id }| run_id)
}

fn by(id: &str) -> Option<String> {
    Some(id.to_string())
}

#[test]
fn a_stopped_prepare_merge_is_replaced_by_a_newer_prepare_merge() {
    let (conn, id) = db();
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    run(&conn, "pm2", "prepare-merge", "running", 2);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm2".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), by("pm2"));
    // The run that took over is replaced by nothing.
    assert_eq!(replaced_by(&conn, "pm2"), None);
}

#[test]
fn a_stopped_prepare_merge_is_replaced_by_the_merge_prepared_after_it() {
    let (conn, id) = db();
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    run(&conn, "pm2", "prepare-merge", "completed", 2);
    run(&conn, "mp1", "merge-prepared", "running", 3);
    item(&conn, &id, QueueState::Merging, |item| {
        item.prepare_run_id = Some("pm2".into());
        item.merge_run_id = Some("mp1".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), by("mp1"));
}

#[test]
fn a_stopped_verify_and_merge_is_replaced_by_a_newer_prepare_merge() {
    let (conn, id) = db();
    run(&conn, "vm1", "verify-and-merge", "stopped", 1);
    run(&conn, "pm1", "prepare-merge", "running", 2);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm1".into());
    });
    assert_eq!(replaced_by(&conn, "vm1"), by("pm1"));
}

#[test]
fn a_failed_ticket_run_is_replaced_by_a_newer_one_of_its_ticket() {
    let (conn, id) = db();
    let ticket = get_item(&conn, &id).unwrap().ticket_id;
    let workflow = get_item(&conn, &id).unwrap().workflow;
    run(&conn, "t1", &workflow, "failed", 1);
    run(&conn, "t2", &workflow, "running", 2);
    // Found by its ticket alone.
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = NULL, ticket_id = ?1 WHERE id = 't1'",
        [&ticket],
    )
    .unwrap();
    edit_item(&conn, &id, |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = Some("t2".into());
    })
    .unwrap();
    assert_eq!(replaced_by(&conn, "t1"), by("t2"));
}

#[test]
fn a_done_items_newer_run_replaces_the_run() {
    let (conn, id) = db();
    let workflow = get_item(&conn, &id).unwrap().workflow;
    run(&conn, "t1", &workflow, "failed", 1);
    run(&conn, "t2", &workflow, "completed", 2);
    item(&conn, &id, QueueState::Merged, |item| {
        item.workflow_run_id = Some("t2".into());
    });
    assert!(get_item(&conn, &id).unwrap().state.is_finished());
    assert_eq!(replaced_by(&conn, "t1"), by("t2"));
}

/// The list of failed runs (#4637) leaves such a run out: it would offer a resume that is refused.
#[test]
fn a_run_that_a_done_items_newer_run_replaced_is_not_listed_as_failed() {
    let (conn, id) = db();
    let of_item = get_item(&conn, &id).unwrap();
    run(&conn, "t1", &of_item.workflow, "failed", 1);
    run(&conn, "t2", &of_item.workflow, "completed", 2);
    // Another worktree than the newer run's, so that only the item ties them.
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = NULL, ticket_id = ?1 WHERE id = 't1'",
        [&of_item.ticket_id],
    )
    .unwrap();
    let (started, ended) = ("2026-01-01T01:00:00Z", "2026-12-31T09:00:00Z");
    crate::test_helpers::set_test_wf_run_times(&conn, "t1", started, Some(ended));
    let listed = || {
        let now = "2026-12-31T12:00:00Z".parse().unwrap();
        crate::waits::FailedRunSource::new(now)
            .waits(&conn)
            .unwrap()
            .len()
    };
    item(&conn, &id, QueueState::Merged, |_| {});
    assert_eq!(listed(), 1);
    item(&conn, &id, QueueState::Merged, |item| {
        item.workflow_run_id = Some("t2".into());
    });
    assert_eq!(replaced_by(&conn, "t1"), by("t2"));
    assert_eq!(listed(), 0);
}

#[test]
fn the_items_current_run_is_replaced_by_nothing() {
    let (conn, id) = db();
    run(&conn, "pm0", "prepare-merge", "stopped", 0);
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm1".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), None);
    assert_eq!(replaced_by(&conn, "pm0"), by("pm1"));
}

#[test]
fn an_item_without_a_newer_run_replaces_nothing() {
    // No run of the role yet.
    let (conn, id) = db();
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    item(&conn, &id, QueueState::Approved, |_| {});
    assert_eq!(replaced_by(&conn, "pm1"), None);

    // Only an older one.
    let (conn, id) = db();
    run(&conn, "pm0", "prepare-merge", "completed", 0);
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm0".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), None);
}

#[test]
fn a_review_pr_in_the_items_worktree_is_replaced_by_nothing() {
    let (conn, id) = db();
    run(&conn, "rp1", "review-pr", "stopped", 1);
    run(&conn, "pm1", "prepare-merge", "running", 2);
    let workflow = get_item(&conn, &id).unwrap().workflow;
    run(&conn, "t1", &workflow, "completed", 2);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.workflow_run_id = Some("t1".into());
        item.prepare_run_id = Some("pm1".into());
    });
    assert_eq!(replaced_by(&conn, "rp1"), None);
}

#[test]
fn a_child_run_is_replaced_by_nothing() {
    let (conn, id) = db();
    run(&conn, "root", "prepare-merge", "stopped", 1);
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'pm1'",
        [],
    )
    .unwrap();
    run(&conn, "pm2", "prepare-merge", "running", 2);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm2".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), None);
    assert_eq!(replaced_by(&conn, "root"), by("pm2"));
}

#[test]
fn a_completed_run_is_replaced_by_nothing() {
    let (conn, id) = db();
    run(&conn, "pm1", "prepare-merge", "completed", 1);
    run(&conn, "pm2", "prepare-merge", "running", 2);
    item(&conn, &id, QueueState::Preparing, |item| {
        item.prepare_run_id = Some("pm2".into());
    });
    assert_eq!(replaced_by(&conn, "pm1"), None);
}

#[test]
fn a_run_with_no_item_is_replaced_by_nothing() {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/nonexistent");
    insert_test_worktree(&conn, "w1", "r1", "one", "/nonexistent/one");
    run(&conn, "pm1", "prepare-merge", "stopped", 1);
    run(&conn, "pm2", "prepare-merge", "running", 2);
    assert_eq!(replaced_by(&conn, "pm1"), None);
}
