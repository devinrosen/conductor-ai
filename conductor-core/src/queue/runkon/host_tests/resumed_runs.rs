//! An item whose ticket run a person's retry resumed keeps that run through `prepare` and the
//! merge (#4664): its `workflow_run_id`, its run ids, its cost, the recap's ticket-run cost and
//! the cost the cap counts. A start over has only its new run.

use super::cost_cap::pause_takes_effect;
use super::*;
use crate::queue::cost::tests::spend;
use crate::queue::cost::{item_cost, over_cost_state};
use crate::queue::test_support::NoClose;
use crate::queue::watch::cost_cap::COST_CAP_BY;
use crate::queue::{queue_recap, retry_item, Actor, RetryRequest};
use crate::workflow::get_workflow_run;

/// What the prepare run and the merge run cost.
const PREPARE_COST: f64 = 0.5;
const MERGE_COST: f64 = 0.25;

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

/// `queue retry alpha#1` with `request`, a person's.
fn retry(f: &Fixture, request: RetryRequest) {
    retry_item(&f.conn, "alpha#1", &request, &NoClose, Actor::Person).unwrap();
}

/// alpha#1 names `run` as its ticket run, in its view and in the copy its payload keeps.
fn holds_run(f: &Fixture, run: &str, when: &str) {
    let item = f.item(1);
    assert_eq!(
        item.workflow_run_id.as_deref(),
        Some(run),
        "{when}: {item:?}"
    );
    assert_eq!(
        f.raw(1).payload.runs.run.as_deref(),
        Some(run),
        "{when}: the stored copy"
    );
}

/// alpha#1, its run `run` going on again and costing `ticket_cost`, through `prepare` and the
/// merge: it names `run` in every state, and once merged its run ids, its cost and the recap's
/// ticket-run cost include it.
fn through_prepare_and_merge(f: &Fixture, run: &str, ticket_cost: f64) {
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    holds_run(f, run, "running again");

    let prepare = f.to_preparing(1);
    holds_run(f, run, "preparing");
    spend(&f.conn, &prepare, PREPARE_COST);
    let cost = item_cost(&f.conn, &f.item(1)).unwrap().unwrap();
    assert!(
        close(cost, ticket_cost + PREPARE_COST),
        "the cost in prepare counts the ticket run: {cost}"
    );

    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging, "{:?}", f.item(1));
    holds_run(f, run, "merging");
    let merge = f.merge_run_of(1);
    spend(&f.conn, &merge, MERGE_COST);

    f.finish_merge(1);
    holds_run(f, run, "merged");
    let item = f.item(1);
    assert_eq!(item.run_ids(), [run.to_string(), prepare, merge]);
    let total = ticket_cost + PREPARE_COST + MERGE_COST;
    let cost = item_cost(&f.conn, &item).unwrap().unwrap();
    assert!(close(cost, total), "the item's cost: {cost}");

    let now = f.now.get();
    let recap = queue_recap(
        &f.conn,
        &f.config,
        now - Duration::days(1),
        None,
        now + Duration::days(1),
    )
    .unwrap();
    let merged = recap
        .merged
        .iter()
        .find(|m| m.item_id == item.id)
        .unwrap_or_else(|| panic!("alpha#1 isn't in the recap: {:?}", recap.merged));
    assert!(
        merged
            .ticket_run_cost_usd
            .is_some_and(|c| close(c, ticket_cost)),
        "{merged:?}"
    );
    assert!(close(merged.cost_usd, total), "{merged:?}");
}

/// alpha#1 of a split queue, running, its run costing `cost`.
fn running_at_cost(cost: f64) -> (Fixture, String) {
    let f = Fixture::split(1, 1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    let run = f.run_of(1);
    spend(&f.conn, &run, cost);
    (f, run)
}

/// alpha#1 over the `night` cap of $20 at `cost`, parked once the cap's pause took effect.
fn parked_at_the_cap(cost: f64) -> (Fixture, String) {
    let (f, run) = running_at_cost(cost);
    crate::test_helpers::set_watch_mode(&f.conn, "night");
    f.poll();
    let pause = get_workflow_run(&f.conn, &run)
        .unwrap()
        .unwrap()
        .pause
        .clone();
    assert_eq!(pause.map(|p| p.by).as_deref(), Some(COST_CAP_BY));
    pause_takes_effect(&f, "review");
    f.poll();
    assert!(f.reason(1).contains("$20.00"), "{}", f.reason(1));
    holds_run(&f, &run, "parked at the cap");
    (f, run)
}

#[test]
fn a_run_resumed_from_a_step_stays_the_items_through_prepare_and_merge() {
    let (f, run) = running_at_cost(4.0);
    f.run_fails(1, "boom");
    holds_run(&f, &run, "failed");

    retry(&f, RetryRequest::Resume(Some("verify".into())));
    assert_eq!(f.state(1), QueueState::Ready);
    holds_run(&f, &run, "retried");

    through_prepare_and_merge(&f, &run, 4.0);
    assert_eq!(f.fake().resumes, [(run.clone(), Some("verify".into()))]);
}

#[test]
fn a_run_resumed_after_the_cost_cap_stays_the_items_through_prepare_and_merge() {
    let (f, run) = parked_at_the_cap(23.41);

    retry(&f, RetryRequest::Default);
    holds_run(&f, &run, "retried");

    through_prepare_and_merge(&f, &run, 23.41);
    assert_eq!(f.fake().resumes, [(run.clone(), None)]);
}

/// The cost `queue wait --cost-cap` compares with its cap, in `prepare`, still has the run that
/// passed the cap.
#[test]
fn an_item_over_the_cap_and_resumed_counts_its_run_in_prepare() {
    let (f, run) = parked_at_the_cap(23.41);
    retry(&f, RetryRequest::Default);
    f.settle();
    assert_eq!(f.run_of(1), run);

    f.to_preparing(1);
    let item = f.item(1);
    assert!(over_cost_state(item.state), "{:?}", item.state);
    let cost = item_cost(&f.conn, &item).unwrap().unwrap();
    assert!(cost >= 23.41 - 1e-6, "{cost}");
    assert!(cost > 20.0, "over the cap of $20: {cost}");
}

#[test]
fn an_item_started_over_has_only_its_new_run() {
    let (f, old) = running_at_cost(4.0);
    f.run_fails(1, "boom");

    retry(&f, RetryRequest::StartOver);
    assert_eq!(f.item(1).workflow_run_id, None);
    assert_eq!(f.raw(1).payload.runs.run, None, "the old run is forgotten");
    f.settle();
    let new = f.run_of(1);
    assert_ne!(new, old, "a new run");
    assert!(f.fake().resumes.is_empty());

    let prepare = f.to_preparing(1);
    holds_run(&f, &new, "preparing");
    f.finish_prepare(1);
    holds_run(&f, &new, "merging");
    let merge = f.merge_run_of(1);
    f.finish_merge(1);
    holds_run(&f, &new, "merged");
    assert_eq!(f.item(1).run_ids(), [new, prepare, merge]);
}
