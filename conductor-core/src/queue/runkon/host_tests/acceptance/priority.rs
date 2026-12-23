//! Who gets the next free place (#4227): a pool's waiters rank by how close their ticket is to
//! merging, then by the queue's order. Runs started outside the queue and runs answered at a gate
//! go first, and a holder keeps its place.

use super::*;
use crate::pipeline::hook_context::PUSH_AND_PR_STEP;
use crate::queue::assignments::Runs;
use crate::queue::outside::OUTSIDE_PRIORITY;
use crate::queue::priority::{combine, RankKey};
use crate::queue::runkon::pool_store::SET_PRIORITIES;
use crate::test_helpers::insert_test_wf_step;
use crate::workflow::set_run_place;

impl World {
    /// The ticket run `run_id` pushed its branch and opened its PR: its `push-and-pr` completed.
    fn open_pr(&self, run_id: &str) {
        insert_test_wf_step(
            &self.conn,
            &format!("{run_id}-push"),
            run_id,
            PUSH_AND_PR_STEP,
            "actor",
            "completed",
            90,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
    }

    /// The ids of who waits for `pool`, the next one first.
    fn line_for(&self, pool: &PoolKey) -> Vec<String> {
        let waiters = self
            .engines
            .pool(pool)
            .map_or_else(Vec::new, |pool| pool.waiters);
        waiters.iter().map(|w| w.holder.id().to_string()).collect()
    }

    /// The priority of `id`'s wait for `pool`.
    fn waiter_priority(&self, pool: &PoolKey, id: &str) -> i64 {
        let status = self.engines.pool(pool).unwrap();
        let waiter = status.waiters.iter().find(|w| w.holder.id() == id);
        waiter
            .unwrap_or_else(|| panic!("{id} waits for no {pool}"))
            .priority
    }

    fn position_of(&self, id: &str) -> i64 {
        self.item(id).position
    }

    /// A `review-pr` run that a person started in ticket `n`'s worktree, which waits for a place
    /// in `pool` at its next step.
    fn outside_waiter(&self, n: &str, pool: &PoolKey) -> String {
        let run = new_run(&self.conn, n, "review-pr", None);
        set_run_place(&self.conn, &run, Runs::Outside, Some(pool)).unwrap();
        let places = Places {
            agent_pool: Some(pool.clone()),
            priority: OUTSIDE_PRIORITY,
            ..Places::default()
        };
        self.engines.take(&run, None, places);
        assert!(!self.engines.enter(&run, "review"), "{pool} had room");
        run
    }
}

/// The priorities the runner set on `run`'s waits since [`forget_set_priorities`].
fn set_priorities_of(run: &str) -> Vec<i64> {
    SET_PRIORITIES.with(|asked| {
        let asked = asked.borrow();
        let of_run = asked.iter().filter(|(_, holder, _)| holder.id() == run);
        of_run.map(|(_, _, priority)| *priority).collect()
    })
}

fn forget_set_priorities() {
    SET_PRIORITIES.with(|asked| asked.borrow_mut().clear());
}

/// `[queue.priority] max_wait = <max_wait>`, with places for `slots` ticket runs.
fn waiting_at_most(max_wait: &str, slots: u32) -> World {
    let mut config = Config::default();
    config.queue.max_concurrent = slots;
    config.queue.priority.max_wait = Some(max_wait.into());
    World::with(config, |_, _| {})
}

/// Two ticket runs verify, with both `compute` places. Returns the two items and their runs.
fn both_computing(w: &World) -> ([String; 2], [String; 2]) {
    let ids = ["1", "2"].map(|n| w.add(n));
    w.settle();
    let runs = ids.each_ref().map(|id| w.run_of(id));
    for run in &runs {
        assert!(w.engines.enter_pool(run, "verify", Some(&compute())));
    }
    (ids, runs)
}

/// The run of item `id` gets to its verify while `compute` is full.
fn waits_to_verify(w: &World, id: &str) -> String {
    let run = w.run_of(id);
    assert!(!w.engines.enter_pool(&run, "verify", Some(&compute())));
    run
}

/// The case of #4213: both `compute` places are held by ticket runs' verifies, and a ticket
/// queued before the merging one waits for `compute` too. The merge's suites get the next place.
#[test]
fn a_merge_waiting_for_compute_goes_ahead_of_an_earlier_ticket_run() {
    let w = World::new(4);
    let compute = compute();
    let ([_, _], [run_a, run_b]) = both_computing(&w);
    let [earlier, merges] = ["3", "4"].map(|n| w.add(n));
    w.settle();
    let ticket = waits_to_verify(&w, &earlier);
    w.finish_run(&merges);
    w.settle();
    let merge = w.merge_run_of(&merges);
    assert!(!w
        .engines
        .enter_pool(&merge, "merged-suites", Some(&compute)));
    w.settle();

    assert!(w.position_of(&earlier) < w.position_of(&merges));
    assert_eq!(w.line_for(&compute), [merge.as_str(), ticket.as_str()]);
    let merge_rank = combine(RankKey::Merge.default_rank(), w.position_of(&merges));
    assert_eq!(w.waiter_priority(&compute, &merge), merge_rank);
    let ticket_rank = combine(RankKey::Implement.default_rank(), w.position_of(&earlier));
    assert_eq!(w.waiter_priority(&compute, &ticket), ticket_rank);

    w.engines.leave(&run_a);
    w.settle();
    assert_eq!(w.engines.resumes_of(&merge), [granted(compute.clone())]);
    let mut holders = vec![merge.clone(), run_b];
    holders.sort();
    assert_eq!(sorted_holders(&w, &compute), holders);
    assert_eq!(w.line_for(&compute), [ticket.as_str()]);
    assert!(w.engines.resumes_of(&ticket).is_empty());
}

/// A ticket run that opens its PR while another run waits moves to `review` at the next poll:
/// its priority is set once, and not again while it stays.
#[test]
fn a_waiter_whose_pr_opens_moves_up_at_the_next_poll() {
    let w = World::new(4);
    let compute = compute();
    let ([_, _], [run_a, _]) = both_computing(&w);
    let [first, second] = ["3", "4"].map(|n| w.add(n));
    w.settle();
    let ahead = waits_to_verify(&w, &first);
    let moves = waits_to_verify(&w, &second);
    w.settle();
    assert_eq!(w.line_for(&compute), [ahead.as_str(), moves.as_str()]);

    // Its PR opened before it got to the verify that waits.
    w.open_pr(&moves);
    forget_set_priorities();
    w.poll();
    let review = combine(RankKey::Review.default_rank(), w.position_of(&second));
    assert_eq!(set_priorities_of(&moves), [review]);
    assert!(set_priorities_of(&ahead).is_empty());
    assert_eq!(w.waiter_priority(&compute, &moves), review);
    assert_eq!(w.line_for(&compute), [moves.as_str(), ahead.as_str()]);

    forget_set_priorities();
    w.poll();
    w.poll();
    assert!(set_priorities_of(&moves).is_empty());

    w.engines.leave(&run_a);
    w.settle();
    assert_eq!(w.engines.resumes_of(&moves), [granted(compute.clone())]);
    assert!(w.engines.resumes_of(&ahead).is_empty());
}

/// Within a rank the queue's order decides, also after a `queue move`.
#[test]
fn waiters_of_one_rank_go_in_the_queues_order() {
    let w = World::new(4);
    let compute = compute();
    let ([_, _], [run_a, run_b]) = both_computing(&w);
    let [first, second] = ["3", "4"].map(|n| w.add(n));
    w.settle();
    let one = waits_to_verify(&w, &first);
    let two = waits_to_verify(&w, &second);
    w.settle();
    assert_eq!(w.line_for(&compute), [one.as_str(), two.as_str()]);

    move_items_to(&w.conn, std::slice::from_ref(&first), &QueuePlace::Last).unwrap();
    w.settle();
    assert!(w.position_of(&second) < w.position_of(&first));
    assert_eq!(w.line_for(&compute), [two.as_str(), one.as_str()]);

    w.engines.leave(&run_a);
    w.settle();
    assert_eq!(w.engines.resumes_of(&two), [granted(compute.clone())]);
    assert!(w.engines.resumes_of(&one).is_empty());
    w.engines.leave(&run_b);
    w.settle();
    assert_eq!(w.engines.resumes_of(&one), [granted(compute.clone())]);
}

/// Waiters for `compute` of three tickets queued after the two that hold it: a review, then two
/// implementations, the later one waiting since `max_wait` ago and more. Returns the review's run,
/// the earlier implementation's and the one that waited long, then the long one's item.
fn a_long_wait(w: &World) -> ([String; 3], String) {
    let ([_, _], [run_a, run_b]) = both_computing(w);
    let ids = ["3", "4", "5"].map(|n| w.add(n));
    w.settle();
    let long = waits_to_verify(w, &ids[2]);
    w.wait(70);
    w.open_pr(&w.run_of(&ids[0]));
    let review = waits_to_verify(w, &ids[0]);
    let soon = waits_to_verify(w, &ids[1]);
    w.settle();
    // The holders keep their places all along.
    let mut holders = vec![run_a, run_b];
    holders.sort();
    assert_eq!(sorted_holders(w, &compute()), holders);
    let [_, _, long_item] = ids;
    ([review, soon, long], long_item)
}

/// A waiter older than `max_wait` moves up one rank: past the implementation queued before it,
/// not past the review queued before it. A holder keeps its place.
#[test]
fn a_waiter_past_max_wait_moves_up_one_rank() {
    let w = waiting_at_most("1m", 5);
    let compute = compute();
    let ([review, soon, long], long_item) = a_long_wait(&w);
    assert_eq!(
        w.line_for(&compute),
        [review.as_str(), long.as_str(), soon.as_str()]
    );
    let moved_up = combine(RankKey::Review.default_rank(), w.position_of(&long_item));
    assert_eq!(w.waiter_priority(&compute, &long), moved_up);
}

/// `max_wait = "0"` moves nobody up.
#[test]
fn a_max_wait_of_zero_moves_nobody_up() {
    let w = waiting_at_most("0", 5);
    let compute = compute();
    let ([review, soon, long], _) = a_long_wait(&w);
    assert_eq!(
        w.line_for(&compute),
        [review.as_str(), soon.as_str(), long.as_str()]
    );
}

/// A run started outside the queue waits ahead of a merge, the first of the ranks.
#[test]
fn a_run_outside_the_queue_goes_ahead_of_a_waiting_merge() {
    let w = World::new(3);
    let compute = compute();
    let ([_, _], [run_a, _]) = both_computing(&w);
    let merges = w.add("3");
    w.settle();
    w.finish_run(&merges);
    w.settle();
    let merge = w.merge_run_of(&merges);
    assert!(!w
        .engines
        .enter_pool(&merge, "merged-suites", Some(&compute)));
    let outside = w.outside_waiter("9", &compute);
    w.settle();
    assert_eq!(w.line_for(&compute), [outside.as_str(), merge.as_str()]);
    assert_eq!(w.waiter_priority(&compute, &outside), OUTSIDE_PRIORITY);

    w.engines.leave(&run_a);
    w.settle();
    assert_eq!(w.engines.resumes_of(&outside), [granted(compute.clone())]);
    assert!(w.engines.resumes_of(&merge).is_empty());
}

/// A run answered at its gate, waiting for the place it gave back there, goes ahead of a
/// waiting review queued before it.
#[test]
fn a_run_answered_at_its_gate_goes_ahead_of_a_waiting_review() {
    let w = World::new(1);
    let agent = agent_pool();
    let [reviews, asks, holds] = ["1", "2", "3"].map(|n| w.add(n));
    w.settle();
    let review = w.run_of(&reviews);
    // A script step: the next ticket's run takes the place, and gives it back at its gate.
    w.engines.leave(&review);
    w.settle();
    let gated = w.run_of(&asks);
    let plan = w.engines.open_gate(&gated, "plan-approval");
    w.settle();
    let holder = w.run_of(&holds);
    assert_eq!(w.engines.holders(&agent), [holder.as_str()]);

    assert_eq!(w.answer(&gated, &plan), AfterAnswer::WaitsForSlot);
    w.engines.see_answer(&gated);
    assert!(!w.engines.enter(&gated, "implement"));
    w.open_pr(&review);
    assert!(!w.engines.enter(&review, "review"));
    w.settle();
    assert!(w.position_of(&reviews) < w.position_of(&asks));
    let review_rank = combine(RankKey::Review.default_rank(), w.position_of(&reviews));
    assert_eq!(w.waiter_priority(&agent, &review), review_rank);
    assert_eq!(w.line_for(&agent), [asks.as_str(), review.as_str()]);
    assert!(w.waiter_priority(&agent, &asks) < runkon_queue::HOST_PRIORITY_MIN);

    w.engines.leave(&holder);
    w.settle();
    assert_eq!(w.engines.resumes_of(&gated), [granted(agent.clone())]);
    assert!(w.engines.resumes_of(&review).is_empty());
}
