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
//! A failure parks the item instead of ending it (#3497): [`parking`] parks every queued item
//! downstream of a parked one, and [`retry_item`] re-queues a parked item (resuming its run
//! from a step, or starting over) and lets the dependents go back to `pending`.
//!
//! An item takes a `max_concurrent` slot by becoming `running` ([`slots`], #3801). A run that
//! waits at a gate gives its slot up, and once a person answers it waits for a free one. A merge
//! does the same with the merge lane ([`lane`], #3855).
//!
//! [`wait`] blocks until an item needs a person or nothing is left to run (#3794). It only
//! reads.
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
use crate::workflow::WaitGateSummary;

pub(crate) mod lane;
pub mod parking;
pub mod readiness;
pub mod runner;
pub mod slots;
pub mod wait;

#[cfg(test)]
mod runner_tests;
#[cfg(test)]
mod tests;

pub use readiness::{
    evaluate, refresh, snapshot, GhMergeLookup, MergeLookup, Readiness, StatusEntry,
    WaitingForMerge, WaitingOn,
};
pub use runner::RunnerStatus;
pub use slots::{answer_gate, AfterAnswer, GateAnswer, WaitingForSlot};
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
    Parked,
    Failed,
    Cancelled,
}

impl QueueState {
    pub const ALL: [QueueState; 10] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Merging,
        QueueState::Merged,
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
    /// `queue wait` returns, when no item is in such a state.
    pub fn is_left_to_run(self) -> bool {
        self.is_active() || matches!(self, QueueState::Pending | QueueState::Ready)
    }

    /// Done with, and nobody has to act: `queue status` and `conductor_queue_status` hide these
    /// items by default. A parked or failed item isn't finished, because it needs a person.
    pub fn is_finished(self) -> bool {
        matches!(self, QueueState::Merged | QueueState::Cancelled)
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
}

impl QueueItem {
    /// `<repo-slug>#<source-id>`, the form `resolve_item` accepts.
    pub fn label(&self) -> String {
        format!("{}#{}", self.repo_slug, self.ticket_source_id)
    }
}

const ITEM_SELECT: &str = "SELECT q.id, q.repo_id, r.slug AS repo_slug, q.ticket_id, \
     t.source_id AS ticket_source_id, t.title AS ticket_title, t.url AS ticket_url, \
     q.base_branch, q.workflow, q.position, q.state, q.workflow_run_id, q.worktree_id, \
     q.pr_number, q.parked_reason, q.created_at, q.updated_at, q.merge_run_id, q.sign_off, \
     q.parked_from, q.parked_on, q.resume_from_step \
     FROM queue_items q \
     JOIN repos r ON r.id = q.repo_id \
     JOIN tickets t ON t.id = q.ticket_id";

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
    })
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

/// One queue item by its id.
pub fn get_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    conn.query_row(
        &format!("{ITEM_SELECT} WHERE q.id = :id"),
        named_params! { ":id": item_id },
        row_to_item,
    )
    .optional()?
    .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {item_id} not found")))
}

/// A ticket that `add_items` did not queue, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    /// `<repo-slug>#<source-id>`
    pub ticket: String,
    pub reason: String,
}

/// The ticket's live (non-cancelled) queue item as `(base_branch, state)`. The one place
/// that decides which item counts as the ticket's own.
pub(crate) fn live_item_for_ticket(
    conn: &Connection,
    ticket_id: &str,
) -> Result<Option<(String, QueueState)>> {
    Ok(conn
        .query_row(
            "SELECT base_branch, state FROM queue_items \
             WHERE ticket_id = :t AND state != 'cancelled'",
            named_params! { ":t": ticket_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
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
}

/// Append `tickets` (all in `repo`) to the queue as `pending` items.
///
/// A ticket that already has a non-cancelled item is skipped as `already queued`. Everything
/// else is inserted at the end, in the order given, in one transaction. Deciding that a
/// ticket's PR already merged needs GitHub, so [`enqueue`] filters those out first.
pub fn add_items(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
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
        tx.execute(
            "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, workflow, position, \
             state, created_at, updated_at) \
             VALUES (:id, :repo, :ticket, :base, :wf, :pos, 'pending', :now, :now)",
            named_params! {
                ":id": id, ":repo": repo.id, ":ticket": ticket.id, ":base": base_branch,
                ":wf": workflow, ":pos": next, ":now": now,
            },
        )?;
        next += 1;
        new_ids.push(id);
    }
    tx.commit()?;
    for id in new_ids {
        report.added.push(get_item(conn, &id)?);
    }
    Ok(report)
}

/// Delete a queue item. Refused while a run, gate or merge is in flight for it: cancel the
/// run first. Returns the removed item.
pub fn remove_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    let item = get_item(conn, item_id)?;
    if item.state.is_active() {
        return Err(ConductorError::InvalidInput(format!(
            "{} is {}; cancel its run before removing it from the queue",
            item.label(),
            item.state
        )));
    }
    conn.execute(
        "DELETE FROM queue_items WHERE id = :id",
        named_params! { ":id": item_id },
    )?;
    Ok(item)
}

/// Remove the items `specs` name (see [`resolve_item`]). Every spec is resolved, and checked
/// for being removable, before anything is deleted, so a typo removes nothing. A failure
/// while deleting reports what was already removed.
pub fn remove_items(conn: &Connection, specs: &[String]) -> Result<Vec<QueueItem>> {
    let items = specs
        .iter()
        .map(|s| resolve_item(conn, s))
        .collect::<Result<Vec<_>>>()?;
    if let Some(busy) = items.iter().find(|i| i.state.is_active()) {
        return Err(ConductorError::InvalidInput(format!(
            "{} is {}; cancel its run before removing it from the queue",
            busy.label(),
            busy.state
        )));
    }
    let mut removed = Vec::new();
    for item in items {
        match remove_item(conn, &item.id) {
            Ok(i) => removed.push(i),
            Err(e) => {
                let done: Vec<String> = removed.iter().map(QueueItem::label).collect();
                return Err(ConductorError::InvalidInput(format!(
                    "{e}; removed before the failure: {}",
                    if done.is_empty() {
                        "none".to_string()
                    } else {
                        done.join(", ")
                    }
                )));
            }
        }
    }
    Ok(removed)
}

/// Which side of the anchor [`move_item`] puts the item on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Before,
    After,
}

/// Move `item_id` directly before or after `anchor_id` and renumber every position `0..n`.
pub fn move_item(
    conn: &Connection,
    item_id: &str,
    placement: Placement,
    anchor_id: &str,
) -> Result<()> {
    if item_id == anchor_id {
        return Err(ConductorError::InvalidInput(
            "cannot move a queue item relative to itself".into(),
        ));
    }
    let tx = conn.unchecked_transaction()?;
    let mut ids: Vec<String> = query_collect(
        &tx,
        "SELECT id FROM queue_items ORDER BY position, id",
        [],
        |r| r.get(0),
    )?;
    let from = ids
        .iter()
        .position(|i| i == item_id)
        .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {item_id} not found")))?;
    let moved = ids.remove(from);
    let anchor = ids
        .iter()
        .position(|i| i == anchor_id)
        .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {anchor_id} not found")))?;
    let at = match placement {
        Placement::Before => anchor,
        Placement::After => anchor + 1,
    };
    ids.insert(at, moved);
    for (pos, id) in ids.iter().enumerate() {
        tx.execute(
            "UPDATE queue_items SET position = :p WHERE id = :id",
            named_params! { ":p": pos as i64, ":id": id },
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The assignments that clear everything a park records. Interpolated into the `UPDATE`s
/// that leave `parked`, so a new park column is added in one place. ([`set_state`] clears the
/// lane and root conditionally, so it spells them out.)
const CLEAR_PARK_SQL: &str = "parked_reason = NULL, parked_from = NULL, parked_on = NULL";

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
/// park waits on and whether it waits for a sign-off (any other park clears a sign-off left
/// from an earlier approval).
pub(crate) fn park_item(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    from: ParkedFrom,
    parked_on: Option<&str>,
    sign_off: Option<SignOff>,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE queue_items SET state = 'parked', parked_reason = :r, parked_from = :f, \
         parked_on = :on, sign_off = :so, updated_at = :now WHERE id = :id",
        named_params! {
            ":r": reason, ":f": from, ":on": parked_on, ":so": sign_off,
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

/// Record a person's sign-off on a parked item: the item goes back to `approved`, and the
/// runner reruns `verify-and-merge` with the sign-off. Refused unless the item is parked
/// waiting for sign-off, and when the item's `verify-and-merge` has no `sign_off` input (a
/// copy older than template 1.5.0): the rerun would fail on the unknown input. The one path
/// `queue approve` and `conductor_queue_approve` share.
pub fn approve_item(conn: &Connection, config: &Config, spec: &str) -> Result<QueueItem> {
    let item = resolve_item(conn, spec)?;
    if item.state != QueueState::Parked || item.sign_off != Some(SignOff::Needed) {
        let why = match (&item.state, &item.parked_reason) {
            (QueueState::Parked, Some(reason)) => {
                format!("it is parked, but not for sign-off ({reason})")
            }
            (state, _) => format!("it is {state}, not parked for sign-off"),
        };
        return Err(ConductorError::InvalidInput(format!(
            "{} can't be approved: {why}",
            item.label()
        )));
    }
    let repo = find_repo(conn, config, &item.repo_slug)?;
    let worktree_path = match item_worktree(conn, config, &item)? {
        Some(wt) => wt.path,
        None => repo.local_path.clone(),
    };
    let def = crate::workflow::load_def_by_name(
        &worktree_path,
        &repo.local_path,
        runner::MERGE_WORKFLOW,
    )?;
    if !def.inputs.iter().any(|i| i.name == "sign_off") {
        return Err(ConductorError::InvalidInput(format!(
            "{}'s {} workflow has no `sign_off` input, so the queue can't pass the sign-off to \
             it: update it from the template (v1.5.0 or later), or approve the PR on GitHub and \
             run it by hand with confirm=true",
            repo.slug,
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

/// What [`retry_item`] did.
#[derive(Debug, Clone)]
pub struct RetryOutcome {
    /// The item after the retry.
    pub item: QueueItem,
    /// The labels of the dependents parked behind it that go back to `pending`.
    pub unparked: Vec<String>,
    /// The step the item's run resumes from, when the retry resumes it.
    pub resume_from_step: Option<String>,
}

/// Re-queue a parked item (`conductor queue retry`; the one path the CLI and MCP share).
///
/// - A `run` park (or a legacy `failed` item) starts a fresh run (`pending`; readiness makes it
///   `ready`), or with `from_step` resumes the parked run from that step (`ready`, the runner
///   does the resume through its admission check and cap).
/// - A `merge` park reruns `verify-and-merge` (`approved`). `from_step` doesn't apply to it.
/// - A `dependency` park is refused (retry the item it waits on), and so is a park waiting for
///   a sign-off (`queue approve`).
///
/// The item's dependents parked behind it go back to `pending` and become `ready` once it
/// merges.
pub fn retry_item(conn: &Connection, spec: &str, from_step: Option<&str>) -> Result<RetryOutcome> {
    let item = resolve_item(conn, spec)?;
    let label = item.label();
    if !matches!(item.state, QueueState::Parked | QueueState::Failed) {
        return Err(ConductorError::InvalidInput(format!(
            "{label} is {}, not parked; only a parked item can be retried",
            item.state
        )));
    }
    let lane = item.parked_from.unwrap_or(ParkedFrom::Run);
    if lane == ParkedFrom::Dependency {
        let root = item
            .parked_on
            .as_deref()
            .and_then(|id| get_item(conn, id).ok())
            .map(|r| r.label());
        return Err(ConductorError::InvalidInput(match root {
            Some(root) => format!("{label} waits on parked {root}; retry that instead"),
            None => {
                format!("{label} waits on a parked item; it is released at the runner's next poll")
            }
        }));
    }
    if item.sign_off == Some(SignOff::Needed) {
        return Err(ConductorError::InvalidInput(format!(
            "{label} is waiting for a sign-off; run `conductor queue approve {label}`"
        )));
    }
    if lane == ParkedFrom::Merge && from_step.is_some() {
        return Err(ConductorError::InvalidInput(format!(
            "{label} was parked by verify-and-merge, which reruns from the start; \
             --from-step applies only to a parked ticket run"
        )));
    }
    let unparked: Vec<String> = query_collect(
        conn,
        &format!("{ITEM_SELECT} WHERE q.parked_on = :id AND q.state = 'parked'"),
        named_params! { ":id": item.id },
        row_to_item,
    )?
    .iter()
    .map(QueueItem::label)
    .collect();

    // Every UPDATE rechecks the state, so a runner moving the item meanwhile wins.
    let guard = "AND state IN ('parked', 'failed')";
    let now = Utc::now().to_rfc3339();
    let n = match (lane, from_step) {
        (ParkedFrom::Merge, _) => conn.execute(
            &format!(
                "UPDATE queue_items SET state = 'approved', {CLEAR_PARK_SQL}, merge_run_id = NULL, \
                 updated_at = :now WHERE id = :id {guard}"
            ),
            named_params! { ":now": now, ":id": item.id },
        )?,
        (_, None) => conn.execute(
            &format!(
                "UPDATE queue_items SET state = 'pending', {CLEAR_PARK_SQL}, workflow_run_id = NULL, \
                 resume_from_step = NULL, updated_at = :now WHERE id = :id {guard}"
            ),
            named_params! { ":now": now, ":id": item.id },
        )?,
        (_, Some(step)) => {
            check_resumable(conn, &item, step)?;
            conn.execute(
                &format!(
                    "UPDATE queue_items SET state = 'ready', {CLEAR_PARK_SQL}, resume_from_step = :step, \
                     updated_at = :now WHERE id = :id {guard}"
                ),
                named_params! { ":step": step, ":now": now, ":id": item.id },
            )?
        }
    };
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "{label} changed while it was being retried; check `conductor queue status`"
        )));
    }
    parking::reconcile_parked(conn)?;
    Ok(RetryOutcome {
        item: get_item(conn, &item.id)?,
        unparked,
        resume_from_step: from_step.map(str::to_string),
    })
}

/// A `--from-step` retry resumes the item's recorded run: it must exist, be resumable and
/// have a step with that name, or the runner would only park the item again.
fn check_resumable(conn: &Connection, item: &QueueItem, step: &str) -> Result<()> {
    let label = item.label();
    let run_id = item.workflow_run_id.as_deref().ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "{label} has no run to resume; retry it without --from-step to start a new run"
        ))
    })?;
    let run = crate::workflow::get_workflow_run(conn, run_id)?.ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "{label}'s run {run_id} no longer exists; retry it without --from-step"
        ))
    })?;
    crate::workflow::validate_resume_preconditions(&run.status, false, Some(step))?;
    let steps = crate::workflow::get_workflow_steps(conn, run_id)?;
    if !steps.iter().any(|s| s.step_name == step) {
        return Err(ConductorError::InvalidInput(format!(
            "step '{step}' not found in {label}'s run {run_id}"
        )));
    }
    Ok(())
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
/// ticket already queued, or whose PR already merged into `base`, is skipped with a reason.
pub fn enqueue(
    conn: &Connection,
    repo: &Repo,
    source: AddSource<'_>,
    base: Option<&str>,
    workflow: Option<&str>,
    force: bool,
    lookup: &dyn MergeLookup,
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
    add_resolved(conn, repo, &tickets, base, workflow, umbrellas, lookup)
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
pub fn add_resolved(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base: Option<&str>,
    workflow: Option<&str>,
    umbrellas: UmbrellaRule,
    lookup: &dyn MergeLookup,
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
    let mut report = add_items(conn, repo, &to_add, base, workflow)?;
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
    pub runner: RunnerStatus,
    /// In queue order.
    pub items: Vec<QueueStatusItem>,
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
    pub state: QueueState,
    pub base_branch: String,
    pub workflow: String,
    pub workflow_run_id: Option<String>,
    pub worktree_id: Option<String>,
    pub pr_number: Option<i64>,
    pub parked_reason: Option<String>,
    /// The `verify-and-merge` run for the item's PR.
    pub merge_run_id: Option<String>,
    pub sign_off: Option<SignOff>,
    pub parked_from: Option<ParkedFrom>,
    /// The parked item a `dependency` park waits on.
    pub parked_on: Option<String>,
    /// The step the runner resumes the item's run from.
    pub resume_from_step: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// The blockers that keep a `pending` item from starting.
    pub waiting_on: Vec<QueueStatusBlocker>,
    /// The gate where the item's run waits for a person.
    pub waiting_gate: Option<QueueStatusGate>,
    /// The merge a `ready` item is held by, or the one that a `merging` item whose gate was
    /// answered lets go first.
    pub waiting_for_merge: Option<QueueStatusMerge>,
    /// The answered gate of a `gated` item whose run waits for a free slot.
    pub waiting_for_slot: Option<QueueStatusSlot>,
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
        QueueStatus {
            runner: runner.clone(),
            items: entries.iter().map(QueueStatusItem::from).collect(),
        }
    }
}

// Each conversion destructures its source with no `..`, so a field added to a core struct
// doesn't compile until it is put in the JSON or ignored here by name.

impl From<&StatusEntry> for QueueStatusItem {
    fn from(e: &StatusEntry) -> Self {
        let StatusEntry {
            item,
            waiting_on,
            waiting_gate,
            waiting_for_merge,
            waiting_for_slot,
        } = e;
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
            base_branch,
            workflow,
            workflow_run_id,
            worktree_id,
            pr_number,
            parked_reason,
            merge_run_id,
            sign_off,
            parked_from,
            parked_on,
            resume_from_step,
            created_at,
            updated_at,
            waiting_on: waiting_on.iter().map(QueueStatusBlocker::from).collect(),
            waiting_gate: waiting_gate.as_ref().map(QueueStatusGate::from),
            waiting_for_merge: waiting_for_merge.as_ref().map(QueueStatusMerge::from),
            waiting_for_slot: waiting_for_slot.as_ref().map(QueueStatusSlot::from),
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
            step_id: _,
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
