//! The milestone queue runner (#3495, part 2 of #3146).
//!
//! One detached process per machine starts the queue's `ready` items, watches their runs
//! through the database and moves each item along: `running` -> `gated` while a human gate
//! waits (which frees the slot) -> `approved` when the run completes with an approved
//! review, or `failed` with a reason (part 4, #3497, takes failures from there).
//!
//! The runner's identity is the single `queue_runner` row: its PID and heartbeat (one runner
//! at a time, [`claim`]), a stop request (`conductor queue stop`), the admission hold that a
//! usage-window refusal sets, and the last tick's error. Everything about the items lives in
//! `queue_items`, so a runner that dies is replaced by `conductor queue run` and re-attaches
//! to the runs already started instead of starting them again: an item is marked `running`
//! (with its worktree) *before* its run is launched, and an item with no recorded run is
//! matched to the run started in its worktree ([`attach_unrecorded_run`]).
//!
//! The side effects (admission, worktree, launch, GitHub, the clock) sit behind [`QueueHost`]
//! so the tick is driven in tests with a fake host over an in-memory database.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::{
    list_items, readiness, set_pr_number, set_run, set_state, set_worktree, MergeLookup, QueueItem,
    QueueState,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::usage::admission::AdmissionDecision;
use crate::worktree::{Worktree, WorktreeCreateOptions, WorktreeManager, WorktreeStatus};

/// The fewest seconds without a heartbeat after which a runner counts as dead.
const MIN_STALE_SECS: u64 = 60;
/// How often the runner re-evaluates which `pending` items became `ready` (each evaluation
/// asks GitHub), unless a run just ended.
pub const READINESS_EVERY: Duration = Duration::from_secs(60);
/// How long starts are held after an admission refusal that names no reset time.
const DEFAULT_HOLD_SECS: i64 = 15 * 60;
/// How long an item marked `running` may have no run before the runner decides its launch
/// never happened: the launched process reports its run only after it started.
const UNRECORDED_RUN_GRACE_SECS: i64 = 60;

/// Seconds without a heartbeat after which the runner is considered dead.
pub fn stale_after_secs(config: &Config) -> u64 {
    (config.queue.poll_secs.saturating_mul(3)).max(MIN_STALE_SECS)
}

/// The side effects of the runner. The real host is `conductor-cli`'s `queue_host`.
pub trait QueueHost {
    fn now(&self) -> DateTime<Utc>;
    fn sleep(&self, d: Duration);
    /// Is process `pid` running?
    fn pid_alive(&self, pid: u32) -> bool {
        crate::process_utils::pid_is_alive(pid)
    }
    /// Answers the readiness rule's GitHub questions.
    fn lookup(&self) -> &dyn MergeLookup;
    /// The usage admission check for starting `item`'s workflow. A refusal is
    /// `Err(ConductorError::UsageAdmissionRefused)`.
    fn admit(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        repo: &Repo,
    ) -> Result<AdmissionDecision>;
    /// The worktree `item`'s run executes in, created from the item's base branch (or the
    /// one an earlier attempt created).
    fn create_worktree(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Result<Worktree> {
        ensure_worktree(conn, config, item)
    }
    /// Start `item`'s workflow in its own process and return the run's id.
    fn launch(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        repo: &Repo,
        worktree: &Worktree,
        admitted: &AdmissionDecision,
    ) -> Result<String>;
    /// The PR number for `branch`, when GitHub can say.
    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64>;
}

/// The worktree for `item`, created from its base branch. An active worktree with the
/// ticket's name (from an earlier attempt) is reused.
pub fn ensure_worktree(conn: &Connection, config: &Config, item: &QueueItem) -> Result<Worktree> {
    let name =
        crate::text_util::worktree_name_for_ticket(&item.ticket_source_id, &item.ticket_title);
    let manager = WorktreeManager::new(conn, config);
    if let Ok(wt) = manager.get_by_slug(&item.repo_id, &name) {
        if matches!(wt.status, WorktreeStatus::Active) {
            return Ok(wt);
        }
    }
    let (wt, warnings) = manager.create(
        &item.repo_slug,
        &name,
        WorktreeCreateOptions {
            from_branch: Some(item.base_branch.clone()),
            ticket_id: Some(item.ticket_id.clone()),
            ..Default::default()
        },
    )?;
    for w in warnings {
        tracing::warn!("queue: worktree for {}: {w}", item.label());
    }
    Ok(wt)
}

// ---------------------------------------------------------------------------------------
// The runner row
// ---------------------------------------------------------------------------------------

/// The `queue_runner` row and whether its process is live, as `queue status` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunnerStatus {
    /// A process holds the claim, is alive and has heartbeated recently.
    pub running: bool,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub build: Option<String>,
    pub stop_requested_at: Option<String>,
    pub admission_hold_until: Option<String>,
    pub admission_message: Option<String>,
    pub last_error: Option<String>,
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn read_row(conn: &Connection) -> Result<RunnerStatus> {
    let row = conn
        .query_row(
            "SELECT pid, started_at, heartbeat_at, build, stop_requested_at, \
             admission_hold_until, admission_message, last_error FROM queue_runner WHERE id = 1",
            [],
            |r| {
                Ok(RunnerStatus {
                    running: false,
                    pid: r
                        .get::<_, Option<i64>>(0)?
                        .and_then(|p| u32::try_from(p).ok()),
                    started_at: r.get(1)?,
                    heartbeat_at: r.get(2)?,
                    build: r.get(3)?,
                    stop_requested_at: r.get(4)?,
                    admission_hold_until: r.get(5)?,
                    admission_message: r.get(6)?,
                    last_error: r.get(7)?,
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or_default())
}

fn holds_claim(
    row: &RunnerStatus,
    now: DateTime<Utc>,
    stale_secs: u64,
    alive: &dyn Fn(u32) -> bool,
) -> bool {
    let Some(pid) = row.pid else { return false };
    let fresh = row
        .heartbeat_at
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|t| (now - t).num_seconds() <= stale_secs as i64);
    fresh && alive(pid)
}

/// The runner's state at `now`, with `alive` deciding whether its PID is a live process.
pub fn runner_status_with(
    conn: &Connection,
    now: DateTime<Utc>,
    stale_secs: u64,
    alive: &dyn Fn(u32) -> bool,
) -> Result<RunnerStatus> {
    let mut row = read_row(conn)?;
    row.running = holds_claim(&row, now, stale_secs, alive);
    Ok(row)
}

/// The runner's state now, checking the PID against the operating system.
pub fn runner_status(conn: &Connection, config: &Config) -> Result<RunnerStatus> {
    runner_status_with(
        conn,
        Utc::now(),
        stale_after_secs(config),
        &crate::process_utils::pid_is_alive,
    )
}

/// What [`claim`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Claimed,
    /// Another live runner holds the claim.
    AlreadyRunning {
        pid: u32,
        heartbeat_at: Option<String>,
    },
}

/// Make `pid` the runner, unless another live runner (its PID alive and its heartbeat fresh)
/// is. A dead or stale claim is taken over. One immediate transaction, so two processes
/// racing to start can't both win. Clears a pending stop request and the last error.
pub fn claim(
    conn: &Connection,
    host: &dyn QueueHost,
    config: &Config,
    pid: u32,
    build: &str,
) -> Result<Claim> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Claim> {
        let now = host.now();
        conn.execute("INSERT OR IGNORE INTO queue_runner (id) VALUES (1)", [])?;
        let row = read_row(conn)?;
        if let Some(other) = row.pid.filter(|p| *p != pid) {
            if holds_claim(&row, now, stale_after_secs(config), &|p| host.pid_alive(p)) {
                return Ok(Claim::AlreadyRunning {
                    pid: other,
                    heartbeat_at: row.heartbeat_at,
                });
            }
        }
        conn.execute(
            "UPDATE queue_runner SET pid = :pid, started_at = :now, heartbeat_at = :now, \
             build = :build, stop_requested_at = NULL, last_error = NULL WHERE id = 1",
            named_params! { ":pid": i64::from(pid), ":now": now.to_rfc3339(), ":build": build },
        )?;
        Ok(Claim::Claimed)
    })();
    match result {
        Ok(c) => {
            conn.execute_batch("COMMIT")?;
            Ok(c)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Record a heartbeat for `pid`. `None` when `pid` no longer holds the claim (another runner
/// took it over); otherwise whether a stop was requested.
fn heartbeat(conn: &Connection, pid: u32, now: DateTime<Utc>) -> Result<Option<bool>> {
    let n = conn.execute(
        "UPDATE queue_runner SET heartbeat_at = :now WHERE id = 1 AND pid = :pid",
        named_params! { ":now": now.to_rfc3339(), ":pid": i64::from(pid) },
    )?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(read_row(conn)?.stop_requested_at.is_some()))
}

/// Give up the claim (only if `pid` still holds it).
pub fn release(conn: &Connection, pid: u32) -> Result<()> {
    conn.execute(
        "UPDATE queue_runner SET pid = NULL WHERE id = 1 AND pid = :pid",
        named_params! { ":pid": i64::from(pid) },
    )?;
    Ok(())
}

/// Ask the live runner to stop starting items and exit. Returns its PID, or `None` when no
/// runner is live (then nothing is recorded: the next runner starts without a stop pending).
pub fn request_stop(conn: &Connection, config: &Config) -> Result<Option<u32>> {
    let status = runner_status(conn, config)?;
    let Some(pid) = status.pid.filter(|_| status.running) else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE queue_runner SET stop_requested_at = :now WHERE id = 1 AND pid = :pid",
        named_params! { ":now": Utc::now().to_rfc3339(), ":pid": i64::from(pid) },
    )?;
    Ok(Some(pid))
}

/// Clear a pending stop request (`queue run` on a live runner does this).
pub fn clear_stop(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE queue_runner SET stop_requested_at = NULL WHERE id = 1",
        [],
    )?;
    Ok(())
}

fn set_hold(conn: &Connection, until: Option<DateTime<Utc>>, message: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE queue_runner SET admission_hold_until = :u, admission_message = :m WHERE id = 1",
        named_params! { ":u": until.map(|t| t.to_rfc3339()), ":m": message },
    )?;
    Ok(())
}

fn set_last_error(conn: &Connection, pid: u32, error: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE queue_runner SET last_error = :e WHERE id = 1 AND pid = :pid \
         AND last_error IS NOT :e",
        named_params! { ":e": error, ":pid": i64::from(pid) },
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------------------

/// What the runner remembers between ticks.
#[derive(Debug, Default)]
pub struct RunnerState {
    last_readiness: Option<DateTime<Utc>>,
}

/// What one [`tick`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Another runner took the claim: exit without touching anything else.
    pub lost: bool,
    /// A stop was requested: exit.
    pub stop: bool,
    /// Ids of the items whose runs this tick launched.
    pub started: Vec<String>,
    /// Ids of the items this tick moved to another state.
    pub moved: Vec<String>,
    /// The first error that stopped something this tick (also stored for `queue status`).
    pub error: Option<String>,
}

/// One pass: heartbeat, watch the running and gated items, then start ready items while
/// fewer than `[queue] max_concurrent` are running. `pid` is this runner's claimed PID.
pub fn tick(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
) -> Result<TickReport> {
    let mut report = TickReport::default();
    let now = host.now();
    let Some(stop) = heartbeat(conn, pid, now)? else {
        report.lost = true;
        return Ok(report);
    };

    // Watching comes first and runs even when a stop is pending: it only records what the
    // runs already did.
    for item in list_items(conn)? {
        if !matches!(item.state, QueueState::Running | QueueState::Gated) {
            continue;
        }
        if !beat(conn, host, pid, &mut report)? {
            return Ok(report);
        }
        match watch_item(conn, config, host, &item) {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => {}
            Err(e) => note_error(&mut report, format!("watching {}: {e}", item.label())),
        }
    }

    if stop {
        report.stop = true;
        return Ok(report);
    }

    start_ready(conn, config, host, pid, state, &mut report)?;
    if report.lost {
        return Ok(report);
    }
    set_last_error(conn, pid, report.error.as_deref())?;
    Ok(report)
}

/// Refresh the heartbeat in the middle of a tick. A tick can block on `gh` lookups and
/// worktree dependency installs for longer than the stale threshold, and a runner that looks
/// dead lets a second one take the claim and start runs past `max_concurrent`. False (and
/// `report.lost` set) when another runner already holds the claim.
fn beat(
    conn: &Connection,
    host: &dyn QueueHost,
    pid: u32,
    report: &mut TickReport,
) -> Result<bool> {
    if heartbeat(conn, pid, host.now())?.is_none() {
        report.lost = true;
        return Ok(false);
    }
    Ok(true)
}

fn note_error(report: &mut TickReport, message: String) {
    tracing::warn!("queue runner: {message}");
    if report.error.is_none() {
        report.error = Some(message);
    }
}

/// Bring one `running` / `gated` item up to date with its run. True when its state changed.
fn watch_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
) -> Result<bool> {
    use crate::workflow::{classify_run, RunClass};

    let Some(run_id) = item.workflow_run_id.as_deref() else {
        return attach_unrecorded_run(conn, host, item);
    };
    let fail = |reason: String| -> Result<bool> {
        set_state(conn, &item.id, QueueState::Failed, Some(&reason))?;
        Ok(true)
    };
    match classify_run(conn, run_id)? {
        RunClass::Live { gated } => {
            let want = if gated {
                QueueState::Gated
            } else {
                QueueState::Running
            };
            if item.state == want {
                return Ok(false);
            }
            set_state(conn, &item.id, want, None)?;
            Ok(true)
        }
        RunClass::Completed => {
            if run_approved(conn, run_id)? {
                let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
                if let Some(wt_id) = item.worktree_id.as_deref() {
                    let branch: Option<String> = conn
                        .query_row(
                            "SELECT branch FROM worktrees WHERE id = :id",
                            named_params! { ":id": wt_id },
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(pr) = branch.and_then(|b| host.pr_number(&repo, &b)) {
                        set_pr_number(conn, &item.id, pr)?;
                    }
                }
                set_state(conn, &item.id, QueueState::Approved, None)?;
                Ok(true)
            } else {
                fail("the run completed without an approved review".into())
            }
        }
        // A usage-limit failure with a resume pending is the #3492 waiter's: the run will
        // come back, so the item keeps its slot.
        RunClass::Failed {
            resume_after: Some(_),
            ..
        } => {
            if item.state == QueueState::Running {
                return Ok(false);
            }
            set_state(conn, &item.id, QueueState::Running, None)?;
            Ok(true)
        }
        RunClass::Failed {
            resume_after: None,
            reason,
        } => fail(format!("the run failed: {reason}")),
        RunClass::Cancelled => fail("the run was cancelled".into()),
        RunClass::Missing => fail("the run no longer exists".into()),
    }
}

/// Did the run's newest review approve it? A run with no `review-pr` run under it didn't.
fn run_approved(conn: &Connection, run_id: &str) -> Result<bool> {
    use crate::workflow::review_report::{load_review_report, resolve_review_run};
    match resolve_review_run(conn, run_id) {
        Ok(review_run) => Ok(load_review_report(conn, &review_run)?.approved == Some(true)),
        Err(ConductorError::Workflow(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// An item `running` with no recorded run: the runner died between marking it and recording
/// its run. Match the run the launch started in the item's worktree; when none shows up
/// within [`UNRECORDED_RUN_GRACE_SECS`], the launch never happened and the item goes back to
/// `ready`. True when the item changed.
fn attach_unrecorded_run(
    conn: &Connection,
    host: &dyn QueueHost,
    item: &QueueItem,
) -> Result<bool> {
    if item.state != QueueState::Running {
        return Ok(false);
    }
    if let Some(wt_id) = item.worktree_id.as_deref() {
        let found: Option<String> = conn
            .query_row(
                "SELECT id FROM workflow_runs \
                 WHERE worktree_id = :wt AND workflow_name = :wf \
                   AND parent_workflow_run_id IS NULL \
                   AND datetime(started_at) >= datetime(:since, '-5 seconds') \
                 ORDER BY started_at DESC, id DESC LIMIT 1",
                named_params! { ":wt": wt_id, ":wf": item.workflow, ":since": item.updated_at },
                |r| r.get(0),
            )
            .optional()?;
        if let Some(run_id) = found {
            set_run(conn, &item.id, &run_id)?;
            return Ok(true);
        }
    }
    let age = parse_time(&item.updated_at)
        .map(|t| (host.now() - t).num_seconds())
        .unwrap_or(i64::MAX);
    if age < UNRECORDED_RUN_GRACE_SECS {
        return Ok(false);
    }
    set_state(conn, &item.id, QueueState::Ready, None)?;
    Ok(true)
}

/// Start `ready` items, in queue order, while fewer than `max_concurrent` are running.
fn start_ready(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    let max = config.queue.max_concurrent.max(1) as usize;
    let now = host.now();
    let running = |items: &[QueueItem]| {
        items
            .iter()
            .filter(|i| i.state == QueueState::Running)
            .count()
    };

    let mut items = list_items(conn)?;
    if running(&items) >= max {
        return Ok(());
    }
    if let Some(until) = read_row(conn)?
        .admission_hold_until
        .as_deref()
        .and_then(parse_time)
    {
        if until > now {
            return Ok(());
        }
    }

    // Which pending items became ready asks GitHub, so it isn't asked every poll.
    let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
    let due = !report.moved.is_empty() || state.last_readiness.is_none_or(|t| now - t >= every);
    let waiting = items
        .iter()
        .any(|i| matches!(i.state, QueueState::Pending | QueueState::Ready));
    if due && waiting {
        if !beat(conn, host, pid, report)? {
            return Ok(());
        }
        match readiness::refresh(conn, config, host.lookup()) {
            Ok(_) => state.last_readiness = Some(now),
            Err(e) => note_error(report, format!("checking readiness: {e}")),
        }
        if !beat(conn, host, pid, report)? {
            return Ok(());
        }
        items = list_items(conn)?;
    }

    let mut running_now = running(&items);
    for item in items.iter().filter(|i| i.state == QueueState::Ready) {
        if running_now >= max {
            break;
        }
        if !beat(conn, host, pid, report)? {
            break;
        }
        match start_item(conn, config, host, item) {
            Ok(()) => {
                running_now += 1;
                report.started.push(item.id.clone());
            }
            Err(StartError::Held) => break,
            Err(StartError::Failed(message)) => {
                note_error(report, message);
                break;
            }
        }
    }
    Ok(())
}

enum StartError {
    /// Admission refused: starts are held, the item stays `ready`.
    Held,
    Failed(String),
}

impl From<ConductorError> for StartError {
    fn from(e: ConductorError) -> Self {
        StartError::Failed(e.to_string())
    }
}

/// Admission, worktree, then the launch. The item is marked `running` with its worktree
/// before the launch, so a runner that dies mid-start leaves a record to re-attach from.
fn start_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
) -> std::result::Result<(), StartError> {
    let label = item.label();
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;

    let admitted = match host.admit(conn, config, item, &repo) {
        Ok(d) => d,
        Err(ConductorError::UsageAdmissionRefused(d)) => {
            let now = host.now();
            let until = crate::usage::waiter::refusal_reset(&d, now)
                .unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_HOLD_SECS));
            set_hold(conn, Some(until), Some(&d.message))?;
            return Err(StartError::Held);
        }
        Err(e) => {
            return Err(StartError::Failed(format!(
                "admission check for {label}: {e}"
            )))
        }
    };
    set_hold(conn, None, None)?;

    let worktree = host
        .create_worktree(conn, config, item)
        .map_err(|e| StartError::Failed(format!("creating the worktree for {label}: {e}")))?;
    set_worktree(conn, &item.id, &worktree.id)?;
    set_state(conn, &item.id, QueueState::Running, None)?;

    match host.launch(conn, config, item, &repo, &worktree, &admitted) {
        Ok(run_id) => {
            set_run(conn, &item.id, &run_id)?;
            Ok(())
        }
        Err(e) => {
            // The run never started; the next tick tries again.
            set_state(conn, &item.id, QueueState::Ready, None)?;
            Err(StartError::Failed(format!(
                "starting the run for {label}: {e}"
            )))
        }
    }
}

// ---------------------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------------------

/// Why [`run_loop`] returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopEnd {
    /// `queue stop` asked it to.
    Stopped,
    /// Another runner took over the claim.
    LostClaim,
    /// A live runner already holds the claim; this process did nothing.
    AlreadyRunning { pid: u32 },
}

/// Claim the runner row and tick every `[queue] poll_secs` until a stop is requested or the
/// claim is lost. `pid` and `build` identify this process.
pub fn run_loop(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    build: &str,
) -> Result<LoopEnd> {
    if let Claim::AlreadyRunning { pid, .. } = claim(conn, host, config, pid, build)? {
        return Ok(LoopEnd::AlreadyRunning { pid });
    }
    let poll = Duration::from_secs(config.queue.poll_secs.max(1));
    let mut state = RunnerState::default();
    let end = loop {
        match tick(conn, config, host, pid, &mut state) {
            Ok(r) if r.lost => break LoopEnd::LostClaim,
            Ok(r) if r.stop => break LoopEnd::Stopped,
            Ok(_) => {}
            Err(e) => {
                // A failed tick (a busy database, say) is tried again at the next poll.
                tracing::warn!("queue runner tick failed: {e}");
                let _ = set_last_error(conn, pid, Some(&e.to_string()));
            }
        }
        host.sleep(poll);
    };
    release(conn, pid)?;
    Ok(end)
}
