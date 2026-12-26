//! The watch mode's cost cap (#3999): the runner asks the run of an item that costs more than the
//! cap to pause, which lets the running step finish; once the pause took effect it parks the item
//! with the cost and the cap, and a person's retry resumes it from the step it stopped before,
//! without stopping it again at the same cap.

use super::*;
use crate::queue::cost::tests::spend;
use crate::queue::watch::cost_cap::COST_CAP_BY;
use crate::queue::{retry_item, Actor, IssueCloser, RetryRequest};
use crate::workflow::{get_workflow_run, WaitingOn};

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// alpha#1 running, whose run cost `cost` so far.
fn running_at_cost(cost: f64) -> Fixture {
    let f = Fixture::new(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    spend(&f.conn, &f.run_of(1), cost);
    f
}

/// The pause the run of alpha#1 was asked for takes effect, as its engine does at the step
/// boundary: the run waits, paused before `step`.
fn pause_takes_effect(f: &Fixture, step: &str) {
    let run = f.run_of(1);
    let waiting = WaitingOn::Paused {
        run_id: run.clone(),
        by: COST_CAP_BY.into(),
        reason: None,
        step: step.into(),
        since: f.now.get().to_rfc3339(),
    };
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
            [&run, &serde_json::to_string(&waiting).unwrap()],
        )
        .unwrap();
}

/// Who asked the run of alpha#1 to pause, if anyone.
fn pause_by(f: &Fixture) -> Option<String> {
    let run = get_workflow_run(&f.conn, &f.run_of(1)).unwrap().unwrap();
    run.pause.as_ref().map(|request| request.by.clone())
}

/// A default `queue retry alpha#1`, a person's.
fn retry(f: &Fixture, request: &RetryRequest) {
    retry_item(&f.conn, "alpha#1", request, &NoClose, Actor::Person).unwrap();
}

#[test]
fn an_item_over_the_cap_is_parked_after_its_step_and_a_retry_resumes_it_without_a_second_stop() {
    let f = running_at_cost(23.41);
    let run = f.run_of(1);

    // `off` has no cap.
    f.poll();
    assert_eq!(pause_by(&f), None);

    // `night` caps it at $20: the run is asked to pause, and the step that runs finishes first.
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));
    assert_eq!(f.state(1), QueueState::Running, "the running step finishes");

    // Once it stopped before `review`, the item is parked for a person with the cost and the cap.
    pause_takes_effect(&f, "review");
    f.poll();
    let reason = f.reason(1);
    for part in ["$23.41", "$20.00", "`night`", "`review`"] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    assert_eq!(f.raw(1).payload.cost_capped_cents, Some(2000));
    assert_eq!(pause_by(&f), None, "parked, the cap's request is cleared");

    // A person's retry resumes the run from that step.
    retry(&f, &RetryRequest::new(None, None).unwrap());
    assert_eq!(f.item(1).resume_from_step.as_deref(), Some("review"));
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("review".into()))]);
    assert_eq!(f.run_of(1), run, "the same run goes on");
    assert_eq!(f.state(1), QueueState::Running);

    // It costs more than $20 still, but the same cap doesn't stop it again.
    f.poll();
    f.poll();
    assert_eq!(pause_by(&f), None);
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.raw(1).payload.cost_capped_cents, Some(2000));
}

#[test]
fn an_item_under_the_cap_runs_on_and_a_start_over_forgets_the_cap_that_parked_it() {
    let f = running_at_cost(5.0);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    f.poll();
    assert_eq!(pause_by(&f), None, "under the cap");

    spend(&f.conn, &f.run_of(1), 20.0);
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));
    pause_takes_effect(&f, "review");
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(f.reason(1).contains("$25.00"), "{}", f.reason(1));

    let run = f.run_of(1);
    retry(&f, &RetryRequest::StartOver);
    f.settle();
    assert_ne!(f.run_of(1), run, "a new run");
    assert_eq!(f.raw(1).payload.cost_capped_cents, None);
}
