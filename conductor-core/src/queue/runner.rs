//! What the queue's runner decides about an item, and the runner's own record.
//!
//! The runner is runkon-queue's ([`runkon_queue::Runner`]), with conductor's answers in
//! [`ConductorQueueHost`](super::runkon::ConductorQueueHost) and the passes around each poll in
//! [`QueueDriver`](super::runkon::QueueDriver). One runs per database, as `conductor queue run`'s
//! detached process. The rules both ask are here, as functions of the database: how a ticket run
//! ([`run_end`]) and a `prepare-merge`, `merge-prepared` or `verify-and-merge` run
//! ([`merge_end`]) ended, how an approved item ends: merged, held or handed off for a person to
//! merge ([`approved_ending`], #3920, #4076), what became of a PR merged outside the queue ([`outside_end`],
//! #3880), and what `queue.empty` says ([`empty_summary`]).
//!
//! The runner's lease, its stop request and the queue pause are runkon's
//! ([`runkon_queue::RunnerStore`]). [`runner_status`] reads them as `queue status` shows them,
//! with what the runner noted about itself: the usage hold and its last error.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use runkon_queue::{RunnerInfo, RunnerRecord, RunnerStore as _};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::already_fixed::AlreadyFixed;
pub use super::change::{
    clear_holds, clear_holds_at, request_stop, request_stop_at, withdraw_stop, withdraw_stop_at,
    StopWithdrawn,
};
use super::outside::{outside_runner_with, OutsideRunner};
use super::pause::{read_pause_at, QueuePause};
use super::person::person_request;
use super::pools::{live_sizes, pool_processes, LivePoolSize, PoolProcess};
use super::release_wait::{NeedsConductor, QueueRelease};
use super::store::Stores;
use super::{check_reason, readiness, MergeLookup, QueueItem, QueueState, SignOff};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::usage::admission::AdmissionDecision;
use crate::waits::PersonRequestKind;
use crate::worktree::{
    worktree_name_for_ticket, Worktree, WorktreeCreateOptions, WorktreeManager, WorktreeStatus,
};

/// The shortest lease the runner takes, in seconds.
const MIN_LEASE_SECS: u64 = 60;
/// How long, in time the machine is awake, the heartbeat of a runner whose process is alive
/// must stay old before `queue wait` gives up on it. One old heartbeat
/// proves nothing: every heartbeat is old right after the machine wakes from sleep (see #3504
/// and #3551 for the same trap with leases).
pub(crate) const SILENT_RUNNER_GRACE: Duration = Duration::from_secs(60);

/// How often the runner re-evaluates which `pending` items became `ready` (each evaluation
/// asks GitHub). After an item moves it asks again sooner, but never within `MOVED_FORGET_GAP`
/// (10 s) of the last time, however often the wake signal starts a poll (#4130).
pub const READINESS_EVERY: Duration = Duration::from_secs(60);

/// How long starts are held after an admission refusal that names no reset time.
pub(super) const DEFAULT_HOLD_SECS: i64 = 15 * 60;

/// The workflow the merge lane runs on an approved item's PR in a repo whose pipeline base has no
/// [`MERGE_PREPARED_WORKFLOW`] (before 0.38.0): preparation and merge in one run, which holds the
/// lane throughout.
pub const MERGE_WORKFLOW: &str = "verify-and-merge";

/// The workflow that gets an approved PR ready to merge, off the merge lane (#4216, #4217): the
/// queue's `prepare` phase. Every person gate of the merge is in it.
pub const PREPARE_WORKFLOW: &str = "prepare-merge";

/// The workflow that merges a prepared PR: the queue's `merge` phase, the only run that holds
/// `merge:{repo}/{base}` (#4217). It asks no person.
pub const MERGE_PREPARED_WORKFLOW: &str = "merge-prepared";

/// The step of [`MERGE_PREPARED_WORKFLOW`] that says whether the PR merges or is prepared again.
pub(super) const PREPARED_OUTCOME_STEP: &str = "prepared-outcome";

/// The marker of [`PREPARED_OUTCOME_STEP`] that sends the PR back to `prepare-merge`.
pub(super) const PREPARE_AGAIN_MARKER: &str = "prepare_again";

/// The input of `prepare-merge` that says why it runs again (#4351): every time the item was sent
/// back to prepare, as a JSON array, oldest first ([`sent_back_input`]). Passed only when there is
/// one and the workflow declares the input.
pub(super) const SENT_BACK_INPUT: &str = "sent_back";

/// The phrase `check-pr-ready.sh` puts in its refusal of a COMMENT review ("review pipeline
/// changed; a person must approve ..."). A merge run that fails with it parks the item for
/// sign-off instead of as a plain refusal; `test-verify-and-merge-ready.sh` asserts the script
/// still says it. The queue only meets it in a repo whose `verify-and-merge`, or its scripts,
/// are too old for the `ask_sign_off` input (a pipeline base before 0.31.0).
pub const SIGN_OFF_REFUSAL: &str = "a person must approve";

/// The input that makes `verify-and-merge` ask for the sign-off at its gate (#3846). An unknown
/// input fails a launch, so it is passed only to a definition that declares it.
pub(super) const ASK_SIGN_OFF_INPUT: &str = "ask_sign_off";

/// The input of a ticket run (`ticket-to-pr`) that has it merge its base before verify, given
/// when the repo starts during merges and the workflow declares it (#4188).
pub(super) const MERGE_BASE_INPUT: &str = "merge_base_before_verify";

/// How `verify-and-merge`'s refusal starts when a person rejected its gate
/// (`record-gate-answer.sh`, #3778). The person's note follows, and may contain
/// [`SIGN_OFF_REFUSAL`] without asking for a sign-off.
const GATE_REJECTION: &str = "not merged: rejected at ";

/// Where the queue ended up when nothing was left to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEmptySummary {
    pub merged: usize,
    /// Items closed as already fixed (#3891).
    pub closed: usize,
    pub parked: usize,
    pub cancelled: usize,
    /// `<repo>#<n>` of the parked items.
    pub parked_tickets: Vec<String>,
    /// The parked items again, by what they mean to a person.
    pub buckets: ParkedBuckets,
    /// Identifies this emptying (the newest item change), so two runners or a restart
    /// mid-tick announce it once.
    pub dedup_key: String,
}

/// The worktree for `item`, created from the freshly fetched `origin/<base>`, so a
/// blocker's merge into the base is always in it, even when the local base branch is
/// stale or checked out in another worktree. A failed fetch is an error. An active
/// worktree with the ticket's name (from an earlier attempt) is reused.
pub fn ensure_worktree(conn: &Connection, config: &Config, item: &QueueItem) -> Result<Worktree> {
    let name = worktree_name_for_ticket(&item.ticket_source_id, &item.ticket_title);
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
            from_remote_base: true,
            ..Default::default()
        },
    )?;
    for w in warnings {
        tracing::warn!("queue: worktree for {}: {w}", item.label());
    }
    Ok(wt)
}

// ---------------------------------------------------------------------------------------
// The runner's record
// ---------------------------------------------------------------------------------------

/// The queue runner's lease and whether its process is live, as `queue status` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunnerStatus {
    /// A process holds the claim, is alive and has heartbeated recently.
    pub running: bool,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub build: Option<String>,
    pub stop_requested_at: Option<String>,
    // Ticket runs (starts and `queue retry --from-step` resumes) are held until this time, by
    // any usage refusal. A refused merge also holds merges, which this doesn't say (#3875): the
    // approved item shows it as the reason its start is held (`ResourceWait::StartHeld`).
    // A plain comment: the API schema is unchanged.
    pub admission_hold_until: Option<String>,
    pub admission_message: Option<String>,
    pub last_error: Option<String>,
    /// The queue pause in force (`conductor queue pause`, #4040), `null` when the queue isn't
    /// paused. Kept apart from the runner's claim: it holds with no runner running and outlasts
    /// `queue stop` + `queue run`. While it is in force the runner starts no ticket run and no
    /// ticket check, and no merge unless `let_merges_finish` is set; runs in flight go on.
    pub pause: Option<QueuePause>,
    /// The pools whose size was set live (`conductor queue pool set`, #4038), with the time limit
    /// of each: empty when every pool has its size from the config. Such a size also holds with
    /// no runner running, and outlasts `queue stop` + `queue run`.
    pub pools_set_live: Vec<LivePoolSize>,
    /// The commands started with `conductor queue pool run` (#4153) that have a pool place or
    /// wait for one, by pool, those with a place first. Empty when there are none.
    pub pool_processes: Vec<PoolProcess>,
    /// When `conductor queue stop` was given (RFC 3339), until `conductor queue run`: no queued
    /// ticket is checked, started or merged. `null` when the queue wasn't stopped on purpose.
    pub queue_stopped_at: Option<String>,
    /// The process that serves runs started outside the queue that wait for a place, while no
    /// queue runner does (#4086). It starts no queued work. `null` when there is none.
    pub outside_runner: Option<OutsideRunner>,
    /// The releases that queued items wait for (`conductor queue add --after-release`) or target
    /// (`release/<version>`), as the runner last found them (#3819): whether each shipped, its
    /// milestone's open issues, those not queued, and whether it is ready to ship. Empty when
    /// there are none.
    pub releases: Vec<QueueRelease>,
    /// The disk space hold in force (#4449), `null` when there is none: a file system the queue
    /// builds on has less free space than `[queue] min_free_disk_gb`. While it is set the runner
    /// starts no new ticket run and gives no new `compute` place; runs in flight go on. It ends by
    /// itself at the first poll with enough room.
    pub disk_hold: Option<DiskHold>,
}

impl RunnerStatus {
    /// The live runner with process `pid` holds the queue's claim.
    pub fn held_by(&self, pid: u32) -> bool {
        self.running && self.pid == Some(pid)
    }
}

/// The queue holds new work because a file system it builds on is nearly full (#4449).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DiskHold {
    /// The folder whose file system is short: `[general] workspace_root` or the runner's temp
    /// folder.
    pub path: String,
    /// Its free space in GB, rounded down to one decimal.
    pub free_gb: f64,
    pub free_bytes: u64,
    /// The limit, `[queue] min_free_disk_gb`.
    pub min_free_gb: u64,
    /// When the hold began (RFC 3339).
    pub since: String,
}

// `free_gb` is always a finite reading.
impl Eq for DiskHold {}

impl DiskHold {
    /// `<path> has 12.3 GB free, below [queue] min_free_disk_gb = 20`
    pub fn describe(&self) -> String {
        format!(
            "{} has {:.1} GB free, below [queue] min_free_disk_gb = {}",
            self.path, self.free_gb, self.min_free_gb
        )
    }

    /// Why an item doesn't start while it holds.
    pub fn reason(&self) -> String {
        format!("waits for disk space: {}", self.describe())
    }
}

/// How long the runner's lease lasts. The runner renews it at every poll and during a long one,
/// so one that polls seldom needs a longer lease.
pub fn runner_lease_secs(config: &Config) -> u64 {
    MIN_LEASE_SECS.max(config.queue.poll_secs.saturating_mul(3))
}

/// The runner that process `pid`, of conductor `build`, is. runkon keeps one label per runner, so
/// it carries both.
pub fn runner_info(pid: u32, build: &str) -> RunnerInfo {
    RunnerInfo::new(format!("{pid} {build}"))
}

/// The process ID and the build in a label [`runner_info`] made.
pub fn runner_of_label(label: &str) -> (Option<u32>, Option<String>) {
    let (pid, build) = label.split_once(' ').unwrap_or((label, ""));
    let build = Some(build.to_string()).filter(|b| !b.is_empty());
    (pid.parse().ok(), build)
}

/// The `_conductor_meta` key of [`RunnerNotes`].
const NOTES_KEY: &str = "queue_runner_notes";

/// What the runner notes about itself for `queue status`, beside its lease.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RunnerNotes {
    /// Until when a usage refusal holds ticket runs, and what it said.
    pub(super) hold_until: Option<String>,
    pub(super) hold_message: Option<String>,
    /// The first error of the last poll.
    pub(super) last_error: Option<String>,
    /// The disk space hold in force (#4449). Runs in their own processes read it to hold their
    /// `compute` places.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) disk_hold: Option<DiskHold>,
    /// The releases the queue's items wait for or target (#3819), as the runner last found them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) releases: Vec<QueueRelease>,
    /// The key `queue.release_ready` is deduped on, for each of those releases that is ready
    /// (#4748): the queue wait reports a release once per key, so once per set of issues.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) ready_keys: Vec<ReadyKey>,
    /// The branches whose pipeline base needs a newer conductor than the runner (#3819).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) needs_conductor: Vec<NeedsConductor>,
    /// The `approved` items the last poll kept from preparing because their PR conflicts with an
    /// item ahead of them (#4587).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) conflict_waits: Vec<ConflictWait>,
}

/// The dedupe key of a ready release ([`crate::queue::release_wait::ready_key`]), beside the
/// release it belongs to (#4748).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReadyKey {
    pub(super) repo_id: String,
    /// The repo's slug, as [`QueueRelease::repo`] has it.
    pub(super) repo: String,
    pub(super) version: String,
    pub(super) key: String,
}

/// An `approved` item that waits to prepare because its PR conflicts with the PR of the item
/// `ahead_id`, which merges first (#4587).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct ConflictWait {
    pub(super) item_id: String,
    pub(super) ahead_id: String,
}

/// The stored notes; notes that can't be read count as none.
pub(super) fn read_notes(conn: &Connection) -> Result<RunnerNotes> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": NOTES_KEY },
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub(super) fn write_notes(conn: &Connection, notes: &RunnerNotes) -> Result<()> {
    let json = serde_json::to_string(notes)
        .map_err(|e| ConductorError::Workflow(format!("storing the runner's notes: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": NOTES_KEY, ":value": json },
    )?;
    Ok(())
}

/// The runner's state at `now`, with `alive` deciding whether its PID is a live process. Reads
/// only.
pub fn runner_status_with(
    conn: &Connection,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<RunnerStatus> {
    let stores = Stores::on(conn)?;
    let record = stores.queue.runner()?;
    let notes = read_notes(conn)?;
    let views = stores.pool_views(now)?;
    let mut status = RunnerStatus {
        admission_hold_until: notes.hold_until,
        admission_message: notes.hold_message,
        last_error: notes.last_error,
        pause: read_pause_at(conn, now)?,
        pools_set_live: live_sizes(&views),
        pool_processes: pool_processes(&views),
        queue_stopped_at: read_stopped(conn)?,
        outside_runner: outside_runner_with(conn, now, alive)?,
        disk_hold: notes.disk_hold,
        releases: with_queued(conn, notes.releases)?,
        ..RunnerStatus::default()
    };
    if let Some(record) = record {
        show_record(&mut status, &record, now, alive);
    }
    Ok(status)
}

/// What the runner says of a queued release it hasn't looked up yet.
pub const NOT_CHECKED_YET: &str = "not checked yet by the queue runner";

/// `releases` as the runner last found them, each with its queued release (#4454), and a queued
/// release the runner hasn't watched yet at the end. A shipped one shows as not queued.
pub(crate) fn with_queued(
    conn: &Connection,
    mut releases: Vec<QueueRelease>,
) -> Result<Vec<QueueRelease>> {
    for row in super::release_queue::list_open(conn)? {
        let Some(shown) = row.shown() else {
            continue;
        };
        let slug: Option<String> = conn
            .query_row(
                "SELECT slug FROM repos WHERE id = :id",
                named_params! { ":id": row.repo_id },
                |r| r.get(0),
            )
            .optional()?;
        let Some(slug) = slug else {
            continue;
        };
        match releases
            .iter_mut()
            .find(|r| r.repo == slug && r.version == row.version)
        {
            Some(release) => release.queued = Some(shown),
            None => releases.push(QueueRelease {
                repo: slug,
                version: row.version.clone(),
                state: NOT_CHECKED_YET.to_string(),
                queued: Some(shown),
                ..QueueRelease::default()
            }),
        }
    }
    Ok(releases)
}

fn show_record(
    status: &mut RunnerStatus,
    record: &RunnerRecord,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) {
    let (pid, build) = runner_of_label(&record.label);
    // A runner that stopped gave its process ID up, which may be another process's by now.
    status.pid = pid.filter(|_| record.stopped_at.is_none());
    status.running = record.is_live(now) && status.pid.is_some_and(alive);
    status.started_at = Some(record.started_at.to_rfc3339());
    status.heartbeat_at = Some(record.heartbeat_at.to_rfc3339());
    status.build = build;
    // runkon keeps that a stop was asked for and not when. It acts on it within a poll.
    status.stop_requested_at = record
        .stop_requested
        .then(|| record.heartbeat_at.to_rfc3339());
}

/// The runner's state now, checking the PID against the operating system.
pub fn runner_status(conn: &Connection) -> Result<RunnerStatus> {
    runner_status_with(conn, Utc::now(), &crate::process_utils::pid_is_alive)
}

/// Wait up to `limit` for the runner `pid` to give the queue up, looking every `poll` and reading
/// the time from `clock`. Its state then, or `None` when it still has it. `conductor queue run`
/// waits with it for a runner that was told to stop, and `conductor queue service install` and
/// `uninstall` for the runner they stop.
pub fn wait_for_runner_exit(
    conn: &Connection,
    pid: u32,
    limit: Duration,
    poll: Duration,
    clock: &dyn Fn() -> DateTime<Utc>,
) -> Result<Option<RunnerStatus>> {
    let alive = crate::process_utils::pid_is_alive;
    poll_until(limit, poll, || {
        let status = runner_status_with(conn, clock(), &alive)?;
        Ok((!status.held_by(pid)).then_some(status))
    })
}

/// Call `check` until it gives `Some`, looking every `poll`, for up to `limit`. Its value, or
/// `None` when `limit` passes first. `check` runs at least once.
pub fn poll_until<T>(
    limit: Duration,
    poll: Duration,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    let started = Instant::now();
    loop {
        if let Some(found) = check()? {
            return Ok(Some(found));
        }
        if started.elapsed() >= limit {
            return Ok(None);
        }
        std::thread::sleep(poll);
    }
}

/// The `_conductor_meta` key of when the queue was stopped on purpose.
const STOPPED_KEY: &str = "queue_stopped_at";

fn read_stopped(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": STOPPED_KEY },
            |r| r.get(0),
        )
        .optional()?)
}

/// Forget that the queue was stopped: `queue run` and a starting runner do this.
pub fn clear_stopped(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM _conductor_meta WHERE key = :key",
        named_params! { ":key": STOPPED_KEY },
    )?;
    Ok(())
}

/// Keep that the queue was stopped on purpose, at `now` unless it was already.
pub(super) fn note_stopped(conn: &Connection, now: DateTime<Utc>) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO _conductor_meta (key, value) VALUES (:key, :now)",
        named_params! { ":key": STOPPED_KEY, ":now": now.to_rfc3339() },
    )?;
    Ok(())
}

/// Clear the noted usage hold. Returns whether one was set.
pub(super) fn clear_noted_hold(conn: &Connection) -> Result<bool> {
    let mut notes = read_notes(conn)?;
    let held = notes.hold_until.take().is_some();
    notes.hold_message = None;
    if held {
        write_notes(conn, &notes)?;
    }
    Ok(held)
}

// ---------------------------------------------------------------------------------------
// What becomes of an item
// ---------------------------------------------------------------------------------------

/// `queue.empty`'s parked items by what they mean to a person: `<repo>#<n>` of each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParkedBuckets {
    /// The ones that failed, ...
    pub failed: Vec<String>,
    /// ... the ones that need a sign-off, ...
    pub needs_sign_off: Vec<String>,
    /// ... the ones that wait behind another, ...
    pub waiting: Vec<String>,
    /// ... and the ones whose run found them already fixed, for a person to confirm (#3891).
    pub already_fixed: Vec<String>,
}

impl ParkedBuckets {
    /// Each parked item goes by its person request at `now` (#3928): a failure, a sign-off or
    /// an already-fixed item is listed because it needs a person; a failure being fixed (a
    /// claimed request) and a dependency park (no request) only wait. A ticket held as not
    /// ready has its own `queue.items_not_ready` and no bucket.
    pub fn of(parked: &[&QueueItem], now: DateTime<Utc>) -> Self {
        let mut b = Self::default();
        for item in parked {
            let bucket = match person_request(item, None, None, None, now) {
                None => Some(&mut b.waiting),
                Some(req) => match req.kind {
                    PersonRequestKind::Failed if req.claim.is_some() => Some(&mut b.waiting),
                    PersonRequestKind::Failed => Some(&mut b.failed),
                    PersonRequestKind::MergeSignOff { .. } => Some(&mut b.needs_sign_off),
                    PersonRequestKind::AlreadyFixed => Some(&mut b.already_fixed),
                    _ => None,
                },
            };
            if let Some(bucket) = bucket {
                bucket.push(item.label());
            }
        }
        b
    }
}

/// What `queue.empty` says about `items` at `now`, all of them, once nothing is left to run.
/// `None` for an empty list.
pub(super) fn empty_summary(items: &[QueueItem], now: DateTime<Utc>) -> Option<QueueEmptySummary> {
    let newest = items
        .iter()
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at).then(a.id.cmp(&b.id)))?;
    let count = |s: QueueState| items.iter().filter(|i| i.state == s).count();
    let parked: Vec<&QueueItem> = items
        .iter()
        .filter(|i| matches!(i.state, QueueState::Parked | QueueState::Failed))
        .collect();
    let buckets = ParkedBuckets::of(&parked, now);
    Some(QueueEmptySummary {
        merged: count(QueueState::Merged),
        closed: count(QueueState::Closed),
        parked: parked.len(),
        cancelled: count(QueueState::Cancelled),
        parked_tickets: parked.iter().map(|i| i.label()).collect(),
        buckets,
        dedup_key: format!("{}:{}", newest.id, newest.updated_at),
    })
}

/// What [`outside_end`] found about one merge-parked item's PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outside {
    Nothing,
    /// Merged into its base outside the queue: the item is `merged`.
    Merged(i64),
    /// A held item's PR closed without merging (#3920): the item is a failed merge park.
    Closed(i64),
}

/// What became of the PR of `item`, which is parked at merge, outside the queue. `find_pr` asks
/// for the PR's number when the item has none.
pub(super) fn outside_end(
    conn: &Connection,
    lookup: &dyn MergeLookup,
    repo: &Repo,
    item: &QueueItem,
    find_pr: impl FnOnce() -> Result<Option<i64>>,
) -> Result<Outside> {
    let own = readiness::own_pr_of(conn, item.pr_number, item.worktree_id.as_deref())?;
    if let Some(n) = readiness::merged_own_pr(lookup, repo, &own, &item.base_branch)? {
        return Ok(Outside::Merged(n));
    }
    // A held PR that was closed unmerged leaves the hold (#3920), and a handed-off one its
    // hand-off (#4076).
    if !super::person_merges(item) {
        return Ok(Outside::Nothing);
    }
    let pr = match item.pr_number {
        Some(pr) => Some(pr),
        None => find_pr()?,
    };
    match pr {
        Some(pr) if lookup.closed_unmerged_pr(repo, pr)? => Ok(Outside::Closed(pr)),
        _ => Ok(Outside::Nothing),
    }
}

/// The reason a held item parks with once its PR `pr` was closed without merging.
pub(super) fn closed_unmerged(pr: i64) -> String {
    format!("PR #{pr} was closed without merging")
}

/// How a ticket run ended, for its item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunEnd {
    /// It hasn't ended, or it comes back on its own.
    GoesOn,
    /// Its PR is approved, by a review or by a person.
    Approved,
    /// The plan found the ticket already fixed (#3891): no PR, and nothing failed. A person
    /// confirms and closes it, or starts it over.
    AlreadyFixed(AlreadyFixed),
    /// It failed, stopped (#3747), was cancelled, is gone or never got an approved review: the
    /// item parks with `reason`.
    Failed {
        reason: String,
        failed_step: Option<String>,
    },
}

/// How the ticket run `run_id`, which is in `class`, ended. Whether a dead engine brings it back
/// is the caller's to say: here it failed.
#[cfg(test)]
pub(super) fn run_end(
    conn: &Connection,
    run_id: &str,
    base_branch: &str,
    class: crate::workflow::RunClass,
) -> Result<RunEnd> {
    run_end_of(conn, run_id, base_branch, class, None)
}

/// [`run_end`] for the item `label` (`repo#ticket`): a run that failed at its agent's turn limit
/// gives the `queue retry` that goes on with more turns (#4089).
pub(super) fn run_end_of(
    conn: &Connection,
    run_id: &str,
    base_branch: &str,
    class: crate::workflow::RunClass,
    label: Option<&str>,
) -> Result<RunEnd> {
    use crate::workflow::RunClass;

    let failed = |reason: &str| RunEnd::Failed {
        reason: reason.to_string(),
        failed_step: None,
    };
    Ok(match class {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => RunEnd::GoesOn,
        RunClass::Completed => {
            if let Some(found) = AlreadyFixed::from_run(conn, run_id, base_branch)? {
                return Ok(RunEnd::AlreadyFixed(found));
            }
            match review_verdict(conn, run_id)? {
                ReviewVerdict::Approved | ReviewVerdict::Accepted => RunEnd::Approved,
                ReviewVerdict::NotApproved(cause) => {
                    let cause = cause.map(|c| format!(" ({c})")).unwrap_or_default();
                    failed(&format!(
                        "the run completed without an approved review{cause}"
                    ))
                }
            }
        }
        class => match run_failure(conn, run_id, None, class, label) {
            Some((reason, failed_step)) => RunEnd::Failed {
                reason,
                failed_step,
            },
            None => RunEnd::GoesOn,
        },
    })
}

/// How the run of a hand-off's workflow ended (#4076).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HandoffEnd {
    GoesOn,
    /// It completed: the item is handed off.
    Completed,
    /// It failed, stopped, was cancelled or is gone, as [`RunEnd::Failed`] says it of a ticket
    /// run: the item parks as a failed run, which a retry resumes.
    Failed {
        reason: String,
        failed_step: Option<String>,
    },
}

/// How the run `run_id` of the hand-off's `workflow` ended, by its `class`. Its failures are
/// worded as a ticket run's, with the workflow's name.
pub(super) fn handoff_end(
    conn: &Connection,
    run_id: &str,
    workflow: &str,
    class: crate::workflow::RunClass,
) -> HandoffEnd {
    use crate::workflow::RunClass;

    match class {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => HandoffEnd::GoesOn,
        RunClass::Completed => HandoffEnd::Completed,
        class => match run_failure(conn, run_id, Some(workflow), class, None) {
            Some((reason, failed_step)) => HandoffEnd::Failed {
                reason,
                failed_step,
            },
            None => HandoffEnd::GoesOn,
        },
    }
}

/// How a park reason starts when the step failed on a full disk (#4449).
pub(crate) const FULL_DISK: &str = "the disk is full (No space left on device)";
/// What a person does about it.
const FULL_DISK_RETRY: &str =
    "free disk space, then `conductor queue retry` resumes the run where it stopped";

/// How a run that ended badly is worded: its reason and the step it failed at. `workflow` names
/// a hand-off's workflow; `None` is a ticket run. `None` for a class that isn't a failure.
///
/// A run that failed because verify reported failing checks is worded from verify's result
/// (#4513): `<check> failed[ (+N more)]: <its first error line>`, at most
/// [`check_reason::REASON_MAX`] bytes, with a hand-off's `<workflow>: ` before it. The step stays
/// in the second value. A full disk keeps its own wording, and every other failure is worded as
/// `failed at <step>: <its text>`.
///
/// A run that failed at its agent's turn limit (#4089) is worded from the stop
/// ([`turn_limit_reason`]), with the `queue retry` that goes on with more turns for the item
/// `label` when the step is one of the run's own.
fn run_failure(
    conn: &Connection,
    run_id: &str,
    workflow: Option<&str>,
    class: crate::workflow::RunClass,
    label: Option<&str>,
) -> Option<(String, Option<String>)> {
    use crate::workflow::{failed_step_message, find_failed_step, RunClass};

    if matches!(
        class,
        RunClass::Failed {
            pending_resume: false,
            ..
        }
    ) {
        if let Some(found) = turn_limit_reason(conn, run_id, workflow, label) {
            return Some(found);
        }
    }

    let (at, run) = match workflow {
        Some(w) => (format!("{w} "), format!("the {w} run")),
        None => (String::new(), "the run".to_string()),
    };
    // `checks` is a worded check failure (#4513): it replaces the `failed at <step>: <why>` wording
    // unless `why` is a full disk, which keeps its own.
    let with_step = |what: &str, why: &str, checks: Option<String>| {
        let step = find_failed_step(conn, run_id, 0);
        let full_disk = crate::disk::mentions_full_disk(why);
        let reason = match (checks, &step) {
            (Some(checks), _) if !full_disk => {
                let reason = match workflow {
                    Some(w) => format!("{w}: {checks}"),
                    None => checks,
                };
                crate::text_util::truncate_str(&reason, check_reason::REASON_MAX).to_string()
            }
            (_, Some(step)) => format!("{at}{what} at {step}: {why}"),
            (_, None) => format!("{run} {what}: {why}"),
        };
        // The failure isn't the ticket's own (#4449).
        let reason = if full_disk {
            format!("{FULL_DISK}: {reason}; {FULL_DISK_RETRY}")
        } else {
            reason
        };
        Some((reason, step))
    };
    match class {
        RunClass::Failed {
            pending_resume: false,
            reason,
        } => {
            let why = failed_step_message(conn, run_id).unwrap_or(reason);
            let checks = check_reason::verify_output_of_failed_run(conn, run_id)
                .and_then(|output| check_reason::check_failure_reason(&output));
            with_step("failed", &why, checks)
        }
        // It is never a usage-limit wait, so nothing resumes it on its own.
        RunClass::Stopped { reason } => with_step("stopped", &reason, None),
        RunClass::Cancelled => Some((format!("{run} was cancelled"), None)),
        RunClass::Missing => Some((format!("{run} no longer exists"), None)),
        _ => None,
    }
}

/// The reason of a run that failed because an agent step stopped at its turn limit (#4089), and
/// the step: the step, the turns, the limit and what changed in the worktree since the stop before,
/// then how to go on with more turns. `None` when the run's deepest failed step didn't stop at its
/// limit.
fn turn_limit_reason(
    conn: &Connection,
    run_id: &str,
    workflow: Option<&str>,
    label: Option<&str>,
) -> Option<(String, Option<String>)> {
    use crate::workflow::turn_limit;

    let (step, path) = crate::workflow::deepest_failed_step(conn, run_id, 0)?;
    let (_, limit) = turn_limit::turn_limit_cause(&step)?;
    let text = turn_limit::describe_step(conn, &step)?;
    let name = path
        .iter()
        .fold(step.step_name.clone(), |acc, w| format!("{acc} (in {w})"));
    let text = match (path.last(), label) {
        // A step of the run itself: a retry from it can give it more turns.
        (None, Some(label)) => turn_limit::with_more_turns(
            &text,
            &turn_limit::queue_retry_command(label, &step.step_name, limit),
        ),
        (Some(child), _) => format!(
            "{text}; it ran in the child workflow {child}, whose steps `--max-turns` can't reach"
        ),
        (None, None) => text,
    };
    let reason = match workflow {
        Some(w) => format!("{w}: {text}"),
        None => text,
    };
    Some((reason, Some(name)))
}

/// The inputs of the run of a hand-off's `workflow` on `item` (#4076), beside `ticket_id`, which
/// every run of the queue gets: `pr_number` when the workflow declares it and the item has a PR.
/// An undeclared input isn't passed.
pub(super) fn handoff_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    workflow: &str,
) -> HashMap<String, String> {
    let mut inputs = HashMap::new();
    let Some(pr) = item.pr_number else {
        return inputs;
    };
    match super::item_workflow_def(conn, config, item, workflow) {
        Ok(def) if def.inputs.iter().any(|i| i.name == HANDOFF_PR_INPUT) => {
            inputs.insert(HANDOFF_PR_INPUT.to_string(), pr.to_string());
        }
        Ok(_) => {}
        // The launch reports a definition it can't load.
        Err(e) => tracing::warn!(
            "{}: couldn't load {workflow} to see whether it has the {HANDOFF_PR_INPUT} input: {e}",
            item.label()
        ),
    }
    inputs
}

/// The input of a hand-off's workflow that gets the item's PR number (#4076).
pub(super) const HANDOFF_PR_INPUT: &str = "pr_number";

/// What a completed ticket run's review says about merging its PR.
enum ReviewVerdict {
    /// The newest review approved it.
    Approved,
    /// A person accepted the newest review's findings at the review stop (#3853) or the pushback
    /// gate (#3865), which the reasons below also call a review stop.
    Accepted,
    /// Neither. The cause is set when a review stop was approved but can't count.
    NotApproved(Option<String>),
}

/// The verdict of the run's newest review, or of a person at the review stop after it. A run
/// with no `review-pr` run under it can still have an acceptance: its review was reused.
fn review_verdict(conn: &Connection, run_id: &str) -> Result<ReviewVerdict> {
    use crate::workflow::review_acceptance::{acceptance_in_tree, AcceptanceLookup};
    use crate::workflow::review_report::{load_review_report, resolve_review_run};

    let approved = match resolve_review_run(conn, run_id) {
        Ok(review_run) => load_review_report(conn, &review_run)?.approved == Some(true),
        Err(ConductorError::Workflow(_)) => false,
        Err(e) => return Err(e),
    };
    if approved {
        return Ok(ReviewVerdict::Approved);
    }
    Ok(match acceptance_in_tree(conn, run_id)? {
        AcceptanceLookup::Accepted(a) if a.recorded => ReviewVerdict::Accepted,
        AcceptanceLookup::Accepted(_) => ReviewVerdict::NotApproved(Some(
            "the approved review stop was not posted on the PR".to_string(),
        )),
        AcceptanceLookup::NotAccepted { reason, approved } => {
            ReviewVerdict::NotApproved(approved.then_some(reason))
        }
    })
}

/// How an approved item ends, by the `[queue]` rules of its repo (#3920, #4076).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ApprovedEnding {
    /// No rule matches: the queue prepares and merges its PR.
    Merge,
    /// A `[[queue.hold_merge]]` rule matches, with this reason: it is held until a person merges
    /// the PR.
    Hold(String),
    /// A `[[queue.finish_on_approve]]` rule matches: it is handed off, after the rule's workflow
    /// when it has one, and a person merges the PR.
    HandOff {
        reason: String,
        workflow: Option<String>,
    },
    /// The rules can't decide, for the reason given: rules of both lists match, or the matching
    /// rule's workflow doesn't resolve. The item parks as a failed merge.
    Refuse(String),
}

/// How `item`, approved, ends ([`ApprovedEnding`]), by the first `[[queue.hold_merge]]` and the
/// first `[[queue.finish_on_approve]]` rule it matches, read from the `.conductor/pipeline.toml`
/// of its repo's registered checkout. A match in both lists is refused: neither wins silently.
/// So is a `finish_on_approve` workflow that doesn't load from the item's worktree (the
/// checkout without one). An error when the file can't be read or a rule is invalid.
pub(super) fn approved_ending(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> Result<ApprovedEnding> {
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let rules = crate::pipeline::read_queue_rules(std::path::Path::new(&repo.local_path))?;
    if rules.hold_merge.is_empty() && rules.finish_on_approve.is_empty() {
        return Ok(ApprovedEnding::Merge);
    }
    // A ticket row that is gone matches only the rules for any tracker.
    let source_type = super::retry::ticket_source_type(conn, item)?.unwrap_or_default();
    let hold = (rules.hold_merge.iter().enumerate())
        .find(|(_, r)| r.matches(&source_type, &item.base_branch));
    let finish = (rules.finish_on_approve.iter().enumerate())
        .find(|(_, r)| r.matches(&source_type, &item.base_branch));
    Ok(match (hold, finish) {
        (None, None) => ApprovedEnding::Merge,
        (Some((_, rule)), None) => ApprovedEnding::Hold(rule.reason.clone()),
        (Some((h, hold)), Some((f, finish))) => ApprovedEnding::Refuse(format!(
            "`[[queue.hold_merge]]` rule {} (\"{}\") and `[[queue.finish_on_approve]]` rule {} \
             (\"{}\") both match its PR into {}; a PR may match only one of them. Fix \
             .conductor/pipeline.toml, then `conductor queue retry`",
            h + 1,
            hold.reason,
            f + 1,
            finish.reason,
            item.base_branch
        )),
        (None, Some((f, rule))) => match &rule.workflow {
            None => ApprovedEnding::HandOff {
                reason: rule.reason.clone(),
                workflow: None,
            },
            Some(name) => match handoff_workflow_problem(conn, config, item, &repo, name)? {
                None => ApprovedEnding::HandOff {
                    reason: rule.reason.clone(),
                    workflow: Some(name.clone()),
                },
                Some(problem) => ApprovedEnding::Refuse(format!(
                    "`[[queue.finish_on_approve]]` rule {}: its workflow \"{name}\" {problem}. \
                     Fix .conductor/pipeline.toml or add the workflow, then `conductor queue \
                     retry`",
                    f + 1
                )),
            },
        },
    })
}

/// Why the workflow `name` of a `[[queue.finish_on_approve]]` rule doesn't load for `item`, from
/// its worktree, or from `repo`'s checkout when it has none; `None` when it loads.
fn handoff_workflow_problem(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    repo: &Repo,
    name: &str,
) -> Result<Option<String>> {
    let worktree_path = match super::item_worktree(conn, config, item)? {
        Some(wt) => wt.path,
        None => repo.local_path.clone(),
    };
    Ok(
        match crate::workflow::load_def_for_validation(&worktree_path, &repo.local_path, name) {
            Ok(_) => None,
            Err(runkon_flow::dsl::WorkflowLoadError::NotFound(_)) => {
                Some("doesn't exist in the repo or its pipeline base".to_string())
            }
            Err(e) => Some(format!("can't be loaded: {e}")),
        },
    )
}

/// The reason an item parks with when [`approved_ending`] can't read the rules.
pub(super) fn unreadable_merge_holds(e: &ConductorError) -> String {
    format!(
        "couldn't read the merge holds and hand-offs in .conductor/pipeline.toml: {e}; fix them, \
         then `conductor queue retry`"
    )
}

/// Why a PR goes back to `prepare-merge`: a closed set, as code acts on a park's kind. A free value
/// could equal the kind of another park, such as a sign-off's, at the limit of send-backs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendBackKind {
    /// The base conflicts with the PR.
    Conflict,
    /// A suite or check fails on the head the base was merged into.
    FailedAfterBase,
    /// A required check failed, or didn't finish, after a refused merge.
    ChecksFailed,
    /// The PR has commits that weren't prepared.
    HeadMoved,
    /// The PR has no record that it was prepared, or the reason isn't one of these.
    NotPrepared,
    /// The base check of a `prepared` item failed at its build (#4218).
    BaseCheckFailed,
}

impl SendBackKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SendBackKind::Conflict => "conflict",
            SendBackKind::FailedAfterBase => "failed_after_base",
            SendBackKind::ChecksFailed => "checks_failed",
            SendBackKind::HeadMoved => "head_moved",
            SendBackKind::NotPrepared => "not_prepared",
            SendBackKind::BaseCheckFailed => "base_check_failed",
        }
    }

    /// The kind for the `reason` that `prepared-outcome.sh` gives.
    pub(super) fn of_reason(reason: &str) -> Self {
        match reason {
            "conflict" => SendBackKind::Conflict,
            "failed_after_base" => SendBackKind::FailedAfterBase,
            "checks_failed" => SendBackKind::ChecksFailed,
            "head_moved" => SendBackKind::HeadMoved,
            _ => SendBackKind::NotPrepared,
        }
    }
}

/// What sends a PR back to `prepare-merge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrepareAgain {
    pub kind: SendBackKind,
    /// Why, for people and for the next run's agents.
    pub text: String,
    /// The conflicting files.
    pub files: Vec<String>,
    /// The failing suites and checks.
    pub checks: Vec<String>,
}

/// How a `verify-and-merge`, `prepare-merge` or `merge-prepared` run ended, for its item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MergeEnd {
    /// It hasn't ended, or its usage-limit resume is coming (#3492).
    GoesOn,
    /// It completed: the PR merged, or for a `prepare-merge` run, it is prepared.
    Merged,
    /// A `merge-prepared` run completed without merging and sends the PR back to
    /// `prepare-merge` (#4217), for this reason. Nothing failed.
    PrepareAgain(PrepareAgain),
    /// It refused a review posted as a COMMENT: the item parks with this reason and waits for a
    /// person's sign-off.
    NeedsSignOff(String),
    /// A `prepare-merge` run that a verify recipe refused on purpose (#4077), with the recipe's
    /// reason: the item is handed off, as a `[[queue.finish_on_approve]]` rule without a workflow
    /// does, and isn't parked.
    Refused(String),
    /// The item parks with this reason.
    Failed(String),
}

/// How the run `run_id` of `workflow` (`verify-and-merge`, `prepare-merge` or `merge-prepared`)
/// of the item `label`, which is in `class`, ended. Whether a dead engine brings it back is the
/// caller's to say: here it failed.
pub(super) fn merge_end(
    conn: &Connection,
    run_id: &str,
    label: &str,
    workflow: &str,
    class: crate::workflow::RunClass,
) -> MergeEnd {
    use crate::workflow::{failed_step_message, RunClass};

    match class {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => MergeEnd::GoesOn,
        RunClass::Completed if workflow == MERGE_PREPARED_WORKFLOW => {
            match prepare_again(conn, run_id) {
                Ok(Some(again)) => MergeEnd::PrepareAgain(again),
                Ok(None) => MergeEnd::Merged,
                // Asked again at the next poll: a merge must not be taken for one it wasn't.
                Err(e) => {
                    tracing::warn!("{label}: reading how {workflow} run {run_id} ended: {e}");
                    MergeEnd::GoesOn
                }
            }
        }
        RunClass::Completed => MergeEnd::Merged,
        // A verify recipe's refusal (#4077) is a decision, not a failure. Only from
        // `prepare-merge`: a one-run `verify-and-merge` in the merge phase (an item stored before
        // the prepare phase, #4217) can't wait there handed off, since its run's end finishes
        // the phase, so it parks below as before.
        RunClass::Stopped { reason }
            if workflow == PREPARE_WORKFLOW && crate::workflow::refusal_in(&reason).is_some() =>
        {
            MergeEnd::Refused(crate::workflow::refusal_in(&reason).unwrap_or(reason))
        }
        // A refusal stops the run (`FLOW_STOP:`, #3747); a legacy `conductor-stop:` refusal
        // or an error fails it. Both park the item, and the sign-off refusal asks for one.
        RunClass::Failed {
            pending_resume: false,
            reason,
        }
        | RunClass::Stopped { reason } => {
            let refusal = failed_step_message(conn, run_id).unwrap_or(reason);
            if refusal.contains(SIGN_OFF_REFUSAL) && !refusal.starts_with(GATE_REJECTION) {
                MergeEnd::NeedsSignOff(format!(
                    "needs sign-off: the review was posted as a COMMENT; run \
                     `conductor queue approve {label}` to verify and merge"
                ))
            } else if refusal.starts_with("verify-and-merge:")
                || refusal.starts_with(&format!("{workflow}:"))
            {
                MergeEnd::Failed(refusal)
            } else {
                MergeEnd::Failed(format!("{workflow}: {refusal}"))
            }
        }
        RunClass::Cancelled => MergeEnd::Failed(format!("the {workflow} run was cancelled")),
        RunClass::Missing => MergeEnd::Failed(format!("the {workflow} run no longer exists")),
    }
}

/// The one rule for which workflow an item's finish runs (#4217): with a prepare phase,
/// `prepare-merge` until it merges and `merge-prepared` for the merge; without one, the one-run
/// `verify-and-merge`.
pub(super) fn finish_workflow(prepares: bool, merging: bool) -> &'static str {
    match (prepares, merging) {
        (true, true) => MERGE_PREPARED_WORKFLOW,
        (true, false) => PREPARE_WORKFLOW,
        (false, _) => MERGE_WORKFLOW,
    }
}

/// `+status`: the unary `+` keeps SQLite off the status index, which would read every completed
/// step in the database (#4339).
const PREPARE_AGAIN_SQL: &str = "SELECT markers_out, structured_output FROM workflow_run_steps \
     WHERE workflow_run_id = :run AND step_name = :step AND +status = 'completed' \
     ORDER BY position DESC, datetime(started_at) DESC, id DESC LIMIT 1";

/// Why the completed `merge-prepared` run `run_id` sends its PR back to `prepare-merge`: its
/// last [`PREPARED_OUTCOME_STEP`] completed with [`PREPARE_AGAIN_MARKER`], or said
/// `prepare_again: "true"` in its output. `None` when it merged.
pub(super) fn prepare_again(conn: &Connection, run_id: &str) -> Result<Option<PrepareAgain>> {
    let step: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            PREPARE_AGAIN_SQL,
            named_params! { ":run": run_id, ":step": PREPARED_OUTCOME_STEP },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((markers, output)) = step else {
        return Ok(None);
    };
    // A step that wrote nothing is a plain merge, but one whose output can't be read is not: it
    // may have asked to prepare again, so the caller leaves the item as it is.
    let unreadable = |what: &str, e: serde_json::Error| {
        ConductorError::Workflow(format!(
            "{PREPARED_OUTCOME_STEP} of run {run_id} has unreadable {what}: {e}"
        ))
    };
    let marked = match markers.as_deref().filter(|m| !m.trim().is_empty()) {
        Some(m) => serde_json::from_str::<Vec<String>>(m)
            .map_err(|e| unreadable("markers", e))?
            .iter()
            .any(|x| x == PREPARE_AGAIN_MARKER),
        None => false,
    };
    let output: serde_json::Value = match output.as_deref().filter(|o| !o.trim().is_empty()) {
        Some(o) => serde_json::from_str(o).map_err(|e| unreadable("output", e))?,
        None => serde_json::Value::default(),
    };
    let field = |key: &str| {
        output
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    if !marked && field("prepare_again").as_deref() != Some("true") {
        return Ok(None);
    }
    let reason = field("reason").unwrap_or_else(|| SendBackKind::NotPrepared.as_str().to_string());
    let checks = field("checks");
    let files = field("files");
    let text = sent_back_text(&reason, checks.as_deref(), files.as_deref());
    // The scripts join both with `, `.
    let list = |joined: Option<String>| -> Vec<String> {
        joined
            .iter()
            .flat_map(|j| j.split(", "))
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
            .collect()
    };
    Ok(Some(PrepareAgain {
        kind: SendBackKind::of_reason(&reason),
        text,
        files: list(files),
        checks: list(checks),
    }))
}

/// The text of a send-back record: `merge-prepared sent it back to prepare-merge: <reason>`, then
/// ` (failing: <checks>)` and ` (files: <files>)` when there are any. The only place that writes
/// it; [`sent_back_reason`] reads it back.
pub(super) fn sent_back_text(reason: &str, checks: Option<&str>, files: Option<&str>) -> String {
    let mut text =
        format!("{MERGE_PREPARED_WORKFLOW} sent it back to {PREPARE_WORKFLOW}: {reason}");
    if let Some(checks) = checks {
        text.push_str(&format!(" (failing: {checks})"));
    }
    if let Some(files) = files {
        text.push_str(&format!(" (files: {files})"));
    }
    text
}

/// The reason word of a [`sent_back_text`], as a [`SendBackKind`]; `NotPrepared` when `text` isn't
/// one.
pub(super) fn sent_back_reason(text: &str) -> SendBackKind {
    text.strip_prefix(&format!(
        "{MERGE_PREPARED_WORKFLOW} sent it back to {PREPARE_WORKFLOW}: "
    ))
    .and_then(|reason| reason.split_whitespace().next())
    .map_or(SendBackKind::NotPrepared, SendBackKind::of_reason)
}

/// The value of [`SENT_BACK_INPUT`] for `item`: a JSON array of `{from, at, kind, text, files,
/// checks}`, oldest first. The ones before a person's retry are in it too, although they no longer
/// count towards the limit. `None` when it was never sent back.
fn sent_back_input(item: &QueueItem) -> Option<String> {
    if item.send_backs.is_empty() {
        return None;
    }
    let records: Vec<serde_json::Value> = item
        .send_backs
        .iter()
        .map(|b| {
            serde_json::json!({
                "from": b.from,
                "at": b.at,
                "kind": b.kind,
                "text": b.text,
                "files": b.files,
                "checks": b.checks,
            })
        })
        .collect();
    Some(serde_json::Value::from(records).to_string())
}

/// The inputs of `item`'s `workflow` run besides its ticket: a person's sign-off, and that the
/// run may ask for one at its own gate, when the workflow declares that input. `workflow` is
/// `prepare-merge`, whose gates ask for the sign-off (#4217), or the one-run `verify-and-merge`
/// of a repo without the split. A `prepare-merge` that runs again is told why
/// ([`SENT_BACK_INPUT`], #4351).
pub(super) fn merge_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    workflow: &str,
) -> HashMap<String, String> {
    let mut inputs = HashMap::new();
    if item.sign_off == Some(SignOff::Given) {
        inputs.insert("sign_off".to_string(), "true".to_string());
    }
    match super::item_workflow_def(conn, config, item, workflow) {
        Ok(def) => {
            let declares = |name: &str| def.inputs.iter().any(|i| i.name == name);
            if declares(ASK_SIGN_OFF_INPUT) {
                inputs.insert(ASK_SIGN_OFF_INPUT.to_string(), "true".to_string());
            }
            if workflow == PREPARE_WORKFLOW && declares(SENT_BACK_INPUT) {
                if let Some(records) = sent_back_input(item) {
                    inputs.insert(SENT_BACK_INPUT.to_string(), records);
                }
            }
        }
        // The launch reports a definition it can't load. Without the inputs, a withheld review is
        // only refused as before, and the run isn't told why it runs again.
        Err(e) => tracing::warn!(
            "{}: couldn't load {workflow} to see whether it has the {ASK_SIGN_OFF_INPUT} and \
             {SENT_BACK_INPUT} inputs: {e}",
            item.label()
        ),
    }
    inputs
}

/// The input of `prepare-merge` and `verify-and-merge` that has the run fix the PR from a
/// rejected person gate's note before its checks (#4251).
pub(super) const PERSON_NOTE_INPUT: &str = "person_note";

/// The input that carries that gate's prompt: the criterion and what was tried.
pub(super) const NOTE_PROMPT_INPUT: &str = "note_prompt";

/// Add the inputs of a `queue retry --fix-from-note` (#4251) to `inputs` of `item`'s `workflow`
/// run: the note and the prompt of the gate that was rejected, read from the run the retry
/// recorded. Nothing for an item without that retry.
///
/// An error, which parks the item again, when the workflow has no [`PERSON_NOTE_INPUT`] (a
/// pipeline base before it) or the gate's note can't be found: a plain merge again would stop at
/// the same gate.
pub(super) fn note_fix_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    workflow: &str,
    inputs: &mut HashMap<String, String>,
) -> Result<()> {
    let Some(fix) = &item.fix_from_note else {
        return Ok(());
    };
    let def = super::item_workflow_def(conn, config, item, workflow)?;
    if !def.inputs.iter().any(|i| i.name == PERSON_NOTE_INPUT) {
        return Err(ConductorError::InvalidInput(format!(
            "{workflow} has no {PERSON_NOTE_INPUT} input, so it can't fix the PR from the \
             gate's note; update the pipeline base, or fix the PR by hand and retry with \
             merge_again"
        )));
    }
    let gate = super::retry::gate_note_in(conn, &fix.run_id)?.ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "the note of the rejected {} gate in run {} is gone, so there is nothing to fix \
             from; retry with merge_again",
            super::retry::NOTE_GATE,
            fix.run_id
        ))
    })?;
    inputs.insert(PERSON_NOTE_INPUT.to_string(), gate.note);
    inputs.insert(NOTE_PROMPT_INPUT.to_string(), gate.prompt);
    Ok(())
}

/// The input of `prepare-merge` and `verify-and-merge` that has the run continue a fix after a
/// failed verification that the item's last merge run committed and didn't push (#4766).
pub(super) const CONTINUE_FIX_INPUT: &str = "continue_fix";

/// Add [`CONTINUE_FIX_INPUT`] to `inputs` of `item`'s `workflow` run when its last merge run
/// recorded a fix it didn't push and the worktree is still exactly that fix on top of the PR head
/// ([`super::interrupted_fix`]): the merge again that `queue retry` recommends then continues it.
/// Nothing for a retry that fixes from a note, or when the fix can't be continued: the run's
/// check-pr-ready refuses the branch, naming its commits. A workflow without the input (an older
/// pipeline base) gets nothing either, with a warning, and refuses the same way. Runs git only for
/// an item with such a recorded fix; the runner's thread calls it, never the TUI's.
pub(super) fn continue_fix_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    workflow: &str,
    inputs: &mut HashMap<String, String>,
) -> Result<()> {
    use super::interrupted_fix::{continue_fix_input, fix_state, FixState};
    if item.fix_from_note.is_some() {
        return Ok(());
    }
    let Some(root) = super::interrupted_fix::launch_tree_root(conn, item, workflow)? else {
        return Ok(());
    };
    let Some(fix) = super::interrupted_fix::recorded_fix(conn, &root)? else {
        return Ok(());
    };
    let Some(worktree) = super::item_worktree(conn, config, item)? else {
        return Ok(());
    };
    let Some(FixState::Continuable { .. }) = fix_state(Path::new(&worktree.path), &fix) else {
        return Ok(());
    };
    let def = super::item_workflow_def(conn, config, item, workflow)?;
    if !def.inputs.iter().any(|i| i.name == CONTINUE_FIX_INPUT) {
        tracing::warn!(
            "{}: {workflow} has no {CONTINUE_FIX_INPUT} input, so it can't continue the fix that \
             run {} committed and didn't push; update the pipeline base, or push the fix by hand",
            item.label(),
            fix.run_id
        );
        return Ok(());
    }
    inputs.insert(CONTINUE_FIX_INPUT.to_string(), continue_fix_input(&fix));
    Ok(())
}

/// The inputs of `item`'s ticket run besides its ticket: [`MERGE_BASE_INPUT`] when its repo has
/// `start_during_merges` on and the run's workflow declares that input (#4188). A workflow
/// without it (an older pipeline base) starts as before.
pub(super) fn run_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> HashMap<String, String> {
    let mut inputs = HashMap::new();
    if !config.start_during_merges(&item.repo_slug) {
        return inputs;
    }
    match super::item_workflow_def(conn, config, item, &item.workflow) {
        Ok(def) if def.inputs.iter().any(|i| i.name == MERGE_BASE_INPUT) => {
            inputs.insert(MERGE_BASE_INPUT.to_string(), "true".to_string());
        }
        Ok(_) => {}
        // The launch reports a definition it can't load. Without the input, the run verifies on
        // the base its worktree was cut from.
        Err(e) => tracing::warn!(
            "{}: couldn't load {} to see whether it has the {MERGE_BASE_INPUT} input: {e}",
            item.label(),
            item.workflow
        ),
    }
    inputs
}

/// Whether waiting could fix a start failure: a busy database, a `git` or `gh` hiccup, an I/O
/// error. A missing workflow, checkout or repo, or invalid input, can't be fixed by trying
/// again.
pub(super) fn start_failure_is_transient(e: &ConductorError) -> bool {
    use std::io::ErrorKind;
    match e {
        ConductorError::Database(_) | ConductorError::GhCli(_) | ConductorError::Git(_) => true,
        ConductorError::Io(io) => {
            !matches!(io.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
        }
        _ => false,
    }
}

/// Until when a usage refusal holds launches: the window's reset, or [`DEFAULT_HOLD_SECS`] when
/// that isn't known.
pub(super) fn held_until(refused: &AdmissionDecision, now: DateTime<Utc>) -> DateTime<Utc> {
    crate::usage::waiter::refusal_reset(refused, now)
        .unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_HOLD_SECS))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_prepared_outcome_step_is_looked_up_by_run() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::assert_steps_looked_up_by_run(&conn, super::PREPARE_AGAIN_SQL);
    }

    #[test]
    fn poll_until_checks_once_returns_the_found_value_and_gives_up_at_the_limit() {
        use std::time::Duration;
        let zero = Duration::ZERO;
        let mut calls = 0;
        let none = super::poll_until(zero, zero, || {
            calls += 1;
            Ok(None::<u32>)
        })
        .unwrap();
        assert_eq!((none, calls), (None, 1), "looks once even with no time");

        let mut calls = 0;
        let found = super::poll_until(Duration::from_secs(5), zero, || {
            calls += 1;
            Ok((calls == 3).then_some(calls))
        })
        .unwrap();
        assert_eq!(found, Some(3));

        let err = super::poll_until(Duration::from_secs(5), zero, || {
            Err::<Option<u32>, _>(crate::error::ConductorError::Service("boom".into()))
        });
        assert!(err.is_err(), "an error ends the wait");
    }

    #[test]
    fn a_status_is_held_by_its_live_runner_only() {
        let status = super::RunnerStatus {
            running: true,
            pid: Some(7),
            ..Default::default()
        };
        assert!(status.held_by(7));
        assert!(!status.held_by(8));
        let stopped = super::RunnerStatus {
            running: false,
            ..status
        };
        assert!(!stopped.held_by(7));
    }
}
