//! The watch mode's cost cap (#3999): the runner asks the run of an item that costs more than the
//! cap to pause, which lets the running step finish; once the pause took effect it parks the item
//! with the cost and the cap, and a person's retry resumes it where it paused, without a step
//! (#4561), and without stopping it again at the same cap.

use super::*;
use crate::queue::cost::tests::spend;
use crate::queue::ops::{ItemFilter, SettledQueue};
use crate::queue::test_support::{assert_recommends_going_on, NoClose};
use crate::queue::watch::cost_cap::COST_CAP_BY;
use crate::queue::{retry_item, retry_item_after_at, Actor, RetryPlan, RetryRequest};
use crate::workflow::{get_workflow_run, StepLimits, WaitingOn};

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
pub(super) fn pause_takes_effect(f: &Fixture, step: &str) {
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

/// A default `queue retry alpha#1`, a person's, and what it did.
fn retry_outcome(f: &Fixture) -> crate::queue::RetryOutcome {
    let request = RetryRequest::new(None, None).unwrap();
    // At the fixture's clock, which the engine's leases run by.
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

    // A person's retry resumes the run where it paused, with no step (#4561): `review` has no
    // row yet, which a resume from it would refuse.
    retry(&f, &RetryRequest::new(None, None).unwrap());
    assert_eq!(f.item(1).resume_from_step, None);
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), None)]);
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
fn the_reason_of_an_item_over_the_cap_is_worded_as_before() {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    pause_takes_effect(&f, "review");
    f.poll();
    assert_eq!(
        f.reason(1),
        "its runs cost $23.41, over the cap of $20.00 of watch mode `night`; it stopped before \
         step `review`, and a person's `conductor queue retry` resumes it from there without \
         stopping it again at this cap"
    );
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

/// alpha#1, beside alpha#2, stopped by the cap before `review` and parked.
fn capped_beside_another(f: &Fixture) {
    f.settle();
    spend(&f.conn, &f.run_of(1), 23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    assert_eq!(pause_by(f).as_deref(), Some(COST_CAP_BY));
    pause_takes_effect(f, "review");
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.state(2), QueueState::Running);
}

/// A plain retry after the cap continues the run where it paused while another item on its base
/// is on its way to merge (#4792), and a new item on that base waits for the merge.
#[test]
fn a_retry_after_the_cap_starts_while_another_item_on_its_base_is_approved_preparing_prepared_or_merging(
) {
    use super::retries::{only_the_new_start_waits_for, MERGE_STATES};

    for state in MERGE_STATES {
        let f = Fixture::with_slots(3, 2);
        capped_beside_another(&f);
        retry(&f, &RetryRequest::new(None, None).unwrap());
        assert_eq!(f.item(1).resume_from_step, None);
        f.add("alpha", "3", "main", None);
        only_the_new_start_waits_for(&f, 2, 1, 3, state);
    }

    // As the runner goes: alpha#2 merges, and alpha#1 goes on meanwhile.
    let f = Fixture::with_slots(2, 2);
    capped_beside_another(&f);
    let run = f.run_of(1);
    f.to_merging(2);
    retry(&f, &RetryRequest::new(None, None).unwrap());
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), None)]);
    assert_eq!(f.run_of(1), run, "the same run goes on");
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.state(2), QueueState::Merging);
}

/// The cap's pause in the child run `child`, before `step`, as runkon's ancestor recompute shows
/// it on the root too (#4501).
fn cap_pause_in(f: &Fixture, child: &str, step: &str) -> String {
    crate::test_helpers::paused_by(child, COST_CAP_BY, step, &f.now.get().to_rfc3339())
}

/// Add a child run of alpha#1's run, `iterate-pr`, with `status`, called by the root's step
/// `workflow:iterate-pr`. Returns its id.
fn add_child(f: &Fixture, status: &str) -> String {
    let child = crate::new_id();
    let root = f.run_of(1);
    f.conn
        .execute(
            "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, \
             trigger, started_at, parent_workflow_run_id) \
             SELECT ?1, 'iterate-pr', parent_run_id, ?2, 0, 'manual', ?3, id \
             FROM workflow_runs WHERE id = ?4",
            rusqlite::params![child, status, f.now.get().to_rfc3339(), root],
        )
        .unwrap();
    child
}

/// The cap's pause takes effect inside the child run `iterate-pr` of alpha#1's run: the child
/// waits, paused before `fix`, and the root shows that wait, as runkon's recompute does. The root's
/// step `workflow:iterate-pr` waits on the child. Returns the child.
fn pause_takes_effect_in_child(f: &Fixture) -> String {
    let root = f.run_of(1);
    let child = add_child(f, "waiting");
    let paused = cap_pause_in(f, &child, "fix");
    insert_test_wf_step(
        &f.conn,
        &crate::new_id(),
        &root,
        "workflow:iterate-pr",
        "workflow",
        "waiting",
        3,
        &f.now.get().to_rfc3339(),
        Some(&child),
        None,
    );
    for run in [&child, &root] {
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
                [run.as_str(), paused.as_str()],
            )
            .unwrap();
    }
    child
}

/// The root of alpha#1 shows the old pause of `old_child` again, as it did after the retry in
/// #4501, while the run goes on.
fn root_shows_old_pause(f: &Fixture, old_child: &str) {
    let blocked_on: String = f
        .conn
        .query_row(
            "SELECT blocked_on FROM workflow_runs WHERE id = ?1",
            [old_child],
            |r| r.get(0),
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
            [f.run_of(1), blocked_on],
        )
        .unwrap();
}

/// A new child run of alpha#1's run runs under a live engine, which holds the root as well: their
/// leases run for an hour.
fn child_runs_live(f: &Fixture) -> String {
    let child = add_child(f, "running");
    hold(f, &child);
    hold(f, &f.run_of(1));
    child
}

/// The engine of alpha#1's run tree is gone: no run of it has an owner or a lease any more.
fn engine_lets_go(f: &Fixture) {
    f.conn
        .execute(
            "UPDATE workflow_runs SET owner_token = NULL, lease_until = NULL \
             WHERE id = ?1 OR parent_workflow_run_id = ?1",
            [f.run_of(1)],
        )
        .unwrap();
}

/// A live engine holds `run`: it has an owner whose lease runs for an hour.
fn hold(f: &Fixture, run: &str) {
    let until = (f.now.get() + Duration::hours(1)).to_rfc3339();
    f.conn
        .execute(
            "UPDATE workflow_runs SET owner_token = 'live', lease_until = ?2 WHERE id = ?1",
            [run, until.as_str()],
        )
        .unwrap();
}

/// alpha#1 over the cap of `night`, parked once the cap's pause took effect inside its child run.
/// Returns the paused child.
fn parked_in_child() -> (Fixture, String) {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));
    let child = pause_takes_effect_in_child(&f);
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.raw(1).payload.cost_capped_cents, Some(2000));
    (f, child)
}

/// Poll `times` times, and check each time that alpha#1 runs on, with no pause asked for, at the
/// cap it was parked at.
fn stays_running(f: &Fixture, times: usize) {
    let parks = f.park_notices(1);
    for _ in 0..times {
        f.poll();
        assert_eq!(f.state(1), QueueState::Running, "{}", f.reason(1));
        assert_eq!(pause_by(f), None);
        assert_eq!(f.raw(1).payload.cost_capped_cents, Some(2000));
    }
    assert_eq!(f.park_notices(1), parks, "not parked again");
}

#[test]
fn a_retried_item_stays_running_while_its_root_shows_the_old_pause_of_a_child() {
    let (f, old_child) = parked_in_child();
    let run = f.run_of(1);

    retry(&f, &RetryRequest::new(None, None).unwrap());
    f.settle();
    assert_eq!(f.fake().resumes.len(), 1);
    assert_eq!(f.run_of(1), run, "the same run goes on");
    assert_eq!(f.state(1), QueueState::Running);

    // The run goes on in a new child, while the root still shows the old child's pause.
    child_runs_live(&f);
    root_shows_old_pause(&f, &old_child);
    stays_running(&f, 5);
}

#[test]
fn a_retried_item_isnt_parked_again_for_the_pause_it_was_retried_from() {
    let (f, old_child) = parked_in_child();
    retry(&f, &RetryRequest::new(None, None).unwrap());
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);

    // No engine holds the tree, and the root shows the old pause: it is at the cap the item was
    // parked at already, which doesn't stop it again.
    root_shows_old_pause(&f, &old_child);
    stays_running(&f, 5);
}

#[test]
fn a_higher_cap_still_stops_a_retried_item_again() {
    let (f, old_child) = parked_in_child();
    retry(&f, &RetryRequest::new(None, None).unwrap());
    f.settle();
    let live = child_runs_live(&f);
    root_shows_old_pause(&f, &old_child);
    stays_running(&f, 2);

    // Parked at a lower cap before, so `night`'s $20 is a higher one: the run is asked to pause,
    // and the old pause it shows doesn't park it while it runs.
    f.edit(1, |p| p.cost_capped_cents = Some(1000));
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));
    f.poll();
    assert_eq!(f.state(1), QueueState::Running, "the running step finishes");

    // Once the pause takes effect in the new child, the engine lets go and the item is parked at
    // the new cap.
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?2 WHERE id = ?1",
            [live.clone(), cap_pause_in(&f, &live, "review")],
        )
        .unwrap();
    root_shows_old_pause(&f, &live);
    engine_lets_go(&f);
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.raw(1).payload.cost_capped_cents, Some(2000));
    assert!(f.reason(1).contains("$20.00"), "{}", f.reason(1));
}

#[test]
fn a_retry_of_a_parked_item_whose_run_is_alive_starts_no_second_run() {
    let (f, _) = parked_in_child();
    let run = f.run_of(1);
    // Its run goes on in a child that a live engine holds.
    let live = child_runs_live(&f);

    let outcome = retry_outcome(&f);
    assert!(outcome.run_was_live);
    let message = outcome.message(true);
    assert!(message.contains("was still going"), "{message}");
    assert!(message.contains("nothing new is started"), "{message}");

    f.settle();
    assert!(f.fake().resumes.is_empty(), "no second process");
    assert_eq!(f.run_of(1), run, "the same run");
    assert_eq!(f.state(1), QueueState::Running);

    // The live child ends and the root runs on, until a higher cap stops it again.
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = CASE WHEN id = ?1 THEN 'completed' \
             ELSE 'running' END, blocked_on = NULL WHERE id IN (?1, ?2)",
            [&live, &run],
        )
        .unwrap();
    f.edit(1, |p| p.cost_capped_cents = Some(1000));
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));

    // Once that pause takes effect and the engine is gone, a retry resumes the run as before.
    pause_takes_effect_in_child(&f);
    engine_lets_go(&f);
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    let outcome = retry_outcome(&f);
    assert!(!outcome.run_was_live);
    f.settle();
    assert_eq!(f.fake().resumes.len(), 1, "resumed this time");
}

/// alpha#1 over the cap of `night`, parked once the cap's pause took effect in its root run,
/// before `review`, after `implement` finished.
fn parked_in_root() -> Fixture {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    assert_eq!(pause_by(&f).as_deref(), Some(COST_CAP_BY));
    insert_test_wf_step(
        &f.conn,
        &crate::new_id(),
        &f.run_of(1),
        "implement",
        "actor",
        "completed",
        1,
        &f.now.get().to_rfc3339(),
        None,
        None,
    );
    pause_takes_effect(&f, "review");
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    f
}

/// What `queue status` shows a retry of alpha#1 can do.
fn status_retry(f: &Fixture) -> RetryPlan {
    let read = crate::queue::read_queue(
        &f.conn,
        &f.config,
        ItemFilter::All,
        &mut StepLimits::default(),
    )
    .unwrap();
    read.entries
        .into_iter()
        .find(|e| e.item.label() == "alpha#1")
        .and_then(|e| e.retry)
        .expect("alpha#1 has a retry plan")
}

/// Retry alpha#1 with `option` as `POST /api/queue/{item_id}/retry` does, and finish the retry
/// as the route does.
fn api_retry(f: &Fixture, option: runkon_queue::RetryOption) {
    let queue = SettledQueue::open(&f.db(), f.config.clone(), ItemFilter::Open)
        .unwrap()
        .at(f.now.get());
    let id = f.item(1).id;
    queue
        .ops()
        .unwrap()
        .retry(&id, Some(option), f.now.get())
        .unwrap();
    queue.finish_retry();
}

/// The recommended retry of a paused alpha#1, as `queue status` prints it and the API offers it:
/// a resume of the root with no step, which `description` says. Returns the API's option.
fn recommends_going_on(f: &Fixture, description: &str) -> runkon_queue::RetryOption {
    let plan = status_retry(f);
    assert_recommends_going_on(&plan, "alpha#1", &f.run_of(1), description)
}

/// The retry went on where alpha#1's run paused: the same run resumed with no step.
fn went_on(f: &Fixture, run: &str) {
    assert_eq!(f.item(1).resume_from_step, None);
    f.settle();
    assert_eq!(f.fake().resumes, [(run.to_string(), None)]);
    assert_eq!(f.run_of(1), run, "the same run goes on");
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn the_command_queue_status_prints_for_a_pause_in_the_root_has_no_step_and_is_accepted() {
    let f = parked_in_root();
    let run = f.run_of(1);
    recommends_going_on(&f, "Goes on where it paused, after step implement.");
    assert!(
        f.reason(1).contains("`conductor queue retry`"),
        "{}",
        f.reason(1)
    );

    // `conductor queue retry alpha#1`.
    retry(&f, &RetryRequest::Default);
    went_on(&f, &run);
}

#[test]
fn the_option_the_api_gives_for_a_pause_in_the_root_is_accepted() {
    let f = parked_in_root();
    let run = f.run_of(1);
    let option = recommends_going_on(&f, "Goes on where it paused, after step implement.");
    api_retry(&f, option);
    went_on(&f, &run);
}

#[test]
fn the_command_queue_status_prints_for_a_pause_in_a_child_has_no_step_and_is_accepted() {
    let (f, _) = parked_in_child();
    let run = f.run_of(1);
    // Not the root's `workflow:iterate-pr`, which would end the paused child for a fresh one.
    recommends_going_on(&f, "Goes on where it paused.");
    retry(&f, &RetryRequest::Default);
    went_on(&f, &run);
}

#[test]
fn the_option_the_api_gives_for_a_pause_in_a_child_is_accepted() {
    let (f, _) = parked_in_child();
    let run = f.run_of(1);
    let option = recommends_going_on(&f, "Goes on where it paused.");
    api_retry(&f, option);
    went_on(&f, &run);
}

#[test]
fn a_pause_in_a_child_names_the_last_step_the_child_finished() {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    let child = pause_takes_effect_in_child(&f);
    insert_test_wf_step(
        &f.conn,
        &crate::new_id(),
        &child,
        "address-reviews",
        "actor",
        "completed",
        1,
        &f.now.get().to_rfc3339(),
        None,
        None,
    );
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    recommends_going_on(&f, "Goes on where it paused, after step address-reviews.");
}

#[test]
fn a_pause_before_the_first_step_goes_on_with_no_step_named() {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    // No step of the run has finished.
    pause_takes_effect(&f, "plan");
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    let run = f.run_of(1);
    recommends_going_on(&f, "Goes on where it paused.");
    retry(&f, &RetryRequest::Default);
    went_on(&f, &run);
}

#[test]
fn a_paused_run_goes_on_where_it_paused_even_with_a_failed_step_of_an_earlier_attempt() {
    let f = running_at_cost(23.41);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    insert_test_wf_step(
        &f.conn,
        &crate::new_id(),
        &f.run_of(1),
        "implement",
        "actor",
        "failed",
        1,
        &f.now.get().to_rfc3339(),
        None,
        Some("boom"),
    );
    pause_takes_effect(&f, "review");
    f.poll();
    assert_eq!(f.state(1), QueueState::Parked);
    recommends_going_on(&f, "Goes on where it paused.");
}

#[test]
fn a_from_step_that_isnt_in_the_paused_run_is_refused() {
    let f = parked_in_root();
    let before = f.item(1);
    let refused = retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Resume(Some("nope".into())),
        &NoClose,
        Actor::Person,
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("step 'nope' not found"),
        "{refused}"
    );
    assert_eq!(f.item(1), before, "nothing changed");

    // An explicit step that is in the run is taken, and runs again.
    retry(&f, &RetryRequest::Resume(Some("implement".into())));
    assert_eq!(f.item(1).resume_from_step.as_deref(), Some("implement"));
}
