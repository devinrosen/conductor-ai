//! Retries, the items behind a parked one, `retry --after`, being-fixed marks and tickets found
//! already fixed.

use super::*;
use crate::queue::{AlreadyFixed, IssueCloser};

const FIXED_BY: &str = "d0e341df (#3624)";
const EVIDENCE: &str = "https://github.com/test/repo/issues/1#issuecomment-9";

/// alpha#1 failed at `verify`, with alpha#2 and beta#1 behind it.
pub(super) fn parked_chain() -> Fixture {
    let f = Fixture::new(2);
    f.add_beta();
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "beta#1");
    f.settle();
    f.run_fails(1, "checks failed");
    assert_eq!(f.state(2), QueueState::Parked);
    f
}

#[test]
fn a_resume_from_a_step_keeps_the_run_and_the_dependents_follow_the_merge() {
    let f = parked_chain();
    let run = f.run_of(1);
    f.retry(1, f.resume_from(1, "verify"));
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Ready);
    assert_eq!(one.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(one.parked_reason, None);

    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("verify".into()))]);
    assert_eq!(f.runs(), 1, "no new run");
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.run_of(1), run);
    assert_ne!(f.state(2), QueueState::Parked);
    assert_ne!(f.item_of("beta#1").state, QueueState::Parked);

    f.to_merging(1);
    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Running);
    assert_ne!(f.item_of("beta#1").state, QueueState::Running);
    assert_eq!(f.notices(PARKED), 1);
}

/// runkon doesn't read a resumed run's end for two minutes, as the row still shows the old one.
#[test]
fn a_resume_that_fails_again_parks_the_item_again() {
    let f = parked_chain();
    let run = f.run_of(1);
    f.retry(1, f.resume_from(1, "verify"));
    f.settle();
    f.wait(130);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', ended_at = ?2 WHERE id = ?1",
            [
                &run,
                &(crate::test_helpers::t0() + Duration::seconds(5)).to_rfc3339(),
            ],
        )
        .unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.state(2), QueueState::Parked);
    assert_eq!(f.park_notices(1), 2, "each park is announced");
}

#[test]
fn a_resume_of_a_run_that_is_gone_parks_the_item() {
    let f = parked_chain();
    let run = f.run_of(1);
    f.retry(1, f.resume_from(1, "verify"));
    f.delete_run(&run);
    f.settle();
    let reason = f.reason(1);
    assert!(reason.contains("no longer exists"), "{reason}");
    assert!(f.fake().resumes.is_empty());
}

#[test]
fn a_resume_is_held_by_usage_and_keeps_its_retry() {
    let f = parked_chain();
    f.retry(1, f.resume_from(1, "verify"));
    let reset = f.now.get() + Duration::seconds(600);
    f.fake().refuse.insert(RESUME.into(), Some(reset));
    f.settle();
    assert!(f.fake().resumes.is_empty());
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Ready);
    assert_eq!(one.resume_from_step.as_deref(), Some("verify"));

    f.fake().refuse.clear();
    f.advance(601);
    f.settle();
    assert_eq!(f.fake().resumes.len(), 1);
}

/// The states in which another item on the base holds a new start for its merge (#3806, #4217).
pub(super) const MERGE_STATES: [QueueState; 4] = [
    QueueState::Approved,
    QueueState::Preparing,
    QueueState::Prepared,
    QueueState::Merging,
];

/// While alpha#`other` is `state`, the new item `new` on its base waits for its merge, in the
/// runner and in `queue status`, and item `n`, which continues its run, doesn't (#4792).
#[track_caller]
pub(super) fn only_the_new_start_waits_for(
    f: &Fixture,
    other: usize,
    n: usize,
    new: usize,
    state: QueueState,
) {
    crate::queue::set_state(&f.conn, &f.item(other).id, state, None).unwrap();
    assert!(f.item(n).continues_run(), "{state}: {:?}", f.item(n));
    let held = super::prepares::start_hold(f, new);
    let reason = format!("alpha#{other} merges into main first");
    assert_eq!(held.as_deref(), Some(reason.as_str()), "{state}");
    assert_eq!(super::prepares::start_hold(f, n), None, "{state}");

    let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
    let entry = |m: usize| {
        let id = f.item(m).id;
        entries.iter().find(|e| e.item.id == id).unwrap().clone()
    };
    let (held, goes_on) = (entry(new), entry(n));
    let ahead = held.waiting_for_merge.as_ref().map(|w| w.item_id.clone());
    assert_eq!(ahead, Some(f.item(other).id), "{state}: {held:?}");
    let text = crate::queue::display::waits_on(&held).unwrap_or_default();
    assert!(
        text.contains(&format!("#{other} to merge")),
        "{state}: {text}"
    );
    assert_eq!(goes_on.waiting_for_merge, None, "{state}: {goes_on:?}");
    let text = crate::queue::display::waits_on(&goes_on).unwrap_or_default();
    assert!(!text.contains("to merge"), "{state}: {text}");
    assert_eq!(
        crate::queue::display::display(&goes_on).label,
        "Ready to continue",
        "{state}"
    );
}

/// A `--from-step` resume continues its run while another item on its base is on its way to
/// merge (#4792): it has its worktree, and gets the new base when its own merge is prepared. A
/// new item on the same base waits, and the runner and `queue status` say the same.
#[test]
fn a_resume_from_a_step_starts_while_another_item_on_its_base_is_approved_preparing_prepared_or_merging(
) {
    for state in MERGE_STATES {
        let f = Fixture::with_slots(3, 2);
        f.settle();
        f.run_fails(2, "checks failed");
        f.retry(2, f.resume_from(2, "verify"));
        f.add("alpha", "3", "main", None);
        only_the_new_start_waits_for(&f, 1, 2, 3, state);
    }

    // As the runner goes: alpha#1 prepares, then merges, and alpha#2 goes on meanwhile.
    let f = Fixture::split(2, 2);
    f.settle();
    let run = f.run_of(2);
    f.run_fails(2, "checks failed");
    f.to_preparing(1);
    f.retry(2, f.resume_from(2, "verify"));
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("verify".into()))]);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.run_of(2), run, "the same run goes on");
    assert_eq!(f.state(1), QueueState::Preparing);

    let f = Fixture::with_slots(2, 2);
    f.settle();
    let run = f.run_of(2);
    f.run_fails(2, "checks failed");
    f.to_merging(1);
    f.retry(2, f.resume_from(2, "verify"));
    f.settle();
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.state(1), QueueState::Merging);
}

/// An item that never ran and one retried with `--start-over` cut a new worktree, so both wait
/// for the merge into their base (#3806).
#[test]
fn a_new_start_and_a_start_over_still_wait_for_the_merge_into_their_base() {
    let f = Fixture::with_slots(3, 2);
    f.settle();
    let old = f.run_of(2);
    f.run_fails(2, "checks failed");
    f.to_merging(1);
    // `queue retry --start-over`: conductor's part forgets the run, which the fixture's
    // `retry` leaves alone.
    crate::queue::retry_item(
        &f.conn,
        "alpha#2",
        &crate::queue::RetryRequest::StartOver,
        &crate::queue::test_support::NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    f.add("alpha", "3", "main", None);
    f.settle();
    let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
    for n in [2, 3] {
        let item = f.item(n);
        assert_eq!(item.state, QueueState::Ready, "{n}");
        assert!(!item.continues_run(), "{n}: {item:?}");
        let entry = entries.iter().find(|e| e.item.id == item.id).unwrap();
        let ahead = entry.waiting_for_merge.as_ref().map(|w| w.item_id.clone());
        assert_eq!(ahead, Some(f.item(1).id), "{n}: {entry:?}");
        assert_eq!(
            crate::queue::display::display(entry).label,
            "Ready to start",
            "{n}"
        );
    }
    assert!(f.fake().resumes.is_empty());

    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Running);
    assert_ne!(f.run_of(2), old, "a new run");
    assert_eq!(f.state(3), QueueState::Running);
    assert!(f.fake().resumes.is_empty());
}

/// A continued item still waits for a free place, for the queue's pause and for the item it
/// was retried `--after` (#4792 leaves only the merge out).
#[test]
fn a_continued_item_still_waits_for_a_slot_a_pause_and_its_after_item() {
    use runkon_queue::{Pause, RunnerStore as _};

    // A free place: alpha#2 took the only one.
    let f = Fixture::with_slots(1, 2);
    f.settle();
    let run = f.run_of(1);
    f.run_fails(1, "checks failed");
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
    f.retry(1, f.resume_from(1, "verify"));
    f.settle();
    assert!(f.fake().resumes.is_empty());
    assert_eq!(f.state(1), QueueState::Ready);
    let entries = crate::queue::snapshot(&f.conn, &f.config).unwrap();
    let entry = entries.iter().find(|e| e.item.id == f.item(1).id).unwrap();
    let shown = crate::queue::display::display(entry);
    assert_eq!(shown.label, "Ready to continue");
    // A `--from-step` resume names its step before what it waits for, as before (#4792).
    assert_eq!(shown.detail.as_deref(), Some("resume from step verify"));
    f.run_fails(2, "checks failed");
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);

    // The queue's pause.
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.run_fails(1, "checks failed");
    f.store
        .set_paused(Some(Pause::new("test", f.now.get())), f.now.get())
        .unwrap();
    f.retry(1, f.resume_from(1, "verify"));
    f.settle();
    assert!(f.fake().resumes.is_empty());
    assert_eq!(f.state(1), QueueState::Ready);
    f.store.set_paused(None, f.now.get()).unwrap();
    f.settle();
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);

    // `--after` another item: not during its merge, only after it.
    let f = first_run_failed();
    let run = f.run_of(1);
    f.retry_after(1, f.resume_from(1, "verify"), 2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Pending);
    f.to_merging(2);
    assert_eq!(f.state(1), QueueState::Pending);
    assert!(f.fake().resumes.is_empty());
    f.finish_merge(2);
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);
}

/// A continued item that goes on during another item's merge and is approved after that PR
/// merged brings the new base in before its own merge: its `prepare-merge` runs first, as for an
/// item that never stopped (#4217).
#[test]
fn a_continued_item_that_is_approved_after_the_other_merged_gets_the_new_base_before_its_merge() {
    use crate::queue::runner::{MERGE_PREPARED_WORKFLOW, PREPARE_WORKFLOW};

    let f = Fixture::split(2, 2);
    f.settle();
    let run = f.run_of(2);
    f.run_fails(2, "checks failed");
    f.to_preparing(1);
    f.retry(2, f.resume_from(2, "verify"));
    f.settle();
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);
    f.finish_prepare(1);
    f.finish_merge(1);

    let two = f.item(2).id;
    let launched = |workflow: &str| f.launches_of(workflow).iter().any(|l| l.item == two);
    assert!(!launched(PREPARE_WORKFLOW));
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Preparing, "{:?}", f.item(2));
    assert!(
        launched(PREPARE_WORKFLOW),
        "its prepare brings the new base in"
    );
    assert!(!launched(MERGE_PREPARED_WORKFLOW), "before its merge");

    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Merging);
    assert!(launched(MERGE_PREPARED_WORKFLOW));
    f.finish_merge(2);
}

#[test]
fn starting_over_makes_a_new_run() {
    let f = parked_chain();
    let old = f.run_of(1);
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_ne!(f.run_of(1), old);
    assert_eq!(f.runs(), 2);
    assert!(f.fake().resumes.is_empty());
}

#[test]
fn a_retry_of_a_merge_park_runs_only_the_merge_again() {
    let f = Fixture::new(1);
    let old = f.to_merging(1);
    f.fail_step(&old, "check-pr-ready", "verify-and-merge: CI failed", 0);
    f.settle();
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_ne!(f.merge_run_of(1), old);
    assert_eq!(f.runs(), 1);
}

#[test]
fn dependents_are_released_when_the_root_leaves_or_is_approved() {
    let f = parked_chain();
    f.remove(1);
    f.settle();
    for label in ["alpha#2", "beta#1"] {
        let item = f.item_of(label);
        assert_ne!(item.state, QueueState::Parked, "{label}");
        assert_eq!(item.parked_on, None, "{label}");
    }

    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    let merge = f.to_merging(1);
    f.stop_run(
        &merge,
        "check-pr-ready",
        "not merged: review pipeline changed; a person must approve the PR on GitHub",
    );
    f.settle();
    assert_eq!(f.state(2), QueueState::Parked);
    f.approve(1);
    f.settle();
    assert_ne!(f.state(2), QueueState::Parked);
}

#[test]
fn a_dependent_of_two_parked_roots_waits_on_the_other_when_one_is_retried() {
    let f = Fixture::with_slots(2, 3);
    f.block("alpha#1", "alpha#3");
    f.block("alpha#2", "alpha#3");
    f.settle();
    f.run_fails(1, "boom");
    f.run_fails(2, "boom");
    assert_eq!(f.state(3), QueueState::Parked);
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    let three = f.item(3);
    assert_eq!(three.state, QueueState::Parked);
    assert_eq!(three.parked_on, Some(f.item(2).id));
    assert_eq!(three.parked_reason.as_deref(), Some("waiting on alpha#2"));
}

#[test]
fn the_empty_notice_fires_once_each_time_the_queue_runs_out() {
    let mut f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.to_merging(1);
    f.finish_merge(1);
    assert_eq!(f.notices(EMPTY), 0, "alpha#2 still runs");
    f.run_fails(2, "boom");
    assert_eq!(f.notices(EMPTY), 1);
    f.settle();
    assert_eq!(f.notices(EMPTY), 1);

    // A runner started on an idle queue says nothing.
    f.restart();
    f.settle();
    assert_eq!(f.notices(EMPTY), 1);

    f.retry(2, RetryOption::RunPhaseAgain);
    f.settle();
    f.run_fails(2, "boom again");
    assert_eq!(f.notices(EMPTY), 2);
}

// ---------------------------------------------------------------------------------------
// `retry --after` and being-fixed marks (#3877)
// ---------------------------------------------------------------------------------------

/// alpha#1 failed at `verify` and alpha#2 runs.
pub(super) fn first_run_failed() -> Fixture {
    let f = Fixture::new(2);
    f.settle();
    f.run_fails(1, "boom");
    assert_eq!(f.state(2), QueueState::Running);
    f
}

#[test]
fn a_retry_after_another_item_starts_over_on_the_new_base() {
    let f = first_run_failed();
    f.retry_after(1, RetryOption::RunPhaseAgain, 2);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.after.unwrap().item_id, f.item(2).id);
    f.to_merging(2);
    assert_eq!(f.state(1), QueueState::Pending);
    assert_eq!(f.runs(), 2);
    assert!(f.fake().base_merges.is_empty());

    f.finish_merge(2);
    let one = f.item(1);
    assert_eq!(f.fake().base_merges, std::slice::from_ref(&one.id));
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.after, None);
    assert_eq!(f.runs(), 3);
}

#[test]
fn a_retry_after_another_item_resumes_the_run_with_a_step() {
    let f = first_run_failed();
    let run = f.run_of(1);
    f.retry_after(1, f.resume_from(1, "verify"), 2);
    assert_eq!(f.item(1).resume_from_step.as_deref(), Some("verify"));
    f.to_merging(2);
    f.finish_merge(2);
    assert_eq!(f.fake().base_merges, [f.item(1).id]);
    assert_eq!(f.fake().resumes, [(run, Some("verify".into()))]);
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_merge_retried_after_another_item_merges_after_it_without_a_base_merge() {
    let f = Fixture::new(2);
    let merge = f.to_merging(1);
    f.fail_step(&merge, "check-pr-ready", "verify-and-merge: CI failed", 0);
    f.settle();
    f.retry_after(1, RetryOption::RunPhaseAgain, 2);
    f.to_merging(2);
    assert_eq!(f.state(1), QueueState::Pending);
    assert_eq!(f.merges().len(), 2);

    f.finish_merge(2);
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.merges()[2], f.item(1).id);
    // verify-and-merge brings the new base in itself.
    assert!(f.fake().base_merges.is_empty());
}

#[test]
fn a_base_that_does_not_merge_into_the_worktree_fails_the_retry() {
    let f = first_run_failed();
    f.retry_after(1, RetryOption::RunPhaseAgain, 2);
    f.fake().base_merge_fails = Some("merging origin/main conflicts in a.rs".into());
    f.to_merging(2);
    f.finish_merge(2);
    let reason = f.reason(1);
    assert!(
        reason.starts_with("couldn't merge main into its worktree after alpha#2 merged: ")
            && reason.contains("a.rs"),
        "{reason}"
    );
    assert_eq!(f.runs(), 2);
}

#[test]
fn a_waiting_retry_fails_with_the_other_item_and_says_why() {
    type End = fn(&Fixture);
    let cases: [(End, &str); 3] = [
        (
            |f| f.run_fails(2, "tests failed"),
            "alpha#2, which it waited on, failed: failed at verify: tests failed",
        ),
        (
            |f| {
                let merge = f.to_merging(2);
                let text = "not merged: review pipeline changed; a person must approve the PR";
                f.stop_run(&merge, "check-pr-ready", text);
            },
            "alpha#2, which it waited on, needs a sign-off",
        ),
        (
            |f| f.remove(2),
            "alpha#2 left the queue before it merged; retry this one again",
        ),
    ];
    for (end, want) in cases {
        let f = first_run_failed();
        f.retry_after(1, RetryOption::RunPhaseAgain, 2);
        end(&f);
        f.settle();
        assert_eq!(f.reason(1), want);
        let one = f.item(1);
        assert_eq!(one.parked_from, Some(ParkedFrom::Run));
        assert_eq!(one.after, None);
        assert_eq!(park_kind(&one), Some(ParkKind::Failed));
        assert_eq!(f.park_notices(1), 2, "announced again: {want}");
    }
}

#[test]
fn an_item_being_fixed_holds_its_dependents_until_its_retry() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.fail_unstarted(1);
    let told = f.notices(PARKED);
    f.mark_fixing(1, "fixing the test on the PR");
    f.settle();
    let one = f.item(1);
    assert_eq!(
        crate::queue::park_kind_at(&one, f.now.get()),
        Some(ParkKind::BeingFixed)
    );
    assert_eq!(one.being_fixed.unwrap().note, "fixing the test on the PR");
    assert_eq!(
        f.item(2).parked_reason.as_deref(),
        Some("waiting on alpha#1")
    );
    assert_eq!(f.runs(), 0);
    assert_eq!(f.notices(PARKED), told);

    f.retry(1, RetryOption::StartOver);
    f.settle();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.being_fixed, None);
}

#[test]
fn a_being_fixed_mark_that_runs_out_is_announced_once() {
    let f = Fixture::new(1);
    f.settle();
    f.run_fails(1, "boom");
    assert_eq!((f.notices(PARKED), f.notices(EMPTY)), (1, 1));
    f.mark_fixing(1, "fixing it");
    f.settle();
    assert_eq!(f.notices(PARKED), 1);

    f.advance(4 * 3600 + 60);
    f.settle();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.being_fixed, None);
    assert!(one.parked_reason.unwrap().contains("boom"));
    // The queue was busy while the fix was under way, and is empty again now.
    assert_eq!((f.notices(PARKED), f.notices(EMPTY)), (2, 2));
    f.settle();
    assert_eq!(f.notices(PARKED), 2);
}

// ---------------------------------------------------------------------------------------
// Tickets a run found already fixed (#3891)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// End item `n`'s run as one whose plan found the ticket already fixed, with the step that
    /// reports it when `report`. Returns the run.
    pub(super) fn finish_already_fixed(&self, n: usize, report: bool) -> String {
        let run = self.run_of(n);
        let step = |name: &str, role: &str, position: i64, output: serde_json::Value| {
            self.conn
                .execute(
                    "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, \
                     status, position, started_at, iteration, markers_out, structured_output) \
                     VALUES (?1, ?2, ?3, ?4, 'completed', ?5, '2026-01-01T00:00:00Z', 0, \
                     '[\"already_fixed\"]', ?6)",
                    rusqlite::params![
                        format!("{run}-{name}"),
                        run,
                        name,
                        role,
                        position,
                        output.to_string()
                    ],
                )
                .unwrap();
        };
        let plan = serde_json::json!({
            "tasks": [],
            "summary": "Already fixed",
            "already_fixed": "- Item one: `src/a.rs:12` does it",
            "fixed_by": FIXED_BY,
        });
        step("plan", "actor", 0, plan);
        if report {
            let report = serde_json::json!({
                "markers": ["already_fixed"],
                "context": "No change needed",
                "comment_url": EVIDENCE,
            });
            step("report-already-fixed", "script", 1, report);
        }
        self.set_run_status(&run, "completed");
        run
    }
}

/// alpha#1's run found it already fixed, with alpha#2 waiting on it. Also the run.
pub(super) fn already_fixed_with_a_dependent() -> (Fixture, String) {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.settle();
    let run = f.finish_already_fixed(1, true);
    f.settle();
    (f, run)
}

#[test]
fn an_already_fixed_run_parks_the_item_for_a_person_to_confirm() {
    let (f, run) = already_fixed_with_a_dependent();
    let one = f.item(1);
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    assert_eq!(park_kind(&one), Some(ParkKind::AlreadyFixed));
    assert_eq!(
        f.reason(1),
        format!(
            "already fixed on main by {FIXED_BY}: confirm and close the issue \
             (evidence: {EVIDENCE})"
        )
    );
    assert_eq!(
        one.already_fixed,
        Some(AlreadyFixed {
            run_id: run,
            base: "main".into(),
            fixed_by: Some(FIXED_BY.into()),
            comment_url: Some(EVIDENCE.into()),
        })
    );
    assert!(f.merges().is_empty());
    assert_eq!(f.park_notices(1), 1);
    assert_eq!(f.item(2).parked_on, Some(one.id));

    // Without its report step, the evidence is named by the run.
    let f = Fixture::new(1);
    f.settle();
    let run = f.finish_already_fixed(1, false);
    f.settle();
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::AlreadyFixed));
    let reason = f.reason(1);
    assert!(
        reason.ends_with(&format!("(evidence: run {run})")),
        "{reason}"
    );
}

#[test]
fn an_already_fixed_plan_followed_by_a_later_step_parks_as_failed() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.finish_already_fixed(1, false);
    f.conn
        .execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration) \
             VALUES (?1, ?2, 'implement', 'actor', 'completed', 1, '2026-01-01T00:00:00Z', 0)",
            [&format!("{run}-implement"), &run],
        )
        .unwrap();
    f.review(&run, false);
    f.settle();
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.already_fixed, None);
}

/// Counts the issues it closes, or fails.
struct FakeCloser {
    fails: bool,
    closed: RefCell<Vec<(String, String)>>,
}

impl FakeCloser {
    fn new(fails: bool) -> Self {
        Self {
            fails,
            closed: RefCell::default(),
        }
    }
}

impl IssueCloser for FakeCloser {
    fn close_issue(&self, _: &str, issue: &str, comment: &str) -> Result<()> {
        if self.fails {
            return Err(ConductorError::TicketSync("HTTP 403".into()));
        }
        self.closed
            .borrow_mut()
            .push((issue.into(), comment.into()));
        Ok(())
    }
}

#[test]
fn closing_as_fixed_closes_the_issue_and_its_dependent_starts() {
    let (f, _) = already_fixed_with_a_dependent();
    let closer = FakeCloser::new(false);
    assert!(f.host.close_as_fixed(&f.id(1), &closer).unwrap());
    {
        let closed = closer.closed.borrow();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].0, "1");
        assert!(closed[0].1.contains(EVIDENCE), "{}", closed[0].1);
    }
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Closed);
    assert_eq!(one.parked_reason, None);
    assert!(one.already_fixed.is_some(), "why it was closed stays");
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
}

#[test]
fn closing_as_fixed_leaves_another_trackers_ticket_to_a_person() {
    let (f, _) = already_fixed_with_a_dependent();
    f.conn
        .execute(
            "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
            [f.item(1).ticket_id],
        )
        .unwrap();
    let closer = FakeCloser::new(true);
    assert!(!f.host.close_as_fixed(&f.id(1), &closer).unwrap());
    assert_eq!(f.state(1), QueueState::Closed);
}

#[test]
fn closing_as_fixed_changes_nothing_when_it_fails_or_is_refused() {
    let (f, _) = already_fixed_with_a_dependent();
    let before = (f.raw(1), f.raw(2));
    let error = f
        .host
        .close_as_fixed(&f.id(1), &FakeCloser::new(true))
        .unwrap_err();
    assert!(error.to_string().contains("HTTP 403"), "{error}");
    assert_eq!((f.raw(1), f.raw(2)), before);

    let f = parked_chain();
    let closer = FakeCloser::new(false);
    f.host.close_as_fixed(&f.id(1), &closer).unwrap_err();
    assert!(closer.closed.borrow().is_empty());
    assert_eq!(f.state(1), QueueState::Parked);
}

#[test]
fn starting_an_already_fixed_item_over_clears_its_marker() {
    let (f, _) = already_fixed_with_a_dependent();
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.already_fixed, None);
}

/// A dismissed run isn't resumed: the host refuses it and launches nothing (#4078).
#[test]
fn the_host_refuses_to_resume_a_dismissed_run() {
    use runkon_queue::QueueHost as _;
    let f = parked_chain();
    let run = f.run_of(1);
    crate::workflow::dismiss_run(&f.conn, &run, true).unwrap();
    let resume = RunResume {
        reason: ResumeReason::Died,
        pool_priority: 0,
        agent_pool: None,
        start_place: None,
        gate_place: None,
    };
    let err = f.host.resume_run(&run, &resume).unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("conductor workflow dismiss {run} --undo")),
        "{err}"
    );
    assert!(f.fake().resumes.is_empty());

    crate::workflow::dismiss_run(&f.conn, &run, false).unwrap();
    f.host.resume_run(&run, &resume).unwrap();
    assert_eq!(f.fake().resumes.len(), 1, "an undismissed run resumes");
}

// ---------------------------------------------------------------------------------------
// Fixing a PR from a rejected person gate's note (#4251)
// ---------------------------------------------------------------------------------------

mod fix_from_note {
    use super::*;
    use crate::queue::runner::PREPARE_WORKFLOW;
    use crate::queue::{
        retry_item, retry_item_after, retry_plan, IssueCloser, RetryAction, RetryRequest,
    };
    use crate::test_helpers::insert_test_pushback_gate;

    const NOTE: &str = "Say \"Retry\" on the button,\nnot \"Try again\".";
    const GATE_PROMPT: &str = "1. The button reads well on a phone.\n   Tried: the simulator only.";

    /// An [`IssueCloser`] for retries that never close an issue.
    struct NoClose;

    impl IssueCloser for NoClose {
        fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
            panic!("closed issue {issue} unexpectedly")
        }
    }

    impl Fixture {
        /// Give alpha a `workflow` that declares the note's inputs, or not with `note_inputs`
        /// false (a pipeline base from before them).
        fn note_workflow(&self, workflow: &str, note_inputs: bool) {
            let dir = self.alpha_dir.path().join(".conductor/workflows");
            std::fs::create_dir_all(&dir).unwrap();
            let inputs = if note_inputs {
                "    person_note default = \"\"\n    note_prompt default = \"\"\n"
            } else {
                ""
            };
            std::fs::write(
                dir.join(format!("{workflow}.wf")),
                format!(
                    "workflow {workflow} {{\n  meta {{\n    description = \"test\"\n    \
                     trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    \
                     sign_off default = \"false\"\n{inputs}  }}\n  script check {{\n    \
                     run = \"true.sh\"\n  }}\n}}\n"
                ),
            )
            .unwrap();
        }

        /// A person rejects the `human_review` gate in `gate_run` with `note`, and `run` (the
        /// gate's own run, or the `verify-and-merge` above it) stops for it.
        fn rejects(&self, run: &str, gate_run: &str, note: Option<&str>) {
            let gate = format!("{gate_run}-human-review");
            insert_test_pushback_gate(
                &self.conn,
                &gate,
                gate_run,
                5,
                "2026-01-01T00:00:00Z",
                "failed",
                Some("person"),
                Some("2026-01-01T00:00:01Z"),
                note,
            );
            self.conn
                .execute(
                    "UPDATE workflow_run_steps SET gate_prompt = ?2 WHERE id = ?1",
                    [&gate, GATE_PROMPT],
                )
                .unwrap();
            let reason = match note {
                Some(n) => format!("not merged: rejected at human_review: {n}"),
                None => "not merged: rejected at human_review".to_string(),
            };
            self.stop_run(run, "record-rejection", &reason);
            self.settle();
        }

        /// Alpha with the split, item 1 parked by a person's rejection with `note` in its
        /// `prepare-merge` run, which is returned.
        fn rejected_in_prepare(note: Option<&str>, note_inputs: bool) -> (Self, String) {
            let f = Self::split(1, 1);
            f.note_workflow(PREPARE_WORKFLOW, note_inputs);
            let prepare = f.to_preparing(1);
            f.rejects(&prepare, &prepare, note);
            assert_eq!(f.state(1), QueueState::Parked);
            assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));
            (f, prepare)
        }

        fn retry_actions(&self, n: usize) -> Vec<RetryAction> {
            retry_plan(&self.conn, &self.item(n))
                .unwrap()
                .unwrap()
                .options
                .iter()
                .map(|o| o.action)
                .collect()
        }
    }

    fn input<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
        launch.inputs.get(name).map(String::as_str)
    }

    #[test]
    fn a_rejection_with_a_note_offers_the_fix_first_and_passes_the_note_to_prepare_merge() {
        let (f, prepare) = Fixture::rejected_in_prepare(Some(NOTE), true);
        assert_eq!(
            f.retry_actions(1),
            [RetryAction::FixFromNote, RetryAction::MergeAgain]
        );
        let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
        assert_eq!(
            plan.command("alpha#1"),
            "conductor queue retry alpha#1 --fix-from-note"
        );

        let outcome = retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        assert_eq!(outcome.action, RetryAction::FixFromNote);
        assert!(
            outcome.message(true).contains("prepare-merge runs again"),
            "{}",
            outcome.message(true)
        );
        let one = f.item(1);
        assert_eq!(one.state, QueueState::Approved);
        assert_eq!(one.fix_from_note.map(|n| n.run_id), Some(prepare.clone()));

        f.settle();
        assert_eq!(f.state(1), QueueState::Preparing);
        let launches = f.launches_of(PREPARE_WORKFLOW);
        assert_eq!(launches.len(), 2);
        assert_eq!(input(&launches[1], "person_note"), Some(NOTE));
        assert_eq!(input(&launches[1], "note_prompt"), Some(GATE_PROMPT));
        assert_eq!(input(&launches[0], "person_note"), None);
        // Consumed by the launch: a later run is a plain one.
        assert_eq!(f.item(1).fix_from_note, None);

        // Rejected again without a note this time: only merge_again, whose run has no note.
        let again = f.prepare_run_of(1);
        assert_ne!(again, prepare);
        f.rejects(&again, &again, None);
        assert_eq!(f.retry_actions(1), [RetryAction::MergeAgain]);
        retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::MergeAgain,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        f.settle();
        let launches = f.launches_of(PREPARE_WORKFLOW);
        assert_eq!(launches.len(), 3);
        assert_eq!(input(&launches[2], "person_note"), None);
        assert_eq!(input(&launches[2], "note_prompt"), None);
    }

    #[test]
    fn a_rejection_without_a_note_offers_only_merge_again_and_refuses_the_fix() {
        for note in [None, Some(""), Some("  \n ")] {
            let (f, _) = Fixture::rejected_in_prepare(note, true);
            assert_eq!(f.retry_actions(1), [RetryAction::MergeAgain], "{note:?}");
            let err = retry_item(
                &f.conn,
                "alpha#1",
                &RetryRequest::FixFromNote,
                &NoClose,
                crate::queue::Actor::Person,
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("the rejection has no note to fix from"),
                "{note:?}: {err}"
            );
            assert_eq!(f.state(1), QueueState::Parked, "nothing is written");
        }
    }

    #[test]
    fn a_failure_that_isnt_a_rejection_has_no_note_to_fix_from() {
        let (f, _) = Fixture::rejected_in_prepare(Some(NOTE), true);
        // The same gate, but the item parked for another reason, as after a declined fix.
        let prepare = f.prepare_run_of(1);
        retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::MergeAgain,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        f.settle();
        let again = f.prepare_run_of(1);
        assert_ne!(again, prepare);
        f.stop_run(
            &again,
            "check-pr-ready",
            "not merged: required checks failing: Test",
        );
        f.settle();
        assert_eq!(f.state(1), QueueState::Parked);
        assert_eq!(f.retry_actions(1), [RetryAction::MergeAgain]);
        let err = retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("the rejection has no note to fix from"),
            "{err}"
        );
    }

    #[test]
    fn a_ticket_run_failure_refuses_the_fix() {
        let f = parked_chain();
        let err = retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("didn't fail in its merge"), "{err}");
    }

    #[test]
    fn the_fix_doesnt_go_with_after() {
        let (f, _) = Fixture::rejected_in_prepare(Some(NOTE), true);
        let err = retry_item_after(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            Some("alpha#1"),
            crate::queue::Actor::Person,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--after doesn't go with fixing"), "{err}");
        assert_eq!(f.state(1), QueueState::Parked);
        assert_eq!(f.item(1).fix_from_note, None);
    }

    #[test]
    fn a_prepare_merge_without_the_note_input_parks_the_item_again() {
        let (f, _) = Fixture::rejected_in_prepare(Some(NOTE), false);
        retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        f.settle();
        assert_eq!(f.state(1), QueueState::Parked);
        let reason = f.reason(1);
        assert!(reason.contains("has no person_note input"), "{reason}");
        assert_eq!(
            f.launches_of(PREPARE_WORKFLOW).len(),
            1,
            "no plain merge again"
        );
        // A merge again still runs, and the fix is forgotten.
        retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::MergeAgain,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        assert_eq!(f.item(1).fix_from_note, None);
        f.settle();
        assert_eq!(f.state(1), QueueState::Preparing);
    }

    #[test]
    fn verify_and_merge_reads_the_gate_in_its_prepare_merge_child() {
        let f = Fixture::new(1);
        f.note_workflow(MERGE_WORKFLOW, true);
        let merge = f.to_merging(1);
        let worktree = f.item(1).worktree_id.unwrap();
        let child = seed_workflow_run_on_worktree(
            &f.conn,
            &worktree,
            PREPARE_WORKFLOW,
            WorkflowRunStatus::Stopped,
            Some(&merge),
            None,
        );
        f.rejects(&merge, &child, Some(NOTE));
        assert_eq!(f.state(1), QueueState::Parked);
        assert_eq!(
            f.retry_actions(1),
            [RetryAction::FixFromNote, RetryAction::MergeAgain]
        );

        retry_item(
            &f.conn,
            "alpha#1",
            &RetryRequest::FixFromNote,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        assert_eq!(
            f.item(1).fix_from_note.map(|n| n.run_id),
            Some(merge.clone())
        );
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging);
        assert_ne!(f.merge_run_of(1), merge);
        assert_eq!(f.merge_input(1, "person_note").as_deref(), Some(NOTE));
        assert_eq!(
            f.merge_input(1, "note_prompt").as_deref(),
            Some(GATE_PROMPT)
        );
        assert_eq!(f.merge_input(0, "person_note"), None);
        assert_eq!(f.item(1).fix_from_note, None);
    }
}

// ---------------------------------------------------------------------------------------
// Continuing a fix that a merge run committed and didn't push (#4766)
// ---------------------------------------------------------------------------------------

mod continue_fix {
    use super::*;
    use crate::queue::runner::{CONTINUE_FIX_INPUT, PREPARE_WORKFLOW};
    use crate::queue::{retry_item, retry_plan, IssueCloser, RetryAction, RetryRequest};
    use crate::test_helpers::{git_fixture, git_rev, write_fixture};

    struct NoClose;

    impl IssueCloser for NoClose {
        fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
            panic!("closed issue {issue} unexpectedly")
        }
    }

    /// The worktree of an item, as a merge run left it: the PR head `head` with the fix agent's
    /// commit `fix` on top, committed and not pushed.
    struct Checkout {
        dir: tempfile::TempDir,
        head: String,
        fix: String,
    }

    impl Checkout {
        fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
            write_fixture(dir, file, text);
            git_fixture(dir, &["add", "-A"]);
            git_fixture(dir, &["commit", "-q", "-m", message]);
            git_rev(dir, "HEAD")
        }
    }

    impl Fixture {
        /// Give alpha a `prepare-merge` that declares the continue_fix input, or not with
        /// `continues` false (a pipeline base from before it).
        fn continue_workflow(&self, continues: bool) {
            let dir = self.alpha_dir.path().join(".conductor/workflows");
            std::fs::create_dir_all(&dir).unwrap();
            let input = if continues {
                "    continue_fix default = \"\"\n"
            } else {
                ""
            };
            std::fs::write(
                dir.join(format!("{PREPARE_WORKFLOW}.wf")),
                format!(
                    "workflow {PREPARE_WORKFLOW} {{\n  meta {{\n    description = \"test\"\n    \
                     trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    \
                     sign_off default = \"false\"\n{input}  }}\n  script check {{\n    \
                     run = \"true.sh\"\n  }}\n}}\n"
                ),
            )
            .unwrap();
        }

        /// Item 1's `prepare-merge` run is interrupted between the fix commit and the push: its
        /// `fix-failed-verification` child recorded the fix at check-acceptance-fix, its verify
        /// ended without a result and push-acceptance-fix never ran. The item's worktree is the
        /// PR head with the fix on top. Returns the checkout and the fix run.
        fn interrupted_before_the_push(&self, continues: bool) -> (Checkout, String) {
            self.continue_workflow(continues);
            let prepare = self.to_preparing(1);
            let dir = tempfile::tempdir().unwrap();
            git_fixture(dir.path(), &["init", "-q"]);
            let head = Checkout::commit(dir.path(), "a.txt", "feature\n", "feature");
            let fix = Checkout::commit(dir.path(), "a.txt", "fixed\n", "fix: the failed criterion");
            let worktree = self.item(1).worktree_id.unwrap();
            self.conn
                .execute(
                    "UPDATE worktrees SET path = ?2 WHERE id = ?1",
                    [worktree.as_str(), dir.path().to_str().unwrap()],
                )
                .unwrap();

            let fix_run = format!("{prepare}-fix");
            crate::test_helpers::insert_interrupted_fix_run(
                &self.conn, &prepare, &fix_run, &head, &fix,
            );
            self.fail_step(
                &prepare,
                "workflow:fix-failed-verification",
                "Sub-workflow 'fix-failed-verification' failed",
                0,
            );
            self.settle();
            assert_eq!(self.state(1), QueueState::Parked);
            assert_eq!(self.item(1).parked_from, Some(ParkedFrom::Merge));
            (Checkout { dir, head, fix }, fix_run)
        }

        /// The recommended retry, the one `queue show` and `queue status` name, without options.
        fn retries_as_recommended(&self) {
            let outcome = retry_item(
                &self.conn,
                "alpha#1",
                &RetryRequest::Default,
                &NoClose,
                crate::queue::Actor::Person,
            )
            .unwrap();
            assert_eq!(outcome.action, RetryAction::MergeAgain);
            self.settle();
        }
    }

    fn continue_input(f: &Fixture) -> Option<serde_json::Value> {
        let launches = f.launches_of(PREPARE_WORKFLOW);
        let last = launches.last().unwrap();
        last.inputs
            .get(CONTINUE_FIX_INPUT)
            .map(|v| serde_json::from_str(v).unwrap())
    }

    /// The test of an interruption between the fix commit and the push: the retry `queue show`
    /// recommends says it continues the fix, names the commit, and its launch passes the recorded
    /// fix to `prepare-merge`, which verifies, pushes and reviews it before the merge checks.
    #[test]
    fn an_interruption_between_the_fix_commit_and_the_push_is_continued_by_the_recommended_retry() {
        let f = Fixture::split(1, 1);
        let (checkout, fix_run) = f.interrupted_before_the_push(true);

        let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
        assert_eq!(plan.command("alpha#1"), "conductor queue retry alpha#1");
        let again = plan.recommended().unwrap();
        assert_eq!(again.action, RetryAction::MergeAgain);
        assert!(
            again.description.starts_with(&format!(
                "Continues the fix that run {fix_run} committed and didn't push: builds and tests \
                 its unpushed commits `{}` fix: the failed criterion, pushes them, reviews them",
                &checkout.fix[..7]
            )),
            "{}",
            again.description
        );
        assert_eq!(plan.hand_step, None);

        f.retries_as_recommended();
        assert_eq!(f.state(1), QueueState::Preparing);
        let input = continue_input(&f).expect("the launch continues the fix");
        assert_eq!(input["run_id"], fix_run.as_str());
        assert_eq!(input["head_sha"], checkout.head.as_str());
        assert_eq!(input["fix_head"], checkout.fix.as_str());
        assert_eq!(input["pr_number"], "7");
        let commits: serde_json::Value =
            serde_json::from_str(input["fix_commits"].as_str().unwrap()).unwrap();
        assert_eq!(commits[0]["subject"], "fix: the failed criterion");
        // The first preparation had nothing to continue.
        assert_eq!(
            f.launches_of(PREPARE_WORKFLOW)[0]
                .inputs
                .get(CONTINUE_FIX_INPUT),
            None
        );
    }

    /// A commit that isn't the fix's is refused as before: the retry isn't offered as a
    /// continuation, its description names the commits, a step by hand comes first, and the launch
    /// passes nothing.
    #[test]
    fn a_commit_the_fix_didnt_make_is_not_continued() {
        let f = Fixture::split(1, 1);
        let (checkout, fix_run) = f.interrupted_before_the_push(true);
        let mine = Checkout::commit(checkout.dir.path(), "b.txt", "b\n", "a hand commit");

        let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
        let again = plan.recommended().unwrap();
        assert_eq!(again.action, RetryAction::MergeAgain);
        let text = &again.description;
        assert!(
            text.starts_with(
                "Runs the merge checks again, which refuse until the local branch is the PR head"
            ),
            "{text}"
        );
        assert!(
            text.contains(&format!("run {fix_run} committed can't be continued")),
            "{text}"
        );
        assert!(
            text.contains(&format!("`{}` a hand commit", &mine[..7])),
            "{text}"
        );
        let step = plan.hand_step.expect("a step by hand");
        assert!(
            step.command.ends_with("push origin HEAD:'feat/test'"),
            "{}",
            step.command
        );
        assert!(step
            .does
            .contains(&format!("reset --hard {}", &checkout.head[..7])));

        f.retries_as_recommended();
        assert_eq!(continue_input(&f), None);
    }

    /// A branch that diverged from the PR head the fix was made on is refused too.
    #[test]
    fn a_diverged_branch_is_not_continued() {
        let f = Fixture::split(1, 1);
        let (checkout, _) = f.interrupted_before_the_push(true);
        let dir = checkout.dir.path();
        git_fixture(dir, &["checkout", "-q", "--orphan", "other"]);
        Checkout::commit(dir, "c.txt", "c\n", "another history");

        let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
        let text = &plan.recommended().unwrap().description;
        assert!(text.contains("diverged from the PR head"), "{text}");
        assert!(plan.hand_step.is_some());

        f.retries_as_recommended();
        assert_eq!(continue_input(&f), None);
    }

    /// A pipeline base whose `prepare-merge` has no continue_fix input runs a plain merge again,
    /// which refuses the branch with its commits named.
    #[test]
    fn a_prepare_merge_without_the_input_gets_none() {
        let f = Fixture::split(1, 1);
        // Kept until the end: the worktree is still the fix at the launch.
        let (_checkout, _) = f.interrupted_before_the_push(false);
        f.retries_as_recommended();
        assert_eq!(f.state(1), QueueState::Preparing);
        assert_eq!(continue_input(&f), None);
    }
}
