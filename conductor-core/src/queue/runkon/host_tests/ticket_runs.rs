//! Ticket runs: what starts when, how a run's end is read, and starts that fail.

use super::*;
use crate::test_helpers::{
    insert_test_acceptance_record, insert_test_agent_run_with, insert_test_approval_gate,
    insert_test_pushback_gate, insert_test_pushback_record, insert_test_pushback_stop,
    insert_test_review_stop, test_review_stop_output, TestAgentRun,
};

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
    let output = test_review_stop_output(42, &"a".repeat(40), "false");
    // After the review: it started just now.
    let at = (Utc::now() + Duration::seconds(5)).to_rfc3339();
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
        let later = (Utc::now() + Duration::seconds(60)).to_rfc3339();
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
    let (parent, started): (String, String) = f
        .conn
        .query_row(
            "SELECT parent_run_id, started_at FROM workflow_runs WHERE id = ?1",
            [&run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // The failed agent run that carries the limit text, with a reset an hour away.
    let reset = (Utc::now() + Duration::hours(1)).timestamp();
    let at = DateTime::parse_from_rfc3339(&started).unwrap() + Duration::seconds(1);
    insert_test_agent_run_with(
        &f.conn,
        &TestAgentRun {
            id: "limit-agent",
            worktree_id: None,
            session_id: None,
            status: "failed",
            runtime: "claude",
            parent_run_id: Some(&parent),
            started_at: &at.to_rfc3339(),
        },
    );
    f.conn
        .execute(
            "UPDATE agent_runs SET result_text = ?1 WHERE id = 'limit-agent'",
            [format!("Claude AI usage limit reached|{reset}")],
        )
        .unwrap();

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
    use runkon_queue::{Pause, PauseAllow, RunnerStore as _};

    for finish in [false, true] {
        let f = Fixture::new(2);
        f.settle();
        let mut pause = Pause::new("cutting a release", f.now.get());
        if finish {
            pause = pause.allowing(PauseAllow::FinishPhases);
        }
        f.store.set_paused(Some(pause), f.now.get()).unwrap();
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

        f.store.set_paused(None, f.now.get()).unwrap();
        f.settle();
        assert_eq!(f.merges(), [f.item(1).id]);
        assert_eq!(f.check_launches().len(), 1);
    }
}
