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
use crate::waits::{PersonRequest, PersonRequestKind};
use crate::workflow::WaitGateSummary;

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
}

impl ParkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ParkKind::Failed => "failed",
            ParkKind::SignOff => "sign-off",
            ParkKind::Waiting => "waiting",
            ParkKind::AlreadyFixed => "already-fixed",
            ParkKind::BeingFixed => "waiting",
            ParkKind::NotReady => "not-ready",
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

fn stored_park_kind(item: &QueueItem) -> Option<ParkKind> {
    let held = item.check_state() == Some(CheckState::Held);
    match (item.state, item.sign_off, item.parked_from) {
        (QueueState::Failed, _, _) => Some(ParkKind::Failed),
        (QueueState::Parked, _, Some(ParkedFrom::Run)) if held => Some(ParkKind::NotReady),
        (QueueState::Parked, _, Some(ParkedFrom::Run)) if item.already_fixed.is_some() => {
            Some(ParkKind::AlreadyFixed)
        }
        (QueueState::Parked, Some(SignOff::Needed), _) => Some(ParkKind::SignOff),
        (QueueState::Parked, _, Some(ParkedFrom::Dependency)) => Some(ParkKind::Waiting),
        (QueueState::Parked, _, _) => Some(ParkKind::Failed),
        _ => None,
    }
}

/// A root of the dependency parks: the item failed (being fixed or not), its PR needs a
/// sign-off, it waits for a person to confirm it is already fixed, or its check held it as not
/// ready. Whether an item needs a person, which also counts an
/// open gate, is [`needs_person`].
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

/// Whether `item` needs a person now (#3867): its run or merge waits at a gate a person has to
/// answer and hasn't (`waiting_gate`, from the open-gate lookup, which never counts a gate
/// conductor decides itself or an answered gate), it failed, it needs a sign-off, or its run
/// found it already fixed and a person confirms that (#3891), or its check held it as not ready
/// (#3872). An item that
/// only waits (for a slot after an answer, for a merge, behind another item, for another item to
/// merge after `queue retry --after`, or while it is marked as being fixed, #3877) doesn't. `queue
/// status` and `queue wait` ask this. The runner's park and `queue.empty` notifications don't:
/// they cover only failed, sign-off and already-fixed items, which always need a person.
pub fn needs_person(item: &QueueItem, waiting_gate: Option<&WaitGateSummary>) -> bool {
    needs_person_reason(item, waiting_gate).is_some()
}

/// Why an item needs a person (#3867). [`needs_person`] is `needs_person_reason(..).is_some()`,
/// so callers that need the cause (`queue wait`, the colors of `queue status`) map from this one
/// result instead of re-deriving it. It derives from the item's person request
/// ([`super::item_wait`], #3924): see [`NeedsPerson::from_request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsPerson {
    /// A gate a person has to answer is open.
    Gate,
    /// The item failed.
    Failure,
    /// The item's PR needs a sign-off.
    SignOff,
    /// The item's run found its ticket already fixed; a person confirms and closes it.
    AlreadyFixed,
    /// The item's check found its ticket not ready (#3872); a person answers or starts it anyway.
    NotReady,
}

impl NeedsPerson {
    /// The reason a person request gives: a request from an open gate (`from_gate`) is
    /// [`NeedsPerson::Gate`] whatever its kind, and so is any kind a park doesn't give.
    pub fn from_request(req: &PersonRequest, from_gate: bool) -> Self {
        if from_gate {
            return NeedsPerson::Gate;
        }
        match req.kind {
            PersonRequestKind::Failed => NeedsPerson::Failure,
            PersonRequestKind::MergeSignOff { .. } => NeedsPerson::SignOff,
            PersonRequestKind::AlreadyFixed => NeedsPerson::AlreadyFixed,
            PersonRequestKind::NotReady => NeedsPerson::NotReady,
            _ => NeedsPerson::Gate,
        }
    }
}

/// The reason `item` needs a person now, or `None` when it doesn't. A gate comes first. The
/// item's person request (`item_wait::person_request`), unless a claim holds it (a
/// failure marked as being fixed, until the mark runs out).
pub fn needs_person_reason(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
) -> Option<NeedsPerson> {
    let now = Utc::now();
    let req = super::item_wait::person_request(item, waiting_gate, None, None, now)?;
    req.needs_person_at(now)
        .then(|| NeedsPerson::from_request(&req, waiting_gate.is_some()))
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
