//! The machine-wide milestone queue (#3494, part 1 of #3146).
//!
//! `queue_items` records which tickets are queued, in what order, against which base branch
//! and with which workflow. This module holds the records and the commands over them (add,
//! list, remove, move) and the readiness rule ([`readiness`]) that the commands and the
//! runner ([`runner`], #3495) share. The runner is the one thing that starts a workflow from
//! a queue item and moves the item along as its run does. Once the run's PR is approved the
//! same runner merges it (#3496): one `verify-and-merge` run at a time, and a person's
//! sign-off ([`approve_item`]) resumes an item parked on a COMMENT review.
//!
//! A ticket run that found its ticket already fixed parks the item as already fixed
//! ([`already_fixed`], #3891); closing it as fixed makes it `closed`, which counts as done.
//!
//! A failure parks the item instead of ending it (#3497): [`parking`] parks every queued item
//! downstream of a parked one, and [`retry`] re-queues a parked item (resuming its run
//! from a step, or starting over) and lets the dependents go back to `pending`.
//!
//! `parked` is the stored state and the JSON value. People read "failed", "sign-off",
//! "waiting", "already-fixed", "not-ready" or "held" instead ([`parking::park_kind`], #3848,
//! #3891, #3920).
//!
//! An item takes a `max_concurrent` slot by becoming `running` ([`slots`], #3801). A run that
//! waits at a gate gives its slot up, and once a person answers it waits for a free one. A merge
//! does the same with the merge lane ([`lane`], #3855).
//!
//! A person who already decided what to do about a failed item records it (#3877): `queue retry
//! --after` makes it wait for another item to merge and then retries it, and `queue fixing`
//! marks it as being fixed for a few hours ([`after`]). Neither needs a person while it waits.
//!
//! `queue hold <ticket> --after <other>` holds an unfinished item's merge until another item is
//! done ([`hold`], #3933). Its ticket run goes on; only the start of its merge waits.
//!
//! Before the runner starts new tickets it checks that each one is ready ([`check`], #3872): a
//! ticket that isn't is parked as not ready with its questions, until it changes or a person
//! starts it anyway ([`approve_item`]).
//!
//! After a merge into a base, the other `approved` items on that base get the new base merged
//! in and built before their turn ([`base_check`], #3934), and one that conflicts or no longer
//! builds is parked. Which items wait for which checks is generic lane logic ([`follow_up`]),
//! kept apart from conductor's check (git, `verify.toml`'s build, the push).
//!
//! `conductor queue pause` holds the queue without stopping its runner ([`pause`], #4040): runs
//! in flight go on and are recorded, but nothing new starts until `conductor queue resume`.
//!
//! [`wait`] blocks until an item needs a person or nothing is left to run (#3794). It only
//! reads.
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
use serde::Serialize;
use serde_json::Value;

use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{Ticket, TicketSyncer};
use crate::waits::{PersonRequest, Wait};
use crate::workflow::manager::takeover::failed_by_dead_engine;
use crate::workflow::{WaitGateSummary, WorkflowRunStatus};

pub mod after;
pub mod already_fixed;
pub mod base_check;
pub mod check;
pub mod follow_up;
pub mod hold;
pub mod item_wait;
pub(crate) mod lane;
pub mod parking;
pub mod pause;
pub mod person;
pub mod readiness;
pub mod retry;
pub mod run_wait;
pub mod runner;
pub mod slots;
pub mod wait;

#[cfg(test)]
mod runner_tests;
#[cfg(test)]
mod tests;

pub use after::{
    clear_fixing, mark_fixing, BeingFixed, RetryAfter, FIXING_DEFAULT_HOURS, FIXING_MAX_HOURS,
    FIXING_NOTE_MAX_CHARS,
};
pub use already_fixed::AlreadyFixed;
pub use check::{CheckState, ItemCheck, Verdict, CHECK_WORKFLOW};
pub use hold::{clear_hold, hold_item, HoldOutcome, ItemHold};
pub use item_wait::QueueItemSource;
pub use parking::{hold_reason, park_kind, park_kind_at, ParkKind, MERGE_HOLD_PREFIX};
pub use pause::{
    pause_queue, read_pause, read_pause_at, resume_queue, PauseRequest, QueuePause,
    PAUSE_REASON_MAX_CHARS,
};
pub use person::{
    needs_person, needs_person_reason, person_request, recommended_command, NeedsPerson,
};
pub use readiness::{
    evaluate, refresh, run_lag, snapshot, GhMergeLookup, MergeLookup, Readiness, StatusEntry,
    WaitingForMerge, WaitingOn,
};
pub use retry::{
    retry_item, retry_item_after, retry_item_by_id, retry_plan, GhIssueCloser, IssueCloser,
    RetryAction, RetryOption, RetryOutcome, RetryPlan, RetryRefusal, RetryRefusalReason,
    RetryRequest,
};
pub use run_wait::{run_wait_for, RunWaits};
pub use runner::RunnerStatus;
pub use slots::{answer_gate, AfterAnswer, AnsweredGate, GateAnswer, WaitingForSlot};
pub use wait::{
    format_queue_wait, format_queue_wait_progress, wait_for_queue, wait_json, QueueWaitCause,
    QueueWaitItem, QueueWaitOptions, QueueWaitOutcome, QueueWaitProgress, QueueWaitSummary,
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
    Approved,
    Merging,
    Merged,
    /// Closed as already fixed (#3891): finished, with no PR merged. Counts as done for the
    /// items that wait on it, as `merged` does.
    Closed,
    Parked,
    Failed,
    Cancelled,
}

impl QueueState {
    pub const ALL: [QueueState; 11] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Merging,
        QueueState::Merged,
        QueueState::Closed,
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
            QueueState::Merging => "merging",
            QueueState::Merged => "merged",
            QueueState::Closed => "closed",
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
            QueueState::Running | QueueState::Gated | QueueState::Approved | QueueState::Merging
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
    /// items by default. A parked or failed item isn't finished, because it needs a person.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            QueueState::Merged | QueueState::Closed | QueueState::Cancelled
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

/// A row of `queue_items`, joined with the repo slug and the ticket's identifying fields.
#[derive(Debug, Clone, Serialize)]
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
    /// The `verify-and-merge` run for the item's PR (the merge lane, #3496).
    pub merge_run_id: Option<String>,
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
}

impl QueueItem {
    /// Whether its merge may start as far as holds go ([`hold::may_finish`], #3933).
    pub fn may_finish(&self) -> bool {
        hold::may_finish(self.hold.is_some(), self.hold_ended.is_some())
    }

    /// The item's being-fixed mark, when it still counts: the item is failed and the mark
    /// hasn't run out.
    pub fn being_fixed_now(&self) -> Option<&BeingFixed> {
        self.being_fixed
            .as_ref()
            .filter(|_| park_kind(self) == Some(ParkKind::BeingFixed))
    }

    /// `<repo-slug>#<source-id>`, the form `resolve_item` accepts.
    pub fn label(&self) -> String {
        format!("{}#{}", self.repo_slug, self.ticket_source_id)
    }

    /// The state in the word people read: `parked` shows as `failed`, `sign-off`, `waiting`,
    /// `held`, ...
    pub fn shown_state(&self) -> &'static str {
        match park_kind(self) {
            Some(kind) => kind.as_str(),
            None => self.state.as_str(),
        }
    }
}

const ITEM_SELECT: &str = "SELECT q.id, q.repo_id, r.slug AS repo_slug, q.ticket_id, \
     t.source_id AS ticket_source_id, t.title AS ticket_title, t.url AS ticket_url, \
     q.base_branch, q.workflow, q.position, q.state, q.workflow_run_id, q.worktree_id, \
     q.pr_number, q.parked_reason, q.created_at, q.updated_at, q.merge_run_id, q.sign_off, \
     q.parked_from, q.parked_on, q.resume_from_step, q.already_fixed, q.after_item_id, \
     q.after_ticket_id, q.after_action, q.fixing_note, q.fixing_since, q.fixing_until, \
     q.check_state, q.check_run_id, q.check_note, q.check_fingerprint, \
     q.hold_item_id, q.hold_ticket_id, q.hold_ended, \
     tc.verdict AS check_verdict, tc.questions AS check_questions, \
     tc.checked_at AS check_checked_at \
     FROM queue_items q \
     JOIN repos r ON r.id = q.repo_id \
     JOIN tickets t ON t.id = q.ticket_id \
     LEFT JOIN ticket_checks tc ON tc.ticket_id = q.ticket_id";

fn row_to_item(row: &rusqlite::Row) -> rusqlite::Result<QueueItem> {
    Ok(QueueItem {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        repo_slug: row.get("repo_slug")?,
        ticket_id: row.get("ticket_id")?,
        ticket_source_id: row.get("ticket_source_id")?,
        ticket_title: row.get("ticket_title")?,
        ticket_url: row.get("ticket_url")?,
        base_branch: row.get("base_branch")?,
        workflow: row.get("workflow")?,
        position: row.get("position")?,
        state: row.get("state")?,
        workflow_run_id: row.get("workflow_run_id")?,
        worktree_id: row.get("worktree_id")?,
        pr_number: row.get("pr_number")?,
        parked_reason: row.get("parked_reason")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        merge_run_id: row.get("merge_run_id")?,
        sign_off: row.get("sign_off")?,
        parked_from: row.get("parked_from")?,
        parked_on: row.get("parked_on")?,
        resume_from_step: row.get("resume_from_step")?,
        already_fixed: parse_already_fixed(row.get("id")?, row.get("already_fixed")?),
        after: after::parse_after(
            row.get("id")?,
            row.get("after_item_id")?,
            row.get("after_ticket_id")?,
            row.get("after_action")?,
        ),
        being_fixed: after::parse_being_fixed(
            row.get("fixing_note")?,
            row.get("fixing_since")?,
            row.get("fixing_until")?,
        ),
        check: check::item_check(row)?,
        hold: hold::parse_hold(row.get("hold_item_id")?, row.get("hold_ticket_id")?),
        hold_ended: row.get("hold_ended")?,
    })
}

/// Whether the runner still has something to do for `item` at `now`: its state is left to run
/// ([`QueueState::is_left_to_run`]), or it is being fixed (#3877). `queue.empty` and `queue
/// wait`'s `nothing_to_run` wait for both, so a fix under way doesn't end them.
pub fn item_left_to_run(item: &QueueItem, now: chrono::DateTime<Utc>) -> bool {
    item.state.is_left_to_run() || park_kind_at(item, now) == Some(ParkKind::BeingFixed)
}

/// The `already_fixed` column; JSON that doesn't parse is logged and read as `None`.
fn parse_already_fixed(id: String, json: Option<String>) -> Option<AlreadyFixed> {
    let json = json?;
    serde_json::from_str(&json)
        .map_err(|e| tracing::warn!("queue item {id}: unreadable already_fixed {json:?}: {e}"))
        .ok()
}

/// Every queue item, in queue order.
pub fn list_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    query_collect(
        conn,
        &format!("{ITEM_SELECT} ORDER BY q.position, q.id"),
        [],
        row_to_item,
    )
}

/// The items that aren't finished, in queue order: the live queue, bounded by what is in flight
/// and not by the history.
pub(crate) fn list_live_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    query_collect(
        conn,
        &format!(
            "{ITEM_SELECT} WHERE {} ORDER BY q.position, q.id",
            crate::waits::live_queue_item_sql("q")
        ),
        [],
        row_to_item,
    )
}

/// One queue item by its id.
pub fn get_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    find_item(conn, item_id)?
        .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {item_id} not found")))
}

/// [`get_item`], with `None` for an unknown id.
pub(crate) fn find_item(conn: &Connection, item_id: &str) -> Result<Option<QueueItem>> {
    Ok(conn
        .query_row(
            &format!("{ITEM_SELECT} WHERE q.id = :id"),
            named_params! { ":id": item_id },
            row_to_item,
        )
        .optional()?)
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

/// The ticket's live (non-cancelled) queue item. The one place that decides which item counts
/// as the ticket's own.
pub(crate) fn live_item_for_ticket(conn: &Connection, ticket_id: &str) -> Result<Option<LiveItem>> {
    Ok(conn
        .query_row(
            "SELECT base_branch, state, pr_number, worktree_id FROM queue_items \
             WHERE ticket_id = :t AND state != 'cancelled'",
            named_params! { ":t": ticket_id },
            |r| {
                Ok(LiveItem {
                    base_branch: r.get(0)?,
                    state: r.get(1)?,
                    pr_number: r.get(2)?,
                    worktree_id: r.get(3)?,
                })
            },
        )
        .optional()?)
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
}

/// Where a placed add put its items: `before` or `after` the queue item `anchor`
/// (`<repo>#<n>`), or `first` / `last`, which have no anchor (#4036).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddPlacement {
    pub placement: Placement,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

/// Append `tickets` (all in `repo`) to the queue as `pending` items.
///
/// A ticket that already has a non-cancelled item is skipped as `already queued`. Everything
/// else is inserted at the end, in the order given, in one transaction. Deciding that a
/// ticket's PR already merged needs GitHub, so [`enqueue`] filters those out first. The items
/// aren't checked before they start; [`add_items_checked`] checks them.
pub fn add_items(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
) -> Result<AddReport> {
    add_items_checked(conn, repo, tickets, base_branch, workflow, false)
}

/// [`add_items`], with `check`: the runner checks each new item's ticket is ready before it
/// starts it (#3872), unless the ticket already has a worktree or a PR.
pub fn add_items_checked(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
) -> Result<AddReport> {
    add_items_placed(conn, repo, tickets, base_branch, workflow, check, None)
}

/// [`add_items_checked`], with `at`: the new items go, as one block in the order given,
/// directly before or after the anchor instead of at the end. The move happens in the add's
/// transaction, so an anchor that is no longer queued fails the add and adds nothing.
pub fn add_items_placed(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
    at: Option<&QueueAnchor>,
) -> Result<AddReport> {
    let at = at.cloned().map(QueuePlace::Anchor);
    add_items_at(
        conn,
        repo,
        tickets,
        base_branch,
        workflow,
        check,
        at.as_ref(),
    )
}

/// [`add_items_checked`], with `at`: the new items go, as one block in the order given, where
/// `at` says ([`QueuePlace`]) instead of at the end. The move happens in the add's
/// transaction, so an anchor that is no longer queued fails the add and adds nothing. A
/// placement is reported in [`AddReport::placed`], `last` included, though the end is where
/// an add puts its items anyway.
pub fn add_items_at(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
    at: Option<&QueuePlace>,
) -> Result<AddReport> {
    let tx = conn.unchecked_transaction()?;
    let mut report = AddReport::default();
    let mut next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items",
        [],
        |r| r.get(0),
    )?;
    let now = Utc::now().to_rfc3339();
    let mut new_ids = Vec::new();
    for ticket in tickets {
        if live_item_for_ticket(&tx, &ticket.id)?.is_some() {
            report.skipped.push(Skipped {
                ticket: format!("{}#{}", repo.slug, ticket.source_id),
                reason: "already queued".into(),
            });
            continue;
        }
        let id = crate::new_id();
        let check_state = check::initial_state(&tx, &ticket.id, check)?;
        tx.execute(
            "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, workflow, position, \
             state, check_state, created_at, updated_at) \
             VALUES (:id, :repo, :ticket, :base, :wf, :pos, 'pending', :check, :now, :now)",
            named_params! {
                ":id": id, ":repo": repo.id, ":ticket": ticket.id, ":base": base_branch,
                ":wf": workflow, ":pos": next, ":check": check_state, ":now": now,
            },
        )?;
        next += 1;
        new_ids.push(id);
    }
    if let (Some(at), false) = (at, new_ids.is_empty()) {
        reorder_block(&tx, &new_ids, at.target())?;
        report.placed = Some(AddPlacement {
            placement: at.placement(),
            anchor: at.anchor_label().map(str::to_string),
        });
    }
    tx.commit()?;
    for id in new_ids {
        let item = get_item(conn, &id)?;
        if item.check_state() == Some(CheckState::Due) {
            report.checking.push(item.label());
        }
        report.added.push(item);
    }
    Ok(report)
}

/// Delete a queue item. Refused while a run, gate or merge is in flight for it: cancel the
/// run first. An item whose own run has ended (cancelled, completed, stopped, or failed with
/// no resume coming; a run whose engine died is resumed by the runner, so it hasn't) is removed whatever its stored state, even with the runner stopped and
/// before it notices (#3952). The delete re-checks the item in the same transaction, so an
/// item a live runner starts meanwhile is kept and the call fails. Returns the removed item.
pub fn remove_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    let tx = crate::db::immediate(conn)?;
    let item = get_item(&tx, item_id)?;
    let removed = delete_unless_active(&tx, &item)?;
    tx.commit()?;
    Ok(removed)
}

/// Remove the items `specs` name (see [`resolve_item`]). Every spec is resolved and checked,
/// and the items are deleted, in one transaction, so a typo, an in-flight item or an item a
/// runner starts meanwhile fails the call and removes nothing. An item whose own run has
/// ended is removed whatever its stored state (see [`remove_item`]). A spec naming an item
/// another spec already named is ignored.
pub fn remove_items(conn: &Connection, specs: &[String]) -> Result<Vec<QueueItem>> {
    let tx = crate::db::immediate(conn)?;
    let mut items: Vec<QueueItem> = Vec::new();
    for spec in specs {
        let item = resolve_item(&tx, spec)?;
        if !items.iter().any(|i| i.id == item.id) {
            items.push(item);
        }
    }
    let mut removed = Vec::new();
    for item in &items {
        removed.push(delete_unless_active(&tx, item)?);
    }
    tx.commit()?;
    Ok(removed)
}

/// The error for removing `item` while a run, gate or merge is in flight for it, or while it
/// is active with no run recorded yet.
fn in_flight_error(item: &QueueItem) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "{} is {}; cancel its run before removing it from the queue",
        item.label(),
        item.state
    ))
}

/// The error for removing `item` while its run waits to be resumed after its engine died. Such
/// a run is `failed`, so it can't be cancelled until the runner has resumed it.
fn dead_engine_error(item: &QueueItem) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "{} is {} and its run's engine died; start the queue runner to resume the run, then \
         cancel it before removing the item from the queue",
        item.label(),
        item.state
    ))
}

/// Whether `item`'s own run (see [`readiness::own_run_id`]) has ended: cancelled, completed,
/// stopped, failed with no usage-limit resume or engine takeover coming, or its row deleted.
/// False when the run is live or waiting at a gate, when a resume is pending, when it failed
/// only because its engine died (the runner resumes it), and when the item has no run recorded
/// (the runner may be about to start it).
fn own_run_ended(conn: &Connection, item: &QueueItem) -> Result<bool> {
    use crate::workflow::{classify_run, RunClass};
    let Some(run_id) = readiness::own_run_id(item) else {
        return Ok(false);
    };
    Ok(match classify_run(conn, run_id)? {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => false,
        // Its engine died: the run comes back, as the runner and the lane see it.
        RunClass::Failed { .. } if failed_by_dead_engine(conn, run_id)? => false,
        RunClass::Completed
        | RunClass::Cancelled
        | RunClass::Stopped { .. }
        | RunClass::Failed {
            pending_resume: false,
            ..
        }
        | RunClass::Missing => true,
    })
}

/// A run, gate or merge is in flight for `item`: it is active and its own run hasn't ended
/// (see [`own_run_ended`]). `queue remove` refuses such an item and `queue clear` keeps it.
/// An `approved` item whose merge is held (#3933) isn't: its merge can't start until the hold
/// ends, and [`lane::claim_merge`] checks that in its own transaction.
fn in_flight(conn: &Connection, item: &QueueItem) -> Result<bool> {
    if item.state == QueueState::Approved && !item.may_finish() {
        return Ok(false);
    }
    Ok(item.state.is_active() && !own_run_ended(conn, item)?)
}

/// What [`delete_if_not_in_flight`] did with a row.
enum Deletion {
    Deleted,
    /// Kept because it is in flight: the row as read now.
    InFlight(Box<QueueItem>),
    /// There is no such row.
    Missing,
}

/// The one guarded delete behind `queue remove` and `queue clear`: read the row again and
/// delete it unless it is [`in_flight`]. It deletes a finished item too, so a caller that keeps
/// those leaves them out. Opens no transaction: the caller holds an immediate one, so nothing
/// changes the row between the check and the delete.
fn delete_if_not_in_flight(conn: &Connection, item_id: &str) -> Result<Deletion> {
    let Some(now) = find_item(conn, item_id)? else {
        return Ok(Deletion::Missing);
    };
    if in_flight(conn, &now)? {
        return Ok(Deletion::InFlight(Box::new(now)));
    }
    conn.execute(
        "DELETE FROM queue_items WHERE id = :id",
        named_params! { ":id": item_id },
    )?;
    Ok(Deletion::Deleted)
}

/// Delete `item`'s row unless it is now active with its own run still in flight (or not
/// recorded yet), and return `item`. The state and run checked are the ones in the caller's
/// transaction; an item whose run has ended is deleted whatever its stored state (#3952). When
/// nothing is deleted: an item a runner started since `item` was read, or whose run is in
/// flight, gives the in-flight error, and a row deleted meanwhile gives not-found.
fn delete_unless_active(conn: &Connection, item: &QueueItem) -> Result<QueueItem> {
    match delete_if_not_in_flight(conn, &item.id)? {
        Deletion::Deleted => Ok(item.clone()),
        Deletion::InFlight(now) => Err(match readiness::own_run_id(&now) {
            Some(run_id) if failed_by_dead_engine(conn, run_id)? => dead_engine_error(&now),
            _ => in_flight_error(&now),
        }),
        Deletion::Missing => Err(ConductorError::InvalidInput(format!(
            "queue item {} not found",
            item.id
        ))),
    }
}

/// What `queue clear` removed and what it kept because a run, gate or merge is in flight for
/// it: the item is active and its own run hasn't ended, as `queue remove` judges it. Finished
/// (merged, closed or cancelled) items are history: a clear keeps them and doesn't list them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ClearReport {
    /// Nothing was deleted: `removed` lists what a clear would remove.
    pub dry_run: bool,
    /// In queue order.
    pub removed: Vec<QueueItem>,
    /// In queue order.
    pub in_flight: Vec<QueueItem>,
}

/// `conductor queue clear` and `conductor_queue_clear`: clear the queue, or only the items of
/// the repo with slug `repo`. With `dry_run`, only report what that would remove.
pub fn clear(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    dry_run: bool,
) -> Result<ClearReport> {
    let repo_id = match repo {
        Some(slug) => Some(find_repo(conn, config, slug)?.id),
        None => None,
    };
    if dry_run {
        clear_preview(conn, repo_id.as_deref())
    } else {
        clear_items(conn, repo_id.as_deref())
    }
}

/// Split `items` the way `queue clear` treats them: `(to_remove, in_flight)`. An item whose
/// run, gate or merge is in flight (see [`in_flight`]) is kept and listed. A pending, ready,
/// parked or failed item is removed, and so is an active one whose own run has ended, as with
/// `queue remove`, even with the runner stopped. A finished one is in neither list.
fn clear_plan(
    conn: &Connection,
    items: Vec<QueueItem>,
) -> Result<(Vec<QueueItem>, Vec<QueueItem>)> {
    let mut to_remove = Vec::new();
    let mut kept = Vec::new();
    for item in items {
        if in_flight(conn, &item)? {
            kept.push(item);
        } else if item.state.is_removable() || item.state.is_active() {
            to_remove.push(item);
        }
    }
    Ok((to_remove, kept))
}

/// The items, optionally only `repo_id`'s, in queue order.
fn items_for_repo(conn: &Connection, repo_id: Option<&str>) -> Result<Vec<QueueItem>> {
    Ok(list_items(conn)?
        .into_iter()
        .filter(|i| repo_id.is_none_or(|r| i.repo_id == r))
        .collect())
}

/// What [`clear_items`] would do now, without removing anything.
fn clear_preview(conn: &Connection, repo_id: Option<&str>) -> Result<ClearReport> {
    let (removed, in_flight) = clear_plan(conn, items_for_repo(conn, repo_id)?)?;
    Ok(ClearReport {
        dry_run: true,
        removed,
        in_flight,
    })
}

/// Remove every pending, ready, parked or failed item, and every active item whose own run has
/// ended (only `repo_id`'s when given), in one transaction. Items whose run, gate or merge is in
/// flight (see [`in_flight`]) are kept and reported in `in_flight`; finished items are kept.
/// Each planned item is deleted through [`delete_if_not_in_flight`], as `queue remove` does, and
/// only rows actually deleted are reported.
fn clear_items(conn: &Connection, repo_id: Option<&str>) -> Result<ClearReport> {
    let tx = crate::db::immediate(conn)?;
    let (to_remove, mut kept) = clear_plan(&tx, items_for_repo(&tx, repo_id)?)?;
    let mut removed = Vec::new();
    for item in to_remove {
        match delete_if_not_in_flight(&tx, &item.id)? {
            Deletion::Deleted => removed.push(item),
            Deletion::InFlight(now) => kept.push(*now),
            Deletion::Missing => {}
        }
    }
    tx.commit()?;
    kept.sort_by(|a, b| (a.position, &a.id).cmp(&(b.position, &b.id)));
    Ok(ClearReport {
        dry_run: false,
        removed,
        in_flight: kept,
    })
}

/// Where a placed add or a move puts its items. `Before` / `After` are relative to an anchor
/// item ([`QueueAnchor`]); `First` and `Last` need none (#4036): see [`QueuePlace`].
/// Serialized as `before` / `after` / `first` / `last`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    Before,
    After,
    First,
    Last,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Before => "before",
            Placement::After => "after",
            Placement::First => "first",
            Placement::Last => "last",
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
    pub fn placement(&self) -> Placement {
        match self {
            QueuePlace::Anchor(a) => a.placement,
            QueuePlace::First => Placement::First,
            QueuePlace::Last => Placement::Last,
        }
    }

    /// The anchor's `<repo>#<n>`; `None` for first and last.
    pub fn anchor_label(&self) -> Option<&str> {
        match self {
            QueuePlace::Anchor(a) => Some(&a.label),
            QueuePlace::First | QueuePlace::Last => None,
        }
    }

    fn target(&self) -> Target<'_> {
        match self {
            QueuePlace::Anchor(a) => match a.placement {
                Placement::Before => Target::Before(&a.item_id),
                Placement::After => Target::After(&a.item_id),
                Placement::First => Target::First,
                Placement::Last => Target::Last,
            },
            QueuePlace::First => Target::First,
            QueuePlace::Last => Target::Last,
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

/// [`anchor_spec`], resolved to the queue item it names. A value that matches no queue item
/// ([`resolve_item`]) is an error.
pub fn resolve_anchor(
    conn: &Connection,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<Option<QueueAnchor>> {
    let Some((placement, spec)) = anchor_spec(before, after)? else {
        return Ok(None);
    };
    let item = resolve_item(conn, spec)?;
    Ok(Some(QueueAnchor {
        placement,
        label: item.label(),
        item_id: item.id,
    }))
}

/// [`resolve_anchor`] for all four placements: [`place_spec`], with the anchor resolved to
/// the queue item it names. A value that matches no queue item ([`resolve_item`]) is an error.
pub fn resolve_place(
    conn: &Connection,
    before: Option<&str>,
    after: Option<&str>,
    first: bool,
    last: bool,
) -> Result<Option<QueuePlace>> {
    Ok(match place_spec(before, after, first, last)? {
        None => None,
        Some(PlaceSpec::First) => Some(QueuePlace::First),
        Some(PlaceSpec::Last) => Some(QueuePlace::Last),
        Some(PlaceSpec::Anchor(placement, spec)) => {
            let item = resolve_item(conn, spec)?;
            Some(QueuePlace::Anchor(QueueAnchor {
                placement,
                label: item.label(),
                item_id: item.id,
            }))
        }
    })
}

/// Where [`reorder_block`] puts the block.
#[derive(Debug, Clone, Copy)]
enum Target<'a> {
    Before(&'a str),
    After(&'a str),
    First,
    Last,
}

/// Take `ids` out of the queue order and put them back, as one block in the order given, at
/// `target` (see [`QueuePlace`]); then renumber every position `0..n`. The caller guarantees
/// `ids` has no duplicates and doesn't contain the anchor.
fn reorder_block(conn: &Connection, ids: &[String], target: Target<'_>) -> Result<()> {
    let mut order: Vec<(String, String)> = query_collect(
        conn,
        "SELECT id, state FROM queue_items ORDER BY position, id",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    for id in ids {
        if !order.iter().any(|(i, _)| i == id) {
            return Err(ConductorError::InvalidInput(format!(
                "queue item {id} not found"
            )));
        }
    }
    order.retain(|(i, _)| !ids.contains(i));
    let anchor = |anchor_id: &str| {
        order
            .iter()
            .position(|(i, _)| i == anchor_id)
            .ok_or_else(|| {
                ConductorError::InvalidInput(format!("queue item {anchor_id} not found"))
            })
    };
    let at = match target {
        Target::Before(a) => anchor(a)?,
        Target::After(a) => anchor(a)? + 1,
        Target::First => order
            .iter()
            .position(|(_, s)| s == QueueState::Pending.as_str() || s == QueueState::Ready.as_str())
            .unwrap_or(order.len()),
        Target::Last => order.len(),
    };
    let mut order: Vec<String> = order.into_iter().map(|(i, _)| i).collect();
    order.splice(at..at, ids.iter().cloned());
    for (pos, id) in order.iter().enumerate() {
        conn.execute(
            "UPDATE queue_items SET position = :p WHERE id = :id",
            named_params! { ":p": pos as i64, ":id": id },
        )?;
    }
    Ok(())
}

/// Move `item_id` directly before or after `anchor_id` and renumber every position `0..n`.
pub fn move_item(
    conn: &Connection,
    item_id: &str,
    placement: Placement,
    anchor_id: &str,
) -> Result<()> {
    move_items(conn, &[item_id.to_string()], placement, anchor_id)
}

/// Move `item_ids`, as one block in the order given, directly before or after `anchor_id`,
/// and renumber every position `0..n`. `First` and `Last` ignore `anchor_id`: see
/// [`move_items_to`].
pub fn move_items(
    conn: &Connection,
    item_ids: &[String],
    placement: Placement,
    anchor_id: &str,
) -> Result<()> {
    let place = match placement {
        Placement::Before | Placement::After => QueuePlace::Anchor(QueueAnchor {
            placement,
            item_id: anchor_id.to_string(),
            label: anchor_id.to_string(),
        }),
        Placement::First => QueuePlace::First,
        Placement::Last => QueuePlace::Last,
    };
    move_items_to(conn, item_ids, &place)
}

/// Move `item_ids`, as one block in the order given, to `place` ([`QueuePlace`]), and
/// renumber every position `0..n`. A repeated id counts once. Refused when the anchor is one
/// of the moved items or an id isn't queued. Order matters only for items not yet started.
pub fn move_items_to(conn: &Connection, item_ids: &[String], place: &QueuePlace) -> Result<()> {
    let mut block: Vec<String> = Vec::with_capacity(item_ids.len());
    for id in item_ids {
        if !block.contains(id) {
            block.push(id.clone());
        }
    }
    if block.is_empty() {
        return Err(ConductorError::InvalidInput(
            "name at least one queue item to move".into(),
        ));
    }
    if let QueuePlace::Anchor(a) = place {
        if block.contains(&a.item_id) {
            return Err(ConductorError::InvalidInput(
                "cannot move a queue item relative to itself".into(),
            ));
        }
    }
    let tx = conn.unchecked_transaction()?;
    reorder_block(&tx, &block, place.target())?;
    tx.commit()?;
    Ok(())
}

/// The one spelling of the being-fixed columns' reset, for `concat!` and for the constants.
macro_rules! clear_fixing_sql {
    () => {
        "fixing_note = NULL, fixing_since = NULL, fixing_until = NULL"
    };
}

/// The assignments that clear everything a park records, the being-fixed mark included (#3877).
/// Interpolated into the `UPDATE`s that leave `parked`, so a new park column is added in one
/// place. ([`set_state`] clears the lane and root conditionally, so it spells them out.) The
/// wait of a `retry --after` isn't part of a park: only its release and a new park clear it.
const CLEAR_PARK_SQL: &str = concat!(
    "parked_reason = NULL, parked_from = NULL, parked_on = NULL, ",
    clear_fixing_sql!()
);

/// The assignments that end a being-fixed mark; part of [`CLEAR_PARK_SQL`].
const CLEAR_FIXING_SQL: &str = clear_fixing_sql!();

/// The assignments that end a merge hold (#3933), and any reason a hold ended with. Not part of
/// [`CLEAR_PARK_SQL`] or [`park_item`]: a park and its retry keep the hold, and only the hold
/// pass and `queue hold --clear` remove it.
const CLEAR_HOLD_SQL: &str = "hold_item_id = NULL, hold_ticket_id = NULL, hold_ended = NULL";

/// Set an item's state (and its parked reason: cleared when `None`). Any state but `parked`
/// also clears the park lane and root, so a stale lane never outlives the park. Parking goes
/// through [`park_item`].
pub fn set_state(
    conn: &Connection,
    item_id: &str,
    state: QueueState,
    parked_reason: Option<&str>,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE queue_items SET state = :s, parked_reason = :r, updated_at = :now, \
         parked_from = CASE WHEN :s = 'parked' THEN parked_from ELSE NULL END, \
         parked_on = CASE WHEN :s = 'parked' THEN parked_on ELSE NULL END \
         WHERE id = :id",
        named_params! {
            ":s": state, ":r": parked_reason, ":now": Utc::now().to_rfc3339(), ":id": item_id,
        },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "queue item {item_id} not found"
        )));
    }
    Ok(())
}

/// Park an item in one statement: its reason, the lane that parked it, the root a dependency
/// park waits on, whether it waits for a sign-off (any other park clears a sign-off left
/// from an earlier approval) and what its run found when it found the ticket already fixed
/// (any other park clears it). A park is a new failure, so it also ends a `retry --after` wait
/// and a being-fixed mark (#3877).
pub(crate) fn park_item(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    from: ParkedFrom,
    parked_on: Option<&str>,
    sign_off: Option<SignOff>,
    already_fixed: Option<&AlreadyFixed>,
) -> Result<()> {
    let n = conn.execute(
        concat!(
            "UPDATE queue_items SET state = 'parked', parked_reason = :r, parked_from = :f, \
         parked_on = :on, sign_off = :so, already_fixed = :af, after_item_id = NULL, \
         after_ticket_id = NULL, after_action = NULL, ",
            clear_fixing_sql!(),
            ", \
         updated_at = :now WHERE id = :id"
        ),
        named_params! {
            ":r": reason, ":f": from, ":on": parked_on, ":so": sign_off,
            ":af": already_fixed.map(AlreadyFixed::to_json),
            ":now": Utc::now().to_rfc3339(), ":id": item_id,
        },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "queue item {item_id} not found"
        )));
    }
    Ok(())
}

/// Record (or, with `None`, clear) the step a retry resumes the item's run from.
pub(crate) fn set_resume_from_step(
    conn: &Connection,
    item_id: &str,
    step: Option<&str>,
) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET resume_from_step = :v, updated_at = :now WHERE id = :id",
        item_id,
        &step,
    )
}

/// Record the worktree an item's run executes in.
pub(crate) fn set_worktree(conn: &Connection, item_id: &str, worktree_id: &str) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET worktree_id = :v, updated_at = :now WHERE id = :id",
        item_id,
        &worktree_id,
    )
}

/// Record the workflow run an item started.
pub(crate) fn set_run(conn: &Connection, item_id: &str, run_id: &str) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET workflow_run_id = :v, updated_at = :now WHERE id = :id",
        item_id,
        &run_id,
    )
}

/// Forget the workflow run an item started (a retry starts a new one).
pub(crate) fn clear_run(conn: &Connection, item_id: &str) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET workflow_run_id = :v, updated_at = :now WHERE id = :id",
        item_id,
        &None::<&str>,
    )
}

/// Record the `verify-and-merge` run an item's merge started (`None` clears it).
pub(crate) fn set_merge_run(conn: &Connection, item_id: &str, run_id: Option<&str>) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET merge_run_id = :v, updated_at = :now WHERE id = :id",
        item_id,
        &run_id,
    )
}

/// Record that an item waits for a person's sign-off (`None` clears it). Tests set up a
/// parked item with it; the runner parks through [`park_item`].
#[cfg(test)]
pub(crate) fn set_sign_off(
    conn: &Connection,
    item_id: &str,
    sign_off: Option<SignOff>,
) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET sign_off = :v, updated_at = :now WHERE id = :id",
        item_id,
        &sign_off,
    )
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
    let Some(n) = item.pr_number else {
        return Ok(None);
    };
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    Ok(crate::github::parse_github_remote(&repo.remote_url)
        .map(|(owner, name)| format!("https://github.com/{owner}/{name}/pull/{n}")))
}

/// The `verify-and-merge` definition the queue runs for `item`: its worktree's, or the main
/// checkout's when the item has no worktree.
fn merge_def(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
) -> Result<runkon_flow::dsl::WorkflowDef> {
    let repo = find_repo(conn, config, &item.repo_slug)?;
    let worktree_path = match item_worktree(conn, config, item)? {
        Some(wt) => wt.path,
        None => repo.local_path.clone(),
    };
    crate::workflow::load_def_by_name(&worktree_path, &repo.local_path, runner::MERGE_WORKFLOW)
}

/// Record a person's sign-off on a parked item: the item goes back to `approved`, and the
/// runner reruns `verify-and-merge` with the sign-off. Refused unless the item is parked
/// waiting for sign-off, and when the item's `verify-and-merge` has no `sign_off` input (a
/// copy older than template 1.5.0): the rerun would fail on the unknown input. The one path
/// `queue approve` and `conductor_queue_approve` share.
///
/// Only for a `verify-and-merge` older than the `ask_sign_off` input (#3846); a newer one asks at
/// its own gate. `docs/queue.md` says when this can be removed.
///
/// An item its check held as not ready (#3872) is started anyway instead: its check becomes
/// `overridden`, it goes back to `pending` and its dependents are released. The returned item is
/// then `pending`, not `approved`.
pub fn approve_item(conn: &Connection, config: &Config, spec: &str) -> Result<QueueItem> {
    let item = resolve_item(conn, spec)?;
    if park_kind(&item) == Some(ParkKind::NotReady) {
        if !check::override_hold(conn, &item.id)? {
            return Err(ConductorError::InvalidInput(format!(
                "{} changed while it was being approved; check `conductor queue status`",
                item.label()
            )));
        }
        return get_item(conn, &item.id);
    }
    if item.state != QueueState::Parked || item.sign_off != Some(SignOff::Needed) {
        let reason = item.parked_reason.as_deref().unwrap_or("no reason given");
        let why = match park_kind(&item) {
            Some(ParkKind::Failed) => format!("it failed for another reason ({reason})"),
            Some(ParkKind::Waiting) => format!("it is held back by another item ({reason})"),
            Some(ParkKind::BeingFixed) => format!(
                "it failed ({reason}) and is marked as being fixed; retry it once it is fixed"
            ),
            Some(ParkKind::AlreadyFixed) => format!(
                "its run found it already fixed; run `conductor queue retry {} --close-as-fixed` \
                 to close it",
                item.label()
            ),
            Some(ParkKind::Held) => format!(
                "it is held for a person to merge its PR ({}); it leaves the queue when the PR \
                 merges or closes",
                hold_reason(&item).unwrap_or("no reason given")
            ),
            _ if check::awaits_check(&item) => {
                "it is waiting for its check that the ticket is ready".to_string()
            }
            _ => format!("it is {}, not waiting for a sign-off", item.state),
        };
        return Err(ConductorError::InvalidInput(format!(
            "{} can't be approved: {why}",
            item.label()
        )));
    }
    let def = merge_def(conn, config, &item)?;
    if !def.inputs.iter().any(|i| i.name == "sign_off") {
        return Err(ConductorError::InvalidInput(format!(
            "{}'s {} workflow has no `sign_off` input, so the queue can't pass the sign-off to \
             it: update it from the template (v1.5.0 or later), or approve the PR on GitHub and \
             run it by hand with confirm=true",
            item.repo_slug,
            runner::MERGE_WORKFLOW
        )));
    }
    // One statement that rechecks the state, so a runner moving the item meanwhile wins.
    let n = conn.execute(
        &format!(
            "UPDATE queue_items SET state = 'approved', sign_off = 'given', {CLEAR_PARK_SQL}, \
             updated_at = :now WHERE id = :id AND state = 'parked' AND sign_off = 'needed'"
        ),
        named_params! { ":now": Utc::now().to_rfc3339(), ":id": item.id },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "{} changed while it was being approved; check `conductor queue status`",
            item.label()
        )));
    }
    // Its dependents were parked behind the sign-off; they wait on the merge now.
    parking::reconcile_parked(conn)?;
    get_item(conn, &item.id)
}

/// Record the PR number of an item whose run opened one.
pub(crate) fn set_pr_number(conn: &Connection, item_id: &str, pr_number: i64) -> Result<()> {
    update_one(
        conn,
        "UPDATE queue_items SET pr_number = :v, updated_at = :now WHERE id = :id",
        item_id,
        &pr_number,
    )
}

fn update_one(
    conn: &Connection,
    sql: &str,
    item_id: &str,
    value: &dyn rusqlite::ToSql,
) -> Result<()> {
    let n = conn.execute(
        sql,
        named_params! { ":v": value, ":now": Utc::now().to_rfc3339(), ":id": item_id },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "queue item {item_id} not found"
        )));
    }
    Ok(())
}

/// Find the queue item a user means. `spec` is an item id, a ticket id (both 26-character
/// ULIDs), `<repo-slug>#<n>`, or a bare `<n>` / `#<n>`. A bare number that matches items in
/// more than one repo is an error that lists the `<repo>#<n>` forms. A cancelled item is
/// only matched when no live item fits.
pub fn resolve_item(conn: &Connection, spec: &str) -> Result<QueueItem> {
    let spec = spec.trim();
    let items = list_items(conn)?;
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

/// Queue a milestone's open tickets or a list of tickets. The one add path: the CLI and the
/// MCP tool both call it.
///
/// `base` defaults to the repo's default branch and `workflow` to [`DEFAULT_WORKFLOW`]. A
/// ticket already queued, or whose PR already merged into `base`, is skipped with a reason. With
/// `check`, the runner checks each new ticket is ready before it starts it (#3872); callers pass
/// `queue add`'s choice combined with the repo's `queue_check` setting
/// ([`Config::queue_check_enabled`]). With `at` ([`resolve_place`]), the added tickets go
/// as one block before or after the anchor, first or last ([`QueuePlace`]) instead of at the
/// end.
#[allow(clippy::too_many_arguments)]
pub fn enqueue(
    conn: &Connection,
    repo: &Repo,
    source: AddSource<'_>,
    base: Option<&str>,
    workflow: Option<&str>,
    force: bool,
    lookup: &dyn MergeLookup,
    check: bool,
    at: Option<&QueuePlace>,
) -> Result<AddReport> {
    let syncer = TicketSyncer::new(conn);
    let tickets: Vec<Ticket> = match source {
        AddSource::Milestone(title) => {
            let (owner, name) =
                crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
                    ConductorError::InvalidInput(format!(
                        "{} has no GitHub remote; a milestone needs one",
                        repo.slug
                    ))
                })?;
            let number = crate::github::find_milestone_number(&owner, &name, title, None)?;
            let mut inputs = crate::github::fetch_milestone_issues(&owner, &name, number, None)?;
            inputs.sort_by_key(|t| t.source_id.parse::<u64>().unwrap_or(u64::MAX));
            syncer.upsert_tickets(&repo.id, &inputs)?;
            inputs
                .iter()
                .map(|t| syncer.get_by_source_id(&repo.id, &t.source_id))
                .collect::<Result<_>>()?
        }
        AddSource::Tickets(specs) => specs
            .iter()
            .map(|s| resolve_ticket(&syncer, repo, s))
            .collect::<Result<_>>()?,
    };
    // An umbrella never belongs in a milestone run. A named one is refused unless forced.
    let umbrellas = match source {
        AddSource::Milestone(_) => UmbrellaRule::Skip,
        AddSource::Tickets(_) if force => UmbrellaRule::Allow,
        AddSource::Tickets(_) => UmbrellaRule::Refuse,
    };
    add_resolved_placed(
        conn, repo, &tickets, base, workflow, umbrellas, lookup, check, at,
    )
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

/// `umbrella of #a, #b`: why an umbrella isn't queued.
fn umbrella_reason(parts: &[String]) -> String {
    format!("umbrella of {}", parts.join(", "))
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
        conn, repo, tickets, base, workflow, umbrellas, lookup, check, None,
    )
}

/// [`add_resolved`], with `at`: see [`add_items_at`].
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
) -> Result<AddReport> {
    let umbrella_map = if umbrellas == UmbrellaRule::Allow {
        HashMap::new()
    } else {
        crate::tickets::umbrella_parts(conn, repo, tickets)?
    };
    if umbrellas == UmbrellaRule::Refuse {
        let refused: Vec<String> = tickets
            .iter()
            .filter_map(|t| {
                umbrella_map.get(&t.id).map(|parts| {
                    format!(
                        "{}#{} is the {}; queue its parts, or pass --force (MCP: force: true) to queue it anyway",
                        repo.slug,
                        t.source_id,
                        umbrella_reason(parts)
                    )
                })
            })
            .collect();
        if !refused.is_empty() {
            return Err(ConductorError::InvalidInput(refused.join("; ")));
        }
    }
    let base = base.unwrap_or(&repo.default_branch);
    let workflow = workflow.unwrap_or(DEFAULT_WORKFLOW);
    let mut skipped = Vec::new();
    let mut lookup_failed = Vec::new();
    let mut to_add = Vec::new();
    for ticket in tickets {
        if ticket.source_type == "github" {
            let label = format!("{}#{}", repo.slug, ticket.source_id);
            if let Some(parts) = umbrella_map.get(&ticket.id) {
                if umbrellas == UmbrellaRule::Skip {
                    skipped.push(Skipped {
                        ticket: label,
                        reason: umbrella_reason(parts),
                    });
                    continue;
                }
            }
            // A failed lookup doesn't block the add (the item is only queued, not run), but
            // it is reported: the merged-PR check never ran for this ticket.
            match lookup.merged_pr_into(repo, &ticket.source_id, base) {
                Ok(Some(pr)) => {
                    skipped.push(Skipped {
                        ticket: label,
                        reason: format!("merged PR #{pr} into {base}"),
                    });
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("merged-PR check for {label} failed: {e}");
                    lookup_failed.push(Skipped {
                        ticket: label,
                        reason: format!("merged-PR check failed: {e}"),
                    });
                }
            }
        }
        to_add.push(ticket.clone());
    }
    let mut report = add_items_at(conn, repo, &to_add, base, workflow, check, at)?;
    skipped.extend(report.skipped);
    report.skipped = skipped;
    report.lookup_failed = lookup_failed;
    Ok(report)
}

fn resolve_ticket(syncer: &TicketSyncer<'_>, repo: &Repo, spec: &str) -> Result<Ticket> {
    let spec = spec.trim();
    let not_found = || {
        ConductorError::InvalidInput(format!(
            "ticket {spec} not found in {}; sync the repo's tickets first (`conductor tickets sync {}`)",
            repo.slug, repo.slug
        ))
    };
    if spec.len() == 26 {
        if let Ok(t) = syncer.get_by_id(spec) {
            if t.repo_id == repo.id {
                return Ok(t);
            }
        }
    }
    syncer
        .get_by_source_id(&repo.id, spec.trim_start_matches('#'))
        .map_err(|e| match e {
            ConductorError::TicketNotFound { .. } => not_found(),
            other => other,
        })
}

/// Look up a registered repo by slug, with its resolved default branch.
pub fn find_repo(conn: &Connection, config: &Config, slug: &str) -> Result<Repo> {
    RepoManager::new(conn, config).get_by_slug(slug)
}

/// The runner and the items, as `conductor queue status --json`, `conductor_queue_status` and
/// `GET /api/queue` return them. An absent value is `null`, never a missing key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
}

/// One item of [`QueueStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    /// A `pending` item with `waiting_after` set waits for another item to merge, then retries. `closed` is an item closed as already fixed: finished, with no PR merged. A `gated` item whose gate was answered and whose run waits for
    /// a free slot (`waiting_for_slot` is set) keeps `gated`; `queue status` shows it as ready.
    pub state: QueueState,
    /// Whether the item needs a person now: its run or merge waits at a gate a person has to
    /// answer, it failed, it needs a sign-off, its run found it already fixed and a person
    /// confirms that, or its check found it not ready. False for everything else, including a gate that
    /// was answered (the item then waits for a slot or a merge), a gate conductor decides itself
    /// (`pr_checks`, `quality_gate`), an item that waits behind another one, one that waits for
    /// another to merge before it retries (`waiting_after`), one being fixed (`being_fixed`) and one
    /// whose PR is held for a person to merge (it waits for that merge). `state` doesn't
    /// change when a gate is answered: a `gated` item whose run waits for a slot keeps `gated`.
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
    /// The `verify-and-merge` run for the item's PR.
    pub merge_run_id: Option<String>,
    /// The status of the item's own run (#3951): its `verify-and-merge` run (`merge_run_id`)
    /// while `merging`, else `workflow_run_id`'s, for a `running`, `merging` or `gated` item;
    /// `null` for any other state. Read from the run each time. Only the queue runner changes
    /// `state`, so the two can disagree until it runs again: a terminal `run_status`
    /// (`completed`, `failed`, `cancelled`, `stopped`) on a `running`, `merging` or `gated`
    /// item, or `running` on a `gated` item whose gate was answered, means the runner hasn't
    /// recorded what the run did yet.
    pub run_status: Option<WorkflowRunStatus>,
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
    /// The gate where the item's run waits for a person.
    pub waiting_gate: Option<QueueStatusGate>,
    /// The merge a `ready` item is held by, or the one that a `merging` item whose gate was
    /// answered lets go first.
    pub waiting_for_merge: Option<QueueStatusMerge>,
    /// The answered gate of a `gated` item whose run waits for a free slot.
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

/// A ticket an item waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusBlocker {
    pub repo: String,
    pub ticket: String,
    pub ticket_id: String,
    pub title: String,
    /// The branch a PR for the blocker has to merge into.
    pub base_branch: String,
    /// `not_merged`, or `lookup_failed: <message>` when GitHub couldn't be asked.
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
}

/// The merge an item waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusMerge {
    pub repo: String,
    pub ticket: String,
    pub base_branch: String,
    /// `approved` or `merging`.
    pub state: QueueState,
    pub pr_number: Option<i64>,
}

/// An answered gate whose run waits for a free slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueStatusSlot {
    /// The run that owns the gate (a child's, maybe).
    pub run_id: String,
    pub step_name: String,
    pub answered_at: String,
}

impl QueueStatus {
    /// Every entry given, finished or not: a caller that hides some leaves them out first.
    pub fn new(entries: &[StatusEntry], runner: &RunnerStatus) -> Self {
        let in_flight = entries
            .iter()
            .any(|e| item_wait::under_way(&e.item, runner.pause.as_ref()));
        QueueStatus {
            runner: runner.clone(),
            items: entries.iter().map(QueueStatusItem::from).collect(),
            in_flight,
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
            waiting_gate,
            waiting_for_merge,
            waiting_for_slot,
            retry,
            waiting_after,
            person_request,
            wait,
            run_status,
        } = e;
        let being_fixed = e.item.being_fixed_now().cloned();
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
            run_status: run_status.clone(),
            sign_off,
            parked_from,
            parked_on,
            resume_from_step,
            already_fixed,
            created_at,
            updated_at,
            retry: retry.clone(),
            waiting_on: waiting_on.iter().map(QueueStatusBlocker::from).collect(),
            waiting_gate: waiting_gate.as_ref().map(QueueStatusGate::from),
            waiting_for_merge: waiting_for_merge.as_ref().map(QueueStatusMerge::from),
            waiting_for_slot: waiting_for_slot.as_ref().map(QueueStatusSlot::from),
            waiting_after: waiting_after.clone(),
            being_fixed,
            check,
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
        } = s.clone();
        QueueStatusSlot {
            run_id,
            step_name,
            answered_at,
        }
    }
}

/// [`QueueStatus`] as JSON, for `conductor queue status --json` and `conductor_queue_status`.
/// `GET /api/queue` serializes the same type.
pub fn status_json(entries: &[StatusEntry], runner: &RunnerStatus) -> Value {
    serde_json::to_value(QueueStatus::new(entries, runner))
        .expect("QueueStatus has only string keys")
}
