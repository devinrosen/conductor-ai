//! The milestone queue runner (#3495, part 2 of #3146; the merge lane is part 3, #3496).
//!
//! One detached process per machine starts the queue's `ready` items, watches their runs
//! through the database and moves each item along: `running` -> `gated` while a human gate
//! waits (which frees the slot) -> `approved` when the run completes with an approved
//! review, or `parked` with a reason when the run failed, was cancelled or never got an
//! approved review (#3497). A run that found its ticket already fixed on the base parks the
//! item as already fixed instead, for a person to confirm and close (#3891). A person's approval at `iterate-pr`'s review stop counts as an
//! approved review for the findings it showed, and so does one at its pushback gate (#3853,
//! #3865, [`crate::workflow::review_acceptance`]);
//! `verify-and-merge` checks it again against the PR. A park is announced (`queue.item_parked`, which names the failing
//! step and the dependents parked with it), and every tick re-derives which queued items
//! depend on a parked one ([`super::parking::reconcile_parked`]) so they wait too while
//! independent items keep starting. `conductor queue retry` re-queues a parked item; with
//! `--from-step` the runner resumes its run from that step, through the same admission check
//! and `max_concurrent` as a start. A usage-limit failure is not a failure: the item stays
//! `running` while the #3492 waiter (or its hand-off to the resume) is pending. When nothing is
//! left to run, `queue.empty` fires once.
//!
//! A start that fails before its run exists (admission, worktree, launch) parks the item: at
//! once when the failure is permanent (a missing workflow or checkout), after
//! [`MAX_START_FAILURES`] consecutive transient failures otherwise. Either way the runner
//! moves on to the next ready item (#3533). A merge that can't start parks by the same rule.
//!
//! A run whose gate a person answered needs a slot again ([`super::slots`], #3801). The answer
//! itself takes a free one; otherwise the item stays `gated`, the engine holds the run, and
//! each tick gives free slots to the held items, first answered first, before it starts
//! anything. A start claims its slot only after the worktree exists, so an answer that came
//! meanwhile wins and the item stays `ready`.
//!
//! A `ready` item is not started while another item with the same repo and base branch is
//! `approved` or `merging` ([`readiness::merge_ahead`], #3806): its worktree would be cut from
//! a base that lacks that PR. Items for another repo or base still start, and a merge that
//! parks stops holding the others.
//!
//! The merge lane takes an `approved` item to `merging` by launching `verify-and-merge` on
//! its PR, one item at a time machine-wide so each merge sees the previous one's base, and
//! outside `max_concurrent`. A merge that waits for a person at a gate lets others pass, and
//! continues after the answer when no other one runs ([`super::lane`], #3855). A completed merge run makes the item `merged`, which the same
//! tick's readiness pass turns into `ready` dependents. A failed run parks the item with
//! the run's one-line refusal and a `queue.item_parked` notification.
//!
//! A PR that changes the review pipeline has its review posted as a COMMENT, and a person must
//! sign it off. `verify-and-merge` asks that at its own gate when the runner passes
//! `ask_sign_off=true`, which it does when the workflow declares the input (#3846). An older
//! `verify-and-merge` refuses instead, saying a person must approve: that parks the item for
//! sign-off, which [`super::approve_item`] records and the next merge launch passes on as
//! `sign_off=true`.
//!
//! A repo can say which PRs a person merges, not the queue (`[[queue.hold_merge]]` in its
//! `.conductor/pipeline.toml`, read from the registered checkout, #3920). An item whose run
//! completes with an approved review and matches a rule is parked as held
//! ([`super::ParkKind::Held`]) instead of going to `approved`, and an `approved` item that
//! matches is held before its merge launches: no `verify-and-merge` run starts and nothing is
//! pushed. A held item needs no person and sends no notification; its dependents stay
//! `pending` until its PR merges. [`adopt_outside_merges`] then marks it `merged`, or, when
//! the PR was closed without merging, parks it as a failed merge, which notifies and parks
//! its dependents. A rule that can't be read parks the item as a failed merge.
//!
//! The runner's identity is the single `queue_runner` row: its PID and heartbeat (one runner
//! at a time, [`claim`]), a stop request (`conductor queue stop`), the admission hold that a
//! usage-window refusal sets, and the last tick's error. Everything about the items lives in
//! `queue_items`, so a runner that dies is replaced by `conductor queue run` and re-attaches
//! to the runs already started instead of starting them again: an item is marked `running`
//! (with its worktree) *before* its run is launched, and an item with no recorded run is
//! matched to the run started in its worktree ([`attach_unrecorded_run`]).
//!
//! A run whose engine died (a reboot, a crash) is claimed and resumed ([`recover_runs`],
//! #3855), also when it died at a gate: the resumed engine asks again at a new one.
//!
//! An item that `queue retry --after` made wait for another item is retried once that item is
//! done, or failed again when it can't be ([`super::after::release_waits`], #3877). A
//! being-fixed mark that ran out is cleared and the item announced again
//! ([`super::after::expire_fixing_marks`]).
//!
//! An item whose merge is held after another (`queue hold --after`, #3933) keeps its state, and
//! its ticket run goes on; the merge lane skips it while it holds. Each tick, right after the
//! `retry --after` waits, [`super::hold::release_holds`] clears a hold whose other item is done
//! and ends one whose other item failed, needs a person or left the queue: the held item is
//! parked as a failed merge with that reason once it is `approved`.
//!
//! Before it starts new tickets, the runner checks that each is ready ([`super::check`], #3872):
//! one `qualify-ticket-comment` run at a time, only while no queue run or merge is in flight and
//! through usage admission. No ready item starts, no merge launches and no answered run gets a
//! slot while a check is due or in flight; a ticket that isn't ready is parked as not ready, and
//! the held tickets are announced together once every check is done.
//!
//! After a merge into a base that the runner sees (its own `verify-and-merge` completing, or an
//! adopted outside merge), each other `approved` item on that base gets a base check before its
//! turn ([`super::base_check`], #3934): the new base is merged into its PR branch, built and
//! pushed, or the item is parked with the conflict or the compiler errors. The checks run one at
//! a time on a thread, take no slot and no usage admission, start only while no merge uses the
//! lane, and hold it while they run; the base's next merge waits for its checks.
//!
//! A queue pause (`conductor queue pause`, [`super::pause`], #4040) keeps the runner up: each
//! tick still records the runs that end, resumes dead engines, gives answered runs a slot and
//! runs the base checks after a merge, but starts no ticket check and no ticket run, and no merge
//! unless the pause lets merges finish. It lives outside the runner row, so it outlasts a restart.
//!
//! The side effects (admission, worktree, launch, GitHub, the clock) sit behind [`QueueHost`]
//! so the tick is driven in tests with a fake host over an in-memory database.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::already_fixed::AlreadyFixed;
use super::base_check;
use super::follow_up::{FollowUps, PendingCheck};
use super::lane::{claim_merge, Lane, Lanes};
use super::parking::reconcile_parked;
use super::pause::{clear_expired, read_pause_at, QueuePause};
use super::person::{park_notice_kind, person_request};
use super::slots::{claim_slot, grant_slots, held_answer, mark_gated};
use super::{
    clear_run, item_left_to_run, list_items, park_item, readiness, set_merge_run, set_pr_number,
    set_resume_from_step, set_run, set_state, set_worktree, worktree_branch, MergeLookup, ParkKind,
    ParkedFrom, QueueItem, QueueState, SignOff, MERGE_HOLD_PREFIX,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::usage::admission::AdmissionDecision;
use crate::usage::parse_time;
use crate::waits::PersonRequestKind;
use crate::workflow::manager::lease::ExpiredLeases;
use crate::workflow::manager::takeover::{
    claim_dead_run, failed_by_dead_engine, looks_dead, Takeover,
};
use crate::worktree::{Worktree, WorktreeCreateOptions, WorktreeManager, WorktreeStatus};

/// The fewest seconds without a heartbeat after which a runner counts as dead.
const MIN_STALE_SECS: u64 = 60;
/// How long, in time the machine is awake, the heartbeat of a runner whose process is alive
/// must stay old before a waiter (a held run, `queue wait`) gives up on it. One old heartbeat
/// proves nothing: every heartbeat is old right after the machine wakes from sleep (see #3504
/// and #3551 for the same trap with leases).
pub(crate) const SILENT_RUNNER_GRACE: Duration = Duration::from_secs(60);
/// How often the runner re-evaluates which `pending` items became `ready` (each evaluation
/// asks GitHub), unless a run just ended.
pub const READINESS_EVERY: Duration = Duration::from_secs(60);
/// How long starts are held after an admission refusal that names no reset time.
pub(super) const DEFAULT_HOLD_SECS: i64 = 15 * 60;
/// How long an item marked `running` may have no run before the runner decides its launch
/// never happened: the launched process reports its run only after it started.
pub(super) const UNRECORDED_RUN_GRACE_SECS: i64 = 60;
/// How long a `gated` item whose run was resumed stays `gated` while its gate isn't open again.
/// As `running` it would take a slot for those seconds. Longer than the claim's grace lease.
const REOPEN_GATE_SECS: i64 = 120;

/// The workflow the merge lane runs on an approved item's PR.
pub const MERGE_WORKFLOW: &str = "verify-and-merge";
/// The phrase `check-pr-ready.sh` puts in its refusal of a COMMENT review ("review pipeline
/// changed; a person must approve ..."). A merge run that fails with it parks the item for
/// sign-off instead of as a plain refusal; `test-verify-and-merge.sh` asserts the script
/// still says it. The queue only meets it in a repo whose `verify-and-merge`, or its scripts,
/// are too old for the `ask_sign_off` input (a pipeline base before 0.31.0).
pub const SIGN_OFF_REFUSAL: &str = "a person must approve";
/// The input that makes `verify-and-merge` ask for the sign-off at its gate (#3846). An unknown
/// input fails a launch, so it is passed only to a definition that declares it.
pub(super) const ASK_SIGN_OFF_INPUT: &str = "ask_sign_off";

/// How `verify-and-merge`'s refusal starts when a person rejected its gate
/// (`record-gate-answer.sh`, #3778). The person's note follows, and may contain
/// [`SIGN_OFF_REFUSAL`] without asking for a sign-off.
const GATE_REJECTION: &str = "not merged: rejected at ";

/// What [`QueueHost::launch`] starts.
#[derive(Debug, Clone)]
pub struct LaunchRequest<'a> {
    pub item: &'a QueueItem,
    /// The workflow to run: the item's own, or [`MERGE_WORKFLOW`].
    pub workflow: &'a str,
    /// Inputs besides `ticket_id`, which every launch passes.
    pub inputs: HashMap<String, String>,
}

/// What a `queue.item_parked` notification says about one park.
#[derive(Debug, Clone)]
pub struct ParkNotice<'a> {
    pub reason: &'a str,
    /// What the parked item asks of a person, from its person request (#3928): `Failed`,
    /// `MergeSignOff` (it waits for `queue approve`) or `AlreadyFixed` (its run found the
    /// ticket already fixed, #3891: a person confirms, nothing failed).
    pub kind: PersonRequestKind,
    /// The run that failed: the ticket run or the `verify-and-merge` run.
    pub run_id: Option<&'a str>,
    /// The step the run failed at, when known.
    pub failed_step: Option<&'a str>,
    /// `<repo>#<n>` of the items parked with this one because they depend on it.
    pub dependents: &'a [String],
}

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
    /// The usage admission check for starting `workflow` (the item's own, or the merge
    /// lane's) for `item`. A refusal is `Err(ConductorError::UsageAdmissionRefused)`.
    fn admit(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        workflow: &str,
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
    /// Start the requested workflow in its own process and return the run's id.
    fn launch(
        &self,
        conn: &Connection,
        config: &Config,
        request: &LaunchRequest<'_>,
        repo: &Repo,
        worktree: &Worktree,
        admitted: &AdmissionDecision,
    ) -> Result<String>;
    /// The usage admission check for resuming `run`, the ticket run of `item`, from a step.
    /// `None` when the run needs none (it has no agent step left to run). A refusal is
    /// `Err(ConductorError::UsageAdmissionRefused)`.
    fn admit_resume(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        run: &crate::workflow::ConductorWorkflowRun,
    ) -> Result<Option<AdmissionDecision>>;
    /// Resume the failed run `run_id` in its own process, from step `from_step` or, without
    /// one, where it stopped.
    fn resume(
        &self,
        conn: &Connection,
        config: &Config,
        run_id: &str,
        from_step: Option<&str>,
        admitted: Option<&AdmissionDecision>,
    ) -> Result<()>;
    /// Tell a person that `item` was parked (see [`ParkNotice`]). Best effort: a failure to
    /// notify never stops the runner.
    fn notify_parked(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        notice: &ParkNotice<'_>,
    );
    /// Tell a person that the queue has nothing left to run. Best effort.
    fn notify_queue_empty(&self, conn: &Connection, config: &Config, summary: &QueueEmptySummary);
    /// The PR number for `branch`, when GitHub can say.
    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64>;
    /// The fingerprint ([`super::check::fingerprint`]) of `item`'s ticket as its tracker has it
    /// now, without the check's own comment and labels (#3872), and of the repo's rules file at
    /// `origin/<the item's base branch>` (#4011).
    fn ticket_fingerprint(
        &self,
        conn: &Connection,
        repo: &Repo,
        item: &QueueItem,
    ) -> Result<String>;
    /// Start [`super::check::CHECK_WORKFLOW`] on `item`'s ticket in its own process, from the
    /// repo's checkout and with no worktree, and return the run's id (#3872). `inputs` are the
    /// check's inputs besides `ticket_id`: [`super::check::BLOCKERS_INPUT`] (#3921) and
    /// [`super::check::BASE_BRANCH_INPUT`] (#4011), each when the workflow declares it.
    fn launch_check(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        repo: &Repo,
        admitted: &AdmissionDecision,
        inputs: &HashMap<String, String>,
    ) -> Result<String>;
    /// Tell a person about every ticket the check holds as not ready, in one message
    /// (`queue.items_not_ready`), deduped on `dedup_key`. Best effort.
    fn notify_not_ready(
        &self,
        conn: &Connection,
        config: &Config,
        held: &[QueueItem],
        dedup_key: &str,
    );
    /// Merge the freshly fetched base into `item`'s worktree, before a run retry that waited
    /// for another item to merge (#3877).
    fn sync_worktree_base(
        &self,
        _conn: &Connection,
        _config: &Config,
        item: &QueueItem,
        worktree: &Worktree,
    ) -> Result<()> {
        super::after::merge_remote_base(item, worktree)
    }
    /// Start the base check of the `approved` `item` in its `worktree` after a merge into its
    /// base (#3934): merge the new `origin/<base>` in, build it and push it. It runs on its own
    /// thread and is polled by the runner; it makes no agent call.
    fn start_base_check(
        &self,
        _conn: &Connection,
        _config: &Config,
        item: &QueueItem,
        worktree: &Worktree,
    ) -> Result<Box<dyn PendingCheck>> {
        Ok(Box::new(base_check::ThreadCheck::spawn(item, worktree)?))
    }
    /// Fetch `origin` and fast-forward `repo`'s checkout to `origin/<default branch>` before a
    /// ready check runs from it, so the check loads the pipeline base `origin` pins (#3979).
    /// Returns warnings only: a dirty, diverged or unreachable checkout never stops the check.
    fn sync_checkout(&self, _conn: &Connection, _config: &Config, repo: &Repo) -> Vec<String> {
        match crate::worktree::sync_checkout_to_origin(&repo.local_path, &repo.default_branch) {
            Ok(warnings) => warnings,
            Err(e) => vec![format!("couldn't bring it up to date with origin: {e}")],
        }
    }
    /// Fetch `branch`, an item's base, from `origin` before its ticket's fingerprint is read, so
    /// a change to the repo's rules file there is seen (#4011). Returns a warning when the fetch
    /// failed: the fingerprint then uses the last fetched `origin/<branch>`.
    fn fetch_base(&self, repo: &Repo, branch: &str) -> Option<String> {
        crate::worktree::fetch_base_branch(&repo.local_path, branch)
    }
}

/// The worktree for `item`, created from the freshly fetched `origin/<base>`, so a
/// blocker's merge into the base is always in it, even when the local base branch is
/// stale or checked out in another worktree. A failed fetch is an error. An active
/// worktree with the ticket's name (from an earlier attempt) is reused.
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
// The runner row
// ---------------------------------------------------------------------------------------

/// The `queue_runner` row and whether its process is live, as `queue status` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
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
    // any usage refusal. A refused merge also holds merges, but only in the runner's memory,
    // so this row doesn't show it (#3875). A plain comment: the API schema is unchanged.
    pub admission_hold_until: Option<String>,
    pub admission_message: Option<String>,
    pub last_error: Option<String>,
    /// The queue pause in force (`conductor queue pause`, #4040), `null` when the queue isn't
    /// paused. Kept apart from the runner's claim: it holds with no runner running and outlasts
    /// `queue stop` + `queue run`. While it is in force the runner starts no ticket run and no
    /// ticket check, and no merge unless `let_merges_finish` is set; runs in flight go on.
    pub pause: Option<QueuePause>,
}

pub(super) fn read_row(conn: &Connection) -> Result<RunnerStatus> {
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
                    pause: None,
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
    row.pause = read_pause_at(conn, now)?;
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
/// racing to start can't both win. Clears a pending stop request, the last error and the
/// usage hold, so the next launch is checked again.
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
             build = :build, stop_requested_at = NULL, last_error = NULL, \
             admission_hold_until = NULL, admission_message = NULL WHERE id = 1",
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

/// Clear the usage hold, so the next launch of either kind is checked again (`queue run` does
/// this, on a live runner or through [`claim`]). It forces nothing: the check still decides.
/// Returns whether a hold was set. A live runner drops its in-memory merge hold when it sees
/// the row's hold gone ([`RunnerState::merge_held`]).
pub fn clear_holds(conn: &Connection) -> Result<bool> {
    let n = conn.execute(
        "UPDATE queue_runner SET admission_hold_until = NULL, admission_message = NULL \
         WHERE id = 1 AND admission_hold_until IS NOT NULL",
        [],
    )?;
    Ok(n > 0)
}

fn set_hold(conn: &Connection, until: Option<&str>, message: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE queue_runner SET admission_hold_until = :u, admission_message = :m WHERE id = 1",
        named_params! { ":u": until, ":m": message },
    )?;
    Ok(())
}

/// What a usage refusal holds (#3875). A refused ticket run holds only ticket runs; a refused
/// merge holds merges and ticket runs, since a ticket run is bigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HoldKind {
    /// A ticket run's start, or a `queue retry --from-step` resume.
    Run,
    /// A `verify-and-merge` launch.
    Merge,
}

/// A refused merge's hold, in the runner's memory only. `row_until` is the run hold the
/// refusal wrote to the row: the merge hold lasts only while the row still says that, so an
/// admitted ticket run, `queue run` or a later run hold ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MergeHold {
    until: DateTime<Utc>,
    row_until: String,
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
    /// When the runner last asked whether a merge-parked item's PR merged outside the queue
    /// ([`adopt_outside_merges`], #3880).
    last_outside_merge: Option<DateTime<Utc>>,
    /// Whether the previous tick left something to run; `None` before the first tick, so a
    /// runner started on an idle queue says nothing.
    was_busy: Option<bool>,
    /// Consecutive transient failures to start a `ready` item's run or an `approved` item's
    /// merge, per item id, in memory (a restart resets them).
    start_failures: HashMap<String, u32>,
    /// Claims of an item's dead run since it was last seen live, per item id.
    recoveries: HashMap<String, u32>,
    /// When a `gated` item's dead run was claimed, per item id ([`REOPEN_GATE_SECS`]).
    reopening: HashMap<String, DateTime<Utc>>,
    /// A refused merge's hold (#3875). In memory: it ends when the runner restarts.
    merge_hold: Option<MergeHold>,
    /// The base checks after a merge, pending and in flight, per lane (#3934). In memory: a
    /// restart drops them, and `verify-and-merge` still brings the base in at an item's turn.
    pub(super) follow_ups: FollowUps,
    /// When each held (not ready) item's ticket was last re-read for a change, and its
    /// `synced_at` then (#3872).
    pub(super) held_refreshed: HashMap<String, (DateTime<Utc>, Option<String>)>,
    /// When a due check's ticket was last re-read while usage held its run, per item id, so a
    /// hold doesn't spawn `gh` on every tick (#3872).
    pub(super) check_read_during_hold: HashMap<String, DateTime<Utc>>,
    /// The dedup key of the held tickets last announced, so a tick doesn't announce them again.
    pub(super) not_ready_announced: Option<String>,
    /// When each repo's checkout was last brought up to date before a ready check, per repo id,
    /// so the checks of one tick fetch once ([`super::check::CHECKOUT_SYNC_EVERY`], #3979).
    pub(super) checkout_synced: HashMap<String, DateTime<Utc>>,
    /// When each base branch was last fetched before a fingerprint read, per (repo id, branch),
    /// at most once per [`super::check::CHECKOUT_SYNC_EVERY`] (#4011).
    pub(super) base_fetched: HashMap<(String, String), DateTime<Utc>>,
    /// The repos (ids) whose ready check was logged as lacking the `queue_blockers` input, so
    /// the runner says so once per repo (#3979).
    pub(super) blockers_input_missing_logged: HashSet<String>,
    /// Whether the last tick found the queue paused, so the runner logs a pause once when it
    /// begins and once when it ends (#4040).
    paused: bool,
}

/// Consecutive transient start failures after which an item is parked: about 50 s at the
/// default 10 s poll.
pub(super) const MAX_START_FAILURES: u32 = 5;

impl RunnerState {
    /// Why `item_id` has to be parked after a failed start, or `None` to try again at the next
    /// tick. A failure that can't be fixed by waiting parks at once; a transient one is
    /// counted and parks at the [`MAX_START_FAILURES`]th in a row. `what` opens the reason.
    fn park_reason(
        &mut self,
        item_id: &str,
        what: &str,
        message: &str,
        transient: bool,
    ) -> Option<String> {
        if !transient {
            return Some(format!("{what}: {message}"));
        }
        let n = self.start_failures.entry(item_id.to_string()).or_insert(0);
        *n += 1;
        (*n >= MAX_START_FAILURES)
            .then(|| format!("{what} after {MAX_START_FAILURES} attempts: {message}"))
    }

    /// Handle a failed start of `item`, a run's or a merge's: once [`Self::park_reason`] gives
    /// a reason, `park` it with that; until then, note the error and leave it for the next tick.
    fn park_failed_start(
        &mut self,
        report: &mut TickReport,
        item: &QueueItem,
        what: &str,
        message: String,
        transient: bool,
        park: impl FnOnce(&str) -> Result<()>,
    ) {
        let Some(reason) = self.park_reason(&item.id, what, &message, transient) else {
            note_error(report, message);
            return;
        };
        match park(&reason) {
            Ok(()) => {
                self.start_failures.remove(&item.id);
                report.moved.push(item.id.clone());
            }
            Err(e) => note_error(
                report,
                format!("recording that {} failed ({reason}): {e}", item.label()),
            ),
        }
    }

    /// Does the `gated` item `item_id` still wait for its resumed run to open its gate again?
    fn is_reopening(&self, item_id: &str, now: DateTime<Utc>) -> bool {
        self.reopening
            .get(item_id)
            .is_some_and(|since| (now - *since).num_seconds() < REOPEN_GATE_SECS)
    }

    #[cfg(test)]
    pub(super) fn start_failures_is_empty(&self) -> bool {
        self.start_failures.is_empty()
    }

    /// When a refused merge holds merges until, if it still does.
    #[cfg(test)]
    pub(super) fn merge_hold_until(&self) -> Option<DateTime<Utc>> {
        self.merge_hold.as_ref().map(|h| h.until)
    }

    /// True while a refused merge holds merges. The hold is dropped once the row's run hold no
    /// longer matches the one the refusal wrote: `queue run` cleared it, or a ticket run was
    /// admitted since.
    fn merge_held(&mut self, conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
        let Some(hold) = &self.merge_hold else {
            return Ok(false);
        };
        if read_row(conn)?.admission_hold_until.as_deref() != Some(hold.row_until.as_str()) {
            self.merge_hold = None;
            return Ok(false);
        }
        Ok(hold.until > now)
    }

    /// Hold `kind` until `until` after a refusal. A ticket refusal sets the row's run hold. A
    /// merge refusal holds merges in memory, and ticket runs in the row until the later of
    /// their current hold and `until`.
    pub(super) fn hold(
        &mut self,
        conn: &Connection,
        kind: HoldKind,
        until: DateTime<Utc>,
        message: &str,
    ) -> Result<()> {
        let run_until = match kind {
            HoldKind::Run => until,
            HoldKind::Merge => read_row(conn)?
                .admission_hold_until
                .as_deref()
                .and_then(parse_time)
                .map_or(until, |current| current.max(until)),
        };
        let row_until = run_until.to_rfc3339();
        set_hold(conn, Some(&row_until), Some(message))?;
        if kind == HoldKind::Merge {
            self.merge_hold = Some(MergeHold { until, row_until });
        }
        Ok(())
    }

    /// End the holds an admitted launch of `kind` shows are over. An admitted ticket run ends
    /// both (a merge is smaller). An admitted merge ends the merge hold, and the row's run hold
    /// only once it has passed, so a refused ticket run still waits for its reset.
    fn release_hold(
        &mut self,
        conn: &Connection,
        kind: HoldKind,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.merge_hold = None;
        if kind == HoldKind::Merge && run_held(conn, now)? {
            return Ok(());
        }
        set_hold(conn, None, None)
    }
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
    /// Ids of the items whose `verify-and-merge` run this tick launched.
    pub merges_started: Vec<String>,
    /// Ids of the items this tick moved to another state.
    pub moved: Vec<String>,
    /// Ids of the items whose base check this tick started (#3934).
    pub base_checks: Vec<String>,
    /// The first error that stopped something this tick (also stored for `queue status`).
    pub error: Option<String>,
    /// The queue was paused for this tick (#4040): nothing new started.
    pub paused: bool,
}

/// One pass: heartbeat, watch the running, gated and merging items, mark `merged` an item
/// parked at merge whose PR a person merged outside the queue (#3880), retry the items whose
/// `retry --after` wait is over and end being-fixed marks that ran out (#3877), watch the ticket
/// checks and re-read the held tickets (#3872), give free slots to the answered runs that wait
/// for one, resume the runs whose engine died, run the base checks after a merge (#3934), start
/// the next merge, start the next ticket
/// check, then (once no check is due or in flight) start ready items while fewer
/// than `[queue] max_concurrent` are running. Merges go first because a merged item unblocks
/// its dependents, and an approved or merging one holds the ready items for the same repo and
/// base. While the queue is paused (#4040) the tick starts no ticket check and no ready item,
/// and no merge unless the pause lets merges finish; the rest runs as usual. `pid` is this
/// runner's claimed PID.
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
    // Each tick asks GitHub afresh, or a merge made outside the queue would never show (#3880).
    // The lookups themselves are still spaced by `READINESS_EVERY`.
    host.lookup().forget();

    // Watching comes first and runs even when a stop is pending: it only records what the
    // runs already did.
    for item in list_items(conn)? {
        if !matches!(
            item.state,
            QueueState::Running | QueueState::Gated | QueueState::Merging
        ) {
            continue;
        }
        if !beat(conn, host, pid, &mut report)? {
            return Ok(report);
        }
        let watched = if item.state == QueueState::Merging {
            watch_merging(conn, config, host, state, &item, &mut report)
        } else {
            watch_item(conn, config, host, state, &item)
        };
        match watched {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => {}
            Err(e) => note_error(&mut report, format!("watching {}: {e}", item.label())),
        }
    }

    // Before the dependency parks are reconciled, so the dependents of an item merged outside
    // the queue are released in this tick. Like watching, it only records what happened.
    adopt_outside_merges(conn, config, host, pid, state, &mut report)?;
    if report.lost {
        return Ok(report);
    }

    // Dependents of a parked item wait, and are released when the item is retried, approved
    // or removed (from the CLI, with no runner involved) or the runner restarted.
    match reconcile_parked(conn) {
        Ok(r) => {
            report.moved.extend(r.parked.into_iter().map(|(id, _)| id));
            report.moved.extend(r.unparked);
        }
        Err(e) => note_error(
            &mut report,
            format!("updating the items that wait behind another: {e}"),
        ),
    }

    if stop {
        report.stop = true;
        return Ok(report);
    }

    // The queue pause (#4040), read once for the tick. A `--for` pause that ended is deleted
    // first, so status stops showing it. While paused, everything up to the merges still runs
    // (recording, retries, holds, checks already started, slots, recoveries, base checks);
    // no ticket check and no ticket run starts, and no merge unless the pause lets merges finish.
    if let Err(e) = clear_expired(conn, now) {
        note_error(&mut report, format!("ending the queue pause: {e}"));
    }
    let pause = read_pause_at(conn, now)?;
    report.paused = pause.is_some();
    if state.paused != report.paused {
        state.paused = report.paused;
        match &pause {
            Some(p) => tracing::info!(
                "queue runner: the queue is paused{}; nothing new starts",
                p.reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default()
            ),
            None => tracing::info!("queue runner: the queue pause ended"),
        }
    }

    // Before the merges and starts: a released retry may be one of them (#3877).
    if let Err(e) = super::after::release_waits(conn, config, host, pid, &mut report) {
        note_error(
            &mut report,
            format!("retrying the items that wait for another: {e}"),
        );
    }
    if report.lost {
        return Ok(report);
    }
    // After the retry waits and before the merges: a released hold lets its merge start in
    // this tick, and one that ended parks its item before the lane can take it (#3933).
    if let Err(e) = super::hold::release_holds(conn, config, host, &mut report) {
        note_error(
            &mut report,
            format!("checking the items whose merge is held: {e}"),
        );
    }
    if let Err(e) = super::after::expire_fixing_marks(conn, config, host, &mut report) {
        note_error(&mut report, format!("ending being-fixed marks: {e}"));
    }

    // Before the slots, merges and starts: a check that ended lets them go on (#3872), and a
    // held ticket that changed goes back to its check.
    if let Err(e) = super::check::watch_checks(conn, host, state, &mut report) {
        note_error(&mut report, format!("watching the ticket checks: {e}"));
    }
    if let Err(e) = super::check::refresh_held(conn, config, host, pid, state, &mut report) {
        note_error(
            &mut report,
            format!("re-reading the tickets held as not ready: {e}"),
        );
    }
    if report.lost {
        return Ok(report);
    }
    let checking = super::check::check_in_flight(&list_items(conn)?);

    // Before any start. An admission hold doesn't apply: the run was admitted when it started.
    // Not next to a ticket check (#3872): the answered run waits until it ends.
    if !checking {
        match grant_slots(conn, config) {
            Ok(granted) => report.moved.extend(granted),
            Err(e) => note_error(&mut report, format!("giving answered runs a slot: {e}")),
        }
    }

    // After the slots (an answered run needs one first), and before a merge can take the lane.
    recover_runs(
        conn,
        config,
        host,
        state,
        ExpiredLeases::from_system(),
        &mut report,
    )?;

    // After the recoveries (a resumed merge takes the lane first) and before the merges, which
    // wait for the checks of their base (#3934).
    base_check::run_base_checks(conn, config, host, state, &mut report);

    if pause.as_ref().is_none_or(|p| !p.holds_merges()) {
        start_merge(conn, config, host, pid, state, &mut report)?;
        if report.lost {
            return Ok(report);
        }
    }

    // After the merges (a merge unblocks more than a check does) and before the starts, which
    // wait for every check (#3872).
    if pause.is_none() {
        super::check::start_check(conn, config, host, pid, state, &mut report)?;
        if report.lost {
            return Ok(report);
        }
    }
    if let Err(e) = super::check::notify_held(conn, config, host, state) {
        note_error(
            &mut report,
            format!("announcing the tickets that aren't ready: {e}"),
        );
    }

    if pause.is_none() {
        start_ready(conn, config, host, pid, state, &mut report)?;
        if report.lost {
            return Ok(report);
        }
    }
    // A paused queue with items left to run isn't empty: they count as left to run.
    if let Err(e) = check_queue_empty(conn, config, host, state) {
        note_error(&mut report, format!("checking for an empty queue: {e}"));
    }
    set_last_error(conn, pid, report.error.as_deref())?;
    Ok(report)
}

/// Mark `merged` each item parked at merge (refused, waiting for a sign-off, or held for a
/// person to merge, #3920) whose PR a person merged into its base outside the queue (#3880):
/// its dependents are then released by [`reconcile_parked`] and count it done. A held item
/// whose PR was closed without merging is parked as a failed merge instead, which notifies
/// and parks its dependents. A run park isn't asked about: its PR was never
/// reviewed, so a merge of it isn't a queue success. Asks GitHub, so at most once every
/// [`READINESS_EVERY`].
fn adopt_outside_merges(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    let now = host.now();
    let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
    if state.last_outside_merge.is_some_and(|t| now - t < every) {
        return Ok(());
    }
    let candidates: Vec<QueueItem> = list_items(conn)?
        .into_iter()
        .filter(|i| i.state == QueueState::Parked && i.parked_from == Some(ParkedFrom::Merge))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    state.last_outside_merge = Some(now);
    let repos = RepoManager::new(conn, config);
    for item in &candidates {
        if !beat(conn, host, pid, report)? {
            return Ok(());
        }
        let label = item.label();
        let adopted = (|| -> Result<Outside> {
            let repo = repos.get_by_id(&item.repo_id)?;
            let found = outside_end(conn, host.lookup(), &repo, item, || {
                record_pr_number(conn, config, host, item)?;
                Ok(super::get_item(conn, &item.id)?.pr_number)
            })?;
            match found {
                Outside::Nothing => {}
                Outside::Closed(pr) => {
                    let item = super::get_item(conn, &item.id)?;
                    park_merge(conn, config, host, &item, &closed_unmerged(pr), false)?;
                }
                Outside::Merged(n) => {
                    if item.pr_number.is_none() {
                        set_pr_number(conn, &item.id, n)?;
                    }
                    set_state(conn, &item.id, QueueState::Merged, None)?;
                }
            }
            Ok(found)
        })();
        // The other approved items on its base get the new base before their turn (#3934).
        if matches!(adopted, Ok(Outside::Merged(_))) {
            base_check::on_merged(conn, state, item, report);
        }
        match adopted {
            Ok(Outside::Merged(n)) => {
                tracing::info!(
                    "queue runner: {label}: PR #{n} merged into {} outside the queue",
                    item.base_branch
                );
                report.moved.push(item.id.clone());
            }
            Ok(Outside::Closed(n)) => {
                tracing::info!("queue runner: {label}: held PR #{n} was closed without merging");
                report.moved.push(item.id.clone());
            }
            Ok(Outside::Nothing) => {}
            Err(e) => note_error(report, format!("checking whether {label}'s PR merged: {e}")),
        }
    }
    Ok(())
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
    // A held PR that was closed unmerged leaves the hold (#3920).
    if super::park_kind(item) != Some(ParkKind::Held) {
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

/// What [`outside_end`] found about one merge-parked item's PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outside {
    Nothing,
    /// Merged into its base outside the queue: the item is `merged`.
    Merged(i64),
    /// A held item's PR closed without merging (#3920): the item is a failed merge park.
    Closed(i64),
}

/// Refresh the heartbeat in the middle of a tick. A tick can block on `gh` lookups and
/// worktree dependency installs for longer than the stale threshold, and a runner that looks
/// dead lets a second one take the claim and start runs past `max_concurrent`. False (and
/// `report.lost` set) when another runner already holds the claim.
pub(super) fn beat(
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

/// Fire `queue.empty` when the queue went from something to run to nothing. Busy means an
/// item is `pending`, `ready`, `running`, `gated`, `approved` or `merging`, or is being fixed.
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

fn check_queue_empty(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
) -> Result<()> {
    let items = list_items(conn)?;
    // An item being fixed counts (#3877): the queue isn't done while a fix is under way.
    let now = host.now();
    let busy = items.iter().any(|i| item_left_to_run(i, now));
    let was_busy = state.was_busy.replace(busy);
    if busy || was_busy != Some(true) || items.is_empty() {
        return Ok(());
    }
    if let Some(summary) = empty_summary(&items, now) {
        host.notify_queue_empty(conn, config, &summary);
    }
    Ok(())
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

pub(super) fn note_error(report: &mut TickReport, message: String) {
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
    state: &mut RunnerState,
    item: &QueueItem,
) -> Result<bool> {
    use crate::workflow::{classify_run, RunClass};

    let Some(run_id) = item.workflow_run_id.as_deref() else {
        return attach_unrecorded_run(conn, host, item, RunKind::Start);
    };
    let park_run = |reason: &str, failed_step: Option<&str>| -> Result<bool> {
        // The notification names the PR, when the run got as far as opening one.
        if let Err(e) = record_pr_number(conn, config, host, item) {
            tracing::warn!("queue: PR number for {}: {e}", item.label());
        }
        park_run(conn, config, host, item, Some(run_id), reason, failed_step)?;
        Ok(true)
    };
    let class = classify_run(conn, run_id)?;
    if let Some(step) = item.resume_from_step.as_deref() {
        match resume_progress(conn, host, item, run_id, &class)? {
            Resume::Wait => return Ok(false),
            Resume::NeverStarted => {
                return park_run(
                    &format!("resuming {run_id} from step {step} didn't start"),
                    None,
                );
            }
            Resume::Started => set_resume_from_step(conn, &item.id, None)?,
        }
    }
    if matches!(class, RunClass::Live { .. }) {
        state.recoveries.remove(&item.id);
    }
    if item.state == QueueState::Gated && state.is_reopening(&item.id, host.now()) {
        match class {
            RunClass::Live { gated: false }
            | RunClass::Failed {
                pending_resume: true,
                ..
            } => return Ok(false),
            _ => {}
        }
    }
    state.reopening.remove(&item.id);
    match class {
        RunClass::Live { gated } => {
            // Read after `classify_run`: an answer that landed in between shows up here, so it
            // isn't taken for a run that already continued. `gated` waits for a slot, which
            // `grant_slots` gives; `running` has it, and the engine is about to continue.
            if held_answer(conn, run_id)?.is_some() {
                return Ok(false);
            }
            if gated {
                return if item.state == QueueState::Gated {
                    Ok(false)
                } else {
                    mark_gated(conn, &item.id, run_id)
                };
            }
            if item.state == QueueState::Running {
                return Ok(false);
            }
            // A gate conductor decided itself, or an answer with no runner to wait for.
            set_state(conn, &item.id, QueueState::Running, None)?;
            Ok(true)
        }
        // A usage-limit failure with a resume coming is the #3492 waiter's: the run will
        // come back, so the item keeps its slot.
        RunClass::Failed {
            pending_resume: true,
            ..
        } => {
            if item.state == QueueState::Running {
                return Ok(false);
            }
            set_state(conn, &item.id, QueueState::Running, None)?;
            Ok(true)
        }
        // Its engine died: `recover_runs` brings it back, or parks it.
        RunClass::Failed { .. } if failed_by_dead_engine(conn, run_id)? => Ok(false),
        class => match run_end(conn, run_id, &item.base_branch, class)? {
            RunEnd::GoesOn => Ok(false),
            RunEnd::AlreadyFixed(found) => {
                park_already_fixed(conn, config, host, item, &found)?;
                Ok(true)
            }
            RunEnd::Approved => {
                record_pr_number(conn, config, host, item)?;
                // A PR a person merges is held, never `approved` (#3920): as `approved` it
                // would hold the ready items for its base.
                if !hold_if_person_merges(conn, config, host, item)? {
                    set_state(conn, &item.id, QueueState::Approved, None)?;
                }
                Ok(true)
            }
            RunEnd::Failed {
                reason,
                failed_step,
            } => park_run(&reason, failed_step.as_deref()),
        },
    }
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
pub(super) fn run_end(
    conn: &Connection,
    run_id: &str,
    base_branch: &str,
    class: crate::workflow::RunClass,
) -> Result<RunEnd> {
    use crate::workflow::{failed_step_message, find_failed_step, RunClass};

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
        RunClass::Failed {
            pending_resume: false,
            reason,
        } => {
            let step = find_failed_step(conn, run_id, 0);
            let message = failed_step_message(conn, run_id).unwrap_or(reason);
            RunEnd::Failed {
                reason: match &step {
                    Some(step) => format!("failed at {step}: {message}"),
                    None => format!("the run failed: {message}"),
                },
                failed_step: step,
            }
        }
        // It is never a usage-limit wait, so nothing resumes it on its own.
        RunClass::Stopped { reason } => {
            let step = find_failed_step(conn, run_id, 0);
            RunEnd::Failed {
                reason: match &step {
                    Some(step) => format!("stopped at {step}: {reason}"),
                    None => format!("the run stopped: {reason}"),
                },
                failed_step: step,
            }
        }
        RunClass::Cancelled => failed("the run was cancelled"),
        RunClass::Missing => failed("the run no longer exists"),
    })
}

/// Record the PR the item's worktree branch has, when GitHub can say.
fn record_pr_number(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
) -> Result<()> {
    let Some(wt_id) = item.worktree_id.as_deref() else {
        return Ok(());
    };
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let branch = worktree_branch(conn, wt_id)?;
    if let Some(pr) = branch.and_then(|b| host.pr_number(&repo, &b)) {
        set_pr_number(conn, &item.id, pr)?;
    }
    Ok(())
}

/// Where a resume that `queue retry --from-step` asked for stands.
enum Resume {
    /// The run is live again, or failed again after the resume: watch it as usual.
    Started,
    /// The run still shows the failure the resume was asked about; the resumed process
    /// hasn't marked it running yet.
    Wait,
    /// Nothing happened within [`UNRECORDED_RUN_GRACE_SECS`].
    NeverStarted,
}

/// A resumed run is live once the resume marks it `running` (which clears its end time). A
/// run that ended before the item was last updated still shows the old failure: the resume
/// has only been launched, and gets [`UNRECORDED_RUN_GRACE_SECS`] to take effect.
fn resume_progress(
    conn: &Connection,
    host: &dyn QueueHost,
    item: &QueueItem,
    run_id: &str,
    class: &crate::workflow::RunClass,
) -> Result<Resume> {
    use crate::workflow::RunClass;

    if matches!(
        class,
        RunClass::Live { .. }
            | RunClass::Failed {
                pending_resume: true,
                ..
            }
    ) {
        return Ok(Resume::Started);
    }
    let ended = crate::workflow::get_workflow_run(conn, run_id)?
        .and_then(|r| r.ended_at.as_deref().and_then(parse_time));
    let marked = parse_time(&item.updated_at);
    let predates = matches!((ended, marked), (Some(e), Some(m)) if e <= m);
    if !predates {
        return Ok(Resume::Started);
    }
    let age = marked.map_or(i64::MAX, |m| (host.now() - m).num_seconds());
    Ok(if age < UNRECORDED_RUN_GRACE_SECS {
        Resume::Wait
    } else {
        Resume::NeverStarted
    })
}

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

/// Which of an item's two runs [`attach_unrecorded_run`] looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunKind {
    /// The item's own workflow (`running`, back to `ready`).
    Start,
    /// The merge lane's `verify-and-merge` (`merging`, back to `approved`).
    Merge,
}

/// An item `running` (or `merging`) with no recorded run: the runner died between marking it
/// and recording its run. Match the run the launch started in the item's worktree; when none
/// shows up within [`UNRECORDED_RUN_GRACE_SECS`], the launch never happened and the item
/// goes back to `ready` (`approved`). True when the item changed.
fn attach_unrecorded_run(
    conn: &Connection,
    host: &dyn QueueHost,
    item: &QueueItem,
    kind: RunKind,
) -> Result<bool> {
    let (marked, workflow, fallback) = match kind {
        RunKind::Start => (
            QueueState::Running,
            item.workflow.as_str(),
            QueueState::Ready,
        ),
        RunKind::Merge => (QueueState::Merging, MERGE_WORKFLOW, QueueState::Approved),
    };
    if item.state != marked {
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
                named_params! { ":wt": wt_id, ":wf": workflow, ":since": item.updated_at },
                |r| r.get(0),
            )
            .optional()?;
        if let Some(run_id) = found {
            match kind {
                RunKind::Start => set_run(conn, &item.id, &run_id)?,
                RunKind::Merge => set_merge_run(conn, &item.id, Some(&run_id))?,
            }
            return Ok(true);
        }
    }
    let age = parse_time(&item.updated_at)
        .map(|t| (host.now() - t).num_seconds())
        .unwrap_or(i64::MAX);
    if age < UNRECORDED_RUN_GRACE_SECS {
        return Ok(false);
    }
    set_state(conn, &item.id, fallback, None)?;
    Ok(true)
}

/// How [`park`] parks an item.
pub(super) struct ParkSpec<'a> {
    pub(super) reason: &'a str,
    pub(super) from: ParkedFrom,
    /// The item waits for `queue approve`; any other park clears a sign-off left from an
    /// earlier approval.
    pub(super) sign_off_needed: bool,
    pub(super) run_id: Option<&'a str>,
    pub(super) failed_step: Option<&'a str>,
    /// The run found the ticket already fixed (#3891); any other park clears it.
    pub(super) already_fixed: Option<&'a AlreadyFixed>,
}

/// Park `item`, park the queued items that depend on it and tell a person. The notification
/// is the root's: it lists the dependents, which get none of their own.
pub(super) fn park(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
    spec: &ParkSpec<'_>,
) -> Result<()> {
    park_item(
        conn,
        &item.id,
        spec.reason,
        spec.from,
        None,
        spec.sign_off_needed.then_some(SignOff::Needed),
        spec.already_fixed,
    )?;
    let dependents: Vec<String> = reconcile_parked(conn)?
        .parked
        .iter()
        .filter(|(_, root)| *root == item.id)
        .map(|(id, _)| super::get_item(conn, id).map(|i| i.label()))
        .collect::<Result<_>>()?;
    let parked = super::get_item(conn, &item.id)?;
    // A failure, sign-off or already-fixed park always needs a person, so it always notifies.
    host.notify_parked(
        conn,
        config,
        &parked,
        &ParkNotice {
            reason: spec.reason,
            kind: park_notice_kind(&parked, host.now()),
            run_id: spec.run_id,
            failed_step: spec.failed_step,
            dependents: &dependents,
        },
    );
    Ok(())
}

/// Park an item whose run failed, was cancelled, couldn't be resumed or couldn't start.
/// `run_id` is `None` for a fresh start that failed before its run existed. The item is read
/// afresh, so a PR number recorded just before shows in the notification.
fn park_run(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
    run_id: Option<&str>,
    reason: &str,
    failed_step: Option<&str>,
) -> Result<()> {
    let item = super::get_item(conn, &item.id)?;
    park(
        conn,
        config,
        host,
        &item,
        &ParkSpec {
            reason,
            from: ParkedFrom::Run,
            sign_off_needed: false,
            run_id,
            failed_step,
            already_fixed: None,
        },
    )
}

/// Park an item whose run found its ticket already fixed on the base (#3891). It is a run park
/// that a person confirms (`queue retry --close-as-fixed`) rather than a failure.
fn park_already_fixed(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
    found: &AlreadyFixed,
) -> Result<()> {
    let item = super::get_item(conn, &item.id)?;
    let reason = found.reason(&item.ticket_url);
    park(
        conn,
        config,
        host,
        &item,
        &ParkSpec {
            reason: &reason,
            from: ParkedFrom::Run,
            sign_off_needed: false,
            run_id: Some(found.run_id.as_str()),
            failed_step: None,
            already_fixed: Some(found),
        },
    )
}

/// Park an item from the merge lane.
fn park_merge(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
    reason: &str,
    sign_off_needed: bool,
) -> Result<()> {
    park(
        conn,
        config,
        host,
        item,
        &ParkSpec {
            reason,
            from: ParkedFrom::Merge,
            sign_off_needed,
            run_id: item.merge_run_id.as_deref(),
            failed_step: None,
            already_fixed: None,
        },
    )
}

/// The reason of the first `[[queue.hold_merge]]` rule (#3920) that `item` matches, read from
/// the `.conductor/pipeline.toml` of its repo's registered checkout. `None` when no rule
/// matches or the repo has none. An error when the file can't be read or a rule is invalid.
pub(super) fn merge_hold(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> Result<Option<String>> {
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let rules = crate::pipeline::read_hold_merge_rules(std::path::Path::new(&repo.local_path))?;
    if rules.is_empty() {
        return Ok(None);
    }
    // A ticket row that is gone matches only the rules for any tracker.
    let source_type = super::retry::ticket_source_type(conn, item)?.unwrap_or_default();
    Ok(rules
        .into_iter()
        .find(|r| r.matches(&source_type, &item.base_branch))
        .map(|r| r.reason))
}

/// The reason an item parks with when [`merge_hold`] can't read the rules.
pub(super) fn unreadable_merge_holds(e: &ConductorError) -> String {
    format!(
        "couldn't read the merge holds in .conductor/pipeline.toml: {e}; fix them, then \
         `conductor queue retry`"
    )
}

/// Hold `item` when a person merges its PR (#3920): park it as held, with no notification
/// (it needs no person, and isn't a root: its dependents stay pending until its PR merges).
/// When the rules can't be read, park it as a failed merge, which notifies: a person fixes
/// `pipeline.toml`, then retries it. True when the item was parked either way.
fn hold_if_person_merges(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
) -> Result<bool> {
    match merge_hold(conn, config, item) {
        Ok(None) => Ok(false),
        Ok(Some(reason)) => {
            park_item(
                conn,
                &item.id,
                &format!("{MERGE_HOLD_PREFIX}{reason}"),
                ParkedFrom::Merge,
                None,
                None,
                None,
            )?;
            // Keeps the pass consistent; a held item is no root, so it parks nobody.
            reconcile_parked(conn)?;
            tracing::info!(
                "queue runner: {}: held for a person to merge ({reason})",
                item.label()
            );
            Ok(true)
        }
        Err(e) => {
            let item = super::get_item(conn, &item.id)?;
            park_merge(
                conn,
                config,
                host,
                &item,
                &unreadable_merge_holds(&e),
                false,
            )?;
            Ok(true)
        }
    }
}

/// Bring one `merging` item up to date with its `verify-and-merge` run. True when its state
/// changed.
fn watch_merging(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
    report: &mut TickReport,
) -> Result<bool> {
    use crate::workflow::{classify_run, RunClass};

    let Some(run_id) = item.merge_run_id.as_deref() else {
        return attach_unrecorded_run(conn, host, item, RunKind::Merge);
    };
    match classify_run(conn, run_id)? {
        // A gate in a merge run (a criterion that needs a person, or an `iterate-pr`
        // pushback, say) lets other merges pass ([`super::lane`]). `queue status` shows it
        // (`StatusEntry::waiting_gate`).
        RunClass::Live { .. } => {
            state.recoveries.remove(&item.id);
            Ok(false)
        }
        // Its engine died: `recover_runs` brings it back, or parks it.
        RunClass::Failed {
            pending_resume: false,
            ..
        } if failed_by_dead_engine(conn, run_id)? => Ok(false),
        class => match merge_end(conn, run_id, &item.label(), class) {
            MergeEnd::GoesOn => Ok(false),
            MergeEnd::Merged => {
                set_state(conn, &item.id, QueueState::Merged, None)?;
                // The other approved items on its base get the new base before their turn
                // (#3934).
                base_check::on_merged(conn, state, item, report);
                Ok(true)
            }
            MergeEnd::NeedsSignOff(reason) => {
                park_merge(conn, config, host, item, &reason, true)?;
                Ok(true)
            }
            MergeEnd::Failed(reason) => {
                park_merge(conn, config, host, item, &reason, false)?;
                Ok(true)
            }
        },
    }
}

/// How a `verify-and-merge` run ended, for its item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MergeEnd {
    /// It hasn't ended, or its usage-limit resume is coming (#3492).
    GoesOn,
    /// The PR merged.
    Merged,
    /// It refused a review posted as a COMMENT: the item parks with this reason and waits for a
    /// person's sign-off.
    NeedsSignOff(String),
    /// The item parks with this reason.
    Failed(String),
}

/// How the `verify-and-merge` run `run_id` of the item `label`, which is in `class`, ended.
/// Whether a dead engine brings it back is the caller's to say: here it failed.
pub(super) fn merge_end(
    conn: &Connection,
    run_id: &str,
    label: &str,
    class: crate::workflow::RunClass,
) -> MergeEnd {
    use crate::workflow::{failed_step_message, RunClass};

    match class {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => MergeEnd::GoesOn,
        RunClass::Completed => MergeEnd::Merged,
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
            } else if refusal.starts_with("verify-and-merge:") {
                MergeEnd::Failed(refusal)
            } else {
                MergeEnd::Failed(format!("verify-and-merge: {refusal}"))
            }
        }
        RunClass::Cancelled => MergeEnd::Failed("the verify-and-merge run was cancelled".into()),
        RunClass::Missing => MergeEnd::Failed("the verify-and-merge run no longer exists".into()),
    }
}

/// True while a usage refusal holds ticket runs (the row's `admission_hold_until`).
pub(super) fn run_held(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    Ok(read_row(conn)?
        .admission_hold_until
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|until| until > now))
}

/// Claim and resume the runs of this queue's items whose engine died, at a step or at a gate
/// (#3855). Nothing else resumes a run that died at a gate.
///
/// A `gated` item whose gate was answered waits for its slot first, and an answered merge for
/// its turn: the resumed run goes straight on. A run that a person asked to resume from a step
/// is [`resume_progress`]'s. No usage admission: the run was admitted when it started.
///
/// A run that can't be brought back parks its item, so none waits for an engine forever.
pub(super) fn recover_runs(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    leases: ExpiredLeases,
    report: &mut TickReport,
) -> Result<()> {
    let items = list_items(conn)?;
    let recoverable = |item: &&QueueItem| {
        matches!(
            item.state,
            QueueState::Running | QueueState::Gated | QueueState::Merging
        ) && item.resume_from_step.is_none()
    };
    let watched = |id: &String| items.iter().any(|i| i.id == *id && recoverable(&i));
    state.recoveries.retain(|id, _| watched(id));
    state.reopening.retain(|id, _| watched(id));
    for item in items.iter().filter(recoverable) {
        match recover_run(conn, config, host, state, leases, item) {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => {}
            Err(e) => note_error(report, format!("recovering {}: {e}", item.label())),
        }
    }
    Ok(())
}

/// [`recover_runs`] for one item. True when the item was parked.
fn recover_run(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    leases: ExpiredLeases,
    item: &QueueItem,
) -> Result<bool> {
    let run_id = match item.state {
        QueueState::Merging => item.merge_run_id.as_deref(),
        _ => item.workflow_run_id.as_deref(),
    };
    let Some(run_id) = run_id else {
        return Ok(false);
    };
    if !looks_dead(conn, run_id, leases)? {
        return Ok(false);
    }
    let park = |reason: &str| -> Result<bool> {
        if item.state == QueueState::Merging {
            park_merge(conn, config, host, item, reason, false)?;
        } else {
            park_run(conn, config, host, item, Some(run_id), reason, None)?;
        }
        Ok(true)
    };
    let may_claim = |tx: &Connection| -> Result<bool> {
        let current = super::get_item(tx, &item.id)?;
        if current.state != item.state {
            return Ok(false);
        }
        match item.state {
            QueueState::Gated => Ok(held_answer(tx, run_id)?.is_none()),
            QueueState::Merging => {
                let lanes = Lanes::read(tx, &list_items(tx)?, false)?;
                Ok(!matches!(lanes.get(&item.id), Some(Lane::Held(_)))
                    || lanes.blocker(&item.id).is_none())
            }
            _ => Ok(true),
        }
    };
    let limit = config.general.auto_resume_limit;
    match claim_dead_run(conn, run_id, limit, leases, &may_claim)? {
        Takeover::Held | Takeover::NotResumable => return Ok(false),
        Takeover::GateTimedOut => {
            return park(
                "the time of the gate its run waited at ran out while no engine was running; \
                 the run was cancelled",
            );
        }
        Takeover::Exhausted => {
            return park(&format!(
                "the run's engine died again after {limit} automatic resumes"
            ));
        }
        Takeover::Claimed => {}
    }
    let attempts = state.recoveries.entry(item.id.clone()).or_insert(0);
    *attempts += 1;
    if *attempts > MAX_START_FAILURES {
        return park(&format!(
            "the run's engine died, and resuming it {MAX_START_FAILURES} times didn't start it"
        ));
    }
    if item.state == QueueState::Gated {
        state.reopening.insert(item.id.clone(), host.now());
    }
    // A failed launch is tried again once the claim's grace lease ends.
    host.resume(conn, config, run_id, None, None)
        .map_err(|e| ConductorError::Workflow(format!("resuming run {run_id}: {e}")))?;
    Ok(false)
}

/// Start the next merge: when the merge lane is free ([`super::lane`]) and no base check is in
/// flight, the first `approved` item in queue order whose base has no base check pending
/// (#3934) and whose merge isn't held ([`QueueItem::may_finish`], #3933): a held item lets
/// the items behind it go. One at a time, so each merge sees the previous one's base; the lane is
/// outside `max_concurrent`. A merge that can't start parks its item like a start that can't
/// ([`RunnerState::park_reason`]); left `approved`, it would hold its base forever.
fn start_merge(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    // An `approved` item whose PR a person merges (#3920) is held before anything else looks
    // at it: approved by an older runner, or again by `queue retry` or `queue approve`.
    let approved: Vec<QueueItem> = list_items(conn)?
        .into_iter()
        .filter(|i| i.state == QueueState::Approved)
        .collect();
    // Only an item this check cleared can merge: not one whose check failed, nor one that
    // became `approved` since.
    let mut cleared = Vec::new();
    for item in &approved {
        match hold_if_person_merges(conn, config, host, item) {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => cleared.push(item.id.as_str()),
            Err(e) => note_error(
                report,
                format!("checking whether a person merges {}: {e}", item.label()),
            ),
        }
    }
    // A base check in flight holds the lane (#3934).
    if state.follow_ups.busy() {
        return Ok(());
    }
    let items = list_items(conn)?;
    // An item whose base still has checks pending waits for them; another base's goes.
    let Some(item) = items.iter().find(|i| {
        i.state == QueueState::Approved
            && cleared.contains(&i.id.as_str())
            && i.may_finish()
            && !state.follow_ups.blocks(&base_check::lane_key(i))
    }) else {
        return Ok(());
    };
    // Never next to a ticket check (#3872).
    if super::check::check_in_flight(&items) {
        return Ok(());
    }
    if Lanes::read(conn, &items, false)?
        .blocker(&item.id)
        .is_some()
    {
        return Ok(());
    }
    // Only a refused merge holds merges: a refused ticket run doesn't (#3875).
    if state.merge_held(conn, host.now())? {
        return Ok(());
    }
    if !beat(conn, host, pid, report)? {
        return Ok(());
    }
    match merge_item(conn, config, host, state, item) {
        Ok(true) => {
            state.start_failures.remove(&item.id);
            report.merges_started.push(item.id.clone());
        }
        // Parked instead of started.
        Ok(false) => {
            state.start_failures.remove(&item.id);
            report.moved.push(item.id.clone());
        }
        // `NoSlot`: an answered merge took the lane.
        Err(StartError::Held | StartError::NoSlot) => {}
        Err(StartError::Failed { message, transient }) => state.park_failed_start(
            report,
            item,
            "couldn't start the merge",
            message,
            transient,
            |reason| {
                // After `queue approve` the item still has the refused run's id; this merge
                // has none.
                set_merge_run(conn, &item.id, None)?;
                let item = super::get_item(conn, &item.id)?;
                park_merge(conn, config, host, &item, reason, false)
            },
        ),
    }
    Ok(())
}

/// Admission, then the `verify-and-merge` launch in the item's worktree. The item is marked
/// `merging` before the launch, so a runner that dies mid-start leaves a record to re-attach
/// from. `Ok(false)` when the item was parked instead.
fn merge_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
) -> std::result::Result<bool, StartError> {
    let label = item.label();
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let worktree = super::item_worktree(conn, config, item)?;
    let Some(worktree) = worktree else {
        park_merge(
            conn,
            config,
            host,
            item,
            "no worktree recorded for the item; verify and merge its PR by hand",
            false,
        )?;
        return Ok(false);
    };

    let admitted = admit_or_hold(
        conn,
        config,
        host,
        state,
        HoldKind::Merge,
        item,
        MERGE_WORKFLOW,
        &repo,
    )?;

    // The admission check can take a while, and an answered merge may have taken the lane.
    if !claim_merge(conn, &item.id)? {
        return Err(StartError::NoSlot);
    }
    let request = LaunchRequest {
        item,
        workflow: MERGE_WORKFLOW,
        inputs: merge_inputs(conn, config, item),
    };
    match host.launch(conn, config, &request, &repo, &worktree, &admitted) {
        Ok(run_id) => {
            set_merge_run(conn, &item.id, Some(&run_id))?;
            Ok(true)
        }
        Err(e) => {
            // The run never started; the next tick tries again.
            set_state(conn, &item.id, QueueState::Approved, None)?;
            Err(StartError::transient(format!(
                "starting the merge for {label}: {e}"
            )))
        }
    }
}

/// The inputs of `item`'s `verify-and-merge` run besides its ticket: a person's sign-off, and
/// that the run may ask for one at its own gate, when the workflow declares that input.
pub(super) fn merge_inputs(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> HashMap<String, String> {
    let mut inputs = HashMap::new();
    if item.sign_off == Some(SignOff::Given) {
        inputs.insert("sign_off".to_string(), "true".to_string());
    }
    match super::merge_def(conn, config, item) {
        Ok(def) if def.inputs.iter().any(|i| i.name == ASK_SIGN_OFF_INPUT) => {
            inputs.insert(ASK_SIGN_OFF_INPUT.to_string(), "true".to_string());
        }
        Ok(_) => {}
        // The launch reports a definition it can't load. Without the input, a withheld review is
        // only refused as before.
        Err(e) => tracing::warn!(
            "{}: couldn't load {MERGE_WORKFLOW} to see whether it has the \
             {ASK_SIGN_OFF_INPUT} input: {e}",
            item.label()
        ),
    }
    inputs
}

/// Start `ready` items, in queue order, while fewer than `max_concurrent` are running. An item
/// held by a merge into its base ([`readiness::merge_ahead`]) is skipped, a resume included;
/// the ones behind it still start.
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
    // A refused merge holds ticket runs too, in the row, so this covers both refusals.
    if run_held(conn, now)? {
        return Ok(());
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

    state.start_failures.retain(|id, _| {
        items
            .iter()
            .any(|i| i.id == *id && matches!(i.state, QueueState::Ready | QueueState::Approved))
    });
    // New tickets are all checked before any work starts (#3872).
    if super::check::checks_pending(&items) {
        return Ok(());
    }
    let lanes = Lanes::read(conn, &items, false)?;
    let mut running_now = running(&items);
    for item in items.iter().filter(|i| i.state == QueueState::Ready) {
        if running_now >= max {
            break;
        }
        if readiness::merge_ahead(&items, item, &lanes).is_some() {
            continue;
        }
        if !beat(conn, host, pid, report)? {
            break;
        }
        match start_item(conn, config, host, state, item) {
            Ok(true) => {
                state.start_failures.remove(&item.id);
                running_now += 1;
                report.started.push(item.id.clone());
            }
            // Parked instead of started.
            Ok(false) => {
                state.start_failures.remove(&item.id);
                report.moved.push(item.id.clone());
            }
            // `NoSlot`: an answered run took the slot, or waits for the next one.
            Err(StartError::Held | StartError::NoSlot) => break,
            // A failure that can't be fixed by waiting, or one that keeps happening, parks the
            // item so the ones behind it still start.
            Err(StartError::Failed { message, transient }) => state.park_failed_start(
                report,
                item,
                "couldn't start",
                message,
                transient,
                |reason| {
                    // A resume keeps its run id; a fresh start has none to report.
                    let run_id = item
                        .resume_from_step
                        .as_ref()
                        .and(item.workflow_run_id.as_deref());
                    park_run(conn, config, host, item, run_id, reason, None)
                },
            ),
        }
    }
    Ok(())
}

pub(super) enum StartError {
    /// Admission refused: launches of its kind are held, the item stays `ready` (`approved`).
    Held,
    /// An answered run took the last slot, or waits for one, since the start began (#3801); for
    /// a merge, an answered one took the lane (#3855). The item stays `ready` (`approved`), and
    /// this isn't a failure.
    NoSlot,
    /// The start failed before a run existed. `transient` failures are retried a bounded
    /// number of times; the others park the item at once.
    Failed { message: String, transient: bool },
}

impl StartError {
    fn transient(message: String) -> Self {
        StartError::Failed {
            message,
            transient: true,
        }
    }

    fn classified(message: String, e: &ConductorError) -> Self {
        StartError::Failed {
            message,
            transient: start_failure_is_transient(e),
        }
    }
}

impl From<ConductorError> for StartError {
    fn from(e: ConductorError) -> Self {
        StartError::classified(e.to_string(), &e)
    }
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

/// The admission check for launching `workflow` for `item`, a launch of `kind`. A refusal
/// holds launches of that kind and bigger until the window resets (`Held`); success ends the
/// holds it shows are over ([`RunnerState::release_hold`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_or_hold(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    kind: HoldKind,
    item: &QueueItem,
    workflow: &str,
    repo: &Repo,
) -> std::result::Result<AdmissionDecision, StartError> {
    hold_on_refusal(
        conn,
        host,
        state,
        kind,
        item,
        host.admit(conn, config, item, workflow, repo),
    )
}

/// Until when a usage refusal holds launches: the window's reset, or [`DEFAULT_HOLD_SECS`] when
/// that isn't known.
pub(super) fn held_until(refused: &AdmissionDecision, now: DateTime<Utc>) -> DateTime<Utc> {
    crate::usage::waiter::refusal_reset(refused, now)
        .unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_HOLD_SECS))
}

/// Turn the outcome of an admission check for a launch of `kind` into a hold (a refusal) or
/// the end of the holds it shows are over.
fn hold_on_refusal<T>(
    conn: &Connection,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    kind: HoldKind,
    item: &QueueItem,
    admitted: Result<T>,
) -> std::result::Result<T, StartError> {
    let admitted = match admitted {
        Ok(d) => d,
        Err(ConductorError::UsageAdmissionRefused(d)) => {
            let now = host.now();
            state.hold(conn, kind, held_until(&d, now), &d.message)?;
            return Err(StartError::Held);
        }
        Err(e) => {
            return Err(StartError::classified(
                format!("admission check for {}: {e}", item.label()),
                &e,
            ))
        }
    };
    state.release_hold(conn, kind, host.now())?;
    Ok(admitted)
}

/// Admission, worktree, then the launch (or, for an item `queue retry --from-step` readied,
/// the resume of its run). The item is marked `running` with its worktree before the launch,
/// so a runner that dies mid-start leaves a record to re-attach from. `Ok(false)` when the
/// item was parked instead.
fn start_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
) -> std::result::Result<bool, StartError> {
    let label = item.label();
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;

    if let (Some(step), Some(run_id)) = (
        item.resume_from_step.as_deref(),
        item.workflow_run_id.as_deref(),
    ) {
        return resume_item(conn, config, host, state, item, run_id, step);
    }

    let admitted = admit_or_hold(
        conn,
        config,
        host,
        state,
        HoldKind::Run,
        item,
        &item.workflow,
        &repo,
    )?;

    let worktree = host.create_worktree(conn, config, item).map_err(|e| {
        StartError::classified(format!("creating the worktree for {label}: {e}"), &e)
    })?;
    set_worktree(conn, &item.id, &worktree.id)?;
    // A retry starts over: the old run must not be re-watched if the runner dies before the
    // new one is recorded.
    clear_run(conn, &item.id)?;
    // The worktree setup can take minutes, and an answered gate may have taken the slot.
    if !claim_slot(conn, config, &item.id)? {
        return Err(StartError::NoSlot);
    }

    let request = LaunchRequest {
        item,
        workflow: &item.workflow,
        inputs: HashMap::new(),
    };
    match host.launch(conn, config, &request, &repo, &worktree, &admitted) {
        Ok(run_id) => {
            set_run(conn, &item.id, &run_id)?;
            Ok(true)
        }
        Err(e) => {
            // The run never started; the next tick tries again.
            set_state(conn, &item.id, QueueState::Ready, None)?;
            Err(StartError::transient(format!(
                "starting the run for {label}: {e}"
            )))
        }
    }
}

/// Resume the item's failed run from `step`: the usage admission check, then the resume. The
/// item is marked `running` first, with `resume_from_step` kept until the run is seen live
/// ([`watch_item`]). A resume that can't start parks the item: trying again every tick would
/// loop.
fn resume_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
    run_id: &str,
    step: &str,
) -> std::result::Result<bool, StartError> {
    let park_run = |reason: &str| -> std::result::Result<bool, StartError> {
        park_run(conn, config, host, item, Some(run_id), reason, None)?;
        Ok(false)
    };
    let Some(run) = crate::workflow::get_workflow_run(conn, run_id)? else {
        return park_run(&format!("the run {run_id} to resume no longer exists"));
    };
    let admitted = hold_on_refusal(
        conn,
        host,
        state,
        HoldKind::Run,
        item,
        host.admit_resume(conn, config, item, &run),
    )?;
    if super::item_worktree(conn, config, item)?.is_none() {
        return park_run("no worktree recorded for the item; resume its run by hand");
    }
    if !claim_slot(conn, config, &item.id)? {
        return Err(StartError::NoSlot);
    }
    match host.resume(conn, config, run_id, Some(step), admitted.as_ref()) {
        Ok(()) => Ok(true),
        Err(e) => park_run(&format!("resuming from step {step} failed: {e}")),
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
    // A base check in flight is waited for, so no half-done merge is left in a worktree (#3934).
    if state.follow_ups.busy() {
        tracing::info!("queue runner: waiting for the base check in flight before exiting");
        let mut report = TickReport::default();
        while state.follow_ups.busy() {
            host.sleep(Duration::from_secs(1));
            // A build outlasts the stale threshold: keep looking alive. A claim already lost
            // stays lost (`release` leaves it alone), and the check is still waited for.
            if let Err(e) = beat(conn, host, pid, &mut report) {
                tracing::warn!("queue runner: heartbeat while waiting for a base check: {e}");
            }
            base_check::finish_in_flight(conn, config, host, &mut state, &mut report);
        }
        if let Some(e) = report.error.as_deref() {
            if let Err(err) = set_last_error(conn, pid, Some(e)) {
                tracing::warn!("queue runner: recording its last error: {err}");
            }
        }
    }
    release(conn, pid)?;
    Ok(end)
}
