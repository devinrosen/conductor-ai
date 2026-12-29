//! `queue approve`, and which items may not be removed. The other commands that change the queue are
//! in [`super::change`].

use chrono::{DateTime, Utc};
use runkon_queue::PhaseState;
use rusqlite::{named_params, Connection, OptionalExtension};

use super::actor::{record_on_item, Caller, QueueActionKind};
use super::check;
use super::parking::{self, hold_reason, park_kind, ParkKind};
use super::start_hold::{self, StartApproval};
use super::store::{Row, Stores};
use super::watch::{authorize, AgentAction};
use super::{
    clear_park, get_item, item_workflow_def, readiness, runner, MergeLookup, QueueItem, QueueState,
    SignOff, WaitingOn,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;
use crate::workflow::manager::lease::ExpiredLeases;
use crate::workflow::{classify_run, get_workflow_run, RunClass};

/// The error for removing `item` while a run, gate or merge is in flight for it, or while it
/// is active with no run recorded yet. Leases are read at `now`.
pub(super) fn in_flight_error(
    conn: &Connection,
    item: &QueueItem,
    now: DateTime<Utc>,
) -> Result<ConductorError> {
    let label = item.label();
    let died = match readiness::own_run_id(item) {
        Some(run_id) => engine_died(conn, run_id, now)?,
        None => false,
    };
    Ok(ConductorError::InvalidInput(if died {
        format!(
            "{label} is {} and its run's engine died; start the queue runner to resume the run, \
             then cancel it before removing the item from the queue",
            item.state
        )
    } else if item.state.is_active() {
        format!(
            "{label} is {}; cancel its run before removing it from the queue",
            item.state
        )
    } else if check::is_checking(item) {
        format!(
            "{label}'s ticket is being checked; wait until the check has ended, or cancel its run, \
             before removing it from the queue"
        )
    } else if item.state == QueueState::Parked {
        format!("{label}'s run hasn't ended; cancel it before removing the item from the queue")
    } else {
        format!("{label} is being started; cancel its run before removing it from the queue")
    }))
}

/// Whether the engine of the unfinished run `run_id` is gone, so that the queue runner resumes it.
/// Its lease is compared against `now`.
fn engine_died(conn: &Connection, run_id: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT status = 'needs_resume' OR (status IN ('running', 'waiting') \
                   AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND {}) \
                 FROM workflow_runs WHERE id = :id",
                ExpiredLeases::from_system().sql().replace(
                    "datetime('now')",
                    &format!("datetime('{}')", now.to_rfc3339())
                )
            ),
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether `item`'s own run (see [`readiness::own_run_id`]) has ended: cancelled, completed,
/// stopped, failed with no usage-limit resume coming, or its row deleted. False when the run is
/// live or waiting at a gate, when its engine died (the runner resumes it), when a resume is
/// pending, and when the item has no run recorded (the runner may be about to start it).
fn own_run_ended(conn: &Connection, item: &QueueItem) -> Result<bool> {
    let Some(run_id) = readiness::own_run_id(item) else {
        return Ok(false);
    };
    Ok(match classify_run(conn, run_id)? {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => false,
        RunClass::Completed
        | RunClass::Cancelled
        | RunClass::Stopped { .. }
        | RunClass::Failed {
            pending_resume: false,
            ..
        }
        | RunClass::Missing => true,
    })
}

/// Refuse to remove `item` for conductor's own reasons, which runkon doesn't know: its merge may
/// start (`approved` or `prepared`, unless it is held, #3933), or it is active and its own run
/// hasn't ended (see [`own_run_ended`]), such as one that is resumed after a usage limit.
/// Leases are read at `now`.
pub(super) fn check_removal(conn: &Connection, item: &QueueItem, now: DateTime<Utc>) -> Result<()> {
    if keeps_item(conn, item)? {
        return Err(in_flight_error(conn, item, now)?);
    }
    Ok(())
}

fn keeps_item(conn: &Connection, item: &QueueItem) -> Result<bool> {
    if item.state.awaits_merge() {
        return Ok(item.may_finish());
    }
    Ok(item.state.is_active() && !own_run_ended(conn, item)?)
}

/// A run, gate or merge is in flight for `row`'s item, or the runner is starting one, its ticket's
/// check included: `queue remove` refuses it. [`check_removal`], and what runkon's own removal
/// refuses, for a `queue clear` that only lists. A claim counts while it is live at `now`.
pub(super) fn in_flight(conn: &Connection, row: &Row, now: DateTime<Utc>) -> Result<bool> {
    if keeps_item(conn, &row.view)? {
        return Ok(true);
    }
    let (run_id, resumes) = match &row.item.phase {
        PhaseState::InPhase { run_id, resume, .. } => (run_id.as_deref(), resume.is_some()),
        _ => (None, false),
    };
    let parked_run = || row.item.park.as_ref().and_then(|park| park.reason.run_id());
    let run = match run_id.or_else(parked_run) {
        Some(run_id) => get_workflow_run(conn, run_id)?,
        None => None,
    };
    if run.as_ref().is_some_and(|run| !run.status.is_terminal()) {
        return Ok(true);
    }
    let claim = row.item.claim.as_ref();
    let Some(claim) = claim.filter(|_| row.item.has_live_claim(now)) else {
        return Ok(false);
    };
    // One that ended under the claim is one the runner hasn't noticed yet.
    let ended = run
        .filter(|_| !resumes)
        .and_then(|run| parse_time(run.ended_at.as_deref()?));
    Ok(ended.is_none_or(|ended| ended < claim.since))
}

/// What [`approve_item`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    /// The item, as it is now.
    pub item: QueueItem,
    /// Its check had held it as not ready, and it starts anyway.
    pub check_overridden: bool,
    /// The blockers it starts without, each with why it held the item (#4324).
    pub passed_over: Vec<String>,
    /// It was held for its author (#4600), and a person read it and starts it.
    pub author_approved: bool,
}

/// Record a person's sign-off on a parked item: the item goes back to `approved`, and the
/// runner reruns `prepare-merge` (#4217), or `verify-and-merge` in a repo without the split, with
/// the sign-off. Refused unless the item is parked waiting for sign-off, and when that workflow
/// has no `sign_off` input (a `verify-and-merge` older than template 1.5.0): the rerun would fail
/// on the unknown input. The one path `queue approve` and `conductor_queue_approve` share.
///
/// Only for a `verify-and-merge` older than the `ask_sign_off` input (#3846); a newer one asks at
/// its own gate. `docs/queue.md` says when this can be removed.
///
/// An item its check held as not ready (#3872) is started anyway instead: its check becomes
/// `overridden`, it goes back to `pending` and its dependents are released. The returned item is
/// then `pending`, not `approved`. So is one settling after an edit during its check (#4220).
///
/// A `pending` item held only by blockers that aren't synced tickets (#4324) is started without
/// them: the answer is stored for exactly those, so one added later holds the item again. The same
/// goes for a not-ready item with only such blockers, in one call. A blocker that is a synced
/// ticket is never passed over: it refuses a `pending` item. `lookup` says which blockers are done.
///
/// An approval is recorded as the caller's action (#4004), with what it did as the detail:
/// `sign_off`, `start_anyway` or `pass_over`. An agent's sign-off needs the `pipeline` gate kind in
/// the watch mode and the repo's policy; starting a held ticket anyway is a person's (#3999).
pub fn approve_item(
    conn: &Connection,
    config: &Config,
    spec: &str,
    lookup: &dyn MergeLookup,
    caller: impl Into<Caller>,
) -> Result<Approval> {
    let caller = caller.into();
    // Each branch is checked before its first write, so an agent's refusal changes nothing (#3999).
    let check = |item: &QueueItem, action: AgentAction| {
        authorize(conn, &caller, Some(&item.repo_id), &action, Utc::now()).map(|_| ())
    };
    let approval = approve_unrecorded(conn, config, spec, lookup, &check)?;
    let detail = if approval.check_overridden || approval.author_approved {
        "start_anyway"
    } else if !approval.passed_over.is_empty() {
        "pass_over"
    } else {
        "sign_off"
    };
    let detail = Some(detail.to_string());
    let item = &approval.item;
    record_on_item(
        conn,
        caller.actor,
        QueueActionKind::Approve,
        item,
        detail,
        None,
        Utc::now(),
    );
    Ok(approval)
}

/// [`approve_item`] without the record of who approved.
fn approve_unrecorded(
    conn: &Connection,
    config: &Config,
    spec: &str,
    lookup: &dyn MergeLookup,
    check: &dyn Fn(&QueueItem, AgentAction) -> Result<()>,
) -> Result<Approval> {
    let item = super::resolve_item(conn, spec)?;
    if park_kind(&item) == Some(ParkKind::StartHeld) {
        return approve_start_hold(conn, config, &item, lookup, check);
    }
    if matches!(
        park_kind(&item),
        Some(ParkKind::NotReady | ParkKind::Settling)
    ) {
        check(&item, AgentAction::StartAnyway)?;
        let blockers = readiness::evaluate(conn, config, &item, lookup)?.waiting_on;
        if !check::override_hold(conn, &item.id)? {
            return Err(changed_meanwhile(&item));
        }
        // With a synced blocker among them the item waits anyway, so nothing is passed over.
        let only_unresolved = blockers.iter().all(WaitingOn::is_unresolved);
        let passed = only_unresolved && pass_over_all(conn, &item, &blockers)?;
        return Ok(Approval {
            item: get_item(conn, &item.id)?,
            check_overridden: true,
            passed_over: if passed { described(&blockers) } else { vec![] },
            author_approved: false,
        });
    }
    if item.state == QueueState::Pending && item.after.is_none() && !check::awaits_check(&item) {
        let blockers = readiness::evaluate(conn, config, &item, lookup)?.waiting_on;
        let synced: Vec<String> = blockers
            .iter()
            .filter(|w| !w.is_unresolved())
            .map(WaitingOn::label)
            .collect();
        if !synced.is_empty() {
            return Err(ConductorError::InvalidInput(format!(
                "{} can't be approved: it waits for {}, and only a blocker that isn't a synced \
                 ticket can be passed over; it starts once its blockers are done",
                item.label(),
                synced.join(", ")
            )));
        }
        if !blockers.is_empty() {
            check(&item, AgentAction::StartAnyway)?;
            if !pass_over_all(conn, &item, &blockers)? {
                return Err(changed_meanwhile(&item));
            }
            return Ok(Approval {
                item: get_item(conn, &item.id)?,
                check_overridden: false,
                passed_over: described(&blockers),
                author_approved: false,
            });
        }
    }
    if item.state != QueueState::Parked || item.sign_off != Some(SignOff::Needed) {
        let reason = item.parked_reason.as_deref().unwrap_or("no reason given");
        let why = match park_kind(&item) {
            Some(ParkKind::Failed) => format!("it failed for another reason ({reason})"),
            Some(ParkKind::Waiting) => format!("it is held back by another item ({reason})"),
            Some(ParkKind::BeingFixed) => format!(
                "it failed ({reason}) and is marked as being fixed; retry it once it is fixed"
            ),
            Some(ParkKind::TransientRetry) => format!(
                "its merge failed on a transient GitHub error ({reason}), and the runner runs it \
                 again itself at {}; run `conductor queue retry {}` to run it now",
                item.transient_retry_local().unwrap_or_default(),
                item.label()
            ),
            Some(ParkKind::AlreadyFixed) => format!(
                "its run found it already fixed; run `conductor queue retry {} --close-as-fixed` \
                 to close it",
                item.label()
            ),
            Some(ParkKind::Held) => format!(
                "it is held for a person to merge its PR ({}); it leaves the queue when the PR \
                 merges or closes",
                hold_reason(&item).unwrap_or("no reason given")
            ),
            _ if item.state == QueueState::HandedOff => format!(
                "it is handed off, and a person merges its PR ({}); it becomes merged when the PR \
                 merges",
                item.handed_off.as_deref().unwrap_or("no reason given")
            ),
            _ if check::awaits_check(&item) => {
                "it is waiting for its check that the ticket is ready".to_string()
            }
            _ => format!("it is {}, not waiting for a sign-off", item.state),
        };
        return Err(ConductorError::InvalidInput(format!(
            "{} can't be approved: {why}",
            item.label()
        )));
    }
    check(&item, AgentAction::SignOff)?;
    // A sign-off asked for during prepare is passed to `prepare-merge` (#4217).
    let workflow = if item.prepare_run_id.is_some() && item.merge_run_id.is_none() {
        runner::PREPARE_WORKFLOW
    } else {
        runner::MERGE_WORKFLOW
    };
    let def = item_workflow_def(conn, config, &item, workflow)?;
    if !def.inputs.iter().any(|i| i.name == "sign_off") {
        return Err(ConductorError::InvalidInput(format!(
            "{}'s {workflow} workflow has no `sign_off` input, so the queue can't pass the \
             sign-off to it: update it from the template (v1.5.0 or later), or approve the PR on \
             GitHub and run it by hand with confirm=true",
            item.repo_slug,
        )));
    }
    // Checked again on the stored item, so a runner moving the item meanwhile wins.
    let approved = Stores::on(conn)?.update_view(conn, &item.id, Utc::now(), |now| {
        if now.state != QueueState::Parked || now.sign_off != Some(SignOff::Needed) {
            return Ok(false);
        }
        now.state = QueueState::Approved;
        now.sign_off = Some(SignOff::Given);
        clear_park(now);
        Ok(true)
    })?;
    if !approved {
        return Err(changed_meanwhile(&item));
    }
    // Its dependents were parked behind the sign-off; they wait on the merge now.
    parking::reconcile_parked(conn)?;
    Ok(Approval {
        item: get_item(conn, &item.id)?,
        check_overridden: false,
        passed_over: vec![],
        author_approved: false,
    })
}

/// A person's `queue approve` of `item`, held before it starts (#4600). An agent is refused. With
/// the label `needs-triage` on, a person is refused too, with the command that takes it off. Else
/// the ticket is read from GitHub again, and the approval is stored for that title and body: a
/// later change holds the ticket again. The runner starts it at its next read; with the ready
/// check on, the check runs first, since the person vouched for the author's text and not for
/// its readiness.
fn approve_start_hold(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn MergeLookup,
    check: &dyn Fn(&QueueItem, AgentAction) -> Result<()>,
) -> Result<Approval> {
    let label = item.label();
    let triage = start_hold::has_triage(&item.start_holds);
    check(item, AgentAction::StartHeldTicket { triage })?;
    let refused = || {
        ConductorError::InvalidInput(start_hold::approve_refusal(&label, &item.ticket_source_id))
    };
    if triage {
        return Err(refused());
    }
    let repo = crate::repo::RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let Some(facts) = lookup.issue_start_facts(&repo, &item.ticket_source_id)? else {
        return Err(ConductorError::InvalidInput(format!(
            "{label} can't be approved here: its ticket can't be read from GitHub, and an \
             approval is for the text that was read"
        )));
    };
    if start_hold::has_triage_label(&facts) {
        return Err(refused());
    }
    let now = Utc::now();
    let approval = StartApproval {
        text_hash: start_hold::text_hash(&facts.title, &facts.body),
        at: now.to_rfc3339(),
    };
    let holds = start_hold::evaluate(&facts, &config.queue.trusted_authors, Some(&approval));
    Stores::on(conn)?.update(&item.id, now, |stored| {
        let record = stored
            .payload
            .start_hold
            .get_or_insert_with(Default::default);
        record.approval = Some(approval.clone());
        record.holds = holds.clone();
        Ok(())
    })?;
    // Its dependents were parked behind it; they wait on it as a ticket that starts now.
    parking::reconcile_parked(conn)?;
    if let Err(e) = crate::db::raise_wake(conn) {
        tracing::warn!("queue: waking the runner to start {label}: {e}");
    }
    Ok(Approval {
        item: get_item(conn, &item.id)?,
        check_overridden: false,
        passed_over: vec![],
        author_approved: true,
    })
}

fn changed_meanwhile(item: &QueueItem) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "{} changed while it was being approved; check `conductor queue status`",
        item.label()
    ))
}

/// Store that `item`'s ticket starts without `blockers`, none of which is a synced ticket. False,
/// with nothing stored, when a sync resolved or removed one meanwhile.
fn pass_over_all(conn: &Connection, item: &QueueItem, blockers: &[WaitingOn]) -> Result<bool> {
    let references: Vec<String> = blockers.iter().map(WaitingOn::label).collect();
    crate::tickets::pass_over(conn, &item.ticket_id, &references, &Utc::now().to_rfc3339())
}

fn described(blockers: &[WaitingOn]) -> Vec<String> {
    blockers.iter().map(WaitingOn::describe).collect()
}

#[cfg(test)]
mod tests {
    use crate::test_helpers::queue_fixture::check;
    use chrono::{DateTime, Duration};
    use runkon_queue::{ClaimEnd, ClaimOutcome, Claimant, QueueStore as _};

    use super::*;
    use crate::queue::change::{clear_at, move_items_to_at, remove_item_at, remove_items_at};
    use crate::queue::hold::ItemHold;
    use crate::queue::{
        edit_item, insert_item, list_items, set_state, CheckState, ItemCheck, QueuePlace,
        CHECK_WORKFLOW,
    };
    use crate::test_helpers::{create_test_conn, insert_test_wf_run, t0};

    /// The runner claims the item at `at`, for an hour.
    fn claim_at(conn: &Connection, item_id: &str, at: DateTime<Utc>) {
        let claimed = Stores::on(conn)
            .unwrap()
            .queue
            .claim(
                &item_id.parse().unwrap(),
                &Claimant::agent("runner"),
                Duration::hours(1),
                at,
            )
            .unwrap();
        assert!(
            matches!(claimed.outcome, ClaimOutcome::Granted(_)),
            "{claimed:?}"
        );
    }

    fn claim(conn: &Connection, item_id: &str) {
        claim_at(conn, item_id, t0());
    }

    fn is_claimed(conn: &Connection, item_id: &str) -> bool {
        let row = Stores::on(conn).unwrap().row(conn, item_id).unwrap();
        row.unwrap().item.has_live_claim(t0())
    }

    /// The run `run` ended with `status`, after any claim that the test makes.
    fn end_run(conn: &Connection, run: &str, status: &str) {
        let at = (t0() + Duration::minutes(1)).to_rfc3339();
        conn.execute(
            "UPDATE workflow_runs SET status = ?1, ended_at = ?2 WHERE id = ?3",
            [status, at.as_str(), run],
        )
        .unwrap();
    }

    /// The item runs `run`, a ticket run with `status`.
    fn run_item(conn: &Connection, item_id: &str, run: &str, status: &str) {
        insert_test_wf_run(conn, run, "ticket-to-pr", status, None);
        if ["completed", "failed", "cancelled", "stopped"].contains(&status) {
            end_run(conn, run, status);
        }
        edit_item(conn, item_id, |item| {
            item.state = QueueState::Running;
            item.workflow_run_id = Some(run.to_string());
        })
        .unwrap();
    }

    fn set_check(conn: &Connection, item_id: &str, state: CheckState, run_id: Option<&str>) {
        edit_item(conn, item_id, |item| {
            item.check = Some(ItemCheck {
                run_id: run_id.map(str::to_string),
                ..check(state)
            });
        })
        .unwrap();
    }

    fn refusal(conn: &Connection, item_id: &str) -> String {
        let err = remove_item_at(conn, item_id, t0()).unwrap_err().to_string();
        assert_eq!(list_items(conn).unwrap().len(), 1, "{err}");
        err
    }

    /// The tickets' numbers, in queue order.
    fn order(conn: &Connection) -> Vec<String> {
        list_items(conn)
            .unwrap()
            .into_iter()
            .map(|i| i.ticket_source_id)
            .collect()
    }

    #[test]
    fn an_item_the_runner_is_starting_is_in_flight() {
        for state in [QueueState::Pending, QueueState::Ready] {
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            set_state(&conn, &id, state, None).unwrap();
            claim(&conn, &id);

            let err = refusal(&conn, &id);
            assert!(err.contains("is being started"), "{state}: {err}");
            let report = clear_at(&conn, &Config::default(), None, false, t0()).unwrap();
            assert!(report.removed.is_empty(), "{state}");
            assert_eq!(report.in_flight.len(), 1, "{state}");
            assert!(is_claimed(&conn, &id), "{state}");
        }
    }

    #[test]
    fn a_claim_that_ran_out_keeps_nothing() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        claim_at(&conn, &id, t0() - Duration::hours(2));
        remove_item_at(&conn, &id, t0()).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn an_approved_item_is_in_flight_unless_its_merge_is_held() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        set_state(&conn, &id, QueueState::Approved, None).unwrap();
        let err = refusal(&conn, &id);
        assert!(err.contains("is approved; cancel its run"), "{err}");

        edit_item(&conn, &id, |item| {
            item.hold = Some(ItemHold {
                item_id: "other".into(),
                ticket_id: "other".into(),
            });
        })
        .unwrap();
        // The runner took it just before the hold.
        claim(&conn, &id);
        refusal(&conn, &id);
        claim_is_given_up(&conn, &id);
        remove_item_at(&conn, &id, t0()).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    /// The runner ends its claim on the item.
    fn claim_is_given_up(conn: &Connection, item_id: &str) {
        let stores = Stores::on(conn).unwrap();
        let row = stores.row(conn, item_id).unwrap().unwrap();
        let _ended = stores
            .queue
            .end_claim(row.item.claim.as_ref().unwrap(), ClaimEnd::Succeeded, t0())
            .unwrap();
    }

    #[test]
    fn an_item_whose_run_lost_its_engine_is_left_to_the_runner() {
        let lease = |ago: i64| (t0() - Duration::minutes(ago)).to_rfc3339();
        // Right after the machine woke, a lease that ran out proves nothing yet.
        let expired_is_dead = ExpiredLeases::from_system() == ExpiredLeases::Trusted;
        for (status, owner, lease_until, died) in [
            ("needs_resume", None, None, true),
            ("running", Some("engine"), Some(lease(60)), expired_is_dead),
            ("waiting", Some("engine"), Some(lease(60)), expired_is_dead),
            ("running", Some("engine"), Some(lease(-60)), false),
            ("running", None, Some(lease(60)), false),
            ("running", None, None, false),
        ] {
            let case = format!("{status} {owner:?} {lease_until:?}");
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            run_item(&conn, &id, "run1", status);
            conn.execute(
                "UPDATE workflow_runs SET owner_token = ?1, lease_until = ?2 WHERE id = 'run1'",
                rusqlite::params![owner, lease_until],
            )
            .unwrap();

            let err = refusal(&conn, &id);
            assert_eq!(err.contains("its run's engine died"), died, "{case}: {err}");
            assert_eq!(err.contains("start the queue runner"), died, "{case}");
            assert!(err.contains("is running"), "{case}: {err}");
            let report = clear_at(&conn, &Config::default(), None, true, t0()).unwrap();
            assert_eq!(report.in_flight.len(), 1, "{case}");
        }
    }

    /// The runner keeps its claim on an item whose run ended until its next poll, and when it
    /// stopped meanwhile, until the lease runs out.
    #[test]
    fn a_claim_left_over_from_an_ended_run_does_not_keep_the_item() {
        for status in ["completed", "failed", "cancelled", "stopped"] {
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            run_item(&conn, &id, "run1", status);
            claim(&conn, &id);
            assert_eq!(remove_item_at(&conn, &id, t0()).unwrap().id, id, "{status}");
            assert!(list_items(&conn).unwrap().is_empty(), "{status}");
        }

        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        run_item(&conn, &id, "run1", "cancelled");
        claim(&conn, &id);
        insert_item(&conn, "r1", "2");
        let report = clear_at(&conn, &Config::default(), None, false, t0()).unwrap();
        assert_eq!(report.removed.len(), 2);
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn an_item_whose_ticket_is_being_checked_can_be_removed_once_the_check_ended() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        insert_test_wf_run(&conn, "check1", CHECK_WORKFLOW, "running", None);
        set_check(&conn, &id, CheckState::Checking, Some("check1"));
        claim(&conn, &id);
        let err = refusal(&conn, &id);
        assert!(err.contains("is being checked; wait"), "{err}");
        for dry_run in [true, false] {
            let report = clear_at(&conn, &Config::default(), None, dry_run, t0()).unwrap();
            assert!(report.removed.is_empty(), "{dry_run}");
            assert_eq!(report.in_flight.len(), 1, "{dry_run}");
        }

        end_run(&conn, "check1", "cancelled");
        remove_item_at(&conn, &id, t0()).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn items_are_removed_all_or_none() {
        let conn = create_test_conn();
        let ended = insert_item(&conn, "r1", "1");
        run_item(&conn, &ended, "run1", "completed");
        claim(&conn, &ended);
        let idle = insert_item(&conn, "r1", "2");
        let starting = insert_item(&conn, "r1", "3");
        claim(&conn, &starting);

        let all = [ended.clone(), idle.clone(), starting.clone()];
        let err = remove_items_at(&conn, &all, t0()).unwrap_err().to_string();
        assert!(err.contains("#3 is being started"), "{err}");
        assert_eq!(order(&conn), ["1", "2", "3"]);
        // Nor did it touch the claim of an item it could have removed.
        assert!(is_claimed(&conn, &ended));

        let removed = remove_items_at(&conn, &[idle.clone(), ended.clone(), idle], t0()).unwrap();
        let removed: Vec<&str> = removed
            .iter()
            .map(|i| i.ticket_source_id.as_str())
            .collect();
        assert_eq!(removed, ["2", "1"]);
        assert_eq!(order(&conn), ["3"]);
    }

    #[test]
    fn a_move_to_first_stays_behind_an_item_the_runner_is_starting() {
        let conn = create_test_conn();
        let starting = insert_item(&conn, "r1", "1");
        insert_item(&conn, "r1", "2");
        let last = insert_item(&conn, "r1", "3");
        claim(&conn, &starting);
        move_items_to_at(&conn, &[last], &QueuePlace::First, t0()).unwrap();
        assert_eq!(order(&conn), ["1", "3", "2"]);
        assert!(is_claimed(&conn, &starting));
    }

    #[test]
    fn a_move_to_first_goes_ahead_of_an_item_whose_ticket_is_only_being_checked() {
        let conn = create_test_conn();
        let checked = insert_item(&conn, "r1", "1");
        let last = insert_item(&conn, "r1", "2");
        set_check(&conn, &checked, CheckState::Due, None);
        claim(&conn, &checked);
        move_items_to_at(&conn, &[last], &QueuePlace::First, t0()).unwrap();
        assert_eq!(order(&conn), ["2", "1"]);
    }

    #[test]
    fn a_move_names_at_least_one_item_and_only_queued_ones() {
        let conn = create_test_conn();
        insert_item(&conn, "r1", "1");
        insert_item(&conn, "r1", "2");
        let err = move_items_to_at(&conn, &[], &QueuePlace::Last, t0()).unwrap_err();
        assert!(err.to_string().contains("at least one"), "{err}");
        for unknown in [crate::new_id(), "no-id".to_string()] {
            let err = move_items_to_at(&conn, &[unknown], &QueuePlace::First, t0()).unwrap_err();
            assert!(err.to_string().contains("not found"), "{err}");
        }
        assert_eq!(order(&conn), ["1", "2"]);
    }
}
