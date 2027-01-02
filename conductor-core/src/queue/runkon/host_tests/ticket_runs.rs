//! Ticket runs: what starts when, how a run's end is read, and starts that fail.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use runkon_queue::{QueueHost as _, RunnerClaim, RunnerStore as _};

use super::*;
use crate::queue::assignments::{assign, AssignRequest, Runs, RunsChoice};
use crate::queue::ops::{shown_pool, StoredPayload};
use crate::queue::runkon::item::RUN_PHASE;
use crate::queue::{move_items_to, pause_queue, resume_queue, PauseRequest, QueuePlace};
use crate::test_helpers::{
    insert_test_acceptance_record, insert_test_approval_gate, insert_test_pushback_gate,
    insert_test_pushback_record, insert_test_pushback_stop, insert_test_review_stop,
    test_review_stop_output,
};
use crate::workflow::{resume_run_in_pools, WorkflowResumeStandalone};

#[test]
fn one_run_at_a_time_and_the_next_starts_when_it_has_merged() {
    let f = Fixture::new(3);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.state(2), QueueState::Ready);
    assert_eq!(f.runs(), 1);

    f.to_merging(1);
    assert_eq!(f.merges(), [f.item(1).id]);
    assert_eq!(f.item(1).pr_number, Some(42));
    assert_eq!(
        f.runs(),
        1,
        "alpha#2 would be cut from a base without alpha#1"
    );

    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.state(3), QueueState::Ready);
    assert_eq!(f.notices(PARKED), 0);
}

/// A poll starts work before it records the run that ended, and that run's place is free then.
#[test]
fn the_next_item_never_starts_between_a_runs_end_and_its_merge() {
    let f = Fixture::new(2);
    f.settle();
    f.finish_approved(1);
    for _ in 0..4 {
        f.poll();
        assert_eq!(f.runs(), 1);
    }
    assert_eq!(f.state(1), QueueState::Merging);
}

#[test]
fn max_concurrent_is_the_number_of_ticket_runs() {
    let f = Fixture::with_slots(2, 3);
    f.settle();
    assert_eq!(f.runs(), 2);
    assert_eq!(f.state(3), QueueState::Ready);
}

#[test]
fn a_run_at_a_plan_gate_frees_the_slot() {
    let f = Fixture::new(2);
    f.settle();
    f.open_gate(&f.run_of(1));
    f.settle();
    assert_eq!(f.state(1), QueueState::Gated);
    assert_eq!(f.state(2), QueueState::Running);
}

#[test]
fn a_restarted_runner_goes_on_with_a_live_run() {
    let mut f = Fixture::new(2);
    f.settle();
    let run = f.run_of(1);
    f.restart();
    f.settle();
    assert_eq!(f.runs(), 1);
    assert_eq!(f.run_of(1), run);
    f.to_merging(1);
}

#[test]
fn a_usage_refusal_holds_starts_until_the_window_resets() {
    let f = Fixture::new(1);
    let reset = f.now.get() + Duration::hours(1);
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), Some(reset));
    f.settle();
    assert_eq!(f.state(1), QueueState::Ready);
    f.advance(3000);
    f.settle();
    assert_eq!(
        f.asked_about(DEFAULT_WORKFLOW),
        1,
        "not asked while it holds"
    );

    f.fake().refuse.clear();
    f.advance(700);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_usage_refusal_without_a_reset_time_holds_for_fifteen_minutes() {
    let f = Fixture::new(1);
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), None);
    f.settle();
    f.advance(800);
    f.settle();
    assert_eq!(f.asked_about(DEFAULT_WORKFLOW), 1);
    f.fake().refuse.clear();
    f.advance(100);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

/// Each ending that isn't an approved review parks the item with its reason, tells a person
/// once, and lets the next item start.
#[test]
fn a_run_that_ends_without_approval_parks_the_item_with_a_reason() {
    type End = fn(&Fixture, &str);
    let cases: [(End, &str); 6] = [
        (
            |f, run| {
                f.set_run_status(run, "completed");
                f.review(run, false);
            },
            "the run completed without an approved review",
        ),
        (
            |f, run| f.end_run(run, "failed", "step build failed", 0),
            "step build failed",
        ),
        (
            |f, run| {
                f.fail_step(
                    run,
                    "verify",
                    "Script 'verify' exited with code 1\nlint failed",
                    0,
                );
            },
            "failed at verify: lint failed",
        ),
        (
            |f, run| f.stop_run(run, "check-ready", "nothing to do"),
            "stopped at check-ready: nothing to do",
        ),
        (
            |f, run| f.set_run_status(run, "cancelled"),
            "the run was cancelled",
        ),
        (|f, run| f.delete_run(run), "the run no longer exists"),
    ];
    for (end, want) in cases {
        let f = Fixture::new(2);
        f.settle();
        let run = f.run_of(1);
        end(&f, &run);
        f.settle();
        let reason = f.reason(1);
        assert!(reason.contains(want), "{reason}");
        let one = f.item(1);
        assert_eq!(one.parked_from, Some(ParkedFrom::Run), "{want}");
        assert_eq!(park_kind(&one), Some(ParkKind::Failed), "{want}");
        assert_eq!(f.park_notices(1), 1, "{want}");
        assert_eq!(f.state(2), QueueState::Running, "{want}");

        // Never retried by itself.
        f.settle();
        assert_eq!(f.state(1), QueueState::Parked, "{want}");
        assert_eq!(f.runs(), 2, "{want}");
    }
}

#[test]
fn a_run_that_failed_at_a_check_is_parked_with_the_check_and_its_first_error() {
    use crate::queue::check_reason::tests::{
        query_plans_detail, verify_output, Fail, PLAN_ERROR, QUERY_PLANS,
    };

    let f = Fixture::new(2);
    f.settle();
    let run = f.run_of(1);
    let detail = query_plans_detail(0);
    let output = verify_output(
        &[Fail {
            name: QUERY_PLANS,
            summary: "exited 1",
            detail: &detail,
        }],
        &["fmt", "clippy"],
    );
    assert!(output["context"].as_str().unwrap().len() > 5_000);
    f.fail_verify(&run, &output);

    // The step it failed at is still recorded beside the reason.
    let class = crate::workflow::RunClass::Failed {
        pending_resume: false,
        reason: "Step failed".into(),
    };
    match crate::queue::runner::run_end(&f.conn, &run, "main", class).unwrap() {
        crate::queue::runner::RunEnd::Failed { failed_step, .. } => {
            assert_eq!(failed_step.as_deref(), Some("fail-verify"));
        }
        _ => panic!("the run failed"),
    }

    f.settle();
    let reason = f.reason(1);
    assert!(
        reason.starts_with(&format!("{QUERY_PLANS} failed: {PLAN_ERROR}")),
        "{reason}"
    );
    assert!(reason.len() <= 300, "{}", reason.len());
    assert!(!reason.contains('\n'), "{reason}");
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::Failed));
}

#[test]
fn a_reason_that_isnt_about_a_check_is_worded_as_before() {
    // A step that failed with no verify result in its run.
    let f = Fixture::new(2);
    f.settle();
    let run = f.run_of(1);
    f.fail_step(
        &run,
        "verify",
        "Script 'verify' exited with code 1\nlint failed",
        0,
    );
    f.settle();
    assert_eq!(f.reason(1), "failed at verify: lint failed");

    // A merge that conflicts.
    assert_eq!(
        crate::queue::after::conflict_reason("main", &["a.rs".into(), "b.rs".into()]),
        "merging origin/main conflicts in a.rs, b.rs"
    );
}

/// End item 1's run as `iterate-pr` does after a person answered its review stop, or its
/// pushback gate (#3865): a blocking review, then an `iterate-pr` child with the stop, the gate
/// and the step that posts the acceptance. Returns the ticket run.
fn finish_at_gate(f: &Fixture, pushback: bool) -> String {
    f.settle();
    let item = f.item(1);
    let run = f.run_of(1);
    f.review(&run, false);
    let iterate = seed_workflow_run_on_worktree(
        &f.conn,
        &item.worktree_id.unwrap(),
        "iterate-pr",
        WorkflowRunStatus::Completed,
        Some(&run),
        None,
    );
    set_started_at(&f.conn, &iterate, f.now.get());
    let output = test_review_stop_output(42, &"a".repeat(40), "false");
    // After the review: it started just now.
    let at = (f.now.get() + Duration::seconds(5)).to_rfc3339();
    let id = |step: &str| format!("{iterate}-{step}");
    let (stop, gate, record) = if pushback {
        (
            insert_test_pushback_stop as fn(&Connection, &str, &str, i64, &str, &str),
            insert_test_pushback_gate as GateHelper,
            insert_test_pushback_record as fn(&Connection, &str, &str, i64, &str),
        )
    } else {
        (
            insert_test_review_stop as _,
            insert_test_approval_gate as _,
            insert_test_acceptance_record as _,
        )
    };
    stop(&f.conn, &id("stop"), &iterate, 1, &at, &output);
    gate(
        &f.conn,
        &id("gate"),
        &iterate,
        2,
        &at,
        "completed",
        Some("a-person"),
        Some(&at),
        None,
    );
    record(&f.conn, &id("record"), &iterate, 3, &at);
    f.set_run_status(&run, "completed");
    run
}

type GateHelper =
    fn(&Connection, &str, &str, i64, &str, &str, Option<&str>, Option<&str>, Option<&str>);

#[test]
fn an_accepted_review_stop_or_pushback_goes_on_to_the_merge() {
    for pushback in [false, true] {
        let f = Fixture::new(1);
        finish_at_gate(&f, pushback);
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging, "pushback={pushback}");
        assert_eq!(f.merge_input(0, "sign_off"), None, "it is not a sign-off");
        assert_eq!(f.notices(PARKED), 0);
    }
}

#[test]
fn a_review_stop_or_pushback_that_is_no_acceptance_parks_the_item() {
    // (the pushback gate, the change to the steps, what the reason names)
    let cases = [
        // Rejected (on_reject = continue completes the row).
        (
            false,
            "UPDATE workflow_run_steps SET gate_approved_at = NULL \
             WHERE step_name = 'human_approval'",
            "",
        ),
        (
            false,
            "UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:human_approval' \
             WHERE step_name = 'human_approval'",
            "not approved by a person",
        ),
        (
            false,
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_incomplete', 'true') \
             WHERE step_name = 'review-stop'",
            "incomplete review",
        ),
        (
            false,
            "UPDATE workflow_run_steps SET status = 'failed' \
             WHERE step_name = 'record-review-acceptance'",
            "not posted on the PR",
        ),
        (
            true,
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_incomplete', 'true') \
             WHERE step_name = 'pushback-disputed'",
            "incomplete review",
        ),
        (
            true,
            "UPDATE workflow_run_steps SET status = 'failed' \
             WHERE step_name = 'record-pushback-acceptance'",
            "not posted on the PR",
        ),
        (
            true,
            "UPDATE workflow_runs SET started_at = '2100-01-01T00:00:00Z' \
             WHERE workflow_name = 'review-pr'",
            "a newer review",
        ),
    ];
    for (pushback, sql, cause) in cases {
        let f = Fixture::new(1);
        finish_at_gate(&f, pushback);
        f.conn.execute(sql, []).unwrap();
        f.settle();
        let reason = f.reason(1);
        assert!(
            reason.starts_with("the run completed without an approved review")
                && reason.contains(cause),
            "{reason}"
        );
        assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Run));
        assert!(f.merges().is_empty());
    }
}

#[test]
fn a_newer_review_after_an_approved_review_stop_decides() {
    for approved in [false, true] {
        let f = Fixture::new(1);
        let run = finish_at_gate(&f, false);
        f.review(&run, approved);
        let later = (f.now.get() + Duration::seconds(60)).to_rfc3339();
        f.conn
            .execute(
                "UPDATE workflow_runs SET started_at = ?1 WHERE id = \
                 (SELECT id FROM workflow_runs WHERE workflow_name = 'review-pr' \
                  ORDER BY rowid DESC LIMIT 1)",
                [later],
            )
            .unwrap();
        f.settle();
        if approved {
            assert_eq!(f.state(1), QueueState::Merging);
        } else {
            assert!(f.reason(1).contains("a newer review"));
        }
    }
}

#[test]
fn a_usage_limit_failure_stays_running_in_every_window() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.settle();
    let run = f.run_of(1);
    // 1. The resume is recorded.
    f.fail_step(&run, "implement", "You've hit your 5-hour limit", 0);
    f.conn
        .execute(
            "UPDATE workflow_runs SET resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_ne!(f.state(2), QueueState::Parked);

    // 2. The hand-off: `resume_after` is cleared, the waiter's pid is still on the run.
    f.conn
        .execute(
            "UPDATE workflow_runs SET resume_after = NULL, resume_waiter_pid = ?2 WHERE id = ?1",
            rusqlite::params![run, i64::from(std::process::id())],
        )
        .unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);

    // 3. The run comes back and completes.
    f.set_run_status(&run, "running");
    f.to_merging(1);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_fresh_usage_limit_failure_with_no_resume_recorded_yet_stays_running_briefly() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.agent_hits_a_usage_limit(&run);
    f.fail_step(&run, "implement", "usage limit", 5);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);

    // Ten minutes on with still nothing recorded, it is an ordinary failure.
    f.fail_step(&run, "implement2", "usage limit", 600);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.park_notices(1), 1);
}

/// Poll until item `n` is parked.
fn poll_until_parked(f: &Fixture, n: usize) {
    for _ in 0..10 {
        f.poll();
        if f.state(n) == QueueState::Parked {
            return;
        }
        assert_eq!(f.state(n), QueueState::Ready);
    }
    panic!("alpha#{n} never parked");
}

#[test]
fn a_start_that_keeps_failing_parks_the_item_at_the_third_attempt() {
    let launch: fn(&mut Fake) -> &mut u32 = |fake| &mut fake.create_failures;
    let worktree: fn(&mut Fake) -> &mut u32 = |fake| &mut fake.worktree_failures;
    for (failures, cause) in [(launch, "spawn failed"), (worktree, "transient")] {
        let f = Fixture::new(1);
        *failures(&mut f.fake()) = 99;
        poll_until_parked(&f, 1);
        assert_eq!(99 - *failures(&mut f.fake()), MAX_ATTEMPTS);
        let reason = f.reason(1);
        assert!(
            reason.starts_with("couldn't start after 3 attempts: ") && reason.contains(cause),
            "{reason}"
        );
        assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Run));
        assert_eq!(f.park_notices(1), 1);
    }
}

#[test]
fn a_start_that_succeeds_at_the_last_attempt_parks_nothing() {
    let f = Fixture::new(1);
    f.fake().worktree_failures = MAX_ATTEMPTS - 1;
    for _ in 0..MAX_ATTEMPTS {
        f.poll();
    }
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn an_item_whose_workflow_is_missing_parks_at_once_and_a_retry_starts_it() {
    let f = Fixture::new(3);
    f.block("alpha#1", "alpha#3");
    f.edit(1, |p| p.workflow = "nope".into());
    f.fake().missing_workflows.insert("nope".into());
    f.settle();
    let reason = f.reason(1);
    assert!(
        reason.starts_with("couldn't start: ") && reason.contains("Workflow 'nope' not found"),
        "{reason}"
    );
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Run));
    assert_eq!(f.park_notices(1), 1);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.item(3).parked_from, Some(ParkedFrom::Dependency));

    f.fake().missing_workflows.clear();
    f.retry(1, RetryOption::RunPhaseAgain);
    f.to_merging(2);
    f.finish_merge(2);
    assert_eq!(f.state(1), QueueState::Running);
}

/// Only a busy database is `Transient`, and only while no run exists.
#[test]
fn a_busy_database_never_uses_up_an_attempt() {
    let f = Fixture::new(1);
    f.fake().busy_creates = 10;
    for _ in 0..9 {
        f.poll();
        assert_eq!(f.state(1), QueueState::Ready);
    }
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

/// A runner started at a login before the network is up (#4597): a start whose `gh` call fails
/// on the network is `Transient` too. It parks nothing over more polls than `max_attempts`, and
/// the next poll once it passes starts the item.
#[test]
fn a_gh_network_failure_at_the_start_parks_nothing_and_the_next_poll_starts_it() {
    let f = Fixture::new(1);
    f.fake().offline_creates = MAX_ATTEMPTS + 3;
    for _ in 0..50 {
        let left = f.fake().offline_creates;
        if left == 0 {
            break;
        }
        f.poll();
        assert_eq!(f.state(1), QueueState::Ready, "{:?}", f.item(1));
    }
    let left = f.fake().offline_creates;
    assert_eq!(left, 0, "the start was tried at each poll");
    f.poll();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_run_that_was_created_but_never_starts_parks_the_item_and_is_cancelled() {
    let f = Fixture::new(1);
    f.fake().start_failures = 99;
    for _ in 0..30 {
        f.wait(50);
        if f.state(1) == QueueState::Parked {
            break;
        }
    }
    let reason = f.reason(1);
    assert!(reason.contains("no process"), "{reason}");
    let launches = f.launches_of(DEFAULT_WORKFLOW);
    assert_eq!(launches.len(), 1, "the same run is started again");
    assert_eq!(f.run_status(&launches[0].run).as_deref(), Some("cancelled"));
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn a_failed_run_parks_its_dependents_while_an_independent_item_starts() {
    let f = Fixture::new(3);
    f.add_beta();
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "beta#1");
    f.settle();
    f.run_fails(1, "boom");
    let root = f.item(1);
    for label in ["alpha#2", "beta#1"] {
        let item = f.item_of(label);
        assert_eq!(item.state, QueueState::Parked, "{label}");
        assert_eq!(item.parked_from, Some(ParkedFrom::Dependency), "{label}");
        assert_eq!(item.parked_on.as_deref(), Some(root.id.as_str()), "{label}");
        assert_eq!(item.parked_reason.as_deref(), Some("waiting on alpha#1"));
    }
    assert_eq!(f.state(3), QueueState::Running);
    assert_eq!(f.notices(PARKED), 1, "the root's only");
}

#[test]
fn a_paused_queue_records_ended_runs_and_merges_only_when_allowed() {
    for finish in [false, true] {
        let f = Fixture::new(2);
        f.settle();
        f.pause(finish);
        f.add_checked(&["9"]);
        f.finish_approved(1);
        f.settle();
        assert!(f.check_launches().is_empty());
        if finish {
            assert_eq!(f.state(1), QueueState::Merging);
            f.finish_merge(1);
        } else {
            assert_eq!(f.state(1), QueueState::Approved);
            assert!(f.merges().is_empty());
        }
        assert_eq!(f.runs(), 1);

        resume_queue(&f.conn, f.now.get()).unwrap();
        f.settle();
        assert_eq!(f.merges(), [f.item(1).id]);
        assert_eq!(f.check_launches().len(), 1);
    }
}

impl Fixture {
    /// `queue pause`, with `--let-merges-finish` when `let_merges_finish`.
    fn pause(&self, let_merges_finish: bool) {
        let request = PauseRequest {
            reason: Some("cutting a release".into()),
            for_: None,
            let_merges_finish,
            ..Default::default()
        };
        pause_queue(&self.conn, &request, self.now.get()).unwrap();
    }

    /// alpha#1 waits at a gate while alpha#2 has the one slot. Returns alpha#1's run.
    fn one_gated_and_one_running(n: usize) -> (Self, String) {
        let f = Self::new(n);
        f.settle();
        let run = f.run_of(1);
        f.open_gate(&run);
        f.settle();
        assert_eq!(f.state(1), QueueState::Gated);
        assert_eq!(f.state(2), QueueState::Running);
        (f, run)
    }

    /// The same, after the gate was answered and the run found the slot taken.
    fn one_answered_and_one_running(n: usize) -> (Self, String) {
        let (f, run) = Self::one_gated_and_one_running(n);
        assert_eq!(f.answers(&run, true), AfterAnswer::WaitsForSlot);
        f.suspend_for_agent(&run);
        f.settle();
        assert!(f.resumed().is_empty());
        (f, run)
    }

    /// Item `n`'s run is cancelled, which frees its slot.
    fn cancel(&self, n: usize) {
        self.set_run_status(&self.run_of(n), "cancelled");
        self.settle();
        assert_eq!(self.state(n), QueueState::Parked);
    }
}

#[test]
fn a_pause_starts_nothing_new_and_lets_started_runs_go_on() {
    let (f, run) = Fixture::one_answered_and_one_running(3);
    f.pause(false);
    f.cancel(2);
    assert_eq!(f.resumed(), [run]);
    assert_eq!(f.state(1), QueueState::Running);

    f.cancel(1);
    assert_eq!(f.state(3), QueueState::Ready);
    assert_eq!(f.runs(), 2);
    resume_queue(&f.conn, f.now.get()).unwrap();
    f.settle();
    assert_eq!(f.state(3), QueueState::Running);
}

#[test]
fn a_usage_hold_does_not_stop_an_answered_run() {
    let (f, run) = Fixture::one_answered_and_one_running(3);
    let reset = f.now.get() + Duration::hours(1);
    for workflow in [DEFAULT_WORKFLOW, RESUME] {
        f.fake().refuse.insert(workflow.into(), Some(reset));
    }
    f.cancel(2);
    assert_eq!(f.resumed(), [run]);
    assert_eq!(f.state(1), QueueState::Running);

    f.cancel(1);
    assert_eq!(f.state(3), QueueState::Ready, "a new start is held");
    assert_eq!(f.runs(), 2);
}

/// Each restart of the machine resumes the run, which then waits for the same person again.
#[test]
fn restarts_while_a_run_waits_for_a_person_never_use_up_its_resumes() {
    let mut f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.open_gate(&run);
    let sql = "SELECT blocked_on FROM workflow_runs WHERE id = ?1";
    let wait: String = f.conn.query_row(sql, [&run], |r| r.get(0)).unwrap();
    f.settle();
    for restarts in 1..=5 {
        f.kill_engine(&run);
        f.restart();
        f.settle();
        assert_eq!(f.resumed().len(), restarts);
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
                [&run, &wait],
            )
            .unwrap();
        f.settle();
        assert_eq!(f.state(1), QueueState::Gated);
    }
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_night_without_polls_costs_a_running_item_nothing() {
    let mut f = Fixture::new(2);
    f.settle();
    for restart in [false, true] {
        f.advance(8 * 3600);
        if restart {
            f.restart();
        }
        f.settle();
        let one = f.raw(1);
        assert!(one.claim.is_some() && one.attempts.is_empty(), "{one:?}");
        assert_eq!(f.state(1), QueueState::Running);
        assert_eq!(f.runs(), 1);
    }
}

/// An answer that comes while the next ticket's worktree is made waits for that ticket, which has
/// the slot already, and for no other: not for one that `queue move --first` puts ahead either.
#[test]
fn an_answered_run_goes_before_every_ticket_not_yet_started() {
    let f = Fixture::new(4);
    f.settle();
    let run = f.run_of(1);
    f.open_gate(&run);
    let after = Arc::new(Mutex::new(None));
    let (told, answered) = (after.clone(), run.clone());
    f.on_worktree(move |conn| {
        let mut told = told.lock().unwrap();
        if told.is_none() {
            *told = Some(answer_open_gate(conn, &answered, true));
            crate::queue::suspend_for_place(
                conn,
                &answered,
                &PoolKey::new(AGENT_POOL),
                "implement",
            );
        }
    });
    f.settle();
    assert_eq!(*after.lock().unwrap(), Some(AfterAnswer::WaitsForSlot));
    assert_eq!(f.state(2), QueueState::Running);
    assert!(f.resumed().is_empty());

    move_items_to(&f.conn, &[f.item(4).id], &QueuePlace::First).unwrap();
    f.cancel(2);
    assert_eq!(f.resumed(), [run]);
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.runs(), 2);

    f.cancel(1);
    assert_eq!(f.state(4), QueueState::Running);
    assert_eq!(f.state(3), QueueState::Ready);
}

#[test]
fn an_answered_run_outside_the_queue_takes_no_slot() {
    let (f, _) = Fixture::one_gated_and_one_running(2);
    let other = seed_workflow_run_on_worktree(
        &f.conn,
        "w-alpha-1",
        "iterate-pr",
        WorkflowRunStatus::Running,
        None,
        None,
    );
    f.open_gate(&other);
    assert_eq!(f.answers(&other, true), AfterAnswer::Continues);
    f.settle();
    assert_eq!(f.state(1), QueueState::Gated);
}

#[test]
fn a_new_runner_asks_again_whatever_the_last_one_was_refused() {
    let mut f = Fixture::new(1);
    let reset = f.now.get() + Duration::hours(1);
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), Some(reset));
    f.settle();
    f.fake().refuse.clear();
    f.settle();
    assert_eq!(f.runs(), 0);

    f.restart();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

/// Each setup takes longer than the runner's lease.
#[test]
fn a_slow_worktree_setup_lets_no_second_runner_in() {
    let mut f = Fixture::with_slots(2, 2);
    f.runner.runner_lease = Duration::milliseconds(1500);
    f.restart();

    let refused = Arc::new(Mutex::new(Vec::new()));
    let (seen, store) = (refused.clone(), f.store.clone());
    // The poll below is a second after the last.
    let (from, started) = (f.now.get() + Duration::seconds(1), Instant::now());
    f.on_worktree(move |_| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let now = from + Duration::from_std(started.elapsed()).unwrap();
        let claim = store
            .acquire_runner(&runner_info(1, "other"), Duration::seconds(60), now)
            .unwrap();
        let held = matches!(claim, RunnerClaim::Held(_));
        seen.lock().unwrap().push(held);
    });
    f.poll();
    assert_eq!(*refused.lock().unwrap(), [true, true]);
    assert_eq!(f.runs(), 2);
}

/// With a real engine, as the time limit is its own: the resumed one goes on waiting at the gate
/// that the dead one opened.
#[test]
fn a_gate_whose_time_ran_out_while_no_engine_ran_is_not_asked_again() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.open_gate(&run);
    let def = crate::workflow::parse_workflow_str(
        "workflow ticket-to-pr {\n  meta {\n    trigger = \"manual\"\n    \
         targets = [\"worktree\"]\n  }\n  gate human_approval {\n    prompt = \"Go?\"\n    \
         timeout = \"72h\"\n  }\n}\n",
        "<test>",
    )
    .unwrap();
    f.conn
        .execute(
            "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
            [&run, &serde_json::to_string(&def).unwrap()],
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET step_name = 'human_approval', gate_timeout = '72h', \
             started_at = '2020-01-01T00:00:00Z' WHERE workflow_run_id = ?1",
            [&run],
        )
        .unwrap();
    f.kill_engine(&run);
    f.poll();
    let resume = f.fake().last_resume.clone().expect("the runner resumes it");
    f.set_run_status(&run, "needs_resume");

    let stop = Arc::new(AtomicBool::new(false));
    let params = WorkflowResumeStandalone {
        config: f.config.clone(),
        workflow_run_id: run.clone(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(f.db()),
        conductor_bin_dir: None,
        branch_build: None,
        shutdown: Some(stop.clone()),
        event_sinks: Vec::new(),
        usage_admission: Default::default(),
    };
    let engine = std::thread::spawn(move || {
        if let Err(e) = resume_run_in_pools(&params, &resume) {
            eprintln!("the resumed run: {e}");
        }
    });
    // A gate that is asked again would wait for three days.
    let started = Instant::now();
    while !engine.is_finished() && started.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    stop.store(true, Ordering::SeqCst);
    engine.join().unwrap();

    let steps = crate::workflow::get_workflow_steps(&f.conn, &run).unwrap();
    assert_eq!(steps.len(), 1, "the gate is asked once: {steps:?}");
    assert_eq!(f.run_status(&run).as_deref(), Some("failed"));
    f.settle();
    let reason = f.reason(1);
    assert!(reason.contains("timed out"), "{reason}");
}

/// The queue's readers name the pool the runner's host uses: for a new run the assigned one, for
/// a run that goes on the one it started with.
#[test]
fn the_readers_and_the_host_name_the_same_pool() {
    let f = Fixture::new(2);
    f.settle();
    let run = f.item(1).workflow_run_id.unwrap();
    let kept = PoolKey::new("kept");
    crate::workflow::set_run_place(&f.conn, &run, Runs::Queue, Some(&kept)).unwrap();
    let request = AssignRequest {
        workflow: DEFAULT_WORKFLOW.to_string(),
        pool: "assigned".to_string(),
        repo: None,
        runs: Some(RunsChoice::Queue),
        capacity: Some(1),
        for_: None,
    };
    assign(&f.conn, &f.config.queue, &request, f.now.get()).unwrap();

    let mut of_the_ticket_run = Vec::new();
    let items: Vec<_> = f
        .store
        .list()
        .unwrap()
        .iter()
        .map(|stored| stored.decode::<ConductorItem>().unwrap())
        .collect();
    // What the status reads of all its items at once names the same pools (#4666).
    let listed = &mut crate::queue::runkon::host::PoolFacts::read(
        &f.conn,
        &items.iter().collect::<Vec<_>>(),
    )
    .unwrap();
    for stored in f.store.list().unwrap() {
        let item = stored.decode::<ConductorItem>().unwrap();
        let read = stored.decode::<StoredPayload>().unwrap();
        for name in &item.phases {
            let phase = f.host.phases().get(name).unwrap();
            let pool = f.host.pool(&item, phase).unwrap();
            let alone = &mut Default::default();
            let shown = shown_pool(&f.conn, &f.config, alone, &read, phase, f.now.get());
            assert_eq!(shown, pool, "{name} of item {}", item.id);
            let shown = shown_pool(&f.conn, &f.config, listed, &read, phase, f.now.get());
            assert_eq!(
                shown, pool,
                "{name} of item {} with the list's facts",
                item.id
            );
            if name.as_str() == RUN_PHASE {
                of_the_ticket_run.push(pool);
            }
        }
    }
    assert_eq!(of_the_ticket_run, [kept, PoolKey::new("assigned")]);
}

// ---------------------------------------------------------------------------
// Pausing runs (#3911)
// ---------------------------------------------------------------------------

impl Fixture {
    /// A person pauses `run_id`, as `conductor workflow pause` does.
    fn person_pauses(&self, run_id: &str) {
        let paused = crate::queue::run_ops::pause_run_at(
            &self.conn,
            run_id,
            "devin",
            Some("switching accounts"),
            self.now.get(),
        )
        .unwrap();
        assert!(paused.in_effect, "no engine holds a fake run: {paused:?}");
    }

    /// The pause request on `run_id`'s tree: who asked for it.
    fn paused_by(&self, run_id: &str) -> Option<String> {
        crate::workflow::get_workflow_run(&self.conn, run_id)
            .unwrap()
            .unwrap()
            .pause
            .clone()
            .map(|p| p.by)
    }

    /// `queue status --json`'s `in_flight`.
    fn in_flight(&self) -> bool {
        let read = crate::queue::read_queue(
            &self.conn,
            &self.config,
            crate::queue::ItemFilter::All,
            &mut crate::workflow::StepLimits::default(),
        )
        .unwrap();
        crate::queue::QueueStatus::new(&read.entries, &read.runner.unwrap()).in_flight
    }
}

/// `queue pause --in-flight` pauses each run under way, and `queue resume` resumes exactly those:
/// not the run a person had paused before.
#[test]
fn queue_pause_in_flight_pauses_the_runs_under_way_and_queue_resume_resumes_exactly_those() {
    let f = Fixture::with_slots(2, 2);
    f.settle();
    let (theirs, ours) = (f.run_of(1), f.run_of(2));
    assert_eq!(f.state(2), QueueState::Running);
    f.person_pauses(&theirs);
    f.settle();

    let request = PauseRequest {
        reason: Some("installing".into()),
        in_flight: true,
        ..Default::default()
    };
    let paused = crate::queue::pause_queue_reporting(&f.conn, &request, f.now.get()).unwrap();
    let ids = |runs: &[crate::queue::RunPause]| -> Vec<String> {
        runs.iter().map(|r| r.run_id.clone()).collect()
    };
    assert_eq!(ids(&paused.paused), std::slice::from_ref(&ours));
    assert_eq!(
        ids(&paused.kept),
        std::slice::from_ref(&theirs),
        "a person's pause is kept"
    );
    assert_eq!(paused.pause.paused_runs, std::slice::from_ref(&ours));
    assert_eq!(
        f.paused_by(&ours).as_deref(),
        Some(crate::queue::QUEUE_PAUSE_BY)
    );
    assert_eq!(f.paused_by(&theirs).as_deref(), Some("devin"));

    // Nothing new starts while the queue is paused, though both places are free.
    f.add("alpha", "3", "main", None);
    f.settle();
    assert_eq!(f.state(3), QueueState::Ready);
    assert!(f.resumed().is_empty());

    // The runner resumes no run it started less than its `start_grace` (2 minutes) ago.
    f.advance(120);
    let resumed = crate::queue::resume_queue_reporting(&f.conn, f.now.get()).unwrap();
    assert_eq!(resumed.resumed_runs, std::slice::from_ref(&ours));
    f.settle();
    assert_eq!(
        f.resumed(),
        std::slice::from_ref(&ours),
        "only the run the queue pause paused"
    );
    assert_eq!(f.paused_by(&ours), None);
    assert_eq!(f.paused_by(&theirs).as_deref(), Some("devin"));
    assert_eq!(f.run_status(&theirs).as_deref(), Some("waiting"));
    // The run a person paused holds no place, so the new ticket has the second one.
    assert_eq!(f.state(3), QueueState::Running);
}

/// `queue pause --except` starts, finishes and merges the named ticket while the others wait.
#[test]
fn queue_pause_except_starts_finishes_and_merges_the_named_ticket_while_the_others_wait() {
    let f = Fixture::new(3);
    let request = PauseRequest {
        reason: Some("the release waits for #2".into()),
        except: vec!["alpha#2".into()],
        ..Default::default()
    };
    let paused = crate::queue::pause_queue_reporting(&f.conn, &request, f.now.get()).unwrap();
    assert!(paused.unknown_except.is_empty(), "{paused:?}");
    f.settle();
    assert_eq!(f.state(2), QueueState::Running, "the named ticket starts");
    assert_eq!(f.state(1), QueueState::Ready);
    assert_eq!(f.state(3), QueueState::Ready);
    assert_eq!(f.runs(), 1);

    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging, "{:?}", f.item(2));
    f.finish_merge(2);
    assert_eq!(f.merges(), [f.item(2).id]);
    assert_eq!(f.state(1), QueueState::Ready);
    assert_eq!(f.state(3), QueueState::Ready);
    assert_eq!(f.runs(), 1, "the others waited");

    resume_queue(&f.conn, f.now.get()).unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

/// A paused item takes no pool place: the next ticket gets it. And it isn't in flight, so
/// `finish.sh` and the `release` run don't wait for it.
#[test]
fn a_paused_item_takes_no_pool_place_and_is_not_in_flight() {
    let f = Fixture::new(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Ready);
    let run = f.run_of(1);
    f.person_pauses(&run);
    f.settle();
    assert_eq!(
        f.state(2),
        QueueState::Running,
        "the paused item gave its place up"
    );
    assert!(f.in_flight());

    f.cancel(2);
    assert!(
        !f.in_flight(),
        "with only a paused item left, nothing is in flight"
    );
    assert_eq!(f.run_status(&run).as_deref(), Some("waiting"));
}

/// A pause the queue can't read holds the start: a read that fails doesn't release what the pause
/// may be holding (#3911).
#[test]
fn an_unreadable_queue_pause_holds_the_start_with_its_reason() {
    let f = Fixture::new(1);
    f.conn
        .execute(
            "INSERT INTO conductor_queue_pause (id, except_tickets, paused_runs, let_merges_finish) \
             VALUES (1, 'not json', '[]', 0)",
            [],
        )
        .unwrap();
    let now = f.now.get();
    f.host.begin_poll(&f.conn, now).unwrap();
    let phases = f.host.phases();
    let phase = phases.get(&RUN_PHASE.into()).unwrap();
    match f.host.may_start(&f.raw(1), phase, now).unwrap() {
        runkon_queue::StartGate::NotYet { reason } => {
            assert!(
                reason.contains("could not read the queue pause"),
                "{reason}"
            );
        }
        other => panic!("an unreadable pause must hold the start, got {other:?}"),
    }
}

/// A run `queue resume` can't resume stays recorded, is reported, and the next resume tries it
/// again (#3911).
#[test]
fn queue_resume_reports_a_run_it_could_not_resume_and_keeps_it_for_the_next_resume() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    let request = PauseRequest {
        in_flight: true,
        ..Default::default()
    };
    let paused = crate::queue::pause_queue_reporting(&f.conn, &request, f.now.get()).unwrap();
    assert_eq!(paused.pause.paused_runs, std::slice::from_ref(&run));

    // The item is gone, so the run is no queue item's and nothing resumes it.
    f.remove(1);
    let first = crate::queue::resume_queue_reporting(&f.conn, f.now.get()).unwrap();
    assert!(first.resumed_runs.is_empty(), "{first:?}");
    assert_eq!(first.failed_runs.len(), 1, "{first:?}");
    assert_eq!(first.failed_runs[0].run_id, run);
    assert!(!first.failed_runs[0].error.is_empty());
    let own = crate::queue::pause::read_own_pause(&f.conn).unwrap();
    assert_eq!(own.paused_runs, std::slice::from_ref(&run));

    // The next resume tries it again, and settles once the run has ended.
    let second = crate::queue::resume_queue_reporting(&f.conn, f.now.get()).unwrap();
    assert_eq!(second.failed_runs.len(), 1, "retried: {second:?}");
    f.set_run_status(&run, "cancelled");
    let third = crate::queue::resume_queue_reporting(&f.conn, f.now.get()).unwrap();
    assert!(third.failed_runs.is_empty(), "{third:?}");
    let own = crate::queue::pause::read_own_pause(&f.conn).unwrap();
    assert!(own.paused_runs.is_empty());
}
