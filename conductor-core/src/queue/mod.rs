//! The machine-wide milestone queue (#3494, part 1 of #3146).
//!
//! The queue is kept by runkon-queue, in its own tables of conductor's database (#3915). An item
//! there is a ticket to take through four phases: a check that it is ready, its ticket run, the
//! preparation of its PR off the merge lane (`prepare-merge`, #4217) and the merge of its PR
//! (`merge-prepared`, the only run that holds the merge lane). A repo whose pipeline base has no
//! `merge-prepared` skips the preparation and merges with `verify-and-merge` as before. Which run
//! works on an item, who may start next, the pools with their places, the pause and the runner's
//! lease are runkon's. This module says what each of them means for a ticket, and shows the items
//! as conductor's [`QueueItem`]s.
//!
//! - [`change`]: add, remove, clear, move, retry, pause and stop, through runkon-ops (#4148).
//!   [`commands`]: approve, and which items may not be removed. [`store`] reads and writes the
//!   items.
//! - [`readiness`]: whether a ticket's blockers are done, for the commands and the runner alike.
//! - [`runkon`]: the payload, the phases and pools, the mapping to a [`QueueItem`] and back, the
//!   host that answers the runner's questions and the passes around each of its polls.
//! - [`runner`]: the rules the host applies to a run that ended, and the runner's status.
//! - [`pool_wait`] and [`gate_answer`]: what a run that gave its place up at a gate (#3801, #3855)
//!   waits for once a person answered.
//!
//! A ticket run that found its ticket already fixed parks the item as already fixed
//! ([`already_fixed`], #3891); closing it as fixed makes it `closed`, which counts as done.
//!
//! A failure parks the item instead of ending it (#3497): [`parking`] shows every queued item
//! downstream of a parked one as waiting behind it, and [`retry`] re-queues a parked item
//! (resuming its run from a step, or starting over) and lets the dependents go back to `pending`.
//! A merge again continues a fix that the last merge run committed and didn't push
//! ([`interrupted_fix`], #4766).
//!
//! `parked` is the JSON value. People read "failed", "sign-off", "waiting", "already-fixed",
//! "not-ready" or "held" instead ([`parking::park_kind`], #3848, #3891, #3920).
//!
//! A person who already decided what to do about a failed item records it (#3877): `queue retry
//! --after` makes it wait for another item to merge and then retries it, and `queue fixing`
//! marks it as being fixed for a few hours ([`after`]). Neither needs a person while it waits.
//!
//! `queue hold <ticket> --after <other>` holds an unfinished item's merge until another item is
//! done ([`hold`], #3933). Its ticket run goes on; only the start of its merge waits.
//!
//! The runner checks that each new ticket is ready ([`check`], #3872): one that isn't is parked as
//! not ready with its questions, until it changes or a person starts it anyway
//! ([`approve_item`]). `queue recheck` checks any ticket that hasn't started again ([`recheck`],
//! #4303). `queue answer` posts the answer to a held ticket's questions, syncs the ticket and
//! checks it again in one call ([`answer`], #4519).
//!
//! After a merge into a base, the other `approved` items on that base get the new base merged
//! in and built before their turn ([`base_check`], #3934), and one that conflicts or no longer
//! builds is parked. Which items wait for which checks is generic lane logic ([`follow_up`]),
//! kept apart from conductor's check (git, `verify.toml`'s build, the push).
//!
//! `conductor queue pause` holds the queue without stopping its runner ([`pause`], #4040): runs
//! in flight go on and are recorded, but nothing new starts until `conductor queue resume`.
//!
//! [`pools`] shows the pools with their holders and waiters, and sizes them live (#4038).
//! [`step_pools`] says which pool each running step is in, and lists those in none (#4189).
//! [`assignments`] says which workflow's runs use which pool, and changes it live (#4086).
//! [`outside`] serves the runs started outside the queue that wait for a place while no queue
//! runner is live. [`pool_run`] takes a place around one command (`queue pool run`, #4153).
//!
//! [`wait`] blocks until an item needs a person, a step takes longer than usual, an item costs more
//! than a cap, the runner holds for the usage limit or nothing is left to run (#3794, #4003,
//! #3998). It writes only which slow and stalled steps and which usage hold it has reported.
//! `cost` is what an item has cost, for `queue status` and the wait's cap (#3998).
//!
//! [`show`] gives everything about one item in one read (#4515): its status, what it waits for,
//! why it failed, its running steps, its review and the commands that can come next. It only reads.
//! [`report`] says how long a milestone took and where the time went (#4250). It only reads.
//! [`trends`] compares the finished milestones: each ticket's cost and where its time went, the
//! time of each step, and the steps that failed on their own (#4383).
//!
//! [`ops`] lists the queue: it is runkon-ops' host (#4147), and has the one reader,
//! [`read_queue`], behind `queue status`, the MCP tools and the API server. The changes of all
//! three go through the same operations (#4148), with conductor's part of a change in runkon's host
//! hooks ([`ops::Changes`]). [`run_ops`]
//! does the same for a person's actions on a run: a gate's answer, a cancel and a resume (#4149).
//!
//! [`item_wait`] makes the items a [`crate::waits::WaitSource`] (#3924): each one waits on a
//! person request or a resource, and whether it needs a person derives from that request.
//!
//! The functions are free functions over a `&Connection` rather than a manager: there is no
//! state to hold.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{LiveFetch, RepoSyncSummary, Ticket, TicketFetch, TicketInput, TicketSyncer};
use crate::waits::{PersonRequest, Wait};
use crate::workflow::step_delay::RunningStep;
use crate::workflow::stuck_signs::StuckSignSeen;
use crate::workflow::{
    DelayLevel, LimitSource, ScriptWait, StepDelay, StepProgress, WaitGateSummary,
    WorkflowRunStatus,
};

pub mod actor;
pub mod after;
pub mod already_fixed;
pub mod answer;
pub mod assignments;
pub mod base_check;
pub mod branch_build;
pub mod branch_suites;
mod change;
pub mod check;
mod check_reason;
mod commands;
pub mod conflict_wait;
pub(crate) mod cost;
pub mod display;
pub mod follow_up;
pub(crate) mod gate_answer;
pub mod hold;
pub(crate) mod install_pause;
pub(crate) mod interrupted_fix;
pub mod item_wait;
pub mod ops;
pub mod outside;
pub mod parking;
pub mod pause;
pub(crate) mod pause_log;
pub mod person;
pub mod pool_commands;
pub mod pool_run;
pub(crate) mod pool_wait;
pub mod pools;
pub mod priority;
pub mod readiness;
pub mod reads;
pub mod recap;
pub mod recheck;
pub mod release_queue;
pub mod release_wait;
pub(crate) mod replaced;
pub mod report;
pub mod retry;
pub(crate) mod run_ops;
pub mod run_wait;
pub mod runkon;
pub mod runner;
pub mod show;
pub mod start_hold;
pub mod status_row;
pub mod status_view;
pub mod step_pools;
pub(crate) mod store;
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_setters;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transient_retry;
pub mod trends;
pub mod wait;
pub mod watch;

#[cfg(test)]
mod tests;

pub use actor::{
    actions_between, answerer_with_key, gate_keys, record_action, record_api_action_on_item,
    ActionRecord, Actor, Caller, QueueActionKind, RecordedKey, StoredAction,
};
pub use after::{
    BeingFixed, RetryAfter, FIXING_DEFAULT_HOURS, FIXING_MAX_HOURS, FIXING_NOTE_MAX_CHARS,
};
pub use already_fixed::AlreadyFixed;
pub use answer::{
    answer_item, answer_item_at, AnswerGithub, AnswerOutcome, AnswerRefusal, AnswerRefusalReason,
    AnswerStep, AnswerUnfinished, GhAnswerGithub,
};
pub use change::{
    add_items, add_items_at, add_items_checked, add_items_waiting, clear, clear_fixing,
    drop_pause_exceptions, end_install_pause, install_pause_reason, mark_fixing, move_items_to,
    pause_for_install, pause_queue, pause_queue_reporting, remove_item, remove_items,
    restore_pause, resume_queue, resume_queue_reporting, retry_item, retry_item_after,
    retry_item_after_at, retry_item_by_id, ClearReport, FailedResume, QueuePaused, QueueResumed,
    RetryOptions, QUEUE_PAUSE_BY,
};
pub use check::{CheckState, ItemCheck, Verdict, CHECK_WORKFLOW};
pub use commands::{approve_item, Approval};
pub use display::{DisplayIcon, DisplayTone, QueueDisplay, QueueStage};
pub use gate_answer::{
    answer_gate, answer_held_gate, answer_item_gate, AfterAnswer, AnsweredGate, GateAnswer,
    GateHolder,
};
pub use hold::{clear_hold, hold_item, hold_item_at, HoldOutcome, ItemHold};
pub use item_wait::QueueItemSource;
pub use ops::{read_queue, read_queue_at, ItemFilter, QueueRead};
pub use parking::{
    hold_reason, park_kind, park_kind_at, person_merges, ParkKind, MERGE_HOLD_PREFIX,
};
pub use pause::{read_pause, read_pause_at, PauseRequest, QueuePause, PAUSE_REASON_MAX_CHARS};
pub use pause_log::{record_pause, record_resume};
pub use person::{
    needs_person, needs_person_reason, person_request, recommended_command, NeedsPerson,
};
pub(crate) use pool_wait::waits_for_place;
pub use pool_wait::WaitingForSlot;
pub use readiness::{
    evaluate, refresh, refresh_queue, run_lag, snapshot, snapshot_at, GhMergeLookup, MergeLookup,
    Readiness, StatusEntry, WaitingForMerge, WaitingOn,
};
pub use reads::QueueReads;
#[cfg(any(test, feature = "test-helpers"))]
pub use recap::queue_recap_before;
pub use recap::{
    format_recap, parse_recap_since, queue_recap, QueueRecap, RecapAction, RecapActor, RecapEvent,
    RecapEventKind, RecapMerge, RecapTotals, RecapWaiting, WaitingKind,
};
pub use recheck::{
    recheck_item, recheck_item_at, recheck_item_by_id, RecheckOutcome, RecheckRefusal,
    RecheckRefusalReason, RecheckStatus,
};
pub use report::{
    format_report, milestone_report, nothing_to_report, IdleStretch, PoolWaitTimes,
    PoolWaitsRecorded, QueueReport, ReportWaits, TicketTimes,
};
pub use retry::{
    default_retry_refusal, retry_plan, GhIssueCloser, HandStep, IssueCloser, RetryAction,
    RetryOption, RetryOutcome, RetryPlan, RetryRefusal, RetryRefusalReason, RetryRequest,
};
pub(crate) use retry::{is_current_ticket_run, resume_points};
pub use run_ops::{
    local_person, pause_run, resume_run, resumed_by_runner, PauseError, PauseRefusal, ResumeError,
    ResumeOptions, ResumeRefusal, ResumeStart, ResumedRun, RunPause,
};
pub use run_wait::{paused_wait, run_wait_for, run_wait_for_with, RunPage};
pub use runner::{DiskHold, RunnerStatus};
pub use show::{format_show, show_item, show_json, QueueShow};
pub use status_row::{RowTone, StatusRow};
pub use status_view::{BriefItem, ResolvedFilter, StatusFilter, StatusParts, StatusView};
pub(crate) use store::{
    find_item, forget_deleted_tickets, list_done_since, list_live_items, live_item_for_ticket,
    live_run_ids,
};
pub use store::{get_item, list_items};
#[cfg(any(test, feature = "test-helpers"))]
pub use test_setters::*;
pub use trends::{
    queue_trends, FailureOccurrence, MilestoneTotals, MilestoneTrends, QueueTrends, RepoTrends,
    StepFailures, TicketTrends, TimeParts,
};
pub use wait::{
    format_queue_wait, format_queue_wait_progress, parse_cost_cap, wait_for_queue, wait_json,
    QueueWaitCause, QueueWaitEvent, QueueWaitItem, QueueWaitOptions, QueueWaitOutcome,
    QueueWaitProgress, QueueWaitSummary, ReadyRelease, UsageHoldReport,
};

/// The workflow a queue item runs when none is given.
pub const DEFAULT_WORKFLOW: &str = "ticket-to-pr";

/// Where a queue item is in its life. `pending` and `ready` are decided by [`readiness`];
/// the rest belong to the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum QueueState {
    Pending,
    Ready,
    Running,
    Gated,
    /// The ticket run is done and its PR approved: it waits for `prepare-merge` to start, or (in
    /// a repo whose pipeline base has no `merge-prepared`) for its `verify-and-merge`.
    Approved,
    /// A `prepare-merge` run gets the approved PR ready to merge (#4217), off the merge lane. A
    /// person gate during it shows as `gated`.
    Preparing,
    /// Prepared: no run is live, and the PR waits for its turn in the merge lane.
    Prepared,
    Merging,
    Merged,
    /// Closed as already fixed (#3891): finished, with no PR merged. Counts as done for the
    /// items that wait on it, as `merged` does.
    Closed,
    /// Its ticket run is approved and a `[[queue.finish_on_approve]]` rule matched (#4076): the
    /// queue's work is done, after the rule's workflow when it has one, and a person merges the
    /// open PR. Finished, but not done: the items that wait on it wait for that PR to merge, and
    /// it becomes `merged` when it does.
    #[serde(rename = "handed_off")]
    HandedOff,
    Parked,
    Failed,
    Cancelled,
}

impl QueueState {
    pub const ALL: [QueueState; 14] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Preparing,
        QueueState::Prepared,
        QueueState::Merging,
        QueueState::Merged,
        QueueState::Closed,
        QueueState::HandedOff,
        QueueState::Parked,
        QueueState::Failed,
        QueueState::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            QueueState::Pending => "pending",
            QueueState::Ready => "ready",
            QueueState::Running => "running",
            QueueState::Gated => "gated",
            QueueState::Approved => "approved",
            QueueState::Preparing => "preparing",
            QueueState::Prepared => "prepared",
            QueueState::Merging => "merging",
            QueueState::Merged => "merged",
            QueueState::Closed => "closed",
            QueueState::HandedOff => "handed_off",
            QueueState::Parked => "parked",
            QueueState::Failed => "failed",
            QueueState::Cancelled => "cancelled",
        }
    }

    /// A run, gate or merge is in flight for the item: it can't be removed or reordered
    /// out from under the runner.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            QueueState::Running
                | QueueState::Gated
                | QueueState::Approved
                | QueueState::Preparing
                | QueueState::Prepared
                | QueueState::Merging
        )
    }

    /// Waiting for its turn at the merge lane: `approved` or `prepared` (#4217).
    pub fn awaits_merge(self) -> bool {
        matches!(self, QueueState::Approved | QueueState::Prepared)
    }

    /// Past its ticket run and not merged yet: `approved`, `preparing`, `prepared` or `merging`.
    pub fn is_finishing(self) -> bool {
        matches!(
            self,
            QueueState::Approved
                | QueueState::Preparing
                | QueueState::Prepared
                | QueueState::Merging
        )
    }

    /// The runner still has something to do for the item. `queue.empty` fires, and
    /// `queue wait` returns, when no item is in such a state and none is being fixed
    /// ([`item_left_to_run`]).
    pub fn is_left_to_run(self) -> bool {
        self.is_active() || matches!(self, QueueState::Pending | QueueState::Ready)
    }

    /// The item's work is done: its PR merged, or it was closed as already fixed. An item that
    /// waits on it can go ahead.
    pub fn is_done(self) -> bool {
        matches!(self, QueueState::Merged | QueueState::Closed)
    }

    /// Done with, and nobody has to act: `queue status` and `conductor_queue_status` hide these
    /// items by default. A parked or failed item isn't finished, because it needs a person. A
    /// handed-off one is, though its PR is still open (#4076).
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            QueueState::Merged | QueueState::Closed | QueueState::HandedOff | QueueState::Cancelled
        )
    }

    /// `queue clear` deletes the item: nothing is in flight for it, and it isn't history.
    pub fn is_removable(self) -> bool {
        !self.is_active() && !self.is_finished()
    }
}

impl fmt::Display for QueueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QueueState {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        QueueState::ALL
            .into_iter()
            .find(|st| st.as_str() == s)
            .ok_or_else(|| format!("unknown queue state: {s}"))
    }
}

crate::impl_sql_enum!(QueueState);

/// Whether a parked item waits for a person's sign-off on a review that was posted as a
/// COMMENT (`needed`), or already has it (`given`, set by `queue approve`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum SignOff {
    Needed,
    Given,
}

impl SignOff {
    pub fn as_str(self) -> &'static str {
        match self {
            SignOff::Needed => "needed",
            SignOff::Given => "given",
        }
    }
}

impl fmt::Display for SignOff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignOff {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "needed" => Ok(SignOff::Needed),
            "given" => Ok(SignOff::Given),
            other => Err(format!("unknown sign-off state: {other}")),
        }
    }
}

crate::impl_sql_enum!(SignOff);

/// Which lane parked an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum ParkedFrom {
    /// The ticket run failed, was cancelled, never got an approved review or couldn't start.
    Run,
    /// `verify-and-merge` refused or couldn't start, a sign-off is needed or the worktree is
    /// gone.
    Merge,
    /// An item it waits on is parked (`parked_on`).
    Dependency,
}

impl ParkedFrom {
    pub fn as_str(self) -> &'static str {
        match self {
            ParkedFrom::Run => "run",
            ParkedFrom::Merge => "merge",
            ParkedFrom::Dependency => "dependency",
        }
    }
}

impl fmt::Display for ParkedFrom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ParkedFrom {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "run" => Ok(ParkedFrom::Run),
            "merge" => Ok(ParkedFrom::Merge),
            "dependency" => Ok(ParkedFrom::Dependency),
            other => Err(format!("unknown parked lane: {other}")),
        }
    }
}

crate::impl_sql_enum!(ParkedFrom);

/// A queue item as conductor shows it, with the repo slug and the ticket's identifying fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueItem {
    pub id: String,
    pub repo_id: String,
    pub repo_slug: String,
    pub ticket_id: String,
    pub ticket_source_id: String,
    pub ticket_title: String,
    pub ticket_url: String,
    pub base_branch: String,
    pub workflow: String,
    pub position: i64,
    pub state: QueueState,
    pub workflow_run_id: Option<String>,
    pub worktree_id: Option<String>,
    pub pr_number: Option<i64>,
    pub parked_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// The run that merges the item's PR in the merge lane (#3496): its `merge-prepared` run, or
    /// its `verify-and-merge` run in a repo whose pipeline base has no `merge-prepared`.
    pub merge_run_id: Option<String>,
    /// The `prepare-merge` run that got the item's PR ready to merge, off the merge lane
    /// (#4217). Kept while the item is `prepared` and `merging`.
    pub prepare_run_id: Option<String>,
    pub sign_off: Option<SignOff>,
    /// The lane that parked the item; `None` unless it is parked (or a legacy `failed` row).
    pub parked_from: Option<ParkedFrom>,
    /// The parked item a `dependency` park waits on.
    pub parked_on: Option<String>,
    /// Set by `queue retry --from-step`: the runner resumes the item's run from this step.
    pub resume_from_step: Option<String>,
    /// What the item's run found when its plan said the ticket is already fixed (#3891): set
    /// while it is parked as already fixed, and kept once it is `closed`.
    pub already_fixed: Option<AlreadyFixed>,
    /// Set by `queue retry --after` (#3877): the item is `pending` and waits for another item
    /// to merge, then the runner applies the retry.
    pub after: Option<RetryAfter>,
    /// Set by `queue fixing` (#3877): a person is fixing the failed item. It counts only until
    /// `until`; see [`QueueItem::being_fixed_now`].
    pub being_fixed: Option<BeingFixed>,
    /// The check that the ticket is ready before it starts (#3872); `None` when it isn't
    /// checked.
    pub check: Option<ItemCheck>,
    /// Set by `queue hold --after` (#3933): the item's merge doesn't start until another item
    /// is done. Its ticket run, if any, goes on.
    pub hold: Option<ItemHold>,
    /// Why a hold ended without the other item being done. The item parks as a failed merge
    /// once it is `approved`, and its merge doesn't start meanwhile.
    pub hold_ended: Option<String>,
    /// Set while the failed item waits for the runner to run its merge again itself, after a
    /// transient GitHub error (#4265): when (RFC 3339). It needs no person meanwhile.
    pub transient_retry_at: Option<String>,
    /// Set by `queue retry --fix-from-note` (#4251): the next `prepare-merge` (or
    /// `verify-and-merge`) run first fixes the PR from the note of the person gate that was
    /// rejected in this run. Cleared once that run is launched.
    pub fix_from_note: Option<FixFromNote>,
    /// Set while merging the new base into the approved item's PR conflicts (#4143): a base
    /// check found it, and the item's own merge run resolves it at its turn, with no person.
    /// Not in the JSON when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_conflict: Option<ItemBaseConflict>,
    /// Every time the item was sent back to prepare its PR again (#4351), oldest first. Not in the
    /// JSON when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub send_backs: Vec<ItemSendBack>,
    /// The blockers that GitHub said were done when it was last asked (#4399), by the keys of
    /// [`runkon::item::ConductorItem::done_blockers`]. A read that doesn't ask GitHub leaves them
    /// out. Not in the JSON.
    #[serde(skip_serializing)]
    pub done_blockers: Vec<String>,
    /// The reason of the `[[queue.finish_on_approve]]` rule an item that is `handed_off` (#4076)
    /// matched: why a person merges its PR. Not in the JSON when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handed_off: Option<String>,
    /// Set by `queue add --after-release` (#3819): the release the item waits for, and whether it
    /// shipped. Not in the JSON when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_release: Option<runkon::item::AfterRelease>,
    /// The milestone the ticket is in now, when that isn't its base's (#3819): `none` for no
    /// milestone. The item keeps its base. Not in the JSON when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone_mismatch: Option<String>,
    /// The item's own ticket run that completed after it was parked in it, with its PR open,
    /// as the runner last found it (#4524): a retry takes the item on from that run's result
    /// (`use_finished_run`). Not in the JSON: the retry options show it.
    #[serde(skip_serializing)]
    pub finished_run: Option<runkon::item::FinishedRun>,
    /// Why the queue doesn't start the ticket yet (#4600): it has the label `needs-triage`, or its
    /// author isn't trusted. Filled only while the item hasn't started; empty when nothing holds
    /// it. Always in the JSON.
    pub start_holds: Vec<start_hold::TicketHold>,
}

/// A retry that fixes a PR from a rejected person gate's note (#4251). Only the run is kept:
/// the gate's prompt and note are read from its `human_review` step when the run is launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixFromNote {
    /// The merge run whose tree holds the rejected gate.
    pub run_id: String,
}

/// A base check found that merging the new base into an item's PR conflicts (#4143): runkon's
/// base-conflict mark, as conductor shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemBaseConflict {
    /// The conflicting files.
    pub files: Vec<String>,
    /// When the conflict was first found (RFC 3339).
    pub since: String,
}

/// One time an item was sent back to an earlier phase, with no person asked (#4351): the base moved
/// and its PR has to be prepared again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ItemSendBack {
    /// The phase it came from: `merge`.
    pub from: String,
    /// The phase it went back to: `prepare`.
    pub to: String,
    /// The `merge-prepared` run that sent it back; `null` when a base check did while the item was
    /// `prepared`.
    pub run_id: Option<String>,
    /// When (RFC 3339).
    pub at: String,
    /// `conflict`, `failed_after_base`, `checks_failed`, `head_moved`, `not_prepared` or
    /// `base_check_failed`. A later version can add one.
    pub kind: String,
    /// Why, in words.
    pub text: String,
    /// The conflicting files, when it was a conflict.
    pub files: Vec<String>,
    /// The failing suites and checks.
    pub checks: Vec<String>,
}

impl QueueItem {
    /// Whether the item, once it starts, continues its run instead of starting one (#4792): it
    /// is `ready` and still has its ticket run, as after a plain retry or `queue retry
    /// --from-step`. The runner resumes that run ([`runkon::mapping`]'s `not_started`). A retry
    /// that starts over forgets the run, and an item that never ran has none.
    pub fn continues_run(&self) -> bool {
        self.state == QueueState::Ready && self.workflow_run_id.is_some()
    }

    /// Whether its merge may start as far as holds go ([`hold::may_finish`], #3933).
    pub fn may_finish(&self) -> bool {
        hold::may_finish(self.hold.is_some(), self.hold_ended.is_some())
    }

    /// The item's being-fixed mark, when it still counts: the item is failed and the mark
    /// hasn't run out.
    pub fn being_fixed_now(&self) -> Option<&BeingFixed> {
        self.being_fixed_at(Utc::now())
    }

    /// [`Self::being_fixed_now`] at `now`.
    pub fn being_fixed_at(&self, now: chrono::DateTime<Utc>) -> Option<&BeingFixed> {
        self.being_fixed
            .as_ref()
            .filter(|_| park_kind_at(self, now) == Some(ParkKind::BeingFixed))
    }

    /// `<repo-slug>#<source-id>`, the form `resolve_item` accepts.
    pub fn label(&self) -> String {
        format!("{}#{}", self.repo_slug, self.ticket_source_id)
    }

    /// The run a `gated` item waits in: its `prepare-merge` run once it has one (a gate during
    /// prepare, #4217), else its ticket run.
    pub fn gated_run_id(&self) -> Option<&str> {
        self.prepare_run_id
            .as_deref()
            .or(self.workflow_run_id.as_deref())
    }

    /// The run a `running`, `gated`, `preparing` or `merging` item is on, which the runner
    /// watches. `None` for any other state. It is the `active_run_id` of the queue API (#4264).
    pub fn own_run_id(&self) -> Option<&str> {
        match self.state {
            QueueState::Merging => self.merge_run_id.as_deref(),
            QueueState::Preparing => self.prepare_run_id.as_deref(),
            QueueState::Running => self.workflow_run_id.as_deref(),
            QueueState::Gated => self.gated_run_id(),
            _ => None,
        }
    }

    /// The runs the item records, oldest first: its ticket run, then its `prepare-merge` run and
    /// its merge run, each when it has one. A retry that starts over replaces the ticket run, so
    /// the one it replaced isn't listed.
    pub fn run_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in [
            &self.workflow_run_id,
            &self.prepare_run_id,
            &self.merge_run_id,
        ]
        .into_iter()
        .flatten()
        {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// True when the item has started (#4716): it is `merged`, or it has a run recorded in
    /// [`Self::run_ids`], whatever its state. So a failed or cancelled item counts once its run
    /// began, and not when it was held or removed before that. The ready check's run isn't in
    /// `run_ids`, and a start-over forgets the run it replaced.
    pub fn has_started(&self) -> bool {
        self.state == QueueState::Merged
            || self.workflow_run_id.is_some()
            || self.prepare_run_id.is_some()
            || self.merge_run_id.is_some()
    }

    /// [`Self::transient_retry_at`] in local time (`HH:MM`), for text; `None` unless it is set.
    pub fn transient_retry_local(&self) -> Option<String> {
        let at = self.transient_retry_at.as_deref()?;
        Some(
            crate::usage::parse_time(at)
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_else(|| at.to_string()),
        )
    }

    /// How often the item was sent back to prepare its PR again, and when and why last (#4351), for
    /// text; `None` when it never was.
    pub fn sent_back_text(&self) -> Option<String> {
        let last = self.send_backs.last()?;
        Some(sent_back_line(
            self.send_backs.len(),
            &last.to,
            &last.at,
            &last.text,
        ))
    }

    /// The state in the word people read: `parked` shows as `failed`, `sign-off`, `waiting`,
    /// `held`, ...
    pub fn shown_state(&self) -> &'static str {
        self.shown_state_at(Utc::now())
    }

    /// [`Self::shown_state`] at `now`.
    pub fn shown_state_at(&self, now: chrono::DateTime<Utc>) -> &'static str {
        shown_word(self.state, park_kind_at(self, now))
    }
}

/// The text of [`QueueItem::sent_back_text`]: sent back `times` times, the last one to the phase
/// `to` at `at` for `text`.
fn sent_back_line(times: usize, to: &str, at: &str, text: &str) -> String {
    let at = crate::usage::parse_time(at)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| at.to_string());
    let times = match times {
        1 => "1 time".to_string(),
        n => format!("{n} times"),
    };
    format!("Sent back to {to} {times}, last {at}: {text}")
}

/// The word people read for an item in `state` that is parked as `kind`.
fn shown_word(state: QueueState, kind: Option<ParkKind>) -> &'static str {
    kind.map_or(state.as_str(), ParkKind::as_str)
}

/// Whether the runner still has something to do for `item` at `now`: its state is left to run
/// ([`QueueState::is_left_to_run`]), it is being fixed (#3877), it is settling before the
/// runner checks it again (#4220), or it waits for the runner to retry its merge after a
/// transient GitHub error (#4265). `queue.empty` and `queue wait`'s `nothing_to_run` wait for
/// all of them, so a fix under way or a re-check or retry that is due doesn't end them.
pub fn item_left_to_run(item: &QueueItem, now: chrono::DateTime<Utc>) -> bool {
    item.state.is_left_to_run()
        || matches!(
            park_kind_at(item, now),
            Some(ParkKind::BeingFixed | ParkKind::Settling | ParkKind::TransientRetry)
        )
}

/// A ticket that `add_items` did not queue, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    /// `<repo-slug>#<source-id>`
    pub ticket: String,
    pub reason: String,
}

/// The parts of a ticket's live queue item that readiness and `add` need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveItem {
    pub base_branch: String,
    pub state: QueueState,
    pub pr_number: Option<i64>,
    pub worktree_id: Option<String>,
}

impl From<&QueueItem> for LiveItem {
    fn from(item: &QueueItem) -> Self {
        LiveItem {
            base_branch: item.base_branch.clone(),
            state: item.state,
            pr_number: item.pr_number,
            worktree_id: item.worktree_id.clone(),
        }
    }
}

/// The branch of worktree `worktree_id`, if the worktree still exists.
pub(crate) fn worktree_branch(conn: &Connection, worktree_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT branch FROM worktrees WHERE id = :id",
            named_params! { ":id": worktree_id },
            |r| r.get(0),
        )
        .optional()?)
}

/// What an add did: the items it created (in queue order) and the tickets it skipped.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AddReport {
    pub added: Vec<QueueItem>,
    pub skipped: Vec<Skipped>,
    /// Tickets queued without the merged-PR check, because `gh` couldn't answer.
    pub lookup_failed: Vec<Skipped>,
    /// `<repo>#<n>` of the added items whose ticket is checked before it starts (#3872).
    pub checking: Vec<String>,
    /// Where a placed add put the added items, as one block; `None` when they went at the end
    /// or nothing was added.
    pub placed: Option<AddPlacement>,
    /// The branch the items target, set even when every ticket was skipped.
    pub base_branch: String,
    /// Why `base_branch` was chosen, when the add chose it rather than `--base` or the repo's
    /// default branch: `the milestone's release branch` (#4146).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_note: Option<String>,
    /// Why an added ticket waits for a blocker that isn't a synced ticket (#4324), one entry per
    /// blocker. `queue approve` starts it without them. Filled by [`note_unresolved_blockers`].
    pub held_by: Vec<Skipped>,
    /// References in an added ticket that hold nothing, but are probably a typo (#4324).
    pub blocker_warnings: Vec<Skipped>,
    /// The release the added items wait for (`--after-release`, #3819): they don't start until
    /// it ships and the runner has created or accepted `base_branch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_release: Option<String>,
    /// The added tickets the runner holds before it starts them (#4600), each with why and what
    /// ends it: one has the label `needs-triage`, or its author isn't trusted. Filled by
    /// [`note_start_holds`]; a ticket whose labels and author couldn't be read isn't listed, and
    /// the runner holds it anyway until they are read.
    pub will_be_held: Vec<Skipped>,
}

/// Where a placed add put its items: `before` or `after` the queue item `anchor`
/// (`<repo>#<n>`), or `first` / `last`, which have no anchor (#4036).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddPlacement {
    /// [`QueuePlace::name`].
    pub placement: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

/// Which side of an anchor item ([`QueueAnchor`]) a placed add or a move puts its items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Before,
    After,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Before => "before",
            Placement::After => "after",
        }
    }
}

/// Where a placed add or a move puts its items: directly before or after the queue item
/// `item_id` (labelled `label`, `<repo>#<n>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueAnchor {
    pub placement: Placement,
    pub item_id: String,
    pub label: String,
}

/// Where a placed add or a move puts its items (#4036).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuePlace {
    /// Directly before or after an anchor item.
    Anchor(QueueAnchor),
    /// Directly ahead of the first item not yet started (`pending` or `ready`) that isn't
    /// itself moved. Items already started (running, gated, approved, merging), parked,
    /// failed or finished keep their places. With no such item left, at the end.
    First,
    /// Behind every item.
    Last,
}

impl QueuePlace {
    /// `before`, `after`, `first` or `last`.
    pub fn name(&self) -> &'static str {
        match self {
            QueuePlace::Anchor(a) => a.placement.as_str(),
            QueuePlace::First => "first",
            QueuePlace::Last => "last",
        }
    }

    /// The anchor's `<repo>#<n>`; `None` for first and last.
    pub fn anchor_label(&self) -> Option<&str> {
        match self {
            QueuePlace::Anchor(a) => Some(&a.label),
            QueuePlace::First | QueuePlace::Last => None,
        }
    }
}

/// The refusal of a move given no placement.
pub const NO_ANCHOR: &str = "give exactly one of before, after, first and last";

/// The placement a caller gives, unresolved: [`place_spec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceSpec<'a> {
    /// `before` or `after`, with the trimmed anchor value.
    Anchor(Placement, &'a str),
    First,
    Last,
}

impl PlaceSpec<'_> {
    /// The [`QueuePlace`] this names. `anchor` turns an anchor value into the queue item's
    /// ID and label; `first` and `last` don't call it.
    pub fn into_place(
        self,
        anchor: impl FnOnce(&str) -> Result<(String, String)>,
    ) -> Result<QueuePlace> {
        Ok(match self {
            PlaceSpec::First => QueuePlace::First,
            PlaceSpec::Last => QueuePlace::Last,
            PlaceSpec::Anchor(placement, spec) => {
                let (item_id, label) = anchor(spec)?;
                QueuePlace::Anchor(QueueAnchor {
                    placement,
                    item_id,
                    label,
                })
            }
        })
    }
}

/// The one placement among `before`, `after`, `first` and `last` a caller gives. `None` when
/// none is given (an empty or blank anchor value and a `false` flag count as absent). Before
/// and after together keep [`anchor_spec`]'s refusal; any other two are refused too, before
/// anything is written.
pub fn place_spec<'a>(
    before: Option<&'a str>,
    after: Option<&'a str>,
    first: bool,
    last: bool,
) -> Result<Option<PlaceSpec<'a>>> {
    let anchor = anchor_spec(before, after)?;
    let given = usize::from(anchor.is_some()) + usize::from(first) + usize::from(last);
    if given > 1 {
        return Err(ConductorError::InvalidInput(
            "give only one of before, after, first and last".into(),
        ));
    }
    Ok(match anchor {
        Some((placement, spec)) => Some(PlaceSpec::Anchor(placement, spec)),
        None if first => Some(PlaceSpec::First),
        None if last => Some(PlaceSpec::Last),
        None => None,
    })
}

/// The placement and trimmed value of the `before` / `after` pair a caller gives. `None` when
/// neither is given (an empty or blank value counts as absent). Both given is an error.
pub fn anchor_spec<'a>(
    before: Option<&'a str>,
    after: Option<&'a str>,
) -> Result<Option<(Placement, &'a str)>> {
    fn given(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    match (given(before), given(after)) {
        (Some(_), Some(_)) => Err(ConductorError::InvalidInput(
            "give before or after, not both".into(),
        )),
        (Some(b), None) => Ok(Some((Placement::Before, b))),
        (None, Some(a)) => Ok(Some((Placement::After, a))),
        (None, None) => Ok(None),
    }
}

/// [`place_spec`], with the anchor resolved to the queue item it names. A value that matches
/// no queue item ([`resolve_item`]) is an error.
pub fn resolve_place(
    conn: &Connection,
    before: Option<&str>,
    after: Option<&str>,
    first: bool,
    last: bool,
) -> Result<Option<QueuePlace>> {
    place_spec(before, after, first, last)?
        .map(|spec| {
            spec.into_place(|anchor| {
                let item = resolve_item(conn, anchor)?;
                let label = item.label();
                Ok((item.id, label))
            })
        })
        .transpose()
}

/// Clear everything a park records, the being-fixed mark included (#3877), as an item leaves it. A
/// `retry --after` wait and a merge hold aren't part of a park.
pub(crate) fn clear_park(item: &mut QueueItem) {
    item.parked_reason = None;
    item.parked_from = None;
    item.parked_on = None;
    item.being_fixed = None;
}

/// The item's recorded worktree: `None` when it has none or the row is gone. Any other lookup
/// failure (a busy or corrupt database) is an error, not a missing worktree.
pub fn item_worktree(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> Result<Option<crate::worktree::Worktree>> {
    let Some(id) = item.worktree_id.as_deref() else {
        return Ok(None);
    };
    match crate::worktree::WorktreeManager::new(conn, config).get_by_id(id) {
        Ok(wt) => Ok(Some(wt)),
        Err(ConductorError::WorktreeNotFound { .. }) => Ok(None),
        Err(e) => Err(ConductorError::InvalidInput(format!(
            "failed to load worktree {id} for {}: {e}",
            item.label()
        ))),
    }
}

/// The GitHub URL of the item's PR, when it has a PR number and a GitHub remote. Every host
/// names the PR the same way in notifications.
pub fn item_pr_url(conn: &Connection, config: &Config, item: &QueueItem) -> Result<Option<String>> {
    let Some(n) = item.pr_number.and_then(|n| u64::try_from(n).ok()) else {
        return Ok(None);
    };
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    Ok(crate::github::pr_url(&repo.remote_url, n))
}

/// The `verify-and-merge` definition the queue runs for `item`: its worktree's, or the main
/// checkout's when the item has no worktree.
fn merge_def(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    item_workflow_def(conn, config, item, runner::MERGE_WORKFLOW)
}

/// Whether the queue prepares `item`'s PR with `prepare-merge` and merges it with
/// `merge-prepared` (#4217): `merge-prepared` loads from the item's layers. A pipeline base
/// before the split (#4216) has none, and its items merge with `verify-and-merge` as before. A
/// `merge-prepared` that is there but broken counts: its launch reports it.
pub(crate) fn uses_split(conn: &Connection, config: &Config, item: &QueueItem) -> Result<bool> {
    let repo = find_repo(conn, config, &item.repo_slug)?;
    let worktree_path = match item_worktree(conn, config, item)? {
        Some(wt) => wt.path,
        None => repo.local_path.clone(),
    };
    match crate::workflow::load_def_for_validation(
        &worktree_path,
        &repo.local_path,
        runner::MERGE_PREPARED_WORKFLOW,
    ) {
        Ok(_) => Ok(true),
        Err(runkon_flow::dsl::WorkflowLoadError::NotFound(_)) => Ok(false),
        Err(_) => Ok(true),
    }
}

/// The definition of workflow `name` as the queue runs it for `item`: its worktree's, or the
/// main checkout's when the item has no worktree yet.
fn item_workflow_def(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    name: &str,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let repo = find_repo(conn, config, &item.repo_slug)?;
    let worktree_path = match item_worktree(conn, config, item)? {
        Some(wt) => wt.path,
        None => repo.local_path.clone(),
    };
    crate::workflow::load_def_by_name(&worktree_path, &repo.local_path, name)
}

/// Find the queue item a user means. `spec` is an item id, a ticket id (both 26-character
/// ULIDs), `<repo-slug>#<n>`, or a bare `<n>` / `#<n>`. A bare number that matches items in
/// more than one repo is an error that lists the `<repo>#<n>` forms. A cancelled item is
/// only matched when no live item fits.
pub fn resolve_item(conn: &Connection, spec: &str) -> Result<QueueItem> {
    pick_item(&list_items(conn)?, spec)
}

/// [`resolve_item`] among `items`.
fn pick_item(items: &[QueueItem], spec: &str) -> Result<QueueItem> {
    let spec = spec.trim();
    if spec.len() == 26 {
        if let Some(i) = items.iter().find(|i| i.id == spec) {
            return Ok(i.clone());
        }
    }
    let matches = |i: &&QueueItem| -> bool {
        if spec.len() == 26 && i.ticket_id == spec {
            return true;
        }
        match spec.split_once('#') {
            Some((slug, n)) if !slug.is_empty() => i.repo_slug == slug && i.ticket_source_id == n,
            Some((_, n)) => i.ticket_source_id == n,
            None => i.ticket_source_id == spec,
        }
    };
    let mut found: Vec<&QueueItem> = items.iter().filter(matches).collect();
    if found.iter().any(|i| i.state != QueueState::Cancelled) {
        found.retain(|i| i.state != QueueState::Cancelled);
    }
    match found.as_slice() {
        [] => Err(ConductorError::InvalidInput(format!(
            "no queue item matches '{spec}'"
        ))),
        [one] => Ok((*one).clone()),
        many => Err(ConductorError::InvalidInput(format!(
            "'{spec}' matches {} queue items; use one of: {}",
            many.len(),
            many.iter()
                .map(|i| i.label())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// What to queue.
#[derive(Debug, Clone, Copy)]
pub enum AddSource<'a> {
    /// The repo's open issues in a GitHub milestone, in issue order.
    Milestone(&'a str),
    /// These tickets (id, ULID, `#n` or source id), in the order given.
    Tickets(&'a [String]),
}

/// The base a milestone add targets, and why, when the add chose it ([`milestone_base`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenBase {
    pub branch: String,
    /// `Some` when the base is the milestone's release branch, which nobody named.
    pub note: Option<String>,
}

/// The note on a base that is the milestone's release branch.
pub const RELEASE_BRANCH_NOTE: &str = "the milestone's release branch";

/// The branch that the PRs of `milestone` target.
pub(crate) fn release_branch(milestone: &str) -> String {
    format!("release/{milestone}")
}

/// Choose the base for adding milestone `milestone`'s tickets (#4146). Milestone work targets
/// `release/<milestone>`:
///
/// - No `base`: the release branch when `release_exists` says it is on origin; otherwise an
///   error naming the branch to cut and the command that cuts it.
/// - `base` is the repo's default branch: refused while the release branch exists, unless
///   `force_base`.
/// - Any other `base` is used as given, without asking `release_exists`.
///
/// A milestone title with characters that aren't safe in a branch name (anything but
/// alphanumerics, `.`, `-` and `_`) has no release branch, and `release_exists` isn't asked.
/// Every error means nothing was added.
pub fn milestone_base(
    repo: &Repo,
    milestone: &str,
    base: Option<&str>,
    force_base: bool,
    release_exists: &dyn Fn(&str) -> Result<bool>,
) -> Result<ChosenBase> {
    let safe = !milestone.is_empty()
        && milestone
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '-' || c == '_');
    let release = release_branch(milestone);
    let default = repo.default_branch.as_str();
    let exists = |b: &str| -> Result<bool> {
        if safe {
            release_exists(b)
        } else {
            Ok(false)
        }
    };
    match base.map(str::trim) {
        None => {
            if exists(&release)? {
                return Ok(ChosenBase {
                    branch: release,
                    note: Some(RELEASE_BRANCH_NOTE.to_string()),
                });
            }
            let msg = if safe {
                format!(
                    "milestone {milestone} has no release branch (origin/{release}); cut it with \
                     `git push origin origin/{default}:refs/heads/{release}` (from the repo's \
                     default branch), or pass --base <branch> (MCP: base) to choose one; nothing \
                     was added"
                )
            } else {
                format!(
                    "milestone '{milestone}' can't name a release branch; pass --base <branch> \
                     (MCP: base) to choose the branch its PRs target; nothing was added"
                )
            };
            Err(ConductorError::InvalidInput(msg))
        }
        Some(b) if b == default && !force_base => {
            if !exists(&release)? {
                return Ok(ChosenBase {
                    branch: b.to_string(),
                    note: None,
                });
            }
            Err(ConductorError::InvalidInput(format!(
                "{release} exists for milestone {milestone}; milestone work targets it. Leave out \
                 --base, or pass --force-base (MCP: force_base: true) to queue against {default} \
                 anyway; nothing was added"
            )))
        }
        Some(b) => Ok(ChosenBase {
            branch: b.to_string(),
            note: None,
        }),
    }
}

/// Queue a milestone's open tickets or a list of tickets. The one add path: the CLI and the
/// MCP tool both call it.
///
/// For tickets, `base` defaults to the repo's default branch. For a milestone, the base is
/// chosen by [`milestone_base`] before anything is listed or written: the milestone's release
/// branch by default, refused when it doesn't exist, and `--base <default branch>` refused
/// while it does unless `force_base`. `force_base` is ignored for tickets. The report's
/// `base_branch` is the base used and `base_note` says when the add chose it. `workflow`
/// defaults to [`DEFAULT_WORKFLOW`]. A ticket already queued, or whose PR already merged into
/// `base`, is skipped with a reason. With
/// `check`, the runner checks each new ticket is ready before it starts it (#3872); callers pass
/// `queue add`'s choice combined with the repo's `queue_check` setting
/// ([`Config::queue_check_enabled`]). With `at` ([`resolve_place`]), the added tickets go
/// as one block before or after the anchor, first or last ([`QueuePlace`]) instead of at the
/// end.
///
/// A ticket the database doesn't know syncs the repo's tickets once, then is added
/// ([`enqueue_listing`]).
#[allow(clippy::too_many_arguments)]
pub fn enqueue(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    source: AddSource<'_>,
    base: Option<&str>,
    workflow: Option<&str>,
    force: bool,
    force_base: bool,
    lookup: &dyn MergeLookup,
    check: bool,
    at: Option<&QueuePlace>,
) -> Result<AddReport> {
    let listing = Listing {
        source,
        base,
        workflow,
        force,
        force_base,
        check,
        at,
        after_release: None,
    };
    enqueue_listing(conn, config, repo, &listing, &AddIo::live(lookup))
}

/// What [`enqueue_listing`] queues and how: [`enqueue`]'s arguments by name.
#[derive(Clone, Copy)]
pub struct Listing<'a> {
    pub source: AddSource<'a>,
    pub base: Option<&'a str>,
    pub workflow: Option<&'a str>,
    pub force: bool,
    pub force_base: bool,
    /// The runner checks each new ticket is ready before it starts it.
    pub check: bool,
    pub at: Option<&'a QueuePlace>,
    /// The release the new items wait for (`--after-release`, #3819). A milestone's release
    /// branch is then its base whether or not it exists yet.
    pub after_release: Option<&'a str>,
}

/// What an add asks of the outside, which tests stub: GitHub's merged PRs, a milestone's tickets,
/// the ticket sync, and whether origin has a branch or a release.
#[derive(Clone, Copy)]
pub struct AddIo<'a> {
    pub lookup: &'a dyn MergeLookup,
    pub list_milestone: &'a dyn Fn(&Repo, &str) -> Result<Vec<TicketInput>>,
    pub fetch: &'a dyn TicketFetch,
    /// Whether origin has the branch (#3819).
    pub branch_exists: &'a dyn Fn(&Repo, &str) -> Result<bool>,
    /// Whether origin knows release `version`: its branch `release/<version>` or its tag
    /// (`v<version>`, or as `[release] tag` in the registered checkout names it, #4476) (#3819).
    /// The queue is asked first: a release that an unfinished item of the repo goes into isn't
    /// looked up (#4742).
    pub release_known: &'a dyn Fn(&Repo, &str) -> Result<bool>,
}

impl<'a> AddIo<'a> {
    /// `gh` for the merge lookup (`lookup`), the milestone listing and the ticket sync, and `git`
    /// for origin's branches and tags.
    pub fn live(lookup: &'a dyn MergeLookup) -> Self {
        AddIo {
            lookup,
            list_milestone: &list_milestone_tickets,
            fetch: &LiveFetch,
            branch_exists: &origin_has_branch,
            release_known: &release_wait::live_release_known,
        }
    }
}

/// Whether `repo`'s origin has `branch`.
fn origin_has_branch(repo: &Repo, branch: &str) -> Result<bool> {
    crate::worktree::remote_branch_exists(std::path::Path::new(&repo.local_path), branch)
}

/// What `conductor queue add` and `conductor_queue_add` were asked, before the repo is found, the
/// placement resolved and the repo's `queue_check` setting applied.
#[derive(Clone, Copy)]
pub struct AddRequest<'a> {
    pub repo: &'a str,
    pub source: AddSource<'a>,
    pub base: Option<&'a str>,
    pub workflow: Option<&'a str>,
    pub force: bool,
    pub force_base: bool,
    /// Skip the readiness check of the new tickets.
    pub no_check: bool,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
    pub first: bool,
    pub last: bool,
    /// `--after-release X.Y.Z` (#3819): the items wait for release `X.Y.Z` to ship, on a base
    /// `release/<version>` that needn't exist yet. With `before` or `after` the items go at that
    /// place, and the anchor must be a ticket of the same repo and base (#4511).
    pub after_release: Option<&'a str>,
}

/// The whole of an add, for the CLI and the MCP tool: find the repo, resolve the placement, queue
/// ([`enqueue_listing`], which syncs the repo once when a ticket is unknown) and note the
/// unresolved blockers.
pub fn add_to_queue(
    conn: &Connection,
    config: &Config,
    request: &AddRequest<'_>,
    io: &AddIo<'_>,
) -> Result<AddReport> {
    let repo = find_repo(conn, config, request.repo)?;
    // A release wait or a base that can't be, refuses before anything is listed or written.
    let after_release = request
        .after_release
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let release_base = match after_release {
        Some(after) => Some(check_after_release(conn, &repo, request, after, io)?),
        None => {
            check_base_exists(&repo, request.base, io)?;
            None
        }
    };
    // A bad anchor, or two placements, refuses before any milestone or GitHub work.
    let at = resolve_place(
        conn,
        request.before,
        request.after,
        request.first,
        request.last,
    )?;
    if let (Some(after), Some(base), Some(QueuePlace::Anchor(anchor))) =
        (after_release, release_base.as_deref(), at.as_ref())
    {
        check_anchor_fits(conn, &repo, base, anchor, after)?;
    }
    let listing = Listing {
        source: request.source,
        base: request.base,
        workflow: request.workflow,
        force: request.force,
        force_base: request.force_base,
        // On unless `no_check`, or the repo's `queue_check = false` (#3872).
        check: !request.no_check && config.queue_check_enabled(&repo.slug),
        at: at.as_ref(),
        after_release,
    };
    let mut report = enqueue_listing(conn, config, &repo, &listing, io)?;
    note_unresolved_blockers(conn, config, io.lookup, &mut report);
    note_start_holds(conn, config, io.lookup, &mut report);
    Ok(report)
}

/// Read the labels and author of each added GitHub ticket (#4600), store the holds they give, so
/// that `queue status` shows them before the runner's first poll, and tell in `report` which
/// tickets will be held, and why. A failed read is logged and noted nowhere: the runner holds
/// such a ticket until it can read it. The repo and the tickets' sources are read once for the
/// whole add; each GitHub ticket is one read of its issue.
pub fn note_start_holds(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
    report: &mut AddReport,
) {
    let Some(first) = report.added.first() else {
        return;
    };
    let (repo, sources) = match start_hold_inputs(conn, config, &report.added, &first.repo_id) {
        Ok(inputs) => inputs,
        Err(e) => {
            tracing::warn!("queue: reading the repo of the added tickets: {e}");
            return;
        }
    };
    // Without a GitHub remote nothing can be read now; the runner holds them until it can.
    if crate::github::parse_github_remote(&repo.remote_url).is_none() {
        return;
    }
    let mut held = Vec::new();
    for item in &mut report.added {
        if sources.get(&item.ticket_id).map(String::as_str) != Some("github") {
            continue;
        }
        match note_start_hold(conn, config, lookup, &repo, item) {
            Ok(Some(reason)) => held.push(Skipped {
                ticket: item.label(),
                reason,
            }),
            Ok(None) => {}
            Err(e) => tracing::warn!(
                "queue: reading the author and labels of {}: {e}",
                item.label()
            ),
        }
    }
    report.will_be_held = held;
}

/// The repo `repo_id` and the source of each of `items`' tickets, each in one query.
fn start_hold_inputs(
    conn: &Connection,
    config: &Config,
    items: &[QueueItem],
    repo_id: &str,
) -> Result<(Repo, HashMap<String, String>)> {
    let repo = RepoManager::new(conn, config).get_by_id(repo_id)?;
    let ids: Vec<&str> = items.iter().map(|i| i.ticket_id.as_str()).collect();
    Ok((repo, retry::ticket_source_types(conn, &ids)?))
}

/// [`note_start_holds`] for one added GitHub `item` of `repo`, which is shown again as it is
/// stored. Why it will be held, or `None` when it won't be or GitHub wasn't asked.
fn note_start_hold(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
    repo: &Repo,
    item: &mut QueueItem,
) -> Result<Option<String>> {
    let Some(facts) = lookup.issue_start_facts(repo, &item.ticket_source_id)? else {
        return Ok(None);
    };
    let holds = start_hold::evaluate(&facts, &config.queue.trusted_authors, None);
    if holds.is_empty() {
        return Ok(None);
    }
    store::Stores::on(conn)?.update(&item.id, Utc::now(), |stored| {
        if runkon::mapping::before_start(stored) {
            start_hold::StartHoldRecord::set_holds(&mut stored.payload.start_hold, &holds);
        }
        Ok(())
    })?;
    *item = get_item(conn, &item.id)?;
    Ok(start_hold::add_reason(&item.label(), &holds))
}

/// Refuse an `--after-release` add that can't wait for that release (#3819): an unsafe or
/// unknown version, and a base that isn't the branch of a later release, `release/<version>`:
/// `--milestone <version>` without `--base`, or `--base release/<version>`. A release is known
/// when an unfinished queue item of the repo goes into it, which is asked first, or else when
/// origin has its branch or tag (#4742). An add that would make releases wait for each other in
/// a circle is refused too. Returns the new items' base, which an anchor must share
/// ([`check_anchor_fits`]).
fn check_after_release(
    conn: &Connection,
    repo: &Repo,
    request: &AddRequest<'_>,
    after: &str,
    io: &AddIo<'_>,
) -> Result<String> {
    let refuse = |why: String| {
        Err(ConductorError::InvalidInput(format!(
            "{why}; nothing was added"
        )))
    };
    if !release_wait::version_is_safe(after) {
        return refuse(format!(
            "--after-release '{after}' can't name a release: use its version, such as 0.30.0"
        ));
    }
    let base = request.base.map(str::trim);
    let target = match (base, request.source) {
        (Some(base), _) => match release_wait::release_version(base) {
            Some(version) => version.to_string(),
            None => {
                return refuse(format!(
                    "with --after-release the base must be a release branch, \
                     release/<version>; {base} isn't one"
                ))
            }
        },
        (None, AddSource::Milestone(title)) => title.trim().to_string(),
        (None, AddSource::Tickets(_)) => {
            return refuse(
                "with --after-release, pass --milestone <version> or --base release/<version> \
                 (MCP: milestone or base) to name the release the tickets go into"
                    .to_string(),
            )
        }
    };
    if !release_wait::version_is_safe(&target) {
        return refuse(format!(
            "milestone '{target}' can't name a release branch to wait on"
        ));
    }
    if target == after {
        return refuse(format!(
            "--after-release {after} is the release the tickets go into; name the release \
             before it"
        ));
    }
    let live = store::list_live_items(conn)?;
    if let Some(circle) = release_wait::release_circle(&live, &repo.id, &target, after) {
        let next = circle.get(2).map_or(target.as_str(), String::as_str);
        return refuse(format!(
            "release {target} would wait for {after}, which waits for {next}: releases can't \
             wait for each other in a circle ({})",
            circle.join(" → ")
        ));
    }
    let known = release_wait::queue_goes_into(&live, &repo.id, after)
        || (io.release_known)(repo, after).map_err(|e| branch_probe_error(e, repo, after))?;
    if !known {
        // A `pipeline.toml` that can't be read failed in `release_known` already.
        let tag = release_wait::repo_release_tag(repo, after).unwrap_or_else(|_| {
            release_wait::release_tag(release_wait::DEFAULT_TAG_TEMPLATE, after)
        });
        return refuse(format!(
            "origin of {slug} has neither release/{after} nor tag {tag}, and no unfinished item \
             of {slug} in the queue goes into release/{after}, so release {after} is unknown; \
             check the version",
            slug = repo.slug
        ));
    }
    Ok(base
        .map(str::to_string)
        .unwrap_or_else(|| release_branch(&target)))
}

/// Refuse an `--after-release` add placed before or after an anchor that isn't a ticket of the
/// same repo and base as the new items, `base` (#4511): the items would be placed among work
/// they don't wait with.
fn check_anchor_fits(
    conn: &Connection,
    repo: &Repo,
    base: &str,
    anchor: &QueueAnchor,
    after: &str,
) -> Result<()> {
    let item = get_item(conn, &anchor.item_id)?;
    let option = anchor.placement.as_str();
    let why = if item.repo_id != repo.id {
        format!(
            "--{option} {} is a ticket of {}, and the new tickets are {}'s",
            anchor.label, item.repo_slug, repo.slug
        )
    } else if item.base_branch.trim() != base {
        format!(
            "--{option} {} is queued on {}, and the new tickets go into {base} after release \
             {after}",
            anchor.label, item.base_branch
        )
    } else {
        return Ok(());
    };
    Err(ConductorError::InvalidInput(format!(
        "{why}; place them before or after a ticket of {} on {base}; nothing was added",
        repo.slug
    )))
}

/// Refuse a `--base` that origin doesn't have (#3819): the item would fail at its start. The
/// default branch isn't asked about. `--after-release` lets a release branch not exist yet.
fn check_base_exists(repo: &Repo, base: Option<&str>, io: &AddIo<'_>) -> Result<()> {
    let Some(base) = base.map(str::trim).filter(|b| *b != repo.default_branch) else {
        return Ok(());
    };
    if (io.branch_exists)(repo, base).map_err(|e| branch_probe_error(e, repo, base))? {
        return Ok(());
    }
    Err(ConductorError::InvalidInput(format!(
        "origin of {} has no branch {base}; pass --after-release <version> (MCP: \
         after_release) to wait for a release, or create the branch first; nothing was added",
        repo.slug
    )))
}

/// A failed lookup of `what` on `repo`'s origin, saying that nothing was added.
fn branch_probe_error(error: ConductorError, repo: &Repo, what: &str) -> ConductorError {
    let ConductorError::Git(mut failure) = error else {
        return error;
    };
    failure.stderr = format!(
        "couldn't check origin for {what} in {}: {}; nothing was added",
        repo.local_path,
        failure.stderr.trim()
    );
    ConductorError::Git(failure)
}

/// Lists a milestone's open tickets on GitHub, by the milestone's title.
pub fn list_milestone_tickets(repo: &Repo, title: &str) -> Result<Vec<TicketInput>> {
    let (owner, name) = crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "{} has no GitHub remote; a milestone needs one",
            repo.slug
        ))
    })?;
    let number = crate::github::find_milestone_number(&owner, &name, title, None)?;
    crate::github::fetch_milestone_issues(&owner, &name, number, None)
}

/// [`enqueue`], with the milestone listing and the ticket fetch given by the caller, so tests run
/// without `gh`.
///
/// When tickets are given and some aren't known, the repo's tickets are synced with `fetch` once,
/// however many there are, and then all are resolved. One still unknown refuses the add
/// ([`not_found_after_sync`]). Known tickets cause no sync. The sync opens no transaction while it
/// fetches.
pub fn enqueue_listing(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    listing: &Listing<'_>,
    io: &AddIo<'_>,
) -> Result<AddReport> {
    let Listing {
        source,
        base,
        workflow,
        force,
        force_base,
        check,
        at,
        after_release,
    } = *listing;
    let AddIo {
        lookup,
        list_milestone,
        fetch,
        branch_exists: _,
        release_known: _,
    } = *io;
    // A milestone's base is chosen first, so a refusal lists and writes nothing. Waiting for a
    // release, its release branch is the base, cut once that release ships (#3819).
    let chosen = match (source, after_release) {
        (AddSource::Milestone(title), Some(after)) if base.is_none() => Some(ChosenBase {
            branch: release_branch(title.trim()),
            note: Some(format!(
                "{RELEASE_BRANCH_NOTE}, cut when release/{after} ships"
            )),
        }),
        (AddSource::Milestone(_), Some(_)) => None,
        (AddSource::Milestone(title), None) => {
            Some(milestone_base_on_origin(repo, title, base, force_base)?)
        }
        (AddSource::Tickets(_), _) => None,
    };
    let base = match &chosen {
        Some(c) => Some(c.branch.as_str()),
        None => base,
    };
    let syncer = TicketSyncer::new(conn);
    let tickets: Vec<Ticket> = match source {
        AddSource::Milestone(title) => {
            let mut inputs = list_milestone(repo, title)?;
            inputs.sort_by_key(|t| t.source_id.parse::<u64>().unwrap_or(u64::MAX));
            syncer.upsert_tickets(&repo.id, &inputs)?;
            inputs
                .iter()
                .map(|t| syncer.get_by_source_id(&repo.id, &t.source_id))
                .collect::<Result<_>>()?
        }
        AddSource::Tickets(specs) => {
            let unknown = unknown_tickets(conn, repo, specs)?;
            if unknown.is_empty() {
                specs
                    .iter()
                    .map(|s| resolve_ticket(&syncer, repo, s))
                    .collect::<Result<_>>()?
            } else {
                // Once for all of them.
                let sources = crate::tickets::sync_repo(conn, config, repo, fetch);
                let synced = RepoSyncSummary::from_sources(&repo.id, &repo.slug, &sources);
                specs
                    .iter()
                    .map(|s| match find_ticket(&syncer, repo, s)? {
                        Some(ticket) => Ok(ticket),
                        None => Err(not_found_after_sync(
                            &repo.slug,
                            s.trim(),
                            synced.error.as_deref(),
                        )),
                    })
                    .collect::<Result<_>>()?
            }
        }
    };
    // An umbrella never belongs in a milestone run. A named one is refused unless forced.
    let umbrellas = match source {
        AddSource::Milestone(_) => UmbrellaRule::Skip,
        AddSource::Tickets(_) if force => UmbrellaRule::Allow,
        AddSource::Tickets(_) => UmbrellaRule::Refuse,
    };
    let mut report = add_resolved_placed(
        conn,
        repo,
        &tickets,
        base,
        workflow,
        umbrellas,
        lookup,
        check,
        at,
        after_release,
    )?;
    report.base_note = chosen.and_then(|c| c.note);
    report.after_release = after_release.map(str::to_string);
    Ok(report)
}

/// [`milestone_base`], asking origin whether the release branch exists.
fn milestone_base_on_origin(
    repo: &Repo,
    milestone: &str,
    base: Option<&str>,
    force_base: bool,
) -> Result<ChosenBase> {
    milestone_base(repo, milestone, base, force_base, &|b| {
        crate::worktree::remote_branch_exists(std::path::Path::new(&repo.local_path), b)
            .map_err(|e| release_probe_error(e, repo, b, base))
    })
}

/// A failed release branch lookup, with what was being checked and how to add without it.
fn release_probe_error(
    error: ConductorError,
    repo: &Repo,
    release: &str,
    base: Option<&str>,
) -> ConductorError {
    let ConductorError::Git(mut failure) = error else {
        return error;
    };
    let default = &repo.default_branch;
    // The default branch is only taken unchecked with `force_base`.
    let way_out = if base.map(str::trim) == Some(default.as_str()) {
        format!("pass --force-base (MCP: force_base: true) to queue against {default} unchecked")
    } else {
        format!(
            "pass --base <branch> (MCP: base) to choose one (with --force-base, MCP: \
             force_base: true, for {default})"
        )
    };
    failure.stderr = format!(
        "couldn't check origin for {release} in {}: {}; nothing was added. To add anyway, {way_out}",
        repo.local_path,
        failure.stderr.trim()
    );
    ConductorError::Git(failure)
}

/// What an add does with a ticket that other tickets name as their umbrella.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UmbrellaRule {
    /// Report it as skipped.
    Skip,
    /// Fail the whole add, queuing nothing.
    Refuse,
    /// Queue it like any other ticket.
    Allow,
}

/// Tell in `report` which blockers of the added items aren't synced tickets, and which references
/// are probably a typo (#4324). For a caller that shows the report. A failed lookup is logged: the
/// tickets are queued already, and `queue status` shows the same.
pub fn note_unresolved_blockers(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
    report: &mut AddReport,
) {
    for item in &report.added {
        let mut found = Readiness::default();
        if let Err(e) = readiness::evaluate_unresolved(conn, config, item, lookup, &mut found) {
            tracing::warn!("blocker lookup failed for {}: {e}", item.label());
            continue;
        }
        let note = |reason: String| Skipped {
            ticket: item.label(),
            reason,
        };
        let held = found.waiting_on.iter().map(WaitingOn::describe);
        report.held_by.extend(held.map(note));
        report
            .blocker_warnings
            .extend(found.warnings.into_iter().map(note));
    }
}

/// `umbrella of #a, #b`: why an umbrella isn't queued.
fn umbrella_reason(parts: &[String]) -> String {
    format!("umbrella of {}", parts.join(", "))
}

/// Refuse those `tickets` of `repo` that are umbrellas, given the parts of each
/// ([`umbrella_parts`](crate::tickets::umbrella_parts)).
fn refuse_umbrellas(
    repo: &Repo,
    tickets: &[Ticket],
    umbrellas: &HashMap<String, Vec<String>>,
) -> Result<()> {
    let refused: Vec<String> = tickets
        .iter()
        .filter_map(|t| {
            umbrellas.get(&t.id).map(|parts| {
                format!(
                    "{}#{} is the {}; queue its parts, or pass --force (MCP: force: true) to queue it anyway",
                    repo.slug,
                    t.source_id,
                    umbrella_reason(parts)
                )
            })
        })
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(refused.join("; ")))
    }
}

/// `merged PR #n into <base>` when a PR that closes `ticket` already merged, so it isn't queued.
/// `None` for a ticket of another tracker than GitHub. A failed lookup is logged.
fn merged_reason(
    repo: &Repo,
    ticket: &Ticket,
    base: &str,
    lookup: &dyn MergeLookup,
) -> Result<Option<String>> {
    if ticket.source_type != "github" {
        return Ok(None);
    }
    let merged = lookup
        .merged_pr_into(repo, &ticket.source_id, base)
        .inspect_err(|e| {
            let label = format!("{}#{}", repo.slug, ticket.source_id);
            tracing::warn!("merged-PR check for {label} failed: {e}");
        })?;
    Ok(merged.map(|pr| format!("merged PR #{pr} into {base}")))
}

/// The part of [`enqueue`] after the tickets are known: no GitHub listing, only `lookup`.
#[allow(clippy::too_many_arguments)]
pub fn add_resolved(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base: Option<&str>,
    workflow: Option<&str>,
    umbrellas: UmbrellaRule,
    lookup: &dyn MergeLookup,
    check: bool,
) -> Result<AddReport> {
    add_resolved_placed(
        conn, repo, tickets, base, workflow, umbrellas, lookup, check, None, None,
    )
}

/// [`add_resolved`], with `at`: see [`add_items_at`]; and `after_release`, the release the new
/// items wait for (#3819).
#[allow(clippy::too_many_arguments)]
pub fn add_resolved_placed(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base: Option<&str>,
    workflow: Option<&str>,
    umbrellas: UmbrellaRule,
    lookup: &dyn MergeLookup,
    check: bool,
    at: Option<&QueuePlace>,
    after_release: Option<&str>,
) -> Result<AddReport> {
    let umbrella_map = if umbrellas == UmbrellaRule::Allow {
        HashMap::new()
    } else {
        crate::tickets::umbrella_parts(conn, repo, tickets)?
    };
    if umbrellas == UmbrellaRule::Refuse {
        refuse_umbrellas(repo, tickets, &umbrella_map)?;
    }
    let base = base.unwrap_or(&repo.default_branch);
    let workflow = workflow.unwrap_or(DEFAULT_WORKFLOW);
    let mut skipped = Vec::new();
    let mut lookup_failed = Vec::new();
    let mut to_add = Vec::new();
    for ticket in tickets {
        let label = format!("{}#{}", repo.slug, ticket.source_id);
        // Only GitHub tickets are in the map.
        if let Some(parts) = umbrella_map.get(&ticket.id) {
            skipped.push(Skipped {
                ticket: label,
                reason: umbrella_reason(parts),
            });
            continue;
        }
        // A failed lookup doesn't block the add (the item is only queued, not run), but
        // it is reported: the merged-PR check never ran for this ticket.
        match merged_reason(repo, ticket, base, lookup) {
            Ok(Some(reason)) => {
                skipped.push(Skipped {
                    ticket: label,
                    reason,
                });
                continue;
            }
            Ok(None) => {}
            Err(e) => lookup_failed.push(Skipped {
                ticket: label,
                reason: format!("merged-PR check failed: {e}"),
            }),
        }
        to_add.push(ticket.clone());
    }
    let mut report = add_items_waiting(
        conn,
        repo,
        &to_add,
        base,
        workflow,
        check,
        at,
        after_release,
    )?;
    skipped.extend(report.skipped);
    report.skipped = skipped;
    report.lookup_failed = lookup_failed;
    report.base_branch = base.to_string();
    Ok(report)
}

fn resolve_ticket(syncer: &TicketSyncer<'_>, repo: &Repo, spec: &str) -> Result<Ticket> {
    let spec = spec.trim();
    find_ticket(syncer, repo, spec)?.ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "ticket {spec} not found in {}; sync the repo's tickets first (`conductor tickets sync {}`)",
            repo.slug, repo.slug
        ))
    })
}

/// The ticket `spec` (a ULID, a source ID or `#n`) of `repo`, or `None` when the database doesn't
/// know it.
fn find_ticket(syncer: &TicketSyncer<'_>, repo: &Repo, spec: &str) -> Result<Option<Ticket>> {
    let spec = spec.trim();
    if spec.len() == 26 {
        if let Ok(t) = syncer.get_by_id(spec) {
            if t.repo_id == repo.id {
                return Ok(Some(t));
            }
        }
    }
    match syncer.get_by_source_id(&repo.id, spec.trim_start_matches('#')) {
        Ok(ticket) => Ok(Some(ticket)),
        Err(ConductorError::TicketNotFound { .. }) => Ok(None),
        Err(other) => Err(other),
    }
}

/// Those of `specs` that the database doesn't know as tickets of `repo`, trimmed, in order: the
/// ones a sync of the repo may find.
pub fn unknown_tickets(conn: &Connection, repo: &Repo, specs: &[String]) -> Result<Vec<String>> {
    let syncer = TicketSyncer::new(conn);
    let mut unknown = Vec::new();
    for spec in specs {
        if find_ticket(&syncer, repo, spec)?.is_none() {
            unknown.push(spec.trim().to_string());
        }
    }
    Ok(unknown)
}

/// The refusal of a ticket still unknown after its repo's tickets were synced just now, with the
/// sync's error when it had one. The CLI, the MCP tool and `POST /api/queue` say the same.
pub fn not_found_after_sync(
    repo_slug: &str,
    spec: &str,
    sync_error: Option<&str>,
) -> ConductorError {
    ConductorError::InvalidInput(match sync_error {
        None => format!(
            "ticket {spec} not found in {repo_slug}: its tickets were synced just now and it has \
             no open ticket {spec}; nothing was added"
        ),
        Some(error) => format!(
            "ticket {spec} not found in {repo_slug}, and syncing its tickets failed: {error}; \
             nothing was added"
        ),
    })
}

/// Look up a registered repo by slug, with its resolved default branch.
pub fn find_repo(conn: &Connection, config: &Config, slug: &str) -> Result<Repo> {
    RepoManager::new(conn, config).get_by_slug(slug)
}

/// The runner and the items, as `conductor queue status --json`, `conductor_queue_status` and
/// `GET /api/queue` return them. An absent value is `null`, never a missing key, except in the
/// item fields that say they are left out.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatus {
    /// The runner, and the queue pause in force (`runner.pause`, #4040).
    pub runner: RunnerStatus,
    /// In queue order.
    pub items: Vec<QueueStatusItem>,
    /// True while anything is still under way: an item is `running` or `merging`, its ticket
    /// check is running (`check.state` `checking`), or an `approved` one can still merge (its
    /// merge isn't held after another item, and the queue isn't paused or its pause lets merges
    /// finish). A `gated` item doesn't count: it waits for a person. A script waits for this to be false
    /// to know a paused queue has drained (#4040).
    pub in_flight: bool,
    /// The watch mode in force on this machine, its end and what it lets an agent do (#3999),
    /// before a repo's `[queue.agent]` limits it.
    pub watch_mode: watch::WatchModeStatus,
}

/// One item of [`QueueStatus`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusItem {
    pub id: String,
    pub position: i64,
    /// The repo's slug.
    pub repo: String,
    /// The ticket's number or key in its tracker.
    pub ticket: String,
    pub ticket_id: String,
    pub title: String,
    pub url: String,
    /// `parked` is the stored value for an item that failed, needs a sign-off (`sign_off` is
    /// `needed`), waits behind another one (`parked_from` is `dependency`), whose run found it
    /// already fixed (`already_fixed` is set), whose check found it not ready (`check.state` is
    /// `held`) or whose PR is held for a person to merge (`parked_from` is `merge` and
    /// `parked_reason` starts `held for a person to merge: `; nothing failed). Show it to people as failed, sign-off, waiting, already fixed, not ready or held; a failed item that is being fixed (`being_fixed` is set) shows as waiting.
    /// A `pending` item with `waiting_after` set waits for another item to merge, then retries. An
    /// `approved` item waits to prepare its PR to merge; `preparing` runs `prepare-merge` off the
    /// merge lane; `prepared` waits for its turn on the lane, then `merging`. A repo without
    /// `merge-prepared` goes from `approved` straight to `merging`. A client shows a state it
    /// doesn't know through `stage` and `display`. `closed` is an item closed as already fixed: finished, with no PR merged. An item is `gated` while its run, or a run it called,
    /// waits at a gate. Once the gate is answered (approved, or rejected with another round) the
    /// runner makes it `running` at its next poll, also when the run then waits for a free slot
    /// (`waiting_for_slot` is set).
    pub state: QueueState,
    /// Where the item is, in a closed set that every `state` maps into (#4264): `queued`,
    /// `checking`, `running`, `needs_you`, `approved`, `merging`, `done`, `failed` or
    /// `cancelled`. Adding a value is a breaking API change, so a client that knows these can
    /// place a `state` it doesn't know.
    pub stage: QueueStage,
    /// What a client shows for the item, whatever its state: a short `label`, the `detail` that
    /// `conductor queue status` prints under WAITS ON (`null` where it prints `-`), a `tone` and
    /// an `icon` token. A client maps the tone and icon to its own colors and symbols, with a
    /// fallback for a token it doesn't know.
    pub display: QueueDisplay,
    /// The item's live run, whichever phase it is in: the ticket run while `running` or `gated`
    /// (its `prepare-merge` run for a gate during prepare), the `prepare-merge` run while
    /// `preparing` and the merge run while `merging`; `null` when no run is live. A client
    /// matches a run to its item through this and `run_ids`, without knowing the phase fields.
    pub active_run_id: Option<String>,
    /// The runs the item records, oldest first: `workflow_run_id`, then `prepare_run_id` and
    /// `merge_run_id` when set.
    pub run_ids: Vec<String>,
    /// Whether the item needs a person now: its run or merge waits at a gate a person has to
    /// answer, it failed, it needs a sign-off, its run found it already fixed and a person
    /// confirms that, or its check found it not ready. False for everything else, including a gate that
    /// was answered (the item then waits for a slot or a merge), a gate conductor decides itself
    /// (`pr_checks`, `quality_gate`), an item that waits behind another one, one that waits for
    /// another to merge before it retries (`waiting_after`), one being fixed (`being_fixed`) and one
    /// whose PR is held for a person to merge (it waits for that merge).
    pub needs_person: bool,
    /// The request a person is asked to answer for the item (its open gate, or its park), as
    /// `GET /api/needs-you` reports it; `null` when there is none. A claimed request is still
    /// shown here while `needs_person` is false.
    pub person_request: Option<PersonRequest>,
    /// The one answer to what the item waits on (#3929): `{"person": …}`, the same request as
    /// `person_request`, or `{"resource": …}`, something that frees up without a person (a
    /// blocker, a merge, a free slot, the queue runner, the usage limit, or its place in line).
    /// `null` when it waits on nothing. The older `waiting_*` fields stay for older clients.
    pub wait: Option<Wait>,
    pub base_branch: String,
    pub workflow: String,
    pub workflow_run_id: Option<String>,
    pub worktree_id: Option<String>,
    pub pr_number: Option<i64>,
    pub parked_reason: Option<String>,
    /// The run that merges the item's PR: `merge-prepared`, or `verify-and-merge` in a repo
    /// without it.
    pub merge_run_id: Option<String>,
    /// The `prepare-merge` run that readied the item's PR to merge, off the merge lane (#4217);
    /// `null` in a repo without `merge-prepared`, and until the item is `preparing`.
    pub prepare_run_id: Option<String>,
    /// The status of the item's own run (#3951): its merge run (`merge_run_id`) while
    /// `merging`, its `prepare-merge` run (`prepare_run_id`) while `preparing`, else
    /// `workflow_run_id`'s, for a `running` item and for a `gated` one (whose gate may be in its
    /// `prepare-merge` run); `null` for any other state. Read from the run each time. Only the queue runner changes
    /// `state`, so the two can disagree until it runs again: a terminal `run_status`
    /// (`completed`, `failed`, `cancelled`, `stopped`) on a `running`, `merging` or `gated`
    /// item, or `running` on a `gated` item whose gate was answered, means the runner hasn't
    /// recorded what the run did yet.
    pub run_status: Option<WorkflowRunStatus>,
    /// The step at work in the item's own run (`active_run_id`) or a run below it (#4123); `null`
    /// when none is, such as at a gate or while the run waits for a place in a pool. Of several at
    /// once, one that reported progress goes first, then the latest started.
    pub running_step: Option<QueueStatusRunningStep>,
    /// The step of the item's run, or of a run below it, that takes longer than usual in its repo
    /// (#4003); the worst one when there are several, `null` when there is none. `state` and
    /// `needs_person` don't change for it.
    pub delayed_step: Option<QueueStatusDelay>,
    /// The signs that an agent step of the item's runs, or of a run below one, is stuck (#4090),
    /// such as `no_change`: no change to its worktree in `[agents] stuck_no_change_turns` turns.
    /// The first seen first; left out when there is none. A sign only warns: `state` and
    /// `needs_person` don't change for it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stuck_signs: Vec<StuckSignSeen>,
    pub sign_off: Option<SignOff>,
    pub parked_from: Option<ParkedFrom>,
    /// The parked item a `dependency` park waits on.
    pub parked_on: Option<String>,
    /// The step the runner resumes the item's run from.
    pub resume_from_step: Option<String>,
    /// What the item's run found when its plan said the ticket is already fixed (#3891): the
    /// run, the base, the fixing commit and the evidence comment. Kept once it is `closed`.
    pub already_fixed: Option<AlreadyFixed>,
    pub created_at: String,
    pub updated_at: String,
    /// What a retry of a failed item can do, the recommended option first. `null` when there is
    /// nothing to retry.
    pub retry: Option<RetryPlan>,
    /// The blockers that keep a `pending` item from starting.
    pub waiting_on: Vec<QueueStatusBlocker>,
    /// References in the ticket's text that name no issue or part, probably a typo (#4324). They
    /// don't keep the item from starting.
    pub blocker_warnings: Vec<String>,
    /// The gate where the item's run waits for a person.
    pub waiting_gate: Option<QueueStatusGate>,
    /// The merge a `ready` item is held by, or the one that a `merging` item whose gate was
    /// answered lets go first, or, for an `approved` item, the item ahead whose PR conflicts with
    /// its own: it prepares once that item has merged or is no longer ahead (#4587). The item's
    /// state tells the reasons apart.
    pub waiting_for_merge: Option<QueueStatusMerge>,
    /// The place in a pool that a `gated` item's run waits for: a free slot for its agent, or
    /// one in a pool that the repo's `[step_pools]` name (#4094). Also set for a `merging` item
    /// whose run waits for such a pool.
    pub waiting_for_slot: Option<QueueStatusSlot>,
    /// The item a `pending` item waits for after `conductor queue retry --after`, and the retry
    /// the runner applies once it merges. Also set for an item whose merge is held after
    /// another (`conductor queue hold --after`, #3933): `hold` is then true and `action` is
    /// `merge_again`, the merge that starts once the other item merges. A held item keeps its
    /// state and its ticket run goes on; it needs no person while it holds.
    pub waiting_after: Option<QueueStatusAfter>,
    /// The mark of a failed item that a person is fixing (`conductor queue fixing`). Set only
    /// while it counts: once `until` passes the item is failed again.
    pub being_fixed: Option<BeingFixed>,
    /// The check that the ticket is ready before it starts (#3872); `null` when the item isn't
    /// checked. A `parked` item whose `check.state` is `held` isn't ready: `check.questions`
    /// says why, and it needs a person (edit or comment on the ticket, or `queue approve` to
    /// start it anyway). A `pending` item whose check is `due` or `checking` doesn't start
    /// until it passes.
    pub check: Option<ItemCheck>,
    /// Every time the item was sent back to prepare its PR again, oldest first (#4351): why, with
    /// the files and the failing checks. How many there are says how often. Nobody is asked for
    /// one; after 3 in a row the item fails for a person instead, and that last one is listed too.
    /// Absent when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub send_backs: Vec<ItemSendBack>,
    /// What the item has cost so far, in US dollars (#3998): its ticket run (`workflow_run_id`),
    /// its `prepare-merge` run and its merge run, each with every run it called, the sum
    /// `conductor workflow run-stats` reports. `0` while nothing is recorded yet. Only an item
    /// that is `running`, `gated`, `approved`, `preparing`, `prepared`, `merging` or `merged`
    /// has it; it is absent for the other states.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Why a person merges the PR of a `handed_off` item (#4076): the reason of the
    /// `[[queue.finish_on_approve]]` rule it matched. Absent for any other item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handed_off: Option<String>,
    /// What a `pending` item added with `conductor queue add --after-release` waits for (#3819):
    /// the earlier release to ship, and what the runner last found of it, such as
    /// `release/0.30.0 to ship: merged, waiting for tag v0.30.0`. Absent once it shipped, and for
    /// any other item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for_release: Option<String>,
    /// The item's pipeline base needs a newer conductor than the runner's (#3819): which one to
    /// install, then `conductor queue run`. The item doesn't start until then. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_conductor: Option<String>,
    /// The milestone the ticket is in now, when it moved out of the milestone of its
    /// `release/<version>` base while queued (#3819); `none` when it has no milestone. The item
    /// still targets its base: remove and add it again if the move was meant. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone_mismatch: Option<String>,
    /// Why the queue doesn't start the ticket yet (#4600), the label's first: `needs_triage` (it
    /// has the label `needs-triage`; taking it off ends the hold at the runner's next read) or
    /// `untrusted_author` (`author` and GitHub's `author_association`, both `null` when the
    /// author couldn't be read, and `changed_since_approval`, true when a person had approved the
    /// ticket and its title or body changed after that; a person's `conductor queue approve` ends
    /// it). While it has any, the item is `parked` as `not-ready` and needs a person. Empty when
    /// nothing holds it, and for an item that started.
    pub start_holds: Vec<start_hold::TicketHold>,
    /// Whether an agent is handling the item's request (`person_request`), and until when
    /// (#4473): `in_agent_hands`, `until`, `left_by_agent` and `reason`. Only `queue status
    /// --json` and `conductor_queue_status` set it, for an item with a request; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub agent_handling: Option<watch::AgentHandling>,
    /// Whether an agent may answer the item's request now, and why not (#4514): `allowed`,
    /// `kinds` and `reason`. A waiting gate is checked as its answer (the same value is in
    /// `waiting_gate.agent_may`), a sign-off as `queue approve`, a held check as `queue recheck`,
    /// and a failed or already-fixed item as `queue retry`. It is the check that refuses an
    /// agent's call, under the watch mode in force at the time of the call and the repo's
    /// `[queue.agent]`; `reason` is `null` when allowed, else the refusal's text. Only `queue
    /// status --json` and `conductor_queue_status` set it (each item of `queue wait --json` has
    /// it too); absent otherwise, and from `GET /api/queue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub agent_may: Option<watch::AgentMay>,
}

/// The item a `retry --after` waits for, or that an item's merge is held after (`queue hold
/// --after`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusAfter {
    /// The queue item waited for.
    pub item_id: String,
    pub repo: String,
    pub ticket: String,
    /// Its state; `null` once it left the queue (the waiting item is then failed again at the
    /// runner's next poll).
    pub state: Option<QueueState>,
    /// The retry applied once it merges: `start_over`, `resume` or `merge_again`. For a hold
    /// (`hold` is true) it is always `merge_again`: the item's merge starts once it is approved.
    pub action: RetryAction,
    /// The step `resume` resumes from.
    pub from_step: Option<String>,
    /// True for a merge hold (`conductor queue hold --after`, #3933), false for a retry that
    /// waits. A hold only keeps the item's merge from starting; if the other item fails, needs a
    /// person or leaves the queue, the held item parks as a failed merge once it is approved.
    pub hold: bool,
}

/// An issue an item waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusBlocker {
    /// The repo's slug. For a blocker that isn't a synced ticket, `owner/name`, or empty when
    /// GitHub doesn't say which issue it is.
    pub repo: String,
    pub ticket: String,
    /// `null` for a blocker that isn't a synced ticket: its repo isn't registered, or it was
    /// never synced (#4324). `conductor queue approve` starts the item without it.
    pub ticket_id: Option<String>,
    pub title: String,
    /// The branch a PR for the blocker has to merge into. Empty when its repo isn't registered.
    pub base_branch: String,
    /// `not_merged`, or `lookup_failed: <message>` when GitHub couldn't be asked. For a blocker
    /// that isn't a synced ticket also its state in words, such as `o/r#1 is open; that repo
    /// isn't registered`.
    pub reason: String,
    /// Where the dependency came from: `declared`, `github_relation` or `github_body`.
    pub origin: String,
}

/// A gate that waits for a person, also in `queue wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusGate {
    /// The run that owns the gate (a child's, maybe): the one to answer.
    pub run_id: String,
    /// The gate's step, which an answer has to name.
    pub step_id: String,
    pub step_name: String,
    pub gate_type: String,
    pub prompt: Option<String>,
    pub waiting_since: Option<String>,
    /// Whether an agent may answer the gate now, and why not (#4514): see the item's
    /// `agent_may`. Absent where the item's is.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub agent_may: Option<watch::AgentMay>,
}

/// The merge an item waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusMerge {
    pub repo: String,
    pub ticket: String,
    pub base_branch: String,
    /// `approved`, `preparing`, `prepared` or `merging`. For an `approved` item that waits, it is
    /// the state of the conflicting item ahead of it (#4587).
    pub state: QueueState,
    pub pr_number: Option<i64>,
}

/// A run that waits for a place in a pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusSlot {
    /// The run that waits (a child's, maybe).
    pub run_id: String,
    /// The gate in `answered_gate` when there is one, else the step in `step`.
    pub step_name: String,
    /// When that gate was answered, or when the wait began.
    pub answered_at: String,
    /// The pool: `agent` for a free `[queue] max_concurrent` slot, or the one that the repo's
    /// `[step_pools]` name for the step.
    pub pool: String,
    /// The step that waits for the place.
    pub step: String,
    /// The gate a person answered, when the run has done nothing since. `null` when the run
    /// waits with no gate involved.
    pub answered_gate: Option<String>,
}

/// The step that an item's run is at (#4123).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusRunningStep {
    /// The run that has the step (a child's, maybe).
    pub run_id: String,
    /// That run's workflow.
    pub workflow: String,
    pub step_id: String,
    pub step_name: String,
    /// `script`, or `actor` or `reviewer` for an agent.
    pub role: String,
    pub started_at: String,
    /// What a script says it is doing, such as `UI tests`, 43 of 74. `null` for an agent, and for
    /// a script that reports nothing. For display only.
    pub progress: Option<StepProgress>,
    /// When a script last printed something; `null` for an agent.
    pub last_output_at: Option<String>,
    /// What the script says it waits for (#4616): a `person`, with the `message` of what to do,
    /// or `quiet`, with what it waits for and the `until` it expects, if it knows. `since_at` is
    /// when the wait started. `null` when it doesn't wait, and for an agent. A client must accept
    /// a `kind` it doesn't know.
    pub script_wait: Option<ScriptWait>,
}

/// A running step that is past its limit, also in `queue wait` (#4003). Time the step waited for
/// a place in a pool, a usage limit or a person doesn't count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusDelay {
    /// `slow` is past its limit. `stalled` is a step that has also made no progress for
    /// `[queue] stall_floor_minutes`: an agent without an event or a line in its log, or a script
    /// that reported progress and no new progress since, whatever it printed. A script that never
    /// reported progress is only ever `slow`, and so is one that waits quietly before its `until`.
    /// One that waits for a person is not delayed while it waits (#4616).
    pub level: DelayLevel,
    /// The run that has the step (a child's, maybe).
    pub run_id: String,
    /// That run's workflow.
    pub workflow: String,
    pub step_id: String,
    pub step_name: String,
    pub started_at: String,
    /// The step's time so far, without its waits.
    pub elapsed_secs: i64,
    /// The time from which it counts as slow.
    pub limit_secs: i64,
    /// Where the limit comes from: the step's recent runs in the same repo (`repo`) or in all
    /// repos (`all_repos`), or the fixed `default` when there are too few.
    pub limit_source: LimitSource,
    /// The 95th percentile of those runs; `null` for the default.
    pub p95_secs: Option<i64>,
    /// How many runs `limit_source` had; for the default, the too few in all repos.
    pub samples: usize,
    /// When the step last made progress: an agent's event or a line in its log, or the last
    /// progress of a script that reported progress, not before the `until` of a quiet wait that
    /// passed. `null` for any other script.
    pub last_change_at: Option<String>,
    /// How long ago that was, leaving out time the machine slept just before now.
    pub last_change_secs: Option<i64>,
    /// All of it in words, such as `implement 41 min, limit 36.4 min (p95 18.2 × 2 from 46 alpha
    /// runs)`.
    pub description: String,
}

impl QueueStatus {
    /// Every entry given, finished or not: a caller that hides some leaves them out first.
    pub fn new(entries: &[StatusEntry], runner: &RunnerStatus) -> Self {
        // An item whose run is paused (#3911) is idle: nothing of it goes on until a person
        // resumes the run, so `finish.sh` and the release run don't wait for it.
        let in_flight = entries
            .iter()
            .any(|e| item_wait::under_way_entry(e, runner.pause.as_ref()));
        QueueStatus {
            runner: runner.clone(),
            items: entries.iter().map(QueueStatusItem::from).collect(),
            in_flight,
            watch_mode: watch::WatchModeStatus::off(),
        }
    }

    /// With `watch_mode` as the mode in force.
    pub fn with_watch_mode(mut self, watch_mode: watch::WatchModeStatus) -> Self {
        self.watch_mode = watch_mode;
        self
    }

    /// With the handling of each item's request, by item ID (#4473). An item that has a request
    /// and isn't in `handling` is left without one.
    pub fn with_agent_handling(
        mut self,
        handling: &std::collections::HashMap<String, watch::AgentHandling>,
    ) -> Self {
        for item in &mut self.items {
            item.set_agent_handling(handling);
        }
        self
    }

    /// With whether an agent may answer each item's request now, by item ID (#4514): on the item,
    /// and on its waiting gate too.
    pub fn with_agent_may(
        mut self,
        agent_may: &std::collections::HashMap<String, watch::AgentMay>,
    ) -> Self {
        for item in &mut self.items {
            item.set_agent_may(agent_may);
        }
        self
    }
}

impl QueueStatusItem {
    /// Set the handling of the item's request from `handling`, by item ID (#4473), as
    /// [`QueueStatus::with_agent_handling`] does for each item: left unset without a request.
    pub(crate) fn set_agent_handling(&mut self, handling: &HashMap<String, watch::AgentHandling>) {
        if self.person_request.is_some() {
            self.agent_handling = handling.get(&self.id).cloned();
        }
    }

    /// Set whether an agent may answer the item's request from `agent_may`, by item ID (#4514),
    /// on the item and its waiting gate, as [`QueueStatus::with_agent_may`] does for each item.
    pub(crate) fn set_agent_may(&mut self, agent_may: &HashMap<String, watch::AgentMay>) {
        self.agent_may = agent_may.get(&self.id).cloned();
        if let Some(gate) = &mut self.waiting_gate {
            gate.agent_may = self.agent_may.clone();
        }
    }
}

// Each conversion destructures its source with no `..`, so a field added to a core struct
// doesn't compile until it is put in the JSON or ignored here by name.

impl From<&StatusEntry> for QueueStatusItem {
    fn from(e: &StatusEntry) -> Self {
        let needs_person = e.needs_person();
        let StatusEntry {
            item,
            waiting_on,
            blocker_warnings,
            waiting_gate,
            waiting_for_merge,
            waiting_for_slot,
            retry,
            waiting_after,
            person_request,
            wait,
            run_status,
            delayed_step,
            stuck_signs,
            running_step,
            // Shown in `display.detail`.
            waiting_external: _,
            cost_usd,
            waiting_for_release,
            needs_conductor,
        } = e;
        let being_fixed = e.item.being_fixed_now().cloned();
        let stage = display::stage(e);
        let shown = display::display(e);
        let active_run_id = e.item.own_run_id().map(str::to_string);
        let run_ids = e.item.run_ids();
        let QueueItem {
            id,
            repo_id: _,
            repo_slug,
            ticket_id,
            ticket_source_id,
            ticket_title,
            ticket_url,
            base_branch,
            workflow,
            position,
            state,
            workflow_run_id,
            worktree_id,
            pr_number,
            parked_reason,
            created_at,
            updated_at,
            merge_run_id,
            prepare_run_id,
            sign_off,
            parked_from,
            parked_on,
            resume_from_step,
            already_fixed,
            // Shown as `waiting_after`, which names the item, and `being_fixed`, while it counts.
            after: _,
            being_fixed: _,
            check,
            // Shown as `waiting_after` with `hold: true`. A hold that ended parks the item.
            hold: _,
            hold_ended: _,
            // Shown as the `transient_retry` wait, with its time.
            transient_retry_at: _,
            // Consumed by the next launch; the retry options say whether a note can be fixed.
            fix_from_note: _,
            // Shown as the `base_conflict` wait, with its files.
            base_conflict: _,
            send_backs,
            // Left out of `waiting_on` already.
            done_blockers: _,
            handed_off,
            // Shown as `waiting_for_release` while it waits.
            after_release: _,
            milestone_mismatch,
            // Shown as the `use_finished_run` retry option.
            finished_run: _,
            start_holds,
        } = item.clone();
        QueueStatusItem {
            id,
            position,
            repo: repo_slug,
            ticket: ticket_source_id,
            ticket_id,
            title: ticket_title,
            url: ticket_url,
            state,
            stage,
            display: shown,
            active_run_id,
            run_ids,
            needs_person,
            person_request: person_request.clone(),
            wait: wait.clone(),
            base_branch,
            workflow,
            workflow_run_id,
            worktree_id,
            pr_number,
            parked_reason,
            merge_run_id,
            prepare_run_id,
            run_status: run_status.clone(),
            running_step: running_step.as_ref().map(QueueStatusRunningStep::from),
            delayed_step: delayed_step.as_ref().map(QueueStatusDelay::from),
            stuck_signs: stuck_signs.clone(),
            sign_off,
            parked_from,
            parked_on,
            resume_from_step,
            already_fixed,
            created_at,
            updated_at,
            retry: retry.clone(),
            waiting_on: waiting_on.iter().map(QueueStatusBlocker::from).collect(),
            blocker_warnings: blocker_warnings.clone(),
            waiting_gate: waiting_gate.as_ref().map(QueueStatusGate::from),
            waiting_for_merge: waiting_for_merge.as_ref().map(QueueStatusMerge::from),
            waiting_for_slot: waiting_for_slot.as_ref().map(QueueStatusSlot::from),
            waiting_after: waiting_after.clone(),
            being_fixed,
            check,
            send_backs,
            cost_usd: *cost_usd,
            handed_off,
            waiting_for_release: waiting_for_release.clone(),
            needs_conductor: needs_conductor.clone(),
            milestone_mismatch,
            start_holds,
            agent_handling: None,
            agent_may: None,
        }
    }
}

impl From<&WaitingOn> for QueueStatusBlocker {
    fn from(w: &WaitingOn) -> Self {
        let WaitingOn {
            ticket_id,
            repo_slug,
            source_id,
            title,
            base_branch,
            reason,
            origin,
        } = w.clone();
        QueueStatusBlocker {
            repo: repo_slug,
            ticket: source_id,
            ticket_id,
            title,
            base_branch,
            reason,
            origin,
        }
    }
}

impl From<&WaitGateSummary> for QueueStatusGate {
    fn from(g: &WaitGateSummary) -> Self {
        let WaitGateSummary {
            run_id,
            workflow_name: _,
            step_id,
            step_name,
            gate_type,
            prompt,
            timeout: _,
            options: _,
            plan_path: _,
            context: _,
            waiting_since,
        } = g.clone();
        QueueStatusGate {
            run_id,
            step_id,
            step_name,
            gate_type,
            prompt,
            waiting_since,
            agent_may: None,
        }
    }
}

impl From<&WaitingForMerge> for QueueStatusMerge {
    fn from(m: &WaitingForMerge) -> Self {
        let WaitingForMerge {
            item_id: _,
            repo_slug,
            source_id,
            base_branch,
            state,
            pr_number,
            answered_step: _,
        } = m.clone();
        QueueStatusMerge {
            repo: repo_slug,
            ticket: source_id,
            base_branch,
            state,
            pr_number,
        }
    }
}

impl From<&WaitingForSlot> for QueueStatusSlot {
    fn from(s: &WaitingForSlot) -> Self {
        let WaitingForSlot {
            run_id,
            step_name,
            answered_at,
            pool,
            step,
            answered_gate,
        } = s.clone();
        QueueStatusSlot {
            run_id,
            step_name,
            answered_at,
            pool,
            step,
            answered_gate,
        }
    }
}

impl From<&RunningStep> for QueueStatusRunningStep {
    fn from(s: &RunningStep) -> Self {
        let RunningStep {
            id,
            run_id,
            workflow,
            repo: _,
            name,
            role,
            started_at,
            child_run_id: _,
            progress,
            last_output_at,
            progress_at: _,
            script_wait,
        } = s.clone();
        QueueStatusRunningStep {
            run_id,
            workflow,
            step_id: id,
            step_name: name,
            role,
            started_at,
            progress,
            last_output_at,
            script_wait,
        }
    }
}

impl From<&StepDelay> for QueueStatusDelay {
    fn from(d: &StepDelay) -> Self {
        let description = d.describe();
        let StepDelay {
            level,
            run_id,
            workflow,
            step_id,
            step_name,
            started_at,
            elapsed_ms,
            limit,
            last_change,
        } = d.clone();
        QueueStatusDelay {
            level,
            run_id,
            workflow,
            step_id,
            step_name,
            started_at,
            elapsed_secs: elapsed_ms / 1000,
            limit_secs: limit.limit_ms / 1000,
            limit_source: limit.source,
            p95_secs: limit.p95_ms.map(|ms| ms / 1000),
            samples: limit.samples,
            last_change_at: last_change.map(|c| c.at.to_rfc3339()),
            last_change_secs: last_change.map(|c| c.age_ms / 1000),
            description,
        }
    }
}

/// [`QueueStatus`] as JSON, for `conductor queue status --json` and `conductor_queue_status`.
/// `GET /api/queue` serializes the same type.
pub fn status_json(entries: &[StatusEntry], runner: &RunnerStatus) -> Value {
    status_json_with(
        entries,
        runner,
        &watch::WatchModeStatus::off(),
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
    )
}

/// [`status_json`] with `watch_mode` as the mode in force (#3999), the handling of each item's
/// request by item ID (#4473), and whether an agent may answer it by item ID (#4514): what
/// `queue status --json` and `conductor_queue_status` print.
pub fn status_json_with(
    entries: &[StatusEntry],
    runner: &RunnerStatus,
    watch_mode: &watch::WatchModeStatus,
    handling: &std::collections::HashMap<String, watch::AgentHandling>,
    agent_may: &std::collections::HashMap<String, watch::AgentMay>,
) -> Value {
    serde_json::to_value(
        QueueStatus::new(entries, runner)
            .with_watch_mode(watch_mode.clone())
            .with_agent_handling(handling)
            .with_agent_may(agent_may),
    )
    .expect("QueueStatus has only string keys")
}

/// Whether an agent may answer the request of each of `entries` at `now`, by item ID (#4514), or
/// an empty map when that can't be read (logged).
pub fn agent_may_of_entries(
    conn: &Connection,
    config: &Config,
    entries: &[StatusEntry],
    now: chrono::DateTime<chrono::Utc>,
) -> std::collections::HashMap<String, watch::AgentMay> {
    let items: Vec<(&QueueItem, Option<&WaitGateSummary>)> = entries
        .iter()
        .map(|e| (&e.item, e.waiting_gate.as_ref()))
        .collect();
    watch::agent_may_by_item_or_empty(conn, config, now, &items)
}
