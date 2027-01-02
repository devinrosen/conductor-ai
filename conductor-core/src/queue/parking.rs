//! Parking the dependents of a parked item (#3497, part 4 of #3146).
//!
//! An item that needs a person (its run failed, a merge was refused, a sign-off is due) is a
//! *root*. Every queued item downstream of a root can't merge before it, so it is parked too,
//! as a `dependency` park with reason `waiting on <repo>#<n>`. The set is computed from
//! the database each time ([`reconcile_parked`]) instead of pushed when an item parks: a retry,
//! an approval, a removal, a second parked root and a runner restart then all come out right
//! without a case of their own.
//!
//! Such an item isn't parked in runkon-queue, where every park asks for a person: it keeps its
//! place and notes which item it waits behind. Its open blocker is what keeps it from starting.

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::check::CheckState;
use super::runkon::item::WaitsBehind;
use super::runkon::mapping::RunkonItem;
use super::store::{Row, Stores};
use super::{ParkedFrom, QueueItem, QueueState, SignOff};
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
    /// Its check found the ticket ready, but the ticket changed while it was checked (#4220).
    /// The runner checks it again at its `check.settling_until`, once its edits settle. It needs
    /// no person and holds its dependents, as a not-ready item does.
    Settling,
    /// Its ticket run finished and its PR matches a `[[queue.hold_merge]]` rule (#3920): a person
    /// merges it, not the queue. It needs no action and isn't a root: it leaves the queue when the
    /// PR merges, and its dependents wait on that merge.
    Held,
    /// Its merge failed on a transient GitHub error, and the runner runs it again itself at its
    /// `transient_retry_at` (#4265). It needs no person and holds its dependents, as a settling
    /// item does.
    TransientRetry,
    /// Held before it starts (#4600): its ticket has the label `needs-triage`, or its author isn't
    /// trusted (`start_holds`). Shown as `not-ready`, as a ticket its check held: a person takes
    /// the label off, or starts it with `queue approve`. runkon's item isn't parked: it waits,
    /// and the host doesn't start it.
    StartHeld,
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
            ParkKind::Settling => "settling",
            ParkKind::Held => "held",
            ParkKind::TransientRetry => "retrying",
            ParkKind::StartHeld => "not-ready",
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
/// clears the mark. A not-ready item with a `check.settling_until` is [`ParkKind::Settling`]
/// whatever the time: past it, the runner still owes the re-check, not a person. So is a failed
/// item with a `transient_retry_at` [`ParkKind::TransientRetry`]: the runner owes its retry.
pub fn park_kind_at(item: &QueueItem, now: DateTime<Utc>) -> Option<ParkKind> {
    ParkFacts {
        being_fixed: item.being_fixed.as_ref().is_some_and(|b| b.counts_at(now)),
        ..ParkFacts::stored(item)
    }
    .kind()
}

/// What the kind of a park follows from, as plain facts: read from a [`QueueItem`], or from the
/// JSON of an item of another server's queue ([`super::status_row`]), which has no such item.
#[derive(Debug, Clone, Copy)]
pub(super) struct ParkFacts {
    pub(super) state: QueueState,
    pub(super) sign_off: Option<SignOff>,
    pub(super) parked_from: Option<ParkedFrom>,
    /// Its check is [`CheckState::Held`].
    pub(super) check_held: bool,
    /// Its check has a `settling_until`.
    pub(super) settling: bool,
    /// It has `start_holds`.
    pub(super) start_held: bool,
    pub(super) already_fixed: bool,
    /// Its parked reason is a merge hold's ([`is_merge_hold`]).
    pub(super) merge_hold: bool,
    /// Its being-fixed mark counts now.
    pub(super) being_fixed: bool,
    /// The runner retries its merge itself.
    pub(super) transient_retry: bool,
}

impl ParkFacts {
    /// The facts of `item` that need no clock: without its being-fixed mark.
    fn stored(item: &QueueItem) -> Self {
        ParkFacts {
            state: item.state,
            sign_off: item.sign_off,
            parked_from: item.parked_from,
            check_held: item.check_state() == Some(CheckState::Held),
            settling: is_settling(item),
            start_held: !item.start_holds.is_empty(),
            already_fixed: item.already_fixed.is_some(),
            merge_hold: item.parked_reason.as_deref().is_some_and(is_merge_hold),
            being_fixed: false,
            transient_retry: item.transient_retry_at.is_some(),
        }
    }

    /// The rule of [`park_kind_at`].
    pub(super) fn kind(self) -> Option<ParkKind> {
        match self.stored_kind() {
            Some(ParkKind::Failed) if self.being_fixed => Some(ParkKind::BeingFixed),
            Some(ParkKind::Failed) if self.transient_retry => Some(ParkKind::TransientRetry),
            Some(ParkKind::NotReady) if self.settling => Some(ParkKind::Settling),
            kind => kind,
        }
    }

    /// The rule of [`stored_park_kind`].
    fn stored_kind(self) -> Option<ParkKind> {
        match (self.state, self.sign_off, self.parked_from) {
            (QueueState::Failed, _, _) => Some(ParkKind::Failed),
            (QueueState::Parked, _, Some(ParkedFrom::Run)) if self.check_held => {
                Some(ParkKind::NotReady)
            }
            (QueueState::Parked, _, Some(ParkedFrom::Run)) if self.start_held => {
                Some(ParkKind::StartHeld)
            }
            (QueueState::Parked, _, Some(ParkedFrom::Run)) if self.already_fixed => {
                Some(ParkKind::AlreadyFixed)
            }
            (QueueState::Parked, Some(SignOff::Needed), _) => Some(ParkKind::SignOff),
            (QueueState::Parked, _, Some(ParkedFrom::Dependency)) => Some(ParkKind::Waiting),
            (QueueState::Parked, _, Some(ParkedFrom::Merge)) if self.merge_hold => {
                Some(ParkKind::Held)
            }
            (QueueState::Parked, _, _) => Some(ParkKind::Failed),
            _ => None,
        }
    }
}

/// Whether a person merges `item`'s PR: it is held for one (#3920) or handed off for one (#4076).
/// Its dependents wait on that merge.
pub fn person_merges(item: &QueueItem) -> bool {
    stored_park_kind(item) == Some(ParkKind::Held) || item.state == QueueState::HandedOff
}

/// Whether `item`'s check shows it settling: held only because its ticket changed during its
/// check (#4220).
fn is_settling(item: &QueueItem) -> bool {
    item.check
        .as_ref()
        .is_some_and(|c| c.settling_until.is_some())
}

/// [`park_kind`] without the being-fixed mark, so without the clock.
pub(super) fn stored_park_kind(item: &QueueItem) -> Option<ParkKind> {
    ParkFacts::stored(item).stored_kind()
}

/// Whether `reason`, a parked item's, is a merge hold's ([`MERGE_HOLD_PREFIX`]).
pub(super) fn is_merge_hold(reason: &str) -> bool {
    reason.starts_with(MERGE_HOLD_PREFIX)
}

/// The rule's reason of a held item: its parked reason without [`MERGE_HOLD_PREFIX`].
pub fn hold_reason(item: &QueueItem) -> Option<&str> {
    item.parked_reason
        .as_deref()
        .and_then(|r| r.strip_prefix(MERGE_HOLD_PREFIX))
}

/// A root of the dependency parks: the item failed (being fixed or not), its PR needs a
/// sign-off, it waits for a person to confirm it is already fixed, its check held it as not
/// ready or settling, or it is held before it starts (#4600). A held item (#3920) is not a root: its dependents wait on its PR's merge as pending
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
                | ParkKind::Settling
                | ParkKind::TransientRetry
                | ParkKind::StartHeld
        )
    )
}

/// The reason a dependency park shows. It names only the root, which may have failed, need a
/// sign-off or be already fixed.
pub(crate) fn waiting_reason(root: &QueueItem) -> String {
    format!("waiting on {}", root.label())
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

/// What [`reconcile_waits`] changes on one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WaitChange {
    /// It doesn't wait behind a parked item any more.
    Clear,
    /// It waits as given. `new` when it didn't before, or waited behind another item.
    Set { waits: WaitsBehind, new: bool },
}

/// What has to change on `item`, shown as `view`, for it to wait behind `root`, the parked item
/// that reaches it, or behind nothing. `None` when it already says so.
pub(super) fn wait_change(
    item: &RunkonItem,
    view: &QueueItem,
    root: Option<&QueueItem>,
) -> Option<WaitChange> {
    let behind = item.payload.waits_behind.as_ref();
    let Some(root) = root.filter(|_| !item.is_parked() && !item.is_done()) else {
        return behind.map(|_| WaitChange::Clear);
    };
    let waits = WaitsBehind {
        item_id: Some(root.id.clone()),
        reason: Some(waiting_reason(root)),
    };
    let new = match behind {
        // One that waits after `retry --after` keeps that wait.
        None => {
            matches!(view.state, QueueState::Pending | QueueState::Ready) && item.after.is_none()
        }
        Some(behind) => behind.item_id != waits.item_id,
    };
    if !new && behind.is_none_or(|b| *b == waits) {
        return None;
    }
    Some(WaitChange::Set { waits, new })
}

/// Apply `change` to `item`, unless it parked or finished since the change was worked out.
pub(super) fn apply_wait_change(item: &mut RunkonItem, change: &WaitChange) {
    match change {
        WaitChange::Clear => item.payload.waits_behind = None,
        WaitChange::Set { waits, .. } if !item.is_parked() && !item.is_done() => {
            item.payload.waits_behind = Some(waits.clone());
        }
        WaitChange::Set { .. } => {}
    }
}

/// Note on every item downstream of a root which one it waits behind, and clear that on every
/// item no root reaches any more. Only a `pending` or `ready` item starts to wait: one already
/// running goes on. The runner does this on every poll, and each command that changes a root
/// does it at once.
pub fn reconcile_parked(conn: &Connection) -> Result<ReconcileReport> {
    let stores = Stores::on(conn)?;
    let (items, views): (Vec<RunkonItem>, Vec<QueueItem>) = stores
        .open_rows(conn)?
        .into_iter()
        .map(|Row { item, view }| (item, view))
        .unzip();
    let reached = reached_from_roots(conn, &views)?;
    let mut report = ReconcileReport::default();
    let now = Utc::now();
    for (item, view) in items.iter().zip(&views) {
        let root = reached.get(&view.ticket_id).copied();
        let Some(change) = wait_change(item, view, root) else {
            continue;
        };
        stores.update(&view.id, now, |item| {
            apply_wait_change(item, &change);
            Ok(())
        })?;
        match (change, root) {
            (WaitChange::Clear, _) if !item.is_parked() => report.unparked.push(view.id.clone()),
            (WaitChange::Set { new: true, .. }, Some(root)) => {
                report.parked.push((view.id.clone(), root.id.clone()));
            }
            _ => {}
        }
    }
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
