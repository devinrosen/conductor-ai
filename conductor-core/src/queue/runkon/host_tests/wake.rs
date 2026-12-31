//! The runner polls as soon as something that can let work start is written (#4130).
//!
//! The loop tests run [`drive`], the runner's own loop, on the test thread with the settings
//! `run_loop` uses and `poll_secs = 60`. A second thread writes the event as an engine or a
//! person does, through conductor's and runkon's own writers, and times it until the fake
//! launcher shows what follows. Each time is printed (`wake: ...`) and must be under 2 seconds.
//!
//! The counting tests show on the fake clock that polls the wake signal starts, every
//! [`MIN_POLL_GAP`], ask GitHub no more often than polls every 10 seconds do.
//!
//! The loop tests read the real clock (#4448): [`drive`] polls at it, as the runner does, so the
//! writer thread writes at it too. The fixture starts a minute behind it, and the tests compare
//! how long the loop took to wake (an `Instant`), never the times written.

use std::panic::AssertUnwindSafe;
use std::time::{Duration as StdDuration, Instant};

use runkon_flow::traits::persistence::{GateDecisionStore as _, RunStore as _};
use runkon_queue::RunnerStore as _;

use super::*;
use crate::db::{Gone, GoneWhy, Look};
use crate::queue::runkon::run_loop::{drive, runner_config, MIN_POLL_GAP};
use crate::queue::store::Stores;
use crate::workflow::manager::lease::lease_confirm_window;

/// How long the event of a loop test may take.
const FAST: StdDuration = StdDuration::from_secs(2);

/// How long a loop test waits for what follows the event before it gives up.
const GIVE_UP: StdDuration = StdDuration::from_secs(10);

/// What the second thread of a loop test has: the database, the fake launcher and the pools.
struct Writer {
    db: PathBuf,
    launcher: Arc<FakeLauncher>,
    pools: Arc<SqlitePoolStore>,
}

impl Writer {
    fn conn(&self) -> Connection {
        crate::db::open_database(&self.db).unwrap()
    }

    /// The store an engine writes its run through.
    fn engine(&self) -> ConductorPersistence {
        ConductorPersistence::new(Arc::new(Mutex::new(self.conn())))
    }

    /// End `run_id` as its engine does: write its status, then give its places back. At the real
    /// clock (#4448): the runner's loop, which [`Fixture::drive_while`] runs on its own thread,
    /// polls at it, and these tests time how soon the loop wakes, not what the times say.
    fn end_run(&self, run_id: &str, status: WorkflowRunStatus) {
        let _ = self
            .engine()
            .update_run_status(run_id, status, None, None, Utc::now())
            .unwrap();
        for pool in self.pools.status(Utc::now()).unwrap() {
            for place in &pool.places {
                if matches!(&place.holder, Holder::Run { run_id: r, .. } if r == run_id) {
                    assert!(self.pools.release(place).unwrap().is_applied());
                }
            }
        }
    }

    /// How long from `since` until `done` holds of the launcher, or `None` after [`GIVE_UP`].
    fn until(&self, since: Instant, done: impl Fn(&Fake) -> bool) -> Option<StdDuration> {
        loop {
            if done(&self.launcher.fake()) {
                return Some(since.elapsed());
            }
            if since.elapsed() > GIVE_UP {
                return None;
            }
            std::thread::sleep(StdDuration::from_millis(20));
        }
    }

    /// `conductor queue stop`. Whether it found the runner live; if not, the stop is written
    /// all the same, so that a failed test ends instead of hanging.
    fn stop(&self) -> bool {
        let conn = self.conn();
        if matches!(crate::queue::runner::request_stop(&conn), Ok(Some(_))) {
            return true;
        }
        Stores::on(&conn)
            .unwrap()
            .queue
            .request_stop(Utc::now())
            .unwrap();
        crate::db::raise_wake(&conn).unwrap();
        false
    }
}

/// What a loop test measured.
struct Driven {
    /// What the event measured.
    took: Option<StdDuration>,
    /// From `queue stop` to the end of the loop.
    stop_took: StdDuration,
    /// Whether `queue stop` found the runner live.
    stop_found_runner: bool,
}

impl Fixture {
    /// [`Fixture::with_slots`] on the runner `run_loop` starts: `poll_secs = 60`, the settings of
    /// [`runner_config`] and the wake signal watched. Its clock starts a minute back, so that the
    /// polls that set a test up stay before the real time [`drive`] polls at.
    fn live(slots: u32, n: usize) -> Self {
        let mut config = counting_config();
        config.queue.max_concurrent = slots;
        config.queue.poll_secs = 60;
        let runner = runner_config(&config);
        assert_eq!(runner.poll_interval, StdDuration::from_secs(60));
        let f = Self::build_on(config, runner, Utc::now() - Duration::seconds(60));
        for i in 1..=n {
            f.add("alpha", &i.to_string(), "main", None);
        }
        f
    }

    /// Run the runner's loop while `event` runs on another thread, then stop the loop.
    fn drive_while(
        &self,
        event: impl FnOnce(&Writer) -> Option<StdDuration> + Send + 'static,
    ) -> Driven {
        self.drive_awake(&|| None, event)
    }

    /// [`Self::drive_while`] on a machine that has been awake as long as `awake` says.
    fn drive_awake(
        &self,
        awake: &dyn Fn() -> Option<StdDuration>,
        event: impl FnOnce(&Writer) -> Option<StdDuration> + Send + 'static,
    ) -> Driven {
        self.drive_looking(awake, &mut || Look::Same, event)
    }

    /// [`Self::drive_awake`] with the looks at the database file that `look` makes up.
    fn drive_looking(
        &self,
        awake: &dyn Fn() -> Option<StdDuration>,
        look: &mut dyn FnMut() -> Look,
        event: impl FnOnce(&Writer) -> Option<StdDuration> + Send + 'static,
    ) -> Driven {
        let writer = self.writer();
        let worker = std::thread::spawn(move || {
            let took = std::panic::catch_unwind(AssertUnwindSafe(|| event(&writer)));
            // Always, so that the loop ends whatever the event did.
            let stop_asked = Instant::now();
            let found = writer.stop();
            (took, stop_asked, found)
        });
        let end = drive(&mut self.driver.borrow_mut(), awake, look);
        let ended = Instant::now();
        let (took, stop_asked, stop_found_runner) = worker.join().unwrap();
        assert_eq!(end, LoopEnd::Stopped);
        let took = took.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        Driven {
            took,
            stop_took: ended.saturating_duration_since(stop_asked),
            stop_found_runner,
        }
    }

    fn writer(&self) -> Writer {
        Writer {
            db: self.db(),
            launcher: self.launcher.clone(),
            pools: self.pools.clone(),
        }
    }

    /// A failed look at the database file.
    fn miss(&self) -> Gone {
        Gone {
            path: self.db(),
            why: GoneWhy::Missing,
        }
    }

    /// A poll `ms` after the last, as the wake signal starts one.
    fn poll_after_ms(&self, ms: i64) -> DriverReport {
        self.free_ended_places();
        self.advance_ms(ms);
        let report = self.driver.borrow_mut().poll(self.now.get()).unwrap();
        self.errors.borrow_mut().extend(report.errors.clone());
        report
    }
}

/// Print how long `what` took, for the PR, and check it was under [`FAST`].
fn assert_fast(what: &str, took: Option<StdDuration>) {
    let took = took.unwrap_or_else(|| panic!("{what}: nothing happened within {GIVE_UP:?}"));
    eprintln!("wake: {what}: {} ms (poll_secs = 60)", took.as_millis());
    assert!(took < FAST, "{what} took {took:?}");
}

fn launches_of(fake: &Fake, workflow: &str) -> usize {
    fake.launches
        .iter()
        .filter(|l| l.workflow == workflow)
        .count()
}

fn resumed(fake: &Fake, run_id: &str) -> bool {
    fake.resumes.iter().any(|(run, _)| run == run_id)
}

// ---------------------------------------------------------------------------------------
// The loop, on the real clock
// ---------------------------------------------------------------------------------------

#[test]
fn an_approved_ticket_run_starts_its_merge_within_2_seconds() {
    let f = Fixture::live(1, 1);
    f.settle();
    let run = f.run_of(1);
    assert_eq!(f.merges().len(), 0);
    let driven = f.drive_while(move |w| {
        let since = Instant::now();
        write_review(&w.conn(), &run, true, Utc::now());
        w.end_run(&run, WorkflowRunStatus::Completed);
        w.until(since, |fake| launches_of(fake, MERGE_WORKFLOW) == 1)
    });
    assert_fast(
        "an approved ticket-to-pr's end to its verify-and-merge",
        driven.took,
    );
    assert_eq!(f.state(1), QueueState::Merging);
}

#[test]
fn a_merge_that_ends_starts_the_next_ticket_within_2_seconds() {
    let f = Fixture::live(1, 2);
    f.block("alpha#1", "alpha#2");
    let merge = f.to_merging(1);
    assert_eq!(f.runs(), 1);
    let driven = f.drive_while(move |w| {
        let since = Instant::now();
        w.end_run(&merge, WorkflowRunStatus::Completed);
        w.until(since, |fake| launches_of(fake, DEFAULT_WORKFLOW) == 2)
    });
    assert_fast("a merge's end to the next ticket's run", driven.took);
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.state(2), QueueState::Running);
}

#[test]
fn a_suspended_run_goes_on_within_2_seconds_of_a_place_given_back() {
    // alpha#1 was answered and suspended for the one slot, which alpha#2's run has.
    let f = Fixture::live(1, 2);
    f.settle();
    let run = f.run_of(1);
    f.open_gate(&run);
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.answers(&run, true), AfterAnswer::WaitsForSlot);
    f.suspend_for_agent(&run);
    f.settle();
    assert!(f.resumed().is_empty());
    let other = f.run_of(2);
    let suspended = run.clone();
    let driven = f.drive_while(move |w| {
        let since = Instant::now();
        w.end_run(&other, WorkflowRunStatus::Cancelled);
        w.until(since, |fake| resumed(fake, &suspended))
    });
    assert_fast(
        "a place given back to the suspended run's resume",
        driven.took,
    );
    assert_eq!(f.resumed(), [run]);
}

/// How a gate is answered in a loop test.
type Answer = fn(&Writer, &str);

/// `conductor gate-approve`, the MCP tool, the web route and the TUI all call
/// `queue::answer_gate`.
fn by_a_person(w: &Writer, run_id: &str) {
    assert_eq!(
        answer_open_gate(&w.conn(), run_id, true),
        AfterAnswer::WaitsForMerge
    );
}

/// The engine's own gate store, as runkon-flow answers through it.
fn by_the_engine(w: &Writer, run_id: &str) {
    let answer = w
        .engine()
        .approve_gate(
            run_id,
            &format!("{run_id}-gate"),
            "engine",
            None,
            None,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(
        answer,
        runkon_flow::traits::persistence::GateAnswer::Recorded
    );
}

/// alpha#1's merge gave its place up at a gate while alpha#2 merges. Its gate is answered, its
/// engine finds the place taken and suspends the run, and alpha#2's merge ends: the runner
/// grants alpha#1 the place and resumes its run. Timed from the answer.
fn an_answered_gate_goes_on_within_2_seconds(answer: Answer, how: &str) {
    let f = Fixture::live(3, 2);
    f.merges_yield_at_gates();
    let first = f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    f.open_gate(&first);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.state(2), QueueState::Merging);
    let second = f.merge_run_of(2);
    let gate = f
        .gate_place(&first)
        .expect("the merge gives its place up at gates");
    let answered = first.clone();
    let driven = f.drive_while(move |w| {
        let since = Instant::now();
        answer(w, &answered);
        // Its engine sees the answer: the merge place is alpha#2's, so it suspends.
        let conn = w.conn();
        set_status(&conn, &answered, "running");
        take_gate_place(&conn, &w.pools, &answered, &gate, Utc::now());
        w.end_run(&second, WorkflowRunStatus::Completed);
        w.until(since, |fake| resumed(fake, &answered))
    });
    assert_fast(
        &format!("a gate answered {how} to its run's resume, once there is a place"),
        driven.took,
    );
    assert_eq!(f.resumed(), [first]);
    assert!(f.has_merge_place(1));
}

#[test]
fn a_gate_a_person_answers_goes_on_within_2_seconds() {
    an_answered_gate_goes_on_within_2_seconds(by_a_person, "through queue::answer_gate");
}

#[test]
fn a_gate_the_engine_answers_goes_on_within_2_seconds() {
    an_answered_gate_goes_on_within_2_seconds(by_the_engine, "through the engine's store");
}

#[test]
fn queue_stop_ends_the_loop_within_2_seconds() {
    let f = Fixture::live(1, 1);
    f.settle();
    let driven = f.drive_while(|_| {
        // Past the first poll, into the wait for the next.
        std::thread::sleep(StdDuration::from_millis(700));
        Some(StdDuration::ZERO)
    });
    assert!(
        driven.stop_found_runner,
        "queue stop didn't find the runner"
    );
    assert_fast("queue stop to the loop's end", Some(driven.stop_took));
}

#[test]
fn no_poll_runs_after_a_wake_from_sleep_whatever_the_wake_signal_says() {
    // The item's first poll would start its run.
    let f = Fixture::live(1, 1);
    let rest = StdDuration::from_millis(1500);
    let woke = Instant::now();
    let awake = move || Some(lease_confirm_window() - rest + woke.elapsed());
    let driven = f.drive_awake(&awake, move |w| {
        let conn = w.conn();
        // Signals in the first part of the wait.
        for _ in 0..5 {
            crate::db::raise_wake(&conn).unwrap();
            std::thread::sleep(StdDuration::from_millis(100));
        }
        w.until(woke, |fake| launches_of(fake, DEFAULT_WORKFLOW) == 1)
    });
    let took = driven
        .took
        .expect("a poll runs once the machine is settled");
    assert!(took >= rest, "polled {took:?} after, within {rest:?}");
}

// ---------------------------------------------------------------------------------------
// The database file (#4701)
// ---------------------------------------------------------------------------------------

/// `looks` in turn, then [`Look::Same`].
fn scripted(looks: Vec<Look>) -> impl FnMut() -> Look {
    let mut looks = looks.into_iter();
    move || looks.next().unwrap_or(Look::Same)
}

#[test]
fn one_failed_look_with_the_file_back_at_the_next_poll_changes_nothing() {
    // The item's first poll would start its run.
    let f = Fixture::live(1, 1);
    let mut look = scripted(vec![Look::Missed(f.miss())]);
    let driven = f.drive_looking(&|| None, &mut look, move |w| {
        // The first look failed: no poll ran, and the loop waits for the next.
        std::thread::sleep(StdDuration::from_millis(700));
        assert_eq!(
            launches_of(&w.launcher.fake(), DEFAULT_WORKFLOW),
            0,
            "a poll ran after the failed look"
        );
        let since = Instant::now();
        crate::db::raise_wake(&w.conn()).unwrap();
        w.until(since, |fake| launches_of(fake, DEFAULT_WORKFLOW) == 1)
    });
    // The loop ended on `queue stop`, as before.
    assert!(driven.stop_found_runner, "the runner is still the runner");
    assert_fast(
        "the poll after a failed look starts the run",
        driven.took,
    );
}

#[test]
fn two_failed_looks_in_a_row_end_the_loop_without_a_poll() {
    // The item's first poll would start its run.
    let f = Fixture::live(1, 1);
    let writer = f.writer();
    // Wake the loop after its first look, as a write would.
    let waker = std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(StdDuration::from_millis(100));
            crate::db::raise_wake(&writer.conn()).unwrap();
        }
    });
    let mut look = scripted(vec![Look::Missed(f.miss()), Look::Gone(f.miss())]);
    let end = drive(&mut f.driver.borrow_mut(), &|| None, &mut look);
    waker.join().unwrap();
    assert_eq!(end, LoopEnd::DatabaseGone(f.miss()));
    assert_eq!(launches_of(&f.fake(), DEFAULT_WORKFLOW), 0, "no poll ran");
}

// ---------------------------------------------------------------------------------------
// GitHub, on the fake clock
// ---------------------------------------------------------------------------------------

/// The calls that reach GitHub (or a checkout's origin), as the fakes count them.
#[derive(Debug, Clone, Copy, Default)]
struct Calls {
    /// The cached lookups forgotten, so the next ones ask GitHub.
    forgets: u32,
    /// A lookup the runner didn't remember.
    fetches: usize,
    /// A ticket read from its tracker.
    reads: usize,
    base_fetches: usize,
}

fn calls(f: &Fixture) -> Calls {
    let github = f.github();
    let fake = f.fake();
    Calls {
        forgets: github.forgets,
        fetches: github.fetches,
        reads: fake.reads,
        base_fetches: fake.base_fetches.len(),
    }
}

impl std::ops::Sub for Calls {
    type Output = Calls;
    fn sub(self, before: Calls) -> Calls {
        Calls {
            forgets: self.forgets - before.forgets,
            fetches: self.fetches - before.fetches,
            reads: self.reads - before.reads,
            base_fetches: self.base_fetches - before.base_fetches,
        }
    }
}

fn assert_no_more(busy: Calls, quiet: Calls) {
    assert!(
        busy.forgets <= quiet.forgets,
        "busy {busy:?}, quiet {quiet:?}"
    );
    assert!(
        busy.fetches <= quiet.fetches,
        "busy {busy:?}, quiet {quiet:?}"
    );
    assert!(busy.reads <= quiet.reads, "busy {busy:?}, quiet {quiet:?}");
    assert!(
        busy.base_fetches <= quiet.base_fetches,
        "busy {busy:?}, quiet {quiet:?}"
    );
}

/// alpha#1 is parked at its merge, so the runner asks GitHub whether its PR merged outside the
/// queue, and alpha#2 waits behind it.
fn asks_github() -> Fixture {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    let run = f.to_merging(1);
    let refused = "verify-and-merge: required checks failing: Test";
    f.fail_step(&run, "check-pr-ready", refused, 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    f
}

/// A minute of polls every 10 seconds, the default `poll_secs`.
fn quiet_minute(moves: bool) -> Calls {
    let f = asks_github();
    let id = f.id(2);
    let before = calls(&f);
    for _ in 0..6 {
        if moves {
            f.host.saw(&QueueEvent::ItemRemoved { item: id });
        }
        f.advance(9);
        f.poll();
    }
    calls(&f) - before
}

/// A minute with 100 signals, each poll [`MIN_POLL_GAP`] after the last as woken polls run.
fn busy_minute(moves: bool) -> Calls {
    let f = asks_github();
    let id = f.id(2);
    let gap = MIN_POLL_GAP.as_millis() as i64;
    let polls = 60_000 / gap;
    let before = calls(&f);
    for i in 0..polls {
        if i < 100 {
            crate::db::raise_wake(&f.conn).unwrap();
        }
        if moves {
            f.host.saw(&QueueEvent::ItemRemoved { item: id });
        }
        f.poll_after_ms(gap);
    }
    calls(&f) - before
}

#[test]
fn a_hundred_signals_in_a_minute_ask_github_no_more_than_a_quiet_minute() {
    let (quiet, busy) = (quiet_minute(false), busy_minute(false));
    assert!(quiet.fetches > 0, "the test asks GitHub: {quiet:?}");
    assert_no_more(busy, quiet);
}

#[test]
fn polls_after_items_moved_forget_the_lookups_at_most_every_10_seconds() {
    let (quiet, busy) = (quiet_minute(true), busy_minute(true));
    assert_no_more(busy, quiet);
    assert!(busy.forgets <= 6, "{busy:?}");
}

#[test]
fn an_approved_items_merge_holds_are_read_at_most_once_a_minute() {
    // alpha#2 is approved while alpha#1 merges, its hold rules read when it was first seen.
    let f = Fixture::with_slots(2, 2);
    f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);

    // A rule written now is read at the next read, not at every poll.
    f.pipeline_toml(HOLD_MAIN);
    for _ in 0..40 {
        f.poll_after_ms(MIN_POLL_GAP.as_millis() as i64);
    }
    assert_eq!(f.state(2), QueueState::Approved);
    f.advance(45);
    f.poll();
    assert_eq!(park_kind(&f.item(2)), Some(ParkKind::Held));
    assert_eq!(f.merges().len(), 1);
}

#[test]
fn woken_polls_start_no_second_base_check() {
    let f = Fixture::with_slots(2, 2);
    f.to_merging(1);
    f.finish_approved(2);
    f.settle();
    f.set_base_check(None);
    f.set_run_status(&f.merge_run_of(1), "completed");
    f.settle();
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.fake().base_checks.len(), 1);
    let before = calls(&f);

    for _ in 0..100 {
        crate::db::raise_wake(&f.conn).unwrap();
        f.poll_after_ms(MIN_POLL_GAP.as_millis() as i64);
    }
    assert_eq!(f.fake().base_checks.len(), 1, "no other check is started");
    assert_eq!((calls(&f) - before).base_fetches, 0);
    assert_eq!(f.state(2), QueueState::Approved);
}
