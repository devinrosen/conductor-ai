//! The `queue` commands: what they refuse, what they change and show, and what the runner does
//! after them.

use super::retries::{already_fixed_with_a_dependent, first_run_failed, parked_chain};
use super::*;
use crate::queue::change::retry_loaded;
use crate::queue::readiness::StoredLookup;
use crate::queue::runner::{
    clear_holds, empty_summary, request_stop_at, runner_status, start_failure_is_transient,
    withdraw_stop_at, ParkedBuckets, StopWithdrawn, DEFAULT_HOLD_SECS,
};
use crate::queue::{
    approve_item, clear, clear_fixing, edit_item, find_item, get_item, hold_item, list_items,
    mark_fixing, needs_person, park_item, park_kind_at, parking, recommended_command, refresh,
    remove_item, retry_item, retry_item_after, retry_item_after_at, retry_item_by_id, retry_plan,
    set_sign_off, set_state, snapshot, status_json, AlreadyFixed, IssueCloser, QueueStatusItem,
    RetryAction, RetryOutcome, RetryRequest, RunnerStatus, StatusEntry,
};
use crate::waits::{PersonRequestKind, ResourceWait, Wait};
use crate::workflow::WorkflowStepStatus;

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// `conductor queue retry <spec> [--from-step <step>]`.
fn retry_spec(f: &Fixture, spec: &str, from_step: Option<&str>) -> Result<RetryOutcome> {
    let request = RetryRequest::new(None, from_step.map(str::to_string)).unwrap();
    retry_item(
        &f.conn,
        spec,
        &request,
        &NoClose,
        crate::queue::Actor::Person,
    )
}

/// `conductor queue retry <spec> --start-over`.
fn start_over(f: &Fixture, spec: &str) -> Result<RetryOutcome> {
    retry_item(
        &f.conn,
        spec,
        &RetryRequest::StartOver,
        &NoClose,
        crate::queue::Actor::Person,
    )
}

/// `conductor queue retry <spec> --start-over --after <after>`.
fn retry_spec_after(f: &Fixture, spec: &str, after: &str) -> Result<RetryOutcome> {
    let request = RetryRequest::StartOver;
    retry_item_after_at(
        &f.conn,
        spec,
        &request,
        &NoClose,
        Some(after),
        f.now.get(),
        crate::queue::Actor::Person,
    )
}

/// Item `n` as the commands show it.
fn shown(f: &Fixture, n: usize) -> QueueItem {
    get_item(&f.conn, &f.item(n).id).unwrap()
}

/// Item `n`, which hasn't started, failed in its run.
fn fail(f: &Fixture, n: usize) {
    let id = f.item(n).id;
    park_item(&f.conn, &id, "failed", ParkedFrom::Run, None, None, None).unwrap();
}

/// Item `n`, which hasn't started, is in `state`.
fn put(f: &Fixture, n: usize, state: QueueState) {
    set_state(&f.conn, &f.item(n).id, state, None).unwrap();
}

/// Item `n` waits for a sign-off.
fn needs_sign_off(f: &Fixture, n: usize) {
    park_item(
        &f.conn,
        &f.item(n).id,
        "the PR changes the pipeline",
        ParkedFrom::Merge,
        None,
        Some(SignOff::Needed),
        None,
    )
    .unwrap();
}

/// What `queue status` lists, with GitHub asked and from the database alone.
fn both_statuses(f: &Fixture) -> [Vec<StatusEntry>; 2] {
    let lookup = FakeLookup(f.github.clone());
    [
        refresh(&f.conn, &f.config, &lookup).unwrap(),
        snapshot(&f.conn, &f.config).unwrap(),
    ]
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

/// Assert that `request` for `item_id` is refused with `code` and leaves the item as it was.
#[track_caller]
fn assert_refused(f: &Fixture, item_id: &str, request: &RetryRequest, code: &str) {
    let before = get_item(&f.conn, item_id).unwrap();
    let err = retry_item_by_id(
        &f.conn,
        item_id,
        request,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap_err();
    assert_eq!(refusal_code(err), code, "{request:?}");
    assert_eq!(get_item(&f.conn, item_id).unwrap(), before, "{request:?}");
}

/// The actions a retry of alpha#1 offers, with the step of each.
fn retry_options(f: &Fixture) -> Vec<(RetryAction, Option<String>)> {
    let plan = retry_plan(&f.conn, &shown(f, 1)).unwrap();
    plan.expect("alpha#1 failed")
        .options
        .into_iter()
        .map(|o| (o.action, o.from_step))
        .collect()
}

// ---------------------------------------------------------------------------------------
// Usage holds and gates
// ---------------------------------------------------------------------------------------

#[test]
fn clearing_the_holds_makes_the_next_launch_checked_again() {
    let f = Fixture::new(1);
    let reset = f.now.get() + Duration::hours(1);
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), Some(reset));
    f.settle();
    let held_until = || runner_status(&f.conn).unwrap().admission_hold_until;
    assert_eq!(held_until(), Some(reset.to_rfc3339()));
    assert_eq!(f.asked_about(DEFAULT_WORKFLOW), 1);

    // Cleared, the next poll asks again; still refused, it holds again.
    assert!(clear_holds(&f.conn).unwrap());
    assert!(!clear_holds(&f.conn).unwrap(), "nothing left to clear");
    assert_eq!(held_until(), None);
    f.settle();
    assert_eq!(f.asked_about(DEFAULT_WORKFLOW), 2);
    assert_eq!(held_until(), Some(reset.to_rfc3339()));
    assert_eq!(f.runs(), 0);

    // Cleared once it fits, it starts.
    clear_holds(&f.conn).unwrap();
    f.fake().refuse.clear();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_seven_day_refusal_without_a_five_hour_reading_holds_until_the_seven_day_reset() {
    let f = Fixture::new(1);
    let reset = f.now.get() + Duration::days(4);
    f.fake().seven_day_only = true;
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), Some(reset));
    f.settle();
    let held_until = || runner_status(&f.conn).unwrap().admission_hold_until;
    assert_eq!(held_until(), Some(reset.to_rfc3339()));

    f.advance(Duration::days(3).num_seconds());
    f.settle();
    assert_eq!(held_until(), Some(reset.to_rfc3339()));
    assert_eq!(
        f.asked_about(DEFAULT_WORKFLOW),
        1,
        "not asked while it holds"
    );
    assert_eq!(f.state(1), QueueState::Ready);
    assert_eq!(f.runs(), 0);

    f.fake().refuse.clear();
    f.advance(Duration::days(1).num_seconds());
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_seven_day_refusal_without_any_reset_time_holds_for_the_default_time() {
    let f = Fixture::new(1);
    f.fake().seven_day_only = true;
    f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), None);
    let report = f.poll();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let until = f.now.get() + Duration::seconds(DEFAULT_HOLD_SECS);
    assert_eq!(
        runner_status(&f.conn).unwrap().admission_hold_until,
        Some(until.to_rfc3339())
    );
    assert_eq!(f.state(1), QueueState::Ready);
    assert_eq!(f.runs(), 0);
}

#[test]
fn clearing_the_holds_ends_a_live_runners_merge_hold() {
    let f = Fixture::new(1);
    f.settle();
    f.finish_approved(1);
    let reset = f.now.get() + Duration::hours(1);
    f.fake().refuse.insert(MERGE_WORKFLOW.into(), Some(reset));
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.asked_about(MERGE_WORKFLOW), 1);

    assert!(clear_holds(&f.conn).unwrap());
    f.fake().refuse.clear();
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.asked_about(MERGE_WORKFLOW), 2);
}

#[test]
fn a_stop_is_withdrawn_until_the_runner_was_told_of_it() {
    let f = Fixture::new(1);
    assert_eq!(
        request_stop_at(&f.conn, f.now.get()).unwrap(),
        Some(std::process::id())
    );
    assert_eq!(
        withdraw_stop_at(&f.conn, f.now.get()).unwrap(),
        StopWithdrawn::GoesOn
    );
    assert!(!f.poll().poll.stop);
    assert_eq!(f.runs(), 1);

    request_stop_at(&f.conn, f.now.get()).unwrap();
    assert!(f.poll().poll.stop);
    assert_eq!(
        withdraw_stop_at(&f.conn, f.now.get()).unwrap(),
        StopWithdrawn::Exiting
    );
}

#[test]
fn an_answer_to_a_replaced_gate_is_refused() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.open_gate(&run);
    crate::workflow::supersede_waiting_gates(&f.conn, &run).unwrap();

    let gate = format!("{run}-gate");
    let answer = GateAnswer::Reject { feedback: None };
    let err = crate::queue::answer_gate(
        &f.conn,
        &run,
        Some(&gate),
        "alice",
        answer,
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("asks again"), "{err}");
    let steps = crate::workflow::get_workflow_steps(&f.conn, &run).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Skipped);
}

// ---------------------------------------------------------------------------------------
// Retries
// ---------------------------------------------------------------------------------------

#[test]
fn retry_refuses_what_it_cannot_retry() {
    let f = parked_chain();
    let msg = |spec: &str, step: Option<&str>| retry_spec(&f, spec, step).unwrap_err().to_string();

    // An item behind another names the one that failed, also from further down.
    assert!(msg("alpha#2", None).contains("waits on alpha#1; retry that instead"));
    assert!(msg("beta#1", None).contains("waits on alpha#1"));
    assert!(msg("alpha#1", Some("nope")).contains("step 'nope' not found"));
    edit_item(&f.conn, &f.item(1).id, |item| item.workflow_run_id = None).unwrap();
    assert!(msg("alpha#1", Some("verify")).contains("has no run to resume"));
    start_over(&f, "alpha#1").unwrap();
    assert!(msg("alpha#1", None).contains("is pending, not failed"));

    let f = Fixture::new(1);
    needs_sign_off(&f, 1);
    let err = retry_spec(&f, "alpha#1", None).unwrap_err().to_string();
    assert!(err.contains("conductor queue approve alpha#1"), "{err}");
}

#[test]
fn a_retry_recommends_resuming_at_the_failed_step() {
    let f = parked_chain();
    assert_eq!(
        retry_options(&f),
        [
            (RetryAction::Resume, Some("verify".to_string())),
            (RetryAction::StartOver, None),
        ]
    );
    let plan = retry_plan(&f.conn, &shown(&f, 1)).unwrap().unwrap();
    assert_eq!(
        plan.options[0].description,
        "Resumes the run from step verify. Earlier finished steps are kept."
    );
    assert_eq!(
        plan.options[1].description,
        "Starts the ticket over with a new run in the same worktree."
    );
    assert_eq!(
        plan.command("alpha#1"),
        "conductor queue retry alpha#1 --from-step verify"
    );
}

#[test]
fn a_failure_in_a_child_run_resumes_at_the_step_that_called_it() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    let child = seed_workflow_run_on_worktree(
        &f.conn,
        &f.item(1).worktree_id.unwrap(),
        "iterate-pr",
        WorkflowRunStatus::Failed,
        Some(&run),
        None,
    );
    f.fail_step(&child, "address-reviews", "boom", 0);
    f.fail_step(&run, "workflow:iterate-pr", "child failed", 0);
    f.settle();
    let reason = f.reason(1);
    assert!(reason.contains("address-reviews"), "{reason}");
    let step = Some("workflow:iterate-pr".to_string());
    assert_eq!(retry_options(&f)[0], (RetryAction::Resume, step.clone()));

    // The recommended step is one the resume takes.
    let id = f.item(1).id;
    let outcome = retry_item_by_id(
        &f.conn,
        &id,
        &RetryRequest::Resume(None),
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(outcome.resume_from_step, step);
    f.settle();
    assert_eq!(f.fake().resumes, [(run, step)]);
}

#[test]
fn a_run_that_died_without_a_failed_step_resumes_at_its_newest_unfinished_one() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.end_run(&run, "failed", "Not logged in", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(retry_options(&f), [(RetryAction::StartOver, None)]);

    let steps = [
        ("plan", "completed"),
        ("implement", "running"),
        ("lint", "skipped"),
    ];
    for (i, (step, status)) in steps.into_iter().enumerate() {
        insert_test_wf_step(
            &f.conn,
            &format!("{run}-{step}"),
            &run,
            step,
            "actor",
            status,
            i as i64,
            &format!("2026-01-01T00:00:0{i}Z"),
            None,
            None,
        );
    }
    assert_eq!(
        retry_options(&f)[0],
        (RetryAction::Resume, Some("implement".to_string()))
    );
}

/// The way to resume a queued run before its usage reset (#4361), as the refusal gives it: cancel
/// the wait, let the runner poll once, retry from the step that hit the limit.
#[test]
fn a_run_that_waits_for_a_usage_reset_is_resumed_early_by_a_cancel_and_a_retry() {
    // In the first seconds after the failure, the limit is also found in the agent's text.
    for (case, ago_secs, found_in_text) in [("later", 600, false), ("at once", 0, true)] {
        let f = Fixture::new(1);
        f.settle();
        let run = f.run_of(1);
        f.ended_step(&run, "plan", "completed", "planned");
        if found_in_text {
            f.agent_hits_a_usage_limit(&run);
        }
        f.fail_step(&run, "implement", "You've hit your 5-hour limit", ago_secs);
        f.waits_for_usage_reset(&run);
        f.settle();
        assert_eq!(f.state(1), QueueState::Running, "{case}");
        let refused = crate::queue::resume_run(&f.conn, &f.config, &run, &Default::default())
            .unwrap_err()
            .to_string();
        let cancel = format!("`conductor workflow cancel {run}`");
        assert!(refused.contains(&cancel), "{case}: {refused}");
        let retry = "`conductor queue retry alpha#1 --from-step implement`";
        assert!(refused.contains(retry), "{case}: {refused}");

        let outcome = crate::workflow::cancel_run(&f.conn, &run, "Cancelled by user").unwrap();
        assert_eq!(
            outcome,
            crate::workflow::CancelOutcome::UsageWaitEnded,
            "{case}"
        );
        let said = outcome.describe();
        assert!(said.contains("stays failed"), "{case}: {said}");
        f.poll();
        let reason = f.reason(1);
        assert!(reason.contains("implement"), "{case}: {reason}");
        assert!(reason.contains("5-hour limit"), "{case}: {reason}");
        let step = Some("implement".to_string());
        assert_eq!(
            retry_options(&f),
            [
                (RetryAction::Resume, step.clone()),
                (RetryAction::StartOver, None),
            ],
            "{case}"
        );

        retry_spec(&f, "alpha#1", Some("implement")).unwrap();
        f.settle();
        assert_eq!(f.fake().resumes, [(run.clone(), step)], "{case}");
        assert_eq!(f.state(1), QueueState::Running, "{case}");
        assert_eq!(f.run_of(1), run, "{case}");
        assert_eq!(f.runs(), 1, "{case}: no new run");
        let steps = crate::workflow::get_workflow_steps(&f.conn, &run).unwrap();
        let plan = steps.iter().find(|s| s.step_name == "plan").unwrap();
        assert_eq!(plan.status, WorkflowStepStatus::Completed, "{case}");
    }
}

/// A retry that resumes a run goes on in the pool the run started with (#4086).
#[test]
fn a_resumed_run_keeps_its_pool_when_another_is_assigned() {
    use crate::queue::assignments::{assign, AssignRequest, RunsChoice};
    let f = Fixture::new(0);
    let assign_tickets = |pool: &str| {
        let request = AssignRequest {
            workflow: crate::queue::DEFAULT_WORKFLOW.into(),
            pool: pool.into(),
            repo: None,
            runs: Some(RunsChoice::Queue),
            capacity: Some(1),
            for_: None,
        };
        assign(&f.conn, &f.config.queue, &request, f.now.get()).unwrap();
    };
    assign_tickets("before");
    f.add("alpha", "1", "main", None);
    f.settle();
    let run = f.run_of(1);
    f.fail_step(&run, "implement", "boom", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);

    assign_tickets("after");
    let resume = RetryRequest::Resume(None);
    retry_item_by_id(
        &f.conn,
        &f.item(1).id,
        &resume,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    f.settle();
    assert_eq!(f.fake().resumes, [(run, Some("implement".to_string()))]);
    let agent_pool = f.fake().last_resume.clone().unwrap().agent_pool;
    assert_eq!(agent_pool.unwrap().as_str(), "before");
}

#[test]
fn a_run_that_cannot_be_resumed_only_starts_over() {
    type Lose = fn(&Fixture);
    let cases: [(&str, Lose); 7] = [
        ("completed", |f| f.set_run_status(&f.run_of(1), "completed")),
        ("cancelled", |f| f.set_run_status(&f.run_of(1), "cancelled")),
        ("running", |f| f.set_run_status(&f.run_of(1), "running")),
        ("no such run", |f| f.delete_run(&f.run_of(1))),
        ("no run", |f| {
            edit_item(&f.conn, &f.item(1).id, |item| item.workflow_run_id = None).unwrap();
        }),
        ("no such worktree", |f| {
            f.conn.execute("DELETE FROM worktrees", []).unwrap();
        }),
        ("no worktree", |f| {
            edit_item(&f.conn, &f.item(1).id, |item| item.worktree_id = None).unwrap();
        }),
    ];
    for (case, lose) in cases {
        let f = parked_chain();
        f.conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        lose(&f);
        assert_eq!(
            retry_options(&f),
            [(RetryAction::StartOver, None)],
            "{case}"
        );
        let id = f.item(1).id;
        // A retry without options resumes, so it is refused too (#4450), with the reason and
        // the command that starts the ticket over.
        let requests = [
            RetryRequest::Default,
            RetryRequest::Resume(None),
            RetryRequest::Resume(Some("verify".to_string())),
        ];
        for request in requests {
            assert_refused(&f, &id, &request, "queue_retry_unavailable");
            let message = retry_item_by_id(
                &f.conn,
                &id,
                &request,
                &NoClose,
                crate::queue::Actor::Person,
            )
            .unwrap_err()
            .to_string();
            let start_over = "`conductor queue retry alpha#1 --start-over`";
            assert!(message.contains(start_over), "{case}: {message}");
        }
        // The web route refuses the same retry without an option.
        let refusal = crate::queue::default_retry_refusal(&f.conn, &id)
            .unwrap()
            .unwrap_or_else(|| panic!("{case}: not refused"));
        assert_eq!(refusal.reason.code(), "queue_retry_unavailable", "{case}");
        assert!(refusal.message.contains("--start-over"), "{case}");
    }
}

/// `conductor queue retry` without options resumes a failed run from the recommended step
/// (#4450): the run and its finished steps are kept, and the message names the step.
#[test]
fn a_plain_retry_resumes_a_failed_run_from_the_recommended_step() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.ended_step(&run, "plan", "completed", "planned");
    f.fail_step(&run, "verify", "boom", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    let plan = retry_plan(&f.conn, &shown(&f, 1)).unwrap().unwrap();
    let recommended = plan.recommended().unwrap();
    assert_eq!(recommended.action, RetryAction::Resume);
    assert_eq!(recommended.from_step.as_deref(), Some("verify"));
    assert_eq!(
        crate::queue::default_retry_refusal(&f.conn, &f.item(1).id).unwrap(),
        None
    );

    let outcome = retry_spec(&f, "alpha#1", None).unwrap();
    assert_eq!(outcome.action, RetryAction::Resume);
    assert_eq!(outcome.resume_from_step.as_deref(), Some("verify"));
    let message = outcome.message(true);
    assert!(
        message.starts_with("Retrying alpha#1: its run resumes from step verify."),
        "{message}"
    );
    let item = shown(&f, 1);
    assert_eq!(item.state, QueueState::Ready);
    assert_eq!(item.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(item.workflow_run_id.as_deref(), Some(run.as_str()));

    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("verify".into()))]);
    assert_eq!(f.run_of(1), run);
    assert_eq!(f.runs(), 1, "no new run");
    let steps = crate::workflow::get_workflow_steps(&f.conn, &run).unwrap();
    let planned = steps.iter().find(|s| s.step_name == "plan").unwrap();
    assert_eq!(planned.status, WorkflowStepStatus::Completed);
}

/// `--start-over` starts a new run of a failed run that could be resumed, as a plain retry did
/// before #4450.
#[test]
fn start_over_starts_a_new_run_of_a_run_that_could_be_resumed() {
    let f = parked_chain();
    assert_eq!(retry_options(&f)[0].0, RetryAction::Resume);
    let runs = f.runs();
    let outcome = start_over(&f, "alpha#1").unwrap();
    assert_eq!(outcome.action, RetryAction::StartOver);
    assert_eq!(outcome.resume_from_step, None);
    let message = outcome.message(true);
    assert!(message.contains("it starts a new run"), "{message}");
    let item = shown(&f, 1);
    assert_eq!(item.state, QueueState::Pending);
    assert_eq!(item.workflow_run_id, None);
    assert_eq!(item.resume_from_step, None);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.runs(), runs + 1);
    assert!(f.fake().resumes.is_empty());
}

/// A plain retry of an item marked as being fixed resumes its run too, and ends the mark.
#[test]
fn a_plain_retry_of_an_item_being_fixed_resumes_its_run() {
    let f = parked_chain();
    mark_fixing(
        &f.conn,
        "alpha#1",
        "fixing CI",
        None,
        f.now.get(),
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(
        park_kind_at(&shown(&f, 1), f.now.get()),
        Some(ParkKind::BeingFixed)
    );
    let outcome = retry_spec(&f, "alpha#1", None).unwrap();
    assert_eq!(outcome.action, RetryAction::Resume);
    assert_eq!(outcome.resume_from_step.as_deref(), Some("verify"));
    let item = shown(&f, 1);
    assert_eq!(item.state, QueueState::Ready);
    assert_eq!(item.being_fixed, None);
}

/// The command `queue status` recommends does what the recommended option says: `--from-step`
/// for a resume, `--start-over` for a start over, which a plain retry no longer does (#4450).
#[test]
fn the_recommended_command_names_its_option() {
    let f = parked_chain();
    let plan = retry_plan(&f.conn, &shown(&f, 1)).unwrap().unwrap();
    assert_eq!(
        plan.command("alpha#1"),
        "conductor queue retry alpha#1 --from-step verify"
    );
    edit_item(&f.conn, &f.item(1).id, |item| item.workflow_run_id = None).unwrap();
    let plan = retry_plan(&f.conn, &shown(&f, 1)).unwrap().unwrap();
    assert_eq!(plan.recommended().unwrap().action, RetryAction::StartOver);
    assert_eq!(
        plan.command("alpha#1"),
        "conductor queue retry alpha#1 --start-over"
    );
}

#[test]
fn a_retry_is_refused_with_a_code_in_every_other_state() {
    let all = [
        RetryRequest::Default,
        RetryRequest::MergeAgain,
        RetryRequest::StartOver,
        RetryRequest::Resume(None),
    ];
    let f = parked_chain();
    let (root, dependent) = (shown(&f, 1), shown(&f, 2));
    assert_eq!(retry_plan(&f.conn, &dependent).unwrap(), None);
    for request in &all {
        assert_refused(&f, &dependent.id, request, "queue_item_waiting");
    }
    let refused = || {
        retry_item_by_id(
            &f.conn,
            &dependent.id,
            &RetryRequest::Default,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap_err()
        .to_string()
    };
    assert!(refused().contains("alpha#1"), "{}", refused());
    for request in [
        RetryRequest::MergeAgain,
        RetryRequest::Resume(Some("nope".to_string())),
    ] {
        assert_refused(&f, &root.id, &request, "queue_retry_unavailable");
    }

    set_sign_off(&f.conn, &root.id, Some(SignOff::Needed)).unwrap();
    assert_eq!(retry_plan(&f.conn, &shown(&f, 1)).unwrap(), None);
    for request in &all {
        assert_refused(&f, &root.id, request, "queue_item_needs_sign_off");
        assert_refused(&f, &dependent.id, request, "queue_item_waiting");
    }
    // A retry of the root would be refused too, so the dependent is told to approve it.
    let approve = "`conductor queue approve alpha#1`";
    assert!(refused().contains(approve), "{}", refused());

    for state in [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Merging,
        QueueState::Merged,
        QueueState::Closed,
    ] {
        let f = Fixture::new(1);
        put(&f, 1, state);
        let item = shown(&f, 1);
        assert_eq!(item.state, state);
        assert_eq!(retry_plan(&f.conn, &item).unwrap(), None, "{state}");
        for request in &all {
            assert_refused(&f, &item.id, request, "queue_item_not_failed");
        }
    }

    // Only an item's own ID names it: "1" is a ticket here.
    for id in ["nope", "1", "alpha#1"] {
        let err = retry_item_by_id(
            &f.conn,
            id,
            &RetryRequest::Default,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap_err();
        assert_eq!(refusal_code(err), "queue_item_not_found");
    }
}

#[test]
fn a_retry_request_refuses_a_step_that_does_not_fit_the_action() {
    let step = || Some("verify".to_string());
    assert_eq!(RetryRequest::new(None, None), Ok(RetryRequest::Default));
    for action in [None, Some(RetryAction::Resume)] {
        assert_eq!(
            RetryRequest::new(action, step()),
            Ok(RetryRequest::Resume(step()))
        );
        assert!(RetryRequest::new(action, Some(" ".to_string())).is_err());
    }
    assert_eq!(
        RetryRequest::new(Some(RetryAction::Resume), None),
        Ok(RetryRequest::Resume(None))
    );
    for action in [RetryAction::MergeAgain, RetryAction::StartOver] {
        assert!(RetryRequest::new(Some(action), None).is_ok());
        let err = RetryRequest::new(Some(action), step()).unwrap_err();
        assert!(err.contains(action.as_str()), "{err}");
    }
}

#[test]
fn a_retry_of_an_item_that_failed_again_since_is_refused() {
    let f = parked_chain();
    let seen = shown(&f, 1);
    start_over(&f, "alpha#1").unwrap();
    fail(&f, 1);
    let before = shown(&f, 1);
    let err = retry_loaded(
        &f.conn,
        &seen,
        &RetryRequest::StartOver,
        &NoClose,
        None,
        crate::queue::Actor::Person.into(),
    )
    .unwrap_err();
    assert_eq!(refusal_code(err), "queue_item_changed");
    assert_eq!(shown(&f, 1), before);
}

#[test]
fn two_retries_at_once_start_one_run() {
    let f = Fixture::new(1);
    fail(&f, 1);
    let (db, id) = (f.db(), f.item(1).id);

    let start = std::sync::Barrier::new(2);
    let results: Vec<Result<RetryOutcome>> = std::thread::scope(|s| {
        let retries: Vec<_> = (0..2)
            .map(|_| {
                s.spawn(|| {
                    let conn = crate::db::open_database(&db).unwrap();
                    start.wait();
                    retry_item_by_id(
                        &conn,
                        &id,
                        &RetryRequest::StartOver,
                        &NoClose,
                        crate::queue::Actor::Person,
                    )
                })
            })
            .collect();
        retries.into_iter().map(|t| t.join().unwrap()).collect()
    });

    let refused: Vec<&str> = results
        .into_iter()
        .filter_map(|result| result.err().map(refusal_code))
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        ["queue_item_changed", "queue_item_not_failed"].contains(&refused[0]),
        "{refused:?}"
    );
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.runs(), 1);
}

// ---------------------------------------------------------------------------------------
// Retries that wait for another item
// ---------------------------------------------------------------------------------------

/// The other item merged already: the retry is made at the runner's next poll, on the new base,
/// as when the other item merges after the retry was asked for.
#[test]
fn retry_after_an_item_that_already_merged_retries_at_once() {
    let f = first_run_failed();
    f.to_merging(2);
    f.finish_merge(2);
    let runs = f.runs();
    let outcome = retry_spec_after(&f, "alpha#1", "alpha#2").unwrap();
    assert!(outcome.after_done);
    assert_eq!(outcome.after.as_deref(), Some("alpha#2"));
    let message = outcome.message(true);
    assert!(
        message.contains("at the queue runner's next poll"),
        "{message}"
    );
    assert!(message.contains("new base first"), "{message}");
    assert_eq!(shown(&f, 1).state, QueueState::Pending);
    assert!(f.fake().base_merges.is_empty());

    f.settle();
    let one = f.item(1);
    assert_eq!(f.fake().base_merges, std::slice::from_ref(&one.id));
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.after, None);
    assert_eq!(f.runs(), runs + 1);
}

#[test]
fn retry_after_refuses_what_it_cannot_wait_for() {
    let f = Fixture::new(2);
    fail(&f, 1);
    let refused = |spec: &str, after: &str| match retry_spec_after(&f, spec, after) {
        Err(ConductorError::QueueRetryRefused(r)) => r.message,
        other => panic!("expected a refusal for {after}, got {other:?}"),
    };
    assert!(refused("alpha#1", "alpha#9").contains("queue it first"));
    assert!(refused("alpha#1", "alpha#1").contains("itself"));

    // An item that needs a person: retry or mark it first.
    fail(&f, 2);
    let message = refused("alpha#1", "alpha#2");
    assert!(
        message.contains("conductor queue fixing alpha#2"),
        "{message}"
    );
    // ... but one being fixed is fine.
    mark_fixing(
        &f.conn,
        "alpha#2",
        "fixing CI",
        None,
        f.now.get(),
        crate::queue::Actor::Person,
    )
    .unwrap();
    retry_spec_after(&f, "alpha#1", "alpha#2").unwrap();
    assert_eq!(shown(&f, 1).state, QueueState::Pending);

    // A cycle through another wait: alpha#2 can't wait for alpha#1, which waits for it.
    let message = refused("alpha#2", "alpha#1");
    assert!(
        message.contains("alpha#1 can't merge before alpha#2 (alpha#2 -> alpha#1)"),
        "{message}"
    );
    // Nothing changed.
    assert_eq!(
        park_kind_at(&shown(&f, 2), f.now.get()),
        Some(ParkKind::BeingFixed)
    );
}

#[test]
fn retry_after_refuses_a_cycle_through_blocks_and_close_as_fixed() {
    // alpha#3 can't merge before alpha#1.
    let f = Fixture::new(3);
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "alpha#3");
    fail(&f, 1);
    parking::reconcile_parked(&f.conn).unwrap();
    let message = retry_spec_after(&f, "alpha#1", "alpha#3")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("(alpha#1 -> alpha#2 -> alpha#3)"),
        "{message}"
    );
    assert_eq!(shown(&f, 1).state, QueueState::Parked);

    // Closing as fixed finishes the item now, so it can't wait.
    let (f, _) = already_fixed_with_a_dependent();
    let close = RetryRequest::CloseAsFixed;
    let message = retry_item_after(
        &f.conn,
        "alpha#1",
        &close,
        &NoClose,
        Some("alpha#2"),
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(message.contains("--after"), "{message}");
}

#[test]
fn a_waiting_retry_stays_pending_and_lets_its_dependents_wait_on_its_merge() {
    let f = Fixture::new(3);
    f.block("alpha#1", "alpha#3");
    fail(&f, 1);
    parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(shown(&f, 3).parked_from, Some(ParkedFrom::Dependency));

    let outcome = retry_spec_after(&f, "alpha#1", "alpha#2").unwrap();
    assert_eq!(outcome.unparked, ["alpha#3"]);
    let three = shown(&f, 3);
    assert_eq!(three.state, QueueState::Pending);
    assert_eq!(three.parked_reason, None);

    for entries in both_statuses(&f) {
        let one = &entries[0];
        assert_eq!(one.item.state, QueueState::Pending);
        assert!(!one.needs_person());
        assert_eq!(one.waiting_after.as_ref().unwrap().label(), "alpha#2");
        // alpha#3 waits for alpha#1 to merge, and nothing says it failed.
        let three = &entries[2];
        assert_eq!(three.item.state, QueueState::Pending);
        assert_eq!(three.waiting_on[0].reason, "not_merged");
        assert!(!three.needs_person());
    }
    // A retry of the waiting item is refused and names what it waits for.
    let err = retry_spec(&f, "alpha#1", None).unwrap_err().to_string();
    assert!(err.contains("already waits for alpha#2"), "{err}");
}

#[test]
fn a_mark_is_cleared_by_hand_and_refused_for_items_that_are_not_failed() {
    let f = Fixture::new(4);
    let now = f.now.get();
    let mark = |spec: &str, note: &str, hours| {
        mark_fixing(&f.conn, spec, note, hours, now, crate::queue::Actor::Person)
    };
    let refused = |r: Result<QueueItem>| r.unwrap_err().to_string();
    fail(&f, 1);
    mark("alpha#1", "fixing", None).unwrap();
    let cleared = clear_fixing(&f.conn, "alpha#1", crate::queue::Actor::Person).unwrap();
    assert_eq!(cleared.being_fixed, None);
    assert_eq!(park_kind(&cleared), Some(ParkKind::Failed));
    assert!(refused(clear_fixing(
        &f.conn,
        "alpha#1",
        crate::queue::Actor::Person
    ))
    .contains("isn't marked"));

    assert!(refused(mark("alpha#1", "   ", None)).contains("empty"));
    assert!(refused(mark("alpha#1", &"x".repeat(201), None)).contains("200"));
    assert!(refused(mark("alpha#1", "x", Some(0))).contains("1 to 24"));
    assert!(refused(mark("alpha#1", "x", Some(25))).contains("1 to 24"));
    let marked = mark("alpha#1", "x", Some(24)).unwrap().being_fixed.unwrap();
    assert!(marked.counts_at(now + Duration::hours(23)));

    // A sign-off, one waiting behind another and a pending one.
    needs_sign_off(&f, 2);
    assert!(refused(mark("alpha#2", "x", None)).contains("conductor queue approve alpha#2"));
    park_item(
        &f.conn,
        &f.item(3).id,
        "waiting on alpha#1",
        ParkedFrom::Dependency,
        Some(&f.item(1).id),
        None,
        None,
    )
    .unwrap();
    assert!(refused(mark("alpha#3", "x", None)).contains("only waits on another item"));
    assert!(refused(mark("alpha#4", "x", None)).contains("not failed"));
}

// ---------------------------------------------------------------------------------------
// Tickets held as not ready
// ---------------------------------------------------------------------------------------

#[test]
fn a_ticket_held_as_not_ready_shows_the_blockers_it_will_wait_for() {
    let f = Fixture::checked(&["1", "2"]);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.passes_check();
    f.fails_check("- Which endpoint should the export call?");
    let held = shown(&f, 2);
    assert_eq!(held.state, QueueState::Parked);
    assert_eq!(held.shown_state(), "not-ready");

    for entries in both_statuses(&f) {
        let entry = entries.iter().find(|e| e.item.id == held.id).unwrap();
        assert_eq!(entry.item.state, QueueState::Parked);
        assert_eq!(entry.waiting_on.len(), 1);
        assert_eq!(entry.waiting_on[0].source_id, "1");
        let json = status_json(&entries, &RunnerStatus::default());
        let items = json["items"].as_array().unwrap();
        let item = items.iter().find(|i| i["id"] == held.id.as_str()).unwrap();
        assert_eq!(item["waiting_on"][0]["ticket"], "1");
    }
    assert_eq!(shown(&f, 2).state, QueueState::Parked);
}

/// `queue recheck` checks a passed ticket again (#4303); `queue retry` still only a held one.
#[test]
fn a_retry_checks_a_held_ticket_again_and_refuses_one_that_passed() {
    for request in [RetryRequest::Default, RetryRequest::CheckAgain] {
        let f = Fixture::checked(&["1"]);
        f.settle();
        f.fails_check("Which API?");
        let outcome = retry_item(
            &f.conn,
            "alpha#1",
            &request,
            &NoClose,
            crate::queue::Actor::Person,
        )
        .unwrap();
        assert_eq!(outcome.action, RetryAction::CheckAgain, "{request:?}");
        assert_eq!(f.state(1), QueueState::Pending);
        assert_eq!(f.check_state(1), Some(CheckState::Due));
        f.settle();
        assert_eq!(f.check_launches().len(), 2, "although nothing changed");

        // Passed, but its run is held by usage.
        let reset = f.now.get() + Duration::days(9);
        f.fake().refuse.insert(DEFAULT_WORKFLOW.into(), Some(reset));
        f.passes_check();
        assert_eq!(f.check_state(1), Some(CheckState::Passed));
        assert_refused(&f, &f.item(1).id, &request, "queue_item_not_failed");
    }
}

#[test]
fn approve_starts_a_held_ticket_anyway() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");

    let approval = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &StoredLookup,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert!(approval.check_overridden && approval.passed_over.is_empty());
    let approved = approval.item;
    assert_eq!(approved.state, QueueState::Pending);
    assert_eq!(approved.check_state(), Some(CheckState::Overridden));
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.check_launches().len(), 1, "not checked again");
}

#[test]
fn approve_starts_a_held_ticket_without_its_unresolved_blockers() {
    let f = Fixture::checked(&["1"]);
    f.sync_unresolved_blockers("1", &[1, 2]);
    f.settle();
    f.fails_check("Which API?");

    // One answer for the check and the blockers.
    let approval = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &StoredLookup,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert!(approval.check_overridden);
    assert_eq!(
        approval.passed_over,
        [
            "other/repo#1 is open; that repo isn't registered",
            "other/repo#2 is open; that repo isn't registered",
        ]
    );
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
}

// ---------------------------------------------------------------------------------------
// What a person is told to run
// ---------------------------------------------------------------------------------------

#[test]
fn each_request_recommends_the_command_that_answers_it() {
    let recommended = |f: &Fixture, kind: &PersonRequestKind| {
        recommended_command(&f.conn, &f.item(1).id, kind).unwrap()
    };

    let f = Fixture::new(1);
    needs_sign_off(&f, 1);
    let kind = PersonRequestKind::MergeSignOff { criteria_count: 0 };
    let approve = recommended(&f, &kind);
    assert_eq!(approve.as_deref(), Some("conductor queue approve alpha#1"));

    let (f, _) = already_fixed_with_a_dependent();
    assert_eq!(
        recommended(&f, &PersonRequestKind::AlreadyFixed).as_deref(),
        Some("conductor queue retry alpha#1 --close-as-fixed")
    );

    let f = parked_chain();
    assert_eq!(
        recommended(&f, &PersonRequestKind::Failed).as_deref(),
        Some("conductor queue retry alpha#1 --from-step verify")
    );

    // A kind the queue has no command for, and an item that is gone.
    assert_eq!(recommended(&f, &PersonRequestKind::Gate), None);
    let gone = recommended_command(&f.conn, "nope", &PersonRequestKind::Failed).unwrap();
    assert_eq!(gone, None);
}

// ---------------------------------------------------------------------------------------
// Holds and removals
// ---------------------------------------------------------------------------------------

#[test]
fn hold_refuses_what_it_cannot_hold_and_changes_nothing() {
    let f = Fixture::new(6);
    fail(&f, 1);
    put(&f, 2, QueueState::Merging);
    put(&f, 3, QueueState::Merged);
    let cases = [
        (1, 2, "only an item that hasn't failed"),
        (1, 2, "retry alpha#1 --after"),
        (2, 4, "its merge already started"),
        (3, 4, "no merge left"),
        (4, 4, "itself"),
        (4, 9, "queue it first"),
        // One that needs a person now.
        (4, 1, "conductor queue fixing alpha#1"),
    ];
    let hold = |n: usize, after: usize| {
        hold_item(&f.conn, &format!("alpha#{n}"), &format!("alpha#{after}"))
    };
    for (n, after, want) in cases {
        let message = hold(n, after).unwrap_err().to_string();
        assert!(message.contains(want), "{message}");
        assert_eq!(shown(&f, n).hold, None);
    }

    // A cycle through another hold.
    hold(5, 6).unwrap();
    let message = hold(6, 5).unwrap_err().to_string();
    assert!(
        message.contains("alpha#5 can't merge before alpha#6 (alpha#6 -> alpha#5)"),
        "{message}"
    );
    assert_eq!(shown(&f, 6).hold, None);

    // A second hold replaces the first.
    let outcome = hold(5, 4).unwrap();
    assert_eq!(outcome.replaced.as_deref(), Some("alpha#6"));
    assert_eq!(shown(&f, 5).hold.unwrap().item_id, f.item(4).id);
}

#[test]
fn remove_takes_out_a_held_approved_item_but_not_an_unheld_or_merging_one() {
    let f = Fixture::new(4);
    put(&f, 1, QueueState::Approved);
    put(&f, 3, QueueState::Approved);
    put(&f, 4, QueueState::Merging);
    hold_item(&f.conn, "alpha#1", "alpha#2").unwrap();

    let preview = clear(&f.conn, &f.config, None, true).unwrap();
    let removable: Vec<String> = preview.removed.iter().map(QueueItem::label).collect();
    assert_eq!(removable, ["alpha#1", "alpha#2"]);

    for n in [3, 4] {
        let err = remove_item(&f.conn, &f.item(n).id).unwrap_err().to_string();
        assert!(err.contains("cancel its run"), "alpha#{n}: {err}");
    }
    let one = f.item(1).id;
    remove_item(&f.conn, &one).unwrap();
    assert!(find_item(&f.conn, &one).unwrap().is_none());
}

#[test]
fn a_held_item_shows_its_hold_and_needs_no_person() {
    let f = Fixture::new(2);
    put(&f, 1, QueueState::Approved);
    hold_item(&f.conn, "alpha#1", "alpha#2").unwrap();
    assert!(!needs_person(&shown(&f, 1), None));
    for entries in both_statuses(&f) {
        let entry = &entries[0];
        assert!(!entry.needs_person());
        assert!(entry.person_request.is_none());
        let after = entry.waiting_after.as_ref().unwrap();
        assert!(after.hold);
        assert_eq!(after.label(), "alpha#2");
        assert_eq!(after.action, RetryAction::MergeAgain);
        assert_eq!(after.then(), "merge");
        // alpha#2 isn't held back by the approved alpha#1: its merge waits for alpha#2's.
        assert!(entries[1].waiting_for_merge.is_none());
        let merge = ResourceWait::Merge {
            ticket: "alpha#2".into(),
            pr: None,
        };
        assert_eq!(entry.wait, Some(Wait::Resource(merge)));
        let status = QueueStatusItem::from(entry);
        assert!(status.waiting_after.unwrap().hold);
        assert!(!status.needs_person);
    }
    // A retry of a held item that didn't fail doesn't call the hold a retry.
    let err = retry_spec(&f, "alpha#1", None).unwrap_err().to_string();
    assert!(err.contains("not failed"), "{err}");
}

// ---------------------------------------------------------------------------------------
// The rules the commands and the runner share
// ---------------------------------------------------------------------------------------

#[test]
fn start_failures_are_classified() {
    use std::io::{Error, ErrorKind};

    let passes = [
        ConductorError::Database(rusqlite::Error::QueryReturnedNoRows),
        ConductorError::Io(Error::new(ErrorKind::TimedOut, "x")),
    ];
    let stays = [
        ConductorError::Io(Error::new(ErrorKind::NotFound, "x")),
        ConductorError::Workflow("missing".into()),
        ConductorError::RepoNotFound { slug: "x".into() },
    ];
    for e in &passes {
        assert!(start_failure_is_transient(e), "{e}");
    }
    for e in &stays {
        assert!(!start_failure_is_transient(e), "{e}");
    }
}

#[test]
fn reconcile_ends_on_a_dependency_cycle_walks_unqueued_tickets_and_spares_started_items() {
    let f = Fixture::new(4);
    // A cycle between 1 and 2, and 1 -> (unqueued 99) -> 3, and 1 -> 4 which already runs.
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "alpha#1");
    f.block("alpha#1", "alpha#4");
    let syncer = TicketSyncer::new(&f.conn);
    syncer
        .upsert_tickets("r1", &[make_ticket("99", "unqueued")])
        .unwrap();
    let unqueued = syncer.get_by_source_id("r1", "99").unwrap().id;
    insert_blocks_edge(&f.conn, &f.item(1).ticket_id, &unqueued);
    insert_blocks_edge(&f.conn, &unqueued, &f.item(3).ticket_id);
    put(&f, 4, QueueState::Running);
    fail(&f, 1);

    parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(shown(&f, 1).parked_from, Some(ParkedFrom::Run));
    assert_eq!(shown(&f, 2).parked_from, Some(ParkedFrom::Dependency));
    let three = shown(&f, 3);
    assert_eq!(three.parked_from, Some(ParkedFrom::Dependency));
    assert_eq!(three.parked_on, Some(f.item(1).id));
    assert_eq!(shown(&f, 4).state, QueueState::Running);
}

#[test]
fn the_queue_empty_summary_counts_closed_and_lists_already_fixed_items() {
    let f = Fixture::new(3);
    put(&f, 3, QueueState::Closed);
    for n in [1, 2] {
        f.settle();
        f.finish_already_fixed(n, true);
    }
    f.settle();
    assert_eq!(f.notices(EMPTY), 1);
    let items = list_items(&f.conn).unwrap();
    let summary = empty_summary(&items, f.now.get()).unwrap();
    assert_eq!((summary.closed, summary.parked), (1, 2));
    assert_eq!(summary.buckets.already_fixed, ["alpha#1", "alpha#2"]);
    assert!(summary.buckets.failed.is_empty());
}

#[test]
fn the_queue_empty_buckets_come_from_each_items_person_request() {
    let f = Fixture::new(5);
    fail(&f, 1);
    needs_sign_off(&f, 2);
    let found = AlreadyFixed {
        run_id: "run3".into(),
        base: "main".into(),
        fixed_by: None,
        comment_url: None,
    };
    let (root, three) = (f.item(1).id, f.item(3).id);
    let from = ParkedFrom::Run;
    park_item(&f.conn, &three, "fixed", from, None, None, Some(&found)).unwrap();
    let (four, from) = (f.item(4).id, ParkedFrom::Dependency);
    park_item(&f.conn, &four, "waits", from, Some(&root), None, None).unwrap();
    fail(&f, 5);
    let now = f.now.get();
    mark_fixing(
        &f.conn,
        "alpha#5",
        "on it",
        None,
        now,
        crate::queue::Actor::Person,
    )
    .unwrap();

    let items = list_items(&f.conn).unwrap();
    assert_eq!(
        ParkedBuckets::of(&items.iter().collect::<Vec<_>>(), now),
        ParkedBuckets {
            failed: vec!["alpha#1".into()],
            needs_sign_off: vec!["alpha#2".into()],
            waiting: vec!["alpha#4".into(), "alpha#5".into()],
            already_fixed: vec!["alpha#3".into()],
        }
    );

    // A ticket held as not ready has a notice of its own.
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    let held = shown(&f, 1);
    assert_eq!(park_kind(&held), Some(ParkKind::NotReady));
    let buckets = ParkedBuckets::of(&[&held], f.now.get());
    assert_eq!(buckets, ParkedBuckets::default());
}

#[test]
fn a_stop_and_a_cleared_hold_wake_the_runner() {
    // Neither goes through a runkon write that wakes it (#4130).
    use crate::test_helpers::wake_count;
    let f = Fixture::new(2);
    put(&f, 1, QueueState::Approved);
    hold_item(&f.conn, "alpha#1", "alpha#2").unwrap();
    let before = wake_count(&f.conn);
    crate::queue::clear_hold(&f.conn, "alpha#1").unwrap();
    assert_eq!(wake_count(&f.conn), before + 1);
    // No hold left: refused, and no one woken.
    assert!(crate::queue::clear_hold(&f.conn, "alpha#1").is_err());
    assert_eq!(wake_count(&f.conn), before + 1);

    request_stop_at(&f.conn, f.now.get()).unwrap();
    assert_eq!(wake_count(&f.conn), before + 2);
}

#[test]
fn when_the_wake_raise_fails_a_stop_succeeds_and_a_cleared_hold_changes_nothing() {
    // The stop is stored before the raise, so the next poll sees it (#4130). runkon releases a
    // hold and raises the wake in one write, so that one fails as a whole.
    let f = Fixture::new(2);
    put(&f, 1, QueueState::Approved);
    hold_item(&f.conn, "alpha#1", "alpha#2").unwrap();
    crate::test_helpers::fail_wake_raises(&f.conn);

    assert!(crate::queue::clear_hold(&f.conn, "alpha#1").is_err());
    assert!(f.item(1).hold.is_some());
    assert_eq!(
        request_stop_at(&f.conn, f.now.get()).unwrap(),
        Some(std::process::id())
    );
    assert!(f.poll().poll.stop);
}
