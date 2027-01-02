//! Conductor as runkon-queue's host (#4020): what each of runkon's questions answers for a
//! ticket. The rules are the queue's own ([`runner`](crate::queue::runner) and its siblings);
//! this says which one answers which question.
//!
//! What runkon doesn't ask about (merges made outside the queue, holds, base checks, the two
//! notices about the whole queue) is in [`QueueDriver`](super::passes::QueueDriver), which polls
//! runkon's runner. The host and the driver share [`HostState`].
//!
//! # Starts that fail
//!
//! Only what passes by itself answers [`QueueError::Transient`], which runkon retries without a
//! limit: a busy database, an item that is due another phase than the one it was claimed for, and
//! a retry that waits a few seconds for the engine of a run that has just ended to finish.
//! A failure that waiting may fix (`git`, `gh`, a process that didn't start) is counted, and the
//! item parks at its `max_attempts`th. Any other parks it at once. A ready check that can't start
//! lets its ticket go on unchecked.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chrono::{DateTime, Utc};
use runkon_flow::types::WorkflowRun;
use runkon_pool::Holder;
use runkon_queue::{
    Admission, BlockerStatus, Fenced, ItemId, ItemLabel, ItemRef, PhaseDef, PhaseLaunch,
    PhaseState, PhaseStep, Phases, PoolKey, QueueError, QueueEvent, QueueHost, QueueStore,
    ResumeReason, RunResume, RunStart, RunVerdict, SendBackReason, SendBackStart, StartGate,
    StartVerdict,
};
use rusqlite::{Connection, ErrorCode};

use super::item::{
    phases, pool_of, run_kind, unassigned_pool_with, CheckRecord, ConductorItem, HandOff, RunKind,
    CHECK_PHASE, HANDOFF_PHASE, MAX_SEND_BACKS_TO_PREPARE, MERGE_PHASE, PREPARE_PHASE, RUN_PHASE,
    TICKET_BLOCKERS,
};
use super::launcher::{QueueLauncher, RunRequest};
use super::mapping::{
    before_start, check_fingerprint, finish_handoff, forget_preparation, has_prepare, RowFacts,
    RunkonItem, SendBackDetails, TicketNames, KIND_ALREADY_FIXED, KIND_NOT_READY, KIND_SIGN_OFF,
};
use crate::config::{Config, QueueConfig};
use crate::db;
use crate::disk::{gb_of, FreeSpace, GB};
use crate::error::{ConductorError, Result};
use crate::github::IssueStartFacts;
use crate::queue::assignments::{every_source, winner, Runs};
use crate::queue::base_check::{lane_key, with_base_conflict_note};
use crate::queue::check::{
    self, check_end, check_not_started, CheckEnd, CHECK_REFRESH_EVERY, CHECK_RUN_GONE,
    CHECK_WORKFLOW, MAX_REREADS_PER_TICK, ONLY_GITHUB, RULES_FILE,
};
use crate::queue::conflict_wait::{
    ahead_of, conflict_reason, never_ahead_by_state, pair_key, TrialMerge,
};
use crate::queue::pool_wait::{merge_at_gate, syncs_base};
use crate::queue::pools::limit_of;
use crate::queue::priority::{
    combine, effective_rank, pr_opened, pr_read_run, rank_key, PoolRanking, TableRanking, Waiting,
    MAX_RANK,
};
use crate::queue::readiness::{evaluate_with, start_held_by_merge, BlockerAnswer};
use crate::queue::release_wait::waiting_text;
use crate::queue::run_ops::{tree_hold, tree_is_held, TreeHold};
use crate::queue::runner::{
    approved_ending, continue_fix_inputs, finish_workflow, handoff_end, handoff_inputs, held_until,
    merge_end, merge_inputs, note_fix_inputs, run_end_of, run_inputs, start_failure_is_transient,
    unreadable_merge_holds, ApprovedEnding, ConflictWait, DiskHold, HandoffEnd, MergeEnd,
    PrepareAgain, RunEnd, DEFAULT_HOLD_SECS, MERGE_WORKFLOW, PREPARE_WORKFLOW, READINESS_EVERY,
};
use crate::queue::start_hold::{self, StartHoldRecord};
use crate::queue::store::{show, ticket_facts, AnswerFrom, Answers, ReadError, Stores};
use crate::queue::transient_retry;
use crate::queue::{
    merge_def, uses_split, worktree_branch, CheckState, LiveItem, MergeLookup, QueueItem,
    QueueState, SignOff, Verdict,
};
use crate::repo::{slug_by_id, Repo, RepoManager};
use crate::usage::admission::AdmissionDecision;
use crate::workflow::{classify_run_at, get_run_place, set_run_place, RunClass};

type HostResult<T> = std::result::Result<T, QueueError>;

/// How often a payload write is tried again when the item changed under it.
const EDIT_TRIES: usize = 3;

/// Whether the next send-back of `item` to prepare parks it for a person instead: it was sent back
/// [`MAX_SEND_BACKS_TO_PREPARE`] times since a person last retried it. runkon decides it the same
/// way; conductor words the park's reason, and leaves such an item its runs.
fn at_send_back_limit(item: &RunkonItem) -> bool {
    let counted = item
        .send_backs_to(&PREPARE_PHASE.into())
        .filter(|record| record.counted)
        .count();
    counted >= MAX_SEND_BACKS_TO_PREPARE as usize
}

/// runkon's reason for sending `item` back to prepare because of `again` (#4351). At the limit it
/// is the reason of the park, so it says what a person can do.
pub(super) fn send_back_reason(item: &RunkonItem, again: &PrepareAgain) -> SendBackReason {
    let text = if at_send_back_limit(item) {
        format!(
            "{}; it was sent back {MAX_SEND_BACKS_TO_PREPARE} times in a row, so look at the PR, \
             then retry it to prepare it again",
            again.text
        )
    } else {
        again.text.clone()
    };
    let details = SendBackDetails {
        files: again.files.clone(),
        checks: again.checks.clone(),
    };
    SendBackReason::new(again.kind.as_str(), text)
        .with_details(details.to_json())
        .starting(SendBackStart::Continue)
}

/// The workflow `item`'s `merge` phase runs: `merge-prepared` after its `prepare` phase, or the
/// one-run `verify-and-merge` for an item without one (#4217).
pub(super) fn merge_workflow(item: &RunkonItem) -> &'static str {
    finish_workflow(has_prepare(item), true)
}

/// Why an item in a repo without `merge-prepared` doesn't prepare: the driver moves it to merge
/// with `verify-and-merge` after the poll.
const NO_SPLIT: &str = "its repo's pipeline has no merge-prepared, so it merges with \
     verify-and-merge in the merge lane";

/// Why an item stored before the `prepare` phase, in a repo with `merge-prepared`, doesn't merge
/// yet: the driver moves it to prepare after the poll.
const PREPARES_FIRST: &str = "it is prepared with prepare-merge first";

/// Why an item claimed for its ticket run doesn't start.
const SENT_BACK_TO_CHECK: &str = "its ticket is checked again first";

/// A connection from [`ConductorQueueHost::open`], which goes back to the host when dropped.
pub(super) struct PooledConnection<'a> {
    /// `None` only while it is dropped.
    conn: Option<Connection>,
    idle: &'a Mutex<Vec<Connection>>,
}

impl Deref for PooledConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("a connection is taken back only on drop")
    }
}

impl Drop for PooledConnection<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.idle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(conn);
        }
    }
}

/// Why an item can't be shown as conductor's.
enum ViewError {
    /// Its stored data can't be read, now or later.
    Unreadable(ConductorError),
    /// The database or the store failed, which may pass.
    Failed(QueueError),
}

impl From<ReadError> for ViewError {
    fn from(e: ReadError) -> Self {
        match e {
            ReadError::Unreadable(e) => Self::Unreadable(e),
            ReadError::Failed(e) => Self::Failed(host_error(e)),
        }
    }
}

impl From<ViewError> for QueueError {
    fn from(e: ViewError) -> Self {
        match e {
            ViewError::Unreadable(e) => host_error(e),
            ViewError::Failed(e) => e,
        }
    }
}

/// Conductor's [`QueueHost`]. It works on the database at `db` and never falls back to the
/// default one.
pub struct ConductorQueueHost {
    pub(super) db: PathBuf,
    /// Connections to `db` not in use, so that it is opened and migrated only when every one is.
    idle: Mutex<Vec<Connection>>,
    pub(super) config: Config,
    pub(super) store: Arc<dyn QueueStore>,
    pub(super) launcher: Arc<dyn QueueLauncher>,
    lookup: Mutex<Box<dyn MergeLookup + Send>>,
    phases: Phases,
    /// Which rank each stage has among a pool's waiters (#4227).
    ranking: Arc<dyn PoolRanking>,
    /// How much space a file system has free (#4449). Tests set a fake.
    free_space: Mutex<FreeSpace>,
    state: Mutex<HostState>,
}

/// The reading of free space a host starts with: the file system's own. In this crate's unit
/// tests every disk has room, so that no test depends on the machine's disk, unless the test sets
/// a reading of its own ([`ConductorQueueHost::set_free_space`]).
fn default_free_space() -> FreeSpace {
    #[cfg(test)]
    {
        Arc::new(|_: &std::path::Path| -> std::io::Result<u64> { Ok(u64::MAX) })
    }
    #[cfg(not(test))]
    {
        Arc::new(crate::disk::free_bytes)
    }
}

/// A usage refusal that still holds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UsageHold {
    until: DateTime<Utc>,
    reason: String,
}

/// A ticket read from its tracker.
#[derive(Debug, Clone)]
struct TicketRead {
    at: DateTime<Utc>,
    /// The ticket's `synced_at` then.
    synced: Option<String>,
    /// Its fingerprint, or why it couldn't be read.
    value: std::result::Result<String, String>,
}

/// The longest settling time, one year: a larger `[queue] recheck_after_seconds` counts as this,
/// so that the time it ends can always be computed.
const MAX_RECHECK_AFTER_SECS: u64 = 365 * 24 * 60 * 60;

/// A held ticket that changed (#4005): the fingerprint it changed to, unchanged since `since`.
/// Its check runs again once that is `[queue] recheck_after_seconds` ago.
#[derive(Debug, Clone)]
struct Settling {
    fingerprint: String,
    since: DateTime<Utc>,
    /// The time passed and runkon was let check it again, which it does in this poll.
    released: bool,
}

/// The queue as the store has it, in queue order, each item also as conductor shows it.
#[derive(Debug, Default)]
pub(super) struct Snapshot {
    pub(super) items: Vec<RunkonItem>,
    /// `items`, one for one.
    pub(super) views: Vec<QueueItem>,
    /// The ids of the `merging` items whose run waits for a person at a gate.
    at_gate: HashSet<String>,
    live: OnceLock<HashMap<String, LiveItem>>,
}

impl Snapshot {
    /// Each queued ticket's item, for the readiness rule.
    pub(super) fn live_items(&self) -> &HashMap<String, LiveItem> {
        self.live.get_or_init(|| {
            self.views
                .iter()
                .map(|view| (view.ticket_id.clone(), LiveItem::from(view)))
                .collect()
        })
    }

    /// Whether the merge run of the item `id` waits for a person at a gate. Read from the run:
    /// runkon records a gate's answer only after that poll's starts.
    pub(super) fn merge_at_gate(&self, id: &str) -> bool {
        self.at_gate.contains(id)
    }

    pub(super) fn pairs(&self) -> impl Iterator<Item = (&RunkonItem, &QueueItem)> {
        self.items.iter().zip(&self.views)
    }
}

/// What the host keeps in memory. A restart asks again for all of it.
#[derive(Default)]
pub(super) struct HostState {
    /// The time of the poll going on.
    now: Option<DateTime<Utc>>,
    snapshot: Option<Arc<Snapshot>>,
    /// What a snapshot reads about each item besides the item itself, so that one rebuilt after
    /// a write asks nothing twice. Kept until the poll ends or something happens to the item.
    facts: HashMap<ItemId, RowFacts>,
    labels: HashMap<ItemId, ItemLabel>,
    /// A refused ticket run or check holds both (#3875) ...
    run_hold: Option<UsageHold>,
    /// ... and a refused merge holds merges too.
    merge_hold: Option<UsageHold>,
    /// The admission of the run an item is about to start, or why the check failed.
    admitted: HashMap<ItemId, std::result::Result<AdmissionDecision, StartProblem>>,
    /// This poll's merge admission, per repo id.
    merge_admitted: HashMap<String, std::result::Result<AdmissionDecision, StartProblem>>,
    reads: HashMap<ItemId, TicketRead>,
    /// The held tickets that changed and wait for their edits to settle before their check.
    settling: HashMap<ItemId, Settling>,
    /// The parked tickets read again in this poll.
    rereads: usize,
    /// The tickets whose labels and author were read from GitHub in this poll (#4600).
    start_reads_made: usize,
    base_fetched: HashMap<(String, String), DateTime<Utc>>,
    checkout_synced: HashMap<String, DateTime<Utc>>,
    blockers_input_missing_logged: HashSet<String>,
    lookup_forgotten: Option<DateTime<Utc>>,
    /// An item moved since the lookups were last forgotten.
    moved: bool,
    /// The step an item's run failed at, for the notice of its park.
    failed_steps: HashMap<ItemId, String>,
    /// A base check runs (#3934), and the lanes ([`lane_key`]) whose merges wait for one.
    pub(super) base_check_busy: bool,
    pub(super) base_check_lanes: HashSet<String>,
    /// Whether the tickets that block an item waiting to run are done, as this poll found.
    unblocked: HashMap<ItemId, bool>,
    /// What GitHub answered about each blocker of the items [`QueueHost::blocker`] evaluated in
    /// this poll, for the blockers stored as done (#4399).
    answers: HashMap<ItemId, Vec<(String, BlockerAnswer)>>,
    /// Items whose merge run completed since the driver last asked.
    pub(super) merged: Vec<QueueItem>,
    /// Whether each item's repo has `merge-prepared` (#4217), and when that was read: it is read
    /// again every [`READINESS_EVERY`].
    split: HashMap<ItemId, (bool, DateTime<Utc>)>,
    /// The items whose ticket run opened its PR, as this poll found (#4227): their waiters rank
    /// as `review`. Read in [`ConductorQueueHost::begin_poll`], as
    /// [`QueueHost::pool_priority`] may not read anything itself.
    pr_open: HashSet<ItemId>,
    /// The ticket runs seen with their PR open, which aren't asked again.
    pr_runs: HashSet<String>,
    /// Each item's repo slug, which picks its `[repos.<slug>.queue.priority]`.
    repo_slugs: HashMap<ItemId, String>,
    /// What the release watch last found of each release that items wait for (#3819), in words,
    /// by repo id and version. The start check reads it; only the driver's throttled pass asks
    /// `gh` and `git`.
    pub(super) release_states: HashMap<(String, String), String>,
    /// What to do before the items of each branch start, by repo id and base, when the branch's
    /// pipeline base needs a newer conductor than the runner (#3819).
    pub(super) needs_conductor: HashMap<(String, String), String>,
    /// The queue pause as this poll read it (#3911), read once in
    /// [`ConductorQueueHost::begin_poll`] so neither the start check nor the pool ranking reads
    /// it per item. `None` until a poll has read it. A failed read is kept as its message.
    pause: Option<std::result::Result<Option<crate::queue::QueuePause>, String>>,
    /// The items a `--except` pause in force names, as this poll found.
    excepted: HashSet<ItemId>,
    /// The disk space hold in force (#4449), as the last check found.
    disk_hold: Option<DiskHold>,
    /// The failed free-space reading logged last, per path, so that one that lasts is logged once.
    disk_errors: HashMap<PathBuf, String>,
    /// What each trial merge of two PR heads found (#4587), by [`pair_key`], kept across polls so
    /// that unchanged heads are never tried again. A poll keeps only the pairs whose heads the
    /// poll before it read.
    trials: HashMap<(String, String), Trial>,
    /// Each item's PR head that was read, by item id, kept across polls while what it was read
    /// from (the item's state and its worktree's branch) is unchanged and it is younger than
    /// [`HEAD_REFRESH_EVERY`], so that most polls run no git command. A push to the branch moves
    /// the head without changing either, so the age bounds how long an old head is used. Only a
    /// head that was read is kept: a failed or empty read is tried again at the next poll.
    heads: HashMap<String, (HeadStamp, String)>,
    /// The items whose PR head this poll used, so the trials of heads no poll uses are dropped.
    heads_used: HashSet<String>,
    /// The items whose missing PR head was logged, so that one that lasts is logged once.
    headless_logged: HashSet<String>,
    /// The `approved` items this poll kept from preparing because their PR conflicts with an item
    /// ahead (#4587), with that item, by item id. The driver notes them for `queue status`.
    conflict_waits: HashMap<String, String>,
    /// How many failed trial merges were logged, for the tests.
    #[cfg(test)]
    trial_warnings: usize,
    /// What was last read of each unstarted ticket's labels and author (#4600), for its start
    /// holds.
    start_reads: HashMap<ItemId, StartRead>,
    /// The build of conductor of each base branch (#4752), by repo id and base, as the driver's
    /// pass found it: why a new run waits, and the build runs get.
    pub(super) branch_builds: HashMap<(String, String), LaneBuildView>,
    /// The build each item's last run started or resumed with, by item id, which pruning keeps.
    pub(super) build_users: HashMap<String, PathBuf>,
}

/// What the start check and the launches read of a base branch's build (#4752).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LaneBuildView {
    /// Why a new run on the branch doesn't start: its build runs, or failed. `None` starts it.
    pub hold: Option<String>,
    /// The item parked for the failed build, which the hold doesn't name.
    pub parked: Option<ItemId>,
    /// The build that runs started and resumed on the branch get.
    pub ready: Option<PathBuf>,
}

/// What was last read of a ticket's labels and author (#4600).
#[derive(Debug, Clone)]
struct StartRead {
    /// When it was last asked.
    at: DateTime<Utc>,
    /// The ticket's `synced_at` then: a sync that saw it since reads it again.
    synced: Option<String>,
    /// The last read that succeeded, if any.
    facts: Option<IssueStartFacts>,
    /// Why the last read failed; `None` when it succeeded.
    failed: Option<String>,
}

/// What a [`StartRead`] says of a ticket.
struct StartJudgement {
    holds: Vec<start_hold::TicketHold>,
    /// Why the read failed, when it did.
    failed: Option<String>,
}

/// How many tickets' labels and authors the runner reads from GitHub in one poll (#4600). A
/// ticket past it waits for the next poll, so that a long queue doesn't start dozens of `gh`
/// calls in one.
pub(super) const MAX_START_READS_PER_TICK: usize = 10;

/// How long a PR head that was read is used before it is read again, because a push to the
/// branch moves it without any change the queue sees.
pub(super) const HEAD_REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What a PR head was read from: the item's state and its worktree's branch, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeadStamp {
    state: QueueState,
    branch: String,
    read_at: DateTime<Utc>,
}

impl HeadStamp {
    /// Whether a head read under `self` is still the head of `view` on `branch` at `now`.
    fn holds(&self, view: &QueueItem, branch: &str, now: DateTime<Utc>) -> bool {
        let every = chrono::Duration::seconds(HEAD_REFRESH_EVERY.as_secs() as i64);
        self.state == view.state && self.branch == branch && now - self.read_at < every
    }
}

/// What a trial merge of two PR heads found (#4587). One that failed holds nothing, and is
/// remembered so that it is logged once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trial {
    Clean,
    Conflicts,
    Failed,
}

/// The shortest time between two forgets of the GitHub lookups after an item moved: the default
/// `poll_secs`, so a poll the wake signal starts never asks GitHub more often than the runner did
/// when it polled every 10 seconds (#4130). Without a move, the lookups are forgotten every
/// [`READINESS_EVERY`].
pub(super) const MOVED_FORGET_GAP: std::time::Duration = std::time::Duration::from_secs(10);

/// Why a phase couldn't start, for [`QueueHost::start_failed`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartProblem {
    /// The ticket needs no check, or can't have one: it goes on with this record.
    Unchecked(CheckRecord),
    /// The item parks at once with this reason.
    Park(String),
    /// The start failed. `may_pass` when waiting could fix it.
    Failed { message: String, may_pass: bool },
}

impl fmt::Display for StartProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchecked(record) => f.write_str(
                record
                    .note
                    .as_deref()
                    .unwrap_or("the ticket needs no check"),
            ),
            Self::Park(reason) => f.write_str(reason),
            Self::Failed { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for StartProblem {}

impl StartProblem {
    fn failed(message: String, e: &ConductorError) -> Self {
        Self::Failed {
            message,
            may_pass: start_failure_is_transient(e),
        }
    }

    fn into_error(self) -> QueueError {
        QueueError::host_source("the phase can't start", self)
    }

    /// The problem `error` carries, if the host raised it.
    fn of(error: &QueueError) -> Option<&Self> {
        std::error::Error::source(error)?.downcast_ref()
    }
}

/// What passes by itself: a busy database, and a `gh` call or lookup that failed on the network
/// (no network yet after a login, GitHub out of reach). Such a start is tried again at the next
/// poll, and counts as no failed start, so no item is parked for it.
fn passes_by_itself(e: &ConductorError) -> bool {
    match e {
        ConductorError::Database(rusqlite::Error::SqliteFailure(f, _)) => {
            matches!(f.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        }
        ConductorError::GhCli(failure) => conductor_base::retry::is_transient(failure),
        ConductorError::TicketSync(text) => conductor_base::retry::is_transient_text(text),
        _ => false,
    }
}

/// `e`, which stopped a start, for runkon: `message` says it to a person.
fn start_error(message: String, e: &ConductorError) -> QueueError {
    if passes_by_itself(e) {
        QueueError::transient(message)
    } else {
        StartProblem::failed(message, e).into_error()
    }
}

pub(super) fn host_error(e: ConductorError) -> QueueError {
    QueueError::host(e.to_string())
}

fn unchecked(note: impl Into<String>) -> CheckRecord {
    CheckRecord {
        state: Some(CheckState::Failed),
        note: Some(note.into()),
        ..CheckRecord::default()
    }
}

/// The note of a held ticket that changed and waits for its edits to settle (#4005).
fn settling_note(wait: chrono::Duration) -> String {
    format!(
        "changed: checked again once it has been unchanged for {}s",
        wait.num_seconds()
    )
}

/// The park reason of a ticket found ready by a check during which it changed (#4005).
pub(super) const CHANGED_DURING_CHECK: &str = "changed while it was being checked: it is checked \
     again once its edits settle, and doesn't start before then";

/// Whether another failure of `item`'s phase parks it.
fn is_last_try(item: &RunkonItem) -> bool {
    tries(item) >= item.max_attempts
}

/// Which failure of `item` the next one is: of its attempts, or of the starts of its run.
fn tries(item: &RunkonItem) -> u32 {
    let starts = match &item.phase {
        PhaseState::InPhase { memo, .. } => memo.starts.as_ref().map_or(0, |s| s.failed),
        _ => 0,
    };
    let attempts = u32::try_from(item.attempts.len()).unwrap_or(u32::MAX);
    attempts.max(starts).saturating_add(1)
}

/// Why a start waits while the new base is brought into the approved PRs of its lane.
fn base_check_wait(view: &QueueItem) -> String {
    format!(
        "the new {} is being brought into the approved PRs",
        view.base_branch
    )
}

/// What an item held for a person says: the rule's `reason`.
fn person_merges(reason: &str) -> String {
    format!("a person merges it: {reason}")
}

/// What a handed-off item says where its merge or preparation would start (#4076): the rule's
/// `reason`.
fn handed_off_text(reason: &str) -> String {
    format!("it is handed off, and a person merges it: {reason}")
}

/// The workflow of `item`'s hand-off (#4076), which its `handoff` phase runs.
fn handoff_workflow(item: &RunkonItem) -> Option<&str> {
    item.payload
        .handed_off
        .as_ref()
        .and_then(|h| h.workflow.as_deref())
}

/// The run a retry resumes, when `item`'s next start is one.
fn resumed_run(item: &RunkonItem) -> Option<&str> {
    match &item.phase {
        PhaseState::InPhase { resume, .. } => resume.as_ref().map(|r| r.run_id.as_str()),
        _ => None,
    }
}

/// The run of `item` whose pool counts for `phase`: the one that goes on, or that a retry
/// resumes.
fn kept_run<'a>(item: &'a RunkonItem, phase: &PhaseDef) -> Option<&'a str> {
    match &item.phase {
        PhaseState::InPhase {
            name,
            step: PhaseStep::Running | PhaseStep::Gated { .. },
            run_id,
            ..
        } if *name == phase.name => run_id.as_deref(),
        PhaseState::InPhase {
            name,
            step: PhaseStep::Waiting,
            resume,
            ..
        } if *name == phase.name => resume.as_ref().map(|r| r.run_id.as_str()),
        _ => None,
    }
}

/// The pool the rules assign a new run of `workflow` on `base_branch` of the repo, else
/// `unassigned`.
fn assigned_pool(
    conn: &Connection,
    queue: &QueueConfig,
    workflow: &str,
    repo_id: &str,
    base_branch: &str,
    now: DateTime<Utc>,
    unassigned: impl FnOnce() -> Result<PoolKey>,
) -> Result<PoolKey> {
    let assigned = PoolLookup::new(conn, queue, now, &mut PoolFacts::default()).assigned(
        workflow,
        repo_id,
        base_branch,
    )?;
    match assigned {
        Some(pool) => Ok(pool),
        None => unassigned(),
    }
}

/// The pool `item` takes its place in for `phase`. A run that goes on, or that a retry resumes,
/// keeps the pool it started with. A new one gets the assigned pool. The runner's host and the
/// queue's readers ([`crate::queue::ops`]) both ask this, so they name the same pool.
pub(in crate::queue) fn phase_pool(
    conn: &Connection,
    queue: &QueueConfig,
    item: &RunkonItem,
    phase: &PhaseDef,
    now: DateTime<Utc>,
) -> Result<PoolKey> {
    PoolLookup::new(conn, queue, now, &mut PoolFacts::default()).phase_pool(item, phase)
}

/// What [`phase_pool`] reads, kept as it is read: the pools that runs keep, the slugs of repos
/// and the assignments of every source. Asked about many items, it reads each fact once, and
/// [`Self::read`] reads those of a list of items at once, so that `queue status` asks the pool of
/// each item in a fixed number of queries (#4666). Kept for one moment only: the live
/// assignments are those of that moment.
#[derive(Debug, Default)]
pub(in crate::queue) struct PoolFacts {
    /// The pool each run keeps, by run ID; `None` for a run without one, or that doesn't exist.
    run_pools: HashMap<String, Option<PoolKey>>,
    /// The slug of each repo, by repo ID.
    slugs: HashMap<String, String>,
    /// The assignments of all three sources ([`crate::queue::assignments::every_source`]).
    assignments: Option<Vec<crate::queue::assignments::Assignment>>,
}

impl PoolFacts {
    /// The pools the runs of `items` keep and the slugs of their repos, in two queries however
    /// many items there are. The assignments are read at the first question that needs them.
    pub(in crate::queue) fn read(conn: &Connection, items: &[&RunkonItem]) -> Result<Self> {
        // The runs a phase may keep ([`kept_run`]): the one it runs, or the one a retry resumes.
        let runs = db::unique_ids(
            items
                .iter()
                .flat_map(|item| match &item.phase {
                    PhaseState::InPhase { run_id, resume, .. } => [
                        run_id.as_deref(),
                        resume.as_ref().map(|r| r.run_id.as_str()),
                    ],
                    _ => [None, None],
                })
                .flatten(),
        );
        let mut places = crate::workflow::manager::place::get_run_places(conn, &runs)?;
        let run_pools: HashMap<String, Option<PoolKey>> = runs
            .iter()
            .map(|id| {
                (
                    id.to_string(),
                    places.remove(*id).and_then(|place| place.pool),
                )
            })
            .collect();
        let repos = db::unique_ids(items.iter().map(|item| item.payload.repo_id.as_str()));
        let slugs: Vec<(String, String)> = db::query_by_ids(
            conn,
            "SELECT id, slug FROM repos WHERE id IN (SELECT value FROM json_each(:ids))",
            &repos,
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Self {
            run_pools,
            slugs: slugs.into_iter().collect(),
            assignments: None,
        })
    }
}

/// [`phase_pool`]'s rule, with its facts from [`PoolFacts`]: those kept there, else read from the
/// database and kept.
pub(in crate::queue) struct PoolLookup<'a> {
    conn: &'a Connection,
    queue: &'a QueueConfig,
    now: DateTime<Utc>,
    facts: &'a mut PoolFacts,
}

impl<'a> PoolLookup<'a> {
    pub(in crate::queue) fn new(
        conn: &'a Connection,
        queue: &'a QueueConfig,
        now: DateTime<Utc>,
        facts: &'a mut PoolFacts,
    ) -> Self {
        Self {
            conn,
            queue,
            now,
            facts,
        }
    }

    /// [`phase_pool`] of `item`.
    pub(in crate::queue) fn phase_pool(
        &mut self,
        item: &RunkonItem,
        phase: &PhaseDef,
    ) -> Result<PoolKey> {
        let kind = run_kind(&phase.name);
        let payload = &item.payload;
        if let Some(run_id) = kept_run(item, phase) {
            return match self.run_pool(run_id)? {
                Some(pool) => Ok(pool),
                None => self.unassigned_pool(payload, kind),
            };
        }
        let workflow = match kind {
            RunKind::Ticket => payload.workflow.as_str(),
            RunKind::Merge => merge_workflow(item),
            RunKind::Handoff => handoff_workflow(item).unwrap_or(phase.workflow.as_str()),
            RunKind::Check | RunKind::Prepare => phase.workflow.as_str(),
        };
        match self.assigned(workflow, &payload.repo_id, &payload.base_branch)? {
            Some(pool) => Ok(pool),
            None => self.unassigned_pool(payload, kind),
        }
    }

    /// The pool the rules assign a new run of `workflow` on `base_branch` of the repo `repo_id`;
    /// `None` when they assign none ([`assigned_pool`]).
    fn assigned(
        &mut self,
        workflow: &str,
        repo_id: &str,
        base_branch: &str,
    ) -> Result<Option<PoolKey>> {
        // As `resolve` reads them: the repo's slug, then the assignments.
        let slug = self.slug(repo_id)?;
        let assigned = match &self.facts.assignments {
            Some(all) => winner(all.clone(), workflow, Some(&slug), Runs::Queue),
            None => {
                let all = every_source(self.conn, self.queue, self.now)?;
                let assigned = winner(all.clone(), workflow, Some(&slug), Runs::Queue);
                self.facts.assignments = Some(all);
                assigned
            }
        };
        Ok(assigned.key_for_item(&slug, base_branch))
    }

    /// [`unassigned_pool`](super::item::unassigned_pool) of `item`.
    fn unassigned_pool(&mut self, item: &ConductorItem, kind: RunKind) -> Result<PoolKey> {
        unassigned_pool_with(item, kind, |repo_id| self.slug(repo_id))
    }

    /// The pool the run `run_id` keeps ([`get_run_place`]).
    fn run_pool(&mut self, run_id: &str) -> Result<Option<PoolKey>> {
        if let Some(pool) = self.facts.run_pools.get(run_id) {
            return Ok(pool.clone());
        }
        let pool = get_run_place(self.conn, run_id)?.pool;
        self.facts
            .run_pools
            .insert(run_id.to_string(), pool.clone());
        Ok(pool)
    }

    /// The slug of the repo `repo_id` ([`slug_by_id`]).
    fn slug(&mut self, repo_id: &str) -> Result<String> {
        if let Some(slug) = self.facts.slugs.get(repo_id) {
            return Ok(slug.clone());
        }
        let slug = slug_by_id(self.conn, repo_id)?;
        self.facts.slugs.insert(repo_id.to_string(), slug.clone());
        Ok(slug)
    }
}

impl ConductorQueueHost {
    /// A host over the queue in `store` and conductor's database at `db`. The two may be one
    /// file.
    pub fn new(
        db: PathBuf,
        config: Config,
        store: Arc<dyn QueueStore>,
        launcher: Arc<dyn QueueLauncher>,
        lookup: Box<dyn MergeLookup + Send>,
    ) -> Self {
        let ranking = Arc::new(TableRanking::from_config(&config));
        Self {
            db,
            idle: Mutex::default(),
            config,
            store,
            launcher,
            lookup: Mutex::new(lookup),
            phases: phases(),
            ranking,
            free_space: Mutex::new(default_free_space()),
            state: Mutex::default(),
        }
    }

    /// Read free space with `free_space` from now on (#4449): a fake in tests.
    #[cfg(test)]
    pub(super) fn set_free_space(&self, free_space: FreeSpace) {
        *self.free_space.lock().unwrap_or_else(|e| e.into_inner()) = free_space;
    }

    /// The disk space hold in force (#4449), as the last check found.
    pub(super) fn disk_hold(&self) -> Option<DiskHold> {
        self.state().disk_hold.clone()
    }

    /// Read the free space on the file systems of `[general] workspace_root` and of the temp
    /// folder at `now`, and hold new work while one of them has less than `[queue]
    /// min_free_disk_gb` (#4449). The worktrees' path is named when both are short. A hold keeps
    /// the time it began; a new one takes it from `stored`, the hold the runner's notes had, when
    /// that names the same path, so that a restart in one hold is one hold. A reading that fails
    /// is logged, once while it fails the same way, and holds nothing. At `0` nothing is read.
    /// Returns the hold when one began.
    pub(super) fn check_disk(
        &self,
        now: DateTime<Utc>,
        stored: impl FnOnce() -> Option<DiskHold>,
    ) -> Option<DiskHold> {
        let min = self.config.queue.min_free_disk_gb;
        if min == 0 {
            let mut state = self.state();
            state.disk_hold = None;
            state.disk_errors.clear();
            return None;
        }
        let limit = min.saturating_mul(GB);
        let read = self
            .free_space
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let paths = [
            self.config.general.workspace_root.clone(),
            std::env::temp_dir(),
        ];
        let readings: Vec<(PathBuf, std::io::Result<u64>)> = paths
            .into_iter()
            .map(|path| {
                let free = read(&path);
                (path, free)
            })
            .collect();
        let mut short = None;
        {
            let mut state = self.state();
            for (path, free) in &readings {
                match free {
                    Ok(free) => {
                        state.disk_errors.remove(path);
                        if *free < limit && short.is_none() {
                            short = Some((path.clone(), *free));
                        }
                    }
                    Err(e) => {
                        let text = e.to_string();
                        if state.disk_errors.get(path) != Some(&text) {
                            tracing::warn!(
                                "queue: reading the free space of {}: {text}; it holds nothing",
                                path.display()
                            );
                            state.disk_errors.insert(path.clone(), text);
                        }
                    }
                }
            }
            if short.is_none() {
                if let Some(hold) = state.disk_hold.take() {
                    tracing::info!(
                        "queue: there is disk space again, after {}",
                        hold.describe()
                    );
                }
                return None;
            }
        }
        let (path, free) = short?;
        let path = path.display().to_string();
        let existing = self.disk_hold();
        // The stored hold changes only when what it shows does, so that a few bytes written
        // aren't a change of the queue for its watchers.
        if existing
            .as_ref()
            .is_some_and(|hold| hold.path == path && hold.free_gb == gb_of(free))
        {
            return None;
        }
        let began = existing.is_none();
        let since = match existing {
            Some(hold) => hold.since,
            None => stored()
                .filter(|hold| hold.path == path)
                .map_or_else(|| now.to_rfc3339(), |hold| hold.since),
        };
        let hold = DiskHold {
            path,
            free_gb: gb_of(free),
            free_bytes: free,
            min_free_gb: min,
            since,
        };
        if began {
            tracing::warn!("queue: nothing new starts: {}", hold.describe());
        }
        self.state().disk_hold = Some(hold.clone());
        began.then_some(hold)
    }

    /// The host with another ranking of pool waiters than the config's.
    pub fn with_ranking(mut self, ranking: Arc<dyn PoolRanking>) -> Self {
        self.ranking = ranking;
        self
    }

    pub(super) fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask `question` of the GitHub lookup. Nothing else may be asked meanwhile.
    pub(super) fn with_lookup<T>(&self, question: impl FnOnce(&dyn MergeLookup) -> T) -> T {
        let lookup = self.lookup.lock().unwrap_or_else(|e| e.into_inner());
        question(&**lookup)
    }

    pub(super) fn open(&self) -> Result<PooledConnection<'_>> {
        let idle = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let conn = match idle {
            Some(conn) => conn,
            None => db::open_database(&self.db)?,
        };
        Ok(PooledConnection {
            conn: Some(conn),
            idle: &self.idle,
        })
    }

    fn conn(&self) -> HostResult<PooledConnection<'_>> {
        self.open().map_err(host_error)
    }

    /// [`Self::conn`] for a start, which a busy database only puts off.
    fn conn_to_start(&self) -> HostResult<PooledConnection<'_>> {
        self.open()
            .map_err(|e| start_error(format!("opening the database: {e}"), &e))
    }

    pub(super) fn now(&self) -> DateTime<Utc> {
        self.state().now.unwrap_or_else(Utc::now)
    }

    /// Start a poll at `now`: forget what holds for one poll only, and read the names
    /// [`QueueHost::describe`] shows, which may not read anything itself.
    pub(super) fn begin_poll(&self, conn: &Connection, now: DateTime<Utc>) -> HostResult<()> {
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        let moved_gap = chrono::Duration::seconds(MOVED_FORGET_GAP.as_secs() as i64);
        let forget = {
            let mut state = self.state();
            state.now = Some(now);
            state.snapshot = None;
            state.facts.clear();
            state.merge_admitted.clear();
            state.admitted.clear();
            state.rereads = 0;
            state.start_reads_made = 0;
            // The trials of heads the last poll used are kept (#4587).
            let used = std::mem::take(&mut state.heads_used);
            let heads: HashSet<String> = state
                .heads
                .iter()
                .filter(|(id, _)| used.contains(*id))
                .map(|(_, (_, head))| head.clone())
                .collect();
            state.heads.retain(|id, _| used.contains(id));
            state
                .trials
                .retain(|(a, b), _| heads.contains(a) && heads.contains(b));
            state.conflict_waits.clear();
            // A moved item makes the lookups old, but polls the wake signal starts must not ask
            // GitHub more often than polls every `poll_secs` did (#4130): `moved` waits for the
            // gap.
            let due = state
                .lookup_forgotten
                .is_none_or(|at| now - at >= every || (state.moved && now - at >= moved_gap));
            if due {
                state.moved = false;
                state.lookup_forgotten = Some(now);
            }
            due
        };
        // GitHub is asked afresh, or a merge made outside the queue would never show (#3880).
        if forget {
            self.with_lookup(|l| l.forget());
        }
        let snapshot = self.snapshot(conn)?;
        self.read_stages(conn, &snapshot, now);
        let labels = snapshot
            .pairs()
            .map(|(item, view)| {
                let label = ItemLabel {
                    title: view.ticket_title.clone(),
                    reference: Some(view.label()),
                };
                (item.id, label)
            })
            .collect();
        let mut state = self.state();
        state.labels = labels;
        let known: HashSet<ItemId> = snapshot.items.iter().map(|i| i.id).collect();
        state.reads.retain(|id, _| known.contains(id));
        state.settling.retain(|id, _| known.contains(id));
        state.failed_steps.retain(|id, _| known.contains(id));
        state.split.retain(|id, _| known.contains(id));
        let views: HashSet<&str> = snapshot.views.iter().map(|v| v.id.as_str()).collect();
        state
            .headless_logged
            .retain(|id| views.contains(id.as_str()));
        Ok(())
    }

    /// The `approved` items the last poll kept from preparing because their PR conflicts with an
    /// item ahead (#4587), in a stable order, for the runner's notes.
    pub(super) fn conflict_waits(&self) -> Vec<ConflictWait> {
        let mut waits: Vec<ConflictWait> = self
            .state()
            .conflict_waits
            .iter()
            .map(|(item_id, ahead_id)| ConflictWait {
                item_id: item_id.clone(),
                ahead_id: ahead_id.clone(),
            })
            .collect();
        waits.sort();
        waits
    }

    /// How many failed trial merges were logged (#4587).
    #[cfg(test)]
    pub(super) fn trial_warnings(&self) -> usize {
        self.state().trial_warnings
    }

    /// Read what [`QueueHost::pool_priority`] needs about the items of `snapshot`: whose ticket
    /// run opened its PR (a completed `push-and-pr` step), and each item's repo slug. A run seen
    /// with its PR open isn't asked again. A read that fails is logged, and the item ranks as
    /// before its PR until a later poll reads it.
    fn read_stages(&self, conn: &Connection, snapshot: &Snapshot, now: DateTime<Utc>) {
        let mut seen = std::mem::take(&mut self.state().pr_runs);
        let mut pr_open = HashSet::new();
        let mut runs = HashSet::new();
        for item in &snapshot.items {
            let Some(run) = pr_read_run(item) else {
                continue;
            };
            runs.insert(run);
            let opened = seen.contains(run)
                || pr_opened(conn, run).unwrap_or_else(|e| {
                    tracing::warn!("queue: reading whether run {run} opened its PR: {e}");
                    false
                });
            if opened {
                seen.insert(run.to_string());
                pr_open.insert(item.id);
            }
        }
        seen.retain(|run| runs.contains(run.as_str()));
        let slugs = snapshot
            .pairs()
            .map(|(item, view)| (item.id, view.repo_slug.clone()))
            .collect();
        let mut state = self.state();
        state.pr_runs = seen;
        state.pr_open = pr_open;
        state.repo_slugs = slugs;
        // The pause is read once here: a pool ranking and a start check only look it up.
        let pause = crate::queue::read_pause_at(conn, now).map_err(|e| {
            tracing::warn!("reading the queue pause failed: {e}");
            e.to_string()
        });
        state.excepted = match &pause {
            Ok(Some(pause)) if !pause.except.is_empty() => snapshot
                .pairs()
                .filter(|(_, view)| pause.excepts(view))
                .map(|(item, _)| item.id)
                .collect(),
            _ => HashSet::new(),
        };
        state.pause = Some(pause);
    }

    /// The whole queue, read once and again after a change the host makes or hears of. An item
    /// whose stored data can't be read is left out. A database or store failure is an error: a
    /// part of the queue is never taken for all of it.
    pub(super) fn snapshot(&self, conn: &Connection) -> HostResult<Arc<Snapshot>> {
        if let Some(snapshot) = self.state().snapshot.clone() {
            return Ok(snapshot);
        }
        let mut snapshot = Snapshot::default();
        let mut items = Vec::new();
        for stored in self.store.list()? {
            match stored.decode::<ConductorItem>() {
                Ok(item) => {
                    let known = self.state().facts.get(&item.id).cloned();
                    items.push((item, known));
                }
                Err(e) => tracing::warn!("queue: leaving out item {}: {e}", stored.id),
            }
        }
        let unknown = items.iter().filter(|(_, known)| known.is_none());
        let answers =
            Answers::read_all(&*self.store, unknown.map(|(item, _)| item)).map_err(host_error)?;
        for (item, known) in items {
            let read = known
                .map_or_else(|| self.facts(conn, &item, AnswerFrom::List(&answers)), Ok)
                .and_then(|facts| Ok((show(&item, facts.clone())?, facts)));
            match read {
                Ok((view, facts)) => {
                    self.state().facts.insert(item.id, facts);
                    snapshot.items.push(item);
                    snapshot.views.push(view);
                }
                Err(ViewError::Unreadable(e)) => {
                    tracing::warn!("queue: leaving out item {}: {e}", item.id);
                }
                Err(ViewError::Failed(e)) => {
                    return Err(QueueError::backend(format!(
                        "reading item {}: {e}",
                        item.id
                    )))
                }
            }
        }
        for view in &snapshot.views {
            if merge_at_gate(conn, view).map_err(host_error)? {
                snapshot.at_gate.insert(view.id.clone());
            }
        }
        let snapshot = Arc::new(snapshot);
        self.state().snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }

    /// `item` as conductor shows it. Whether a blocker is open isn't looked up, so one that waits
    /// to run is `ready`.
    /// The queue pause as this poll read it, or read now when no poll has (#3911).
    fn pause_now(
        &self,
        conn: &Connection,
        now: DateTime<Utc>,
    ) -> std::result::Result<Option<crate::queue::QueuePause>, String> {
        if let Some(read) = self.state().pause.clone() {
            return read;
        }
        crate::queue::read_pause_at(conn, now).map_err(|e| {
            tracing::warn!("reading the queue pause failed: {e}");
            e.to_string()
        })
    }

    pub(super) fn view(&self, conn: &Connection, item: &RunkonItem) -> HostResult<QueueItem> {
        let facts = self.facts(conn, item, AnswerFrom::Store)?;
        Ok(show(item, facts).map_err(ViewError::from)?)
    }

    /// What [`show`] needs that `item` doesn't hold.
    fn facts(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        answer: AnswerFrom<'_>,
    ) -> std::result::Result<RowFacts, ViewError> {
        Ok(ticket_facts(conn, &*self.store, item, None, answer)?)
    }

    pub(super) fn get(&self, id: &ItemId) -> HostResult<Option<RunkonItem>> {
        self.store.get(id)?.map(|s| s.decode()).transpose()
    }

    /// Change the stored item `id`, again on its newer state when something else changed it
    /// meanwhile, and deliver the events of the change. A change that changes nothing writes
    /// nothing. `None` when the item is gone.
    pub(super) fn update(
        &self,
        id: &ItemId,
        change: impl Fn(&mut RunkonItem) -> HostResult<Vec<QueueEvent>>,
    ) -> HostResult<Option<RunkonItem>> {
        for _ in 0..EDIT_TRIES {
            let Some(before) = self.get(id)? else {
                return Ok(None);
            };
            let mut item = before.clone();
            let events = change(&mut item)?;
            if item == before {
                return Ok(Some(item));
            }
            if let Fenced::Applied(stored) = self.store.update(&item.encode()?, self.now())? {
                self.state().snapshot = None;
                for event in &events {
                    self.deliver(event)?;
                }
                return Ok(Some(stored.decode()?));
            }
        }
        Err(QueueError::backend(format!(
            "item {id} kept changing while the host wrote it"
        )))
    }

    /// Remove `id`'s base-conflict mark (#4143), if it has one.
    pub(super) fn clear_base_conflict(&self, id: &ItemId) -> HostResult<()> {
        self.update(id, |item| {
            item.clear_base_conflict();
            Ok(Vec::new())
        })
        .map(|_| ())
    }

    /// [`Self::update`] for conductor's own data only.
    pub(super) fn edit(&self, id: &ItemId, change: impl Fn(&mut ConductorItem)) -> HostResult<()> {
        self.update(id, |item| {
            change(&mut item.payload);
            Ok(Vec::new())
        })
        .map(|_| ())
    }

    pub(super) fn repo(&self, conn: &Connection, repo_id: &str) -> Result<Repo> {
        RepoManager::new(conn, &self.config).get_by_id(repo_id)
    }

    /// Something happened to the queue: what was read of it is old.
    pub(super) fn saw(&self, event: &QueueEvent) {
        let moved = matches!(
            event,
            QueueEvent::PhaseDone { .. }
                | QueueEvent::PhaseSkipped { .. }
                | QueueEvent::PhaseReused { .. }
                | QueueEvent::ItemParked { .. }
                | QueueEvent::ItemSentBack { .. }
                | QueueEvent::ItemRetried { .. }
                | QueueEvent::ItemDone { .. }
                | QueueEvent::ItemRemoved { .. }
        );
        let mut state = self.state();
        state.snapshot = None;
        if let Some(id) = event.item() {
            state.facts.remove(id);
        }
        state.moved |= moved;
    }

    /// What [`QueueHost::blocker`] found since the last call, per item.
    pub(super) fn take_unblocked(&self) -> HashMap<ItemId, bool> {
        std::mem::take(&mut self.state().unblocked)
    }

    /// What GitHub answered about each blocker in [`QueueHost::blocker`] since the last call, per
    /// item (#4399).
    pub(super) fn take_answers(&self) -> HashMap<ItemId, Vec<(String, BlockerAnswer)>> {
        std::mem::take(&mut self.state().answers)
    }

    /// The step the last failed run of `id` failed at.
    pub(super) fn take_failed_step(&self, id: &ItemId) -> Option<String> {
        self.state().failed_steps.remove(id)
    }

    // -----------------------------------------------------------------------------------
    // Usage
    // -----------------------------------------------------------------------------------

    fn run_hold(&self, now: DateTime<Utc>) -> Option<UsageHold> {
        self.state().run_hold.clone().filter(|h| h.until > now)
    }

    /// A refused ticket run or check holds those until `until`.
    fn hold_runs(&self, until: DateTime<Utc>, reason: String) {
        self.state().run_hold = Some(UsageHold { until, reason });
    }

    /// Why `item`'s next check or ticket run can't start now for usage, or `None`. Asked when
    /// it starts and not for its pool: a started run whose gate was answered goes on whatever
    /// the usage. An admission check that fails for another reason is kept for
    /// [`QueueHost::prepare`], which can say why.
    fn run_refused(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        workflow: &str,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        if let Some(hold) = self.run_hold(now) {
            return Ok(Some(hold.reason));
        }
        let asked = (|| -> Result<Option<AdmissionDecision>> {
            if let Some(run_id) = resumed_run(item) {
                // One that is gone is `prepare`'s to report.
                return match crate::workflow::get_workflow_run(conn, run_id)? {
                    Some(run) => self.launcher.admit_resume(conn, &self.config, &run),
                    None => Ok(None),
                };
            }
            let repo = self.repo(conn, &item.payload.repo_id)?;
            self.launcher
                .admit(conn, &self.config, workflow, &repo)
                .map(Some)
        })();
        let admitted = match asked {
            Err(ConductorError::UsageAdmissionRefused(refused)) => {
                let until = held_until(&refused, now);
                self.hold_runs(until, refused.message.clone());
                return Ok(Some(refused.message));
            }
            Err(e) if passes_by_itself(&e) => return Err(host_error(e)),
            Err(e) => Some(Err(StartProblem::failed(
                format!("admission check for {}: {e}", self.label(conn, item)),
                &e,
            ))),
            Ok(decision) => decision.map(Ok),
        };
        let mut state = self.state();
        if !matches!(admitted, Some(Err(_))) {
            // A merge is smaller than a ticket run, so it would be admitted too.
            state.run_hold = None;
            state.merge_hold = None;
        }
        match admitted {
            Some(admitted) => state.admitted.insert(item.id, admitted),
            None => state.admitted.remove(&item.id),
        };
        Ok(None)
    }

    /// [`Self::run_refused`] for the ready check of `item`. A ticket that needs no check, or whose
    /// stored answer still fits its text, isn't held: no run starts for it.
    fn check_refused(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        if self
            .needs_no_check(conn, view)
            .map_err(host_error)?
            .is_some()
        {
            return Ok(None);
        }
        let refused = self.run_refused(conn, item, CHECK_WORKFLOW, now)?;
        if refused.is_some() && self.answer_still_fits(conn, item, now)? {
            return Ok(None);
        }
        Ok(refused)
    }

    /// Whether runkon will end `item`'s check with the stored answer, without a run. It won't
    /// when a person's retry asked for a new check or resumes the check's run.
    fn answer_still_fits(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        now: DateTime<Utc>,
    ) -> HostResult<bool> {
        let reusable = matches!(
            &item.phase,
            PhaseState::InPhase { resume: None, memo, .. } if !memo.forced
        );
        if !reusable {
            return Ok(false);
        }
        let Some(current) = self.due_fingerprint(conn, item, now).map_err(host_error)? else {
            return Ok(false);
        };
        let stored = self
            .store
            .remembered(&self.subject(item), &CHECK_PHASE.into())?;
        Ok(stored.is_some_and(|answer| answer.fingerprint == current))
    }

    /// The usage hold in force at `now` for ticket runs and checks: until when, and why.
    pub(super) fn usage_hold(&self, now: DateTime<Utc>) -> Option<(DateTime<Utc>, String)> {
        self.run_hold(now).map(|h| (h.until, h.reason))
    }

    /// Forget every usage refusal, so the next start asks again (`queue run` on a live runner).
    pub(super) fn clear_usage_holds(&self) {
        let mut state = self.state();
        state.run_hold = None;
        state.merge_hold = None;
        state.merge_admitted.clear();
    }

    /// Why a merge in repo `repo_id` can't start now for usage, or `None`. Asked of the admission
    /// check once per poll and repo. A merge has a hold of its own (#3875).
    fn merge_refused(
        &self,
        conn: &Connection,
        repo_id: &str,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        {
            let state = self.state();
            if let Some(hold) = state.merge_hold.as_ref().filter(|h| h.until > now) {
                return Ok(Some(hold.reason.clone()));
            }
            if state.merge_admitted.contains_key(repo_id) {
                return Ok(None);
            }
        }
        let asked = self.repo(conn, repo_id).and_then(|repo| {
            self.launcher
                .admit(conn, &self.config, MERGE_WORKFLOW, &repo)
        });
        let admitted = match asked {
            Err(ConductorError::UsageAdmissionRefused(refused)) => {
                let until = held_until(&refused, now);
                let hold = |until| UsageHold {
                    until,
                    reason: refused.message.clone(),
                };
                let mut state = self.state();
                // A ticket run is bigger than a merge, so it is held as well.
                let runs = state
                    .run_hold
                    .as_ref()
                    .map_or(until, |h| h.until.max(until));
                state.run_hold = Some(hold(runs));
                state.merge_hold = Some(hold(until));
                return Ok(Some(refused.message));
            }
            Err(e) if passes_by_itself(&e) => return Err(host_error(e)),
            Err(e) => Err(StartProblem::failed(
                format!("admission check for a merge: {e}"),
                &e,
            )),
            Ok(decision) => Ok(decision),
        };
        let mut state = self.state();
        if admitted.is_ok() {
            state.merge_hold = None;
            // A refused ticket run still waits for its own reset.
            state.run_hold = state.run_hold.take().filter(|h| h.until > now);
        }
        state.merge_admitted.insert(repo_id.to_string(), admitted);
        Ok(None)
    }

    /// The admission `item`'s start passed, or why the check of it failed. A `merge-prepared`
    /// run runs no agents and has none (#4217); `prepare-merge` has the merge's.
    fn admission(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
    ) -> std::result::Result<Option<AdmissionDecision>, StartProblem> {
        let state = self.state();
        match phase.name.as_str() {
            MERGE_PHASE if has_prepare(item) => None,
            MERGE_PHASE | PREPARE_PHASE => state.merge_admitted.get(&item.payload.repo_id),
            _ => state.admitted.get(&item.id),
        }
        .cloned()
        .transpose()
    }

    /// Whether `item`'s repo has `merge-prepared` ([`uses_split`]), read from its workflows at
    /// most every [`READINESS_EVERY`] per item.
    pub(super) fn has_split(&self, conn: &Connection, item: &RunkonItem) -> HostResult<bool> {
        let now = self.now();
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        if let Some((known, at)) = self.state().split.get(&item.id) {
            if now - *at < every {
                return Ok(*known);
            }
        }
        let view = self.view(conn, item)?;
        let split = uses_split(conn, &self.config, &view).map_err(host_error)?;
        self.state().split.insert(item.id, (split, now));
        Ok(split)
    }

    pub(super) fn label(&self, conn: &Connection, item: &RunkonItem) -> String {
        TicketNames::read(conn, &item.payload)
            .map(|n| format!("{}#{}", n.repo_slug, n.ticket_source_id))
            .unwrap_or_else(|_| item.payload.ticket_id.clone())
    }

    // -----------------------------------------------------------------------------------
    // The ready check
    // -----------------------------------------------------------------------------------

    /// Why `item` isn't checked at all: work on it exists already, or its tracker isn't GitHub.
    fn needs_no_check(&self, conn: &Connection, item: &QueueItem) -> Result<Option<CheckRecord>> {
        if item.worktree_id.is_some() || item.pr_number.is_some() {
            return Ok(Some(CheckRecord {
                state: Some(CheckState::Skipped),
                ..CheckRecord::default()
            }));
        }
        let source = crate::queue::retry::ticket_source_type(conn, item)?;
        Ok((source.as_deref() != Some("github")).then(|| unchecked(ONLY_GITHUB)))
    }

    /// Read `item`'s ticket from its tracker now, after fetching its base, and keep the answer.
    fn read_ticket(
        &self,
        conn: &Connection,
        id: ItemId,
        item: &QueueItem,
        synced: Option<String>,
        note: impl Fn(&ConductorError) -> String,
        now: DateTime<Utc>,
    ) -> std::result::Result<String, String> {
        let value = self
            .repo(conn, &item.repo_id)
            .and_then(|repo| {
                let key = (repo.id.clone(), item.base_branch.clone());
                let fetch = check::throttle_due(&mut self.state().base_fetched, key, now);
                if let Some(w) = fetch
                    .then(|| self.launcher.fetch_base(&repo, &item.base_branch))
                    .flatten()
                {
                    tracing::warn!(
                        "queue: {RULES_FILE} of {} may be out of date: {w}",
                        repo.slug
                    );
                }
                self.launcher.ticket_fingerprint(&repo, item)
            })
            .map_err(|e| note(&e));
        self.state().reads.insert(
            id,
            TicketRead {
                at: now,
                synced,
                value: value.clone(),
            },
        );
        value
    }

    /// The fingerprint of a ticket that waits for its check. `None` when the check won't run, or
    /// the ticket can't be read: [`QueueHost::prepare`] then says why. The phase waits many polls
    /// for a place or a usage hold, so GitHub isn't asked in each.
    fn due_fingerprint(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        now: DateTime<Utc>,
    ) -> Result<Option<String>> {
        if item.payload.worktree_id.is_some() || item.payload.pr_number.is_some() {
            return Ok(None);
        }
        let held = self.run_hold(now).is_some();
        let every = if held {
            CHECK_REFRESH_EVERY
        } else {
            READINESS_EVERY
        };
        let every = chrono::Duration::seconds(every.as_secs() as i64);
        let known = self.state().reads.get(&item.id).cloned();
        match known {
            // A failed read counts for the poll that made it.
            Some(TicketRead {
                at, value: Err(_), ..
            }) if at == now => return Ok(None),
            Some(TicketRead {
                at, value: Ok(f), ..
            }) if now - at < every => return Ok(Some(f)),
            _ => {}
        }
        // Only now, as a ticket with a fresh read needs nothing from the database.
        let Ok(view) = self.view(conn, item) else {
            return Ok(None);
        };
        if self.needs_no_check(conn, &view)?.is_some() {
            return Ok(None);
        }
        // While usage holds the check, only a stored answer could let the ticket go on.
        if held && view.check.as_ref().is_none_or(|c| c.verdict.is_none()) {
            return Ok(None);
        }
        let synced = check::ticket_synced_at(conn, &view.ticket_id)?;
        Ok(self
            .read_ticket(conn, item.id, &view, synced, check::unreadable_ticket, now)
            .ok())
    }

    /// The fingerprint of a ticket held as not ready, which runkon checks again once it differs.
    /// It is read when a sync saw the ticket since the last read, and otherwise every
    /// [`CHECK_REFRESH_EVERY`], at most [`MAX_REREADS_PER_TICK`] tickets per poll. A ticket that
    /// changed is let go only once it has stayed unchanged for `[queue] recheck_after_seconds`
    /// (#4005), and read again when that time is up, since a sync doesn't see a comment. `None`,
    /// which keeps it held, when it wasn't read or couldn't be, or while its edits settle.
    fn held_fingerprint(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        let every = chrono::Duration::seconds(CHECK_REFRESH_EVERY.as_secs() as i64);
        let wait = self.recheck_after();
        let synced = check::ticket_synced_at(conn, &item.payload.ticket_id).map_err(host_error)?;
        let cached = {
            let mut state = self.state();
            // The settling time is up: the ticket is read once more before it is let go.
            let settled_at = state
                .settling
                .get(&item.id)
                .filter(|s| !s.released)
                .map(|s| s.since + wait);
            let cached = state
                .reads
                .get(&item.id)
                .filter(|read| {
                    read.synced == synced
                        && now - read.at < every
                        && settled_at.is_none_or(|end| now < end || read.at >= end)
                })
                .map(|read| read.value.clone());
            if cached.is_none() {
                if state.rereads >= MAX_REREADS_PER_TICK {
                    return Ok(None);
                }
                state.rereads += 1;
            }
            cached
        };
        let read = match cached {
            Some(read) => read,
            None => {
                let Ok(view) = self.view(conn, item) else {
                    return Ok(None);
                };
                self.read_ticket(conn, item.id, &view, synced, check::unread_change, now)
            }
        };
        let (fingerprint, note, due) = match read {
            Ok(f) => self.settle(item, f, now, wait),
            Err(note) => (None, Some(note), None),
        };
        let record = item.payload.check.clone().unwrap_or_default();
        // The check it waits for runs now, so it is no longer only a re-check of a ready one.
        let let_go = fingerprint.is_some() && record.edited_during_check;
        // A ready ticket edited during its check shows when its re-check is due (#4220), which
        // moves when the settling time starts over.
        let due = due
            .filter(|_| record.edited_during_check && !let_go)
            .map(|d| d.to_rfc3339());
        let moved = due.is_some() && record.settling_until != due;
        if record.note != note || let_go || moved {
            self.edit(&item.id, |p| {
                let mut record = p.check.take().unwrap_or_default();
                record.note = note.clone();
                if let_go {
                    record.edited_during_check = false;
                    record.settling_until = None;
                } else if moved {
                    record.settling_until = due.clone();
                }
                p.check = Some(record).filter(|r| *r != CheckRecord::default());
            })?;
        }
        Ok(fingerprint)
    }

    /// `[queue] recheck_after_seconds`, at most [`MAX_RECHECK_AFTER_SECS`].
    fn recheck_after(&self) -> chrono::Duration {
        let secs = self.config.queue.recheck_after_seconds;
        chrono::Duration::seconds(secs.min(MAX_RECHECK_AFTER_SECS) as i64)
    }

    /// What runkon is told of held `item`'s fingerprint `f`, read at `now`, the note the item
    /// shows, and when its settling time ends while it settles: `f` once it differs from the one
    /// it is held for and has stayed so for `wait`. Before that, `None` keeps it held. A
    /// fingerprint seen to change again starts the time over.
    fn settle(
        &self,
        item: &RunkonItem,
        f: String,
        now: DateTime<Utc>,
        wait: chrono::Duration,
    ) -> (Option<String>, Option<String>, Option<DateTime<Utc>>) {
        let held_for = check_fingerprint(&item.phase);
        let mut state = self.state();
        if wait <= chrono::Duration::zero() || held_for.is_none_or(|h| h == f) {
            state.settling.remove(&item.id);
            return (Some(f), None, None);
        }
        let seen = state
            .settling
            .get(&item.id)
            .filter(|s| s.fingerprint == f)
            .map(|s| (s.released || now - s.since >= wait, s.since));
        match seen {
            Some((true, _)) => {
                if let Some(s) = state.settling.get_mut(&item.id) {
                    s.released = true;
                }
                (Some(f), None, None)
            }
            Some((false, since)) => (None, Some(settling_note(wait)), Some(since + wait)),
            // A first change, or another one: the time starts (over).
            None => {
                state.settling.insert(
                    item.id,
                    Settling {
                        fingerprint: f,
                        since: now,
                        released: false,
                    },
                );
                (None, Some(settling_note(wait)), Some(now + wait))
            }
        }
    }

    /// Forget that `item` waits for its edits to settle: it isn't held any more.
    fn forget_settling(&self, item: &RunkonItem) {
        self.state().settling.remove(&item.id);
    }

    /// Record that `item`'s ticket goes on without an answer, and let it.
    fn go_on_unchecked(
        &self,
        item: &RunkonItem,
        record: CheckRecord,
    ) -> HostResult<Option<String>> {
        if let Some(note) = &record.note {
            tracing::warn!("queue: ticket {}: {note}", item.payload.ticket_id);
        }
        self.edit(&item.id, |p| p.check = Some(record.clone()))?;
        Ok(record.note)
    }

    // -----------------------------------------------------------------------------------
    // Starts
    // -----------------------------------------------------------------------------------

    fn prepare_check(&self, conn: &Connection, item: &RunkonItem) -> HostResult<()> {
        let view = self.view(conn, item)?;
        let record = self
            .needs_no_check(conn, &view)
            .map_err(|e| start_error(e.to_string(), &e))?;
        if let Some(record) = record {
            return Err(StartProblem::Unchecked(record).into_error());
        }
        let now = self.now();
        let unread = match self.state().reads.get(&item.id) {
            Some(TicketRead {
                at,
                value: Err(note),
                ..
            }) if *at == now => Some(note.clone()),
            _ => None,
        };
        if let Some(note) = unread {
            return Err(StartProblem::Unchecked(unchecked(note)).into_error());
        }
        let repo = self
            .repo(conn, &view.repo_id)
            .map_err(|e| start_error(e.to_string(), &e))?;
        // The check runs from the checkout, so a lagging one would load an old base (#3979).
        if check::throttle_due(&mut self.state().checkout_synced, repo.id.clone(), now) {
            for w in self.launcher.sync_checkout(&repo) {
                tracing::warn!("queue: checkout of {}: {w}", repo.slug);
            }
            if let Some(msg) = check::pin_lag_warning(&repo) {
                tracing::warn!("queue: {msg}");
            }
        }
        Ok(())
    }

    fn prepare_run(&self, conn: &Connection, item: &RunkonItem) -> HostResult<()> {
        let view = self.view(conn, item)?;
        if let Some(run_id) = resumed_run(item) {
            let run = crate::workflow::get_workflow_run(conn, run_id)
                .map_err(|e| start_error(e.to_string(), &e))?;
            if run.is_none() {
                return Err(StartProblem::Park(format!(
                    "the run {run_id} to resume no longer exists"
                ))
                .into_error());
            }
            // The engine that just ended a run of the tree may still be at work (#4570): wait for
            // it, so that the resume doesn't race its last writes. runkon tries again at a later
            // poll, without counting an attempt.
            let hold =
                tree_hold(conn, run_id, self.now()).map_err(|e| start_error(e.to_string(), &e))?;
            if let TreeHold::Finishing { run } = hold {
                return Err(QueueError::transient(format!(
                    "run {run} has just ended and its engine is still finishing; \
                     the retry resumes it at a later poll"
                )));
            }
            return self
                .needs_worktree(conn, &view, "resume its run by hand")
                .map(|_| ());
        }
        let worktree = self
            .launcher
            .create_worktree(conn, &self.config, &view)
            .map_err(|e| {
                start_error(
                    format!("creating the worktree for {}: {e}", view.label()),
                    &e,
                )
            })?;
        self.edit(&item.id, |p| p.worktree_id = Some(worktree.id.clone()))
    }

    /// The item's worktree, or a park that says to do `by_hand`.
    fn needs_worktree(
        &self,
        conn: &Connection,
        item: &QueueItem,
        by_hand: &str,
    ) -> HostResult<crate::worktree::Worktree> {
        crate::queue::item_worktree(conn, &self.config, item)
            .map_err(|e| start_error(e.to_string(), &e))?
            .ok_or_else(|| {
                StartProblem::Park(format!("no worktree recorded for the item; {by_hand}"))
                    .into_error()
            })
    }

    /// The inputs of `item`'s run in `phase`. `prepares` says the item has a `prepare` phase,
    /// whose `prepare-merge` takes the sign-off inputs; a `merge-prepared` run has none.
    /// `handoff` is the workflow of its hand-off (#4076), for the `handoff` phase.
    fn inputs(
        &self,
        conn: &Connection,
        item: &QueueItem,
        phase: &PhaseDef,
        prepares: bool,
        handoff: Option<&str>,
    ) -> Result<HashMap<String, String>> {
        let mut inputs = match phase.name.as_str() {
            CHECK_PHASE => {
                let repo = self.repo(conn, &item.repo_id)?;
                let snapshot = self.snapshot(conn)?;
                let live = snapshot.live_items();
                // Taken out, so that neither lock waits for the other.
                let mut logged = std::mem::take(&mut self.state().blockers_input_missing_logged);
                let inputs = self.with_lookup(|lookup| {
                    check::check_inputs(
                        conn,
                        &self.config,
                        lookup,
                        &|ticket| Ok(live.get(ticket).cloned()),
                        &mut logged,
                        item,
                        &repo,
                    )
                });
                self.state().blockers_input_missing_logged = logged;
                inputs
            }
            PREPARE_PHASE => {
                let mut inputs = merge_inputs(conn, &self.config, item, PREPARE_WORKFLOW);
                note_fix_inputs(conn, &self.config, item, PREPARE_WORKFLOW, &mut inputs)?;
                continue_fix_inputs(conn, &self.config, item, PREPARE_WORKFLOW, &mut inputs)?;
                inputs
            }
            MERGE_PHASE if prepares => HashMap::new(),
            MERGE_PHASE => {
                let mut inputs = merge_inputs(conn, &self.config, item, MERGE_WORKFLOW);
                note_fix_inputs(conn, &self.config, item, MERGE_WORKFLOW, &mut inputs)?;
                continue_fix_inputs(conn, &self.config, item, MERGE_WORKFLOW, &mut inputs)?;
                inputs
            }
            RUN_PHASE => run_inputs(conn, &self.config, item),
            HANDOFF_PHASE => match handoff {
                Some(workflow) => handoff_inputs(conn, &self.config, item, workflow),
                None => HashMap::new(),
            },
            _ => HashMap::new(),
        };
        inputs.insert("ticket_id".to_string(), item.ticket_id.clone());
        Ok(inputs)
    }

    // -----------------------------------------------------------------------------------
    // Ends
    // -----------------------------------------------------------------------------------

    fn run_is_over(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        run_id: &str,
    ) -> HostResult<RunVerdict> {
        let conn = self.conn()?;
        let class = classify_run_at(&conn, run_id, self.now()).map_err(host_error)?;
        match phase.name.as_str() {
            CHECK_PHASE => self.check_is_over(&conn, item, run_id, class),
            PREPARE_PHASE => self.merge_is_over(&conn, item, run_id, PREPARE_WORKFLOW, class),
            MERGE_PHASE => self.merge_is_over(&conn, item, run_id, merge_workflow(item), class),
            HANDOFF_PHASE => self.handoff_is_over(&conn, item, run_id, class),
            _ => self.ticket_run_is_over(&conn, item, run_id, class),
        }
    }

    fn check_is_over(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        run_id: &str,
        class: RunClass,
    ) -> HostResult<RunVerdict> {
        if matches!(class, RunClass::Missing) {
            self.go_on_unchecked(item, unchecked(CHECK_RUN_GONE))?;
            return Ok(RunVerdict::advance_unremembered());
        }
        let end = check_end(conn, run_id, class).map_err(host_error)?;
        // Ready, but on a ticket that changed since: it waits for one more check (#4005).
        if matches!(
            end,
            CheckEnd::Answered {
                verdict: Verdict::Ready,
                ..
            }
        ) {
            if let Some(changed_to) = self.changed_during_check(conn, item)? {
                return self.hold_until_settled(item, changed_to);
            }
        }
        Ok(match end {
            CheckEnd::GoesOn => RunVerdict::Wait,
            CheckEnd::Answered {
                verdict: Verdict::Ready,
                questions,
            } => RunVerdict::Advance {
                note: questions,
                remember: true,
            },
            CheckEnd::Answered {
                verdict: Verdict::NotReady,
                questions,
            } => RunVerdict::Park {
                kind: KIND_NOT_READY.to_string(),
                reason: questions.unwrap_or_default(),
            },
            // No verdict and no failure of the check: it runs again once the window resets.
            CheckEnd::UsageLimit { reset, message } => {
                let until = reset
                    .unwrap_or_else(|| self.now() + chrono::Duration::seconds(DEFAULT_HOLD_SECS));
                self.hold_runs(until, message.clone());
                if !is_last_try(item) {
                    return Ok(RunVerdict::Default);
                }
                let note = format!("not checked: the check run failed: {message}");
                self.go_on_unchecked(item, unchecked(note))?;
                RunVerdict::advance_unremembered()
            }
            CheckEnd::NotChecked(note) => {
                // No answer, so it isn't kept: the ticket is checked again when it is queued again.
                self.go_on_unchecked(item, unchecked(note))?;
                RunVerdict::advance_unremembered()
            }
        })
    }

    /// Hold `item`, found ready on a ticket that changed to fingerprint `changed_to` during its
    /// check, until its edits settle. Its settling time counts from now, so the time its re-check
    /// is due is known at once and shown as `settling_until` (#4220).
    fn hold_until_settled(&self, item: &RunkonItem, changed_to: String) -> HostResult<RunVerdict> {
        let now = self.now();
        let wait = self.recheck_after().max(chrono::Duration::zero());
        self.state().settling.insert(
            item.id,
            Settling {
                fingerprint: changed_to,
                since: now,
                released: false,
            },
        );
        let due = (now + wait).to_rfc3339();
        self.edit(&item.id, |p| {
            let mut record = p.check.take().unwrap_or_default();
            record.edited_during_check = true;
            record.settling_until = Some(due.clone());
            p.check = Some(record);
        })?;
        Ok(RunVerdict::Park {
            kind: KIND_NOT_READY.to_string(),
            reason: CHANGED_DURING_CHECK.to_string(),
        })
    }

    /// The fingerprint `item`'s ticket changed to since its check started, by a fresh read;
    /// `None` when it didn't change. A ticket that can't be read now didn't, so that a failed
    /// read never holds a ready ticket.
    fn changed_during_check(
        &self,
        conn: &Connection,
        item: &RunkonItem,
    ) -> HostResult<Option<String>> {
        let Some(start) = check_fingerprint(&item.phase) else {
            return Ok(None);
        };
        let Ok(view) = self.view(conn, item) else {
            return Ok(None);
        };
        let synced = check::ticket_synced_at(conn, &view.ticket_id).map_err(host_error)?;
        let now = self.now();
        let read = self.read_ticket(conn, item.id, &view, synced, check::unread_change, now);
        Ok(read.ok().filter(|f| f != start))
    }

    fn ticket_run_is_over(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        run_id: &str,
        class: RunClass,
    ) -> HostResult<RunVerdict> {
        // Only a failure's reason names the item (#4089).
        let label = matches!(class, RunClass::Failed { .. }).then(|| self.label(conn, item));
        let end = run_end_of(
            conn,
            run_id,
            &item.payload.base_branch,
            class,
            label.as_deref(),
        )
        .map_err(host_error)?;
        Ok(match end {
            RunEnd::GoesOn => RunVerdict::Wait,
            RunEnd::Approved => {
                self.record_pr_number(conn, item)?;
                RunVerdict::advance()
            }
            RunEnd::AlreadyFixed(found) => {
                let url = TicketNames::read(conn, &item.payload)
                    .map_err(host_error)?
                    .ticket_url;
                let reason = found.reason(&url);
                self.edit(&item.id, |p| p.already_fixed = Some(found.clone()))?;
                RunVerdict::Park {
                    kind: KIND_ALREADY_FIXED.to_string(),
                    reason,
                }
            }
            RunEnd::Failed {
                reason,
                failed_step,
            } => {
                // The notification names the PR, when the run got as far as opening one.
                if let Err(e) = self.record_pr_number(conn, item) {
                    tracing::warn!("queue: PR number for {}: {e}", self.label(conn, item));
                }
                if let Some(step) = failed_step {
                    self.state().failed_steps.insert(item.id, step);
                }
                RunVerdict::Fail { error: reason }
            }
        })
    }

    /// The end of the run of `item`'s hand-off workflow (#4076). Completed, the hand-off is
    /// finished and the item advances to its `merge` phase, which never starts for it: it is
    /// `handed_off`. Failed, it parks as a failed run, which a retry resumes or runs again.
    fn handoff_is_over(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        run_id: &str,
        class: RunClass,
    ) -> HostResult<RunVerdict> {
        let workflow = handoff_workflow(item).unwrap_or(HANDOFF_PHASE).to_string();
        Ok(match handoff_end(conn, run_id, &workflow, class) {
            HandoffEnd::GoesOn => RunVerdict::Wait,
            HandoffEnd::Completed => {
                // The payload goes first: a runner that dies in between asks again and gets the
                // same answer.
                self.edit(&item.id, finish_handoff)?;
                tracing::info!(
                    "queue: {}: handed off after {workflow}",
                    self.label(conn, item)
                );
                RunVerdict::advance()
            }
            HandoffEnd::Failed {
                reason,
                failed_step,
            } => {
                if let Some(step) = failed_step {
                    self.state().failed_steps.insert(item.id, step);
                }
                RunVerdict::Fail { error: reason }
            }
        })
    }

    /// The end of `item`'s `workflow` run, `prepare-merge` or the merge's. A `prepare-merge` run
    /// that completed has the PR prepared (#4217); one that needs a sign-off or failed parks the
    /// item as a `verify-and-merge` run did.
    ///
    /// Whatever the end, the item's base-conflict mark goes (#4143): the run brought the base in
    /// and resolved the conflict, or its failure names the files ([`Self::merge_failed`]).
    fn merge_is_over(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        run_id: &str,
        workflow: &str,
        class: RunClass,
    ) -> HostResult<RunVerdict> {
        let view = self.view(conn, item)?;
        let end = merge_end(conn, run_id, &view.label(), workflow, class);
        if !matches!(end, MergeEnd::GoesOn) && item.base_conflict.is_some() {
            self.clear_base_conflict(&item.id)?;
        }
        Ok(match end {
            MergeEnd::GoesOn => RunVerdict::Wait,
            MergeEnd::Merged | MergeEnd::PrepareAgain(_) if workflow == PREPARE_WORKFLOW => {
                // Its run brought the base in: base checks cover it again (#4218).
                if item.payload.base_to_prepare {
                    self.edit(&item.id, |p| p.base_to_prepare = false)?;
                }
                RunVerdict::advance()
            }
            MergeEnd::Merged => {
                self.count_merge(conn, &view);
                let mut state = self.state();
                if !state.merged.iter().any(|m| m.id == view.id) {
                    state.merged.push(view);
                }
                RunVerdict::advance()
            }
            // runkon gives the merge place up and has the item wait in prepare, or parks it at the
            // limit, with its runs. The payload goes first: a runner that dies in between asks
            // again and gets the same answer.
            MergeEnd::PrepareAgain(again) => {
                if !at_send_back_limit(item) {
                    self.edit(&item.id, forget_preparation)?;
                }
                RunVerdict::SendBack {
                    phase: PREPARE_PHASE.into(),
                    reason: send_back_reason(item, &again),
                }
            }
            MergeEnd::NeedsSignOff(reason) => {
                self.edit(&item.id, |p| p.sign_off = Some(SignOff::Needed))?;
                RunVerdict::Park {
                    kind: KIND_SIGN_OFF.to_string(),
                    reason,
                }
            }
            // A verify recipe refused the PR on purpose (#4077): the item is handed off with the
            // recipe's reason and waits in `merge`, which never starts for it, as an item a
            // `[[queue.finish_on_approve]]` rule hands off does. It isn't parked, so no person
            // is asked and no `queue.item_parked` goes out. The payload goes first: a runner
            // that dies in between asks again and gets the same answer.
            MergeEnd::Refused(reason) => {
                tracing::info!(
                    "queue: {}: handed off: refused by verify-and-merge ({reason})",
                    view.label()
                );
                self.edit(&item.id, |p| {
                    p.handed_off = Some(HandOff {
                        reason: reason.clone(),
                        workflow: None,
                        finished: true,
                    });
                    p.hold_merge = None;
                    p.sign_off = None;
                })?;
                RunVerdict::advance()
            }
            MergeEnd::Failed(error) => {
                self.edit(&item.id, |p| p.sign_off = None)?;
                self.merge_failed(conn, item, run_id, &view.label(), error)?
            }
        })
    }

    /// Count `view`'s merge for the device suites of its base (#4491), when `[queue.branch_suites]`
    /// of the repo's registered checkout, read now, covers the base. A failure is logged: the
    /// merge happened, and a missed count only delays the next run.
    fn count_merge(&self, conn: &Connection, view: &QueueItem) {
        let counted = self.repo(conn, &view.repo_id).and_then(|repo| {
            let setting = crate::queue::branch_suites::read_setting(&repo.local_path)?;
            let label = view.label();
            crate::queue::branch_suites::record_merge(
                conn,
                setting.as_ref(),
                &crate::queue::branch_suites::Merge {
                    repo_id: &view.repo_id,
                    base: &view.base_branch,
                    item_id: &view.id,
                    ticket: &label,
                    pr_number: view.pr_number,
                },
                self.now(),
            )
        });
        if let Err(e) = counted {
            tracing::warn!(
                "queue: {}: counting its merge for the device suites of {}: {e}",
                view.label(),
                view.base_branch
            );
        }
    }

    /// The verdict on a merge-lane run that failed with `error`. When its failed step gave up on
    /// a transient GitHub error and the runner may retry it once more, the item parks with a
    /// time for the retry, which asks no person (#4265): the driver's
    /// [`retry_transient_failures`](super::passes) runs its merge again then. Otherwise it parks
    /// for a person, with a note on the retries the runner made and, when a base check found a
    /// conflict before its turn, a note naming its files (#4143). [`Self::merge_is_over`] has
    /// cleared the mark by then.
    fn merge_failed(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        run_id: &str,
        label: &str,
        error: String,
    ) -> HostResult<RunVerdict> {
        let done = item.payload.transient_retries;
        if transient_retry::may_retry(done)
            && crate::workflow::failed_step_gave_up_on_transient(conn, run_id)
        {
            let times = done + 1;
            let at = (self.now() + transient_retry::retry_delay(times)).to_rfc3339();
            tracing::info!(
                "queue: {label}: {error}; a transient GitHub error, so the merge runs again at \
                 {at} (automatic retry {times} of {})",
                transient_retry::MAX_TRANSIENT_RETRIES
            );
            self.edit(&item.id, |p| {
                p.transient_retries = times;
                p.transient_retry_at = Some(at.clone());
            })?;
            return Ok(RunVerdict::Fail { error });
        }
        if item.payload.transient_retry_at.is_some() {
            self.edit(&item.id, |p| p.transient_retry_at = None)?;
        }
        let error = transient_retry::with_retry_note(&error, done);
        Ok(RunVerdict::Fail {
            error: with_base_conflict_note(
                &error,
                &item.payload.base_branch,
                item.base_conflict.as_ref(),
            ),
        })
    }

    /// Record the PR the item's branch has, when GitHub can say.
    fn record_pr_number(&self, conn: &Connection, item: &RunkonItem) -> HostResult<()> {
        // Afresh: the worktree may have been recorded since runkon read the item.
        let Some(worktree) = self.get(&item.id)?.and_then(|i| i.payload.worktree_id) else {
            return Ok(());
        };
        if let Some(pr) = self
            .find_pr(conn, &item.payload.repo_id, &worktree)
            .map_err(host_error)?
        {
            self.edit(&item.id, |p| p.pr_number = Some(pr))?;
        }
        Ok(())
    }

    /// The PR of the branch of worktree `worktree_id`.
    pub(super) fn find_pr(
        &self,
        conn: &Connection,
        repo_id: &str,
        worktree_id: &str,
    ) -> Result<Option<i64>> {
        let repo = self.repo(conn, repo_id)?;
        Ok(worktree_branch(conn, worktree_id)?.and_then(|b| self.launcher.pr_number(&repo, &b)))
    }

    // -----------------------------------------------------------------------------------
    // May a phase start
    // -----------------------------------------------------------------------------------

    /// The `check` pool's size is how many checks run at once (one unless it is set live, read
    /// each poll). A due item may start its check while the checks in flight in its check pool,
    /// plus the earlier due items still waiting for a place there, are fewer than the pool's
    /// places. So checks start in queue order, and a later due item doesn't jump ahead of an
    /// earlier one waiting. Only the items that may start are let through, so only their tickets
    /// are read and admitted. The in-flight checks are counted from the items, not from the
    /// pool's holders: a check gives its place back between agent steps.
    fn check_waits(
        &self,
        conn: &Connection,
        snapshot: &Snapshot,
        item: &RunkonItem,
        phase: &PhaseDef,
        view: &QueueItem,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        let pool =
            phase_pool(conn, &self.config.queue, item, phase, self.now()).map_err(host_error)?;
        let pools = Stores::on(conn)
            .and_then(|stores| stores.pool_views(now))
            .map_err(host_error)?;
        let id = view.id.as_str();
        let this_pool = pools.iter().find(|p| p.key == pool);
        let holds_place = this_pool.into_iter().flat_map(|p| &p.holders).any(|held| {
            matches!(&held.holder, Holder::QueueItem { item_id, phase: held_phase }
                    if item_id == id && *held_phase == phase.name.as_str())
        });
        if holds_place {
            return Ok(None);
        }
        // A pool that isn't there yet has one place, and one with no limit is never full.
        let capacity = match this_pool.map(|p| limit_of(&p.size)) {
            None => 1,
            Some(Some(limit)) => limit,
            Some(None) => return Ok(None),
        };
        let capacity = capacity as usize;
        let position = snapshot
            .views
            .iter()
            .position(|other| other.id == view.id)
            .unwrap_or(snapshot.views.len());
        // Items in one repo and base branch resolve to the same pool: resolve it once each.
        let mut assigned: HashMap<(&str, &str), PoolKey> = HashMap::new();
        let mut taken = 0;
        for (n, other) in snapshot.views.iter().enumerate() {
            if other.id == view.id {
                continue;
            }
            let ahead = n < position && check::is_due(other) && other.after.is_none();
            if !(check::is_checking(other) || ahead) {
                continue;
            }
            if self.check_pool_of(conn, other, &mut assigned) == pool {
                taken += 1;
            }
        }
        Ok((taken >= capacity).then(|| format!("waiting for a place in {pool}")))
    }

    /// The pool the check of `view`, another item, is in or would take its place in: its check
    /// run's recorded pool while it is checking, else the pool a new check gets
    /// ([`assigned_pool`], as in [`phase_pool`]), kept in `assigned` per repo and base.
    /// A lookup that fails counts the check in the default check pool, so one item's unreadable
    /// repo doesn't hold back the others.
    fn check_pool_of<'a>(
        &self,
        conn: &Connection,
        view: &'a QueueItem,
        assigned: &mut HashMap<(&'a str, &'a str), PoolKey>,
    ) -> PoolKey {
        let default = || PoolKey::new(pool_of(RunKind::Check).name);
        let recorded = view
            .check
            .as_ref()
            .and_then(|c| c.run_id.as_deref())
            .filter(|_| check::is_checking(view))
            .map(|run_id| get_run_place(conn, run_id).map(|place| place.pool));
        match recorded {
            Some(Ok(Some(pool))) => return pool,
            Some(Err(e)) => {
                tracing::warn!("queue: pool of {}'s check run: {e}", view.label());
                return default();
            }
            _ => {}
        }
        let key = (view.repo_id.as_str(), view.base_branch.as_str());
        if let Some(pool) = assigned.get(&key) {
            return pool.clone();
        }
        let pool = assigned_pool(
            conn,
            &self.config.queue,
            CHECK_WORKFLOW,
            &view.repo_id,
            &view.base_branch,
            self.now(),
            || Ok(default()),
        )
        .unwrap_or_else(|e| {
            tracing::warn!("queue: pool of {}'s check: {e}", view.label());
            default()
        });
        assigned.insert(key, pool.clone());
        pool
    }

    /// Another item on `item`'s base whose ticket run, still its current run, completed, which the
    /// runner records only after this poll's starts. Its place is free already, and its PR may be
    /// the next to merge. An item whose merge is being prepared, waits at a gate or runs doesn't
    /// count: its ticket run ended long ago (#4593).
    fn run_just_ended(
        &self,
        conn: &Connection,
        snapshot: &Snapshot,
        item: &QueueItem,
    ) -> HostResult<Option<String>> {
        for other in &snapshot.views {
            if other.id == item.id
                || lane_key(other) != lane_key(item)
                || !matches!(other.state, QueueState::Running | QueueState::Gated)
                || !other.may_finish()
            {
                continue;
            }
            let Some(run_id) = other
                .workflow_run_id
                .as_deref()
                .filter(|run| other.own_run_id() == Some(*run))
            else {
                continue;
            };
            if classify_run_at(conn, run_id, self.now()).map_err(host_error)? == RunClass::Completed
            {
                return Ok(Some(format!("{}'s run just ended", other.label())));
            }
        }
        Ok(None)
    }

    /// Whether the merging item `id` has its place. One that was in flight when the queue moved to
    /// runkon gets it only once the runner has seen its run.
    fn has_merge_place(&self, conn: &Connection, id: &str, now: DateTime<Utc>) -> HostResult<bool> {
        let pools = Stores::on(conn)
            .and_then(|stores| stores.pool_views(now))
            .map_err(host_error)?;
        Ok(pools
            .iter()
            .flat_map(|pool| &pool.holders)
            .any(|held| matches!(&held.holder, Holder::QueueItem { item_id, .. } if item_id == id)))
    }

    /// Store on the new run `run_id` the pool that `item` has its place in now. An assignment may
    /// have changed since it got the place.
    fn keep_pool(
        &self,
        conn: &Connection,
        item: &ItemId,
        phase: &PhaseDef,
        run_id: &str,
    ) -> Result<()> {
        let id = item.to_string();
        let has_place = |holder: &Holder| {
            matches!(holder, Holder::QueueItem { item_id, phase: held }
                if *item_id == id && *held == phase.name.as_str())
        };
        let pools = Stores::on(conn)?.pool_views(self.now())?;
        let pool = pools
            .iter()
            .find(|pool| pool.holders.iter().any(|held| has_place(&held.holder)))
            .map(|pool| &pool.key);
        set_run_place(conn, run_id, Runs::Queue, pool)
    }

    /// Why a rule leaves `item`'s merge to a person: the hold or hand-off the driver recorded
    /// (#4076), or the rules read now, where a merge or preparation starts. Rules that can't be
    /// read, or that refuse the item, let it through to the start, which parks it.
    fn held_for_person(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
    ) -> Option<String> {
        if let Some(reason) = &item.payload.hold_merge {
            return Some(person_merges(reason));
        }
        if let Some(handoff) = &item.payload.handed_off {
            return Some(handed_off_text(&handoff.reason));
        }
        match approved_ending(conn, &self.config, view) {
            Ok(ApprovedEnding::Hold(reason)) => Some(person_merges(&reason)),
            Ok(ApprovedEnding::HandOff { reason, .. }) => Some(handed_off_text(&reason)),
            _ => None,
        }
    }

    /// For rules that broke or changed since `may_start`: a hold or a hand-off found here puts
    /// the start off, and the driver's next pass applies it. A handed-off item never starts, so
    /// nothing is pushed to its branch (#4076). Rules that can't be read, or that refuse the
    /// item, park it.
    fn check_person_hold(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
    ) -> HostResult<()> {
        if let Some(handoff) = &item.payload.handed_off {
            return Err(QueueError::transient(handed_off_text(&handoff.reason)));
        }
        let ending = approved_ending(conn, &self.config, view)
            .map_err(|e| StartProblem::Park(unreadable_merge_holds(&e)).into_error())?;
        match ending {
            ApprovedEnding::Merge => Ok(()),
            ApprovedEnding::Hold(reason) => Err(QueueError::transient(person_merges(&reason))),
            ApprovedEnding::HandOff { reason, .. } => {
                Err(QueueError::transient(handed_off_text(&reason)))
            }
            ApprovedEnding::Refuse(reason) => Err(StartProblem::Park(reason).into_error()),
        }
    }

    fn merge_waits(
        &self,
        conn: &Connection,
        snapshot: &Snapshot,
        item: &RunkonItem,
        view: &QueueItem,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        // A merge hold is runkon's `after`, which keeps the merge back itself. One stored by 0.43
        // or 0.44 holds until the runner made it runkon's (`convert_legacy_holds`).
        if let Some(hold) = &item.payload.hold {
            let other =
                crate::queue::after::ticket_label(conn, &hold.ticket_id).map_err(host_error)?;
            return Ok(Some(format!("its merge is held until {other} is done")));
        }
        if let Some(reason) = &item.payload.hold_ended {
            return Ok(Some(reason.clone()));
        }
        if let Some(reason) = self.held_for_person(conn, item, view) {
            return Ok(Some(reason));
        }
        // The device suites failed twice on the base (#4491): its merges wait for a person.
        let suites = crate::queue::branch_suites::hold_reason(
            conn,
            &view.repo_id,
            &view.repo_slug,
            &view.base_branch,
        )
        .map_err(host_error)?;
        if let Some(reason) = suites {
            return Ok(Some(reason));
        }
        {
            let state = self.state();
            if state.base_check_busy || state.base_check_lanes.contains(&lane_key(view)) {
                return Ok(Some(base_check_wait(view)));
            }
        }
        // One at a gate gave its place up, so this merge can start beside it.
        let merging = snapshot.views.iter().find(|other| {
            other.id != view.id
                && other.state == QueueState::Merging
                && lane_key(other) == lane_key(view)
                && !snapshot.merge_at_gate(&other.id)
        });
        if let Some(other) = merging {
            if !self.has_merge_place(conn, &other.id, now)? {
                return Ok(Some(format!("{} is merging", other.label())));
            }
            // Its pool makes it wait, so usage isn't asked for it yet.
            return Ok(None);
        }
        // `merge-prepared` runs no agents: its usage was asked when it prepared (#4217).
        if has_prepare(item) {
            return Ok(None);
        }
        self.merge_refused(conn, &view.repo_id, now)
    }

    /// Why `item` doesn't start `prepare-merge` now (#4217). Not the merge lane: approved items
    /// prepare side by side, limited by the `agent` and `compute` pools. A rule that leaves the
    /// merge to a person keeps it from preparing too, and so does a base check that brings the
    /// new base into its worktree. Usage is asked as for a merge.
    fn prepare_waits(
        &self,
        conn: &Connection,
        snapshot: &Snapshot,
        item: &RunkonItem,
        view: &QueueItem,
        now: DateTime<Utc>,
    ) -> HostResult<Option<String>> {
        if !self.has_split(conn, item)? {
            return Ok(Some(NO_SPLIT.to_string()));
        }
        if let Some(reason) = self.held_for_person(conn, item, view) {
            return Ok(Some(reason));
        }
        if self.state().base_check_lanes.contains(&lane_key(view)) {
            return Ok(Some(base_check_wait(view)));
        }
        // Its preparation would be thrown away when that PR merges (#4587).
        if let Some(ahead) = self.conflict_ahead(conn, snapshot, view) {
            return Ok(Some(conflict_reason(&ahead)));
        }
        self.merge_refused(conn, &view.repo_id, now)
    }

    /// The first item ahead of the approved `view` ([`ahead_of`]) whose PR conflicts with its own
    /// (#4587), noted for `queue status`. Heads are read only when an item is ahead, and a pair of
    /// heads is tried only once. A head that can't be read and a trial that fails hold nothing:
    /// each is logged once.
    fn conflict_ahead(
        &self,
        conn: &Connection,
        snapshot: &Snapshot,
        view: &QueueItem,
    ) -> Option<QueueItem> {
        let ahead = ahead_of(&snapshot.views, view, |o| {
            never_ahead_by_state(o, snapshot.merge_at_gate(&o.id))
        });
        if ahead.is_empty() {
            return None;
        }
        let repo = match self.repo(conn, &view.repo_id) {
            Ok(repo) => repo,
            Err(e) => {
                tracing::warn!(
                    "queue: reading {}'s repo to try a merge with the PRs ahead: {e}",
                    view.label()
                );
                return None;
            }
        };
        let own = self.pr_head_of(conn, &repo, view)?;
        // The rules that hold a merge are read only for an item whose PR conflicts: most don't.
        let found = ahead.into_iter().find(|other| {
            self.pr_head_of(conn, &repo, other).is_some_and(|theirs| {
                theirs != own
                    && self.trial(&repo, &own, &theirs, view, other) == Trial::Conflicts
                    && !self.held_ahead(conn, snapshot, other)
            })
        })?;
        let ahead_id = found.id.clone();
        self.state()
            .conflict_waits
            .insert(view.id.clone(), ahead_id);
        Some(found.clone())
    }

    /// Whether the merge of `other`, which is ahead, is held (#4587): by `queue hold --after`, a
    /// `[[queue.hold_merge]]` or `[[queue.finish_on_approve]]` rule, or a hand-off. Nothing waits
    /// for it.
    fn held_ahead(&self, conn: &Connection, snapshot: &Snapshot, other: &QueueItem) -> bool {
        match snapshot.pairs().find(|(_, view)| view.id == other.id) {
            Some((item, _)) => self.held_for_person(conn, item, other).is_some(),
            None => true,
        }
    }

    /// `view`'s PR head: the commit of its worktree's branch, read again when the item's state
    /// or its branch changed or the head is [`HEAD_REFRESH_EVERY`] old. `None` when it has none
    /// or it can't be read, which is logged once while it lasts and tried again at the next
    /// poll.
    fn pr_head_of(&self, conn: &Connection, repo: &Repo, view: &QueueItem) -> Option<String> {
        let now = self.now();
        let read = match view.worktree_id.as_deref() {
            Some(worktree) => worktree_branch(conn, worktree)
                .map_err(|e| e.to_string())
                .and_then(|branch| branch.ok_or_else(|| "it has no worktree branch".to_string())),
            None => Err("it has no worktree branch".to_string()),
        }
        .and_then(|branch| {
            {
                let mut state = self.state();
                state.heads_used.insert(view.id.clone());
                if let Some((stamp, head)) = state.heads.get(&view.id) {
                    if stamp.holds(view, &branch, now) {
                        return Ok((branch, head.clone(), true));
                    }
                }
            }
            match self.launcher.pr_head(repo, &branch) {
                Ok(Some(head)) => Ok((branch, head, false)),
                Ok(None) => Err(format!("its branch {branch} has no commit")),
                Err(e) => Err(e.to_string()),
            }
        });
        let mut state = self.state();
        state.heads_used.insert(view.id.clone());
        match read {
            Ok((branch, head, cached)) => {
                state.headless_logged.remove(&view.id);
                if !cached {
                    let stamp = HeadStamp {
                        state: view.state,
                        branch,
                        read_at: now,
                    };
                    state.heads.insert(view.id.clone(), (stamp, head.clone()));
                }
                Some(head)
            }
            Err(why) => {
                state.heads.remove(&view.id);
                if state.headless_logged.insert(view.id.clone()) {
                    tracing::warn!(
                        "queue: no PR head of {} to try a merge with ({why}); it makes nothing \
                         wait",
                        view.label()
                    );
                }
                None
            }
        }
    }

    /// What the trial merge of `view`'s head `own` with `other`'s head `theirs` found, tried only
    /// when the pair is new. A failure is logged when it is first found.
    fn trial(
        &self,
        repo: &Repo,
        own: &str,
        theirs: &str,
        view: &QueueItem,
        other: &QueueItem,
    ) -> Trial {
        let key = pair_key(own, theirs);
        if let Some(trial) = self.state().trials.get(&key) {
            return *trial;
        }
        let trial = match self.launcher.trial_merge(repo, own, theirs) {
            Ok(TrialMerge::Clean) => Trial::Clean,
            Ok(TrialMerge::Conflicts) => Trial::Conflicts,
            Err(e) => {
                tracing::warn!(
                    "queue: trying a merge of {}'s PR with {}'s failed, so it prepares without \
                     waiting: {e}",
                    view.label(),
                    other.label()
                );
                #[cfg(test)]
                {
                    self.state().trial_warnings += 1;
                }
                Trial::Failed
            }
        };
        self.state().trials.insert(key, trial);
        trial
    }

    /// Why `item`, which waits to merge, doesn't yet: one stored before the `prepare` phase, in a
    /// repo that has `merge-prepared` now, is prepared first. The driver moves it after the poll.
    /// Why `item` may not start `phase` yet for a release (#3819): the release it was added
    /// `--after-release` hasn't shipped, or the pipeline base of its branch needs a newer
    /// conductor than this runner. Only the phases that start an item are held: its check, and
    /// its run unless one ran already. Read from what the driver's release watch found.
    fn release_hold(&self, item: &RunkonItem, phase: &PhaseDef) -> Option<String> {
        if !matches!(phase.name.as_str(), CHECK_PHASE | RUN_PHASE) {
            return None;
        }
        let payload = &item.payload;
        let state = self.state();
        if let Some(wait) = payload
            .after_release
            .as_ref()
            .filter(|w| w.waiting(item.is_done()))
        {
            let found = state
                .release_states
                .get(&(payload.repo_id.clone(), wait.version.clone()));
            return Some(format!(
                "waits for {}",
                waiting_text(&wait.version, found.map(String::as_str))
            ));
        }
        if payload.runs.run.is_some() {
            return None;
        }
        state
            .needs_conductor
            .get(&(payload.repo_id.clone(), payload.base_branch.clone()))
            .cloned()
    }

    /// Why `item`'s ticket run may not start yet for its base branch's build of conductor
    /// (#4752): the build runs, or it failed and another item was parked for it. Only a run that
    /// hasn't started is held.
    fn branch_build_hold(&self, item: &RunkonItem, phase: &PhaseDef) -> Option<String> {
        if phase.name.as_str() != RUN_PHASE || item.payload.runs.run.is_some() {
            return None;
        }
        let payload = &item.payload;
        let state = self.state();
        let view = state
            .branch_builds
            .get(&(payload.repo_id.clone(), payload.base_branch.clone()))?;
        if view.parked == Some(item.id) {
            return None;
        }
        view.hold.clone()
    }

    /// The build of `repo_id`'s `base` that a run started or resumed now gets (#4752).
    pub(super) fn branch_build_for(&self, repo_id: &str, base: &str) -> Option<PathBuf> {
        self.state()
            .branch_builds
            .get(&(repo_id.to_string(), base.to_string()))
            .and_then(|view| view.ready.clone())
    }

    /// [`Self::branch_build_for`] the item whose run `run_id` is, noted as that item's build.
    fn branch_build_of_run(&self, conn: &Connection, run_id: &str) -> Option<PathBuf> {
        let snapshot = self.snapshot(conn).ok()?;
        let view = snapshot.views.iter().find(|v| {
            [
                v.workflow_run_id.as_deref(),
                v.prepare_run_id.as_deref(),
                v.merge_run_id.as_deref(),
                v.check.as_ref().and_then(|c| c.run_id.as_deref()),
            ]
            .contains(&Some(run_id))
        })?;
        let path = self.branch_build_for(&view.repo_id, &view.base_branch)?;
        self.state()
            .build_users
            .insert(view.id.clone(), path.clone());
        Some(path)
    }

    /// Why `item`'s ticket doesn't start yet (#4600): it has the label `needs-triage`, or its
    /// author isn't trusted. Only a GitHub ticket of an item that hasn't started is held, before
    /// its check or its ticket run. Its labels and author are read every [`READINESS_EVERY`]
    /// while it waits, and every [`CHECK_REFRESH_EVERY`], or when a sync saw the ticket, while it
    /// is held, at most [`MAX_START_READS_PER_TICK`] tickets per poll: one past that waits for
    /// the next poll, as an unread ticket never starts. With `fresh`, only a read made earlier in
    /// this same poll is used, and any older one is not: the gate asks so for a ticket a person
    /// approved once nothing else keeps it, so that the approval is checked against the text of
    /// that moment, and a ticket whose read had expired is read once in that poll, not twice. The holds found are written to the payload when they change.
    ///
    /// The issue is read with the REST call of [`MergeLookup::issue_start_facts`] and not with
    /// the ready check's `gh issue view`, which has no `authorAssociation`; the check's own read
    /// shares the parsing of labels and the author's login (`crate::github`).
    ///
    /// A ticket that was never read, or whose holds just ended, doesn't start in this poll: it
    /// starts at the next, so that runkon claims what was written. A failed read never lets a
    /// ticket start.
    fn start_held(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
        now: DateTime<Utc>,
        fresh: bool,
    ) -> HostResult<Option<String>> {
        if item.is_parked() || !before_start(item) {
            return Ok(None);
        }
        // A read is kept only of a GitHub ticket, so one that has it needs no lookup of its source.
        if !self.state().start_reads.contains_key(&item.id) {
            let source = crate::queue::retry::ticket_source_type(conn, view).map_err(host_error)?;
            if source.as_deref() != Some("github") {
                return Ok(None);
            }
        }
        let stored = item.payload.start_holds();
        let approval = item
            .payload
            .start_hold
            .as_ref()
            .and_then(|r| r.approval.as_ref());
        let every = if stored.is_empty() {
            READINESS_EVERY
        } else {
            CHECK_REFRESH_EVERY
        };
        let every = chrono::Duration::seconds(every.as_secs() as i64);
        let synced = check::ticket_synced_at(conn, &item.payload.ticket_id).map_err(host_error)?;
        // Judged on a borrow of the kept read: its text is copied only when a new read replaces it.
        let kept = self
            .state()
            .start_reads
            .get(&item.id)
            // `fresh`: the approval is for the text of the moment the ticket starts, so only a
            // read made in this poll is used.
            .filter(|read| {
                read.synced == synced
                    && if fresh {
                        read.at == now
                    } else {
                        now - read.at < every
                    }
            })
            .map(|read| self.judge_start_read(read, stored, approval));
        let judged = match kept {
            Some(judged) => judged,
            None => {
                {
                    let mut state = self.state();
                    if state.start_reads_made >= MAX_START_READS_PER_TICK {
                        return Ok(Some("its ticket is read in a later poll".into()));
                    }
                    state.start_reads_made += 1;
                }
                let asked = self
                    .repo(conn, &view.repo_id)
                    .and_then(|repo| {
                        self.with_lookup(|l| l.issue_start_facts(&repo, &view.ticket_source_id))
                    })
                    .and_then(|facts| {
                        facts.ok_or_else(|| {
                            ConductorError::TicketSync("GitHub isn't asked for it".into())
                        })
                    });
                let earlier = self
                    .state()
                    .start_reads
                    .remove(&item.id)
                    .and_then(|k| k.facts);
                let read = match asked {
                    Ok(facts) => StartRead {
                        at: now,
                        synced,
                        facts: Some(facts),
                        failed: None,
                    },
                    Err(e) => {
                        tracing::warn!(
                            "queue: reading the author and labels of {}: {e}",
                            view.label()
                        );
                        StartRead {
                            at: now,
                            synced,
                            facts: earlier,
                            failed: Some(e.to_string()),
                        }
                    }
                };
                let judged = self.judge_start_read(&read, stored, approval);
                self.state().start_reads.insert(item.id, read);
                judged
            }
        };
        let StartJudgement { holds, failed } = judged;
        if holds != stored {
            self.edit(&item.id, |payload| {
                StartHoldRecord::set_holds(&mut payload.start_hold, &holds);
            })?;
        }
        if let Some(reason) = start_hold::reason(&holds) {
            // The cause of a failed read is shown with the hold it left.
            return Ok(Some(match &failed {
                Some(failed) => format!("{reason}: {failed}"),
                None => reason,
            }));
        }
        if let Some(failed) = &failed {
            return Ok(Some(format!("its ticket couldn't be read: {failed}")));
        }
        Ok((holds != stored).then(|| "its ticket was read; it starts at the next poll".into()))
    }

    /// The holds `read` gives a ticket that has `stored` and `approval`.
    fn judge_start_read(
        &self,
        read: &StartRead,
        stored: &[start_hold::TicketHold],
        approval: Option<&start_hold::StartApproval>,
    ) -> StartJudgement {
        let holds = match (&read.facts, &read.failed) {
            (Some(facts), None) => {
                start_hold::evaluate(facts, &self.config.queue.trusted_authors, approval)
            }
            // Read before, but not now: the holds stay as they were.
            (Some(_), Some(_)) => stored.to_vec(),
            // Never read: its author couldn't be read.
            (None, _) => start_hold::unread(stored),
        };
        StartJudgement {
            holds,
            failed: read.failed.clone(),
        }
    }

    fn merge_order(&self, conn: &Connection, item: &RunkonItem) -> HostResult<Option<String>> {
        if has_prepare(item) || !self.has_split(conn, item)? {
            return Ok(None);
        }
        Ok(Some(PREPARES_FIRST.to_string()))
    }
}

impl QueueHost<ConductorItem> for ConductorQueueHost {
    fn describe(&self, item: &RunkonItem) -> ItemLabel {
        self.state()
            .labels
            .get(&item.id)
            .cloned()
            .unwrap_or_else(|| ItemLabel {
                title: format!("ticket {}", item.payload.ticket_id),
                reference: None,
            })
    }

    fn phases(&self) -> &Phases {
        &self.phases
    }

    fn launch(&self, item: &RunkonItem, phase: &PhaseDef) -> HostResult<PhaseLaunch> {
        let conn = self.conn_to_start()?;
        let item = self.get(&item.id)?.unwrap_or_else(|| item.clone());
        let view = self.view(&conn, &item)?;
        let workflow = match phase.name.as_str() {
            RUN_PHASE => view.workflow.clone(),
            MERGE_PHASE => merge_workflow(&item).to_string(),
            HANDOFF_PHASE => handoff_workflow(&item)
                .ok_or_else(|| {
                    StartProblem::Park(
                        "its hand-off has no workflow to run; retry it to decide again".to_string(),
                    )
                    .into_error()
                })?
                .to_string(),
            _ => phase.workflow.clone(),
        };
        let inputs = self
            .inputs(
                &conn,
                &view,
                phase,
                has_prepare(&item),
                handoff_workflow(&item),
            )
            .map_err(|e| start_error(e.to_string(), &e))?;
        Ok(PhaseLaunch { workflow, inputs })
    }

    fn pool(&self, item: &RunkonItem, phase: &PhaseDef) -> HostResult<PoolKey> {
        let conn = self.conn()?;
        phase_pool(&conn, &self.config.queue, item, phase, self.now()).map_err(host_error)
    }

    /// A ticket is checked before its blockers are done, and nothing unblocked can block its
    /// merge, so only its run waits for them.
    fn blocker(&self, item: &RunkonItem, blocker: &ItemRef) -> HostResult<BlockerStatus> {
        let ItemRef::External { kind, .. } = blocker else {
            return Ok(BlockerStatus::Unknown);
        };
        if kind != TICKET_BLOCKERS {
            return Ok(BlockerStatus::Unknown);
        }
        if item.next_phase().is_none_or(|p| p.as_str() != RUN_PHASE) {
            return Ok(BlockerStatus::Done);
        }
        let conn = self.conn()?;
        let view = self.view(&conn, item)?;
        let snapshot = self.snapshot(&conn)?;
        let live = snapshot.live_items();
        let readiness = self
            .with_lookup(|lookup| {
                evaluate_with(&conn, &self.config, &view, lookup, &|ticket| {
                    Ok(live.get(ticket).cloned())
                })
            })
            .map_err(host_error)?;
        {
            let mut state = self.state();
            state.unblocked.insert(item.id, readiness.ready);
            state.answers.insert(item.id, readiness.answers.clone());
        }
        if readiness.ready {
            return Ok(BlockerStatus::Done);
        }
        let open: Vec<String> = readiness
            .waiting_on
            .iter()
            // One that isn't a synced ticket is open for a reason of its own (#4324).
            .filter(|w| w.lookup_failed_message().is_none())
            .map(|w| w.label())
            .collect();
        Ok(if open.is_empty() {
            BlockerStatus::Unknown
        } else {
            BlockerStatus::Open {
                label: open.join(", "),
            }
        })
    }

    fn may_start(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        now: DateTime<Utc>,
    ) -> HostResult<StartGate> {
        // A handed-off item (#4076) waits in its merge phase until its PR merges: that phase
        // never starts.
        if let Some(handoff) = item
            .payload
            .handed_off
            .as_ref()
            .filter(|_| phase.name.as_str() != HANDOFF_PHASE)
        {
            return Ok(StartGate::NotYet {
                reason: handed_off_text(&handoff.reason),
            });
        }
        // Nothing new starts on a nearly full disk (#4449). Checks, preparations and merges do:
        // their `compute` steps wait at the pool instead, and a merge frees a worktree.
        if matches!(phase.name.as_str(), RUN_PHASE | HANDOFF_PHASE) {
            if let Some(hold) = self.disk_hold() {
                return Ok(StartGate::NotYet {
                    reason: hold.reason(),
                });
            }
        }
        // An item added with `--after-release` waits for that release to ship, and one whose
        // pipeline base needs a newer conductor waits for it to be installed (#3819), before
        // either its check or its run starts it.
        if let Some(reason) = self.release_hold(item, phase) {
            return Ok(StartGate::NotYet { reason });
        }
        // While its base branch's build of conductor runs, or after it failed, no new run starts
        // on the branch (#4752). A run that started goes on with the build it had.
        if let Some(reason) = self.branch_build_hold(item, phase) {
            return Ok(StartGate::NotYet { reason });
        }
        let conn = self.conn()?;
        let snapshot = self.snapshot(&conn)?;
        let view = self.view(&conn, item)?;
        let pause = self.pause_now(&conn, now);
        if let Some(reason) = held_by_except_pause(pause, &view, phase) {
            return Ok(StartGate::NotYet { reason });
        }
        // A ticket nobody has read, or by an untrusted author (#4600): neither its check's agent
        // nor its ticket run starts, and it takes no place and no usage admission.
        if matches!(phase.name.as_str(), CHECK_PHASE | RUN_PHASE) {
            if let Some(reason) = self.start_held(&conn, item, &view, now, false)? {
                return Ok(StartGate::NotYet { reason });
            }
        }
        let wait = match phase.name.as_str() {
            CHECK_PHASE => match self.check_waits(&conn, &snapshot, item, phase, &view, now)? {
                None => self.check_refused(&conn, item, &view, now)?,
                waits => waits,
            },
            // Its worktree would be cut from a base that lacks that PR (#3806), unless its repo
            // starts during merges and merges the base before verify instead (#4188). An item
            // that continues its run has its worktree, and waits for neither (#4792).
            RUN_PHASE => {
                let ahead = start_held_by_merge(&self.config, &snapshot.views, &view, |id| {
                    snapshot.merge_at_gate(id)
                });
                let waits = match ahead {
                    Some(ahead) => Some(format!(
                        "{} merges into {} first",
                        ahead.label(),
                        ahead.base_branch
                    )),
                    None if view.continues_run() => None,
                    None => self.run_just_ended(&conn, &snapshot, &view)?,
                };
                match waits {
                    None => self.run_refused(&conn, item, &item.payload.workflow, now)?,
                    waits => waits,
                }
            }
            PREPARE_PHASE => self.prepare_waits(&conn, &snapshot, item, &view, now)?,
            // The workflow of a hand-off (#4076) is admitted as a ticket run is.
            HANDOFF_PHASE => match handoff_workflow(item) {
                Some(workflow) => self.run_refused(&conn, item, workflow, now)?,
                None => None,
            },
            _ => match self.merge_order(&conn, item)? {
                None => self.merge_waits(&conn, &snapshot, item, &view, now)?,
                waits => waits,
            },
        };
        // Nothing else keeps it: a ticket a person approved is read in this poll, unless it
        // already was, so that the approval is checked against the text of the moment it starts. While it waits, the
        // kept read counts as for any other ticket.
        let wait = match wait {
            None if matches!(phase.name.as_str(), CHECK_PHASE | RUN_PHASE)
                && item
                    .payload
                    .start_hold
                    .as_ref()
                    .is_some_and(|r| r.approval.is_some()) =>
            {
                self.start_held(&conn, item, &view, now, true)?
            }
            wait => wait,
        };
        Ok(match wait {
            Some(reason) => StartGate::NotYet { reason },
            None => StartGate::Go,
        })
    }

    /// The item's stage ranks it (#4227): `rank << 32 | position`, so that a merge goes before a
    /// preparation, a review before an implementation, and the queue's order within a rank. A
    /// waiter older than the ranking's `max_wait` moves up one rank. runkon never asks about
    /// runs started outside the queue or runs answered at a gate, which go first.
    fn pool_priority(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        waiting_since: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> i64 {
        let (pr_open, slug) = {
            let state = self.state();
            let slug = state.repo_slugs.get(&item.id).cloned();
            (state.pr_open.contains(&item.id), slug)
        };
        let waiting = Waiting {
            item: &item.payload,
            repo_slug: slug.as_deref(),
            phase,
            key: rank_key(&phase.name, &item.payload, pr_open),
        };
        let rank = self.ranking.rank(&waiting).min(MAX_RANK);
        let max_wait = self.ranking.max_wait(&waiting);
        // The tickets a `queue pause --except` names go first (#3911): they are the ones the
        // pause is for.
        if self.state().excepted.contains(&item.id) {
            return combine(0, item.position);
        }
        combine(
            effective_rank(rank, waiting_since, now, max_wait),
            item.position,
        )
    }

    fn subject(&self, item: &RunkonItem) -> String {
        item.payload.ticket_id.clone()
    }

    fn fingerprint(&self, item: &RunkonItem, phase: &PhaseDef) -> HostResult<Option<String>> {
        if phase.name.as_str() != CHECK_PHASE {
            return Ok(None);
        }
        let conn = self.conn()?;
        let now = self.now();
        if item.is_parked() {
            self.held_fingerprint(&conn, item, now)
        } else {
            self.forget_settling(item);
            self.due_fingerprint(&conn, item, now).map_err(host_error)
        }
    }

    /// Usage holds only what starts ([`QueueHost::may_start`]). Asked here, it would also keep a
    /// started run from its next place.
    fn admit(
        &self,
        _item: &RunkonItem,
        _pool: &PoolKey,
        _now: DateTime<Utc>,
    ) -> HostResult<Admission> {
        Ok(Admission::Admitted)
    }

    /// A merge gives its place up at a gate only when its workflow brings a moved base in
    /// afterwards: without that step it would merge on a base it never saw. One whose workflow
    /// can't be read keeps its place too.
    fn keeps_place_at_gates(&self, item: &RunkonItem, phase: &PhaseDef) -> HostResult<bool> {
        // `merge-prepared` asks no person (#4217); `prepare-merge` has no merge place.
        if phase.name.as_str() != MERGE_PHASE || has_prepare(item) {
            return Ok(false);
        }
        let conn = self.conn()?;
        let view = self.view(&conn, item)?;
        Ok(match merge_def(&conn, &self.config, &view) {
            Ok(def) => !syncs_base(&def),
            Err(e) => {
                tracing::warn!("queue: reading {}'s {MERGE_WORKFLOW}: {e}", view.label());
                true
            }
        })
    }

    fn notify(&self, event: &QueueEvent) -> HostResult<()> {
        self.deliver(event)
    }

    fn prepare(&self, item: &RunkonItem, phase: &PhaseDef) -> HostResult<HashMap<String, String>> {
        let conn = self.conn_to_start()?;
        let admission = self.admission(item, phase);
        match phase.name.as_str() {
            CHECK_PHASE => {
                if let Err(problem) = admission {
                    let note = format!("not checked: {problem}; it starts unchecked");
                    return Err(StartProblem::Unchecked(unchecked(note)).into_error());
                }
                self.prepare_check(&conn, item)?;
            }
            RUN_PHASE => {
                // `queue recheck` sent it back to its check (#4303) after the poll read it and
                // before the claim. runkon gives the claim back; a worktree made now would only
                // have the check skipped.
                if item.next_phase().is_none_or(|p| p.as_str() != RUN_PHASE) {
                    return Err(QueueError::transient(SENT_BACK_TO_CHECK));
                }
                admission.map_err(StartProblem::into_error)?;
                self.prepare_run(&conn, item)?;
            }
            PREPARE_PHASE => {
                // `may_start` holds it, and the driver moves it to merge after the poll.
                if !self.has_split(&conn, item)? {
                    return Err(QueueError::transient(NO_SPLIT));
                }
                admission.map_err(StartProblem::into_error)?;
                let view = self.view(&conn, item)?;
                self.needs_worktree(&conn, &view, "prepare and merge its PR by hand")?;
                self.check_person_hold(&conn, item, &view)?;
            }
            // The hand-off's workflow runs on the item's worktree (#4076).
            HANDOFF_PHASE => {
                admission.map_err(StartProblem::into_error)?;
                let view = self.view(&conn, item)?;
                self.needs_worktree(&conn, &view, "run the hand-off's workflow by hand")?;
                if let Some(run_id) = resumed_run(item) {
                    let run = crate::workflow::get_workflow_run(&conn, run_id)
                        .map_err(|e| start_error(e.to_string(), &e))?;
                    if run.is_none() {
                        return Err(StartProblem::Park(format!(
                            "the run {run_id} to resume no longer exists"
                        ))
                        .into_error());
                    }
                }
            }
            _ => {
                admission.map_err(StartProblem::into_error)?;
                let view = self.view(&conn, item)?;
                self.needs_worktree(&conn, &view, "verify and merge its PR by hand")?;
                self.check_person_hold(&conn, item, &view)?;
            }
        }
        Ok(HashMap::new())
    }

    fn create_run(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        launch: &PhaseLaunch,
    ) -> HostResult<String> {
        let conn = self.conn_to_start()?;
        // Afresh, with the worktree `prepare` made.
        let item = self.get(&item.id)?.ok_or(QueueError::NotFound(item.id))?;
        let view = self.view(&conn, &item)?;
        let repo = self
            .repo(&conn, &view.repo_id)
            .map_err(|e| start_error(e.to_string(), &e))?;
        let worktree = match phase.name.as_str() {
            CHECK_PHASE => None,
            _ => Some(self.needs_worktree(&conn, &view, "start it over")?),
        };
        let admitted = self
            .admission(&item, phase)
            .map_err(StartProblem::into_error)?;
        let request = RunRequest {
            item: &view,
            repo: &repo,
            worktree: worktree.as_ref(),
            workflow: &launch.workflow,
            inputs: &launch.inputs,
            admitted: admitted.as_ref(),
        };
        let run_id = self
            .launcher
            .create_run(&conn, &self.config, &request)
            .map_err(|e| {
                let what = match phase.name.as_str() {
                    CHECK_PHASE => return start_error(e.to_string(), &e),
                    PREPARE_PHASE => "preparation",
                    MERGE_PHASE => "merge",
                    HANDOFF_PHASE => "hand-off's workflow",
                    _ => "run",
                };
                let message = format!("starting the {what} for {}: {e}", view.label());
                if passes_by_itself(&e) {
                    return QueueError::transient(message);
                }
                // As the live queue does: any failed launch is tried again.
                StartProblem::Failed {
                    message,
                    may_pass: true,
                }
                .into_error()
            })?;
        // As below, this may not fail the start. Not kept on the item: runkon writes the item
        // next, and only if it is as it was.
        if let Err(e) = self.keep_pool(&conn, &item.id, phase, &run_id) {
            tracing::warn!("queue: couldn't keep the pool of run {run_id}: {e}");
        }
        // The run exists now, so nothing below may fail the start. runkon keeps the id in the
        // phase; this copy outlives it.
        let recorded = self.edit(&item.id, |p| match phase.name.as_str() {
            CHECK_PHASE => {
                p.runs.check = Some(run_id.clone());
                p.check = None;
            }
            RUN_PHASE => {
                p.runs.run = Some(run_id.clone());
                // A new ticket run makes a new PR head: what was prepared or merged of the old
                // one is over (#4217).
                p.runs.prepare = None;
                p.runs.merge = None;
                p.base_to_prepare = false;
                p.already_fixed = None;
                p.sign_off = None;
                p.resume_from_step = None;
                p.hold_merge = None;
                p.fix_from_note = None;
            }
            HANDOFF_PHASE => p.runs.handoff = Some(run_id.clone()),
            // The run has the note's inputs now (#4251): a later run is a plain one.
            PREPARE_PHASE => {
                p.runs.prepare = Some(run_id.clone());
                p.runs.merge = None;
                p.fix_from_note = None;
            }
            _ => {
                p.runs.merge = Some(run_id.clone());
                p.fix_from_note = None;
            }
        });
        if let Err(e) = recorded {
            tracing::warn!(
                "queue: couldn't record run {run_id} of {}: {e}",
                view.label()
            );
        }
        Ok(run_id)
    }

    fn start_run(
        &self,
        item: &RunkonItem,
        _phase: &PhaseDef,
        run_id: &str,
        start: &RunStart,
    ) -> HostResult<()> {
        let conn = self.conn_to_start()?;
        let build = self.branch_build_for(&item.payload.repo_id, &item.payload.base_branch);
        if let Some(path) = &build {
            self.state()
                .build_users
                .insert(item.id.to_string(), path.clone());
        }
        let started = self
            .launcher
            .start_run(&conn, run_id, start, build.as_deref());
        started.map_err(|e| {
            StartProblem::Failed {
                message: format!("starting run {run_id}: {e}"),
                may_pass: true,
            }
            .into_error()
        })
    }

    fn resume_run(&self, run_id: &str, resume: &RunResume) -> HostResult<()> {
        let conn = self.conn()?;
        // A dismissed run isn't resumable until the dismissal is undone (#4078). Refuse here,
        // without launching a process that would only fail the same way.
        if let Some(run) = crate::workflow::get_workflow_run(&conn, run_id).map_err(host_error)? {
            if let Some(refusal) = crate::workflow::dismissed_run_refusal(&run) {
                return Err(QueueError::host(refusal));
            }
        }
        // A person's retry of an item whose run still goes on (#4501): the run is the item's
        // again, and a second engine would kill the running step's agent and run it twice. A run
        // that has ended isn't held, whatever its lease (#4570); one whose engine is still
        // finishing was held back in `prepare_run`, so nothing returns here without a resume
        // unless a run of the tree is alive.
        let retried = matches!(resume.reason, ResumeReason::Retried { .. });
        if retried && tree_is_held(&conn, run_id, self.now()).map_err(host_error)? {
            tracing::info!("queue: run {run_id} still runs; the retry starts no second process");
            return Ok(());
        }
        let build = self.branch_build_of_run(&conn, run_id);
        self.launcher
            .resume_run(&conn, run_id, resume, build.as_deref())
            .map_err(host_error)
    }

    fn run_ended(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        run: &WorkflowRun,
    ) -> HostResult<RunVerdict> {
        self.run_is_over(item, phase, &run.id)
    }

    fn run_missing(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        run_id: &str,
    ) -> HostResult<RunVerdict> {
        self.run_is_over(item, phase, run_id)
    }

    fn start_failed(
        &self,
        item: &RunkonItem,
        phase: &PhaseDef,
        error: &QueueError,
    ) -> HostResult<StartVerdict> {
        let problem = StartProblem::of(error);
        if phase.name.as_str() == CHECK_PHASE {
            let record = match problem {
                Some(StartProblem::Unchecked(record)) => record.clone(),
                Some(problem) => unchecked(check_not_started(&problem.to_string())),
                None => unchecked(check_not_started(&error.to_string())),
            };
            let note = self.go_on_unchecked(item, record)?;
            return Ok(StartVerdict::Skip { note });
        }
        let preparing = phase.name.as_str() == PREPARE_PHASE;
        let merging = phase.name.as_str() == MERGE_PHASE;
        let what = if merging {
            "couldn't start the merge"
        } else if preparing {
            "couldn't start the preparation"
        } else if phase.name.as_str() == HANDOFF_PHASE {
            "couldn't start the hand-off's workflow"
        } else {
            "couldn't start"
        };
        let reason = match problem {
            Some(StartProblem::Park(reason)) => reason.clone(),
            Some(StartProblem::Failed {
                message,
                may_pass: false,
            }) => format!("{what}: {message}"),
            _ if !is_last_try(item) => return Ok(StartVerdict::Default),
            _ => {
                let message = problem.map_or_else(|| error.to_string(), ToString::to_string);
                format!("{what} after {} attempts: {message}", tries(item))
            }
        };
        if merging {
            // After a sign-off the item still names the refused run; this merge has none.
            self.edit(&item.id, |p| {
                p.runs.merge = None;
                p.sign_off = None;
            })?;
        }
        if preparing {
            self.edit(&item.id, |p| {
                p.runs.prepare = None;
                p.sign_off = None;
            })?;
        }
        Ok(StartVerdict::Fail { error: reason })
    }
}

/// Why a queue pause with `--except` (#3911) holds the start of `item`'s `phase`, or
/// `None` when it doesn't: there is no such pause, it names the item, or the phase finishes the
/// item (a preparation or a merge) and the pause lets merges finish. Such a pause is
/// conductor's, so this start check is what holds the queue. A failed read is logged and holds the
/// item: the queue never starts what a pause it couldn't read may be holding.
fn held_by_except_pause(
    pause: std::result::Result<Option<crate::queue::QueuePause>, String>,
    item: &QueueItem,
    phase: &PhaseDef,
) -> Option<String> {
    let pause = match pause {
        Ok(pause) => pause?,
        Err(e) => return Some(format!("could not read the queue pause: {e}")),
    };
    if pause.except.is_empty() || pause.excepts(item) {
        return None;
    }
    if phase.finishing && pause.let_merges_finish {
        return None;
    }
    let why = pause
        .reason
        .as_deref()
        .map(|r| format!(": {r}"))
        .unwrap_or_default();
    Some(format!(
        "the queue is paused except for {}{why}",
        pause.except.join(", ")
    ))
}
