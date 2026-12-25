//! Merges: their lane, how a merge run's end is read, the sign-off, usage, starts that fail,
//! merges made outside the queue and the base checks after one.

use runkon_pool::PoolKey;

use super::*;
use crate::queue::{retry_plan, snapshot, snapshot_at, RetryAction, WaitingForMerge};
use crate::test_helpers::write_merge_def_that_asks;
use crate::waits::{ResourceWait, Wait};
use crate::workflow::WorkflowStepStatus;

const REFUSED: &str = "verify-and-merge: required checks failing: Test";
const NEEDS_SIGN_OFF: &str =
    "not merged: review pipeline changed; a person must approve the PR on GitHub";

impl Fixture {
    /// End the merge run as failed, with the failed step's text.
    fn fail_merge(&self, run: &str, text: &str) {
        self.fail_step(run, "check-pr-ready", text, 0);
        self.settle();
    }

    /// alpha#1 merges while alpha#2, whose run ended later, is approved.
    fn one_merging_and_one_approved(n: usize) -> Self {
        let f = Self::with_slots(2, n);
        f.to_merging(1);
        f.finish_approved(2);
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging);
        assert_eq!(f.state(2), QueueState::Approved);
        f
    }

    /// alpha#1's merge completes.
    fn first_merges(&self) {
        self.set_run_status(&self.merge_run_of(1), "completed");
        self.settle();
        assert_eq!(self.state(1), QueueState::Merged);
    }
}

#[test]
fn an_approved_item_is_merged_and_its_dependent_starts() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.to_merging(1);
    assert_eq!(f.runs(), 1);
    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Running);
    let inputs = &f.launches_of(MERGE_WORKFLOW)[0].inputs;
    assert_eq!(inputs.get("ticket_id"), Some(&f.item(1).ticket_id));
}

#[test]
fn a_merge_asks_for_a_milestone_sync_of_its_repo_only() {
    let requested = |f: &Fixture| {
        let requested = crate::milestones::SyncReason::Requested;
        crate::milestones::repos_to_sync(&f.conn, requested, f.now.get()).unwrap()
    };
    let f = Fixture::new(2);
    f.add_beta();
    f.to_merging(1);
    assert_eq!(requested(&f), Vec::<String>::new());
    f.finish_merge(1);
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(requested(&f), [f.item(1).repo_id]);
}

#[test]
fn one_merge_runs_per_repo_and_base_outside_the_ticket_runs() {
    let f = Fixture::with_slots(3, 2);
    f.add_beta();
    f.settle();
    f.finish_approved(1);
    f.finish_approved(2);
    let beta = f.item_of("beta#1").workflow_run_id.unwrap();
    f.set_run_status(&beta, "completed");
    f.review(&beta, true);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.item_of("beta#1").state, QueueState::Merging);

    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Merging);
}

#[test]
fn a_merge_holds_only_items_with_its_repo_and_base() {
    let f = Fixture::new(2);
    f.add("alpha", "3", "release/1.0", None);
    f.add_beta();
    f.settle();
    f.pools
        .set_capacity(&PoolKey::from("agent"), 2, None, f.now.get())
        .unwrap();
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Ready);
    assert_eq!(f.state(3), QueueState::Running);
    assert_eq!(f.item_of("beta#1").state, QueueState::Running);
}

#[test]
fn a_merge_waiting_at_a_gate_lets_the_next_item_start_until_it_is_answered() {
    let f = Fixture::new(3);
    // Only a run that can take a moved base lets the next item start.
    f.merges_yield_at_gates();
    let merge = f.to_merging(1);
    f.open_gate(&merge);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Running);

    f.answer_gate(&merge);
    f.set_run_status(&f.run_of(2), "cancelled");
    f.settle();
    assert_eq!(f.state(2), QueueState::Parked);
    assert_eq!(f.state(3), QueueState::Ready);
}

impl Fixture {
    /// alpha#1's merge gave its place up at a gate, and alpha#2 merges meanwhile. Returns both
    /// merge runs.
    fn one_passed_at_a_gate(n: usize) -> (Self, String, String) {
        let f = Self::with_slots(3, n);
        f.merges_yield_at_gates();
        let first = f.to_merging(1);
        f.finish_approved(2);
        f.settle();
        assert_eq!(f.state(2), QueueState::Approved);
        f.open_gate(&first);
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging);
        assert_eq!(f.state(2), QueueState::Merging);
        let second = f.merge_run_of(2);
        (f, first, second)
    }

    /// The merge that `queue status` says item `n` waits for.
    fn waiting_for_merge(&self, n: usize) -> Option<WaitingForMerge> {
        self.waiting_for_merge_of_id(self.item(n).id)
    }

    /// The merge that `queue status` says the item with `id` waits for.
    fn waiting_for_merge_of_id(&self, id: String) -> Option<WaitingForMerge> {
        let entries = snapshot(&self.conn, &self.config).unwrap();
        let mut entries = entries.into_iter();
        entries.find(|e| e.item.id == id)?.waiting_for_merge
    }
}

#[test]
fn another_approved_item_merges_while_a_merge_waits_at_a_gate() {
    let (f, first, second) = Fixture::one_passed_at_a_gate(2);
    assert_ne!(first, second);
    assert!(!f.has_merge_place(1) && f.has_merge_place(2));
    f.finish_merge(2);
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.merge_run_of(1), first);
}

#[test]
fn an_answered_merge_waits_while_another_one_runs() {
    let (f, first, _) = Fixture::one_passed_at_a_gate(2);
    assert_eq!(f.waiting_for_merge(1), None);

    assert_eq!(f.answers(&first, true), AfterAnswer::WaitsForMerge);
    f.goes_on(&first);
    f.settle();
    assert!(f.resumed().is_empty());
    assert!(!f.has_merge_place(1));
    let ahead = f.waiting_for_merge(1).unwrap();
    assert_eq!(ahead.item_id, f.item(2).id);
    assert_eq!(ahead.answered_step.as_deref(), Some("plan-approval"));

    f.finish_merge(2);
    assert_eq!(f.resumed(), [first]);
    assert!(f.has_merge_place(1));
    assert_eq!(f.waiting_for_merge(1), None);
    f.finish_merge(1);
}

#[test]
fn a_rejected_merge_waits_for_its_turn_like_an_approved_one() {
    let (f, first, _) = Fixture::one_passed_at_a_gate(2);
    assert_eq!(f.answers(&first, false), AfterAnswer::WaitsForMerge);
    f.goes_on(&first);
    f.settle();
    assert!(f.resumed().is_empty());

    f.finish_merge(2);
    assert_eq!(f.resumed(), [first.as_str()]);
    let text = "not merged: rejected at human_review: not yet";
    f.stop_run(&first, "record-rejection", text);
    f.settle();
    assert_eq!(f.reason(1), format!("verify-and-merge: {text}"));
}

#[test]
fn an_answered_merge_goes_before_a_new_one() {
    // Answered before the runner's next poll, so the new merge has lost its turn.
    let f = Fixture::with_slots(2, 2);
    f.merges_yield_at_gates();
    let first = f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    f.open_gate(&first);
    assert_eq!(f.answers(&first, true), AfterAnswer::Continues);
    f.goes_on(&first);
    f.settle();
    assert!(f.has_merge_place(1));
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.merges().len(), 1);

    // Answered while one merges: before the next that is approved already.
    let (f, first, _) = Fixture::one_passed_at_a_gate(3);
    f.finish_approved(3);
    f.settle();
    assert_eq!(f.state(3), QueueState::Approved);
    assert_eq!(f.answers(&first, true), AfterAnswer::WaitsForMerge);
    f.goes_on(&first);
    f.finish_merge(2);
    assert_eq!(f.resumed(), [first]);
    assert!(f.has_merge_place(1));
    assert_eq!(f.state(3), QueueState::Approved);
    f.finish_merge(1);
    assert_eq!(f.state(3), QueueState::Merging);
}

/// Its new engine skips the answered gate, as the answer is kept, and stops until the merge place
/// is free.
#[test]
fn a_dead_answered_merge_waits_for_its_turn() {
    let (f, first, _) = Fixture::one_passed_at_a_gate(2);
    f.kill_engine(&first);
    assert_eq!(f.answers(&first, true), AfterAnswer::WaitsForMerge);
    f.settle();
    assert_eq!(f.resumed(), [first.as_str()]);
    assert_eq!(f.run_status(&first).as_deref(), Some("waiting"));
    assert!(!f.has_merge_place(1));

    f.finish_merge(2);
    assert_eq!(f.resumed(), [first.as_str(), first.as_str()]);
    assert_eq!(f.run_status(&first).as_deref(), Some("running"));
    assert!(f.has_merge_place(1));
    let steps = crate::workflow::get_workflow_steps(&f.conn, &first).unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].status, WorkflowStepStatus::Completed);
}

#[test]
fn a_night_without_polls_costs_a_merge_neither_its_place_nor_an_attempt() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.advance(8 * 3600);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert!(f.has_merge_place(1));
    assert!(f.raw(1).attempts.is_empty());
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.merges().len(), 1);
}

/// Without a `sync-base` step the merge would go on with a base it never saw.
#[test]
fn a_merge_whose_workflow_does_not_sync_the_base_keeps_its_place_at_a_gate() {
    let f = Fixture::one_merging_and_one_approved(2);
    let first = f.merge_run_of(1);
    f.open_gate(&first);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Approved);
    assert!(f.has_merge_place(1));

    assert_eq!(f.answers(&first, true), AfterAnswer::Continues);
    f.goes_on(&first);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.merges().len(), 1);
}

/// How each ending of a merge run that isn't a merge parks its item.
#[test]
fn a_merge_run_that_does_not_merge_parks_the_item_with_its_reason() {
    type End = fn(&Fixture, &str, &str);
    let failed: End = |f, run, text| {
        let text = format!("Script 'check-pr-ready' exited with code 1\n{text}");
        f.fail_step(run, "check-pr-ready", &text, 0);
    };
    let stopped: End = |f, run, text| f.stop_run(run, "check-pr-ready", text);
    let rejected: End = |f, run, text| f.stop_run(run, "record-rejection", text);
    let cancelled: End = |f, run, _| f.set_run_status(run, "cancelled");
    let missing: End = |f, run, _| f.delete_run(run);
    let legacy_sign_off = format!("conductor-stop: {NEEDS_SIGN_OFF}");
    // (how the run ended, its text, the reason, whether it asks for a sign-off)
    let cases: [(End, &str, &str, bool); 11] = [
        (failed, REFUSED, REFUSED, false),
        (
            failed,
            "acceptance not met: criterion 2",
            "verify-and-merge: acceptance not met: criterion 2",
            false,
        ),
        (
            stopped,
            "not merged: required checks failing: Test",
            "verify-and-merge: not merged: required checks failing: Test",
            false,
        ),
        // A run recorded before runs could stop (#3747).
        (
            failed,
            "conductor-stop: not merged: required checks failing: Test",
            "verify-and-merge: not merged: required checks failing: Test",
            false,
        ),
        (
            rejected,
            "not merged: rejected at human_review: the button is cut off on a phone",
            "verify-and-merge: not merged: rejected at human_review: \
             the button is cut off on a phone",
            false,
        ),
        (
            rejected,
            "not merged: rejected at human_review: a person must approve the new colours first",
            "verify-and-merge: not merged: rejected at human_review: \
             a person must approve the new colours first",
            false,
        ),
        (
            cancelled,
            "",
            "the verify-and-merge run was cancelled",
            false,
        ),
        (
            missing,
            "",
            "the verify-and-merge run no longer exists",
            false,
        ),
        (
            stopped,
            NEEDS_SIGN_OFF,
            "conductor queue approve alpha#1",
            true,
        ),
        (
            failed,
            legacy_sign_off.as_str(),
            "conductor queue approve alpha#1",
            true,
        ),
        (
            failed,
            "verify-and-merge: review pipeline changed; a person must approve the PR on GitHub, \
             or re-run with confirm=true",
            "conductor queue approve alpha#1",
            true,
        ),
    ];
    for (end, text, want, sign_off) in cases {
        let f = Fixture::new(1);
        let run = f.to_merging(1);
        end(&f, &run, text);
        f.settle();
        let reason = f.reason(1);
        if sign_off {
            assert!(reason.contains(want), "{reason}");
        } else {
            assert_eq!(reason, want);
        }
        let one = f.item(1);
        assert_eq!(one.parked_from, Some(ParkedFrom::Merge), "{want}");
        assert_eq!(one.sign_off, sign_off.then_some(SignOff::Needed), "{want}");
        assert_eq!(f.park_notices(1), 1, "{want}");
        assert_eq!(f.merges().len(), 1, "parked items are left alone");
    }
}

#[test]
fn a_merge_that_parks_stops_holding_the_next_item() {
    let f = Fixture::new(2);
    let run = f.to_merging(1);
    f.fail_merge(&run, REFUSED);
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.state(2), QueueState::Running);
}

#[test]
fn a_merge_run_with_a_usage_limit_resume_pending_stays_merging() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'usage limit', \
             resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.notices(PARKED), 0);
}

/// A failed merge is never resumed, so its run ends cancelled and the retry runs the merge again
/// (#4361).
#[test]
fn a_merge_that_waits_for_a_usage_reset_runs_again_after_a_cancel_and_a_retry() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_step(&run, "resolve-conflicts", "You've hit your 5-hour limit", 0);
    f.waits_for_usage_reset(&run);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);

    crate::workflow::cancel_run(&f.conn, &run, "Cancelled by user").unwrap();
    assert_eq!(f.run_status(&run).as_deref(), Some("cancelled"));
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    let one = f.item(1);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    let plan = retry_plan(&f.conn, &one).unwrap().unwrap();
    let actions: Vec<_> = plan.options.iter().map(|o| o.action).collect();
    assert_eq!(actions, [RetryAction::MergeAgain]);
    assert_eq!(plan.command("alpha#1"), "conductor queue retry alpha#1");

    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_ne!(f.merge_run_of(1), run);
    assert!(f.fake().resumes.is_empty());
}

#[test]
fn an_approved_sign_off_merges_the_item_and_says_so_to_the_workflow() {
    for asks in [false, true] {
        let f = Fixture::new(1);
        if asks {
            write_merge_def_that_asks(f.alpha_dir.path());
        }
        let run = f.to_merging(1);
        let ask = asks.then(|| "true".to_string());
        assert_eq!(f.merge_input(0, "ask_sign_off"), ask);
        assert_eq!(f.merge_input(0, "sign_off"), None);

        f.stop_run(&run, "check-pr-ready", NEEDS_SIGN_OFF);
        f.settle();
        assert_eq!(f.item(1).sign_off, Some(SignOff::Needed));
        f.approve(1);
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging);
        assert_eq!(f.merge_input(1, "sign_off").as_deref(), Some("true"));
        assert_eq!(f.merge_input(1, "ask_sign_off"), ask);
        f.finish_merge(1);
    }
}

#[test]
fn a_sign_off_asked_at_the_merges_gate_parks_nothing_and_a_rejected_one_is_asked_again() {
    let f = Fixture::new(1);
    write_merge_def_that_asks(f.alpha_dir.path());
    let run = f.to_merging(1);
    f.open_gate(&run);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.notices(PARKED), 0);

    f.answer_gate(&run);
    f.stop_run(
        &run,
        "record-rejection",
        "not merged: rejected at human_review: drop the new reviewer",
    );
    f.settle();
    assert_eq!(f.item(1).sign_off, None);
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.merge_input(1, "ask_sign_off").as_deref(), Some("true"));
}

#[test]
fn a_merge_whose_definition_cannot_be_read_still_starts_without_asking() {
    let f = Fixture::new(1);
    std::fs::remove_dir_all(f.alpha_dir.path().join(".conductor")).unwrap();
    f.to_merging(1);
    assert_eq!(f.merge_input(0, "ask_sign_off"), None);
}

// ---------------------------------------------------------------------------------------
// Usage (#3875)
// ---------------------------------------------------------------------------------------

impl Fixture {
    fn refuse(&self, workflow: &str, secs: i64) {
        let reset = self.now.get() + Duration::seconds(secs);
        self.fake().refuse.insert(workflow.into(), Some(reset));
    }
}

#[test]
fn a_usage_refusal_holds_the_merge_and_leaves_the_item_approved() {
    let f = Fixture::new(1);
    f.settle();
    f.refuse(MERGE_WORKFLOW, 3600);
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    f.advance(3000);
    f.settle();
    assert_eq!(f.asked_about(MERGE_WORKFLOW), 1, "not asked while it holds");

    f.fake().refuse.clear();
    f.advance(700);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.notices(PARKED), 0);
}

impl Fixture {
    /// What `queue status` says item `n` waits on. It reads another connection than the runner's.
    pub(super) fn shown_wait(&self, n: usize) -> Option<Wait> {
        let id = self.item(n).id;
        let entries = snapshot_at(&self.conn, &self.config, self.now.get()).unwrap();
        entries.into_iter().find(|e| e.item.id == id).unwrap().wait
    }
}

#[test]
fn a_held_merge_shows_the_reason_until_it_starts() {
    let f = Fixture::new(1);
    f.settle();
    f.refuse(MERGE_WORKFLOW, 3600);
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    let held = Some(Wait::Resource(ResourceWait::StartHeld {
        reason: "over the 5-hour threshold".into(),
    }));
    assert_eq!(f.shown_wait(1), held);

    f.fake().refuse.clear();
    f.advance(3700);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.shown_wait(1), None);
}

#[test]
fn a_stopped_runner_holds_no_merge() {
    let f = Fixture::new(1);
    f.settle();
    f.refuse(MERGE_WORKFLOW, 3600);
    f.finish_approved(1);
    f.settle();
    assert!(f.shown_wait(1).is_some());
    let now = f.now.get();
    f.driver.borrow().runner().shutdown(now).unwrap();
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.shown_wait(1), None);
}

#[test]
fn a_usage_refusal_holds_a_merge_that_would_pass_one_at_a_gate() {
    let f = Fixture::with_slots(2, 2);
    f.merges_yield_at_gates();
    let first = f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    f.refuse(MERGE_WORKFLOW, 3600);
    f.open_gate(&first);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.merges().len(), 1);
    assert_eq!(f.notices(PARKED), 0);
}

/// A merge is smaller than a ticket run, so it has a hold of its own.
#[test]
fn a_refused_ticket_run_does_not_hold_a_merge_that_fits() {
    let f = Fixture::new(1);
    f.add_beta();
    f.settle();
    f.refuse(DEFAULT_WORKFLOW, 3600);
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.item_of("beta#1").state, QueueState::Ready);
    let asked = f.asked_about(DEFAULT_WORKFLOW);
    f.settle();
    assert_eq!(
        f.asked_about(DEFAULT_WORKFLOW),
        asked,
        "not asked each poll"
    );
}

#[test]
fn a_refused_merge_keeps_a_later_hold_of_the_ticket_runs() {
    let f = Fixture::new(1);
    f.add_beta();
    f.settle();
    f.refuse(DEFAULT_WORKFLOW, 7200);
    f.refuse(MERGE_WORKFLOW, 3600);
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);

    f.advance(3700);
    f.fake().refuse.remove(MERGE_WORKFLOW);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    f.finish_merge(1);
    assert_eq!(f.item_of("beta#1").state, QueueState::Ready);

    f.fake().refuse.clear();
    f.advance(3700);
    f.settle();
    assert_eq!(f.item_of("beta#1").state, QueueState::Running);
}

// ---------------------------------------------------------------------------------------
// Starts that fail
// ---------------------------------------------------------------------------------------

#[test]
fn a_merge_that_keeps_failing_to_start_parks_at_the_third_attempt() {
    let f = Fixture::new(2);
    f.settle();
    f.finish_approved(1);
    f.fake().create_failures = 99;
    for _ in 0..10 {
        f.poll();
        if f.state(1) == QueueState::Parked {
            break;
        }
        assert_eq!(f.state(2), QueueState::Ready);
    }
    let reason = f.reason(1);
    assert!(
        reason.starts_with("couldn't start the merge after 3 attempts: "),
        "{reason}"
    );
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));
    assert_eq!(f.park_notices(1), 1);

    f.fake().create_failures = 0;
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
}

#[test]
fn a_merge_that_cannot_start_parks_at_once() {
    type Break = fn(&Fixture);
    let cases: [(Break, &str, &str); 2] = [
        (
            |f| {
                f.fake().missing_workflows.insert(MERGE_WORKFLOW.into());
            },
            "couldn't start the merge: ",
            "not found",
        ),
        (
            |f| f.edit(1, |p| p.worktree_id = None),
            "no worktree recorded for the item",
            "by hand",
        ),
    ];
    for (break_it, start, part) in cases {
        let f = Fixture::new(2);
        f.settle();
        f.finish_approved(1);
        break_it(&f);
        f.settle();
        let reason = f.reason(1);
        assert!(
            reason.starts_with(start) && reason.contains(part),
            "{reason}"
        );
        let one = f.item(1);
        assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
        assert_eq!(one.merge_run_id, None, "no run to name");
        assert_eq!(one.sign_off, None);
        assert_eq!(f.park_notices(1), 1);
        assert_eq!(f.state(2), QueueState::Running);
    }
}

// ---------------------------------------------------------------------------------------
// Merges made outside the queue (#3880)
// ---------------------------------------------------------------------------------------

/// alpha#1 is parked at its merge, with alpha#2 waiting behind it.
fn merge_parked_blocker(sign_off: bool) -> Fixture {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    let run = f.to_merging(1);
    f.fail_merge(&run, if sign_off { NEEDS_SIGN_OFF } else { REFUSED });
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.item(1).sign_off.is_some(), sign_off);
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Dependency));
    f
}

#[test]
fn a_merge_parked_item_merged_outside_the_queue_is_merged_and_releases_its_dependent() {
    for sign_off in [false, true] {
        let f = merge_parked_blocker(sign_off);
        f.github().merged_prs.insert(42);
        f.advance(61);
        f.settle();
        let one = f.item(1);
        assert_eq!(one.state, QueueState::Merged, "sign_off={sign_off}");
        assert_eq!(one.parked_from, None);
        assert_eq!(f.state(2), QueueState::Running, "sign_off={sign_off}");
        assert!(f.github().forgets >= 2, "GitHub is asked afresh");
    }
}

#[test]
fn a_merge_parked_item_is_matched_by_its_worktree_branch() {
    let f = merge_parked_blocker(false);
    f.edit(1, |p| p.pr_number = None);
    f.github().merged_branches.insert("feat/test".into());
    f.advance(61);
    f.settle();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Merged);
    assert_eq!(
        one.pr_number,
        Some(99),
        "the merged PR's number is recorded"
    );
    let asked = f.github().asked.last().cloned().unwrap();
    assert_eq!(asked, (None, Some("feat/test".into()), "main".into()));
}

#[test]
fn only_a_github_item_parked_at_its_merge_is_asked_about() {
    let f = Fixture::new(1);
    f.settle();
    f.run_fails(1, "boom");
    f.advance(61);
    f.settle();
    assert!(f.github().asked.is_empty());

    let f = merge_parked_blocker(false);
    f.conn
        .execute("UPDATE repos SET remote_url = '/tmp/not-github'", [])
        .unwrap();
    f.github().asked.clear();
    f.github().fails = true;
    f.advance(61);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(f.github().asked.is_empty());
    assert!(f.errors.borrow().is_empty(), "{:?}", f.errors);
}

#[test]
fn a_failed_outside_merge_lookup_keeps_the_item_parked() {
    let f = merge_parked_blocker(false);
    f.github().fails = true;
    f.advance(61);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.state(2), QueueState::Parked);
    let errors = f.errors.borrow();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("checking whether alpha#1's PR merged")),
        "{errors:?}"
    );
}

// ---------------------------------------------------------------------------------------
// The base check after a merge (#3934)
// ---------------------------------------------------------------------------------------

#[test]
fn after_a_merge_the_next_item_on_its_base_is_checked_before_its_merge() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.set_base_check(None);
    f.first_merges();
    let two = f.item(2).id;
    assert_eq!(f.fake().base_checks, std::slice::from_ref(&two));
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.asked_about(MERGE_WORKFLOW), 1, "its merge isn't admitted");

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging);
    assert_eq!(f.fake().base_checks, [two]);
}

#[test]
fn a_merge_checks_no_parked_gated_or_held_item() {
    let f = Fixture::with_slots(4, 4);
    f.to_merging(1);
    f.run_fails(2, "boom");
    f.open_gate(&f.run_of(3));
    f.pipeline_toml(HOLD_MAIN);
    f.finish_approved(4);
    f.settle();
    f.first_merges();
    assert!(f.fake().base_checks.is_empty());
    assert_eq!(f.state(2), QueueState::Parked);
    assert_eq!(f.state(3), QueueState::Gated);
    assert_eq!(park_kind(&f.item(4)), Some(ParkKind::Held));
}

#[test]
fn a_failed_base_check_parks_the_item_from_the_merge_and_never_merges_it() {
    let f = Fixture::one_merging_and_one_approved(3);
    f.block("alpha#2", "alpha#3");
    let cause = "the build fails after merging origin/main:\nerror[E0425]: cannot find `gone`";
    f.set_base_check(Some(CheckOutcome::Failed(cause.into())));
    f.first_merges();
    assert_eq!(f.reason(2), format!("after a merge into main: {cause}"));
    let two = f.item(2);
    assert_eq!(two.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(two.merge_run_id, None);
    assert_eq!(f.park_notices(2), 1);
    assert_eq!(f.item(3).parked_from, Some(ParkedFrom::Dependency));
    assert_eq!(f.merges(), [f.item(1).id]);
    assert_eq!(f.fake().base_checks.len(), 1);
}

/// What a base check gives when merging the new base conflicts in `a.rs`.
fn conflict_in_a_rs() -> CheckOutcome {
    CheckOutcome::Conflicted {
        files: vec!["a.rs".into()],
        reason: "merging origin/main conflicts in a.rs".into(),
    }
}

/// The files of item `n`'s base-conflict mark, if it has one.
fn conflict_files(f: &Fixture, n: usize) -> Option<Vec<String>> {
    f.raw(n).base_conflict.map(|mark| mark.files)
}

/// A conflict found before its turn leaves the approved item in its place, with no person: its
/// own merge run resolves it (#4143).
#[test]
fn a_conflicting_base_check_marks_the_item_and_its_merge_starts_at_its_turn() {
    let f = Fixture::one_merging_and_one_approved(3);
    f.block("alpha#2", "alpha#3");
    f.set_base_check(Some(conflict_in_a_rs()));
    f.first_merges();
    let two = f.item(2);
    assert_eq!(two.parked_reason, None, "{two:?}");
    assert_eq!(two.parked_from, None);
    assert_eq!(conflict_files(&f, 2), Some(vec!["a.rs".to_string()]));
    assert_eq!(f.park_notices(2), 0);
    assert_eq!(f.notices(PARKED), 0);
    // Its dependent isn't parked behind it, as it is behind a failed check: it waits for its
    // merge.
    assert_eq!(f.item(3).parked_from, None);
    assert_ne!(f.state(3), QueueState::Merging);
    // Its merge starts at its turn, with the conflict for it to resolve.
    assert_eq!(f.state(2), QueueState::Merging);
    assert_eq!(f.merges(), [f.item(1).id, two.id]);
    assert_eq!(conflict_files(&f, 2), Some(vec!["a.rs".to_string()]));
}

#[test]
fn a_merge_that_resolves_the_base_conflict_clears_the_mark() {
    let f = Fixture::one_merging_and_one_approved(3);
    f.block("alpha#2", "alpha#3");
    f.set_base_check(Some(conflict_in_a_rs()));
    f.first_merges();
    assert!(conflict_files(&f, 2).is_some());
    f.finish_merge(2);
    assert_eq!(f.raw(2).base_conflict, None);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_merge_that_fails_to_resolve_the_base_conflict_parks_naming_the_files() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.set_base_check(Some(conflict_in_a_rs()));
    f.first_merges();
    assert_eq!(f.state(2), QueueState::Merging);
    f.fail_merge(&f.merge_run_of(2), REFUSED);
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked, "{two:?}");
    assert_eq!(two.parked_from, Some(ParkedFrom::Merge));
    let reason = f.reason(2);
    assert!(reason.contains(REFUSED), "{reason}");
    assert!(
        reason.ends_with("; before its turn, merging origin/main conflicted in a.rs"),
        "{reason}"
    );
    assert_eq!(f.raw(2).base_conflict, None);
    assert_eq!(f.park_notices(2), 1);
}

#[test]
fn a_later_base_check_that_passes_clears_the_mark() {
    let f = Fixture::one_merging_and_one_approved(2);
    let now = f.now.get();
    f.change(2, |item| {
        item.set_base_conflict(vec!["a.rs".into()], now)?;
        Ok(Vec::new())
    });
    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.first_merges();
    assert_eq!(f.state(2), QueueState::Merging);
    assert_eq!(f.raw(2).base_conflict, None);
}

#[test]
fn queue_status_shows_a_base_conflict_as_a_wait_for_its_turn_with_no_person() {
    let f = Fixture::one_merging_and_one_approved(2);
    let now = f.now.get();
    f.change(2, |item| {
        item.set_base_conflict(vec!["a.rs".into(), "b.rs".into()], now)?;
        Ok(Vec::new())
    });
    assert_eq!(f.state(2), QueueState::Approved);
    let id = f.item(2).id;
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let json = crate::queue::status_json(&entries, &crate::queue::RunnerStatus::default());
    let items = json["items"].as_array().unwrap();
    let shown = items.iter().find(|i| i["id"] == id.as_str()).unwrap();
    assert_eq!(
        shown["wait"]["resource"],
        serde_json::json!({"kind": "base_conflict", "files": ["a.rs", "b.rs"]}),
        "{shown}"
    );
    assert_eq!(shown["needs_person"], false);
    assert_eq!(shown["person_request"], serde_json::Value::Null);
    assert_eq!(shown["display"]["icon"], "clock");
}

#[test]
fn a_base_check_that_errored_is_reported_and_parks_nothing() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.set_base_check(Some(CheckOutcome::Errored("couldn't push".into())));
    f.first_merges();
    let errors = f.errors.borrow();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("alpha#2") && e.contains("couldn't push")),
        "{errors:?}"
    );
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_failed_base_check_does_nothing_to_an_item_that_left() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.set_base_check(None);
    f.first_merges();
    f.remove(2);
    f.set_base_check(Some(CheckOutcome::Failed("conflicts in a.rs".into())));
    f.settle();
    assert!(f.find("alpha#2").is_none());
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn the_base_check_in_flight_is_finished_by_a_runner_that_stops() {
    let f = Fixture::one_merging_and_one_approved(2);
    f.set_base_check(None);
    f.first_merges();
    assert!(f.driver.borrow_mut().finish_base_check().unwrap());

    f.set_base_check(Some(CheckOutcome::Failed("conflicts in a.rs".into())));
    assert!(!f.driver.borrow_mut().finish_base_check().unwrap());
    assert_eq!(f.state(2), QueueState::Parked);
    assert_eq!(f.fake().base_checks.len(), 1, "no other is started");
}

#[test]
fn a_merge_outside_the_queue_checks_the_next_item_on_its_base() {
    use runkon_queue::{Pause, RunnerStore as _};

    let f = Fixture::with_slots(2, 2);
    let merge = f.to_merging(1);
    f.fail_merge(&merge, REFUSED);
    // Paused, so that alpha#2 is approved and unmerged when the merge is seen.
    let pause = Pause::new("test", f.now.get());
    f.store.set_paused(Some(pause), f.now.get()).unwrap();
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);

    f.github().merged_prs.insert(42);
    f.set_base_check(None);
    f.advance(61);
    f.store.set_paused(None, f.now.get()).unwrap();
    f.settle();
    let two = f.item(2).id;
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.fake().base_checks, [two]);
    assert_eq!(f.state(2), QueueState::Approved);

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging);
}

impl Fixture {
    /// [`Self::with_slots`] with `[repos.alpha] start_during_merges = true` (#4188).
    fn starting_during_merges(slots: u32, n: usize) -> Self {
        let mut config = counting_config();
        config.queue.max_concurrent = slots;
        config.repos.insert(
            "alpha".into(),
            crate::config::RepoUserSettings {
                start_during_merges: Some(true),
                ..Default::default()
            },
        );
        Self::with_config(config, n)
    }

    /// Write alpha's `ticket-to-pr` in its checkout, with the input that merges the base before
    /// verify when `declared`.
    fn ticket_runs_declare_merge_base(&self, declared: bool) {
        let input = if declared {
            "merge_base_before_verify boolean"
        } else {
            "confirm boolean"
        };
        let dir = self.alpha_dir.path().join(".conductor").join("workflows");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ticket-to-pr.wf"),
            format!(
                "workflow ticket-to-pr {{\n  meta {{\n    description = \"test\"\n    \
                 trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    \
                 {input}\n  }}\n  script implement {{\n    run = \"true.sh\"\n  }}\n}}\n"
            ),
        )
        .unwrap();
    }

    /// The `name` input of the `nth` ticket run launched.
    fn run_input(&self, nth: usize, name: &str) -> Option<String> {
        self.launches_of(DEFAULT_WORKFLOW)[nth]
            .inputs
            .get(name)
            .cloned()
    }

    /// The merge that `queue status` says the item `label` (`<repo>#<n>`) waits for.
    fn waiting_for_merge_of(&self, label: &str) -> Option<WaitingForMerge> {
        self.waiting_for_merge_of_id(self.item_of(label).id)
    }
}

#[test]
fn with_start_during_merges_a_ready_item_starts_while_its_base_has_a_merge() {
    let f = Fixture::starting_during_merges(1, 2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Ready);
    f.pools
        .set_capacity(&PoolKey::from("agent"), 2, None, f.now.get())
        .unwrap();
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.waiting_for_merge(2), None);
}

#[test]
fn with_start_during_merges_a_ready_item_starts_while_items_on_its_base_are_approved() {
    let f = Fixture::starting_during_merges(2, 3);
    f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Approved);
    assert_eq!(f.state(3), QueueState::Running);
    assert_eq!(f.waiting_for_merge(3), None);
}

#[test]
fn start_during_merges_lifts_the_hold_only_for_its_repo() {
    let f = Fixture::starting_during_merges(1, 0);
    f.add_beta();
    f.add("beta", "2", "main", None);
    f.settle();
    assert_eq!(f.item_of("beta#1").state, QueueState::Running);
    f.pools
        .set_capacity(&PoolKey::from("agent"), 2, None, f.now.get())
        .unwrap();
    let beta = f.item_of("beta#1").workflow_run_id.unwrap();
    f.set_run_status(&beta, "completed");
    f.review(&beta, true);
    f.settle();
    assert_eq!(f.item_of("beta#1").state, QueueState::Merging);
    assert_eq!(f.item_of("beta#2").state, QueueState::Ready);
    let ahead = f.waiting_for_merge_of("beta#2").unwrap();
    assert_eq!(ahead.item_id, f.item_of("beta#1").id);
    assert_eq!(ahead.state, QueueState::Merging);
}

#[test]
fn the_ticket_run_gets_merge_base_before_verify_only_when_its_workflow_declares_it() {
    use crate::queue::runner::MERGE_BASE_INPUT;

    // On, and declared: the run merges its base before verify.
    let f = Fixture::starting_during_merges(1, 1);
    f.ticket_runs_declare_merge_base(true);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.run_input(0, MERGE_BASE_INPUT).as_deref(), Some("true"));
    assert_eq!(f.run_input(0, "ticket_id"), Some(f.item(1).ticket_id));

    // On, but an older workflow without the input: it starts without it.
    let f = Fixture::starting_during_merges(1, 1);
    f.ticket_runs_declare_merge_base(false);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.run_input(0, MERGE_BASE_INPUT), None);

    // Off: never given, even to a workflow that declares it.
    let f = Fixture::with_slots(1, 1);
    f.ticket_runs_declare_merge_base(true);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.run_input(0, MERGE_BASE_INPUT), None);
}
