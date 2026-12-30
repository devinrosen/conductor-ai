//! Workflows with an assigned pool, and runs started outside the queue that wait in line (#4086).

use super::*;
use crate::queue::assignments::{assign, AssignRequest, Runs, RunsChoice};
use crate::queue::check::CHECK_WORKFLOW;
use crate::queue::outside::{OutsideServer, ServeEnd, OUTSIDE_PRIORITY};
use crate::queue::runner::{request_stop, withdraw_stop};
#[cfg(unix)]
use crate::queue::test_setters::seed_outside_server_at;
use crate::queue::{pause_queue, PauseRequest};
use crate::workflow::{get_run_place, set_run_place};

impl World {
    /// `conductor queue pool assign <workflow> <pool> --runs queue --capacity 1`.
    fn assign_queue(&self, workflow: &str, pool: &str) -> PoolKey {
        let request = AssignRequest {
            workflow: workflow.into(),
            pool: pool.into(),
            repo: None,
            runs: Some(RunsChoice::Queue),
            capacity: Some(1),
            for_: None,
        };
        assign(&self.conn, &self.config.queue, &request, self.now.get()).unwrap();
        PoolKey::new(pool)
    }

    /// A `review-pr` run that a person started in ticket `n`'s worktree, with places in `pool`. It
    /// has its engine and isn't at an agent step yet.
    fn outside_run(&self, n: &str, pool: &PoolKey) -> String {
        let run = new_run(&self.conn, n, "review-pr", None);
        set_run_place(&self.conn, &run, Runs::Outside, Some(pool)).unwrap();
        let places = Places {
            agent_pool: Some(pool.clone()),
            priority: OUTSIDE_PRIORITY,
            ..Places::default()
        };
        self.engines.take(&run, None, places);
        run
    }

    /// A `release` run that a person started in ticket `n`'s worktree, with no assignment: its
    /// agent steps take no place, and its script steps take their pools' places (#4416).
    fn unassigned_outside_run(&self, n: &str) -> String {
        let run = new_run(&self.conn, n, "release", None);
        set_run_place(&self.conn, &run, Runs::Outside, None).unwrap();
        let places = Places {
            agent_pool: Some(PoolKey::new(NO_AGENT_POOL)),
            priority: OUTSIDE_PRIORITY,
            ..Places::default()
        };
        self.engines.take(&run, None, places);
        run
    }

    /// The engine of `run` asks for a place and waits in its own process when there is none, as
    /// for a run that can't be resumed.
    fn ask_in_process(&self, run: &str, pool: &PoolKey) -> bool {
        let now = self.now.get();
        let holder = Holder::run(run, "review");
        let place = self
            .engines
            .pools
            .acquire(pool, &holder, OUTSIDE_PRIORITY, place_lease(), now)
            .unwrap();
        let has_place = place.is_some();
        self.engines.state().live.get_mut(run).unwrap().place = place;
        has_place
    }

    /// The ids of who waits for `pool`, the next one first.
    fn line(&self, pool: &PoolKey) -> Vec<String> {
        let waiters = self
            .engines
            .pool(pool)
            .map_or_else(Vec::new, |pool| pool.waiters);
        let ids = waiters.iter().map(|w| w.holder.id().to_string());
        ids.collect()
    }

    fn stop_runner(&self) {
        let now = self.now.get();
        self.driver.borrow().runner().shutdown(now).unwrap();
    }

    fn server(&self) -> OutsideServer<'_> {
        OutsideServer::new(&self.config, &*self.engines, std::process::id(), "test")
    }

    /// One poll of `server`, a second after the last poll of anything.
    fn serve(&self, server: &mut OutsideServer<'_>) -> Option<ServeEnd> {
        let now = self.now.get() + Duration::seconds(1);
        self.now.set(now);
        self.engines.renew(now);
        let end = server.poll(&self.conn, now, true).unwrap();
        self.assert_pools_fit();
        end
    }
}

/// Queued ticket 1 has the only agent place, and ticket 2 waits for it. Returns their items and
/// the first one's run.
fn one_running_and_one_in_line() -> (World, [String; 2], String) {
    let w = World::new(1);
    let ids = ["1", "2"].map(|n| w.add(n));
    w.settle();
    let first = w.run_of(&ids[0]);
    assert!(w.engines.has_place(&first) && !w.is_started(&ids[1]));
    assert_eq!(w.line(&agent_pool()), [ids[1].as_str()]);
    (w, ids, first)
}

// ---------------------------------------------------------------------------------------
// The order in line
// ---------------------------------------------------------------------------------------

#[test]
fn runs_outside_the_queue_go_ahead_of_queued_items_in_the_order_they_came() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    // The later one is older.
    let [late, early] = ["8", "9"].map(|n| w.outside_run(n, &agent_pool()));
    assert!(!w.engines.enter(&early, "review"));
    w.wait(5);
    assert!(!w.engines.enter(&late, "review"));
    w.settle();
    let expected = [early.as_str(), late.as_str(), queued.as_str()];
    assert_eq!(w.line(&agent_pool()), expected);
    let wait = run_wait_for(&w.conn, &run(&w.conn, &early));
    assert!(
        matches!(&wait, Some(Wait::Resource(ResourceWait::Slot { pool, .. })) if pool == AGENT_POOL),
        "{wait:?}"
    );

    w.engines.leave(&first);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [early.as_str()]);
    assert_eq!(w.engines.resumes_of(&early), [granted(agent_pool())]);
    w.engines.finish(&early);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [late.as_str()]);
    assert!(!w.is_started(&queued));
    w.engines.finish(&late);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&queued)]);
}

/// A pause holds the queue's own runs only.
#[test]
fn a_run_outside_the_queue_goes_on_while_the_queue_is_paused() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    let outside = w.outside_run("9", &agent_pool());
    assert!(!w.engines.enter(&outside, "review"));
    let pause = PauseRequest {
        reason: None,
        for_: None,
        let_merges_finish: false,
        ..Default::default()
    };
    pause_queue(&w.conn, &pause, w.now.get()).unwrap();

    w.engines.leave(&first);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [outside]);
    assert!(!w.is_started(&queued));
}

/// The queue's runner leaves a run that waits in its own process alone.
#[test]
fn a_run_that_waits_in_its_process_keeps_its_place_in_line() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    let waits = w.outside_run("9", &agent_pool());
    assert!(!w.ask_in_process(&waits, &agent_pool()));
    w.wait(60);
    assert_eq!(w.line(&agent_pool()), [waits.as_str(), queued.as_str()]);

    w.engines.leave(&first);
    w.settle();
    assert!(!w.is_started(&queued), "the place is the waiting run's");
    assert!(w.engines.resumes_of(&waits).is_empty());
    assert!(w.ask_in_process(&waits, &agent_pool()));
    w.engines.finish(&waits);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&queued)]);
}

#[test]
fn a_killed_run_that_waited_in_its_process_leaves_the_line() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    let killed = w.outside_run("9", &agent_pool());
    assert!(!w.ask_in_process(&killed, &agent_pool()));
    w.engines.kill(&[&killed]);
    w.wait(LEASE_SECS * 2);
    assert_eq!(w.line(&agent_pool()), [queued.as_str()]);

    w.engines.leave(&first);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&queued)]);
}

// ---------------------------------------------------------------------------------------
// Script steps of a run outside the queue with no assignment (#4416)
// ---------------------------------------------------------------------------------------

/// Queued tickets 1 and 2 verify and hold both `compute` places, and ticket 3's run waits for one.
/// A run started outside the queue with no assignment then gets to its `verify` and waits too,
/// ahead of ticket 3's. Returns the queued runs and the outside one.
fn compute_full_with_an_outside_run_in_line() -> (World, [String; 3], String) {
    let w = World::new(3);
    let compute = compute();
    let ids = ["1", "2", "3"].map(|n| w.add(n));
    w.settle();
    let runs = ids.each_ref().map(|id| w.run_of(id));
    assert!(w.engines.enter_pool(&runs[0], "verify", Some(&compute)));
    assert!(w.engines.enter_pool(&runs[1], "verify", Some(&compute)));
    assert!(!w.engines.enter_pool(&runs[2], "verify", Some(&compute)));
    w.settle();
    assert_eq!(w.engines.pool(&compute).unwrap().size.limit(), Some(2));

    let outside = w.unassigned_outside_run("9");
    // Its agent steps take no place.
    assert!(w.engines.enter(&outside, "review"));
    assert!(!w.engines.holders(&agent_pool()).contains(&outside));
    assert!(!w.engines.enter_pool(&outside, "verify", Some(&compute)));
    assert_eq!(w.status(&outside), WorkflowRunStatus::Waiting);
    w.settle();
    assert_eq!(w.line(&compute), [outside.as_str(), runs[2].as_str()]);
    (w, runs, outside)
}

/// The outside run gets the next free `compute` place, and goes on; the queued run after it.
#[test]
fn an_unassigned_outside_runs_script_step_gets_compute_ahead_of_a_queued_run() {
    let (w, [one, two, three], outside) = compute_full_with_an_outside_run_in_line();
    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&outside), [granted(compute())]);
    assert!(w.engines.resumes_of(&three).is_empty());
    let mut holders = vec![two.clone(), outside.clone()];
    holders.sort();
    assert_eq!(sorted_holders(&w, &compute()), holders);

    w.engines.finish(&outside);
    w.settle();
    assert_eq!(w.engines.resumes_of(&three), [granted(compute())]);
    let mut holders = vec![two, three];
    holders.sort();
    assert_eq!(sorted_holders(&w, &compute()), holders);
}

/// A pause holds the queue's own runs only: the outside run's script step still gets its place.
#[test]
fn an_unassigned_outside_runs_script_step_gets_compute_while_the_queue_is_paused() {
    let (w, [one, _, three], outside) = compute_full_with_an_outside_run_in_line();
    let pause = PauseRequest {
        reason: None,
        for_: None,
        let_merges_finish: false,
        ..Default::default()
    };
    pause_queue(&w.conn, &pause, w.now.get()).unwrap();

    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&outside), [granted(compute())]);
    assert!(w.engines.holders(&compute()).contains(&outside));
    assert!(w.engines.resumes_of(&three).is_empty());
}

/// With no queue runner live, `queue serve-outside` gives the outside run its `compute` place, and
/// starts nothing for the queue.
#[test]
fn serve_outside_gives_an_unassigned_outside_runs_script_step_its_compute_place() {
    let (w, [one, _, three], outside) = compute_full_with_an_outside_run_in_line();
    request_stop(&w.conn).unwrap();
    w.stop_runner();

    let mut server = w.server();
    assert_eq!(w.serve(&mut server), None);
    w.engines.leave(&one);
    assert_eq!(w.serve(&mut server), None);
    assert_eq!(w.engines.resumes_of(&outside), [granted(compute())]);
    assert!(w.engines.holders(&compute()).contains(&outside));
    assert!(w.engines.resumes_of(&three).is_empty());
    w.engines.finish(&outside);
    assert_eq!(w.serve(&mut server), Some(ServeEnd::NobodyWaits));
    assert!(w.engines.resumes_of(&three).is_empty());
}

// ---------------------------------------------------------------------------------------
// Assignments that change
// ---------------------------------------------------------------------------------------

/// `run`, which takes its places in `pool`, finds it full, waits for it, and goes on with a place
/// there.
fn assert_stays_in(w: &World, run: &str, pool: &PoolKey) {
    w.engines.leave(run);
    let other = w.outside_run("9", pool);
    assert!(w.engines.enter(&other, "review"));
    assert!(!w.engines.enter(run, "next"));
    w.settle();
    assert_eq!(w.engines.holders(pool), [other.as_str()]);
    w.engines.finish(&other);
    w.settle();
    assert_eq!(w.engines.holders(pool), [run]);
    let resumes = w.engines.state().resumes.clone();
    let (resumed, resume) = resumes.last().unwrap();
    assert_eq!(resumed, run);
    assert_eq!(resume.agent_pool.as_ref(), Some(pool));
    w.engines.leave(run);
    assert_eq!(w.engines.holders(pool), Vec::<String>::new());
}

#[test]
fn a_ticket_run_keeps_its_pool_and_the_next_one_gets_the_new_one() {
    let w = World::new(1);
    let before = w.assign_queue(DEFAULT_WORKFLOW, "before");
    let first = w.add("1");
    w.settle();
    let run = w.run_of(&first);
    assert_eq!(w.engines.holders(&before), [run.as_str()]);
    let place = get_run_place(&w.conn, &run).unwrap();
    assert_eq!(
        (place.started_by, place.pool),
        (Some(Runs::Queue), Some(before.clone()))
    );

    let after = w.assign_queue(DEFAULT_WORKFLOW, "after");
    let second = w.add("2");
    w.settle();
    assert_eq!(w.engines.holders(&before), [run.as_str()]);
    assert_eq!(w.engines.holders(&after), [w.run_of(&second)]);
    assert_stays_in(&w, &run, &before);

    // Also when its engine dies.
    w.engines.kill(&[&run]);
    w.wait(60);
    assert_eq!(w.engines.resumes_of(&run).last(), Some(&ResumeReason::Died));
    assert_eq!(w.engines.holders(&before), [run]);
}

#[test]
fn a_check_keeps_its_pool() {
    let w = World::new(1);
    let before = w.assign_queue(CHECK_WORKFLOW, "before");
    let item = w.add_with("1", true);
    w.settle();
    let check = w.item(&item).check.unwrap().run_id.unwrap();
    assert_eq!(w.engines.holders(&before), [check.as_str()]);
    let after = w.assign_queue(CHECK_WORKFLOW, "after");
    assert_stays_in(&w, &check, &before);
    assert!(w.engines.holders(&after).is_empty());
}

/// A run from before pools were kept has none on its row: it is in the built-in one.
#[test]
fn a_run_from_before_the_upgrade_stays_in_the_built_in_pool() {
    let w = World::new(1);
    let item = w.add("1");
    w.settle();
    let run = w.run_of(&item);
    w.conn
        .execute(
            "UPDATE workflow_runs SET place_pool = NULL, started_by = NULL",
            [],
        )
        .unwrap();
    w.assign_queue(DEFAULT_WORKFLOW, "after");
    assert_stays_in(&w, &run, &agent_pool());
}

#[test]
fn a_merge_gives_its_place_back_in_the_pool_it_started_with() {
    let w = World::new(1);
    let before = w.assign_queue(MERGE_WORKFLOW, "before");
    let item = w.add("1");
    w.settle();
    w.finish_run(&item);
    w.settle();
    let merge = w.merge_run_of(&item);
    assert_eq!(w.engines.holders(&before).len(), 1);
    let place = get_run_place(&w.conn, &merge).unwrap();
    assert_eq!(place.pool, Some(before.clone()));

    let after = w.assign_queue(MERGE_WORKFLOW, "after");
    w.settle();
    assert_eq!(w.engines.holders(&before).len(), 1);
    assert!(w.engines.holders(&after).is_empty());
    w.engines.finish(&merge);
    w.settle();
    assert_eq!(w.item(&item).state, QueueState::Merged);
    assert!(w.engines.holders(&before).is_empty());

    let next = w.add("2");
    w.settle();
    w.finish_run(&next);
    w.settle();
    assert_eq!(w.engines.holders(&after).len(), 1);
}

/// A run started outside the queue waits after a gate answer only when its pool is full of others.
#[test]
fn an_answered_outside_run_waits_for_a_slot_only_when_its_pool_is_full() {
    for (taken_by, after) in [
        (None, AfterAnswer::Continues),
        (Some("another"), AfterAnswer::WaitsForSlot),
        (Some("itself"), AfterAnswer::Continues),
    ] {
        let w = World::new(1);
        let small = w.assign_queue("unused", "small");
        let asks = w.outside_run("8", &small);
        assert!(w.engines.enter(&asks, "review"));
        let gate = w.engines.open_gate(&asks, "plan-approval");
        match taken_by {
            Some("another") => {
                let other = w.outside_run("9", &small);
                assert!(w.engines.enter(&other, "review"));
            }
            Some(_) => assert!(w.ask_in_process(&asks, &small)),
            None => {}
        }
        assert_eq!(w.answer(&asks, &gate), after, "{taken_by:?}");
    }
}

// ---------------------------------------------------------------------------------------
// Serving outside runs without the queue
// ---------------------------------------------------------------------------------------

/// After `queue stop` the waiting outside run goes on, and the queued ticket in line doesn't start
/// until `queue run`.
#[test]
fn after_a_stop_only_runs_outside_the_queue_go_on() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    let outside = w.outside_run("9", &agent_pool());
    assert!(!w.engines.enter(&outside, "review"));
    request_stop(&w.conn).unwrap();
    w.stop_runner();
    assert!(runner_status(&w.conn).unwrap().queue_stopped_at.is_some());

    let mut server = w.server();
    assert_eq!(w.serve(&mut server), None);
    let status = runner_status(&w.conn).unwrap();
    assert!(!status.running);
    assert_eq!(
        status.outside_runner.map(|s| s.pid),
        Some(std::process::id())
    );
    assert_eq!(w.engines.holders(&agent_pool()), [first.as_str()]);

    w.engines.leave(&first);
    assert_eq!(w.serve(&mut server), None);
    assert_eq!(w.engines.holders(&agent_pool()), [outside.as_str()]);
    assert_eq!(w.engines.resumes_of(&outside), [granted(agent_pool())]);
    w.engines.finish(&outside);
    assert_eq!(w.serve(&mut server), Some(ServeEnd::NobodyWaits));
    assert!(runner_status(&w.conn).unwrap().outside_runner.is_none());
    assert!(w.engines.holders(&agent_pool()).is_empty());
    assert!(!w.is_started(&queued));

    let Started::Runner(next) = start_runner(&w.conn, &w.config, &w.engines) else {
        panic!("the first runner stopped");
    };
    *w.driver.borrow_mut() = *next;
    assert_eq!(runner_status(&w.conn).unwrap().queue_stopped_at, None);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&queued)]);
}

/// A queued ticket that is next in line for a free place keeps its turn.
#[test]
fn the_server_starts_nothing_for_the_queue() {
    let (w, [_, queued], first) = one_running_and_one_in_line();
    let small = w.assign_queue("unused", "small");
    let has_place = w.outside_run("8", &small);
    assert!(w.engines.enter(&has_place, "review"));
    let waits = w.outside_run("9", &small);
    assert!(!w.engines.enter(&waits, "review"));
    w.stop_runner();
    w.engines.leave(&first);

    let mut server = w.server();
    for _ in 0..3 {
        assert_eq!(w.serve(&mut server), None);
    }
    assert!(!w.is_started(&queued));
    assert!(w.engines.holders(&agent_pool()).is_empty());
    assert_eq!(w.line(&agent_pool()), [queued.as_str()]);
    w.engines.finish(&has_place);
    w.serve(&mut server);
    assert_eq!(w.engines.holders(&small), [waits]);
}

#[cfg(unix)]
#[test]
fn the_server_ends_beside_a_queue_runner_or_another_server() {
    let w = World::new(1);
    assert_eq!(w.serve(&mut w.server()), Some(ServeEnd::QueueRunner));
    w.stop_runner();
    assert_eq!(w.serve(&mut w.server()), Some(ServeEnd::NobodyWaits));
    let other = std::os::unix::process::parent_id();
    seed_outside_server_at(&w.conn, other, "other", Duration::hours(1), w.now.get());
    assert_eq!(w.serve(&mut w.server()), Some(ServeEnd::AlreadyServed));
    let server = runner_status(&w.conn).unwrap().outside_runner;
    assert_eq!(server.map(|s| s.build), Some("other".to_string()));
}

/// A queue runner that is about to stop doesn't end the server, which `queue run` then does.
#[test]
fn a_withdrawn_stop_leaves_the_outside_runs_to_the_queue_again() {
    let w = World::new(1);
    request_stop(&w.conn).unwrap();
    assert_eq!(w.serve(&mut w.server()), Some(ServeEnd::NobodyWaits));
    withdraw_stop(&w.conn).unwrap();
    assert_eq!(runner_status(&w.conn).unwrap().queue_stopped_at, None);
    assert_eq!(w.serve(&mut w.server()), Some(ServeEnd::QueueRunner));
}

/// A run that nobody has in line any more, say because its place ran out before its process came,
/// gets back in line.
#[test]
fn the_server_puts_a_waiting_run_back_in_line() {
    let w = World::new(1);
    let small = w.assign_queue("unused", "small");
    let has_place = w.outside_run("8", &small);
    assert!(w.engines.enter(&has_place, "review"));
    let waits = w.outside_run("9", &small);
    assert!(!w.engines.enter(&waits, "review"));
    w.stop_runner();
    let holder = Holder::run(&waits, "review");
    assert!(w.engines.pools.cancel_wait(&small, &holder).unwrap());

    let mut server = w.server();
    assert_eq!(w.serve(&mut server), None);
    assert_eq!(w.line(&small), [waits.as_str()]);
    w.engines.finish(&has_place);
    w.serve(&mut server);
    assert_eq!(w.engines.holders(&small), [waits]);
}

#[test]
fn a_run_that_can_not_be_resumed_fails_after_a_few_tries() {
    let w = World::new(1);
    let small = w.assign_queue("unused", "small");
    let has_place = w.outside_run("8", &small);
    assert!(w.engines.enter(&has_place, "review"));
    let waits = w.outside_run("9", &small);
    assert!(!w.engines.enter(&waits, "review"));
    w.stop_runner();
    w.engines.finish(&has_place);
    w.engines.state().refuse_resumes = true;

    let mut server = w.server();
    for _ in 1..w.config.general.auto_resume_limit {
        assert_eq!(w.serve(&mut server), None);
        assert_eq!(w.status(&waits), WorkflowRunStatus::Waiting);
        assert_eq!(w.line(&small), [waits.as_str()]);
        assert!(w.engines.holders(&small).is_empty());
    }
    w.serve(&mut server);
    assert_eq!(w.status(&waits), WorkflowRunStatus::Failed);
    assert_eq!(w.serve(&mut server), Some(ServeEnd::NobodyWaits));
    assert!(w.line(&small).is_empty());
}

/// With the queue's runner gone, the server renews the run-out place of a run or queued item whose
/// engine is live, and gives the place of a dead one to the run that waits.
#[test]
fn the_server_takes_back_the_places_of_dead_engines_only() {
    for (of_item, dead) in [(false, false), (false, true), (true, false), (true, true)] {
        let (w, [item, _], first) = one_running_and_one_in_line();
        let small = w.assign_queue("unused", "small");
        // The engine that drives what has the place, and who has it.
        let (run, held_by) = if of_item {
            let holder = Holder::queue_item(item.as_str(), "run");
            let place = w
                .engines
                .pools
                .acquire(&small, &holder, 0, place_lease(), w.now.get())
                .unwrap();
            assert!(place.is_some());
            (first, item)
        } else {
            let run = w.outside_run("8", &small);
            assert!(w.engines.enter(&run, "review"));
            // Only the server renews the place from here on.
            w.engines.state().live.get_mut(&run).unwrap().place = None;
            (run.clone(), run)
        };
        let waits = w.outside_run("9", &small);
        assert!(!w.engines.enter(&waits, "review"));
        if dead {
            w.engines.kill(&[&run]);
        }
        w.stop_runner();

        let mut server = w.server();
        // Past the end of the place's lease, renewing the live engines' run leases in time.
        for _ in 0..2 {
            w.now
                .set(w.now.get() + Duration::seconds(LEASE_SECS * 2 / 3));
            assert_eq!(w.serve(&mut server), None);
        }
        let case = format!("of_item: {of_item}, dead: {dead}");
        if dead {
            assert_eq!(w.engines.holders(&small), [waits], "{case}");
        } else {
            assert_eq!(w.engines.holders(&small), [held_by], "{case}");
            assert_eq!(w.line(&small), [waits], "{case}");
        }
    }
}
