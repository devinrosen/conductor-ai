//! A queue item as runkon-queue keeps it, and back; a ticket's stored verdict as a remembered
//! result, and back.
//!
//! | conductor | runkon |
//! |---|---|
//! | `pending`/`ready` | `Pending`, or waiting in `run` once its check passed or it has a run to resume |
//! | its check in flight | running in `check` |
//! | `running`, `gated` | running or gated in `run`; `gated` only while the run, or a run it called, waits at a gate, and running again at the runner's next poll once the gate is answered, also when the run then waits for a free slot |
//! | `approved` | done with `run`, or waiting in `prepare`; waiting in `merge` for an item whose plan has no `prepare` |
//! | `preparing` | running in `prepare` (#4217), also when its answered gate waits for an agent place |
//! | `gated` during prepare | gated in `prepare`: a person gate, which holds no merge place |
//! | `prepared` | done with `prepare`, or waiting in `merge` |
//! | `merging` | running or gated in `merge` |
//! | `merged`, `closed` | `Done`, by itself or by a person |
//! | failed in its run or merge, and a legacy `failed` row | parked as `Failed` |
//! | sign-off, already fixed, not ready | parked as `NeedsPerson`, with that kind |
//! | parked behind another item | not parked: where it was, with `waits_behind` |
//! | held for a person to merge | not parked: waiting in `prepare` (in `merge` without it), with `hold_merge` |
//! | `approved`, `running` or `gated` in a hand-off's workflow (#4076) | waiting, running or gated in `handoff`, with `handed_off`; the view's `workflow_run_id` is that workflow's run once it has one |
//! | `handed_off` | not parked and not done: waiting in `merge` (no `prepare` in its plan), with `handed_off` finished, which the host never starts; for a `prepare-merge` run a verify recipe refused (#4077), `prepare` stays in its plan |
//! | sent back by `merge-prepared`, or while `prepared` by a failed base check (#4218) | not parked: waiting in `prepare` again, with `base_to_prepare`, and a record in runkon's `send_backs` (#4351) |
//! | `retry --after` | waiting in the retry's phase, with runkon's `after` |
//! | `hold --after` | runkon's `after` on the `merge` phase, with no retry; one stored by 0.43 or 0.44 is `hold` in the payload until the runner's next poll |
//! | `approved`, its base conflicting (#4143) | runkon's `base_conflict` mark, set and cleared by the host only |
//!
//! The two that aren't parked need no person today and keep their dependents waiting. A park
//! would do the opposite in runkon: every park is a request to a person, and it ends the holds
//! of the items that wait for it.
//!
//! `pending` and `ready` aren't told apart in runkon: whether the blockers are done is asked
//! each time, as [`readiness`](crate::queue::readiness) does.

use std::collections::HashMap;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use runkon_flow::dsl::GateKind;
use runkon_flow::types::GateWait;
use runkon_queue::{
    After, AfterEnd, BaseConflict, ItemId, Park, ParkReason, PhaseMemo, PhaseName, PhaseState,
    PhaseStep, RememberedOutcome, RememberedResult, ResumeFrom, SendBack, SendBackReason,
};
use rusqlite::{named_params, Connection, Row};
use serde::Deserialize;

use super::item::{
    plan, ticket_blockers, CheckRecord, ConductorItem, HandOff, PhaseRuns, WaitsBehind,
    CHECK_PHASE, HANDOFF_PHASE, MAX_ATTEMPTS, MERGE_PHASE, PREPARE_PHASE, RUN_PHASE,
};
use crate::error::{ConductorError, Result};
use crate::queue::check::{not_ready_reason, StoredVerdict, NOT_READY_PREFIX};
use crate::queue::hold::{end_reason, EndCause, PersonNeed};
use crate::queue::parking::stored_park_kind;
use crate::queue::readiness::ItemFacts;
use crate::queue::runner::sent_back_reason;
use crate::queue::start_hold::{self, TicketHold};
use crate::queue::{
    hold_reason, BeingFixed, CheckState, ItemBaseConflict, ItemCheck, ItemHold, ItemSendBack,
    ParkKind, ParkedFrom, QueueItem, QueueState, RetryAction, RetryAfter, RetryPlan, Verdict,
    MERGE_HOLD_PREFIX,
};
use crate::usage::parse_time;
use crate::workflow::WaitGateSummary;

/// The kind of a park for a person's sign-off on the PR.
pub const KIND_SIGN_OFF: &str = "sign_off";
/// The kind of a park for a ticket its run found already fixed.
pub const KIND_ALREADY_FIXED: &str = "already_fixed";
/// The kind of a park for a ticket its check found not ready.
pub const KIND_NOT_READY: &str = "not_ready";
/// The kind of the park that conductor before 0.45.0 sent a PR back to `prepare-merge` with, for a
/// moment. Only [`upgrade_sent_back_park`] knows it: nothing parks an item so since #4351.
const LEGACY_KIND_PREPARE_AGAIN: &str = "prepare_again";

/// The error of a legacy `failed` row that has no reason.
const LEGACY_FAILED: &str = "failed before the move";

/// A runkon queue item with conductor's payload.
pub type RunkonItem = runkon_queue::QueueItem<ConductorItem>;

/// Where an item is: everything of runkon's item that follows from the row's state.
struct Place {
    phase: PhaseState,
    park: Option<Park>,
    after: Option<After>,
}

impl Place {
    fn at(phase: PhaseState) -> Self {
        Place {
            phase,
            park: None,
            after: None,
        }
    }
}

/// `item` in runkon-queue, with what `facts` read of its run, gate and retry. Its gate is the
/// one thing that isn't in the row and is kept in runkon. `claim`, `claim_generation` and
/// `revision` belong to the store and are empty.
///
/// An item that says a run is going but has none recorded starts its phase again: runkon never
/// moves a running item without a run.
///
/// Not for a `cancelled` row, which has no place there.
pub(in crate::queue) fn to_runkon(item: &QueueItem, facts: &ItemFacts) -> Result<RunkonItem> {
    let id = item_id(&item.id)?;
    let Place { phase, park, after } = place(item, facts)?;
    // A merge hold is runkon's `after` on the merge phase, unless the item waits for a retry's
    // `after` too, which runkon can't hold beside it: the hold then waits in the payload.
    let (after, legacy_hold) = match (after, &item.hold) {
        (None, Some(hold)) if hold.item_id.parse::<ItemId>().is_ok() => {
            (Some(merge_hold(item, hold)?), None)
        }
        (after, hold) => (after, hold.clone()),
    };
    let is_merge_hold = is_merge_after(after.as_ref());

    let run_of = |phase_name: &str, run_id: &Option<String>| {
        let held = run_in_phase(&phase, after.as_ref())
            .is_some_and(|(p, run)| p.as_str() == phase_name && Some(run) == run_id.as_deref());
        run_id.clone().filter(|_| !held)
    };
    let check_run = item.check.as_ref().and_then(|c| c.run_id.clone());
    let payload = ConductorItem {
        repo_id: item.repo_id.clone(),
        ticket_id: item.ticket_id.clone(),
        base_branch: item.base_branch.clone(),
        workflow: item.workflow.clone(),
        worktree_id: item.worktree_id.clone(),
        pr_number: item.pr_number,
        already_fixed: item.already_fixed.clone(),
        sign_off: item.sign_off,
        runs: PhaseRuns {
            check: run_of(CHECK_PHASE, &check_run),
            // The ticket run's copy is kept even while the phase holds or resumes it, as
            // `create_run` stores it: a resumed run is never recorded again, so without the copy
            // the item would forget it once it leaves the phase (#4664).
            run: item.workflow_run_id.clone(),
            prepare: run_of(PREPARE_PHASE, &item.prepare_run_id),
            merge: run_of(MERGE_PHASE, &item.merge_run_id),
            // The view doesn't name it; a command keeps it ([`keep_handoff`]).
            handoff: None,
        },
        // Set below, once the phase is there to compare with.
        check: None,
        waits_behind: (stored_park_kind(item) == Some(ParkKind::Waiting)).then(|| WaitsBehind {
            item_id: item.parked_on.clone(),
            reason: item.parked_reason.clone(),
        }),
        hold_merge: (stored_park_kind(item) == Some(ParkKind::Held))
            .then(|| hold_reason(item).map(str::to_string))
            .flatten(),
        after_ticket_id: match (&item.after, &item.hold) {
            (Some(after), _) => Some(after.ticket_id.clone()),
            (None, hold) => hold.as_ref().map(|h| h.ticket_id.clone()),
        },
        merge_hold: is_merge_hold,
        hold: legacy_hold,
        hold_ended: item.hold_ended.clone(),
        resume_from_step: item
            .resume_from_step
            .clone()
            .filter(|step| carried_step(&phase, after.as_ref()) != Some(step.as_str())),
        unblocked: item.state == QueueState::Ready,
        done_blockers: item.done_blockers.clone(),
        base_to_prepare: false,
        // How many retries the runner made isn't in the view; a command keeps the count.
        transient_retries: 0,
        transient_retry_at: item.transient_retry_at.clone(),
        fix_from_note: item.fix_from_note.clone(),
        // What the view doesn't say of the rule, its workflow, [`keep_handoff`] carries over.
        handed_off: (item.state == QueueState::HandedOff).then(|| HandOff {
            reason: item.handed_off.clone().unwrap_or_default(),
            workflow: None,
            finished: true,
        }),
        after_release: item.after_release.clone(),
        milestone_mismatch: item.milestone_mismatch.clone(),
        // The view doesn't show it; a command keeps it ([`super::super::store::remap`]).
        cost_capped_cents: None,
        // A command that takes the item out of its park drops it ([`super::super::store::remap`]).
        finished_run: item.finished_run.clone(),
        // The view shows only the holds; a command keeps the record
        // ([`super::super::store::remap`]).
        start_hold: None,
    };
    let mut mapped = RunkonItem {
        id,
        position: item.position,
        payload,
        phases: plan(item.check_state()),
        phase,
        depends_on: vec![ticket_blockers(&item.ticket_id)],
        after,
        park,
        claim: None,
        attempts: Vec::new(),
        max_attempts: MAX_ATTEMPTS,
        claim_generation: 0,
        revision: 0,
        unique_key: Some(item.ticket_id.clone()),
        base_conflict: item
            .base_conflict
            .as_ref()
            .map(|mark| -> Result<BaseConflict> {
                Ok(BaseConflict {
                    files: mark.files.clone(),
                    since: time(&item.id, "base_conflict.since", &mark.since)?,
                })
            })
            .transpose()?,
        // runkon's history, which a command keeps ([`remap`](crate::queue::store::remap)).
        send_backs: Vec::new(),
        created_at: time(&item.id, "created_at", &item.created_at)?,
        updated_at: time(&item.id, "updated_at", &item.updated_at)?,
    };
    mapped.payload.check = item.check.as_ref().and_then(|c| check_record(c, &mapped));
    // A handed-off item waits in `merge` and never prepares (#4076).
    if item.state == QueueState::HandedOff {
        mapped.phases.retain(|p| p.as_str() != PREPARE_PHASE);
    }
    Ok(mapped)
}

/// The merge hold `hold` of `item` as runkon's `after` on the merge phase.
fn merge_hold(item: &QueueItem, hold: &ItemHold) -> Result<After> {
    Ok(merge_after(
        item_id(&hold.item_id)?,
        time(&item.id, "updated_at", &item.updated_at)?,
    ))
}

/// runkon's `after` on the merge phase that waits for `other` since `since`: a merge hold.
pub(in crate::queue) fn merge_after(other: ItemId, since: DateTime<Utc>) -> After {
    After {
        item: other,
        then: None,
        phase: Some(PhaseName::from(MERGE_PHASE)),
        since,
    }
}

/// Whether `after` is a merge hold (`queue hold --after`): an `after` on a phase, and not the wait
/// of a retry ([`waits_for_retry`]).
pub(in crate::queue) fn is_merge_after(after: Option<&After>) -> bool {
    after.is_some_and(|a| a.phase.is_some())
}

/// Marks `payload` as that of an item held by a merge hold on the item of `ticket_id`
/// ([`merge_after`]), which replaces a hold stored by 0.43 or 0.44.
pub(in crate::queue) fn set_merge_hold(payload: &mut ConductorItem, ticket_id: String) {
    payload.after_ticket_id = Some(ticket_id);
    payload.merge_hold = true;
    payload.hold = None;
}

/// Whether `item`'s `after` is the wait of a retry (`queue retry --after`), which holds whichever
/// phase starts next, and not a merge hold.
pub(in crate::queue) fn waits_for_retry(item: &RunkonItem) -> bool {
    item.after
        .as_ref()
        .is_some_and(|after| after.phase.is_none())
}

/// The merge hold of `item`: runkon's `after` on a phase with no retry, or one stored by 0.43 and
/// 0.44 in the payload.
fn hold_of(item: &RunkonItem) -> Option<ItemHold> {
    match &item.after {
        Some(after) if is_merge_after(Some(after)) && after.then.is_none() => Some(ItemHold {
            item_id: after.item.to_string(),
            ticket_id: item.payload.after_ticket_id.clone().unwrap_or_default(),
        }),
        _ => item.payload.hold.clone(),
    }
}

/// What `item`'s phase doesn't say about `check`; `None` when it says everything.
fn check_record(check: &ItemCheck, item: &RunkonItem) -> Option<CheckRecord> {
    let in_phase = check_state_in_phase(item);
    // `checking` with no run recorded: the phase starts again, so the check is due.
    let restarted = check.state == CheckState::Checking && in_phase == Some(CheckState::Due);
    let record = CheckRecord {
        state: Some(check.state).filter(|s| in_phase != Some(*s) && !restarted),
        note: check.note.clone(),
        fingerprint: check
            .fingerprint
            .clone()
            .filter(|f| check_fingerprint(&item.phase) != Some(f.as_str())),
        // The view has no place for it: [`keep_edited_during_check`] carries it over, with
        // `settling_until`.
        edited_during_check: false,
        settling_until: None,
    };
    (record != CheckRecord::default()).then_some(record)
}

/// Carry `before`'s [`CheckRecord::edited_during_check`] over to `after`, the same item mapped
/// again from its view, while it is still held for its check, together with its
/// [`CheckRecord::settling_until`]. A retry or an approve that moved it on drops both.
pub(in crate::queue) fn keep_edited_during_check(before: &RunkonItem, after: &mut RunkonItem) {
    let Some(marked) = before
        .payload
        .check
        .as_ref()
        .filter(|c| c.edited_during_check)
    else {
        return;
    };
    if check_state_in_phase(after) == Some(CheckState::Held) {
        let mut record = after.payload.check.take().unwrap_or_default();
        record.edited_during_check = true;
        record.settling_until = marked.settling_until.clone();
        after.payload.check = Some(record);
    }
}

fn place(item: &QueueItem, facts: &ItemFacts) -> Result<Place> {
    match stored_park_kind(item) {
        // In the phase it stopped in, as a park of runkon's own leaves it.
        Some(
            kind @ (ParkKind::Failed
            | ParkKind::BeingFixed
            | ParkKind::SignOff
            | ParkKind::AlreadyFixed
            | ParkKind::NotReady),
        ) => parked(item, kind, facts.retry.as_ref()),
        // Never stored: a settling item is stored as not ready, with its mark (#4220).
        Some(ParkKind::Settling) => parked(item, ParkKind::NotReady, facts.retry.as_ref()),
        // Never stored either: a retrying item is stored as failed, with its time (#4265).
        Some(ParkKind::TransientRetry) => parked(item, ParkKind::Failed, facts.retry.as_ref()),
        // It doesn't prepare either: a person merges the PR (#3920).
        Some(ParkKind::Held) => Ok(Place::at(waiting(PREPARE_PHASE))),
        // A dependency park held back a `pending` or `ready` item, and a start hold (#4600) one
        // that hasn't started: runkon's item waits, and the host doesn't start it.
        Some(ParkKind::Waiting | ParkKind::StartHeld) => not_started(item),
        None => match item.state {
            QueueState::Pending | QueueState::Ready => not_started(item),
            QueueState::Running => Ok(with_run(
                RUN_PHASE,
                item.workflow_run_id.as_deref(),
                PhaseStep::Running,
            )),
            QueueState::Gated => {
                // Once a person answered, the run only waits for a slot: it is running, which
                // is what `state_of` maps back.
                let step = if facts.waiting_gate.is_none() && facts.waiting_for_slot.is_some() {
                    PhaseStep::Running
                } else {
                    gated(facts.waiting_gate.as_ref())
                };
                // A gate during prepare (#4217): its run is the `prepare-merge` one.
                let phase = if item.prepare_run_id.is_some() {
                    PREPARE_PHASE
                } else {
                    RUN_PHASE
                };
                Ok(with_run(phase, item.gated_run_id(), step))
            }
            QueueState::Approved => Ok(Place::at(waiting(PREPARE_PHASE))),
            QueueState::Preparing => {
                let step = match &facts.waiting_gate {
                    Some(gate) => gated(Some(gate)),
                    None => PhaseStep::Running,
                };
                Ok(with_run(
                    PREPARE_PHASE,
                    item.prepare_run_id.as_deref(),
                    step,
                ))
            }
            QueueState::Prepared => Ok(Place::at(waiting(MERGE_PHASE))),
            QueueState::Merging => {
                let step = match &facts.waiting_gate {
                    Some(gate) => gated(Some(gate)),
                    None => PhaseStep::Running,
                };
                Ok(with_run(MERGE_PHASE, item.merge_run_id.as_deref(), step))
            }
            // Not done to runkon: its dependents wait for the PR to merge (#4076).
            QueueState::HandedOff => Ok(Place::at(waiting(MERGE_PHASE))),
            QueueState::Merged | QueueState::Closed => Ok(Place::at(PhaseState::Done {
                closed_by_person: item.state == QueueState::Closed,
                at: time(&item.id, "updated_at", &item.updated_at)?,
            })),
            QueueState::Cancelled | QueueState::Parked | QueueState::Failed => {
                Err(ConductorError::InvalidInput(format!(
                    "queue item {} is {}, which has no place in runkon-queue",
                    item.id, item.state
                )))
            }
        },
    }
}

/// The place of an item whose ticket run or merge hasn't started: `pending`, `ready` or parked
/// behind another item.
fn not_started(item: &QueueItem) -> Result<Place> {
    if let Some(after) = &item.after {
        return Ok(Place {
            after: Some(After {
                item: item_id(&after.item_id)?,
                then: Some(runkon_option(
                    after.action,
                    item.resume_from_step.as_deref(),
                    item.workflow_run_id.as_deref(),
                )),
                phase: None,
                since: time(&item.id, "updated_at", &item.updated_at)?,
            }),
            ..Place::at(waiting(action_phase(after.action, item)))
        });
    }
    if let Some(check) = &item.check {
        if check.state == CheckState::Due {
            return Ok(Place::at(PhaseState::Pending));
        }
        if check.state == CheckState::Checking {
            let mut place = with_run(CHECK_PHASE, check.run_id.as_deref(), PhaseStep::Running);
            if check.run_id.is_some() {
                set_memo(&mut place.phase, check.fingerprint.clone(), false);
            }
            return Ok(place);
        }
    }
    // A run to resume is resumed, from its step or, without one, where it paused (#4561). A
    // start over forgets the run, so it starts fresh.
    let resume = item.workflow_run_id.as_ref().map(|run_id| ResumeFrom {
        run_id: run_id.clone(),
        step: item.resume_from_step.clone(),
    });
    let first_phase_is_run = !plan(item.check_state())
        .iter()
        .any(|p| p.as_str() == CHECK_PHASE);
    Ok(Place::at(if resume.is_none() && first_phase_is_run {
        PhaseState::Pending
    } else {
        PhaseState::InPhase {
            name: RUN_PHASE.into(),
            step: PhaseStep::Waiting,
            run_id: None,
            resume,
            memo: PhaseMemo::default(),
        }
    }))
}

/// The place of an item that needs a person, parked as `kind`.
fn parked(item: &QueueItem, kind: ParkKind, retry: Option<&RetryPlan>) -> Result<Place> {
    let check = item.check.as_ref();
    let (name, run_id) = match (kind, item.parked_from) {
        (ParkKind::NotReady, _) => (CHECK_PHASE, check.and_then(|c| c.run_id.as_ref())),
        // Parked during prepare (#4217): it has a `prepare-merge` run and no merge run yet.
        (_, Some(ParkedFrom::Merge)) if in_prepare(item) => {
            (PREPARE_PHASE, item.prepare_run_id.as_ref())
        }
        (_, Some(ParkedFrom::Merge)) => (MERGE_PHASE, item.merge_run_id.as_ref()),
        // A row from before lanes were recorded counts as its run's.
        _ => (RUN_PHASE, item.workflow_run_id.as_ref()),
    };
    // Without a run it waits in the phase, and nothing starts a parked item.
    let mut phase = with_run(name, run_id.map(String::as_str), PhaseStep::Running).phase;
    if kind == ParkKind::NotReady {
        set_memo(
            &mut phase,
            check.and_then(|c| c.fingerprint.clone()),
            // Its answer is a remembered one, so the runner checks an edited ticket again.
            true,
        );
    }
    let message = match (&item.parked_reason, item.state) {
        (Some(reason), _) if !reason.trim().is_empty() => reason.clone(),
        (_, QueueState::Failed) => LEGACY_FAILED.to_string(),
        (reason, _) => reason.clone().unwrap_or_default(),
    };
    let needs_person = |kind: &str| ParkReason::NeedsPerson {
        phase: Some(name.into()),
        run_id: run_id.cloned(),
        kind: kind.to_string(),
        message: message.clone(),
    };
    let reason = match kind {
        ParkKind::SignOff => needs_person(KIND_SIGN_OFF),
        ParkKind::AlreadyFixed => needs_person(KIND_ALREADY_FIXED),
        ParkKind::NotReady => needs_person(KIND_NOT_READY),
        _ => ParkReason::Failed {
            phase: Some(name.into()),
            run_id: run_id.cloned(),
            error: message.clone(),
        },
    };
    let mut options: Vec<runkon_queue::RetryOption> = retry
        .map(|plan| plan.options.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|o| runkon_option(o.action, o.from_step.as_deref(), run_id.map(String::as_str)))
        .collect();
    // `fix_from_note` and `merge_again` both run the phase again (#4251).
    options.dedup();
    // A sign-off has no retry plan: approving it runs the merge again.
    if options.is_empty() {
        options.push(runkon_queue::RetryOption::RunPhaseAgain);
    }
    // Built here and not with runkon's `mark_being_fixed`, which refuses a mark that ran out.
    let being_fixed = match &item.being_fixed {
        Some(mark) if kind == ParkKind::Failed => Some(runkon_queue::BeingFixed {
            note: mark.note.clone(),
            by: None,
            since: time(&item.id, "fixing_since", &mark.since)?,
            until: time(&item.id, "fixing_until", &mark.until)?,
        }),
        _ => None,
    };
    Ok(Place {
        park: Some(Park {
            reason,
            options,
            since: time(&item.id, "updated_at", &item.updated_at)?,
            being_fixed,
        }),
        ..Place::at(phase)
    })
}

/// In phase `name` at `step` with run `run_id`; without a run, waiting to start (again).
fn with_run(name: &str, run_id: Option<&str>, step: PhaseStep) -> Place {
    let Some(run_id) = run_id else {
        return Place::at(waiting(name));
    };
    Place::at(PhaseState::InPhase {
        name: name.into(),
        step,
        run_id: Some(run_id.to_string()),
        resume: None,
        memo: PhaseMemo::default(),
    })
}

fn waiting(name: &str) -> PhaseState {
    PhaseState::in_phase(name, PhaseStep::Waiting)
}

fn set_memo(phase: &mut PhaseState, fingerprint: Option<String>, parked: bool) {
    if let PhaseState::InPhase { memo, .. } = phase {
        memo.fingerprint = fingerprint;
        memo.parked = parked;
    }
}

/// The step of a run at `gate`. `None` for a run at a gate no person answers.
fn gated(gate: Option<&WaitGateSummary>) -> PhaseStep {
    PhaseStep::Gated {
        gate: gate.map(|g| {
            Box::new(GateWait {
                run_id: g.run_id.clone(),
                step_id: Some(g.step_id.clone()),
                gate_name: g.step_name.clone(),
                kind: GateKind::parse(&g.gate_type),
                prompt: g.prompt.clone(),
                options: g.options.clone(),
                approvals_needed: None,
                since: g.waiting_since.clone().unwrap_or_default(),
            })
        }),
    }
}

/// Whether `item`, which the merge lane parked, stopped during prepare: it has a `prepare-merge`
/// run and no merge run.
fn in_prepare(item: &QueueItem) -> bool {
    item.prepare_run_id.is_some() && item.merge_run_id.is_none()
}

/// The phase a retry of `item` with `action` runs. A merge again of an item parked during prepare
/// prepares it again.
fn action_phase(action: RetryAction, item: &QueueItem) -> &'static str {
    if action.continues_merge() {
        return if in_prepare(item) {
            PREPARE_PHASE
        } else {
            MERGE_PHASE
        };
    }
    match action {
        RetryAction::CheckAgain => CHECK_PHASE,
        // Handled above; listed so a new action must choose a phase.
        RetryAction::MergeAgain | RetryAction::FixFromNote => MERGE_PHASE,
        RetryAction::Resume
        | RetryAction::StartOver
        | RetryAction::CloseAsFixed
        | RetryAction::UseFinishedRun => RUN_PHASE,
    }
}

/// The runkon option that does what `action` does, for an item in [`action_phase`]. A `resume`
/// needs the run; without one (its row is gone) the phase can only run again.
///
/// `start_over` is not runkon's `StartOver`, which goes back to the first phase and would check
/// the ticket again.
pub(crate) fn runkon_option(
    action: RetryAction,
    step: Option<&str>,
    run_id: Option<&str>,
) -> runkon_queue::RetryOption {
    match (action, run_id) {
        (RetryAction::Resume, Some(run_id)) => runkon_queue::RetryOption::ResumeFrom {
            run_id: run_id.to_string(),
            step: step.map(str::to_string),
        },
        // runkon's only option that names the run (#4524). Conductor tells it from a resume by
        // its plan ([`super::super::ops`]), and puts the item back to `running` on the run.
        (RetryAction::UseFinishedRun, Some(run_id)) => runkon_queue::RetryOption::ResumeFrom {
            run_id: run_id.to_string(),
            step: None,
        },
        (RetryAction::CloseAsFixed, _) => runkon_queue::RetryOption::CloseAsDone,
        _ => runkon_queue::RetryOption::RunPhaseAgain,
    }
}

/// What `option` of an item in `phase` is to conductor: the action, and the step a resume
/// resumes from.
pub(crate) fn retry_action(
    option: &runkon_queue::RetryOption,
    phase: &PhaseState,
) -> (RetryAction, Option<String>) {
    match option {
        runkon_queue::RetryOption::ResumeFrom { step, .. } => (RetryAction::Resume, step.clone()),
        runkon_queue::RetryOption::CloseAsDone => (RetryAction::CloseAsFixed, None),
        runkon_queue::RetryOption::StartOver => (RetryAction::StartOver, None),
        runkon_queue::RetryOption::RunPhaseAgain => {
            let action = match phase {
                PhaseState::InPhase { name, .. }
                    if matches!(name.as_str(), MERGE_PHASE | PREPARE_PHASE) =>
                {
                    RetryAction::MergeAgain
                }
                PhaseState::InPhase { name, .. } if name.as_str() == CHECK_PHASE => {
                    RetryAction::CheckAgain
                }
                _ => RetryAction::StartOver,
            };
            (action, None)
        }
    }
}

/// What a retry of the parked `item` can do, the recommended first, each with the step a resume
/// resumes from. Empty for an item that isn't parked, or that needs a sign-off, which is approved
/// and not retried.
pub fn retry_actions(item: &RunkonItem) -> Vec<(RetryAction, Option<String>)> {
    match &item.park {
        Some(park) if park_kind_of(&park.reason) != Some(KIND_SIGN_OFF) => park
            .options
            .iter()
            .map(|o| retry_action(o, &item.phase))
            .collect(),
        _ => Vec::new(),
    }
}

/// The phase whose run the item's phase state holds, or will resume, and that run.
fn run_in_phase<'a>(
    phase: &'a PhaseState,
    after: Option<&'a After>,
) -> Option<(&'a PhaseName, &'a str)> {
    let PhaseState::InPhase {
        name,
        run_id,
        resume,
        ..
    } = phase
    else {
        return None;
    };
    let resumed = resume.as_ref().map(|r| &r.run_id);
    let after = after.and_then(|a| match &a.then {
        Some(runkon_queue::RetryOption::ResumeFrom { run_id, .. }) => Some(run_id),
        _ => None,
    });
    let run = run_id.as_ref().or(resumed).or(after)?;
    Some((name, run.as_str()))
}

/// The step the item's phase state, or the retry its `after` applies, resumes a run from.
fn carried_step<'a>(phase: &'a PhaseState, after: Option<&'a After>) -> Option<&'a str> {
    if let PhaseState::InPhase {
        resume: Some(resume),
        ..
    } = phase
    {
        return resume.step.as_deref();
    }
    match after?.then.as_ref()? {
        runkon_queue::RetryOption::ResumeFrom { step, .. } => step.as_deref(),
        _ => None,
    }
}

/// The fingerprint an item in its `check` phase was checked with.
pub(super) fn check_fingerprint(phase: &PhaseState) -> Option<&str> {
    match phase {
        PhaseState::InPhase { name, memo, .. } if name.as_str() == CHECK_PHASE => {
            memo.fingerprint.as_deref()
        }
        _ => None,
    }
}

fn park_kind_of(reason: &ParkReason) -> Option<&str> {
    match reason {
        ParkReason::NeedsPerson { kind, .. } => Some(kind),
        _ => None,
    }
}

/// The state of the ready check as the item's phase gives it. `None` when the item has no
/// `check` phase, or is done and no longer says.
fn check_state_in_phase(item: &RunkonItem) -> Option<CheckState> {
    if !item.phases.iter().any(|p| p.as_str() == CHECK_PHASE) {
        return None;
    }
    match &item.phase {
        PhaseState::Done { .. } => None,
        PhaseState::Pending => Some(CheckState::Due),
        PhaseState::InPhase { name, step, .. } if name.as_str() == CHECK_PHASE => {
            Some(match (&item.park, step) {
                (Some(park), _) if park_kind_of(&park.reason) == Some(KIND_NOT_READY) => {
                    CheckState::Held
                }
                (Some(_), _) => CheckState::Failed,
                (None, PhaseStep::Waiting) => CheckState::Due,
                (None, PhaseStep::Running | PhaseStep::Gated { .. }) => CheckState::Checking,
                (None, PhaseStep::Done) => CheckState::Passed,
            })
        }
        PhaseState::InPhase { .. } => Some(CheckState::Passed),
    }
}

/// The names `queue status` shows for an item, from its repo and ticket rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketNames {
    pub repo_slug: String,
    pub ticket_source_id: String,
    pub ticket_title: String,
    pub ticket_url: String,
}

impl TicketNames {
    /// The names of each of `items`' repo and ticket in one query, by ticket and repo ID. A pair
    /// whose row is missing or can't be read is left out: [`Self::read`] says why.
    pub fn read_all<'a>(
        conn: &Connection,
        items: impl Iterator<Item = &'a ConductorItem>,
    ) -> Result<HashMap<(String, String), Self>> {
        let pairs: Vec<(&str, &str)> = items
            .map(|item| (item.ticket_id.as_str(), item.repo_id.as_str()))
            .collect();
        let mut stmt = conn.prepare(
            "SELECT t.id, r.id, r.slug, t.source_id, t.title, t.url \
             FROM json_each(:pairs) p \
             JOIN tickets t ON t.id = json_extract(p.value, '$[0]') \
             JOIN repos r ON r.id = json_extract(p.value, '$[1]')",
        )?;
        let mut rows =
            stmt.query(named_params! { ":pairs": serde_json::json!(pairs).to_string() })?;
        let mut names = HashMap::new();
        while let Some(row) = rows.next()? {
            let read = || -> rusqlite::Result<_> {
                let key = (row.get(0)?, row.get(1)?);
                Ok((key, Self::from_row(row, 2)?))
            };
            if let Ok((key, found)) = read() {
                names.insert(key, found);
            }
        }
        Ok(names)
    }

    /// The names in the four columns of `row` from `first` on.
    fn from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(TicketNames {
            repo_slug: row.get(first)?,
            ticket_source_id: row.get(first + 1)?,
            ticket_title: row.get(first + 2)?,
            ticket_url: row.get(first + 3)?,
        })
    }

    /// The names of `item`'s repo and ticket.
    pub fn read(conn: &Connection, item: &ConductorItem) -> Result<Self> {
        Ok(conn.query_row(
            "SELECT r.slug, t.source_id, t.title, t.url FROM tickets t, repos r \
             WHERE t.id = :ticket AND r.id = :repo",
            named_params! { ":ticket": item.ticket_id, ":repo": item.repo_id },
            |r| Self::from_row(r, 0),
        )?)
    }
}

/// What the mapping back needs that a runkon item doesn't hold.
#[derive(Debug, Clone)]
pub struct RowFacts {
    pub names: TicketNames,
    /// A ticket that blocks it isn't done: it is `pending` and not `ready`.
    pub blocked: bool,
    /// `<repo>#<n>` of the ticket that a failed `queue retry --after` waited for.
    pub after_label: Option<String>,
    /// The remembered answer of its ticket's check ([`from_remembered`]).
    pub answer: Option<StoredVerdict>,
}

/// `item` as conductor's queue item, with `facts` from outside the queue's store.
///
/// A legacy `failed` row comes back as `parked`, and a resume of a run that is gone as a fresh
/// start. Times have runkon's precision, whole microseconds.
pub fn from_runkon(item: &RunkonItem, facts: RowFacts) -> Result<QueueItem> {
    let payload = &item.payload;
    let state = state_of(item, facts.blocked)?;
    let label = format!("{}#{}", facts.names.repo_slug, facts.names.ticket_source_id);
    let after = AfterLabel {
        other: facts.after_label.as_deref(),
        held: item.payload.merge_hold.then_some(label.as_str()),
    };
    let (parked_from, parked_reason, parked_on) = park_columns(item, after);
    let held_run = run_in_phase(&item.phase, item.after.as_ref());
    let run_of = |phase: &str, stored: &Option<String>| {
        held_run
            .filter(|(name, _)| name.as_str() == phase)
            .map(|(_, run)| run.to_string())
            .or_else(|| stored.clone())
    };
    // In the `handoff` phase, the item's run is the hand-off's workflow's (#4076), which a retry
    // resumes; the ticket run until that one starts, unless the item parked before it did.
    let workflow_run_id = if in_handoff(item) {
        let handoff = run_of(HANDOFF_PHASE, &payload.runs.handoff);
        if item.park.is_some() {
            handoff
        } else {
            handoff.or_else(|| payload.runs.run.clone())
        }
    } else {
        run_of(RUN_PHASE, &payload.runs.run)
    };
    Ok(QueueItem {
        id: item.id.to_string(),
        repo_id: payload.repo_id.clone(),
        repo_slug: facts.names.repo_slug,
        ticket_id: payload.ticket_id.clone(),
        ticket_source_id: facts.names.ticket_source_id,
        ticket_title: facts.names.ticket_title,
        ticket_url: facts.names.ticket_url,
        base_branch: payload.base_branch.clone(),
        workflow: payload.workflow.clone(),
        position: item.position,
        state,
        workflow_run_id,
        worktree_id: payload.worktree_id.clone(),
        pr_number: payload.pr_number,
        parked_reason,
        created_at: item.created_at.to_rfc3339(),
        updated_at: item.updated_at.to_rfc3339(),
        merge_run_id: run_of(MERGE_PHASE, &payload.runs.merge),
        prepare_run_id: run_of(PREPARE_PHASE, &payload.runs.prepare),
        sign_off: payload.sign_off,
        parked_from,
        parked_on,
        resume_from_step: carried_step(&item.phase, item.after.as_ref())
            .map(str::to_string)
            .or_else(|| payload.resume_from_step.clone()),
        already_fixed: payload.already_fixed.clone(),
        after: retry_after(item),
        being_fixed: item
            .park
            .as_ref()
            .and_then(|p| p.being_fixed.as_ref())
            .map(|mark| BeingFixed {
                note: mark.note.clone(),
                since: mark.since.to_rfc3339(),
                until: mark.until.to_rfc3339(),
            }),
        check: item_check(
            item,
            run_of(CHECK_PHASE, &payload.runs.check),
            facts.answer.as_ref(),
        ),
        hold: hold_of(item),
        hold_ended: payload.hold_ended.clone(),
        transient_retry_at: payload.transient_retry_at.clone(),
        fix_from_note: payload.fix_from_note.clone(),
        base_conflict: item.base_conflict.as_ref().map(|mark| ItemBaseConflict {
            files: mark.files.clone(),
            since: mark.since.to_rfc3339(),
        }),
        send_backs: item.send_backs.iter().map(item_send_back).collect(),
        done_blockers: payload.done_blockers.clone(),
        handed_off: payload
            .handed_off
            .as_ref()
            .filter(|h| state == QueueState::HandedOff && !h.reason.is_empty())
            .map(|h| h.reason.clone()),
        after_release: payload.after_release.clone(),
        milestone_mismatch: payload.milestone_mismatch.clone(),
        finished_run: payload.finished_run.clone(),
        start_holds: start_holds_of(item).to_vec(),
    })
}

/// The start holds of `item` (#4600) while they hold it: it isn't parked and hasn't started
/// ([`before_start`]). Empty otherwise: an item that started isn't stopped.
pub(in crate::queue) fn start_holds_of(item: &RunkonItem) -> &[TicketHold] {
    if item.park.is_some() || !before_start(item) {
        return &[];
    }
    item.payload.start_holds()
}

/// Whether nothing has started for `item`'s ticket: it has no worktree, PR or ticket run, and
/// waits for its check (which isn't running) or its ticket run, with no run to resume.
pub(in crate::queue) fn before_start(item: &RunkonItem) -> bool {
    let payload = &item.payload;
    if payload.worktree_id.is_some() || payload.pr_number.is_some() || payload.runs.run.is_some() {
        return false;
    }
    match &item.phase {
        PhaseState::Pending => true,
        PhaseState::InPhase { name, step, .. } if name.as_str() == CHECK_PHASE => {
            matches!(step, PhaseStep::Waiting | PhaseStep::Done)
        }
        PhaseState::InPhase {
            name,
            step: PhaseStep::Waiting,
            run_id: None,
            resume: None,
            ..
        } => name.as_str() == RUN_PHASE,
        PhaseState::InPhase { .. } | PhaseState::Done { .. } => false,
    }
}

/// What conductor keeps in the details of a send-back's reason (#4351).
#[derive(Debug, Default, Deserialize)]
pub(super) struct SendBackDetails {
    /// The conflicting files.
    #[serde(default)]
    pub files: Vec<String>,
    /// The failing suites and checks.
    #[serde(default)]
    pub checks: Vec<String>,
}

impl SendBackDetails {
    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "files": self.files, "checks": self.checks })
    }
}

/// `record` as conductor shows it. Details that can't be read give no files and checks: the text
/// names them too.
fn item_send_back(record: &SendBack) -> ItemSendBack {
    let SendBackDetails { files, checks } =
        SendBackDetails::deserialize(&record.reason.details).unwrap_or_default();
    ItemSendBack {
        from: record.from.to_string(),
        to: record.to.to_string(),
        run_id: record.run_id.clone(),
        at: record.at.to_rfc3339(),
        kind: record.reason.kind.clone(),
        text: record.reason.text.clone(),
        files,
        checks,
    }
}

/// [`from_runkon`] as every surface shows it: the park of a ticket that isn't ready holds all its
/// questions, and shows the first.
pub(in crate::queue) fn to_view(item: &RunkonItem, facts: RowFacts) -> Result<QueueItem> {
    let questions = facts.answer.as_ref().and_then(|a| a.questions.clone());
    let mut view = from_runkon(item, facts)?;
    if stored_park_kind(&view) == Some(ParkKind::NotReady) {
        let reason = view.parked_reason.or(questions).unwrap_or_default();
        // An item that 0.35 copied from the queue of 0.34 has its reason, which is made already.
        view.parked_reason = Some(if reason.starts_with(NOT_READY_PREFIX) {
            reason
        } else {
            not_ready_reason(&reason)
        });
    }
    Ok(view)
}

/// The state of `item` as its row shows it, before the ready check settles a `pending` one
/// ([`from_runkon`]'s): it needs nothing from outside the store. An error for a phase conductor
/// doesn't have.
pub(in crate::queue) fn stored_state(item: &RunkonItem) -> Result<QueueState> {
    state_of(item, !item.payload.unblocked)
}

/// The stored state of `item`, `blocked` when a ticket that blocks it isn't done. An error for a
/// phase conductor doesn't have.
fn state_of(item: &RunkonItem, blocked: bool) -> Result<QueueState> {
    let payload = &item.payload;
    if item.park.is_some()
        || payload.waits_behind.is_some()
        || payload.hold_merge.is_some()
        || !start_holds_of(item).is_empty()
    {
        return Ok(QueueState::Parked);
    }
    let awaits_start = if waits_for_retry(item) || blocked {
        QueueState::Pending
    } else {
        QueueState::Ready
    };
    // Handed off (#4076): it waits in its merge phase, which never starts, until its PR merges.
    if is_handed_off(item) {
        return Ok(QueueState::HandedOff);
    }
    let (name, step) = match &item.phase {
        PhaseState::Done {
            closed_by_person: true,
            ..
        } => return Ok(QueueState::Closed),
        PhaseState::Done { .. } => return Ok(QueueState::Merged),
        PhaseState::Pending if check_state_in_phase(item).is_some() => {
            return Ok(QueueState::Pending)
        }
        PhaseState::Pending => return Ok(awaits_start),
        PhaseState::InPhase { name, step, .. } => (name.as_str(), step),
    };
    Ok(match (name, step) {
        (CHECK_PHASE, PhaseStep::Done) => awaits_start,
        (CHECK_PHASE, _) => QueueState::Pending,
        (RUN_PHASE, PhaseStep::Waiting) => awaits_start,
        (RUN_PHASE, PhaseStep::Running) => QueueState::Running,
        (RUN_PHASE, PhaseStep::Gated { .. }) => QueueState::Gated,
        (RUN_PHASE, PhaseStep::Done) => QueueState::Approved,
        // The workflow of a hand-off (#4076): approved work that runs, as a preparation does.
        (HANDOFF_PHASE, PhaseStep::Waiting) if waits_for_retry(item) => QueueState::Pending,
        (HANDOFF_PHASE, PhaseStep::Waiting | PhaseStep::Done) => QueueState::Approved,
        (HANDOFF_PHASE, PhaseStep::Running) => QueueState::Running,
        (HANDOFF_PHASE, PhaseStep::Gated { .. }) => QueueState::Gated,
        (PREPARE_PHASE, PhaseStep::Waiting) if waits_for_retry(item) => QueueState::Pending,
        (PREPARE_PHASE, PhaseStep::Waiting) => QueueState::Approved,
        (PREPARE_PHASE, PhaseStep::Running) => QueueState::Preparing,
        (PREPARE_PHASE, PhaseStep::Gated { .. }) => QueueState::Gated,
        (PREPARE_PHASE, PhaseStep::Done) => QueueState::Prepared,
        (MERGE_PHASE, PhaseStep::Waiting) if waits_for_retry(item) => QueueState::Pending,
        (MERGE_PHASE, PhaseStep::Waiting) if has_prepare(item) => QueueState::Prepared,
        (MERGE_PHASE, PhaseStep::Waiting) => QueueState::Approved,
        (MERGE_PHASE, PhaseStep::Running | PhaseStep::Gated { .. }) => QueueState::Merging,
        (MERGE_PHASE, PhaseStep::Done) => QueueState::Merged,
        (other, _) => {
            return Err(ConductorError::Workflow(format!(
                "queue item {} is in phase {other}, which conductor doesn't have",
                item.id
            )))
        }
    })
}

/// The `parked_from`, `parked_reason` and `parked_on` columns.
fn park_columns(
    item: &RunkonItem,
    after: AfterLabel<'_>,
) -> (Option<ParkedFrom>, Option<String>, Option<String>) {
    if let Some(park) = &item.park {
        let from = match &item.phase {
            PhaseState::InPhase { name, .. }
                if matches!(name.as_str(), MERGE_PHASE | PREPARE_PHASE) =>
            {
                ParkedFrom::Merge
            }
            _ => ParkedFrom::Run,
        };
        let reason = Some(park_text(&park.reason, after)).filter(|r| !r.is_empty());
        return (Some(from), reason, None);
    }
    // Held before it starts (#4600): shown as a ticket held as not ready, before a wait behind
    // another item, which the runner sets again.
    if let Some(reason) = start_hold::reason(start_holds_of(item)) {
        return (Some(ParkedFrom::Run), Some(reason), None);
    }
    if let Some(behind) = &item.payload.waits_behind {
        return (
            Some(ParkedFrom::Dependency),
            behind.reason.clone(),
            behind.item_id.clone(),
        );
    }
    if let Some(reason) = &item.payload.hold_merge {
        return (
            Some(ParkedFrom::Merge),
            Some(format!("{MERGE_HOLD_PREFIX}{reason}")),
            None,
        );
    }
    (None, None, None)
}

/// Whom a parked item waited for, to word the end of its wait.
#[derive(Debug, Clone, Copy, Default)]
pub(in crate::queue) struct AfterLabel<'a> {
    /// `<repo>#<n>` of the ticket the item waited for, when it did.
    pub(in crate::queue) other: Option<&'a str>,
    /// `<repo>#<n>` of the item itself, when what waited was its merge (`queue hold --after`)
    /// and not a retry.
    pub(in crate::queue) held: Option<&'a str>,
}

/// A park's reason in words. `after` names whom the item waited for, when it did. The mapping
/// makes only the first two kinds; runkon's runner makes the others.
pub(in crate::queue) fn park_text(reason: &ParkReason, after: AfterLabel<'_>) -> String {
    match reason {
        ParkReason::Failed { error, .. } => error.clone(),
        ParkReason::NeedsPerson { message, .. } => message.clone(),
        ParkReason::AttemptsExhausted { attempts } => {
            format!("it failed to start {} times", attempts.len())
        }
        ParkReason::AfterEnded { end, reason, .. } => {
            let other = after.other.unwrap_or("the item");
            match after.held {
                Some(label) => hold_ended_text(other, label, *end, reason.as_deref()),
                None => after_ended_text(other, *end, reason.as_deref()),
            }
        }
        ParkReason::Held { note } => note.clone(),
        ParkReason::RunDied {
            run_id, resumes, ..
        } => format!("interrupted: run {run_id} died after {resumes} resumes"),
        _ => "parked for a reason this build doesn't know".to_string(),
    }
}

/// What became of the item a `queue retry --after` or a merge hold waited for, from how the wait
/// `end`ed and the park `reason` of the other item. `None` when it needs a person and nothing more
/// is known.
fn end_cause(end: AfterEnd, reason: Option<&ParkReason>) -> Option<EndCause> {
    match (end, reason.and_then(park_kind_of)) {
        (AfterEnd::OtherLeft, _) => Some(EndCause::Left),
        (_, Some(KIND_SIGN_OFF)) => Some(EndCause::NeedsPerson(PersonNeed::SignOff)),
        (_, Some(KIND_ALREADY_FIXED)) => Some(EndCause::NeedsPerson(PersonNeed::AlreadyFixed)),
        (_, Some(KIND_NOT_READY)) => Some(EndCause::NeedsPerson(PersonNeed::NotReady)),
        (AfterEnd::OtherNeedsPerson, _) => None,
        (AfterEnd::OtherFailed, _) => Some(EndCause::Failed(
            reason
                .map(|r| park_text(r, AfterLabel::default()))
                .filter(|r| !r.trim().is_empty()),
        )),
    }
}

/// Why a `queue retry --after` ended without its retry: `other`, the ticket it waited for, and
/// what happened to it.
fn after_ended_text(other: &str, end: AfterEnd, reason: Option<&ParkReason>) -> String {
    match end_cause(end, reason) {
        Some(EndCause::Left) => {
            format!("{other} left the queue before it merged; retry this one again")
        }
        Some(EndCause::NeedsPerson(PersonNeed::SignOff)) => {
            format!("{other}, which it waited on, needs a sign-off")
        }
        Some(EndCause::NeedsPerson(PersonNeed::AlreadyFixed)) => {
            format!("{other}, which it waited on, was found already fixed")
        }
        Some(EndCause::NeedsPerson(PersonNeed::NotReady)) => {
            format!("{other}, which it waited on, isn't ready")
        }
        None => format!("{other}, which it waited on, needs a person"),
        Some(EndCause::Failed(why)) => format!(
            "{other}, which it waited on, failed: {}",
            why.as_deref().unwrap_or("no reason given")
        ),
    }
}

/// Why a merge hold (`queue hold --after`) of the item `label` ended without its merge: `other`,
/// the ticket it waited for, and what happened to it.
fn hold_ended_text(other: &str, label: &str, end: AfterEnd, reason: Option<&ParkReason>) -> String {
    match end_cause(end, reason) {
        Some(cause) => end_reason(other, label, &cause),
        None => format!("{other}, which its merge waited on, needs a person"),
    }
}

/// The retry that waits for another item (`queue retry --after`). A hold without a retry isn't
/// conductor's, so it has none.
fn retry_after(item: &RunkonItem) -> Option<RetryAfter> {
    let after = item.after.as_ref()?;
    let (action, _) = retry_action(after.then.as_ref()?, &item.phase);
    Some(RetryAfter {
        item_id: after.item.to_string(),
        ticket_id: item.payload.after_ticket_id.clone().unwrap_or_default(),
        action,
    })
}

/// Where the item's ready check is; `None` when it isn't checked.
fn check_state(item: &RunkonItem) -> Option<CheckState> {
    let recorded = item.payload.check.as_ref().and_then(|c| c.state);
    recorded.or_else(|| check_state_in_phase(item))
}

/// Whether [`to_view`] reads the remembered answer of `item`'s check: for its check, or for the
/// questions of its park. Only the park of a ticket that isn't ready shows questions, and
/// [`stored_park_kind`] knows that park by its check being held, so an item with no check state
/// has no use for the answer, parked or not. [`check_state`] decides both.
pub(in crate::queue) fn uses_answer(item: &RunkonItem) -> bool {
    check_state(item).is_some()
}

/// The item's ready check, or `None` when it isn't checked. The verdict, questions and time are
/// those of the ticket's remembered `answer`.
fn item_check(
    item: &RunkonItem,
    run_id: Option<String>,
    answer: Option<&StoredVerdict>,
) -> Option<ItemCheck> {
    let mut record = item.payload.check.clone().unwrap_or_default();
    let state = check_state(item)?;
    // Only an item held for nothing but an edit during its check is settling (#4220).
    if !(record.edited_during_check && state == CheckState::Held) {
        record.settling_until = None;
    }
    Some(ItemCheck {
        state,
        note: record.note,
        run_id,
        fingerprint: check_fingerprint(&item.phase)
            .map(str::to_string)
            .or(record.fingerprint),
        verdict: answer.map(|a| a.verdict),
        questions: answer.and_then(|a| a.questions.clone()),
        checked_at: answer.map(|a| a.checked_at.clone()),
        settling_until: record.settling_until,
    })
}

/// The stored `verdict` of ticket `ticket_id` as the remembered result of its `check` phase. The
/// text of a `ready` answer, which says what the check looked at, is the advance's note.
pub fn to_remembered(ticket_id: &str, verdict: &StoredVerdict) -> Result<RememberedResult> {
    Ok(RememberedResult {
        subject: ticket_id.to_string(),
        phase: CHECK_PHASE.into(),
        fingerprint: verdict.fingerprint.clone(),
        outcome: match verdict.verdict {
            Verdict::Ready => RememberedOutcome::Advance {
                note: verdict.questions.clone(),
            },
            Verdict::NotReady => RememberedOutcome::Park {
                kind: KIND_NOT_READY.to_string(),
                reason: verdict.questions.clone().unwrap_or_default(),
            },
        },
        run_id: verdict.run_id.clone(),
        recorded_at: parse_time(&verdict.checked_at).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "the ready check of ticket {ticket_id} has an unreadable checked_at: {:?}",
                verdict.checked_at
            ))
        })?,
    })
}

/// The verdict that the remembered `result` of a `check` phase stands for. A park with no reason
/// comes back with no questions.
pub fn from_remembered(result: &RememberedResult) -> Result<StoredVerdict> {
    let (verdict, questions) = match &result.outcome {
        RememberedOutcome::Advance { note } => (Verdict::Ready, note.clone()),
        RememberedOutcome::Park { kind, reason } if kind == KIND_NOT_READY => (
            Verdict::NotReady,
            Some(reason.clone()).filter(|r| !r.is_empty()),
        ),
        other => {
            return Err(ConductorError::Workflow(format!(
                "the remembered check of ticket {} isn't a ready check's answer: {other:?}",
                result.subject
            )))
        }
    };
    Ok(StoredVerdict {
        fingerprint: result.fingerprint.clone(),
        verdict,
        questions,
        run_id: result.run_id.clone(),
        checked_at: result.recorded_at.to_rfc3339(),
    })
}

/// Whether `item` is handed off (#4076): its hand-off is finished and it isn't done.
pub(in crate::queue) fn is_handed_off(item: &RunkonItem) -> bool {
    item.payload.handed_off.as_ref().is_some_and(|h| h.finished)
        && !matches!(item.phase, PhaseState::Done { .. })
}

/// Whether `item` is in the `handoff` phase, where its rule's workflow runs (#4076).
pub(in crate::queue) fn in_handoff(item: &RunkonItem) -> bool {
    matches!(&item.phase, PhaseState::InPhase { name, .. } if name.as_str() == HANDOFF_PHASE)
}

/// Hand `item`, approved, off by a `[[queue.finish_on_approve]]` rule with `reason` (#4076). It
/// never prepares, so nothing is pushed to its branch. With a `workflow` it waits in the `handoff`
/// phase for that workflow to run; without one it is handed off now, waiting in `merge`, which the
/// host never starts for it.
pub(in crate::queue) fn add_handoff(
    item: &mut RunkonItem,
    reason: String,
    workflow: Option<String>,
) {
    let finished = workflow.is_none();
    item.phases.retain(|p| p.as_str() != PREPARE_PHASE);
    if !finished && !item.phases.iter().any(|p| p.as_str() == HANDOFF_PHASE) {
        let at = item
            .phases
            .iter()
            .position(|p| p.as_str() == RUN_PHASE)
            .map_or(item.phases.len(), |run| run + 1);
        item.phases.insert(at, HANDOFF_PHASE.into());
    }
    item.phase = PhaseState::in_phase(
        if finished { MERGE_PHASE } else { HANDOFF_PHASE },
        PhaseStep::Waiting,
    );
    item.payload.handed_off = Some(HandOff {
        reason,
        workflow,
        finished,
    });
    item.payload.hold_merge = None;
}

/// Mark the hand-off of `payload` finished: its workflow completed (#4076).
pub(in crate::queue) fn finish_handoff(payload: &mut ConductorItem) {
    if let Some(handoff) = payload.handed_off.as_mut() {
        handoff.finished = true;
    }
}

/// Carry over to `after`, the item `before` mapped again from its view by a command, what the view
/// doesn't say of its hand-off (#4076): the rule's workflow, the hand-off's run, and the
/// `handoff` phase in its plan and as its phase. The view shows the hand-off's run as the item's
/// run, so the ticket run comes back from `before` too.
///
/// Only while the view says the item is still handed off, or still in the phase of its run (which
/// the view shows as the ticket run's): a command that moved it elsewhere ended the hand-off.
pub(in crate::queue) fn keep_handoff(before: &RunkonItem, after: &mut RunkonItem) {
    let Some(handoff) = before.payload.handed_off.clone() else {
        return;
    };
    let still_handed_off = !in_handoff(before) && after.payload.handed_off.is_some();
    let still_in_handoff = in_handoff(before)
        && matches!(&after.phase, PhaseState::InPhase { name, .. } if name.as_str() == RUN_PHASE);
    if !still_handed_off && !still_in_handoff {
        return;
    }
    after.payload.handed_off = Some(handoff);
    after.payload.runs.handoff = before.payload.runs.handoff.clone();
    after.phases.retain(|p| p.as_str() != PREPARE_PHASE);
    if still_handed_off {
        return;
    }
    if !after.phases.iter().any(|p| p.as_str() == HANDOFF_PHASE) {
        after.phases = before.phases.clone();
    }
    after.payload.runs.run = before.payload.runs.run.clone();
    if let PhaseState::InPhase { name, .. } = &mut after.phase {
        *name = HANDOFF_PHASE.into();
    }
    if let Some(park) = after.park.as_mut() {
        match &mut park.reason {
            ParkReason::Failed { phase, .. } | ParkReason::NeedsPerson { phase, .. }
                if phase.as_ref().is_some_and(|p| p.as_str() == RUN_PHASE) =>
            {
                *phase = Some(HANDOFF_PHASE.into());
            }
            _ => {}
        }
    }
}

/// Whether `item`'s plan has the `prepare` phase (#4217). One stored before it, or in a repo
/// without `merge-prepared`, merges with `verify-and-merge` in one run.
pub fn has_prepare(item: &RunkonItem) -> bool {
    item.phases.iter().any(|p| p.as_str() == PREPARE_PHASE)
}

/// Take the `prepare` phase out of `item`'s plan: it merges with `verify-and-merge` in one run.
/// An item waiting to prepare waits to merge instead, with what its phase carries. One with a
/// `prepare-merge` run keeps the phase.
pub(in crate::queue) fn drop_prepare(item: &mut RunkonItem) {
    let PhaseState::InPhase {
        name, step, run_id, ..
    } = &mut item.phase
    else {
        item.phases.retain(|p| p.as_str() != PREPARE_PHASE);
        return;
    };
    if name.as_str() == PREPARE_PHASE {
        if *step != PhaseStep::Waiting || run_id.is_some() {
            return;
        }
        *name = MERGE_PHASE.into();
    }
    item.phases.retain(|p| p.as_str() != PREPARE_PHASE);
}

/// Put the `prepare` phase into `item`'s plan, before `merge`. Its phase stays where it is.
pub(in crate::queue) fn add_prepare(item: &mut RunkonItem) {
    if has_prepare(item) {
        return;
    }
    let at = item
        .phases
        .iter()
        .position(|p| p.as_str() == MERGE_PHASE)
        .unwrap_or(item.phases.len());
    item.phases.insert(at, PREPARE_PHASE.into());
}

/// Whether `item` has the park that conductor before 0.45.0 sent a PR back to `prepare-merge` with
/// ([`upgrade_sent_back_park`]).
pub(in crate::queue) fn has_sent_back_park(item: &RunkonItem) -> bool {
    item.park
        .as_ref()
        .is_some_and(|p| park_kind_of(&p.reason) == Some(LEGACY_KIND_PREPARE_AGAIN))
}

/// Move `item`, which a runner before 0.45.0 parked to send its PR back to `prepare-merge` and
/// stopped before it moved it on ([`has_sent_back_park`]), to waiting in `prepare` with no run, as
/// a send-back leaves an item now (#4351). It gets a record of the park, so its next run is told
/// why too. True when it moved.
///
/// The phase is written here and not with runkon's `send_back`, which refuses a parked item, and
/// one the stopped runner still has a claim on.
pub(in crate::queue) fn upgrade_sent_back_park(item: &mut RunkonItem) -> bool {
    if !has_sent_back_park(item) {
        return false;
    }
    let Some(park) = item.park.take() else {
        return false;
    };
    let text = park_text(&park.reason, AfterLabel::default());
    let kind = sent_back_reason(&text);
    item.send_backs.push(SendBack::stored(
        MERGE_PHASE.into(),
        PREPARE_PHASE.into(),
        park.reason.run_id().map(str::to_string),
        park.since,
        SendBackReason::new(kind.as_str(), text),
        true,
    ));
    add_prepare(item);
    item.phase = PhaseState::in_phase(PREPARE_PHASE, PhaseStep::Waiting);
    forget_preparation(&mut item.payload);
    true
}

/// Whether `item` is `prepared`: its `prepare-merge` run completed, and it waits in `merge` for
/// its turn, unparked and with no run.
pub(in crate::queue) fn is_prepared(item: &RunkonItem) -> bool {
    has_prepare(item)
        && item.park.is_none()
        && !waits_for_retry(item)
        && matches!(
            &item.phase,
            PhaseState::InPhase {
                name,
                step: PhaseStep::Waiting,
                run_id: None,
                ..
            } if name.as_str() == MERGE_PHASE
        )
}

/// What a send-back to `prepare` changes in conductor's own data: the runs of the old preparation
/// and merge are forgotten, and its base is its new `prepare-merge` run's to bring in
/// ([`ConductorItem::base_to_prepare`]). runkon moves the item.
pub(super) fn forget_preparation(payload: &mut ConductorItem) {
    payload.runs.prepare = None;
    payload.runs.merge = None;
    // A sign-off was for the PR as it was: the new preparation asks again if it needs one.
    payload.sign_off = None;
    payload.base_to_prepare = true;
}

/// Whether the person's command that moved `before` to `after` retried it from a park in the merge
/// lane into `prepare` (#4218): its new `prepare-merge` run brings the base in, so it is
/// [`ConductorItem::base_to_prepare`].
pub(in crate::queue) fn retried_into_prepare(before: &RunkonItem, after: &RunkonItem) -> bool {
    let parked_in_merge_lane = before.park.is_some()
        && matches!(
            &before.phase,
            PhaseState::InPhase { name, .. } if matches!(name.as_str(), MERGE_PHASE | PREPARE_PHASE)
        );
    parked_in_merge_lane
        && after.park.is_none()
        && has_prepare(after)
        && matches!(
            &after.phase,
            PhaseState::InPhase { name, .. } if name.as_str() == PREPARE_PHASE
        )
}

fn item_id(id: &str) -> Result<ItemId> {
    ItemId::from_str(id).map_err(Into::into)
}

/// The time in column `column` of the row `id`.
fn time(id: &str, column: &str, text: &str) -> Result<DateTime<Utc>> {
    parse_time(text).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "queue item {id} has an unreadable {column}: {text:?}"
        ))
    })
}
