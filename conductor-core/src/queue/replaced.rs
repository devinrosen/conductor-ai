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

use super::runkon::mapping::{to_view, RowFacts, RunkonItem, TicketNames};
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
    // Only what the rule reads: the stored items, shown without their names or facts. The names
    // are read below, for the items that replaced a run.
    let items: Vec<(RunkonItem, QueueItem)> = Stores::on(conn)?
        .items_where(|payload| {
            tickets.contains(payload.ticket_id.as_str())
                || payload
                    .worktree_id
                    .as_deref()
                    .is_some_and(|wt| worktrees.contains(wt))
        })?
        .into_iter()
        .filter_map(|item| match to_view(&item, no_facts()) {
            Ok(view) => Some((item, view)),
            Err(e) => {
                tracing::warn!("queue: leaving out item {}: {e}", item.id);
                None
            }
        })
        .collect();

    // The newer run each wanted run may be replaced by, with its item.
    let candidates: Vec<(&ConductorWorkflowRun, &(RunkonItem, QueueItem), &str)> = wanted
        .iter()
        .filter_map(|run| {
            let item = newest_item(run, &items)?;
            let role_run = role_run(run, &item.1)?;
            Some((*run, item, role_run))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<&str> = candidates.iter().map(|(_, _, id)| *id).collect();
    let newer = get_workflow_runs_unenriched(conn, &ids)?;
    let replaced: Vec<_> = candidates
        .into_iter()
        .filter(|(run, _, id)| newer.get(*id).is_some_and(|new| started_later(new, run)))
        .collect();
    if replaced.is_empty() {
        return Ok(HashMap::new());
    }
    let names =
        TicketNames::read_all(conn, replaced.iter().map(|(_, (item, _), _)| &item.payload))?;
    Ok(replaced
        .into_iter()
        .map(|(run, (item, view), id)| {
            let key = (item.payload.ticket_id.clone(), item.payload.repo_id.clone());
            // A ticket or repo row that is gone leaves the queue's own ID for the label.
            let item_label = names.get(&key).map_or_else(
                || view.ticket_id.clone(),
                |n| format!("{}#{}", n.repo_slug, n.ticket_source_id),
            );
            let found = Replacement {
                run_id: id.to_string(),
                item_label,
            };
            (run.id.clone(), found)
        })
        .collect())
}

/// The facts of a view that isn't shown to anyone: the rule reads none of them.
fn no_facts() -> RowFacts {
    RowFacts {
        names: TicketNames {
            repo_slug: String::new(),
            ticket_source_id: String::new(),
            ticket_title: String::new(),
            ticket_url: String::new(),
        },
        blocked: false,
        after_label: None,
        answer: None,
    }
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
fn newest_item<'i>(
    run: &ConductorWorkflowRun,
    items: &'i [(RunkonItem, QueueItem)],
) -> Option<&'i (RunkonItem, QueueItem)> {
    items
        .iter()
        .filter(|(_, item)| {
            let same_ticket = run.ticket_id.as_deref() == Some(item.ticket_id.as_str());
            let same_worktree = run.worktree_id.is_some() && run.worktree_id == item.worktree_id;
            same_ticket || same_worktree
        })
        .filter(|(_, item)| !item.run_ids().contains(&run.id))
        .max_by(|(_, a), (_, b)| {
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
