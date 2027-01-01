//! Which run of a queue item replaced a failed or stopped run (#4799): the run's `replaced_by`,
//! and the reason a person's resume of such a run is refused.
//!
//! A run R is replaced when all of these hold:
//!
//! 1. R is a root run, and it is `failed` or `stopped`;
//! 2. of the queue items, open or done, that have R's ticket or worktree and don't record R as one
//!    of their current runs ([`QueueItem::run_ids`]), the newest;
//! 3. records a run of R's role that started later. The roles are the ticket's work (the item's
//!    `workflow`) and its merge ([`MERGE_ROLE`]), whose run is the item's `merge_run_id` when set,
//!    else its `prepare_run_id`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::runner::{MERGE_PREPARED_WORKFLOW, MERGE_WORKFLOW, PREPARE_WORKFLOW};
use super::store::Stores;
use super::QueueItem;
use crate::error::Result;
use crate::workflow::{
    get_workflow_runs_unenriched, ConductorWorkflowRun, FailedOrStopped, WorkflowRun,
};

/// The workflows of a ticket's merge, which replace one another.
const MERGE_ROLE: [&str; 3] = [PREPARE_WORKFLOW, MERGE_PREPARED_WORKFLOW, MERGE_WORKFLOW];

/// The run that replaced a run, and the queue item whose run it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replacement {
    /// The newer run.
    pub run_id: String,
    /// The item, as `repo#ticket`.
    pub item_label: String,
}

/// The replacements of those of `runs` that a newer run of their queue item replaced: run ID →
/// replacement. A run that nothing replaced is absent.
///
/// No statement when no run is a failed or stopped root run with a ticket or a worktree. Otherwise
/// the stored items are read once, and the start times of the runs they name in one query, so the
/// number of statements doesn't grow with the number of runs (#4495).
pub(crate) fn replacements(
    conn: &Connection,
    runs: &[&ConductorWorkflowRun],
) -> Result<HashMap<String, Replacement>> {
    let wanted: Vec<&ConductorWorkflowRun> = runs
        .iter()
        .copied()
        .filter(|run| may_be_replaced(run))
        .collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let tickets: HashSet<&str> = wanted
        .iter()
        .filter_map(|r| r.ticket_id.as_deref())
        .collect();
    let worktrees: HashSet<&str> = wanted
        .iter()
        .filter_map(|r| r.worktree_id.as_deref())
        .collect();
    let items: Vec<QueueItem> = Stores::on(conn)?
        .rows_where(conn, |payload| {
            tickets.contains(payload.ticket_id.as_str())
                || payload
                    .worktree_id
                    .as_deref()
                    .is_some_and(|wt| worktrees.contains(wt))
        })?
        .into_iter()
        .map(|row| row.view)
        .collect();

    // The newer run each wanted run may be replaced by, with its item.
    let candidates: Vec<(&ConductorWorkflowRun, &QueueItem, &str)> = wanted
        .iter()
        .filter_map(|run| {
            let item = newest_item(run, &items)?;
            let role_run = role_run(run, item)?;
            Some((*run, item, role_run))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<&str> = candidates.iter().map(|(_, _, id)| *id).collect();
    let newer = get_workflow_runs_unenriched(conn, &ids)?;
    Ok(candidates
        .into_iter()
        .filter(|(run, _, id)| newer.get(*id).is_some_and(|new| started_later(new, run)))
        .map(|(run, item, id)| {
            let found = Replacement {
                run_id: id.to_string(),
                item_label: item.label(),
            };
            (run.id.clone(), found)
        })
        .collect())
}

/// [`replacements`] for one run.
pub(crate) fn replacement_of(
    conn: &Connection,
    run: &ConductorWorkflowRun,
) -> Result<Option<Replacement>> {
    Ok(replacements(conn, &[run])?.remove(&run.id))
}

/// Rule 1, and a ticket or a worktree to find an item by.
fn may_be_replaced(run: &ConductorWorkflowRun) -> bool {
    run.parent_workflow_run_id.is_none()
        && run.status.is_failed_or_stopped()
        && (run.ticket_id.is_some() || run.worktree_id.is_some())
}

/// Rule 2: the newest item of `run`'s ticket or worktree that doesn't record `run` as one of its
/// current runs. The item ID, a ULID, breaks a tie of `created_at`.
fn newest_item<'i>(run: &ConductorWorkflowRun, items: &'i [QueueItem]) -> Option<&'i QueueItem> {
    items
        .iter()
        .filter(|item| {
            let same_ticket = run.ticket_id.as_deref() == Some(item.ticket_id.as_str());
            let same_worktree = run.worktree_id.is_some() && run.worktree_id == item.worktree_id;
            same_ticket || same_worktree
        })
        .filter(|item| !item.run_ids().contains(&run.id))
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        })
}

/// Rule 3's run of `item` in `run`'s role: its merge run for a merge workflow, its ticket run for
/// the item's workflow, and none for any other workflow.
fn role_run<'i>(run: &ConductorWorkflowRun, item: &'i QueueItem) -> Option<&'i str> {
    let name = run.workflow_name.as_str();
    if MERGE_ROLE.contains(&name) {
        item.merge_run_id
            .as_deref()
            .or(item.prepare_run_id.as_deref())
    } else if name == item.workflow {
        item.workflow_run_id.as_deref()
    } else {
        None
    }
}

/// Whether `new` started after `old`. The run IDs, ULIDs, decide when the times are equal or one
/// can't be read.
fn started_later(new: &ConductorWorkflowRun, old: &ConductorWorkflowRun) -> bool {
    let time = |run: &ConductorWorkflowRun| -> Option<DateTime<Utc>> {
        WorkflowRun::parse_stored_time(&run.started_at)
    };
    let by_time = match (time(new), time(old)) {
        (Some(new), Some(old)) => new.cmp(&old),
        _ => Ordering::Equal,
    };
    by_time.then_with(|| new.id.cmp(&old.id)) == Ordering::Greater
}

#[cfg(test)]
mod tests;
