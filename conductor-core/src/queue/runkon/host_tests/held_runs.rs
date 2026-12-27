//! A retry of an item whose run has ended, while that run still has its engine's lease (#4570):
//! an ended run isn't held, so the retry resumes it, waiting only a few seconds right after the
//! end for the engine to finish. A run of the tree that hasn't ended and that a live engine holds
//! keeps it held, and the retry starts no second engine (#4501).

use super::retries::parked_chain;
use super::*;
use crate::queue::run_ops::{tree_is_held, ENDED_ENGINE_SETTLE_SECS};
use crate::queue::{retry_item_after_at, Actor, IssueCloser, RetryOutcome, RetryRequest};

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// A default `queue retry alpha#1`, a person's, at the fixture's clock, which the engine's leases
/// run by, and what it did.
fn retry_outcome(f: &Fixture) -> RetryOutcome {
    let request = RetryRequest::new(None, None).unwrap();
    retry_item_after_at(
        &f.conn,
        "alpha#1",
        &request,
        &NoClose,
        None,
        f.now.get(),
        Actor::Person,
    )
    .unwrap()
}

/// A child run of alpha#1's run, as `status`. Returns it.
fn add_child(f: &Fixture, status: &str) -> String {
    let child = crate::new_id();
    let root = f.run_of(1);
    f.conn
        .execute(
            "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, \
             trigger, started_at, parent_workflow_run_id) \
             SELECT ?1, 'verify', parent_run_id, ?2, 0, 'manual', ?3, id \
             FROM workflow_runs WHERE id = ?4",
            rusqlite::params![child, status, f.now.get().to_rfc3339(), root],
        )
        .unwrap();
    child
}

/// The engine `engine` holds `run` under a lease that runs out `secs` from now.
fn hold_with_lease(f: &Fixture, run: &str, engine: &str, secs: i64) {
    let until = (f.now.get() + Duration::seconds(secs)).to_rfc3339();
    f.conn
        .execute(
            "UPDATE workflow_runs SET owner_token = ?2, lease_until = ?3 WHERE id = ?1",
            [run, engine, until.as_str()],
        )
        .unwrap();
}

/// alpha#1's run failed at `verify` `ended_ago` seconds ago, and so did a child run of it. Both
/// keep the lease of the engine that ran them, which runs out in two minutes, as an ended run's
/// lease does (#4570). Returns the root and the child.
fn failed_under_lease(ended_ago: i64) -> (Fixture, String, String) {
    let f = parked_chain();
    let root = f.run_of(1);
    let child = add_child(&f, "failed");
    for run in [&root, &child] {
        f.end_run(run, "failed", "Step failed", ended_ago);
        hold_with_lease(&f, run, "old-engine", 120);
    }
    (f, root, child)
}

#[test]
fn a_retry_of_a_failed_run_whose_leases_havent_run_out_resumes_it() {
    // The retry of #4570 came 94 s after the end.
    let (f, root, _) = failed_under_lease(94);
    assert!(!tree_is_held(&f.conn, &root, f.now.get()).unwrap());

    let outcome = retry_outcome(&f);
    assert!(!outcome.run_was_live);
    let message = outcome.message(true);
    assert!(!message.contains("was still going"), "{message}");

    f.settle();
    let resumes = f.fake().resumes.clone();
    assert_eq!(resumes.len(), 1, "{resumes:?}");
    assert_eq!(resumes[0].0, root, "the same run is resumed");
    assert_eq!(f.run_of(1), root);
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_retry_right_after_the_end_waits_for_the_engine_to_finish_and_then_resumes() {
    let (f, root, _) = failed_under_lease(0);

    let outcome = retry_outcome(&f);
    assert!(!outcome.run_was_live, "an ended run isn't alive");
    let message = outcome.message(true);
    assert!(!message.contains("was still going"), "{message}");

    // Its engine may still be finishing: nothing is resumed yet, and the item isn't parked.
    f.settle();
    assert!(
        f.fake().resumes.is_empty(),
        "no resume while the engine finishes"
    );
    assert_ne!(f.state(1), QueueState::Parked);

    // Once the engine has had its time, the retry resumes the run, once.
    f.wait(ENDED_ENGINE_SETTLE_SECS + 1);
    f.settle();
    let resumes = f.fake().resumes.clone();
    assert_eq!(resumes.len(), 1, "{resumes:?}");
    assert_eq!(resumes[0].0, root);
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_retry_of_a_root_that_waits_on_a_child_a_live_engine_holds_starts_no_second_engine() {
    let f = parked_chain();
    let root = f.run_of(1);
    // The root waits on its child, and its own lease isn't held; the child's engine holds it.
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'waiting', ended_at = NULL, owner_token = NULL, \
             lease_until = NULL WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let child = add_child(&f, "running");
    hold_with_lease(&f, &child, "child-engine", 120);
    assert!(tree_is_held(&f.conn, &root, f.now.get()).unwrap());

    let outcome = retry_outcome(&f);
    assert!(outcome.run_was_live);
    let message = outcome.message(true);
    assert!(message.contains("was still going"), "{message}");

    f.settle();
    assert!(f.fake().resumes.is_empty(), "no second engine");
    assert_eq!(f.run_of(1), root, "the same run");
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_failed_child_beside_a_running_sibling_keeps_the_tree_held() {
    // A child failed under a lease that hasn't run out; the root waits on its other child, and
    // its own lease isn't held.
    let (f, root, _) = failed_under_lease(94);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'waiting', ended_at = NULL, owner_token = NULL, \
             lease_until = NULL WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let sibling = add_child(&f, "running");
    hold_with_lease(&f, &sibling, "sibling-engine", 120);
    assert!(tree_is_held(&f.conn, &root, f.now.get()).unwrap());

    let outcome = retry_outcome(&f);
    assert!(outcome.run_was_live);
    let message = outcome.message(true);
    assert!(message.contains("was still going"), "{message}");
    f.settle();
    assert!(f.fake().resumes.is_empty(), "no second engine");

    // Once the sibling has completed, nothing holds the tree.
    f.end_run(&sibling, "completed", "", 60);
    assert!(!tree_is_held(&f.conn, &root, f.now.get()).unwrap());
}
