//! Holding an item's merge until another item is done (`queue hold <ticket> --after <other>`,
//! #3933).
//!
//! A hold is put on an item that hasn't started its finish step (`pending`, `ready`, `running`,
//! `gated` or `approved`). It blocks only that step: a ticket run already going keeps going, and
//! the item stops before its merge until the hold ends. When the other item is done (`merged`,
//! or `closed` as already fixed) the hold is cleared and the merge goes ahead as usual. When the
//! other item fails, needs a person or leaves the queue, the hold ends with a reason: the held
//! item is parked as a failed merge with that reason at once if it is `approved`, and otherwise
//! when it gets there. `--clear` ends a hold.
//!
//! Unlike `queue retry --after` ([`super::after`]), which waits a *failed* item and then applies
//! a retry, a hold keeps the item's state and only gates its merge. The two are stored apart, so
//! an item may have both, and each is judged on its own.
//!
//! The first section is generic queue logic, on item ids and [`QueueState`]s only: whether an
//! item may be held, what a hold's target means for it, what happens when a hold ends, whether
//! an item may start its finish step, and the search for a chain of waits. It moves into the
//! runkon queue library with the rest of the queue (#3915). The second section is conductor's:
//! items are tickets with PRs, the commands resolve `<repo>#<n>`, and the runner pass parks and
//! notifies through the [`QueueHost`].

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};

use super::after::{cycle, ticket_label};
use super::parking::{park_kind_at, ParkKind};
use super::runner::{note_error, park, ParkSpec, QueueHost, TickReport};
use super::{
    find_item, get_item, list_items, resolve_item, ParkedFrom, QueueItem, QueueState,
    CLEAR_HOLD_SQL,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};

// ---------------------------------------------------------------------------------------
// Generic: items, states and waits
// ---------------------------------------------------------------------------------------

/// What the item a hold waits for asks of a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonNeed {
    /// Its finish step waits for a person's sign-off.
    SignOff,
    /// Its run found its work already done, and a person confirms that.
    AlreadyFixed,
    /// It wasn't started: it isn't ready.
    NotReady,
}

/// Where the item a hold waits for stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetStatus {
    /// It isn't in the queue any more (removed or cancelled).
    Missing,
    /// It is done: its final state.
    Done,
    /// It failed, with the reason when there is one.
    Failed(Option<String>),
    /// It needs a person before it can go on.
    NeedsPerson(PersonNeed),
    /// It is still on its way: unfinished, being fixed, waiting behind another item, or waiting
    /// for its finish step to be done outside the queue.
    Waiting,
}

/// Why an item can't be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldRefusal {
    /// Its finish step already started.
    FinishStarted,
    /// It is parked or failed: it needs a person, or waits behind another item.
    Parked,
    /// It is finished.
    Finished,
}

/// Whether an item in `state` may be held: it is unfinished, not parked or failed, and hasn't
/// started its finish step.
pub fn may_hold(state: QueueState) -> std::result::Result<(), HoldRefusal> {
    match state {
        QueueState::Pending
        | QueueState::Ready
        | QueueState::Running
        | QueueState::Gated
        | QueueState::Approved => Ok(()),
        QueueState::Merging => Err(HoldRefusal::FinishStarted),
        QueueState::Parked | QueueState::Failed => Err(HoldRefusal::Parked),
        QueueState::Merged | QueueState::Closed | QueueState::Cancelled => {
            Err(HoldRefusal::Finished)
        }
    }
}

/// Why a hold ended without the item it waited for being done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndCause {
    /// That item left the queue.
    Left,
    /// It failed, with its reason when there is one.
    Failed(Option<String>),
    /// It needs a person.
    NeedsPerson(PersonNeed),
}

/// What a hold does on a poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldVerdict {
    /// Keep holding.
    Wait,
    /// The item waited for is done: clear the hold and let the finish step go.
    Release,
    /// The hold ends without that: the held item fails.
    End(EndCause),
}

/// What a hold whose target stands at `target` does.
pub fn judge(target: TargetStatus) -> HoldVerdict {
    match target {
        TargetStatus::Waiting => HoldVerdict::Wait,
        TargetStatus::Done => HoldVerdict::Release,
        TargetStatus::Missing => HoldVerdict::End(EndCause::Left),
        TargetStatus::Failed(reason) => HoldVerdict::End(EndCause::Failed(reason)),
        TargetStatus::NeedsPerson(need) => HoldVerdict::End(EndCause::NeedsPerson(need)),
    }
}

/// What happens to a held item, in state `holder`, whose hold ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndAction {
    /// It is ready for its finish step: park it as a failed finish now.
    ParkNow,
    /// Its earlier work goes on: keep the reason, and park it once it is ready for its finish
    /// step.
    ParkWhenFinishReady,
}

/// [`EndAction::ParkNow`] exactly when the held item is `approved`, ready for its finish step.
pub fn on_end(holder: QueueState) -> EndAction {
    if holder == QueueState::Approved {
        EndAction::ParkNow
    } else {
        EndAction::ParkWhenFinishReady
    }
}

/// Whether an item may start its finish step: it has no hold pending and no hold that ended
/// waiting to park it.
pub fn may_finish(hold_pending: bool, hold_ended: bool) -> bool {
    !hold_pending && !hold_ended
}

/// The shortest chain of waits from `from` to `to` in `edges` (node -> the nodes that wait for
/// it), both ends included; `None` when `to` can't be reached. A path means `to` can't finish
/// before `from`, so `from` must not wait for `to`.
pub fn wait_path(
    edges: &HashMap<String, Vec<String>>,
    from: &str,
    to: &str,
) -> Option<Vec<String>> {
    let mut parent: HashMap<&str, &str> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::from([from]);
    let mut queue: VecDeque<&str> = VecDeque::from([from]);
    while let Some(node) = queue.pop_front() {
        if node == to {
            let mut path = vec![node];
            while let Some(&prev) = parent.get(path[path.len() - 1]) {
                path.push(prev);
            }
            path.reverse();
            return Some(path.into_iter().map(str::to_string).collect());
        }
        for next in edges.get(node).into_iter().flatten() {
            if seen.insert(next.as_str()) {
                parent.insert(next.as_str(), node);
                queue.push_back(next.as_str());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------
// Conductor's: tickets, the commands and the runner pass
// ---------------------------------------------------------------------------------------

/// A hold on an item's merge (`queue hold --after`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemHold {
    /// The queue item waited for.
    pub item_id: String,
    /// Its ticket, which still names it once the item is removed from the queue.
    pub ticket_id: String,
}

/// The `hold_item_id` and `hold_ticket_id` columns.
pub(super) fn parse_hold(item_id: Option<String>, ticket_id: Option<String>) -> Option<ItemHold> {
    Some(ItemHold {
        item_id: item_id?,
        ticket_id: ticket_id?,
    })
}

/// Where the queue item `target` stands for a hold at `now`; `None` when it isn't in the queue.
pub(super) fn target_status(target: Option<&QueueItem>, now: DateTime<Utc>) -> TargetStatus {
    let Some(target) = target.filter(|t| t.state != QueueState::Cancelled) else {
        return TargetStatus::Missing;
    };
    if target.state.is_done() {
        return TargetStatus::Done;
    }
    match park_kind_at(target, now) {
        Some(ParkKind::Failed) => TargetStatus::Failed(target.parked_reason.clone()),
        Some(ParkKind::SignOff) => TargetStatus::NeedsPerson(PersonNeed::SignOff),
        Some(ParkKind::AlreadyFixed) => TargetStatus::NeedsPerson(PersonNeed::AlreadyFixed),
        Some(ParkKind::NotReady) => TargetStatus::NeedsPerson(PersonNeed::NotReady),
        // Being fixed, waiting behind another item, held for a person to merge, or unfinished.
        Some(ParkKind::BeingFixed | ParkKind::Waiting | ParkKind::Held) | None => {
            TargetStatus::Waiting
        }
    }
}

/// What [`hold_item`] did.
#[derive(Debug, Clone, Serialize)]
pub struct HoldOutcome {
    /// The held item, as it is now.
    pub item: QueueItem,
    /// `<repo>#<n>` of the item its merge waits for.
    pub after: String,
    /// That item is already done: the hold is released at the runner's next poll.
    pub after_done: bool,
    /// `<repo>#<n>` of the item an earlier hold waited for, which this one replaced.
    pub replaced: Option<String>,
}

/// The `state IN (...)` list of the states [`may_hold`] allows.
fn holdable_states_sql() -> String {
    QueueState::ALL
        .into_iter()
        .filter(|s| may_hold(*s).is_ok())
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Hold the merge of the item `spec` names until the item `after_spec` names is done (`queue
/// hold --after`, `conductor_queue_hold`). Refused, with nothing written, for an item that is
/// parked, failed, merging or finished, and when the other item isn't queued, is the item
/// itself, can't merge before it (a cycle through `blocks` edges, `retry --after` waits and other
/// holds) or needs a person now. An item that already merged is accepted, and the hold is
/// released at the runner's next poll. A second hold replaces the first.
pub fn hold_item(conn: &Connection, spec: &str, after_spec: &str) -> Result<HoldOutcome> {
    let item = resolve_item(conn, spec)?;
    let label = item.label();
    if let Err(refusal) = may_hold(item.state) {
        return Err(ConductorError::InvalidInput(match refusal {
            HoldRefusal::FinishStarted => format!(
                "{label} is merging: its merge already started, so it can't be held; cancel \
                 the merge run first"
            ),
            HoldRefusal::Parked => format!(
                "{label} is {}; only an item that hasn't failed can be held. To have a failed \
                 item wait for another, run `conductor queue retry {label} --after <other>`",
                item.shown_state()
            ),
            HoldRefusal::Finished => {
                format!("{label} is {}; it has no merge left to hold", item.state)
            }
        }));
    }
    let target = match resolve_item(conn, after_spec) {
        Ok(t) if t.state != QueueState::Cancelled => t,
        Ok(t) => {
            return Err(ConductorError::InvalidInput(format!(
                "{} was cancelled and isn't queued; queue it first",
                t.label()
            )))
        }
        Err(ConductorError::InvalidInput(e)) => {
            return Err(ConductorError::InvalidInput(format!(
                "{e}; --after takes a queued ticket: queue it first"
            )))
        }
        Err(e) => return Err(e),
    };
    let target_label = target.label();
    if target.id == item.id {
        return Err(ConductorError::InvalidInput(format!(
            "{label}'s merge can't wait for itself"
        )));
    }
    if let Some(path) = cycle(conn, &item, &target)? {
        return Err(ConductorError::InvalidInput(format!(
            "{label} can't wait for {target_label}: {target_label} can't merge before {label} \
             ({})",
            path.join(" -> ")
        )));
    }
    let needs = match judge(target_status(Some(&target), Utc::now())) {
        HoldVerdict::Wait | HoldVerdict::Release => None,
        HoldVerdict::End(EndCause::Left) => Some(format!("{target_label} isn't queued")),
        HoldVerdict::End(EndCause::Failed(_)) => Some(format!(
            "{target_label} failed; retry it, or mark it with `conductor queue fixing \
             {target_label} --note <text>`, first"
        )),
        HoldVerdict::End(EndCause::NeedsPerson(PersonNeed::SignOff)) => Some(format!(
            "{target_label} needs a sign-off; run `conductor queue approve {target_label}` first"
        )),
        HoldVerdict::End(EndCause::NeedsPerson(PersonNeed::AlreadyFixed)) => Some(format!(
            "{target_label}'s run found it already fixed; close it with `conductor queue retry \
             {target_label} --close-as-fixed`, or start it over, first"
        )),
        HoldVerdict::End(EndCause::NeedsPerson(PersonNeed::NotReady)) => Some(format!(
            "{target_label} isn't ready; answer its questions on the ticket, or run `conductor \
             queue approve {target_label}` to start it anyway, first"
        )),
    };
    if let Some(message) = needs {
        return Err(ConductorError::InvalidInput(message));
    }

    let replaced = match &item.hold {
        Some(old) if old.item_id != target.id => Some(ticket_label(conn, &old.ticket_id)?),
        _ => None,
    };
    // Guarded on the state: of a hold and the runner's claim of the merge, only one wins
    // (`claim_merge` refuses a held item in its own transaction). `updated_at` is left alone:
    // the runner matches an unrecorded run to a `running` item by it.
    let n = conn.execute(
        &format!(
            "UPDATE queue_items SET hold_item_id = :t, hold_ticket_id = :tt, hold_ended = NULL \
             WHERE id = :id AND state IN ({})",
            holdable_states_sql()
        ),
        named_params! { ":t": target.id, ":tt": target.ticket_id, ":id": item.id },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "{label} changed while it was being held (its merge may have started); check the \
             queue again"
        )));
    }
    Ok(HoldOutcome {
        item: get_item(conn, &item.id)?,
        after: target_label,
        after_done: target.state.is_done(),
        replaced,
    })
}

/// End the hold on the item `spec` names (`queue hold --clear`), and any reason a hold ended
/// with that hasn't parked it yet. Its merge then starts at its turn.
pub fn clear_hold(conn: &Connection, spec: &str) -> Result<QueueItem> {
    let item = resolve_item(conn, spec)?;
    if item.hold.is_none() && item.hold_ended.is_none() {
        return Err(ConductorError::InvalidInput(format!(
            "{} has no hold on its merge",
            item.label()
        )));
    }
    conn.execute(
        &format!("UPDATE queue_items SET {CLEAR_HOLD_SQL} WHERE id = :id"),
        named_params! { ":id": item.id },
    )?;
    get_item(conn, &item.id)
}

/// Check every hold once per tick ([`judge`]). A hold whose target is done is cleared, so the
/// merge lane takes the item at its turn. One that ended records the reason ([`on_end`]); then
/// every `approved` item with such a reason is parked as a failed merge, with a notification.
/// A `running` or `gated` item isn't touched: its run goes on.
pub(super) fn release_holds(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    report: &mut TickReport,
) -> Result<()> {
    let now = host.now();
    for item in list_items(conn)? {
        let Some(hold) = item.hold.clone() else {
            continue;
        };
        if item.state.is_finished() {
            continue;
        }
        match judge_one(conn, &item, &hold, now) {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => {}
            Err(e) => note_error(
                report,
                format!("checking the hold on {}'s merge: {e}", item.label()),
            ),
        }
    }
    for item in list_items(conn)? {
        let Some(reason) = item.hold_ended.clone() else {
            continue;
        };
        if on_end(item.state) != EndAction::ParkNow {
            continue;
        }
        match park_ended(conn, config, host, &item, &reason) {
            Ok(()) => report.moved.push(item.id.clone()),
            Err(e) => note_error(
                report,
                format!("parking {}, whose hold ended: {e}", item.label()),
            ),
        }
    }
    Ok(())
}

/// [`release_holds`] for one hold. True when it was cleared or ended. Both writes are guarded
/// on the hold, so a `queue hold` written meanwhile wins.
fn judge_one(
    conn: &Connection,
    item: &QueueItem,
    hold: &ItemHold,
    now: DateTime<Utc>,
) -> Result<bool> {
    let target = find_item(conn, &hold.item_id)?;
    let n = match judge(target_status(target.as_ref(), now)) {
        HoldVerdict::Wait => return Ok(false),
        HoldVerdict::Release => conn.execute(
            &format!(
                "UPDATE queue_items SET {CLEAR_HOLD_SQL} WHERE id = :id AND hold_item_id = :t"
            ),
            named_params! { ":id": item.id, ":t": hold.item_id },
        )?,
        HoldVerdict::End(cause) => {
            let target_label = ticket_label(conn, &hold.ticket_id)?;
            let reason = end_reason(&target_label, &item.label(), &cause);
            conn.execute(
                "UPDATE queue_items SET hold_item_id = NULL, hold_ticket_id = NULL, \
                 hold_ended = :r WHERE id = :id AND hold_item_id = :t",
                named_params! { ":r": reason, ":id": item.id, ":t": hold.item_id },
            )?
        }
    };
    Ok(n > 0)
}

/// The reason a held item parks with when its hold ended for `cause`.
pub(super) fn end_reason(target_label: &str, label: &str, cause: &EndCause) -> String {
    let waited = format!("{target_label}, which its merge waited on,");
    match cause {
        EndCause::Left => format!(
            "{target_label}, which its merge waited on, left the queue before it merged; retry \
             {label} to merge it anyway"
        ),
        EndCause::Failed(reason) => format!(
            "{waited} failed: {}",
            reason.as_deref().unwrap_or("no reason given")
        ),
        EndCause::NeedsPerson(PersonNeed::SignOff) => format!("{waited} needs a sign-off"),
        EndCause::NeedsPerson(PersonNeed::AlreadyFixed) => {
            format!("{waited} was found already fixed")
        }
        EndCause::NeedsPerson(PersonNeed::NotReady) => format!("{waited} isn't ready"),
    }
}

/// Park the `approved` `item`, whose hold ended with `reason`, as a failed merge (so `queue
/// retry` offers `merge_again`), notify, and clear the reason.
fn park_ended(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    item: &QueueItem,
    reason: &str,
) -> Result<()> {
    park(
        conn,
        config,
        host,
        item,
        &ParkSpec {
            reason,
            from: ParkedFrom::Merge,
            sign_off_needed: false,
            run_id: None,
            failed_step: None,
            already_fixed: None,
        },
    )?;
    conn.execute(
        &format!("UPDATE queue_items SET {CLEAR_HOLD_SQL} WHERE id = :id"),
        named_params! { ":id": item.id },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLDABLE: [QueueState; 5] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
    ];

    #[test]
    fn may_hold_allows_only_an_item_that_has_not_started_its_finish_step() {
        for state in HOLDABLE {
            assert_eq!(may_hold(state), Ok(()), "{state}");
        }
        for (state, refusal) in [
            (QueueState::Merging, HoldRefusal::FinishStarted),
            (QueueState::Parked, HoldRefusal::Parked),
            (QueueState::Failed, HoldRefusal::Parked),
            (QueueState::Merged, HoldRefusal::Finished),
            (QueueState::Closed, HoldRefusal::Finished),
            (QueueState::Cancelled, HoldRefusal::Finished),
        ] {
            assert_eq!(may_hold(state), Err(refusal), "{state}");
        }
        assert_eq!(
            holdable_states_sql(),
            "'pending', 'ready', 'running', 'gated', 'approved'"
        );
    }

    #[test]
    fn judge_waits_releases_or_ends_by_the_target() {
        assert_eq!(judge(TargetStatus::Waiting), HoldVerdict::Wait);
        assert_eq!(judge(TargetStatus::Done), HoldVerdict::Release);
        assert_eq!(
            judge(TargetStatus::Missing),
            HoldVerdict::End(EndCause::Left)
        );
        assert_eq!(
            judge(TargetStatus::Failed(Some("boom".into()))),
            HoldVerdict::End(EndCause::Failed(Some("boom".into())))
        );
        assert_eq!(
            judge(TargetStatus::Failed(None)),
            HoldVerdict::End(EndCause::Failed(None))
        );
        for need in [
            PersonNeed::SignOff,
            PersonNeed::AlreadyFixed,
            PersonNeed::NotReady,
        ] {
            assert_eq!(
                judge(TargetStatus::NeedsPerson(need)),
                HoldVerdict::End(EndCause::NeedsPerson(need))
            );
        }
    }

    #[test]
    fn on_end_parks_now_only_an_approved_item() {
        assert_eq!(on_end(QueueState::Approved), EndAction::ParkNow);
        for state in [
            QueueState::Pending,
            QueueState::Ready,
            QueueState::Running,
            QueueState::Gated,
            QueueState::Merging,
            QueueState::Parked,
            QueueState::Failed,
            QueueState::Merged,
            QueueState::Closed,
            QueueState::Cancelled,
        ] {
            assert_eq!(on_end(state), EndAction::ParkWhenFinishReady, "{state}");
        }
    }

    #[test]
    fn may_finish_needs_no_hold_and_no_ended_hold() {
        assert!(may_finish(false, false));
        assert!(!may_finish(true, false));
        assert!(!may_finish(false, true));
        assert!(!may_finish(true, true));
    }

    fn edges(pairs: &[(&str, &str)]) -> HashMap<String, Vec<String>> {
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (from, to) in pairs {
            edges
                .entry(from.to_string())
                .or_default()
                .push(to.to_string());
        }
        edges
    }

    #[test]
    fn wait_path_finds_the_shortest_chain_or_none() {
        let e = edges(&[("a", "b"), ("b", "c"), ("c", "d"), ("a", "d"), ("x", "a")]);
        assert_eq!(
            wait_path(&e, "a", "d"),
            Some(vec!["a".to_string(), "d".to_string()])
        );
        assert_eq!(
            wait_path(&e, "b", "d"),
            Some(vec!["b".to_string(), "c".to_string(), "d".to_string()])
        );
        assert_eq!(wait_path(&e, "a", "a"), Some(vec!["a".to_string()]));
        assert_eq!(wait_path(&e, "d", "a"), None);
        assert_eq!(wait_path(&e, "a", "x"), None);
        assert_eq!(wait_path(&e, "nowhere", "a"), None);
        // A cycle in the edges doesn't loop.
        let e = edges(&[("a", "b"), ("b", "a")]);
        assert_eq!(wait_path(&e, "a", "z"), None);
    }

    #[test]
    fn end_reasons_name_the_item_waited_on() {
        assert_eq!(
            end_reason("alpha#2", "alpha#1", &EndCause::Left),
            "alpha#2, which its merge waited on, left the queue before it merged; retry \
             alpha#1 to merge it anyway"
        );
        assert_eq!(
            end_reason("alpha#2", "alpha#1", &EndCause::Failed(Some("boom".into()))),
            "alpha#2, which its merge waited on, failed: boom"
        );
        assert_eq!(
            end_reason(
                "alpha#2",
                "alpha#1",
                &EndCause::NeedsPerson(PersonNeed::SignOff)
            ),
            "alpha#2, which its merge waited on, needs a sign-off"
        );
    }
}
