//! The queue runner's loop: the one process per database that polls the [`QueueDriver`].

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use runkon_pool::{PoolStore, SqliteWakeSignal};
use runkon_queue::{QueueError, Runner, RunnerConfig, RunnerStores, SqliteQueueStore};
use rusqlite::Connection;

use super::host::ConductorQueueHost;
use super::item::pool_specs;
use super::launcher::QueueLauncher;
use super::passes::QueueDriver;
use super::pool_store::{pool_store_on, reset_unlisted_pools, RunPoolStore};
use crate::config::Config;
use crate::db::{self, Gone, Look, Watcher};
use crate::error::{ConductorError, Result};
use crate::process_utils::awake_for;
use crate::queue::outside::ensure_server_beside;
use crate::queue::readiness::{GhMergeLookup, MergeLookup};
use crate::queue::runner::{
    clear_stopped, read_notes, runner_info, runner_lease_secs, runner_of_label, write_notes,
    RunnerNotes,
};
use crate::queue::store::forget_deleted_tickets;
use crate::workflow::engine_store::ConductorPersistence;
use crate::workflow::manager::lease::lease_confirm_window;

/// How often a runner that was told to stop looks at the base check it waits for.
const BASE_CHECK_POLL: Duration = Duration::from_secs(1);

/// The shortest time between the starts of two polls when the wake signal ends the wait (#4130).
/// A run's end reaches its follow-up in two polls: one moves the item on, the next runs the merge
/// hold and base check passes and grants its place. runkon's 1 s default puts that over 2 s at
/// worst. A woken poll costs database reads only: its GitHub calls are limited apart.
pub(super) const MIN_POLL_GAP: Duration = Duration::from_millis(500);

/// How often the runner reads the wake signal while it waits for the next poll: one small read
/// transaction, which takes no write lock.
pub(super) const WAKE_CHECK: Duration = Duration::from_millis(100);

/// How the runner's loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopEnd {
    /// It was asked to stop.
    Stopped,
    /// Another runner took over.
    LostClaim,
    /// Another runner is live, so this one didn't start.
    AlreadyRunning { pid: Option<u32> },
    /// The database file it opened is gone, or another file replaced it, at two looks in a row
    /// (#4701). The runner touched nothing after the first: the process ends.
    DatabaseGone(Gone),
}

/// Be the queue runner of `conn`'s database, as process `pid` of conductor `build`, until
/// `conductor queue stop` or another runner takes over. Runs go on after it.
///
/// Before each poll it calls `look` ([`db::DatabaseFile::look`]), and when the database is gone it
/// returns [`LoopEnd::DatabaseGone`] at once: it waits for no base check, keeps its lease and
/// starts no `queue serve-outside`, because each of those writes to, or opens, the database.
///
/// The runner opens connections of its own on that file, so an in-memory database is refused.
pub fn run_loop(
    conn: &Connection,
    config: &Config,
    launcher: Arc<dyn QueueLauncher>,
    pid: u32,
    build: &str,
    look: &mut dyn FnMut() -> Look,
) -> Result<LoopEnd> {
    let lookup = Box::new(GhMergeLookup::new());
    let mut driver = match start_driver(conn, config, launcher, lookup, pid, build)? {
        Started::Runner(driver) => driver,
        Started::AlreadyRunning { pid } => return Ok(LoopEnd::AlreadyRunning { pid }),
    };
    let end = drive(&mut driver, &awake_for, look);
    if matches!(end, LoopEnd::DatabaseGone(_)) {
        return Ok(end);
    }
    finish(&mut driver);
    if let Err(e) = driver.runner().shutdown(Utc::now()) {
        tracing::warn!("queue runner: giving its lease up: {e}");
    }
    if end == LoopEnd::Stopped {
        // Runs started outside the queue don't wait for the next `queue run` (#4086).
        if let Err(e) = ensure_server_beside(conn) {
            tracing::warn!("queue runner: handing over the runs started outside the queue: {e}");
        }
    }
    Ok(end)
}

/// Poll `driver` until it is asked to stop or another runner takes over. Between two polls it
/// waits for the wake signal, at most `poll_secs` and at least [`MIN_POLL_GAP`]; after a poll
/// that moved an item it waits only the gap. `awake` says how
/// long the machine has been awake; no poll runs until live engines had time to renew their
/// leases after a wake from sleep ([`settled`]).
///
/// Right before each poll it calls `look`. After a first failed look it skips that poll, which
/// could open the path again and make a new database there, and waits for the next; after a
/// second in a row it returns [`LoopEnd::DatabaseGone`].
pub(super) fn drive(
    driver: &mut QueueDriver,
    awake: &dyn Fn() -> Option<Duration>,
    look: &mut dyn FnMut() -> Look,
) -> LoopEnd {
    let interval = driver.runner().config().poll_interval;
    loop {
        let since_wake = awake();
        if !settled(since_wake) {
            std::thread::sleep(until_settled(since_wake).min(interval));
            continue;
        }
        // Taken before the poll, so an event written during it starts the next one.
        let mark = driver.runner().wake_mark();
        let started = Instant::now();
        match look() {
            Look::Same => {}
            Look::Missed(miss) => {
                tracing::warn!("{}", miss.warning(Watcher::QueueRunner));
                // A stop asked for meanwhile is seen after the next look: it may not hand
                // anything over before that.
                let _stop_seen_after_the_next_look =
                    driver.runner().wait_for_next_poll(&mark, started);
                continue;
            }
            Look::Gone(gone) => return LoopEnd::DatabaseGone(gone),
        }
        let mut advanced = false;
        match driver.poll(Utc::now()) {
            Ok(report) if report.poll.stop => return LoopEnd::Stopped,
            Ok(report) => advanced = report.poll.advanced > 0,
            Err(QueueError::RunnerHeld { .. }) => return LoopEnd::LostClaim,
            // A busy database, say: tried again at the next poll.
            Err(e) => {
                tracing::warn!("queue runner: a poll failed: {e}");
                driver.note_failed_poll(&e);
            }
        }
        // With one round per poll, what a moved item lets start is granted at the next one, and
        // no store raises the wake counter for the move itself: poll again after the gap.
        if advanced {
            let gap = driver.runner().config().min_poll_gap;
            std::thread::sleep(gap.saturating_sub(started.elapsed()));
            continue;
        }
        if driver.runner().wait_for_next_poll(&mark, started) {
            return LoopEnd::Stopped;
        }
    }
}

/// How long until [`settled`]: what is left of [`lease_confirm_window`] after a wake from sleep,
/// or zero.
pub(crate) fn until_settled(awake: Option<Duration>) -> Duration {
    awake.map_or(Duration::ZERO, |awake| {
        lease_confirm_window().saturating_sub(awake)
    })
}

/// Wait for the base check in flight, so that no half-done merge is left in a worktree (#3934). A
/// build outlasts the runner's lease: each look renews it, unless another runner has it.
fn finish(driver: &mut QueueDriver) {
    let mut said = false;
    loop {
        match driver.finish_base_check() {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => tracing::warn!("queue runner: waiting for a base check: {e}"),
        }
        if !said {
            tracing::info!("queue runner: waiting for the base check in flight before exiting");
            said = true;
        }
        std::thread::sleep(BASE_CHECK_POLL);
        if let Err(e) = driver.runner().poll_once(Utc::now()) {
            tracing::debug!("queue runner: renewing its lease while it waits: {e}");
        }
    }
}

/// Whether the machine is awake for long enough that an expired lease means a dead engine. Right
/// after it wakes from sleep every lease has run out, and a live engine renews its own within
/// [`lease_confirm_window`] (#3551). A poll before that would resume runs that go on.
pub(crate) fn settled(awake: Option<Duration>) -> bool {
    awake.is_none_or(|awake| awake >= lease_confirm_window())
}

/// A started runner, or the one that is live.
pub(super) enum Started {
    Runner(Box<QueueDriver>),
    AlreadyRunning { pid: Option<u32> },
}

/// Become the runner of `conn`'s database and record the size of each pool.
pub(super) fn start_driver(
    conn: &Connection,
    config: &Config,
    launcher: Arc<dyn QueueLauncher>,
    lookup: Box<dyn MergeLookup + Send>,
    pid: u32,
    build: &str,
) -> Result<Started> {
    let path = db::connection_db_path(conn).ok_or_else(|| {
        ConductorError::InvalidInput("the queue runner needs a database file".into())
    })?;
    let now = Utc::now();
    let queue = queue_store(&path)?;
    let queue = Arc::new(queue);
    let sized = pool_store_on(&path, pool_specs(&config.queue))?;
    reset_unlisted_pools(&path, &sized, &config.queue, now)?;
    let pools: Arc<dyn PoolStore> =
        Arc::new(RunPoolStore::open(&path, &config.queue)?.of_runner(db::open_database(&path)?));
    let runs = Arc::new(Mutex::new(db::open_database(&path)?));
    let wake_path = path.clone();
    let host = Arc::new(ConductorQueueHost::new(
        path,
        config.clone(),
        queue.clone(),
        launcher,
        lookup,
    ));
    let stores = RunnerStores {
        queue: queue.clone(),
        runner: queue,
        pools,
        runs: Arc::new(ConductorPersistence::new(runs)),
    };
    let started = Runner::start(
        stores,
        host.clone(),
        runner_info(pid, build),
        runner_config(config),
        Utc::now(),
    );
    let runner = match started {
        // Polls as soon as a store raises the wake counter, on a connection of its own so its
        // reads never wait for another's mutex (#4130).
        // It reads only. The file is there: this runner has connections open on it.
        Ok(runner) => runner.watch(Arc::new(SqliteWakeSignal::open_checked(
            db::open_store_connection(&wake_path)?,
        )?)),
        Err(QueueError::RunnerHeld { runner }) => {
            let (pid, _) = runner_of_label(&runner.label);
            return Ok(Started::AlreadyRunning { pid });
        }
        Err(e) => return Err(e.into()),
    };
    let driver = start_notes(conn, QueueDriver::new(host, runner))?;
    clear_stopped(conn)?;
    // An item that was in flight when its ticket was deleted is still there.
    forget_deleted_tickets(conn, "the runner's start");
    Ok(Started::Runner(Box::new(driver)))
}

/// Begin the notes of `driver`, a runner that just started. It holds nothing for usage: it asks
/// the usage check again. A stored disk space hold stays for its first poll to read the disk
/// again, so that one hold keeps the time it began and is announced once (#4449).
pub(super) fn start_notes(conn: &Connection, driver: QueueDriver) -> Result<QueueDriver> {
    let disk_hold = read_notes(conn)
        .map(|notes| notes.disk_hold)
        .unwrap_or_default();
    write_notes(
        conn,
        &RunnerNotes {
            disk_hold: disk_hold.clone(),
            ..RunnerNotes::default()
        },
    )?;
    Ok(driver.with_stored_disk_hold(disk_hold))
}

/// The runner's queue store, which renews its leases, on a connection of its own that conductor
/// configured ([`db::open_store_connection`], `synchronous = NORMAL`).
fn queue_store(path: &Path) -> Result<SqliteQueueStore> {
    Ok(SqliteQueueStore::open_checked(db::open_store_connection(
        path,
    )?)?)
}

/// The runner's settings: the leases outlast a few polls, and `[general] auto_resume_limit` says
/// how often a dead run is resumed before its item parks.
pub(super) fn runner_config(config: &Config) -> RunnerConfig {
    let default = RunnerConfig::default();
    let poll_secs = config.queue.poll_secs.max(1);
    let lease = runner_lease_secs(config);
    let lease = chrono::Duration::seconds(i64::try_from(lease).unwrap_or(i64::from(u32::MAX)));
    RunnerConfig {
        poll_interval: Duration::from_secs(poll_secs),
        runner_lease: lease,
        claim_lease: default.claim_lease.max(lease),
        place_lease: default.place_lease.max(lease),
        max_resumes: config.general.auto_resume_limit,
        // One grant-and-advance round per poll: the merge hold and base check passes run around
        // runkon's poll, so an item approved in a poll must not be granted its merge before they
        // see it. A run's end reaches its follow-up in two short polls instead (#4130).
        max_rounds: 1,
        wake_check: WAKE_CHECK,
        min_poll_gap: MIN_POLL_GAP.min(Duration::from_secs(poll_secs)),
        ..default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runners_queue_and_pool_stores_are_on_wal_connections_at_normal() {
        let (db, _conn) = crate::test_helpers::TestDb::open();
        let conn = db::open_store_connection(db.path()).unwrap();
        db::assert_wal_and_normal(&conn.lock().unwrap());
        drop(SqliteQueueStore::open_checked(conn).unwrap());
        drop(queue_store(db.path()).unwrap());
    }

    #[test]
    fn no_poll_until_live_engines_had_time_to_renew_after_a_wake() {
        let window = lease_confirm_window();
        assert!(!settled(Some(Duration::ZERO)));
        assert!(!settled(Some(window - Duration::from_millis(1))));
        assert!(settled(Some(window)));
        // A platform that can't say goes on.
        assert!(settled(None));
    }

    #[test]
    fn the_wait_after_a_wake_from_sleep_is_what_is_left_of_the_window() {
        let window = lease_confirm_window();
        assert_eq!(until_settled(Some(Duration::ZERO)), window);
        let rest = until_settled(Some(window / 4));
        assert_eq!(rest, window - window / 4);
        assert!(!settled(Some(window - rest - Duration::from_millis(1))));
        // Once it has waited that long, it polls.
        assert!(settled(Some(window / 4 + rest)));
        assert_eq!(until_settled(Some(window)), Duration::ZERO);
        assert_eq!(until_settled(Some(window * 2)), Duration::ZERO);
        assert_eq!(until_settled(None), Duration::ZERO);
    }

    #[test]
    fn the_config_sets_the_resumes_and_leases_that_outlast_the_polls() {
        let mut config = Config::default();
        config.general.auto_resume_limit = 0;
        let runner = runner_config(&config);
        assert_eq!(runner.max_resumes, 0);
        // One round per poll, as before runkon 0.22.
        assert_eq!(runner.max_rounds, 1);
        assert_eq!(runner.runner_lease, chrono::Duration::seconds(60));

        config.general.auto_resume_limit = 5;
        config.queue.poll_secs = 3600;
        let runner = runner_config(&config);
        assert_eq!(runner.max_resumes, 5);
        // The runner polls soon after a wake, and `poll_secs` is the longest wait.
        assert_eq!(runner.poll_interval, Duration::from_secs(3600));
        assert_eq!(runner.min_poll_gap, MIN_POLL_GAP);
        assert_eq!(runner.wake_check, WAKE_CHECK);
        let three_polls = chrono::Duration::hours(3);
        assert_eq!(runner.runner_lease, three_polls);
        assert!(runner.claim_lease >= three_polls && runner.place_lease >= three_polls);
    }
}
