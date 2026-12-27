//! A parked item whose own ticket run completed after the park (#4524): a retry takes it on from
//! that run's result (`use_finished_run`) instead of only starting over.

use super::*;
use crate::queue::runner::PREPARE_WORKFLOW;
use crate::queue::{
    default_retry_refusal, retry_item, retry_item_after, retry_plan, snapshot, status_json,
    wait_for_queue, wait_json, Actor, IssueCloser, QueueWaitEvent, QueueWaitOptions,
    QueueWaitOutcome, RetryAction, RetryOutcome, RetryRequest, RunnerStatus,
};

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

impl Fixture {
    /// Alpha#1's run failed at `verify` and parked it. Then, outside the queue, the run completed
    /// after the park, with a review that `approved` says, and the runner looked at it. Returns
    /// the run.
    fn completed_after_park(&self, approved: bool) -> String {
        self.settle();
        self.run_fails(1, "checks failed");
        let run = self.run_of(1);
        self.advance(5);
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = 'completed', error = NULL, ended_at = ?2 \
                 WHERE id = ?1",
                [&run, &self.now.get().to_rfc3339()],
            )
            .unwrap();
        self.review(&run, approved);
        self.settle();
        run
    }

    fn retry_options(&self, n: usize) -> Vec<RetryAction> {
        retry_plan(&self.conn, &self.item(n))
            .unwrap()
            .unwrap()
            .options
            .iter()
            .map(|o| o.action)
            .collect()
    }

    /// `conductor queue retry alpha#<n>` with `request`.
    fn retry_with(&self, n: usize, request: &RetryRequest) -> Result<RetryOutcome> {
        retry_item(
            &self.conn,
            &format!("alpha#{n}"),
            request,
            &NoClose,
            Actor::Person,
        )
    }
}

fn refusal_code(err: ConductorError) -> &'static str {
    match err {
        ConductorError::QueueRetryRefused(r) => {
            assert!(!r.message.is_empty());
            r.reason.code()
        }
        other => panic!("not a retry refusal: {other:?}"),
    }
}

#[test]
fn a_plain_retry_takes_the_finished_run_on_to_preparing_the_merge_and_starts_no_run() {
    let f = Fixture::split(1, 1);
    let run = f.completed_after_park(true);

    let outcome = f
        .retry_with(1, &RetryRequest::new(None, None).unwrap())
        .unwrap();
    assert_eq!(outcome.action, RetryAction::UseFinishedRun);
    let message = outcome.message(true);
    assert!(message.contains("No new run starts"), "{message}");
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.workflow_run_id.as_deref(), Some(run.as_str()));
    assert_eq!(one.parked_reason, None);

    f.settle();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Preparing, "{one:?}");
    assert_eq!(one.workflow_run_id.as_deref(), Some(run.as_str()));
    assert_eq!(f.runs(), 1, "no new ticket run");
    assert!(f.fake().resumes.is_empty(), "the run isn't resumed");
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 1);
}

#[test]
fn use_finished_run_is_the_first_retry_option_in_queue_status_and_queue_wait() {
    let f = Fixture::split(1, 1);
    f.completed_after_park(true);
    assert_eq!(
        f.retry_options(1),
        [RetryAction::UseFinishedRun, RetryAction::StartOver]
    );
    let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
    assert_eq!(plan.options[0].option, None, "it has a route of its own");
    assert_eq!(plan.command("alpha#1"), "conductor queue retry alpha#1");

    // `queue status --json`.
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let json = status_json(&entries, &RunnerStatus::default());
    let options = &json["items"][0]["retry"]["options"];
    assert_eq!(options[0]["action"], "use_finished_run", "{json}");
    assert!(options[0]["option"].is_null(), "{json}");
    assert_eq!(options[1]["action"], "start_over", "{json}");

    // `queue wait --json`.
    let opts = QueueWaitOptions {
        timeout: Some(std::time::Duration::from_secs(5)),
        poll_interval: std::time::Duration::from_millis(10),
        exit_on: vec![QueueWaitEvent::Parked],
        ..QueueWaitOptions::default()
    };
    let summary = wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {}).unwrap();
    assert_eq!(summary.outcome, QueueWaitOutcome::Parked);
    let json = wait_json(&summary);
    let options = &json["items"][0]["retry"]["options"];
    assert_eq!(options[0]["action"], "use_finished_run", "{json}");
    assert_eq!(options[1]["action"], "start_over", "{json}");
}

#[test]
fn without_a_retry_the_item_stays_parked() {
    let f = Fixture::split(1, 1);
    let run = f.completed_after_park(true);
    for _ in 0..3 {
        f.wait(120);
        f.settle();
    }
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert!(f.reason(1).contains("checks failed"), "{}", f.reason(1));
    assert_eq!(one.finished_run.map(|m| m.run_id), Some(run));
    assert_eq!(f.runs(), 1);
    assert!(f.fake().resumes.is_empty());
    assert!(f.launches_of(PREPARE_WORKFLOW).is_empty());
}

#[test]
fn a_review_that_isnt_approved_parks_it_again_and_nothing_merges() {
    let f = Fixture::split(1, 1);
    let run = f.completed_after_park(false);
    assert_eq!(f.retry_options(1)[0], RetryAction::UseFinishedRun);

    let outcome = f.retry_with(1, &RetryRequest::Default).unwrap();
    assert_eq!(outcome.action, RetryAction::UseFinishedRun);
    f.settle();
    let reason = f.reason(1);
    assert!(
        reason.contains("completed without an approved review"),
        "{reason}"
    );
    assert_eq!(f.run_of(1), run);
    assert!(f.launches_of(PREPARE_WORKFLOW).is_empty(), "no preparation");
    assert!(f.merges().is_empty(), "no merge");
    assert_eq!(f.runs(), 1);

    f.wait(120);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(!f.retry_options(1).contains(&RetryAction::UseFinishedRun));
    assert!(f.merges().is_empty());
}

#[test]
fn a_failed_or_cancelled_run_a_closed_pr_and_a_merge_park_keep_their_options() {
    // A run that failed.
    let f = Fixture::split(1, 1);
    f.settle();
    f.run_fails(1, "checks failed");
    f.wait(120);
    f.settle();
    assert_eq!(
        f.retry_options(1),
        [RetryAction::Resume, RetryAction::StartOver]
    );
    assert_eq!(f.item(1).finished_run, None);

    // A run that was cancelled after the park.
    let run = f.run_of(1);
    f.advance(5);
    f.end_run(&run, "cancelled", "cancelled", 0);
    f.wait(120);
    f.settle();
    assert!(!f.retry_options(1).contains(&RetryAction::UseFinishedRun));
    assert_eq!(f.item(1).finished_run, None);

    // A run that completed, whose PR was closed.
    let f = Fixture::split(1, 1);
    f.github().closed_prs.insert(42);
    f.completed_after_park(true);
    assert_eq!(f.retry_options(1), [RetryAction::StartOver]);
    assert_eq!(f.item(1).finished_run, None);

    // One whose PR is closed once it was offered: it is offered no more.
    let f = Fixture::split(1, 1);
    f.completed_after_park(true);
    assert_eq!(f.retry_options(1)[0], RetryAction::UseFinishedRun);
    f.github().closed_prs.insert(42);
    f.wait(120);
    f.settle();
    assert_eq!(f.retry_options(1), [RetryAction::StartOver]);

    // A park in the merge lane.
    let f = Fixture::new(1);
    let merge = f.to_merging(1);
    f.fail_step(&merge, "check-pr-ready", "verify-and-merge: CI failed", 0);
    f.settle();
    f.wait(120);
    f.settle();
    assert_eq!(f.retry_options(1), [RetryAction::MergeAgain]);
}

#[test]
fn start_over_still_starts_a_new_run() {
    let f = Fixture::split(1, 1);
    let old = f.completed_after_park(true);
    let outcome = f.retry_with(1, &RetryRequest::StartOver).unwrap();
    assert_eq!(outcome.action, RetryAction::StartOver);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_ne!(f.run_of(1), old);
    assert_eq!(f.runs(), 2);
    assert!(f.fake().resumes.is_empty());
}

#[test]
fn use_finished_run_is_refused_where_it_doesnt_apply() {
    assert!(RetryRequest::new(Some(RetryAction::UseFinishedRun), Some("verify".into())).is_err());
    assert_eq!(
        RetryRequest::new(Some(RetryAction::UseFinishedRun), None),
        Ok(RetryRequest::UseFinishedRun)
    );

    // A run that failed has no finished run to take on.
    let f = Fixture::split(1, 1);
    f.settle();
    f.run_fails(1, "checks failed");
    let err = f.retry_with(1, &RetryRequest::UseFinishedRun).unwrap_err();
    assert_eq!(refusal_code(err), "queue_retry_unavailable");
    assert_eq!(f.state(1), QueueState::Parked);
}

#[test]
fn use_finished_run_doesnt_wait_for_another_item() {
    let f = Fixture::split(1, 2);
    f.completed_after_park(true);
    let err = retry_item_after(
        &f.conn,
        "alpha#1",
        &RetryRequest::UseFinishedRun,
        &NoClose,
        Some("alpha#2"),
        Actor::Person,
    )
    .unwrap_err();
    assert_eq!(refusal_code(err), "queue_retry_unavailable");
    assert_eq!(f.state(1), QueueState::Parked);
}

/// The web's `POST …/retry` without an option keeps its answer: the run can't be resumed. The
/// item's own route takes it on.
#[test]
fn a_plain_web_retry_is_still_refused_and_names_the_route() {
    let f = Fixture::split(1, 1);
    f.completed_after_park(true);
    let id = f.item(1).id;
    let refusal = default_retry_refusal(&f.conn, &id)
        .unwrap()
        .expect("refused");
    assert_eq!(refusal.reason.code(), "queue_retry_unavailable");
    assert!(
        refusal.message.contains("use-finished-run"),
        "{}",
        refusal.message
    );
    assert_eq!(f.state(1), QueueState::Parked);
}
