//! Parking the dependents of a parked item (#3497, part 4 of #3146).
//!
//! An item that needs a person (its run failed, a merge was refused, a sign-off is due) is a
//! *root*. Every queued item downstream of a root can't merge before it, so it is parked too,
//! as a `dependency` park with reason `waiting on parked <repo>#<n>`. The set is computed from
//! the database each time ([`reconcile_parked`]) instead of pushed when an item parks: a retry,
//! an approval, a removal, a second parked root and a runner restart then all come out right
//! without a case of their own.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::Connection;

use super::{list_items, park_item, set_state, ParkedFrom, QueueItem, QueueState};
use crate::db::query_collect;
use crate::error::Result;

/// What a [`reconcile_parked`] pass changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// `(item id, root id)` of each item parked or re-pointed at another root.
    pub parked: Vec<(String, String)>,
    /// Ids of the items that went back to `pending` because no parked root reaches them.
    pub unparked: Vec<String>,
}

impl ReconcileReport {
    pub fn is_empty(&self) -> bool {
        self.parked.is_empty() && self.unparked.is_empty()
    }
}

/// An item that needs a person: parked by its run or the merge lane (a sign-off park too), or
/// a `failed` row from before failures parked.
fn is_root(item: &QueueItem) -> bool {
    match item.state {
        QueueState::Failed => true,
        QueueState::Parked => item.parked_from != Some(ParkedFrom::Dependency),
        _ => false,
    }
}

/// The reason a dependency park shows.
pub(crate) fn waiting_reason(root: &QueueItem) -> String {
    format!("waiting on parked {}", root.label())
}

/// Park every `pending` or `ready` item downstream of a root and release every dependency
/// park no root reaches. Reads only the database and is idempotent; one transaction.
///
/// Downstream follows `blocks` edges across repos and through tickets that aren't queued (a
/// ticket in between still can't merge before its blocker). An item reached by several roots
/// waits on the first in queue order. An item that is running, gated, approved, merging or
/// merged is never parked: its blockers already merged.
pub fn reconcile_parked(conn: &Connection) -> Result<ReconcileReport> {
    let tx = conn.unchecked_transaction()?;
    let items = list_items(&tx)?;
    let roots: Vec<&QueueItem> = items.iter().filter(|i| is_root(i)).collect();

    let mut report = ReconcileReport::default();
    let mut reached: HashMap<String, &QueueItem> = HashMap::new();
    if !roots.is_empty() {
        let edges = blocks_edges(&tx)?;
        let mut visited: HashSet<&str> = roots.iter().map(|r| r.ticket_id.as_str()).collect();
        for root in roots.iter().copied() {
            let mut queue: VecDeque<&str> = VecDeque::from([root.ticket_id.as_str()]);
            while let Some(ticket) = queue.pop_front() {
                for next in edges.get(ticket).into_iter().flatten() {
                    if visited.insert(next.as_str()) {
                        reached.insert(next.clone(), root);
                        queue.push_back(next.as_str());
                    }
                }
            }
        }
    }

    for item in &items {
        let root = reached.get(&item.ticket_id).copied();
        match (item.state, root) {
            (QueueState::Pending | QueueState::Ready, Some(root)) => {
                park_item(
                    &tx,
                    &item.id,
                    &waiting_reason(root),
                    ParkedFrom::Dependency,
                    Some(&root.id),
                    None,
                )?;
                report.parked.push((item.id.clone(), root.id.clone()));
            }
            (QueueState::Parked, Some(root))
                if item.parked_from == Some(ParkedFrom::Dependency) =>
            {
                if item.parked_on.as_deref() != Some(root.id.as_str()) {
                    park_item(
                        &tx,
                        &item.id,
                        &waiting_reason(root),
                        ParkedFrom::Dependency,
                        Some(&root.id),
                        None,
                    )?;
                    report.parked.push((item.id.clone(), root.id.clone()));
                }
            }
            (QueueState::Parked, None) if item.parked_from == Some(ParkedFrom::Dependency) => {
                set_state(&tx, &item.id, QueueState::Pending, None)?;
                report.unparked.push(item.id.clone());
            }
            _ => {}
        }
    }
    tx.commit()?;
    Ok(report)
}

/// Every `blocks` edge as `blocker ticket id -> the tickets it blocks`.
fn blocks_edges(conn: &Connection) -> Result<HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = query_collect(
        conn,
        "SELECT from_ticket_id, to_ticket_id FROM ticket_dependencies \
         WHERE dep_type = 'blocks' ORDER BY from_ticket_id, to_ticket_id",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for (from, to) in rows {
        edges.entry(from).or_default().push(to);
    }
    Ok(edges)
}
