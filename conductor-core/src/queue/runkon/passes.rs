//! What conductor does around each poll of runkon's runner (#4020): the passes of the live
//! queue's tick that runkon has no question for.
//!
//! [`QueueDriver::poll`] runs them in the live queue's order. Before the poll, so that it starts
//! nothing they would have stopped:
//!
//! 0. The free disk space is read (#4449): below `[queue] min_free_disk_gb` nothing new starts.
//! 1. An item parked at merge whose PR a person merged is done (#3880), and a held one whose PR
//!    was closed is a failed merge (#3920).
//! 2. The items behind a parked one say so, or stop saying it.
//! 3. A merge that failed on a transient GitHub error runs again once its retry time came
//!    (#4265), as `queue retry --action merge_again` would.
//! 4. A `retry --after` whose other item is done gets the new base in its worktree (#3877).
//!    runkon releases the retry itself.
//! 5. A `queue hold` is released or ended (#3933).
//! 6. A being-fixed mark that ran out is announced again (#3877).
//! 7. An approved item that a `[[queue.hold_merge]]` rule matches is held (#3920), and one that a
//!    `[[queue.finish_on_approve]]` rule matches is handed off (#4076), after the rule's workflow
//!    when it has one. Rules of both lists that match, or rules that can't be read, park it as a
//!    failed merge.
//! 8. The base checks after a merge go on (#3934). Before them, about once a minute, the head
//!    of each base that has `prepared` items is read from `origin`, and a new one queues the
//!    same checks (#4218): a direct push or a hand merge changes the base too.
//! 9. Runs that waited for a place in their own process, and are gone, leave the line (#4086).
//! 10. Each approved item goes to the phase its repo merges with (#4217): `prepare` where the
//!     pipeline base has `merge-prepared`, else straight to `merge` with `verify-and-merge`. An
//!     item stored before the `prepare` phase is moved into it. One that a runner before 0.45.0
//!     parked to send it back to `prepare` goes there (#4351).
//! 11. About once a minute, the releases the items wait for or target are watched (#3819): a
//!     release whose PR merged and whose tag is on the default branch has shipped, and the next
//!     release's branch is created or accepted for the items added `--after-release`, or they
//!     park when it lacks the release. A release with no open issue left is announced as ready
//!     to ship. Its GitHub lookups run on a thread of their own (#4478), and a release whose
//!     items all finished before the runner started isn't watched. The branches whose pipeline
//!     base needs a newer conductor are found, so that their items wait for it.
//!
//! After it: the approved items are put in their phase again (10), as the poll moves items on,
//! then base checks are queued for the merges it recorded, what the poll found of each item's
//! blockers is stored for the readers that may not ask GitHub, and the two notices about the whole
//! queue go out. Last, the worktrees of merged items are cleaned up on a thread of their own
//! (#4352), whose failures are only logged. Then the runner's notes for `queue status` are written.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use runkon_queue::{
    ItemId, ParkReason, PhaseState, PhaseStep, PollReport, QueueError, QueueEvent, QueueHost,
    RetryOption, Runner,
};
use rusqlite::Connection;

use super::branch_builds::BranchBuilds;
use super::host::{host_error, send_back_reason, ConductorQueueHost, Snapshot};
use super::item::{ConductorItem, FinishedRun, PhaseRuns, MERGE_PHASE, PREPARE_PHASE, RUN_PHASE};
use super::mapping::{
    add_handoff, add_prepare, drop_prepare, forget_preparation, has_prepare, has_sent_back_park,
    is_prepared, merge_after, set_merge_hold, upgrade_sent_back_park, waits_for_retry, RunkonItem,
};
use super::merged_cleanup::MergedCleanups;
use super::release_start::ReleaseStarts;
use super::release_watch::{
    Batch, Found, ReleaseLookups, RELEASE_LOOKUP_BUDGET, RELEASE_LOOKUP_GRACE,
    RELEASE_WATCH_AFTER_DONE_SECS,
};
use crate::error::Result;
use crate::notify::queue::{needs_conductor_event, release_ready_event, release_started_event};
use crate::notify::{NeedsConductorArgs, ReleaseReadyArgs, ReleaseStartedArgs};
use crate::queue::after::{base_not_merged, mark_ran_out, ticket_label};
use crate::queue::base_check::{lane_key, park_reason, queue_checks_in_lane, queue_checks_of};
use crate::queue::check::{checks_pending, held_key, throttle_due_every};
use crate::queue::follow_up::{FollowUpEvent, FollowUpHost, FollowUps, PendingCheck};
use crate::queue::hold::{on_end, EndAction};
use crate::queue::outside::drop_dead_waiters;
use crate::queue::parking::{apply_wait_change, reached_from_roots, wait_change, WaitChange};
use crate::queue::pool_commands::forget_gone_commands;
use crate::queue::readiness::{
    evaluate_with, merged_own_pr, own_pr_of, prefetch_states_of, stored_done_after, waits_to_start,
};
use crate::queue::release_wait::{
    is_ready, lacks_reason, needs_newer, orphaned_text, queue_goes_into, read_shipped_releases,
    ready_key, release_version, ticket_milestone, write_shipped_releases, BaseNeeds, BranchOutcome,
    MilestoneIssue, NeedsConductor, QueueRelease, ReleaseState, RELEASE_PREFIX,
};
use crate::queue::retry::{close_issue, parked_in_own_run, unavailable};
use crate::queue::run_ops::{clear_pause_of, pause_run_at, tree_is_held};
use crate::queue::runner::{
    approved_ending, closed_unmerged, empty_summary, outside_end, read_notes,
    unreadable_merge_holds, write_notes, ApprovedEnding, Outside, PrepareAgain, ReadyKey,
    RunnerNotes, SendBackKind, READINESS_EVERY,
};
use crate::queue::transient_retry;
use crate::queue::watch::cost_cap::{self, CapPause, COST_CAP_BY};
use crate::queue::{
    item_left_to_run, item_worktree, park_kind_at, IssueCloser, MergeLookup, ParkKind, ParkedFrom,
    QueueItem, QueueState,
};
use crate::repo::Repo;
use crate::usage::parse_time;
use crate::workflow::{classify_run, get_workflow_run, RunClass, WorkflowRunStatus};

type HostResult<T> = std::result::Result<T, QueueError>;

/// runkon's runner with conductor as its host.
pub type ConductorRunner = Runner<ConductorItem, ConductorQueueHost>;

/// What [`ConductorQueueHost::reconcile_waits`] changed.
#[derive(Debug, Default)]
pub(super) struct WaitsReport {
    /// The label of each item that newly waits behind a parked one, with that one's id.
    parked: Vec<(String, String)>,
}

impl WaitsReport {
    /// The labels of the items that newly wait behind `root`.
    pub(super) fn behind(&self, root: &ItemId) -> Vec<String> {
        let root = root.to_string();
        self.parked
            .iter()
            .filter(|(_, behind)| *behind == root)
            .map(|(label, _)| label.clone())
            .collect()
    }
}

impl ConductorQueueHost {
    /// Record on each item downstream of a parked one which item it waits behind, and clear that
    /// on every other, as [`reconcile_parked`](crate::queue::parking::reconcile_parked) does for
    /// a command. Nothing is parked; its open blocker is what keeps such an item from starting.
    pub(super) fn reconcile_waits(&self, conn: &Connection) -> HostResult<WaitsReport> {
        let snapshot = self.snapshot(conn)?;
        let reached = reached_from_roots(conn, &snapshot.views).map_err(host_error)?;
        let mut report = WaitsReport::default();
        for (item, view) in snapshot.pairs() {
            let root = reached.get(&view.ticket_id).copied();
            let Some(change) = wait_change(item, view, root) else {
                continue;
            };
            self.update(&item.id, |item| {
                apply_wait_change(item, &change);
                Ok(Vec::new())
            })?;
            if let (WaitChange::Set { new: true, .. }, Some(root)) = (&change, root) {
                report.parked.push((view.label(), root.id.clone()));
            }
        }
        Ok(report)
    }

    /// Park `id` as failed in its phase with `reason`, after `change` to conductor's data. Not
    /// when it parked or finished meanwhile.
    pub(super) fn park_failed(
        &self,
        id: &ItemId,
        run_id: Option<&str>,
        reason: &str,
        change: impl Fn(&mut ConductorItem),
    ) -> HostResult<()> {
        let now = self.now();
        self.update(id, |item| {
            if item.is_parked() || item.is_done() {
                return Ok(Vec::new());
            }
            change(&mut item.payload);
            // A merge hold stays, as it does on any park: it holds again after a retry.
            if waits_for_retry(item) {
                item.after = None;
            }
            let mut events = Vec::new();
            // An approved item is still in `run` until runkon moves it on, and its retry is of
            // the merge.
            if at_end_of_run(item) {
                events = item.advance(now)?;
            }
            let reason = ParkReason::Failed {
                phase: item.current_phase().cloned(),
                run_id: run_id.map(str::to_string),
                error: reason.to_string(),
            };
            events.extend(item.park(reason, now)?);
            Ok(events)
        })
        .map(|_| ())
    }

    /// Close the parked item `id` as already fixed (#3891): its GitHub issue through `closer`,
    /// then the item. True when an issue was closed; the issue of another tracker is a person's
    /// to close. When closing it fails the item is unchanged.
    pub fn close_as_fixed(&self, id: &ItemId, closer: &dyn IssueCloser) -> Result<bool> {
        let conn = self.open()?;
        let item = self.get(id)?.ok_or(QueueError::NotFound(*id))?;
        let view = self.view(&conn, &item)?;
        if park_kind_at(&view, self.now()) != Some(ParkKind::AlreadyFixed) {
            return Err(unavailable(format!(
                "{}'s run didn't find it already fixed, so there is nothing to close it as",
                view.label()
            )));
        }
        let closed = close_issue(&conn, &view, closer)?;
        let now = self.now();
        self.update(id, |item| item.retry(RetryOption::CloseAsDone, now))?;
        Ok(closed)
    }
}

fn at_end_of_run(item: &RunkonItem) -> bool {
    matches!(
        &item.phase,
        PhaseState::InPhase { name, step: PhaseStep::Done, .. } if name.as_str() == RUN_PHASE
    )
}

/// The runs `view` names, for an item whose phase no longer holds one.
fn runs_of(view: &QueueItem) -> PhaseRuns {
    PhaseRuns {
        check: view.check.as_ref().and_then(|c| c.run_id.clone()),
        run: view.workflow_run_id.clone(),
        prepare: view.prepare_run_id.clone(),
        merge: view.merge_run_id.clone(),
        // The view names no hand-off run: the caller keeps the item's.
        handoff: None,
    }
}

/// Whether `item`, approved, has nothing started since: its ticket run is done, or it waits in
/// `prepare` or `merge` with no run, unparked. Only such an item is handed off (#4076).
fn waits_after_approval(item: &RunkonItem) -> bool {
    if item.is_parked() || waits_for_retry(item) {
        return false;
    }
    match &item.phase {
        PhaseState::InPhase {
            name,
            step: PhaseStep::Done,
            ..
        } => name.as_str() == RUN_PHASE,
        PhaseState::InPhase {
            name,
            step: PhaseStep::Waiting,
            run_id: None,
            resume: None,
            ..
        } => matches!(name.as_str(), PREPARE_PHASE | MERGE_PHASE),
        _ => false,
    }
}

/// Whether `item` waits in phase `name` with no run, nothing to resume and no `retry --after`. A
/// merge hold doesn't count: it holds only the merge.
fn waits_in(item: &RunkonItem, name: &str) -> bool {
    !waits_for_retry(item)
        && !item.is_parked()
        && matches!(
            &item.phase,
            PhaseState::InPhase {
                name: phase,
                step: PhaseStep::Waiting,
                run_id: None,
                resume: None,
                ..
            } if phase.as_str() == name
        )
}

/// What one [`QueueDriver::poll`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriverReport {
    /// What runkon's runner did.
    pub poll: PollReport,
    /// The items whose base check started.
    pub base_checks: Vec<String>,
    /// The `prepared` items a failed base check sent back to prepare (#4218), by label.
    pub sent_back: Vec<String>,
    /// What failed in the passes around it. A failure on one item doesn't stop the rest.
    pub errors: Vec<String>,
}

impl DriverReport {
    fn note(&mut self, message: String) {
        tracing::warn!("queue: {message}");
        self.errors.push(message);
    }
}

/// The item's own ticket run, when it completed after the item was parked in it (#4524): the item
/// is parked as failed in its `run` phase (not a hand-off's or the merge lane's), and its recorded
/// run is completed, with an end after the park. `None` otherwise.
fn finished_run_of(
    conn: &Connection,
    item: &RunkonItem,
    view: &QueueItem,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let Some(park) = item.park.as_ref() else {
        return Ok(None);
    };
    let in_run =
        matches!(&item.phase, PhaseState::InPhase { name, .. } if name.as_str() == RUN_PHASE);
    if !in_run || !parked_in_own_run(view, now) {
        return Ok(None);
    }
    let Some(run_id) = view.workflow_run_id.as_deref() else {
        return Ok(None);
    };
    let Some(run) = get_workflow_run(conn, run_id)? else {
        return Ok(None);
    };
    let ended = run.ended_at.as_deref().and_then(parse_time);
    let after_park = ended.is_some_and(|ended| ended > park.since);
    Ok((run.status == WorkflowRunStatus::Completed && after_park).then(|| run_id.to_string()))
}

/// One pass around a poll.
type Pass = fn(&mut QueueDriver, &Connection, DateTime<Utc>, &mut DriverReport) -> HostResult<()>;

/// How long what a pipeline base needs of conductor is reused before it is read again.
const MIN_CONDUCTOR_REREAD: std::time::Duration = std::time::Duration::from_secs(600);

/// runkon's runner with the passes it has no question for. One per process, like the runner:
/// what it remembers between polls isn't stored, and a restart starts over.
pub struct QueueDriver {
    pub(super) host: Arc<ConductorQueueHost>,
    runner: ConductorRunner,
    follow_ups: FollowUps,
    last_outside_merge: Option<DateTime<Utc>>,
    /// When the PRs of the items whose run completed after their park were last looked at
    /// (#4524): at most once every [`READINESS_EVERY`].
    last_finished_run_look: Option<DateTime<Utc>>,
    /// The waiting retries whose worktree has the base of the item they wait for.
    base_merged: HashSet<(ItemId, ItemId)>,
    not_ready_announced: Option<String>,
    /// Whether the last poll left something to run; `None` before the first.
    was_busy: Option<bool>,
    /// The notes this runner wrote last.
    notes: RunnerNotes,
    /// When each approved item's merge hold rules were last read: at most once per
    /// [`READINESS_EVERY`], however often the wake signal starts a poll (#4130).
    merge_holds_read: HashMap<ItemId, DateTime<Utc>>,
    /// When the heads of the bases with `prepared` items were last read from `origin` (#4218).
    last_remote_watch: Option<DateTime<Utc>>,
    /// The head of `origin/<base>` last read, per lane ([`lane_key`]) with `prepared` items.
    remote_bases: HashMap<String, String>,
    /// The worktrees of merged items that are still to be cleaned up (#4352).
    merged_cleanups: MergedCleanups,
    /// The time of the first poll: a release whose items all finished before it is in the past
    /// (#4478).
    started_at: Option<DateTime<Utc>>,
    /// When the releases were last watched (#3819).
    last_release_watch: Option<DateTime<Utc>>,
    /// The releases found shipped, by repo id and version: no longer watched for readiness. Read
    /// from the store at the first poll, and stored when one ships (#4478).
    shipped_releases: HashSet<(String, String)>,
    /// The releases announced as ready, or whose milestone was found closed: once all their items
    /// finished they are no longer watched (#4478).
    settled_releases: HashSet<(String, String)>,
    /// The batch of release lookups on its own thread (#4478).
    release_lookups: ReleaseLookups,
    /// The releases the last batch didn't reach: they go first in the next.
    unchecked_releases: Vec<(String, String)>,
    /// What the release watch last found of each watched release, with the key
    /// `queue.release_ready` is deduped on when it is ready (#4748).
    pub(super) release_found: HashMap<(String, String), (QueueRelease, Option<String>)>,
    /// The queued releases that aren't done (#4454), by repo id and version: watched too.
    pub(super) queued_releases: Vec<(String, String)>,
    /// When the start of each queued release, by its row's id, was last tried and failed: tried
    /// again at most once every [`READINESS_EVERY`].
    pub(super) release_start_tries: HashMap<String, DateTime<Utc>>,
    /// The starts of queued releases on their threads (#4454).
    pub(super) release_starts: ReleaseStarts,
    /// The build of conductor this runner is (#4454): a runner of the version an install pause
    /// waits for ends it.
    pub(super) build: String,
    /// The approved release runs the install pause has no concern with: not read again.
    install_skip: HashSet<String>,
    /// What the release watch found, in queue order, for the notes.
    releases: Vec<QueueRelease>,
    /// The ready keys of the ready releases among them, for the queue wait (#4748).
    ready_keys: Vec<ReadyKey>,
    needs_conductor: Vec<NeedsConductor>,
    /// What the pipeline base of each (repo id, base branch) needs, and when it was read. Reading
    /// resolves the base and may download it, so a result, a failure too, is reused for
    /// [`MIN_CONDUCTOR_REREAD`].
    min_conductor_read: HashMap<(String, String), (DateTime<Utc>, Option<BaseNeeds>)>,
    /// The build of conductor of each base branch (#4752).
    branch_builds: BranchBuilds,
}

impl QueueDriver {
    /// A driver of `runner`, which was started with `host` and the host's queue store.
    pub fn new(host: Arc<ConductorQueueHost>, runner: ConductorRunner) -> Self {
        Self {
            host,
            runner,
            follow_ups: FollowUps::default(),
            last_outside_merge: None,
            last_finished_run_look: None,
            base_merged: HashSet::new(),
            not_ready_announced: None,
            was_busy: None,
            notes: RunnerNotes::default(),
            merge_holds_read: HashMap::new(),
            last_remote_watch: None,
            remote_bases: HashMap::new(),
            merged_cleanups: MergedCleanups::default(),
            started_at: None,
            last_release_watch: None,
            shipped_releases: HashSet::new(),
            settled_releases: HashSet::new(),
            release_lookups: ReleaseLookups::default(),
            unchecked_releases: Vec::new(),
            release_found: HashMap::new(),
            queued_releases: Vec::new(),
            release_start_tries: HashMap::new(),
            release_starts: ReleaseStarts::default(),
            build: crate::build_info::VERSION.to_string(),
            install_skip: HashSet::new(),
            releases: Vec::new(),
            ready_keys: Vec::new(),
            needs_conductor: Vec::new(),
            min_conductor_read: HashMap::new(),
            branch_builds: BranchBuilds::default(),
        }
    }

    /// Take `disk_hold` as the hold stored in the notes, which a start leaves for the first poll to
    /// read again. Without it the driver's notes (none) equal a poll that finds room, and the
    /// stored hold would never be cleared (#4449).
    pub(super) fn with_stored_disk_hold(
        mut self,
        disk_hold: Option<crate::queue::DiskHold>,
    ) -> Self {
        self.notes.disk_hold = disk_hold;
        self
    }

    pub fn runner(&self) -> &ConductorRunner {
        &self.runner
    }

    /// Be a runner of conductor `build`, for the tests of the install pause (#4454).
    #[cfg(test)]
    pub(super) fn set_build(&mut self, build: &str) {
        self.build = build.to_string();
    }

    /// Wait until every thread the driver started is over, and with it its database connection:
    /// the merged cleanup in flight (#4461) and the release lookups (#4478) and the release starts (#4454). Every fixture that
    /// owns a driver calls this before its database is removed or its driver replaced (#4682), so
    /// a new thread that holds a connection has to be waited for here, and each fixture waits
    /// for it too. Takes no result, so it doesn't move the queue on.
    #[cfg(test)]
    pub(super) fn wait_for_threads(&self) {
        self.merged_cleanups.wait_for_running();
        self.release_lookups.wait_for_running();
        self.release_starts.wait_for_running();
    }

    /// Whether the thread of the merged cleanup in flight has ended, or `None` when none runs. For
    /// the tests of their teardown (#4461).
    #[cfg(test)]
    pub(super) fn merged_cleanup_thread_finished(&self) -> Option<bool> {
        self.merged_cleanups.is_running_thread_finished()
    }

    /// One poll at `now`. The error of runkon's poll, after which the runner may have to stop,
    /// is returned; what fails around it is in the report.
    pub fn poll(&mut self, now: DateTime<Utc>) -> HostResult<DriverReport> {
        let mut report = DriverReport::default();
        let host = self.host.clone();
        let conn = host.open().map_err(host_error)?;
        host.begin_poll(&conn, now)?;
        if self.started_at.is_none() {
            self.started_at = Some(now);
            match read_shipped_releases(&conn) {
                Ok(shipped) => self.shipped_releases = shipped,
                Err(e) => tracing::warn!("queue: reading the shipped releases: {e}"),
            }
        }
        self.drop_cleared_hold(&conn)?;

        let before: [(&str, Pass); 19] = [
            (
                "holding the queue while conductor is installed",
                Self::watch_install_pause,
            ),
            ("checking the free disk space", Self::check_disk),
            (
                "looking for merges made outside the queue",
                Self::adopt_outside_merges,
            ),
            (
                "looking for parked items whose run completed",
                Self::note_finished_runs,
            ),
            (
                "updating the items that wait behind another",
                Self::reconcile,
            ),
            (
                "retrying the merges a GitHub error failed",
                Self::retry_transient_failures,
            ),
            (
                "preparing the retries that wait for another item",
                Self::sync_released,
            ),
            (
                "converting the merge holds stored by 0.43 and 0.44",
                Self::convert_legacy_holds,
            ),
            ("ending being-fixed marks", Self::expire_fixing_marks),
            (
                "stopping the items over the watch mode's cost cap",
                Self::enforce_cost_caps,
            ),
            ("deciding how the approved items end", Self::hold_merges),
            (
                "looking for base changes made outside the queue",
                Self::watch_remote_bases,
            ),
            ("running the base checks", Self::run_base_checks),
            (
                "taking runs that are gone out of line",
                Self::drop_dead_waiters,
            ),
            (
                "forgetting the commands that left the pools",
                Self::forget_gone_commands,
            ),
            (
                "putting the approved items in their phase",
                Self::align_plans,
            ),
            (
                "watching the releases the items wait for",
                Self::watch_releases,
            ),
            ("starting the queued releases", Self::follow_queued_releases),
            (
                "building conductor from the base branches",
                Self::watch_branch_builds,
            ),
        ];
        for (what, pass) in before {
            if let Err(e) = pass(self, &conn, now, &mut report) {
                report.note(format!("{what}: {e}"));
            }
        }

        report.poll = self.runner.poll_once(now)?;

        let after: [(&str, Pass); 8] = [
            (
                "putting the approved items in their phase",
                Self::align_plans,
            ),
            ("queueing base checks", Self::queue_base_checks),
            (
                "running the device suites on the base branches",
                Self::run_branch_suites,
            ),
            ("storing which items are ready", Self::store_unblocked),
            ("storing which blockers are done", Self::store_done_blockers),
            (
                "announcing the tickets that aren't ready",
                Self::notify_held,
            ),
            ("checking for an empty queue", Self::notify_empty),
            ("cleaning up merged worktrees", Self::clean_merged),
        ];
        for (what, pass) in after {
            if let Err(e) = pass(self, &conn, now, &mut report) {
                report.note(format!("{what}: {e}"));
            }
        }
        self.write_notes(&conn, now, report.errors.first().cloned())?;
        Ok(report)
    }

    /// Forget the usage refusals when someone cleared the noted one (`queue run` on a live
    /// runner), so that the next start asks again.
    fn drop_cleared_hold(&mut self, conn: &Connection) -> HostResult<()> {
        if self.notes.hold_until.is_some() {
            let stored = read_notes(conn).map_err(host_error)?;
            if stored.hold_until.is_none() {
                self.host.clear_usage_holds();
                self.notes = stored;
            }
        }
        Ok(())
    }

    /// Note the usage hold in force and the first error of the poll, for `queue status`.
    fn write_notes(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        last_error: Option<String>,
    ) -> HostResult<()> {
        // Cleared during the poll.
        self.drop_cleared_hold(conn)?;
        let (until, message) = self.host.usage_hold(now).unzip();
        let notes = RunnerNotes {
            hold_until: until.map(|t| t.to_rfc3339()),
            hold_message: message,
            last_error,
            disk_hold: self.host.disk_hold(),
            releases: self.releases.clone(),
            ready_keys: self.ready_keys.clone(),
            needs_conductor: self.needs_conductor.clone(),
            conflict_waits: self.host.conflict_waits(),
        };
        if notes != self.notes {
            write_notes(conn, &notes).map_err(host_error)?;
            self.notes = notes;
        }
        Ok(())
    }

    /// Note that the last poll failed with `error`, as far as the database lets it.
    pub(super) fn note_failed_poll(&mut self, error: &QueueError) {
        let host = self.host.clone();
        let noted = host
            .open()
            .map_err(host_error)
            .and_then(|conn| self.write_notes(&conn, Utc::now(), Some(error.to_string())));
        if let Err(e) = noted {
            tracing::warn!("queue: noting the failed poll: {e}");
        }
    }

    /// Read the free disk space, and hold new work while it is short (#4449). A hold that began is
    /// announced, and noted at once, so that the `compute` pool holds its places in this poll.
    fn check_disk(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let began = host.check_disk(now, || {
            read_notes(conn).ok().and_then(|notes| notes.disk_hold)
        });
        if let Some(hold) = &began {
            host.announce_disk_hold(conn, hold);
        }
        if host.disk_hold() != self.notes.disk_hold {
            let last_error = self.notes.last_error.clone();
            self.write_notes(conn, now, last_error)?;
        }
        Ok(())
    }

    fn drop_dead_waiters(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        drop_dead_waiters(conn, now).map(|_| ()).map_err(host_error)
    }

    /// Delete what is known about the commands of `queue pool run` that are in no pool any more
    /// (#4808), such as one that was killed, when no other command polls to do it.
    fn forget_gone_commands(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        forget_gone_commands(conn, now)
            .map(|_| ())
            .map_err(host_error)
    }

    /// Act on the base check in flight, if any, and start no other. False once there is none: a
    /// process that stops waits for that, or it would leave a half-done merge in a worktree.
    pub fn finish_base_check(&mut self) -> HostResult<bool> {
        let conn = self.host.open().map_err(host_error)?;
        let mut store = StoreHost {
            host: &self.host,
            conn: &conn,
            errors: Vec::new(),
            sent_back: Vec::new(),
        };
        let events = self.follow_ups.poll_in_flight(&mut store);
        for e in store.errors {
            tracing::warn!("queue: {e}");
        }
        for event in events {
            tracing::info!("queue: base check: {event:?}");
        }
        Ok(self.follow_ups.busy())
    }

    // -----------------------------------------------------------------------------------
    // Before the poll
    // -----------------------------------------------------------------------------------

    /// GitHub is asked at most once every [`READINESS_EVERY`].
    fn adopt_outside_merges(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        if self.last_outside_merge.is_some_and(|t| now - t < every) {
            return Ok(());
        }
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        let candidates: Vec<(&RunkonItem, &QueueItem)> = snapshot
            .pairs()
            .filter(|(_, v)| {
                (v.state == QueueState::Parked && v.parked_from == Some(ParkedFrom::Merge))
                    || v.state == QueueState::HandedOff
            })
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        self.last_outside_merge = Some(now);
        for (item, view) in candidates {
            if let Err(e) = self.adopt_one(conn, item, view, now) {
                report.note(format!(
                    "checking whether {}'s PR merged: {e}",
                    view.label()
                ));
            }
        }
        Ok(())
    }

    fn adopt_one(
        &mut self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
        now: DateTime<Utc>,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let repo = host.repo(conn, &view.repo_id).map_err(host_error)?;
        let find_pr = || match view.worktree_id.as_deref() {
            Some(worktree) => host.find_pr(conn, &view.repo_id, worktree),
            None => Ok(None),
        };
        let found = host
            .with_lookup(|lookup| outside_end(conn, lookup, &repo, view, find_pr))
            .map_err(host_error)?;
        match found {
            Outside::Nothing => {}
            Outside::Closed(pr) => {
                let what = if view.state == QueueState::HandedOff {
                    "handed-off"
                } else {
                    "held"
                };
                tracing::info!(
                    "queue: {}: {what} PR #{pr} was closed without merging",
                    view.label()
                );
                host.park_failed(
                    &item.id,
                    view.merge_run_id.as_deref(),
                    &closed_unmerged(pr),
                    |p| {
                        p.hold_merge = None;
                        p.handed_off = None;
                        p.pr_number = Some(pr);
                    },
                )?;
            }
            Outside::Merged(pr) => {
                tracing::info!(
                    "queue: {}: PR #{pr} merged into {} outside the queue",
                    view.label(),
                    view.base_branch
                );
                host.update(&item.id, |item| {
                    if item.is_done() {
                        return Ok(Vec::new());
                    }
                    item.park = None;
                    item.after = None;
                    // Not `close_as_done`, which says a person closed it and not that it merged.
                    item.phase = PhaseState::Done {
                        closed_by_person: false,
                        at: now,
                    };
                    let p = &mut item.payload;
                    p.hold_merge = None;
                    p.handed_off = None;
                    p.waits_behind = None;
                    p.pr_number = p.pr_number.or(Some(pr));
                    p.runs = PhaseRuns {
                        handoff: p.runs.handoff.take(),
                        ..runs_of(view)
                    };
                    Ok(vec![QueueEvent::ItemDone {
                        item: item.id,
                        closed_by_person: false,
                    }])
                })?;
                host.state().merged.push(view.clone());
                // Queued now, so that its base's next merge waits for them in this poll.
                self.queue_merged(conn)?;
            }
        }
        Ok(())
    }

    /// Note on each item parked in its ticket run whose own run completed after the park, and whose
    /// PR is open, that a retry can take it on from that run (#4524): [`FinishedRun`]. A retry
    /// reads the mark, so `queue status`, `queue wait` and the API ask GitHub nothing. The mark is
    /// cleared from an item it no longer fits. GitHub is asked at most once every
    /// [`READINESS_EVERY`]; nothing else is changed, and the item stays parked.
    fn note_finished_runs(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        let due = self.last_finished_run_look.is_none_or(|t| now - t >= every);
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        let mut to_look = Vec::new();
        for (item, view) in snapshot.pairs() {
            match finished_run_of(conn, item, view, now) {
                Ok(Some(run)) if due => to_look.push((item, view, run)),
                Ok(Some(_)) => {}
                Ok(None) if item.payload.finished_run.is_some() => {
                    host.edit(&item.id, |p| p.finished_run = None)?;
                }
                Ok(None) => {}
                Err(e) => report.note(format!(
                    "checking whether {}'s run completed: {e}",
                    view.label()
                )),
            }
        }
        if to_look.is_empty() {
            return Ok(());
        }
        self.last_finished_run_look = Some(now);
        for (item, view, run) in to_look {
            if let Err(e) = self.note_finished_run(conn, item, view, run) {
                report.note(format!(
                    "checking whether {}'s PR is open: {e}",
                    view.label()
                ));
            }
        }
        Ok(())
    }

    /// [`Self::note_finished_runs`] for one item whose run `run_id` completed after its park: the
    /// mark when its PR is open, none when it has no PR or the PR merged or closed.
    fn note_finished_run(
        &self,
        conn: &Connection,
        item: &RunkonItem,
        view: &QueueItem,
        run_id: String,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let pr = match (view.pr_number, view.worktree_id.as_deref()) {
            (Some(pr), _) => Some(pr),
            (None, Some(worktree)) => host
                .find_pr(conn, &view.repo_id, worktree)
                .map_err(host_error)?,
            (None, None) => None,
        };
        let mark = match pr {
            None => None,
            Some(pr) => {
                let repo = host.repo(conn, &view.repo_id).map_err(host_error)?;
                let open = host
                    .with_lookup(|lookup| -> Result<bool> {
                        let own = own_pr_of(conn, Some(pr), view.worktree_id.as_deref())?;
                        if merged_own_pr(lookup, &repo, &own, &view.base_branch)?.is_some() {
                            return Ok(false);
                        }
                        Ok(!MergeLookup::closed_unmerged_pr(lookup, &repo, pr)?)
                    })
                    .map_err(host_error)?;
                open.then_some(FinishedRun { run_id, pr })
            }
        };
        let records_pr = mark.is_some() && view.pr_number.is_none();
        if item.payload.finished_run != mark || records_pr {
            host.edit(&item.id, |p| {
                p.finished_run = mark.clone();
                if let Some(found) = &mark {
                    p.pr_number = p.pr_number.or(Some(found.pr));
                }
            })?;
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        self.host.reconcile_waits(conn).map(|_| ())
    }

    /// Merge the new base into the worktree of each run retry whose other item is done, once. A
    /// merge retry gets it from `verify-and-merge`.
    fn sync_released(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        let waits: HashMap<ItemId, ItemId> = snapshot
            .items
            .iter()
            .filter(|i| waits_for_retry(i))
            .filter_map(|i| Some((i.id, i.after.as_ref()?.item)))
            .collect();
        self.base_merged
            .retain(|(id, other)| waits.get(id) == Some(other));
        for (item, view) in snapshot.pairs() {
            // A merge hold isn't a retry: the merge brings the base in itself.
            let Some(after) = item.after.as_ref().filter(|_| waits_for_retry(item)) else {
                continue;
            };
            let done = snapshot
                .items
                .iter()
                .any(|other| other.id == after.item && other.is_done());
            // `prepare-merge` and `verify-and-merge` bring the base in themselves.
            let merging = item
                .next_phase()
                .is_some_and(|phase| matches!(phase.as_str(), MERGE_PHASE | PREPARE_PHASE));
            if !done || merging || self.base_merged.contains(&(item.id, after.item)) {
                continue;
            }
            let Some(worktree) = item_worktree(conn, &host.config, view).map_err(host_error)?
            else {
                continue;
            };
            match host.launcher.merge_base(view, &worktree) {
                Ok(()) => {
                    self.base_merged.insert((item.id, after.item));
                }
                Err(e) => {
                    let other = match &item.payload.after_ticket_id {
                        Some(ticket) => ticket_label(conn, ticket).map_err(host_error)?,
                        None => other_label(&snapshot, &after.item),
                    };
                    host.park_failed(
                        &item.id,
                        view.workflow_run_id.as_deref(),
                        &base_not_merged(&view.base_branch, &other, &e),
                        |_| {},
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Make each merge hold stored by 0.43 and 0.44 (`hold` in the payload) runkon's `after` on
    /// the merge phase, which then holds the merge and releases it, or parks the item once its
    /// merge is next when the other item won't merge. An item that waits for a retry's `after`
    /// keeps the old hold until that is released: runkon holds one at a time. An item whose old
    /// hold ended (`hold_ended`) is parked with its reason once its merge is next, as before.
    fn convert_legacy_holds(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        for (item, view) in snapshot.pairs() {
            let Some(hold) = item.payload.hold.clone() else {
                continue;
            };
            if item.is_done() || item.after.is_some() {
                continue;
            }
            let other = hold.item_id.parse::<ItemId>();
            let converted = other.map_err(|e| host_error(e.into())).and_then(|other| {
                host.update(&item.id, |item| {
                    // Changed meanwhile: the next poll looks again.
                    let same = item.payload.hold.as_ref() == Some(&hold);
                    if item.is_done() || item.after.is_some() || !same {
                        return Ok(Vec::new());
                    }
                    item.after = Some(merge_after(other, now));
                    set_merge_hold(&mut item.payload, hold.ticket_id.clone());
                    Ok(Vec::new())
                })
            });
            if let Err(e) = converted {
                report.note(format!(
                    "converting the hold on {}'s merge: {e}",
                    view.label()
                ));
            }
        }
        let snapshot = host.snapshot(conn)?;
        for (item, view) in snapshot.pairs() {
            let Some(reason) = &item.payload.hold_ended else {
                continue;
            };
            if on_end(view.state) != EndAction::ParkNow {
                continue;
            }
            if let Err(e) = host.park_failed(&item.id, None, reason, |p| p.hold_ended = None) {
                report.note(format!("parking {}, whose hold ended: {e}", view.label()));
            }
        }
        Ok(())
    }

    /// Run again the merge of each item that failed on a transient GitHub error, once its retry
    /// time came (#4265): the `merge_again` a person would run, without asking one. An item a
    /// person retried or removed meanwhile only loses the time. A retry runkon refuses leaves
    /// the item parked for a person, and announces it.
    ///
    /// A paused queue holds the merge the retry queues, as it holds any other.
    fn retry_transient_failures(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        for (item, view) in snapshot.pairs() {
            let Some(at) = item.payload.transient_retry_at.as_deref() else {
                continue;
            };
            // An unreadable time is due: the item mustn't wait for ever.
            if crate::usage::parse_time(at).is_some_and(|t| t > now) {
                continue;
            }
            // What the update did: `Some(Ok)` retried it, `Some(Err)` was refused by runkon.
            let outcome: std::cell::RefCell<Option<std::result::Result<(), String>>> =
                std::cell::RefCell::new(None);
            let updated = host.update(&item.id, |item| {
                *outcome.borrow_mut() = None;
                if item.payload.transient_retry_at.is_none() {
                    return Ok(Vec::new());
                }
                if !item.is_parked() {
                    item.payload.transient_retry_at = None;
                    return Ok(Vec::new());
                }
                let before = item.clone();
                match item.retry(RetryOption::RunPhaseAgain, now) {
                    Ok(events) => {
                        item.payload.transient_retry_at = None;
                        // runkon takes every retry for a person's, after which the send-backs no
                        // longer count. This one isn't: the limit goes on.
                        item.send_backs = before.send_backs;
                        *outcome.borrow_mut() = Some(Ok(()));
                        Ok(events)
                    }
                    Err(e) => {
                        *item = before;
                        item.payload.transient_retry_at = None;
                        *outcome.borrow_mut() = Some(Err(e.to_string()));
                        Ok(Vec::new())
                    }
                }
            })?;
            let label = view.label();
            let e = match outcome.into_inner() {
                None => continue,
                Some(Ok(())) => {
                    tracing::info!(
                        "queue: {label}: running its merge again after a transient GitHub error"
                    );
                    continue;
                }
                Some(Err(e)) => e,
            };
            tracing::warn!(
                "queue: {label}: the retry after a transient GitHub error was refused: {e}"
            );
            let Some(updated) = updated.filter(|i| i.is_parked()) else {
                continue;
            };
            let behind: Vec<String> = snapshot
                .views
                .iter()
                .filter(|v| v.parked_on.as_deref() == Some(view.id.as_str()))
                .map(QueueItem::label)
                .collect();
            let shown = host.view(conn, &updated)?;
            let reason = transient_retry::with_retry_note(
                shown.parked_reason.as_deref().unwrap_or_default(),
                updated.payload.transient_retries.saturating_sub(1),
            );
            host.announce_park(
                conn,
                &shown,
                &reason,
                updated.park.as_ref().and_then(|p| p.reason.run_id()),
                None,
                &behind,
            );
        }
        Ok(())
    }

    fn expire_fixing_marks(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        for (item, view) in snapshot.pairs() {
            let Some(mark) = view.being_fixed.as_ref().filter(|m| !m.counts_at(now)) else {
                continue;
            };
            let cleared = host.update(&item.id, |item| {
                if item.being_fixed_at(now).is_none() {
                    item.clear_being_fixed();
                }
                Ok(Vec::new())
            })?;
            let Some(cleared) = cleared.filter(|i| i.being_fixed_at(now).is_none()) else {
                continue;
            };
            let Some(park) = &cleared.park else {
                continue;
            };
            let behind: Vec<String> = snapshot
                .views
                .iter()
                .filter(|v| v.parked_on.as_deref() == Some(view.id.as_str()))
                .map(QueueItem::label)
                .collect();
            let reason = mark_ran_out(mark, view.parked_reason.as_deref(), now);
            host.announce_park(
                conn,
                &host.view(conn, &cleared)?,
                &reason,
                park.reason.run_id(),
                None,
                &behind,
            );
        }
        Ok(())
    }

    /// Stop each item whose ticket run costs more than the cap of the watch mode in force (#3999),
    /// as [`crate::queue::watch::cost_cap`] says: pause its run, which finishes the step that runs,
    /// then park the item once the pause took effect. A pause of the cap that no cap asks for any
    /// more (the mode ended or changed) is taken back, and the runner resumes the run.
    ///
    /// A pause has taken effect only once no engine holds the run's tree (#4501): while one does,
    /// the pause the root shows is one the run has gone on from, as after a retry. And a pause in
    /// effect parks the item only when [`cost_cap::should_cap`] says the cap stops it: one at the
    /// cap the item was parked at already is the pause it was retried from, which isn't a second
    /// stop. A higher cap still stops it.
    fn enforce_cost_caps(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let mode = host
            .config
            .current_watch_mode(conn, now)
            .map_err(host_error)?;
        let snapshot = host.snapshot(conn)?;
        let mut caps: HashMap<String, Option<f64>> = HashMap::new();
        for (item, view) in snapshot.pairs() {
            let Some(root) = cost_cap::capped_run(view) else {
                continue;
            };
            let Some(run) = get_workflow_run(conn, root).map_err(host_error)? else {
                continue;
            };
            let mut pause = cost_cap::cap_pause(&run);
            if pause == CapPause::Other {
                continue;
            }
            if matches!(pause, CapPause::Paused { .. })
                && tree_is_held(conn, root, now).map_err(host_error)?
            {
                // The run goes on: the pause is one it was resumed from.
                pause = match &run.pause {
                    Some(request) if request.by == COST_CAP_BY => CapPause::Requested,
                    _ => CapPause::None,
                };
            }
            let cap = match caps.get(&view.repo_id) {
                Some(cap) => *cap,
                None => {
                    let cap = cost_cap::repo_cap(conn, &mode.limits, &view.repo_id)
                        .map_err(host_error)?;
                    caps.insert(view.repo_id.clone(), cap);
                    cap
                }
            };
            let cost = || {
                crate::queue::cost::item_cost(conn, view)
                    .map(Option::unwrap_or_default)
                    .map_err(host_error)
            };
            match (pause, cap) {
                (CapPause::Paused { step }, Some(cap)) => {
                    let cost = cost()?;
                    if !cost_cap::should_cap(cost, cap, item.payload.cost_capped_cents) {
                        // The pause the item was parked at and retried from: not a second stop.
                        clear_pause_of(conn, root, COST_CAP_BY).map_err(host_error)?;
                        continue;
                    }
                    let reason = cost_cap::park_reason(cost, cap, &mode.mode, &step);
                    tracing::info!("queue: parking {}: {reason}", view.label());
                    host.park_failed(&item.id, Some(root), &reason, |payload| {
                        payload.cost_capped_cents = Some(cost_cap::cents(cap));
                    })?;
                    // Parked: the run stays where it paused, for a person's retry to resume.
                    clear_pause_of(conn, root, COST_CAP_BY).map_err(host_error)?;
                }
                (CapPause::Paused { .. } | CapPause::Requested, None) => {
                    tracing::info!(
                        "queue: {}: no cost cap is in force any more; taking its pause back",
                        view.label()
                    );
                    clear_pause_of(conn, root, COST_CAP_BY).map_err(host_error)?;
                }
                (CapPause::None, Some(cap)) => {
                    let cost = cost()?;
                    if !cost_cap::should_cap(cost, cap, item.payload.cost_capped_cents) {
                        continue;
                    }
                    let reason = cost_cap::pause_reason(cost, cap, &mode.mode);
                    tracing::info!("queue: pausing the run of {}: {reason}", view.label());
                    if let Err(e) = pause_run_at(conn, root, COST_CAP_BY, Some(&reason), now) {
                        report.note(format!(
                            "pausing the run of {}, over its cost cap: {e}",
                            view.label()
                        ));
                    }
                }
                // Asked for, and the step still runs; or nothing to cap.
                _ => {}
            }
        }
        Ok(())
    }

    /// A held item isn't parked: it needs no person. Nor is a handed-off one (#4076), which never
    /// prepares or merges: one whose rule has a workflow waits in the `handoff` phase for it. A
    /// refusal of the rules parks the item as a failed merge. `queue hold` comes first, as its end
    /// may park the item.
    fn hold_merges(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        // An item seen approved again later reads its rules at once.
        let approved: HashSet<ItemId> = snapshot
            .pairs()
            .filter(|(_, view)| view.state == QueueState::Approved)
            .map(|(item, _)| item.id)
            .collect();
        self.merge_holds_read.retain(|id, _| approved.contains(id));
        for (item, view) in snapshot.pairs() {
            if view.state != QueueState::Approved
                || view.hold.is_some()
                || item.payload.handed_off.is_some()
            {
                continue;
            }
            // Always due the first time the item is seen approved, so a hold is decided before
            // its merge is granted.
            if !throttle_due_every(&mut self.merge_holds_read, item.id, now, READINESS_EVERY) {
                continue;
            }
            let held = match approved_ending(conn, &host.config, view) {
                Ok(ApprovedEnding::Merge) => Ok(()),
                Ok(ApprovedEnding::Hold(reason)) => {
                    tracing::info!(
                        "queue: {}: held for a person to merge ({reason})",
                        view.label()
                    );
                    host.edit(&item.id, |p| p.hold_merge = Some(reason.clone()))
                }
                Ok(ApprovedEnding::HandOff { reason, workflow }) => {
                    match &workflow {
                        Some(name) => tracing::info!(
                            "queue: {}: handed off after workflow {name} ({reason})",
                            view.label()
                        ),
                        None => tracing::info!("queue: {}: handed off ({reason})", view.label()),
                    }
                    host.update(&item.id, |item| {
                        // Changed meanwhile: the next poll looks again.
                        if !waits_after_approval(item) || item.payload.handed_off.is_some() {
                            return Ok(Vec::new());
                        }
                        add_handoff(item, reason.clone(), workflow.clone());
                        Ok(Vec::new())
                    })
                    .map(|_| ())
                }
                Ok(ApprovedEnding::Refuse(reason)) => {
                    host.park_failed(&item.id, view.merge_run_id.as_deref(), &reason, |_| {})
                }
                Err(e) => host.park_failed(
                    &item.id,
                    view.merge_run_id.as_deref(),
                    &unreadable_merge_holds(&e),
                    |_| {},
                ),
            };
            if let Err(e) = held {
                report.note(format!("holding the merge of {}: {e}", view.label()));
            }
        }
        Ok(())
    }

    /// `[queue.branch_suites]` (#4491): for each base branch on record, settle its run of the
    /// device suites, and start one once the queue's merges into it reach `merges_between_runs`.
    /// The setting is read from the repo's registered checkout at each poll, so a change applies
    /// without a restart. A base that becomes held is announced once. After the poll, so the
    /// merge that reaches the count starts its run in the same poll.
    fn run_branch_suites(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        use crate::queue::branch_suites;
        let host = self.host.clone();
        let states = branch_suites::all_states(conn).map_err(host_error)?;
        if states.is_empty() {
            return Ok(());
        }
        let paused = crate::queue::read_pause_at(conn, now)
            .map_err(host_error)?
            .is_some();
        for state in states {
            let base = state.base_branch.clone();
            let repo = match host.repo(conn, &state.repo_id) {
                Ok(repo) => repo,
                Err(e) => {
                    report.note(format!("the device suites of {base}: {e}"));
                    continue;
                }
            };
            let setting = match branch_suites::read_setting(&repo.local_path) {
                Ok(setting) => setting,
                Err(e) => {
                    report.note(format!(
                        "reading `[queue.branch_suites]` of {}: {e}",
                        repo.slug
                    ));
                    None
                }
            };
            let advanced = branch_suites::advance(
                conn,
                &host.config,
                host.launcher.as_ref(),
                &repo,
                &base,
                setting.as_ref(),
                paused,
                now,
            );
            match advanced {
                Ok(done) => {
                    if done.newly_held {
                        self.announce_branch_hold(conn, &repo, &base);
                    }
                }
                Err(e) => report.note(branch_suites_error(&repo.slug, &base, &e)),
            }
        }
        Ok(())
    }

    /// Fire `queue.branch_suites_failed` for `repo`'s held `base`, once per hold: deduped on the
    /// commit and the run that failed.
    fn announce_branch_hold(&self, conn: &Connection, repo: &crate::repo::Repo, base: &str) {
        use crate::queue::branch_suites;
        let state = match branch_suites::read_state(conn, &repo.id, base) {
            Ok(Some(state)) if state.is_held() => state,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("queue: announcing the hold of {base}: {e}");
                return;
            }
        };
        let merged: Vec<String> = branch_suites::merges_since_good(conn, &repo.id, base)
            .unwrap_or_default()
            .iter()
            .map(branch_suites::MergedPr::label)
            .collect();
        let sha = state.held_sha.clone().unwrap_or_default();
        let run_id = state.last_run_id.clone().unwrap_or_default();
        let event = crate::notify::queue::branch_suites_failed_event(
            &crate::notify::BranchSuitesFailedArgs {
                repo_slug: &repo.slug,
                base_branch: base,
                sha: &sha,
                failing_tests: &state.held_failures,
                merged_prs: &merged,
                run_id: &run_id,
            },
        );
        let key = format!("branch_suites:{}:{base}:{sha}:{run_id}", repo.id);
        self.host.announce_event(conn, &key, &event);
    }

    /// Read the head of `origin/<base>` for each repo and base that has `prepared` items, at most
    /// once every [`READINESS_EVERY`] and once per base, not per item (#4218). A head that moved
    /// since the last read queues the base checks a merge into it would: a direct push or a PR
    /// merged by hand. The first read of a base only records its head, and a base with no
    /// prepared item left is forgotten. A failed read is reported and changes nothing.
    fn watch_remote_bases(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        if self.last_remote_watch.is_some_and(|t| now - t < every) {
            return Ok(());
        }
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        // In queue order, so the lanes are read in the order their items merge.
        let mut lanes: Vec<(String, String, String)> = Vec::new();
        for view in snapshot
            .views
            .iter()
            .filter(|v| v.state == QueueState::Prepared)
        {
            let lane = lane_key(view);
            if !lanes.iter().any(|(l, _, _)| *l == lane) {
                lanes.push((lane, view.repo_id.clone(), view.base_branch.clone()));
            }
        }
        self.remote_bases
            .retain(|lane, _| lanes.iter().any(|(l, _, _)| l == lane));
        if lanes.is_empty() {
            return Ok(());
        }
        self.last_remote_watch = Some(now);
        for (lane, repo_id, base) in lanes {
            let head = host
                .repo(conn, &repo_id)
                .and_then(|repo| host.launcher.remote_head(&repo, &base));
            let head = match head {
                Ok(Some(head)) => head,
                Ok(None) => {
                    self.remote_bases.remove(&lane);
                    continue;
                }
                Err(e) => {
                    report.note(format!("reading the head of origin/{base}: {e}"));
                    continue;
                }
            };
            let Some(before) = self.remote_bases.insert(lane, head.clone()) else {
                continue;
            };
            if before != head {
                queue_checks_in_lane(
                    &mut self.follow_ups,
                    snapshot.views.clone(),
                    &repo_id,
                    &base,
                    None,
                    &format!("origin/{base} moved to {head} outside the queue"),
                );
            }
        }
        Ok(())
    }

    /// Keep a build of conductor of each base branch whose repo builds its own (#4752):
    /// [`BranchBuilds::watch`].
    fn watch_branch_builds(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        for note in self.branch_builds.watch(&host, conn, now)? {
            report.note(note);
        }
        Ok(())
    }

    /// Watch the releases that the items wait for or target (#3819), at most once every
    /// [`READINESS_EVERY`]; then find the branches whose pipeline base needs a newer conductor.
    /// What it finds goes to the host, whose start check holds the items by it, and to the notes
    /// for `queue status`. A release that can't be checked is reported and keeps its items
    /// waiting.
    ///
    /// The GitHub lookups run on a thread of their own, one batch at a time (#4478). A poll waits
    /// [`RELEASE_LOOKUP_GRACE`] for the batch it starts, and otherwise takes its result in a later
    /// poll, so the runner goes on polling, and heartbeating, however long GitHub takes.
    fn watch_releases(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let mut batches: Vec<Batch> = self
            .release_lookups
            .take(std::time::Duration::ZERO)
            .into_iter()
            .collect();
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        let due = !self.last_release_watch.is_some_and(|t| now - t < every);
        let starts = due && !self.release_lookups.is_running();
        if starts {
            self.last_release_watch = Some(now);
            self.read_queued_releases(conn, report);
            let host = self.host.clone();
            let snapshot = host.snapshot(conn)?;
            let watched = self.watched(&snapshot, now);
            // Those the last batch didn't reach go first.
            let mut order: Vec<(String, String)> = std::mem::take(&mut self.unchecked_releases)
                .into_iter()
                .filter(|key| watched.contains(key))
                .collect();
            for key in &watched {
                if !order.contains(key) {
                    order.push(key.clone());
                }
            }
            let mut releases = Vec::new();
            // Origin needn't be asked about a release the queue goes into (#4742).
            let mut queued = HashSet::new();
            for (repo_id, version) in order {
                if queue_goes_into(snapshot.pairs().map(|(_, view)| view), &repo_id, &version) {
                    queued.insert((repo_id.clone(), version.clone()));
                }
                match host.repo(conn, &repo_id) {
                    Ok(repo) => releases.push((repo, version)),
                    Err(e) => report.note(format!("watching release {version}: {e}")),
                }
            }
            if !releases.is_empty() {
                match self.release_lookups.start(
                    host.launcher.clone(),
                    releases,
                    queued,
                    RELEASE_LOOKUP_BUDGET,
                ) {
                    Ok(()) => batches.extend(self.release_lookups.take(RELEASE_LOOKUP_GRACE)),
                    Err(e) => report.note(format!("starting the release watch: {e}")),
                }
            }
            self.publish_releases(&watched);
        }
        for batch in batches {
            self.apply_batch(conn, now, batch, report)?;
        }
        if starts {
            let snapshot = self.host.snapshot(conn)?;
            self.watch_min_conductor(conn, &snapshot);
        }
        Ok(())
    }

    /// When this runner started; `fallback` before the first poll set it.
    fn started(&self, fallback: DateTime<Utc>) -> DateTime<Utc> {
        self.started_at.unwrap_or(fallback)
    }

    /// The releases to watch at `now` ([`watched_releases`]).
    fn watched(&self, snapshot: &Snapshot, now: DateTime<Utc>) -> Vec<(String, String)> {
        let mut watched = watched_releases(
            snapshot,
            self.started(now),
            now,
            &self.shipped_releases,
            &self.settled_releases,
        );
        // A queued release is watched until it is done (#4454).
        for key in &self.queued_releases {
            if !watched.contains(key) {
                watched.push(key.clone());
            }
        }
        watched
    }

    /// The install pause's pass (#4454): end it once this runner is the version it waits for, or
    /// its release failed; pause for a newly approved release of conductor.
    fn watch_install_pause(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        crate::queue::install_pause::watch_install_pause(
            conn,
            &host.config,
            &self.build,
            now,
            &mut self.install_skip,
        )
        .map_err(host_error)?;
        Ok(())
    }

    /// Keep what was found of the `watched` releases only, and hand it to the host and the notes.
    fn publish_releases(&mut self, watched: &[(String, String)]) {
        self.release_found.retain(|key, _| watched.contains(key));
        self.releases = watched
            .iter()
            .filter_map(|key| self.release_found.get(key).map(|(found, _)| found.clone()))
            .collect();
        self.ready_keys = watched
            .iter()
            .filter_map(|key| {
                let (found, ready) = self.release_found.get(key)?;
                Some(ReadyKey {
                    repo_id: key.0.clone(),
                    repo: found.repo.clone(),
                    version: key.1.clone(),
                    key: ready.clone()?,
                })
            })
            .collect();
        self.host.state().release_states = watched
            .iter()
            .filter_map(|key| {
                self.release_found
                    .get(key)
                    .map(|(found, _)| (key.clone(), found.state.clone()))
            })
            .collect();
    }

    /// Apply what a batch of lookups found, against the queue as it is now: a release that is no
    /// longer watched is left out.
    fn apply_batch(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        batch: Batch,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        tracing::info!(
            "queue: release watch checked {} of {} releases in {:.1} s",
            batch.looked_up.len(),
            batch.looked_up.len() + batch.unchecked.len(),
            batch.took.as_secs_f64()
        );
        for lookup in batch.looked_up {
            // The queue may have changed while the lookups ran.
            let snapshot = host.snapshot(conn)?;
            let key = (lookup.repo.id.clone(), lookup.version.clone());
            if !self.watched(&snapshot, now).contains(&key) {
                continue;
            }
            let (repo, version) = (&lookup.repo, lookup.version.as_str());
            let applied = match lookup.found {
                Ok(found) => self
                    .apply_release(conn, &snapshot, repo, version, found, report)
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            let watch = applied.unwrap_or_else(|e| {
                report.note(format!("watching release {version} of {}: {e}", repo.slug));
                let watch = QueueRelease {
                    repo: repo.slug.clone(),
                    version: version.to_string(),
                    state: format!("couldn't check it: {e}"),
                    ..QueueRelease::default()
                };
                (watch, None)
            });
            self.release_found.insert(key, watch);
        }
        self.unchecked_releases = batch.unchecked;
        let snapshot = host.snapshot(conn)?;
        let watched = self.watched(&snapshot, now);
        self.publish_releases(&watched);
        Ok(())
    }

    /// Store the shipped releases, those that some item still names only.
    fn store_shipped(&mut self, conn: &Connection, snapshot: &Snapshot, report: &mut DriverReport) {
        let named: HashSet<(String, String)> = named_releases(snapshot).collect();
        self.shipped_releases.retain(|key| named.contains(key));
        if let Err(e) = write_shipped_releases(conn, &self.shipped_releases) {
            report.note(format!("storing the shipped releases: {e}"));
        }
    }

    /// Apply what was `found` of release `version` of `repo`. Shipped: the items waiting for it
    /// get their branch, or park when it lacks the release, and a release that shipped with open
    /// issues warns. Not shipped: announce it once it is ready, unless it is in the past, and flag
    /// the items whose ticket left its milestone. Beside the release it gives the key
    /// `queue.release_ready` is deduped on when the release is ready, announced or not (#4748).
    fn apply_release(
        &mut self,
        conn: &Connection,
        snapshot: &Snapshot,
        repo: &Repo,
        version: &str,
        found: Found,
        report: &mut DriverReport,
    ) -> HostResult<(QueueRelease, Option<String>)> {
        let host = self.host.clone();
        let key = (repo.id.clone(), version.to_string());
        let state = found.state;
        let issues: std::result::Result<Option<Vec<MilestoneIssue>>, ()> = match found.milestone {
            Ok(milestone) => {
                if milestone.as_ref().is_some_and(|m| m.closed) {
                    self.settled_releases.insert(key.clone());
                }
                Ok(milestone.map(|m| m.issues))
            }
            Err(e) => {
                report.note(format!("reading milestone {version} of {}: {e}", repo.slug));
                Err(())
            }
        };
        let open: Vec<&MilestoneIssue> = match &issues {
            Ok(Some(issues)) => issues.iter().filter(|i| i.open).collect(),
            _ => Vec::new(),
        };
        let open_issues: Vec<String> = open.iter().map(|i| i.label()).collect();
        let queued: HashSet<&str> = snapshot
            .views
            .iter()
            .filter(|v| v.repo_id == repo.id)
            .map(|v| v.ticket_source_id.as_str())
            .collect();
        let not_queued = open
            .iter()
            .filter(|i| !queued.contains(i.number.as_str()))
            .map(|i| i.label())
            .collect();
        let waiting: Vec<(&RunkonItem, &QueueItem)> = snapshot
            .pairs()
            .filter(|(item, view)| {
                view.repo_id == repo.id
                    && item
                        .payload
                        .after_release
                        .as_ref()
                        .is_some_and(|w| w.version == version && w.waiting(item.is_done()))
            })
            .collect();
        let mut watch = QueueRelease {
            repo: repo.slug.clone(),
            version: version.to_string(),
            state: state.describe(version, &repo.default_branch),
            shipped: state.shipped(),
            ready: false,
            open_issues: open_issues.clone(),
            not_queued,
            waiting: waiting.iter().map(|(_, view)| view.label()).collect(),
            queued: None,
        };
        let base = format!("{RELEASE_PREFIX}{version}");
        // Nothing unfinished goes into a release that origin doesn't know either: its items were
        // removed or cancelled before its branch was cut, and those that wait for it stay
        // `pending` (#4742).
        let goes_into = queue_goes_into(snapshot.pairs().map(|(_, view)| view), &repo.id, version);
        if found.on_origin == Some(false) && !state.shipped() && !goes_into {
            watch.state = orphaned_text(version, &state.tag);
        }
        if state.shipped() && state.tag_sha.is_some() {
            self.shipped_releases.insert(key);
            self.store_shipped(conn, snapshot, report);
            self.start_after_release(conn, repo, version, &state, &waiting, &open_issues, report);
            return Ok((watch, None));
        }
        let for_base: Vec<(&RunkonItem, &QueueItem)> = snapshot
            .pairs()
            .filter(|(_, view)| view.repo_id == repo.id && view.base_branch == base)
            .collect();
        let Ok(issues) = issues else {
            return Ok((watch, None));
        };
        let states: Vec<QueueState> = for_base.iter().map(|(_, view)| view.state).collect();
        watch.ready = is_ready(issues.as_deref(), &states);
        // A release whose items all finished before the runner started is in the past: nothing is
        // announced for it (#4478).
        let fresh = Targeted::by_release(snapshot)
            .get(&key)
            .is_some_and(|t| t.fresh(self.started(host.now())));
        let ready = watch.ready.then(|| {
            let members: Vec<String> = match &issues {
                Some(issues) => issues.iter().map(|i| i.number.clone()).collect(),
                None => for_base.iter().map(|(_, view)| view.id.clone()).collect(),
            };
            ready_key(&repo.id, version, &members)
        });
        if let Some(ready) = ready.as_deref().filter(|_| fresh) {
            self.settled_releases.insert(key.clone());
            let milestone_url = match (
                &issues,
                crate::github::parse_github_remote(&repo.remote_url),
            ) {
                (Some(_), Some((owner, name))) => {
                    format!("https://github.com/{owner}/{name}/issues?q=milestone%3A{version}")
                }
                _ => String::new(),
            };
            let merged = states.iter().filter(|s| **s == QueueState::Merged).count();
            host.announce_event(
                conn,
                ready,
                &release_ready_event(&ReleaseReadyArgs {
                    repo_slug: &repo.slug,
                    version,
                    milestone_url: &milestone_url,
                    merged,
                }),
            );
        }
        // A ticket moved to another milestone while queued is flagged, never moved.
        if let Some(issues) = &issues {
            let members: HashSet<&str> = issues.iter().map(|i| i.number.as_str()).collect();
            for (item, view) in for_base.iter().filter(|(item, _)| !item.is_done()) {
                let mismatch = (!members.contains(view.ticket_source_id.as_str())).then(|| {
                    match ticket_milestone(conn, &view.ticket_id) {
                        Some(now_in) if now_in != version => now_in,
                        _ => "another milestone".to_string(),
                    }
                });
                if item.payload.milestone_mismatch != mismatch {
                    host.edit(&item.id, |p| p.milestone_mismatch = mismatch.clone())?;
                }
            }
        }
        Ok((watch, ready))
    }

    /// Release `version` of `repo` shipped, with its tag at `state.tag_sha`: give the `waiting` items
    /// their branch, and warn when it shipped with `open_issues`. The branch is created once per
    /// base, or taken as it is when it contains the release; one that lacks it parks its items.
    #[allow(clippy::too_many_arguments)]
    fn start_after_release(
        &self,
        conn: &Connection,
        repo: &Repo,
        version: &str,
        state: &ReleaseState,
        waiting: &[(&RunkonItem, &QueueItem)],
        open_issues: &[String],
        report: &mut DriverReport,
    ) {
        let (tag, Some(sha)) = (state.tag.as_str(), state.tag_sha.as_deref()) else {
            return;
        };
        let host = self.host.clone();
        let now = host.now();
        let mut branches: Vec<&str> = Vec::new();
        for (_, view) in waiting {
            if !branches.contains(&view.base_branch.as_str()) {
                branches.push(&view.base_branch);
            }
        }
        for branch in branches {
            let items: Vec<&RunkonItem> = waiting
                .iter()
                .filter(|(_, view)| view.base_branch == branch)
                .map(|(item, _)| *item)
                .collect();
            match host.launcher.ensure_branch(repo, branch, sha) {
                Ok(BranchOutcome::Created | BranchOutcome::Accepted) => {
                    tracing::info!(
                        "queue: {} {version} shipped; its next items start on {branch}",
                        repo.slug
                    );
                    for item in &items {
                        let marked = host.edit(&item.id, |p| {
                            if let Some(wait) = p.after_release.as_mut() {
                                wait.shipped = true;
                                wait.shipped_at = Some(now);
                                wait.open_at_ship = open_issues.to_vec();
                            }
                        });
                        if let Err(e) = marked {
                            report.note(format!("starting {} on {branch}: {e}", item.id));
                        }
                    }
                    if !open_issues.is_empty() {
                        tracing::warn!(
                            "queue: {} {version} shipped with open issues: {}",
                            repo.slug,
                            open_issues.join("; ")
                        );
                        host.announce_event(
                            conn,
                            &format!("release-started:{}:{version}:{branch}", repo.id),
                            &release_started_event(&ReleaseStartedArgs {
                                repo_slug: &repo.slug,
                                version,
                                branch,
                                open_issues,
                            }),
                        );
                    }
                }
                Ok(BranchOutcome::Lacks { head }) => {
                    let reason = lacks_reason(branch, tag, &head, &repo.default_branch);
                    for item in &items {
                        if let Err(e) = host.park_failed(&item.id, None, &reason, |_| {}) {
                            report.note(format!("parking {}: {e}", item.id));
                        }
                    }
                }
                Err(e) => report.note(format!("creating {branch} of {}: {e}", repo.slug)),
            }
        }
    }

    /// Find the branches whose pipeline base needs a newer conductor than this runner, among
    /// those of the items that haven't started (#3819). Their items wait, and a notice says which
    /// conductor to install. A failed lookup holds nothing: a run's start still refuses such a
    /// base.
    fn watch_min_conductor(&mut self, conn: &Connection, snapshot: &Snapshot) {
        let host = self.host.clone();
        let mut bases: Vec<(String, String, Vec<String>)> = Vec::new();
        for (item, view) in snapshot.pairs() {
            let unstarted = matches!(view.state, QueueState::Pending | QueueState::Ready)
                && item.payload.runs.run.is_none();
            let branch_missing = item
                .payload
                .after_release
                .as_ref()
                .is_some_and(|w| w.waiting(item.is_done()));
            if !unstarted || branch_missing {
                continue;
            }
            match bases
                .iter_mut()
                .find(|(r, b, _)| *r == view.repo_id && *b == view.base_branch)
            {
                Some((_, _, labels)) => labels.push(view.label()),
                None => bases.push((
                    view.repo_id.clone(),
                    view.base_branch.clone(),
                    vec![view.label()],
                )),
            }
        }
        let build = crate::build_info::VERSION;
        let mut held = HashMap::new();
        let mut needs = Vec::new();
        for (repo_id, base, labels) in bases {
            let repo = match host.repo(conn, &repo_id) {
                Ok(repo) => repo,
                Err(e) => {
                    tracing::warn!("queue: reading the pipeline base of {base}: {e}");
                    continue;
                }
            };
            let key = (repo_id.clone(), base.clone());
            let now = host.now();
            let reread = chrono::Duration::from_std(MIN_CONDUCTOR_REREAD).unwrap_or_default();
            let found = match self.min_conductor_read.get(&key) {
                Some((at, found)) if now - *at < reread => found.clone(),
                _ => {
                    // A failure is kept as "needs nothing" for the same time, so an unreachable
                    // base isn't fetched again every poll.
                    let found = host
                        .launcher
                        .pipeline_min_conductor(&repo, &base)
                        .unwrap_or_else(|e| {
                            tracing::warn!("queue: reading the pipeline base of {base}: {e}");
                            None
                        });
                    self.min_conductor_read.insert(key, (now, found.clone()));
                    found
                }
            };
            let base_needs = match found {
                Some(base_needs) if needs_newer(&base_needs, build) => base_needs,
                _ => continue,
            };
            let need = NeedsConductor {
                repo_id: repo_id.clone(),
                base_branch: base.clone(),
                base_version: base_needs.base_version.clone(),
                min_conductor: base_needs.min_conductor.clone(),
                build: build.to_string(),
            };
            host.announce_event(
                conn,
                &format!("needs-conductor:{}:{build}", base_needs.min_conductor),
                &needs_conductor_event(&NeedsConductorArgs {
                    repo_slug: &repo.slug,
                    base_branch: &base,
                    base_version: &base_needs.base_version,
                    min_conductor: &base_needs.min_conductor,
                    build,
                    items: &labels,
                }),
            );
            held.insert((repo_id, base), need.text());
            needs.push(need);
        }
        host.state().needs_conductor = held;
        self.needs_conductor = needs;
    }

    /// Act on the check in flight and start the next. Then tell the host which merges wait.
    fn run_base_checks(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        // Those a failed pass left behind: their checks come before the next merge.
        self.queue_merged(conn)?;
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        let label = |id: &str| {
            snapshot
                .views
                .iter()
                .find(|v| v.id == id)
                .map_or_else(|| id.to_string(), QueueItem::label)
        };
        let mut store = StoreHost {
            host: &host,
            conn,
            errors: Vec::new(),
            sent_back: Vec::new(),
        };
        let events = self.follow_ups.step(&mut store);
        for e in store.errors {
            report.note(e);
        }
        report.sent_back.extend(store.sent_back);
        for event in events {
            match event {
                FollowUpEvent::Started { item } => {
                    tracing::info!("queue: {}: base check started", label(&item));
                    report.base_checks.push(item);
                }
                FollowUpEvent::Errored { item, reason } => {
                    report.note(format!("the base check of {}: {reason}", label(&item)));
                }
                FollowUpEvent::Failed {
                    item,
                    reason,
                    park_error: Some(e),
                } => report.note(format!(
                    "parking {} after its base check failed ({reason}): {e}",
                    label(&item)
                )),
                FollowUpEvent::Conflicted {
                    item,
                    reason,
                    error: Some(e),
                    ..
                } => report.note(format!(
                    "marking {}'s base conflict ({reason}): {e}",
                    label(&item)
                )),
                // The base now merges cleanly: a conflict found before is gone (#4143).
                FollowUpEvent::Passed { item, note } => {
                    tracing::info!("queue: {}: base check passed: {note:?}", label(&item));
                    let cleared = item
                        .parse::<ItemId>()
                        .map_err(|e| e.to_string())
                        .and_then(|id| host.clear_base_conflict(&id).map_err(|e| e.to_string()));
                    if let Err(e) = cleared {
                        report.note(format!(
                            "clearing {}'s base conflict after its check passed: {e}",
                            label(&item)
                        ));
                    }
                }
                other => tracing::info!("queue: base check: {other:?}"),
            }
        }
        let lanes: HashSet<String> = snapshot
            .views
            .iter()
            .map(lane_key)
            .filter(|lane| self.follow_ups.blocks(lane))
            .collect();
        let mut state = host.state();
        state.base_check_busy = self.follow_ups.busy();
        state.base_check_lanes = lanes;
        Ok(())
    }

    /// Put each approved item in the phase its repo merges with (#4217). The host holds an item in
    /// the wrong one ([`ConductorQueueHost::may_start`]) until this moves it:
    ///
    /// - one waiting to prepare in a repo without `merge-prepared` waits to merge instead, with
    ///   `verify-and-merge`, as before the split;
    /// - one waiting to merge with no `prepare` phase in its plan (stored before it) in a repo
    ///   with `merge-prepared` waits to prepare;
    /// - one with the park that sent a PR back to prepare before 0.45.0 waits to prepare again. No
    ///   item is stored so since (#4351): a runner that stopped at that moment left it.
    fn align_plans(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let host = self.host.clone();
        let snapshot = host.snapshot(conn)?;
        for (item, view) in snapshot.pairs() {
            // A handed-off item never prepares or merges (#4076).
            if item.payload.handed_off.is_some() {
                continue;
            }
            let change: fn(&mut RunkonItem) -> bool = if has_sent_back_park(item) {
                upgrade_sent_back_park
            } else if waits_in(item, PREPARE_PHASE) {
                match host.has_split(conn, item) {
                    Ok(false) => |item| {
                        let ok = waits_in(item, PREPARE_PHASE);
                        if ok {
                            drop_prepare(item);
                        }
                        ok
                    },
                    Ok(true) => continue,
                    Err(e) => {
                        report.note(format!("reading {}'s merge workflows: {e}", view.label()));
                        continue;
                    }
                }
            } else if waits_in(item, MERGE_PHASE) && !has_prepare(item) {
                match host.has_split(conn, item) {
                    Ok(true) => |item| {
                        let ok = waits_in(item, MERGE_PHASE) && !has_prepare(item);
                        if ok {
                            add_prepare(item);
                            item.phase = PhaseState::in_phase(PREPARE_PHASE, PhaseStep::Waiting);
                        }
                        ok
                    },
                    Ok(false) => continue,
                    Err(e) => {
                        report.note(format!("reading {}'s merge workflows: {e}", view.label()));
                        continue;
                    }
                }
            } else {
                continue;
            };
            let moved = host.update(&item.id, |item| {
                change(item);
                Ok(Vec::new())
            });
            if let Err(e) = moved {
                report.note(format!("moving {} to its merge phase: {e}", view.label()));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------
    // After the poll
    // -----------------------------------------------------------------------------------

    fn queue_base_checks(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        self.queue_merged(conn)
    }

    /// Queue a base check for each approved item on the base of every merge seen since the last
    /// call, the cleanup of each merged item's worktree, and ask the API server to sync the
    /// milestones of its repo (#4323). They are kept for the next one when the queue can't be read.
    pub(super) fn queue_merged(&mut self, conn: &Connection) -> HostResult<()> {
        if self.host.state().merged.is_empty() {
            return Ok(());
        }
        let snapshot = self.host.snapshot(conn)?;
        let merged = std::mem::take(&mut self.host.state().merged);
        let clean_up = self.host.config.general.auto_cleanup_merged_branches;
        for item in &merged {
            if clean_up {
                self.merged_cleanups.add(item);
            }
            queue_checks_of(&mut self.follow_ups, snapshot.views.clone(), item);
            // Its checks fetch the new base: the next read of the head only records it, and
            // queues no second round (#4218).
            self.remote_bases.remove(&lane_key(item));
            // The branch may need a new build of conductor before its next item starts (#4752).
            self.branch_builds
                .merged_into(&item.repo_id, &item.base_branch);
            if let Err(e) = crate::milestones::request_sync(conn, &item.repo_id) {
                tracing::warn!(
                    "queue: asking for a milestone sync after {} merged: {e}",
                    item.label()
                );
            }
        }
        Ok(())
    }

    /// Take the result of the cleanup in flight and start the next, without waiting for either.
    fn clean_merged(
        &mut self,
        _conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        self.merged_cleanups.step(&self.host, now);
        Ok(())
    }

    fn store_unblocked(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let found = self.host.take_unblocked();
        let snapshot = self.host.snapshot(conn)?;
        for item in &snapshot.items {
            match found.get(&item.id) {
                Some(unblocked) if *unblocked != item.payload.unblocked => {
                    self.host.edit(&item.id, |p| p.unblocked = *unblocked)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Store which blockers of each item that waits to start GitHub says are done (#4399), for the
    /// readers that don't ask it: the API, the app and the live events. An item whose run is next
    /// was asked about in [`QueueHost::blocker`]; any other, such as one whose ready check is due
    /// or running or that the check held, is asked here. That is so while the queue is paused too:
    /// this starts nothing, and only the answers are written, when they changed. GitHub is asked
    /// at most once per [`READINESS_EVERY`]: the lookup remembers its answers until
    /// [`ConductorQueueHost::begin_poll`] forgets them. An item whose lookup fails keeps what was
    /// stored, and is noted in the report.
    fn store_done_blockers(
        &mut self,
        conn: &Connection,
        _now: DateTime<Utc>,
        report: &mut DriverReport,
    ) -> HostResult<()> {
        let mut found = self.host.take_answers();
        let snapshot = self.host.snapshot(conn)?;
        let waiting: Vec<(&RunkonItem, &QueueItem)> = snapshot
            .pairs()
            .filter(|(_, view)| waits_to_start(view))
            .collect();
        let unasked = waiting
            .iter()
            .filter(|(item, _)| !found.contains_key(&item.id))
            .map(|(_, view)| *view);
        let config = &self.host.config;
        self.host
            .with_lookup(|lookup| prefetch_states_of(conn, unasked, lookup))
            .map_err(host_error)?;
        let live = snapshot.live_items();
        for (item, view) in &waiting {
            let answers = match found.remove(&item.id) {
                Some(answers) => answers,
                None => {
                    let read = self.host.with_lookup(|lookup| {
                        evaluate_with(conn, config, view, lookup, &|ticket| {
                            Ok(live.get(ticket).cloned())
                        })
                    });
                    match read {
                        Ok(readiness) => readiness.answers,
                        Err(e) => {
                            report.note(format!(
                                "asking whether the blockers of {} are done: {e}",
                                view.label()
                            ));
                            continue;
                        }
                    }
                }
            };
            if let Some(done) = stored_done_after(&item.payload.done_blockers, &answers) {
                self.host
                    .edit(&item.id, |p| p.done_blockers = done.clone())?;
            }
        }
        Ok(())
    }

    /// One notice for all held tickets, once no check is left to do.
    fn notify_held(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let snapshot = self.host.snapshot(conn)?;
        if checks_pending(&snapshot.views) {
            return Ok(());
        }
        // One found ready and held only for a re-check after an edit has no questions (#4005).
        let held: Vec<QueueItem> = snapshot
            .pairs()
            .filter(|(item, _)| {
                !item
                    .payload
                    .check
                    .as_ref()
                    .is_some_and(|c| c.edited_during_check)
            })
            .map(|(_, v)| v)
            // A ticket held before it starts (#4600) is shown as not ready too.
            .filter(|v| {
                matches!(
                    park_kind_at(v, now),
                    Some(ParkKind::NotReady | ParkKind::StartHeld)
                )
            })
            .cloned()
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        let key = held_key(&held);
        if self.not_ready_announced.as_ref() != Some(&key) {
            self.host.announce_not_ready(conn, &held, &key);
            self.not_ready_announced = Some(key);
        }
        Ok(())
    }

    fn notify_empty(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        _report: &mut DriverReport,
    ) -> HostResult<()> {
        let snapshot = self.host.snapshot(conn)?;
        let busy = snapshot.views.iter().any(|v| item_left_to_run(v, now));
        if self.was_busy.replace(busy) != Some(true) || busy {
            return Ok(());
        }
        if let Some(summary) = empty_summary(&snapshot.views, now) {
            self.host.announce_empty(conn, &summary);
        }
        Ok(())
    }
}

/// The release (repo id, version) whose `release/<version>` branch an item targets.
/// A failed step of the device suites of `slug`'s `base`, as the runner's note says it. A base
/// whose pipeline base has no `branch-suites` workflow is told how to get it.
fn branch_suites_error(slug: &str, base: &str, e: &crate::error::ConductorError) -> String {
    let text = e.to_string();
    if text.contains(crate::queue::branch_suites::WORKFLOW) && text.contains("not found") {
        return format!(
            "the device suites of {slug} {base}: the pipeline base has no branch-suites \
             workflow; upgrade the base to use [queue.branch_suites]"
        );
    }
    format!("the device suites of {slug} {base}: {text}")
}

fn target_release(view: &QueueItem) -> Option<(String, String)> {
    release_version(&view.base_branch).map(|v| (view.repo_id.clone(), v.to_string()))
}

/// The release (repo id, version) an item was told to wait for with `--after-release`.
fn waits_release(item: &RunkonItem, view: &QueueItem) -> Option<(String, String)> {
    let wait = item.payload.after_release.as_ref()?;
    Some((view.repo_id.clone(), wait.version.clone()))
}

/// Every release an item names: the one it targets and the one it waits for.
fn named_releases(snapshot: &Snapshot) -> impl Iterator<Item = (String, String)> + '_ {
    snapshot
        .pairs()
        .flat_map(|(item, view)| [target_release(view), waits_release(item, view)])
        .flatten()
}

/// What the queue holds of a release's branch: whether an item for it is unfinished, and when
/// the last finished one finished (#4478).
#[derive(Debug, Default, Clone, Copy)]
struct Targeted {
    unfinished: bool,
    last_done: Option<DateTime<Utc>>,
}

impl Targeted {
    /// What the queue holds of each release its items target, by repo id and version.
    fn by_release(snapshot: &Snapshot) -> HashMap<(String, String), Self> {
        let mut targets: HashMap<(String, String), Self> = HashMap::new();
        for (item, view) in snapshot.pairs() {
            if let Some(key) = target_release(view) {
                targets.entry(key).or_default().add(item);
            }
        }
        targets
    }

    fn add(&mut self, item: &RunkonItem) {
        match item.phase {
            PhaseState::Done { at, .. } => {
                self.last_done = Some(self.last_done.map_or(at, |last| last.max(at)));
            }
            _ => self.unfinished = true,
        }
    }

    /// Not in the past: an item is unfinished, or the last finished while this runner, started at
    /// `started_at`, was up.
    fn fresh(&self, started_at: DateTime<Utc>) -> bool {
        self.unfinished || self.last_done.is_some_and(|at| at >= started_at)
    }
}

/// The releases to watch (#3819, #4478), by repo id and version, in queue order:
///
/// - those that unfinished items added `--after-release` wait for;
/// - those whose `release/<version>` branch an unfinished item targets, unless found shipped;
/// - those whose items all finished, unless shipped or `settled` (announced as ready, or its
///   milestone closed), while the last one finished at or after `started_at` and less than
///   [`RELEASE_WATCH_AFTER_DONE_SECS`] before `now`.
///
/// So a release whose items all finished before the runner started is never watched for itself.
fn watched_releases(
    snapshot: &Snapshot,
    started_at: DateTime<Utc>,
    now: DateTime<Utc>,
    shipped: &HashSet<(String, String)>,
    settled: &HashSet<(String, String)>,
) -> Vec<(String, String)> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut waited: HashSet<(String, String)> = HashSet::new();
    let targets = Targeted::by_release(snapshot);
    for (item, view) in snapshot.pairs() {
        if let Some(key) = waits_release(item, view).filter(|_| {
            item.payload
                .after_release
                .as_ref()
                .is_some_and(|w| w.waiting(item.is_done()))
        }) {
            if !order.contains(&key) {
                order.push(key.clone());
            }
            waited.insert(key);
        }
        if let Some(key) = target_release(view).filter(|key| !shipped.contains(key)) {
            if !order.contains(&key) {
                order.push(key);
            }
        }
    }
    let window = chrono::Duration::seconds(RELEASE_WATCH_AFTER_DONE_SECS);
    order
        .into_iter()
        .filter(|key| {
            waited.contains(key)
                || targets.get(key).is_some_and(|t| {
                    t.unfinished
                        || (!settled.contains(key)
                            && t.last_done
                                .is_some_and(|at| at >= started_at && now - at < window))
                })
        })
        .collect()
}

fn other_label(snapshot: &Snapshot, id: &ItemId) -> String {
    snapshot
        .pairs()
        .find(|(item, _)| item.id == *id)
        .map_or_else(|| id.to_string(), |(_, view)| view.label())
}

/// The follow-up host over runkon's items.
struct StoreHost<'a> {
    host: &'a ConductorQueueHost,
    conn: &'a Connection,
    errors: Vec<String>,
    /// The labels of the `prepared` items a failed check sent back to prepare.
    sent_back: Vec<String>,
}

/// Approved, or prepared off the merge lane (#4217): it merges at its turn, so a merge into its
/// base is brought into it first.
fn waits_for_merge(view: &QueueItem) -> bool {
    view.state.awaits_merge()
}

impl StoreHost<'_> {
    fn item(&self, id: &str) -> HostResult<Option<(RunkonItem, QueueItem)>> {
        let Some(item) = self.host.get(&id.parse()?)? else {
            return Ok(None);
        };
        let view = self.host.view(self.conn, &item)?;
        Ok(Some((item, view)))
    }

    /// Still approved or prepared, with a worktree, no live merge run and no rule that holds it
    /// for a person to merge. Not one whose base its own `prepare-merge` run brings in (#4218).
    fn needs_check(&self, id: &str) -> HostResult<bool> {
        let Some((item, view)) = self.item(id)? else {
            return Ok(false);
        };
        if !waits_for_merge(&view) || view.worktree_id.is_none() || item.payload.base_to_prepare {
            return Ok(false);
        }
        if let Some(run_id) = view.merge_run_id.as_deref() {
            let class = classify_run(self.conn, run_id).map_err(host_error)?;
            if matches!(class, RunClass::Live { .. }) {
                return Ok(false);
            }
        }
        Ok(matches!(
            approved_ending(self.conn, &self.host.config, &view),
            Ok(ApprovedEnding::Merge)
        ))
    }

    /// The check of `id` found a conflict in `files` (#4143). A `prepared` item takes
    /// [`Self::check_failed`]'s path back to prepare. Any other approved item keeps its place and
    /// turn with runkon's base-conflict mark and the files, for its own merge run
    /// (`verify-and-merge`, or `prepare-merge`) to resolve at its turn, with no person and no
    /// notice. A mark already there keeps the time it was first found. Read afresh, as
    /// [`Self::check_failed`] does.
    fn mark_conflict(&mut self, id: &str, files: &[String], reason: &str) -> HostResult<()> {
        let Some((item, view)) = self.item(id)? else {
            return Ok(());
        };
        if !waits_for_merge(&view) || item.payload.base_to_prepare {
            return Ok(());
        }
        if is_prepared(&item) {
            return self.check_failed(id, SendBackKind::Conflict, files, reason);
        }
        let now = self.host.now();
        let marked = std::cell::Cell::new(false);
        self.host.update(&item.id, |item| {
            marked.set(false);
            if item.payload.base_to_prepare || is_prepared(item) {
                return Ok(Vec::new());
            }
            let since = item.base_conflict.as_ref().map_or(now, |mark| mark.since);
            // Refused on a parked or done item, which no longer waits for its turn.
            if item.set_base_conflict(files.to_vec(), since).is_ok() {
                marked.set(true);
            }
            Ok(Vec::new())
        })?;
        if marked.get() {
            tracing::info!(
                "queue: {}: {}; its merge run resolves it at its turn",
                view.label(),
                park_reason(&view.base_branch, reason)
            );
        }
        Ok(())
    }

    /// The check of `id` failed with `reason`, as `kind`, in `files` when it is a conflict. A
    /// `prepared` item goes back to prepare, where a new `prepare-merge` run resolves the conflict
    /// or fixes the build (#4218), unless runkon parks it because it was sent back
    /// [`MAX_SEND_BACKS_TO_PREPARE`](super::item::MAX_SEND_BACKS_TO_PREPARE) times in a row. Any
    /// other approved item parks from the merge lane. Read afresh: an item that moved while the
    /// check ran, or whose base its own `prepare-merge` run now brings in, is left alone.
    fn check_failed(
        &mut self,
        id: &str,
        kind: SendBackKind,
        files: &[String],
        reason: &str,
    ) -> HostResult<()> {
        let Some((item, view)) = self.item(id)? else {
            return Ok(());
        };
        if !waits_for_merge(&view) || item.payload.base_to_prepare {
            return Ok(());
        }
        let reason = park_reason(&view.base_branch, reason);
        if !is_prepared(&item) {
            // After an approval the item still names the refused run; this park has none.
            return self
                .host
                .park_failed(&item.id, None, &reason, |p| p.runs.merge = None);
        }
        let again = PrepareAgain {
            kind,
            text: reason,
            files: files.to_vec(),
            checks: Vec::new(),
        };
        let now = self.host.now();
        let prepare = PREPARE_PHASE.into();
        let sent = std::cell::Cell::new(false);
        self.host.update(&item.id, |item| {
            sent.set(false);
            if item.payload.base_to_prepare || !is_prepared(item) {
                return Ok(Vec::new());
            }
            let why = send_back_reason(item, &again);
            let events = match item.send_back(self.host.phases(), &prepare, why, now) {
                Ok(events) => events,
                // Claimed: its merge may be starting, and finds the moved base itself.
                Err(QueueError::InvalidSendBack { reason, .. }) => {
                    tracing::info!("queue: {} isn't sent back: {reason}", view.label());
                    return Ok(Vec::new());
                }
                Err(e) => return Err(e),
            };
            if item.is_parked() {
                // As above: this park has no run.
                item.payload.runs.merge = None;
            } else {
                forget_preparation(&mut item.payload);
                sent.set(true);
            }
            Ok(events)
        })?;
        if sent.get() {
            self.sent_back.push(view.label());
        }
        Ok(())
    }
}

impl FollowUpHost for StoreHost<'_> {
    fn eligible(&mut self, _lane: &str, item: &str) -> bool {
        self.needs_check(item).unwrap_or_else(|e| {
            self.errors
                .push(format!("deciding whether {item} needs a base check: {e}"));
            false
        })
    }

    /// Free while no merge runs into the lane's repo and base. One that waits at a gate leaves
    /// it free.
    fn lane_free(&mut self, lane: &str) -> bool {
        match self.host.snapshot(self.conn) {
            Ok(snapshot) => !snapshot.views.iter().any(|v| {
                v.state == QueueState::Merging
                    && lane_key(v) == lane
                    && !snapshot.merge_at_gate(&v.id)
            }),
            Err(e) => {
                self.errors
                    .push(format!("reading the merges before a base check: {e}"));
                false
            }
        }
    }

    fn start(
        &mut self,
        _lane: &str,
        item: &str,
    ) -> std::result::Result<Box<dyn PendingCheck>, String> {
        let (_, view) = self
            .item(item)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{item} left the queue"))?;
        let worktree = item_worktree(self.conn, &self.host.config, &view)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no worktree recorded for {}", view.label()))?;
        self.host
            .launcher
            .start_base_check(&view, &worktree)
            .map_err(|e| e.to_string())
    }

    fn park(&mut self, item: &str, reason: &str) -> std::result::Result<(), String> {
        self.check_failed(item, SendBackKind::BaseCheckFailed, &[], reason)
            .map_err(|e| e.to_string())
    }

    fn conflicted(
        &mut self,
        item: &str,
        files: &[String],
        reason: &str,
    ) -> std::result::Result<(), String> {
        self.mark_conflict(item, files, reason)
            .map_err(|e| e.to_string())
    }
}
