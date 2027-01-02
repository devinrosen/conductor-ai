//! Runs started outside the queue that wait for a place in a pool (#4086).
//!
//! Such a run has a pool when an [assignment](super::assignments) gives it one. When the pool is
//! full, its engine suspends it and exits, so another process has to give it a place and resume
//! it. The queue's runner does that. While none is live, a small process serves the waiting runs
//! ([`serve`], `conductor queue serve-outside`). It knows only runs started outside the queue, so
//! it can't check, start or merge a queued ticket: after `conductor queue stop`, queued work waits
//! for `conductor queue run`. It ends when no such run waits, or when a queue runner is live.
//!
//! [`ensure_server`] starts it. Whoever may find a run waiting calls that: the run itself, the
//! queue's runner when it stops, a process that follows the run, and the API server.
//!
//! A run in a temporary checkout can't be resumed. It waits in its own process instead, with the
//! same place in line, and takes its place itself once it is next. When that process is killed
//! nothing takes the run out of line, so the server and the queue's runner do
//! ([`drop_dead_waiters`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use runkon_pool::{Holder, PoolKey, PoolStatus, PoolStore, SqlitePoolStore};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::runkon::launcher::{ResumeReason, RunResume};
use super::runkon::QueueLauncher;
use super::runner::{runner_lease_secs, runner_status_with};
use super::store::Stores;
use crate::config::Config;
use crate::db::{self, immediate, query_collect, Gone, Look, Watcher};
use crate::error::{ConductorError, Result};
use crate::process_utils::{awake_for, pid_is_alive};
use crate::usage::parse_time;
use crate::waits::root_run_id;
use crate::workflow::{
    get_run_place, get_workflow_run, get_workflow_run_unenriched, WaitingOn, WorkflowRunStatus,
};

/// Where a run started outside the queue stands in line: ahead of every queued item, because a
/// person waits for it. Several go by when each started to wait.
pub const OUTSIDE_PRIORITY: i64 = i64::MIN;

/// Where the run tree rooted at `root` stands in line when it was started outside the queue:
/// [`OUTSIDE_PRIORITY`], or for a run of the device suites on a base branch (#4491)
/// [`BRANCH_SUITES_PRIORITY`](super::branch_suites::BRANCH_SUITES_PRIORITY), behind the steps
/// already in line. A lookup that fails counts as the first.
pub(crate) fn priority_of_root(conn: &Connection, root: &str) -> i64 {
    match get_workflow_run_unenriched(conn, root) {
        Ok(Some(run)) if run.workflow_name == super::branch_suites::WORKFLOW => {
            super::branch_suites::BRANCH_SUITES_PRIORITY
        }
        _ => OUTSIDE_PRIORITY,
    }
}

/// [`priority_of_root`] for the run tree that `holder` is in. [`OUTSIDE_PRIORITY`] for any
/// other holder.
pub(crate) fn priority_of(conn: &Connection, holder: &Holder) -> i64 {
    match outside_root(conn, holder) {
        Ok(Some(root)) => priority_of_root(conn, &root),
        _ => OUTSIDE_PRIORITY,
    }
}

/// The `_conductor_meta` key of [`ServerRecord`].
const SERVER_KEY: &str = "outside_runner";

/// How long a place given to a suspended run is kept for the process that resumes it.
const PLACE_LEASE_MINUTES: i64 = 2;

// ---------------------------------------------------------------------------------------
// Who waits
// ---------------------------------------------------------------------------------------

/// How a run that stands in line for a pool waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waits {
    /// It is suspended: somebody has to give it its place and resume it.
    Suspended,
    /// Its engine is alive and asks for the place itself.
    InProcess,
    /// It ended, or its engine is gone: it never takes the place.
    Gone,
}

/// A run started outside the queue that stands in line.
#[derive(Debug, Clone)]
struct Waiter {
    pool: PoolKey,
    holder: Holder,
    root: String,
    waits: Waits,
}

/// How `run_id` waits for `pool` at `now`.
fn how_it_waits(
    conn: &Connection,
    pool: &PoolKey,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<Waits> {
    let Some(run) = get_workflow_run(conn, run_id)? else {
        return Ok(Waits::Gone);
    };
    if run.status.is_terminal() {
        return Ok(Waits::Gone);
    }
    let suspended = run.owner_token.is_none()
        && run.status == WorkflowRunStatus::Waiting
        && matches!(&run.waiting_on, Some(WaitingOn::Resource { run_id: waiting, pool: p, .. })
            if waiting == run_id && p == pool);
    if suspended {
        let root = get_workflow_run(conn, &root_run_id(conn, run_id)?)?;
        let ended = root.is_none_or(|root| root.status.is_terminal());
        return Ok(if ended { Waits::Gone } else { Waits::Suspended });
    }
    let alive = run
        .lease_until
        .as_deref()
        .and_then(runkon_flow::types::WorkflowRun::parse_stored_time)
        .is_some_and(|until| until > now);
    Ok(if alive { Waits::InProcess } else { Waits::Gone })
}

/// Whether `holder` is a run whose live engine waits for `pool` in its own process. Only the
/// engine takes such a run out of line.
pub(crate) fn waits_in_process(
    conn: &Connection,
    pool: &PoolKey,
    holder: &Holder,
    now: DateTime<Utc>,
) -> Result<bool> {
    match holder {
        Holder::Run { run_id, .. } => {
            Ok(how_it_waits(conn, pool, run_id, now)? == Waits::InProcess)
        }
        // A process waits by its own lease, which runkon ends.
        Holder::QueueItem { .. } | Holder::Process { .. } => Ok(false),
    }
}

/// Whether `holder` is a run that was started outside the queue, or a child run of one.
pub(crate) fn is_outside_holder(conn: &Connection, holder: &Holder) -> Result<bool> {
    Ok(outside_root(conn, holder)?.is_some())
}

/// The root of the run tree that `holder` is in, when it was started outside the queue.
fn outside_root(conn: &Connection, holder: &Holder) -> Result<Option<String>> {
    let Holder::Run { run_id, .. } = holder else {
        return Ok(None);
    };
    let root = root_run_id(conn, run_id)?;
    Ok(get_run_place(conn, &root)?.is_outside().then_some(root))
}

/// The runs started outside the queue that stand in line.
fn waiters(conn: &Connection, statuses: &[PoolStatus], now: DateTime<Utc>) -> Result<Vec<Waiter>> {
    let mut found = Vec::new();
    for status in statuses {
        for waiter in &status.waiters {
            let Holder::Run { run_id, .. } = &waiter.holder else {
                continue;
            };
            if let Some(root) = outside_root(conn, &waiter.holder)? {
                found.push(Waiter {
                    waits: how_it_waits(conn, &status.pool, run_id, now)?,
                    pool: status.pool.clone(),
                    holder: waiter.holder.clone(),
                    root,
                });
            }
        }
    }
    Ok(found)
}

/// The suspended runs started outside the queue, in line or not.
fn suspended(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<Waiter>> {
    let ids: Vec<String> = query_collect(
        conn,
        "SELECT id FROM workflow_runs WHERE status = 'waiting' AND owner_token IS NULL",
        [],
        |r| r.get(0),
    )?;
    let mut found = Vec::new();
    for id in ids {
        let Some(run) = get_workflow_run(conn, &id)? else {
            continue;
        };
        let Some(WaitingOn::Resource {
            run_id, pool, step, ..
        }) = run.waiting_on.clone()
        else {
            continue;
        };
        // A parent shows the wait of its child, which is listed itself.
        if run_id != id || how_it_waits(conn, &pool, &id, now)? != Waits::Suspended {
            continue;
        }
        let holder = Holder::run(id, step);
        if let Some(root) = outside_root(conn, &holder)? {
            found.push(Waiter {
                pool,
                holder,
                root,
                waits: Waits::Suspended,
            });
        }
    }
    Ok(found)
}

/// Whether a run started outside the queue waits for a place.
pub fn outside_run_waits(conn: &Connection) -> Result<bool> {
    outside_run_waits_at(conn, Utc::now())
}

/// [`outside_run_waits`] at `now`.
pub fn outside_run_waits_at(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    if !suspended(conn, now)?.is_empty() {
        return Ok(true);
    }
    let statuses = statuses(conn, now)?;
    Ok(waiters(conn, &statuses, now)?
        .iter()
        .any(|w| w.waits != Waits::Gone))
}

fn statuses(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<PoolStatus>> {
    Ok(Stores::on(conn)?.pools()?.status(now)?)
}

/// Take the runs that ended, or whose engine is gone, out of every line. Returns how many. Not
/// right after the machine woke: every lease has run out then.
pub(crate) fn drop_dead_waiters(conn: &Connection, now: DateTime<Utc>) -> Result<usize> {
    let pools = Stores::on(conn)?.pools()?;
    let mut dropped = 0;
    for waiter in waiters(conn, &pools.status(now)?, now)? {
        if waiter.waits == Waits::Gone && pools.cancel_wait(&waiter.pool, &waiter.holder)? {
            tracing::info!(
                "the run {} is gone and leaves the line for the pool {}",
                waiter.root,
                waiter.pool
            );
            dropped += 1;
        }
    }
    Ok(dropped)
}

// ---------------------------------------------------------------------------------------
// The server's record
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ServerRecord {
    pid: u32,
    build: String,
    started_at: String,
    heartbeat_at: String,
    lease_until: String,
}

impl ServerRecord {
    fn is_live(&self, now: DateTime<Utc>, alive: &dyn Fn(u32) -> bool) -> bool {
        parse_time(&self.lease_until).is_some_and(|until| until > now) && alive(self.pid)
    }
}

/// The process that serves the runs started outside the queue while no queue runner is live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OutsideRunner {
    pub pid: u32,
    pub build: String,
    pub started_at: String,
    pub heartbeat_at: String,
}

fn read_record(conn: &Connection) -> Result<Option<ServerRecord>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": SERVER_KEY },
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored.and_then(|json| serde_json::from_str(&json).ok()))
}

fn write_record(conn: &Connection, record: &ServerRecord) -> Result<()> {
    let json = serde_json::to_string(record)
        .map_err(|e| ConductorError::Workflow(format!("storing the server's record: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": SERVER_KEY, ":value": json },
    )?;
    Ok(())
}

/// The process `pid` of conductor `build`, which started at `started_at`, is the server for `lease`
/// from `now`.
pub(super) fn record_server(
    conn: &Connection,
    pid: u32,
    build: &str,
    started_at: DateTime<Utc>,
    lease: chrono::Duration,
    now: DateTime<Utc>,
) -> Result<()> {
    write_record(
        conn,
        &ServerRecord {
            pid,
            build: build.to_string(),
            started_at: started_at.to_rfc3339(),
            heartbeat_at: now.to_rfc3339(),
            lease_until: (now + lease).to_rfc3339(),
        },
    )
}

/// The live server at `now`, with `alive` deciding whether its process is.
pub(super) fn outside_runner_with(
    conn: &Connection,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Option<OutsideRunner>> {
    Ok(read_record(conn)?
        .filter(|record| record.is_live(now, alive))
        .map(|record| OutsideRunner {
            pid: record.pid,
            build: record.build,
            started_at: record.started_at,
            heartbeat_at: record.heartbeat_at,
        }))
}

/// Whether some process gives the run tree of `root_run_id` its places: the queue's runner, or
/// the server for a run started outside the queue. Starts the server for such a run when nothing
/// does.
pub(crate) fn serves_run(conn: &Connection, root_run_id: &str) -> Result<bool> {
    serves_run_at(conn, root_run_id, Utc::now())
}

/// [`serves_run`] at `now`.
pub(crate) fn serves_run_at(
    conn: &Connection,
    root_run_id: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let status = runner_status_with(conn, now, &pid_is_alive)?;
    if !get_run_place(conn, root_run_id)?.is_outside() {
        return Ok(status.running);
    }
    if status.outside_runner.is_some() {
        return Ok(true);
    }
    let exe = std::env::current_exe().ok();
    if let Err(e) = ensure_server_at(conn, exe.as_deref().and_then(Path::parent), now) {
        tracing::warn!("a run waits for a pool place, and nothing could be started for it: {e}");
    }
    Ok(status.running)
}

/// Whether a queue runner is live at `now` and stays: it then serves the outside runs too.
fn queue_runner_stays(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    let status = runner_status_with(conn, now, &pid_is_alive)?;
    Ok(status.running && status.stop_requested_at.is_none())
}

// ---------------------------------------------------------------------------------------
// Starting it
// ---------------------------------------------------------------------------------------

/// Start the server of `conn`'s database when a run waits that nothing serves. `bin_dir` has the
/// `conductor` to start; without it, the one on `PATH` is. Returns whether one was needed.
pub fn ensure_server(conn: &Connection, bin_dir: Option<&Path>) -> Result<bool> {
    ensure_server_at(conn, bin_dir, Utc::now())
}

/// [`ensure_server`] at `now`.
pub fn ensure_server_at(
    conn: &Connection,
    bin_dir: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let live = outside_runner_with(conn, now, &pid_is_alive)?.is_some();
    if live || queue_runner_stays(conn, now)? || !outside_run_waits_at(conn, now)? {
        return Ok(false);
    }
    let Some(db) = db::connection_db_path(conn) else {
        return Ok(false);
    };
    spawn(&db, bin_dir)?;
    Ok(true)
}

/// [`ensure_server`] with the `conductor` beside this process's own binary.
pub fn ensure_server_beside(conn: &Connection) -> Result<bool> {
    let exe = std::env::current_exe().ok();
    ensure_server(conn, exe.as_deref().and_then(Path::parent))
}

/// [`ensure_server`] for a caller that can do nothing about a failure, which is logged.
pub(crate) fn ensure_server_of(db: &Path, bin_dir: Option<&Path>) {
    let ensured = db::open_current_database_read_only(db, db::BUSY_TIMEOUT)
        .and_then(|conn| ensure_server(&conn, bin_dir));
    if let Err(e) = ensured {
        tracing::warn!("a run waits for a pool place, and nothing could be started for it: {e}");
    }
}

/// Tests start no process: the binary they would run is the test harness, or an installed
/// `conductor`.
#[cfg(any(test, feature = "test-helpers"))]
fn spawn(_db: &Path, _bin_dir: Option<&Path>) -> Result<()> {
    Ok(())
}

#[cfg(not(any(test, feature = "test-helpers")))]
fn spawn(db: &Path, bin_dir: Option<&Path>) -> Result<()> {
    use std::process::{Command, Stdio};

    let exe = bin_dir
        .map(|dir| dir.join("conductor"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("conductor"));
    let log_path = log_path(db);
    let failed = |what: &str, e: std::io::Error| {
        ConductorError::Workflow(format!(
            "can't start the process that serves waiting runs: {what}: {e}"
        ))
    };
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| failed("making its log directory", e))?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| failed("opening its log", e))?;
    let log_err = log.try_clone().map_err(|e| failed("opening its log", e))?;
    let mut cmd = Command::new(&exe);
    cmd.args(["queue", "serve-outside"])
        .env("CONDUCTOR_DB_PATH", db)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe. It detaches the server from this process's
        // session, so it outlives a closed terminal.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| failed(&format!("running {exe:?}"), e))?;
    // Reaps it, so that a long-lived caller collects no zombies.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// The server's log, beside the database.
pub fn log_path(db: &Path) -> PathBuf {
    db.parent()
        .unwrap_or(Path::new("."))
        .join("logs")
        .join("serve-outside.log")
}

// ---------------------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------------------

/// Why the server ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEnd {
    /// No run started outside the queue waits any more.
    NobodyWaits,
    /// A queue runner is live, and serves them.
    QueueRunner,
    /// Another process is the server.
    AlreadyServed,
    /// The database file it opened is gone, or another file replaced it, at two looks in a row
    /// (#4701). It touched nothing after the first: the process ends.
    DatabaseGone(Gone),
}

/// Serve the waiting runs of the database `db`, as process `pid` of conductor `build`, until
/// nobody waits or a queue runner is live.
///
/// The database is opened again for each poll. One that a newer conductor upgraded is refused
/// then, which ends this process: the next one started is the new build.
///
/// Before it opens the database it calls `look` ([`db::DatabaseFile::look`]). After a first
/// failed look it opens nothing until the next, because an open would make a new database at the
/// path; after a second in a row it returns [`ServeEnd::DatabaseGone`] and writes nothing.
pub fn serve(
    db: &Path,
    config: &Config,
    launcher: &dyn QueueLauncher,
    pid: u32,
    build: &str,
    look: &mut dyn FnMut() -> Look,
) -> Result<ServeEnd> {
    let mut server = OutsideServer::new(config, launcher, pid, build);
    let poll = Duration::from_secs(config.queue.poll_secs.max(1));
    loop {
        match look() {
            Look::Same => {}
            Look::Missed(miss) => {
                tracing::warn!("{}", miss.warning(Watcher::ServeOutside));
                std::thread::sleep(poll);
                continue;
            }
            Look::Gone(gone) => return Ok(ServeEnd::DatabaseGone(gone)),
        }
        let conn = match db::open_database(db) {
            Ok(conn) => Some(conn),
            Err(e @ ConductorError::Schema(_)) => return Err(e),
            // Busy, say: tried again at the next poll.
            Err(e) => {
                tracing::warn!("serving waiting runs: opening the database: {e}");
                None
            }
        };
        if let Some(conn) = conn {
            let settled = super::runkon::run_loop::settled(awake_for());
            match server.poll(&conn, Utc::now(), settled) {
                Ok(Some(end)) => return Ok(end),
                Ok(None) => {}
                Err(e) => tracing::warn!("serving waiting runs: a poll failed: {e}"),
            }
        }
        std::thread::sleep(poll);
    }
}

/// The server's state between its polls.
pub(crate) struct OutsideServer<'a> {
    config: &'a Config,
    launcher: &'a dyn QueueLauncher,
    pid: u32,
    build: String,
    started_at: Option<DateTime<Utc>>,
    /// How often in a row each run couldn't be resumed.
    failures: HashMap<String, u32>,
}

impl<'a> OutsideServer<'a> {
    pub(crate) fn new(
        config: &'a Config,
        launcher: &'a dyn QueueLauncher,
        pid: u32,
        build: &str,
    ) -> Self {
        Self {
            config,
            launcher,
            pid,
            build: build.to_string(),
            started_at: None,
            failures: HashMap::new(),
        }
    }

    /// One poll at `now`. `Some` when the server is done. `settled` is false right after the
    /// machine woke, while the lease of a live engine may have run out.
    pub(crate) fn poll(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        settled: bool,
    ) -> Result<Option<ServeEnd>> {
        if !self.renew_lease(conn, now)? {
            return Ok(Some(ServeEnd::AlreadyServed));
        }
        if queue_runner_stays(conn, now)? {
            self.give_up(conn)?;
            return Ok(Some(ServeEnd::QueueRunner));
        }
        let pools = Stores::on(conn)?.pools()?;
        if settled {
            reap(conn, &pools, self.place_lease(), now)?;
        }
        self.rejoin(conn, &pools, now)?;
        if !outside_run_waits(conn)? {
            self.give_up(conn)?;
            // One that started to wait just now saw this server live and started none.
            if !outside_run_waits(conn)? {
                return Ok(Some(ServeEnd::NobodyWaits));
            }
            return Ok(None);
        }
        for status in pools.status(now)? {
            if !self.grant(conn, &pools, &status.pool, now)? {
                break;
            }
        }
        Ok(None)
    }

    /// Become the server, or stay it. False when another process is.
    fn renew_lease(&mut self, conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
        let tx = immediate(conn)?;
        if let Some(other) = read_record(&tx)? {
            if other.pid != self.pid && other.is_live(now, &pid_is_alive) {
                return Ok(false);
            }
        }
        let started_at = *self.started_at.get_or_insert(now);
        let lease = i64::try_from(runner_lease_secs(self.config)).unwrap_or(i64::from(u32::MAX));
        let lease = chrono::Duration::seconds(lease);
        record_server(&tx, self.pid, &self.build, started_at, lease, now)?;
        tx.commit()?;
        Ok(true)
    }

    fn give_up(&self, conn: &Connection) -> Result<()> {
        let tx = immediate(conn)?;
        if read_record(&tx)?.is_some_and(|record| record.pid == self.pid) {
            tx.execute(
                "DELETE FROM _conductor_meta WHERE key = :key",
                named_params! { ":key": SERVER_KEY },
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Put each suspended run back in line that has neither a place nor a place in line: the one
    /// it was given ran out before its process took it, or a queue runner took it out.
    fn rejoin(&self, conn: &Connection, pools: &SqlitePoolStore, now: DateTime<Utc>) -> Result<()> {
        let statuses = pools.status(now)?;
        for run in suspended(conn, now)? {
            let known = statuses.iter().filter(|s| s.pool == run.pool).any(|s| {
                s.places.iter().any(|p| p.holder.same_as(&run.holder))
                    || s.waiters.iter().any(|w| w.holder.same_as(&run.holder))
            });
            if !known {
                let priority = priority_of_root(conn, &run.root);
                pools.join(&run.pool, &run.holder, priority, None, now)?;
            }
        }
        Ok(())
    }

    /// Give `pool`'s free places to the suspended outside runs next in line, and resume them.
    /// False when a queue runner has started, which serves them from here on.
    fn grant(
        &mut self,
        conn: &Connection,
        pools: &SqlitePoolStore,
        pool: &PoolKey,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        for holder in pools.grantable(pool, now)? {
            // Queued work waits for the queue's runner, and a process (`queue pool run`) takes
            // its place itself. Nothing behind either overtakes it.
            let (Some(root), Holder::Run { run_id, .. }) = (outside_root(conn, &holder)?, &holder)
            else {
                break;
            };
            match how_it_waits(conn, pool, run_id, now)? {
                Waits::Suspended => {}
                // It takes the place itself.
                Waits::InProcess => continue,
                // Out of line at the next settled poll.
                Waits::Gone => break,
            }
            // As late as possible: both could resume the run otherwise.
            if queue_runner_stays(conn, now)? {
                return Ok(false);
            }
            let priority = priority_of_root(conn, &root);
            let Some(place) = pools.acquire(pool, &holder, priority, self.place_lease(), now)?
            else {
                break;
            };
            let resume = RunResume {
                reason: ResumeReason::Granted { pool: pool.clone() },
                pool_priority: priority,
                agent_pool: Some(pool.clone()),
                start_place: None,
                gate_place: None,
            };
            // A run started outside the queue has no base branch build (#4752).
            match self.launcher.resume_run(conn, &root, &resume, None) {
                Ok(()) => {
                    self.failures.remove(&root);
                    tracing::info!("run {root} has a place in the pool {pool} and goes on");
                }
                Err(e) => {
                    tracing::warn!("run {root} has a place in the pool {pool}, but: {e}");
                    let _stale_when_expired = pools.release(&place)?;
                    self.not_resumed(conn, pools, pool, &holder, &root, &e, now)?;
                }
            }
        }
        Ok(true)
    }

    /// Put the run back in line, or fail it when it couldn't be resumed too often.
    #[allow(clippy::too_many_arguments)]
    fn not_resumed(
        &mut self,
        conn: &Connection,
        pools: &SqlitePoolStore,
        pool: &PoolKey,
        holder: &Holder,
        root: &str,
        error: &ConductorError,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let failures = self.failures.entry(root.to_string()).or_insert(0);
        *failures += 1;
        if *failures >= self.config.general.auto_resume_limit.max(1) {
            self.failures.remove(root);
            let why = format!("it has a place in the pool {pool} but can't be resumed: {error}");
            crate::workflow::fail_workflow_run(conn, root, &why)?;
            return Ok(());
        }
        pools.join(pool, holder, priority_of_root(conn, root), None, now)?;
        Ok(())
    }

    fn place_lease(&self) -> chrono::Duration {
        place_lease(self.config)
    }
}

/// How long the place of a run is kept for it by whoever serves the pools.
fn place_lease(config: &Config) -> chrono::Duration {
    let polls = i64::try_from(runner_lease_secs(config)).unwrap_or(i64::from(u32::MAX));
    chrono::Duration::minutes(PLACE_LEASE_MINUTES).max(chrono::Duration::seconds(polls))
}

/// Give back the places nobody uses any more, and take those who are gone out of line. A place
/// whose run goes on is renewed first, for `lease`: the queue's runner renews those of its items,
/// and it isn't there.
fn reap(
    conn: &Connection,
    pools: &SqlitePoolStore,
    lease: chrono::Duration,
    now: DateTime<Utc>,
) -> Result<()> {
    for place in pools.status(now)?.iter().flat_map(|s| &s.places) {
        if place.lease_until > now || !holder_is_live(conn, &place.holder, now)? {
            continue;
        }
        let _stale_when_given_back_meanwhile = pools.renew(place, lease, now)?;
    }
    pools.reap_expired(now)?;
    drop_dead_waiters(conn, now)?;
    Ok(())
}

/// [`reap`] for a process that waits for a place itself (`conductor queue pool run`), when neither
/// a queue runner nor the server is live to do it: a killed command would keep its place for good
/// otherwise. Not before the machine `settled` after it woke, when every lease has run out.
/// Returns whether it reaped.
pub(super) fn reap_unserved(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    settled: bool,
) -> Result<bool> {
    if !settled {
        return Ok(false);
    }
    let status = runner_status_with(conn, now, &pid_is_alive)?;
    if status.running || status.outside_runner.is_some() {
        return Ok(false);
    }
    let pools = Stores::on(conn)?.pools()?;
    reap(conn, &pools, place_lease(config), now)?;
    Ok(true)
}

/// Whether an engine still drives what `holder` has its place for: the run, or a run of the
/// queued item.
fn holder_is_live(conn: &Connection, holder: &Holder, now: DateTime<Utc>) -> Result<bool> {
    let roots = match holder {
        Holder::Run { run_id, .. } => vec![run_id.clone()],
        Holder::QueueItem { item_id, .. } => match Stores::on(conn)?.row(conn, item_id)? {
            Some(row) => {
                let check = row.view.check.as_ref().and_then(|c| c.run_id.clone());
                [check, row.view.workflow_run_id, row.view.merge_run_id]
                    .into_iter()
                    .flatten()
                    .collect()
            }
            None => Vec::new(),
        },
        // Only its lease says whether a process is there.
        Holder::Process { .. } => Vec::new(),
    };
    for root in roots {
        if tree_is_live(conn, &root, now)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an engine drives `root` or a run below it.
fn tree_is_live(conn: &Connection, root: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(conn.query_row(
        &format!(
            "WITH RECURSIVE tree(id) AS (
               SELECT :root
               UNION
               SELECT r.id FROM workflow_runs r JOIN tree t ON r.parent_workflow_run_id = t.id
             )
             SELECT EXISTS (SELECT 1 FROM workflow_runs r JOIN tree t ON r.id = t.id
               WHERE r.status NOT IN ({}) AND julianday(r.lease_until) > julianday(:now))",
            crate::workflow::constants::TERMINAL_RUN_STATUSES_SQL
        ),
        named_params! { ":root": root, ":now": now.to_rfc3339() },
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod tests;
