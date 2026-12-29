//! Checking a ticket that hasn't started again (`queue recheck`, #4303), whatever its ready check
//! ([`super::check`]) said: passed, failed to run, overridden or not ready.
//!
//! The stored verdict is forgotten and the check is due at once. The item keeps its place in the
//! queue and its blockers, and doesn't start before the check ends. Nothing else of it changes. An
//! edit to a ticket that passed starts no check by itself; this is how a person asks for one.
//!
//! What can't be checked again is refused with a [`RecheckRefusal`], and nothing is written. A
//! check that is already due or running is left as it is ([`RecheckStatus`]).
//!
//! `queue retry` on a ticket held as not ready ([`RetryAction::CheckAgain`]) does the same to it,
//! through the same [`check::make_due`].
//!
//! [`RetryAction::CheckAgain`]: super::RetryAction::CheckAgain

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Serialize;

use super::actor::{record_on_item, Caller, QueueActionKind};
use super::check::{self, CheckState};
use super::parking::{self, park_kind, ParkKind};
use super::retry::{picked_up, refusal_reasons};
use super::store::{remap, Stores};
use super::watch::{authorize, AgentAction};
use super::{find_item, get_item, resolve_item, QueueItem, QueueState};
use crate::config::Config;
use crate::error::{ConductorError, Result};

refusal_reasons! {
    /// Why a recheck was refused.
    RecheckRefusalReason {
        /// No queue item has the ID.
        NotFound => "queue_item_not_found",
        /// The item is merged, closed or cancelled.
        Finished => "queue_item_finished",
        /// Work on the item has started, or the runner is starting it now.
        Started => "queue_item_started",
        /// The item's repo has `queue_check = false`.
        CheckOff => "queue_check_off",
        /// The item was added without the check (`--no-check`).
        NotChecked => "queue_item_not_checked",
        /// The check was skipped: the ticket had a worktree or a PR already.
        Skipped => "queue_check_skipped",
        /// The item kept changing while it was written.
        Changed => "queue_item_changed",
    }
}

/// A refused recheck. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecheckRefusal {
    pub reason: RecheckRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

fn refusal(reason: RecheckRefusalReason, message: String) -> ConductorError {
    ConductorError::QueueRecheckRefused(Box::new(RecheckRefusal { reason, message }))
}

/// What a recheck did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RecheckStatus {
    /// The verdict is forgotten and the check is due now.
    Due,
    /// Nothing changed: the check was due already.
    AlreadyDue,
    /// Nothing changed: the check is running.
    Checking,
}

impl RecheckStatus {
    /// Its name in JSON.
    pub fn name(self) -> String {
        super::actor::serde_name(&self)
    }
}

/// What [`recheck_item`] did, and the item after it.
#[derive(Debug, Clone)]
pub struct RecheckOutcome {
    pub item: QueueItem,
    pub status: RecheckStatus,
}

impl RecheckOutcome {
    /// What happens now, in words for a person. The CLI, MCP and the web API all show it.
    pub fn message(&self, runner_running: bool) -> String {
        let label = self.item.label();
        match self.status {
            RecheckStatus::Due => format!(
                "Checking {label} again: its ticket is checked before it starts, and it keeps its \
                 place in the queue.{}",
                picked_up("it", runner_running)
            ),
            RecheckStatus::AlreadyDue => format!(
                "Nothing changed: {label}'s check is already due, and it doesn't start before the \
                 check ends.{}",
                picked_up("it", runner_running)
            ),
            RecheckStatus::Checking => {
                let run = self.item.check.as_ref().and_then(|c| c.run_id.as_deref());
                let run = run.map(|run| format!(" (run {run})")).unwrap_or_default();
                format!(
                    "Nothing changed: {label}'s ticket is being checked now{run}, and it doesn't \
                     start before the check ends."
                )
            }
        }
    }
}

/// Check the ticket of the item `spec` names (see [`resolve_item`]) again (`conductor queue
/// recheck`, `conductor_queue_recheck`). A recheck that isn't refused is recorded as the caller's
/// action (#4004), with what came of it as the detail. An agent's needs `answer_holds` in the watch
/// mode and the repo's policy (#3999).
pub fn recheck_item(
    conn: &Connection,
    config: &Config,
    spec: &str,
    caller: impl Into<Caller>,
) -> Result<RecheckOutcome> {
    recheck_item_at(conn, config, spec, Utc::now(), caller)
}

/// [`recheck_item`], as a change made at `now`.
pub fn recheck_item_at(
    conn: &Connection,
    config: &Config,
    spec: &str,
    now: DateTime<Utc>,
    caller: impl Into<Caller>,
) -> Result<RecheckOutcome> {
    recheck_loaded(conn, config, &resolve_item(conn, spec)?, now, caller.into())
}

/// [`recheck_item`] for the item whose ID is exactly `item_id`.
pub fn recheck_item_by_id(
    conn: &Connection,
    config: &Config,
    item_id: &str,
    caller: impl Into<Caller>,
) -> Result<RecheckOutcome> {
    let item = find_item(conn, item_id)?.ok_or_else(|| {
        refusal(
            RecheckRefusalReason::NotFound,
            format!("queue item {item_id} not found; it may have been removed from the queue"),
        )
    })?;
    recheck_loaded(conn, config, &item, Utc::now(), caller.into())
}

fn recheck_loaded(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    now: DateTime<Utc>,
    caller: Caller,
) -> Result<RecheckOutcome> {
    // Before the check is made due, so a refusal changes nothing (#3999). Only a person acts on
    // a ticket held before it starts (#4600).
    let action = if park_kind(item) == Some(ParkKind::StartHeld) {
        AgentAction::StartHeldTicket {
            triage: crate::queue::start_hold::has_triage(&item.start_holds),
        }
    } else {
        AgentAction::Recheck
    };
    authorize(conn, &caller, Some(&item.repo_id), &action, now)?;
    let outcome = recheck_unrecorded(conn, config, item, now)?;
    let detail = Some(outcome.status.name());
    record_on_item(
        conn,
        caller.actor,
        QueueActionKind::Recheck,
        item,
        detail,
        None,
        now,
    );
    Ok(outcome)
}

/// The recheck itself, without the agent's permission or the record: [`recheck_item`] and
/// `queue answer` ([`super::answer`]) do those.
pub(super) fn recheck_unrecorded(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    now: DateTime<Utc>,
) -> Result<RecheckOutcome> {
    let check_on = config.queue_check_enabled(&item.repo_slug);
    // Judged on the item as it is at the write: the runner may have moved it since it was read.
    let written = Stores::on(conn)?.try_update_row(conn, &item.id, now, |stored, view| {
        // A parked item isn't being started, whatever is left of its last claim.
        let claimed = !stored.is_parked() && stored.has_live_claim(now);
        let status = judge(view, check_on, claimed)?;
        if status != RecheckStatus::Due {
            return Ok((status, false));
        }
        // Forgotten first: a verdict that still matched would end the check without a run.
        check::delete_verdict(conn, &view.ticket_id)?;
        let mut due = view.clone();
        check::make_due(&mut due);
        due.updated_at = now.to_rfc3339();
        *stored = remap(conn, stored, &due, now)?;
        let left_park = matches!(
            park_kind(view),
            Some(ParkKind::NotReady | ParkKind::Settling)
        );
        Ok((status, left_park))
    })?;
    let Some((status, left_park)) = written else {
        return Err(refusal(
            RecheckRefusalReason::Changed,
            format!(
                "{} changed while its check was being made due; check the queue again",
                item.label()
            ),
        ));
    };
    if status == RecheckStatus::Due {
        // The recheck is recorded, so a failure here is no error of it: the runner reconciles on
        // every poll, and its next poll sees the check without being woken.
        if left_park {
            if let Err(e) = parking::reconcile_parked(conn) {
                tracing::warn!("queue: releasing the items behind {}: {e}", item.label());
            }
        }
        if let Err(e) = crate::db::raise_wake(conn) {
            tracing::warn!("queue: waking the runner to check {}: {e}", item.label());
        }
    }
    Ok(RecheckOutcome {
        item: get_item(conn, &item.id)?,
        status,
    })
}

/// What a recheck of `item` does, or why it is refused. `check_on`: its repo's tickets are checked.
/// `claimed`: the runner has a claim on it, so it is starting something for it now.
pub(super) fn judge(item: &QueueItem, check_on: bool, claimed: bool) -> Result<RecheckStatus> {
    use CheckState::{Checking, Due, Failed, Held, Overridden, Passed, Skipped};
    use RecheckRefusalReason as Reason;

    let label = item.label();
    if item.state.is_finished() {
        return Err(refusal(
            Reason::Finished,
            format!("{label} is {}, so there is nothing to check", item.state),
        ));
    }
    if let Some(why) = started(item) {
        return Err(refusal(Reason::Started, why));
    }
    if !check_on {
        let slug = &item.repo_slug;
        return Err(refusal(
            Reason::CheckOff,
            format!(
                "{label} can't be checked: `[repos.{slug}] queue_check = false` turns the ready \
                 check off for its repo"
            ),
        ));
    }
    match item.check_state() {
        None => Err(refusal(
            Reason::NotChecked,
            format!(
                "{label} was added without the ready check (`--no-check`); to have it checked, \
                 remove it from the queue and add it again"
            ),
        )),
        Some(Skipped) => Err(refusal(
            Reason::Skipped,
            format!(
                "{label}'s check was skipped, because its ticket already had a worktree or a PR; \
                 such a ticket isn't checked"
            ),
        )),
        Some(Due) => Ok(RecheckStatus::AlreadyDue),
        Some(Checking) => Ok(RecheckStatus::Checking),
        Some(Passed | Held | Failed | Overridden) if claimed => Err(refusal(
            Reason::Started,
            format!(
                "{label} is being started; only a ticket that hasn't started can be checked again"
            ),
        )),
        Some(Passed | Held | Failed | Overridden) => Ok(RecheckStatus::Due),
    }
}

/// Why `item` counts as started; `None` when it hasn't started. An item that has a worktree has:
/// its check would only be skipped.
fn started(item: &QueueItem) -> Option<String> {
    const ONLY: &str = "only a ticket that hasn't started can be checked again";
    let label = item.label();
    let kind = park_kind(item);
    if kind == Some(ParkKind::Failed) {
        return Some(format!(
            "{label} failed, and {ONLY}; retry it with `conductor queue retry {label}`"
        ));
    }
    let waits_to_start = matches!(item.state, QueueState::Pending | QueueState::Ready)
        || matches!(
            kind,
            Some(
                ParkKind::NotReady
                    | ParkKind::Settling
                    | ParkKind::Waiting
                    | ParkKind::StartHeld
            )
        );
    if !waits_to_start {
        return Some(format!("{label} is {}, and {ONLY}", item.shown_state()));
    }
    if item.after.is_some() {
        return Some(format!(
            "{label} failed and waits for another item to merge before its retry, and {ONLY}"
        ));
    }
    let has_work = item.workflow_run_id.is_some()
        || item.prepare_run_id.is_some()
        || item.merge_run_id.is_some()
        || item.worktree_id.is_some()
        || item.pr_number.is_some();
    has_work.then(|| {
        format!(
            "{label} has a run, a worktree or a PR from an earlier start, and {ONLY}: it goes on \
             from there without a check"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{insert_item, ParkedFrom, RetryAction, RetryAfter};
    use crate::test_helpers::{create_test_conn, queue_fixture::check};

    /// A pending item whose check is in `state`, changed by `change`.
    fn item(state: Option<CheckState>, change: impl Fn(&mut QueueItem)) -> QueueItem {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        let mut item = get_item(&conn, &id).unwrap();
        item.check = state.map(check);
        change(&mut item);
        item
    }

    fn code(judged: Result<RecheckStatus>) -> &'static str {
        match judged {
            Err(ConductorError::QueueRecheckRefused(r)) => r.reason.code(),
            other => panic!("not a recheck refusal: {other:?}"),
        }
    }

    #[test]
    fn every_check_state_is_judged() {
        use CheckState::*;
        for (state, want) in [
            (Passed, RecheckStatus::Due),
            (Held, RecheckStatus::Due),
            (Failed, RecheckStatus::Due),
            (Overridden, RecheckStatus::Due),
            (Due, RecheckStatus::AlreadyDue),
            (Checking, RecheckStatus::Checking),
        ] {
            let judged = judge(&item(Some(state), |_| {}), true, false).unwrap();
            assert_eq!(judged, want, "{state}");
        }
        let skipped = item(Some(Skipped), |_| {});
        assert_eq!(code(judge(&skipped, true, false)), "queue_check_skipped");
        let unchecked = item(None, |_| {});
        assert_eq!(
            code(judge(&unchecked, true, false)),
            "queue_item_not_checked"
        );
    }

    #[test]
    fn an_item_the_runner_has_a_claim_on_is_being_started_or_checked() {
        let passed = item(Some(CheckState::Passed), |_| {});
        assert_eq!(code(judge(&passed, true, true)), "queue_item_started");
        // The claim of a check about to start or running is no start of the ticket.
        for (state, want) in [
            (CheckState::Due, RecheckStatus::AlreadyDue),
            (CheckState::Checking, RecheckStatus::Checking),
        ] {
            let item = item(Some(state), |_| {});
            assert_eq!(judge(&item, true, true).unwrap(), want);
        }
    }

    #[test]
    fn anything_a_start_left_counts_as_started() {
        type Change = fn(&mut QueueItem);
        let changes: [Change; 6] = [
            |i| i.workflow_run_id = Some("run".into()),
            |i| i.prepare_run_id = Some("run".into()),
            |i| i.merge_run_id = Some("run".into()),
            |i| i.worktree_id = Some("w".into()),
            |i| i.pr_number = Some(7),
            |i| {
                i.after = Some(RetryAfter {
                    item_id: "other".into(),
                    ticket_id: "t".into(),
                    action: RetryAction::StartOver,
                })
            },
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let item = item(Some(CheckState::Passed), change);
            assert_eq!(code(judge(&item, true, false)), "queue_item_started", "{n}");
        }
        for state in QueueState::ALL {
            let item = item(Some(CheckState::Passed), |i| i.state = state);
            let judged = judge(&item, true, false);
            match state {
                QueueState::Pending | QueueState::Ready => {
                    assert_eq!(judged.unwrap(), RecheckStatus::Due)
                }
                _ if state.is_finished() => assert_eq!(code(judged), "queue_item_finished"),
                _ => assert_eq!(code(judged), "queue_item_started", "{state}"),
            }
        }
    }

    #[test]
    fn a_failed_item_is_sent_to_queue_retry() {
        let failed = item(Some(CheckState::Passed), |i| {
            i.state = QueueState::Parked;
            i.parked_from = Some(ParkedFrom::Run);
        });
        let refused = judge(&failed, true, false).unwrap_err().to_string();
        let label = failed.label();
        assert!(
            refused.contains(&format!("`conductor queue retry {label}`")),
            "{refused}"
        );
    }

    #[test]
    fn the_message_says_what_happens_now() {
        let outcome = |state, status| RecheckOutcome {
            item: item(Some(state), |i| {
                if let Some(check) = &mut i.check {
                    check.run_id = Some("run1".into());
                }
            }),
            status,
        };
        let due = outcome(CheckState::Due, RecheckStatus::Due);
        assert!(due.message(true).contains("at its next poll"));
        assert!(due.message(false).contains("conductor queue run"));
        let already = outcome(CheckState::Due, RecheckStatus::AlreadyDue).message(true);
        assert!(already.starts_with("Nothing changed: "), "{already}");
        assert!(already.contains("already due"), "{already}");
        let checking = outcome(CheckState::Checking, RecheckStatus::Checking).message(true);
        assert!(checking.starts_with("Nothing changed: "), "{checking}");
        assert!(checking.contains("(run run1)"), "{checking}");
    }
}
