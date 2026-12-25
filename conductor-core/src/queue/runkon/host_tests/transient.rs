//! The runner's own retries of a merge that failed on a transient GitHub error (#4265): after 3,
//! then 6 minutes, at most twice since a person last retried the item, and only for a failure
//! whose step logged `lib-gh-retry.sh`'s gave-up line.

use super::*;
use crate::queue::{
    needs_person, retry_item, snapshot, status_json, IssueCloser, RetryRequest, RunnerStatus,
};
use crate::workflow::GH_RETRY_GAVE_UP_MARKER;

/// The reason the failed step gives, which the park keeps.
const REASON: &str = "verify-and-merge: could not read the comments of PR #7";
/// The note on the reason of the park after two automatic retries.
const NOTE: &str = " (retried automatically 2 times after a transient GitHub error)";

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

impl Fixture {
    /// The merge run of item `n` fails at `read-prepared` with [`REASON`]. Its step's stderr log
    /// has gh_retry's gave-up line when `transient`, else a 404. Returns the run.
    fn merge_fails(&self, n: usize, transient: bool) -> String {
        let run = self.merge_run_of(n);
        let unavailable = "HTTP 503: No server is currently available to service your request";
        let stderr = if transient {
            format!(
                "{unavailable}\n{GH_RETRY_GAVE_UP_MARKER} after 8 tries (127s): {unavailable}\n\
                 {REASON}"
            )
        } else {
            format!("HTTP 404: Not Found\n{REASON}")
        };
        self.fail_step_logging(&run, "read-prepared", REASON, &stderr);
        self.settle();
        run
    }

    /// When the runner retries item `n`'s merge itself, if it does.
    fn retry_at(&self, n: usize) -> Option<DateTime<Utc>> {
        self.raw(n)
            .payload
            .transient_retry_at
            .as_deref()
            .map(|at| at.parse().unwrap())
    }

    /// The seconds until the runner retries item `n`'s merge.
    fn secs_to_retry(&self, n: usize) -> i64 {
        (self.retry_at(n).expect("a retry is due") - self.now.get()).num_seconds()
    }

    /// Item `n` waits for the runner's retry: parked with its reason as it was, asking no person,
    /// with no park notice sent.
    fn assert_retrying(&self, n: usize) {
        let item = self.item(n);
        assert_eq!(item.state, QueueState::Parked, "{item:?}");
        assert_eq!(item.shown_state(), "retrying");
        assert_eq!(item.parked_reason.as_deref(), Some(REASON));
        assert!(!needs_person(&item, None));
        assert_eq!(self.park_notices(n), 0, "nobody is asked");
    }

    /// Item `n` is parked for a person with `reason`, which a notice says.
    fn assert_parked_for_a_person(&self, n: usize, reason: &str) {
        let item = self.item(n);
        assert_eq!(item.state, QueueState::Parked, "{item:?}");
        assert_eq!(item.shown_state(), "failed");
        assert_eq!(item.parked_reason.as_deref(), Some(reason));
        assert_eq!(item.transient_retry_at, None);
        assert!(needs_person(&item, None));
        assert_eq!(self.park_notices(n), 1);
    }

    /// Let the time to item `n`'s retry pass: nothing happens until then, and at it a new merge
    /// run starts. Returns that run.
    fn ride_out(&self, n: usize, failed: &str) -> String {
        self.wait(self.secs_to_retry(n) - 5);
        self.assert_retrying(n);
        assert_eq!(self.merge_run_of(n), failed, "not retried early");
        self.wait(10);
        self.settle();
        assert_eq!(self.state(n), QueueState::Merging, "{:?}", self.item(n));
        let run = self.merge_run_of(n);
        assert_ne!(run, failed);
        assert_eq!(self.retry_at(n), None);
        run
    }
}

#[test]
fn a_transient_merge_failure_is_retried_after_three_then_six_minutes_then_parks() {
    let f = Fixture::new(1);
    f.to_merging(1);

    let first = f.merge_fails(1, true);
    f.assert_retrying(1);
    let left = f.secs_to_retry(1);
    assert!(
        (170..=180).contains(&left),
        "3 minutes after the failure: {left}s"
    );
    let second = f.ride_out(1, &first);

    f.merge_fails(1, true);
    f.assert_retrying(1);
    let left = f.secs_to_retry(1);
    assert!(
        (350..=360).contains(&left),
        "6 minutes after the failure: {left}s"
    );
    let third = f.ride_out(1, &second);

    // A third failure is a person's.
    f.merge_fails(1, true);
    f.assert_parked_for_a_person(1, &format!("{REASON}{NOTE}"));
    f.wait(600);
    assert_eq!(f.merge_run_of(1), third, "no third retry");
    assert_eq!(f.state(1), QueueState::Parked);
}

#[test]
fn a_merge_failure_without_the_gave_up_line_parks_at_once() {
    let f = Fixture::new(1);
    f.to_merging(1);
    let failed = f.merge_fails(1, false);
    f.assert_parked_for_a_person(1, REASON);
    assert_eq!(f.raw(1).payload.transient_retries, 0);
    f.wait(600);
    assert_eq!(f.merge_run_of(1), failed, "nothing retries it");
}

#[test]
fn a_failure_after_one_retry_notes_it() {
    let f = Fixture::new(1);
    f.to_merging(1);
    let first = f.merge_fails(1, true);
    f.ride_out(1, &first);
    f.merge_fails(1, false);
    f.assert_parked_for_a_person(
        1,
        &format!("{REASON} (retried automatically 1 time after a transient GitHub error)"),
    );
}

#[test]
fn queue_status_shows_the_wait_for_the_retry_and_no_person() {
    let f = Fixture::new(1);
    f.to_merging(1);
    f.merge_fails(1, true);
    let at = f.raw(1).payload.transient_retry_at.unwrap();
    let id = f.item(1).id;
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let json = status_json(&entries, &RunnerStatus::default());
    let items = json["items"].as_array().unwrap();
    let shown = items.iter().find(|i| i["id"] == id.as_str()).unwrap();
    assert_eq!(
        shown["wait"]["resource"]["kind"], "transient_retry",
        "{shown}"
    );
    assert_eq!(shown["wait"]["resource"]["at"], at.as_str());
    assert_eq!(shown["needs_person"], false);
    assert_eq!(shown["person_request"], serde_json::Value::Null);
    assert_eq!(shown["display"]["label"], "Retrying soon");
    assert_eq!(shown["display"]["icon"], "clock");
}

#[test]
fn a_persons_retry_runs_the_merge_at_once_and_starts_the_count_over() {
    let f = Fixture::new(1);
    f.to_merging(1);

    // A retry while the runner's waits takes over: the merge runs now, and the time is gone.
    let failed = f.merge_fails(1, true);
    retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(f.raw(1).payload.transient_retries, 0);
    assert_eq!(f.retry_at(1), None);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_ne!(f.merge_run_of(1), failed);

    // Two automatic retries, then a park for a person.
    let failed = f.merge_fails(1, true);
    f.ride_out(1, &failed);
    let failed = f.merge_fails(1, true);
    f.ride_out(1, &failed);
    f.merge_fails(1, true);
    f.assert_parked_for_a_person(1, &format!("{REASON}{NOTE}"));

    // The person's retry starts the count over: the next transient failure is retried again.
    retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    f.merge_fails(1, true);
    assert_eq!(f.item(1).shown_state(), "retrying");
    assert_eq!(f.raw(1).payload.transient_retries, 1);
}

/// runkon takes every retry for a person's. The runner's own must not start the limit on send-backs
/// over (#4351), or a PR could go back and forth without end.
#[test]
fn the_runners_own_retry_keeps_counting_the_send_backs() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    f.finish_prepare(1);
    f.sends_back(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.counted_send_backs(1), 1);

    let failed = f.merge_fails(1, true);
    f.ride_out(1, &failed);
    assert_eq!(f.counted_send_backs(1), 1);
}
