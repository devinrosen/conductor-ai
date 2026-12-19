//! Parking the dependents of a parked item (#3497, part 4 of #3146).
//!
//! An item that needs a person (its run failed, a merge was refused, a sign-off is due) is a
//! *root*. Every queued item downstream of a root can't merge before it, so it is parked too,
//! as a `dependency` park with reason `waiting on <repo>#<n>`. The set is computed from
//! the database each time ([`reconcile_parked`]) instead of pushed when an item parks: a retry,
//! an approval, a removal, a second parked root and a runner restart then all come out right
//! without a case of their own.

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::check::CheckState;
use super::{list_items, park_item, set_state, ParkedFrom, QueueItem, QueueState, SignOff};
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

/// What `parked` (or a legacy `failed` row) means to a person. Every text shows this instead of
/// the stored state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkKind {
    /// Something broke or didn't pass: retry it.
    Failed,
    /// Its PR needs a person's sign-off: `queue approve`.
    SignOff,
    /// Only held back by an item it depends on.
    Waiting,
    /// Its run found the ticket already fixed on the base (#3891): a person confirms and closes
    /// it (`queue retry --close-as-fixed`) or starts it over.
    AlreadyFixed,
    /// It failed, and a person marked it as being fixed (`queue fixing`, #3877). Until the mark
    /// runs out it shows as `waiting`, needs no person and holds its dependents.
    BeingFixed,
    /// Its check found the ticket not ready (#3872): a person answers on the ticket, which checks
    /// it again, or starts it anyway (`queue approve`).
    NotReady,
    /// Its ticket run finished and its PR matches a `[[queue.hold_merge]]` rule (#3920): a person
    /// merges it, not the queue. It needs no action and isn't a root: it leaves the queue when the
    /// PR merges, and its dependents wait on that merge.
    Held,
}

/// The reason prefix of a held item (#3920). The hold is stored as a merge-lane park
/// (`parked_from = 'merge'`) whose reason starts with this, followed by the matching rule's
/// reason, so no migration is needed. Only [`super::runner`] writes it.
pub const MERGE_HOLD_PREFIX: &str = "held for a person to merge: ";

impl ParkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ParkKind::Failed => "failed",
            ParkKind::SignOff => "sign-off",
            ParkKind::Waiting => "waiting",
            ParkKind::AlreadyFixed => "already-fixed",
            ParkKind::BeingFixed => "waiting",
            ParkKind::NotReady => "not-ready",
            ParkKind::Held => "held",
        }
    }
}

/// Why `item` is parked, or `None` when it isn't. A `failed` row is from before failures parked.
/// Reads the clock: a being-fixed mark counts until it runs out ([`park_kind_at`]).
pub fn park_kind(item: &QueueItem) -> Option<ParkKind> {
    park_kind_at(item, Utc::now())
}

/// [`park_kind`] at `now`. A failed item whose being-fixed mark (#3877) runs out after `now` is
/// [`ParkKind::BeingFixed`]; once it has run out the item is failed again, before the runner
/// clears the mark.
pub fn park_kind_at(item: &QueueItem, now: DateTime<Utc>) -> Option<ParkKind> {
    let kind = stored_park_kind(item);
    let marked = item.being_fixed.as_ref().is_some_and(|b| b.counts_at(now));
    if kind == Some(ParkKind::Failed) && marked {
        return Some(ParkKind::BeingFixed);
    }
    kind
}

/// [`park_kind`] without the being-fixed mark, so without the clock.
pub(super) fn stored_park_kind(item: &QueueItem) -> Option<ParkKind> {
    let held = item.check_state() == Some(CheckState::Held);
    match (item.state, item.sign_off, item.parked_from) {
        (QueueState::Failed, _, _) => Some(ParkKind::Failed),
        (QueueState::Parked, _, Some(ParkedFrom::Run)) if held => Some(ParkKind::NotReady),
        (QueueState::Parked, _, Some(ParkedFrom::Run)) if item.already_fixed.is_some() => {
            Some(ParkKind::AlreadyFixed)
        }
        (QueueState::Parked, Some(SignOff::Needed), _) => Some(ParkKind::SignOff),
        (QueueState::Parked, _, Some(ParkedFrom::Dependency)) => Some(ParkKind::Waiting),
        (QueueState::Parked, _, Some(ParkedFrom::Merge)) if is_merge_hold(item) => {
            Some(ParkKind::Held)
        }
        (QueueState::Parked, _, _) => Some(ParkKind::Failed),
        _ => None,
    }
}

/// Whether a parked item's reason is a merge hold's ([`MERGE_HOLD_PREFIX`]).
fn is_merge_hold(item: &QueueItem) -> bool {
    item.parked_reason
        .as_deref()
        .is_some_and(|r| r.starts_with(MERGE_HOLD_PREFIX))
}

/// The rule's reason of a held item: its parked reason without [`MERGE_HOLD_PREFIX`].
pub fn hold_reason(item: &QueueItem) -> Option<&str> {
    item.parked_reason
        .as_deref()
        .and_then(|r| r.strip_prefix(MERGE_HOLD_PREFIX))
}

/// A root of the dependency parks: the item failed (being fixed or not), its PR needs a
/// sign-off, it waits for a person to confirm it is already fixed, or its check held it as not
/// ready. A held item (#3920) is not a root: its dependents wait on its PR's merge as pending
/// items. Whether an item needs a person, which also counts an
/// open gate, is [`super::person::needs_person`].
pub(super) fn is_root(item: &QueueItem) -> bool {
    matches!(
        park_kind(item),
        Some(
            ParkKind::Failed
                | ParkKind::SignOff
                | ParkKind::AlreadyFixed
                | ParkKind::BeingFixed
                | ParkKind::NotReady
        )
    )
}

/// The reason a dependency park shows. It names only the root, which may have failed, need a
/// sign-off or be already fixed.
pub(crate) fn waiting_reason(root: &QueueItem) -> String {
    format!("waiting on {}", root.label())
}

/// Park every `pending` or `ready` item downstream of a root and release every dependency
/// park no root reaches. Reads only the database and is idempotent; one transaction. An item
/// that waits for another to merge after `queue retry --after` (#3877) is left alone: it keeps
/// its wait, and the runner retries or parks it ([`super::after::release_waits`]).
///
/// Downstream follows `blocks` edges across repos and through tickets that aren't queued (a
/// ticket in between still can't merge before its blocker). An item reached by several roots
/// waits on the first in queue order. An item that is running, gated, approved, merging or
/// merged is never parked: its blockers already merged.
pub fn reconcile_parked(conn: &Connection) -> Result<ReconcileReport> {
    let tx = conn.unchecked_transaction()?;
    let items = list_items(&tx)?;
    let mut report = ReconcileReport::default();
    let reached = reached_from_roots(&tx, &items)?;

    for item in &items {
        let root = reached.get(&item.ticket_id).copied();
        match (item.state, root) {
            (state, Some(root))
                if (matches!(state, QueueState::Pending | QueueState::Ready)
                    && item.after.is_none())
                    || (state == QueueState::Parked
                        && item.parked_from == Some(ParkedFrom::Dependency)
                        && item.parked_on.as_deref() != Some(root.id.as_str())) =>
            {
                park_item(
                    &tx,
                    &item.id,
                    &waiting_reason(root),
                    ParkedFrom::Dependency,
                    Some(&root.id),
                    None,
                    None,
                )?;
                report.parked.push((item.id.clone(), root.id.clone()));
            }
            // The same park with an older version's wording: not a new one, so not reported.
            (QueueState::Parked, Some(root))
                if item.parked_from == Some(ParkedFrom::Dependency)
                    && item.parked_reason.as_deref() != Some(waiting_reason(root).as_str()) =>
            {
                park_item(
                    &tx,
                    &item.id,
                    &waiting_reason(root),
                    ParkedFrom::Dependency,
                    Some(&root.id),
                    None,
                    None,
                )?;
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

/// The tickets downstream of the [roots](is_root) among `items`, which are in queue order, each
/// with the first root that reaches it. A root's own ticket isn't in it.
pub(super) fn reached_from_roots<'a>(
    conn: &Connection,
    items: &'a [QueueItem],
) -> Result<HashMap<String, &'a QueueItem>> {
    let roots: Vec<&QueueItem> = items.iter().filter(|i| is_root(i)).collect();
    let mut reached = HashMap::new();
    if roots.is_empty() {
        return Ok(reached);
    }
    let edges = blocks_edges(conn)?;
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
    Ok(reached)
}

/// Every `blocks` edge as `blocker ticket id -> the tickets it blocks`.
pub(super) fn blocks_edges(conn: &Connection) -> Result<HashMap<String, Vec<String>>> {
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
