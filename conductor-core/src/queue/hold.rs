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
//! a retry, a hold keeps the item's state and only gates its merge. runkon holds an item after
//! one other at a time, so an item that waits to be retried can't be held too.
//!
//! The hold is runkon's `after` on the item's merge phase (#4363): runkon keeps the merge back,
//! releases the hold once the other item is done, and parks the item with the reason once its
//! merge is next and the other item won't merge. A hold stored by 0.43 or 0.44, in conductor's
//! payload, is read as a hold and made runkon's at the runner's next poll
//! ([`super::runkon::passes`]).
//!
//! The first section is generic queue logic, on item ids and [`QueueState`]s only: whether an
//! item may be held, what a hold's target means for it, what happens when a hold ends, whether
//! an item may start its finish step, and the search for a chain of waits. The second section is
//! conductor's: items are tickets with PRs and the commands resolve `<repo>#<n>`.

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::after::{cycle, ticket_label};
use super::parking::{park_kind_at, ParkKind};
use super::{get_item, resolve_item, QueueItem, QueueState};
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
        | QueueState::Approved
        | QueueState::Preparing
        | QueueState::Prepared => Ok(()),
        QueueState::Merging => Err(HoldRefusal::FinishStarted),
        QueueState::Parked | QueueState::Failed => Err(HoldRefusal::Parked),
        QueueState::Merged | QueueState::Closed | QueueState::HandedOff | QueueState::Cancelled => {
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

/// [`EndAction::ParkNow`] exactly when the held item is `approved` or `prepared`, ready for its
/// finish step (#4217).
pub fn on_end(holder: QueueState) -> EndAction {
    if holder.awaits_merge() {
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
// Conductor's: tickets and the commands
// ---------------------------------------------------------------------------------------

/// A hold on an item's merge (`queue hold --after`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemHold {
    /// The queue item waited for.
    pub item_id: String,
    /// Its ticket, which still names it once the item is removed from the queue.
    pub ticket_id: String,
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
        Some(ParkKind::NotReady | ParkKind::StartHeld) => {
            TargetStatus::NeedsPerson(PersonNeed::NotReady)
        }
        // Being fixed, waiting behind another item, held for a person to merge, settling before
        // its re-check (#4220), waiting for the runner's retry of its merge (#4265), or
        // unfinished.
        Some(
            ParkKind::BeingFixed
            | ParkKind::Waiting
            | ParkKind::Held
            | ParkKind::Settling
            | ParkKind::TransientRetry,
        )
        | None => TargetStatus::Waiting,
    }
}

/// What [`hold_item`] did.
#[derive(Debug, Clone, Serialize)]
pub struct HoldOutcome {
    /// The held item, as it is now.
    pub item: QueueItem,
    /// `<repo>#<n>` of the item its merge waits for.
    pub after: String,
    /// That item is already done: the hold doesn't keep the merge back.
    pub after_done: bool,
    /// `<repo>#<n>` of the item an earlier hold waited for, which this one replaced.
    pub replaced: Option<String>,
}

/// Hold the merge of the item `spec` names until the item `after_spec` names is done (`queue
/// hold --after`, `conductor_queue_hold`). Refused, with nothing written, for an item that is
/// parked, failed, merging or finished, and when the other item isn't queued, is the item
/// itself, can't merge before it (a cycle through `blocks` edges, `retry --after` waits and other
/// holds) or needs a person now. An item that already merged is accepted, and the hold
/// doesn't keep the merge back. A second hold replaces the first.
pub fn hold_item(conn: &Connection, spec: &str, after_spec: &str) -> Result<HoldOutcome> {
    hold_item_at(conn, spec, after_spec, Utc::now())
}

/// [`hold_item`], as a change made at `now`.
pub fn hold_item_at(
    conn: &Connection,
    spec: &str,
    after_spec: &str,
    now: DateTime<Utc>,
) -> Result<HoldOutcome> {
    let item = resolve_item(conn, spec)?;
    may_hold_item(&item)?;
    let target = match resolve_item(conn, after_spec) {
        Ok(t) => t,
        Err(ConductorError::InvalidInput(e)) => {
            return Err(ConductorError::InvalidInput(format!(
                "{e}; --after takes a queued ticket: queue it first"
            )))
        }
        Err(e) => return Err(e),
    };
    check_hold(conn, &item, &target, now)?;
    let target_label = target.label();

    let replaced = match &item.hold {
        Some(old) if old.item_id != target.id => Some(ticket_label(conn, &old.ticket_id)?),
        _ => None,
    };
    super::change::hold_merge(conn, &item, &target, now)?;
    Ok(HoldOutcome {
        item: get_item(conn, &item.id)?,
        after: target_label,
        after_done: target.state.is_done(),
        replaced,
    })
}

/// Refuse to hold `item` when [`may_hold`] doesn't allow it.
fn may_hold_item(item: &QueueItem) -> Result<()> {
    let label = item.label();
    let Err(refusal) = may_hold(item.state) else {
        return Ok(());
    };
    Err(ConductorError::InvalidInput(match refusal {
        HoldRefusal::FinishStarted => format!(
            "{label} is merging: its merge already started, so it can't be held; cancel the \
             merge run first"
        ),
        HoldRefusal::Parked => format!(
            "{label} is {}; only an item that hasn't failed can be held. To have a failed item \
             wait for another, run `conductor queue retry {label} --after <other>`",
            item.shown_state()
        ),
        HoldRefusal::Finished => {
            format!("{label} is {}; it has no merge left to hold", item.state)
        }
    }))
}

/// Conductor's refusals of a hold of `item`'s merge until `target` is done, beyond runkon's: an
/// item that may not be held, a cancelled target, the item itself, a target that can't merge
/// before it (a cycle through `blocks` edges, `retry --after` waits and other holds) or needs a
/// person now, and an item that waits to be retried after another. A `target` that is done is
/// accepted. The CLI, MCP and `POST /api/queue/{item}/after` all ask this.
pub(super) fn check_hold(
    conn: &Connection,
    item: &QueueItem,
    target: &QueueItem,
    now: DateTime<Utc>,
) -> Result<()> {
    may_hold_item(item)?;
    let (label, target_label) = (item.label(), target.label());
    if target.state == QueueState::Cancelled {
        return Err(ConductorError::InvalidInput(format!(
            "{target_label} was cancelled and isn't queued; queue it first"
        )));
    }
    if target.id == item.id {
        return Err(ConductorError::InvalidInput(format!(
            "{label}'s merge can't wait for itself"
        )));
    }
    if let Some(path) = cycle(conn, item, target)? {
        return Err(ConductorError::InvalidInput(format!(
            "{label} can't wait for {target_label}: {target_label} can't merge before {label} \
             ({})",
            path.join(" -> ")
        )));
    }
    let needs = match judge(target_status(Some(target), now)) {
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
    // runkon holds an item after one other item at a time.
    if let Some(after) = &item.after {
        return Err(ConductorError::InvalidInput(format!(
            "{label} waits to be retried after {}; hold its merge once that retry is made",
            ticket_label(conn, &after.ticket_id)?
        )));
    }
    Ok(())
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
    super::change::release_hold(conn, &item)?;
    get_item(conn, &item.id)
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

#[cfg(test)]
mod tests {
    use super::*;

    const HOLDABLE: [QueueState; 7] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Preparing,
        QueueState::Prepared,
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
        assert_eq!(on_end(QueueState::Prepared), EndAction::ParkNow);
        assert_eq!(
            on_end(QueueState::Preparing),
            EndAction::ParkWhenFinishReady
        );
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
