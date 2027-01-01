//! The request a person has to answer for a queue item, and the reason it needs one (#3924,
//! part 2 of #3922).
//!
//! [`person_request`] works out the request from the open gate (which always wins) or the item's
//! park ([`park_kind_at`]). [`NeedsPerson`], [`needs_person`] and [`needs_person_reason`]
//! derive from it. This module sits above `parking` and below `readiness`, `wait` and
//! `item_wait`.

use chrono::{DateTime, Utc};

use super::parking::{park_kind_at, ParkKind};
use super::retry::RetryPlan;
use super::QueueItem;
use crate::waits::{
    ActionKind, Claim, Claimant, PersonRequest, PersonRequestKind, RequestAction, Subject,
};
use crate::workflow::{PersonScriptWait, WaitGateSummary};

/// The request a person has to answer for `item` at `now`, or `None` when it only waits.
///
/// An open person gate (`waiting_gate`) comes first, with the kind `gate_kind` from
/// [`crate::waits::classify_waiting_gate`] (plain [`PersonRequestKind::Gate`] when not given).
/// Then the park: a sign-off, a failure (with the retry options from `retry`), a failure that is
/// being fixed (a `Failed` request with a [`Claim`], which needs no person until the mark runs
/// out), already fixed, or not ready. A dependency park and every other state give `None`.
pub fn person_request(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    gate_kind: Option<PersonRequestKind>,
    retry: Option<&RetryPlan>,
    now: DateTime<Utc>,
) -> Option<PersonRequest> {
    let subject = Subject::QueueItem {
        id: item.id.clone(),
    };
    if let Some(gate) = waiting_gate {
        let kind = gate_kind.unwrap_or(PersonRequestKind::Gate);
        let since = gate
            .waiting_since
            .clone()
            .unwrap_or_else(|| item.updated_at.clone());
        let request = PersonRequest::new(
            kind,
            subject,
            Some(Subject::Run {
                id: gate.run_id.clone(),
            }),
            since,
            gate_actions(gate),
            None,
        );
        return Some(request.with_gate(&gate.run_id, &gate.step_id));
    }
    let label = item.label();
    let (kind, actions, claim) = match park_kind_at(item, now)? {
        ParkKind::SignOff => (
            PersonRequestKind::MergeSignOff { criteria_count: 0 },
            vec![RequestAction {
                action: ActionKind::Approve,
                does: format!(
                    "Signs off the PR, so the queue merges it: `{}`.",
                    super::start_hold::approve_command(&label)
                ),
            }],
            None,
        ),
        ParkKind::Failed => (PersonRequestKind::Failed, retry_actions(retry), None),
        ParkKind::BeingFixed => {
            let claim = item.being_fixed.as_ref().map(|bf| Claim {
                // `queue fixing` doesn't record who set the mark.
                by: Claimant::Person { name: None },
                note: Some(bf.note.clone()),
                since: bf.since.clone(),
                until: Some(bf.until.clone()),
            });
            (PersonRequestKind::Failed, retry_actions(retry), claim)
        }
        ParkKind::AlreadyFixed => (
            PersonRequestKind::AlreadyFixed,
            vec![
                RequestAction {
                    action: ActionKind::CloseAsFixed,
                    does: format!(
                        "Closes the ticket as already fixed: \
                         `conductor queue retry {label} --close-as-fixed`."
                    ),
                },
                RequestAction {
                    action: ActionKind::Retry {
                        options: vec![super::RetryAction::StartOver.as_str().to_string()],
                    },
                    does: format!(
                        "Starts the ticket over: `{}`.",
                        super::retry::start_over_command(&label)
                    ),
                },
            ],
            None,
        ),
        ParkKind::NotReady => (
            PersonRequestKind::NotReady,
            vec![
                RequestAction {
                    action: ActionKind::AnswerOnTicket {
                        url: item.ticket_url.clone(),
                    },
                    does: "Answer the check's questions on the ticket; an edit or comment \
                           checks it again."
                        .to_string(),
                },
                RequestAction {
                    action: ActionKind::StartAnyway,
                    does: format!(
                        "Starts the ticket without the check: `{}`.",
                        super::start_hold::approve_command(&label)
                    ),
                },
            ],
            None,
        ),
        // Held before it starts (#4600): a person takes the label off, or starts a ticket by an
        // untrusted author once they read it.
        ParkKind::StartHeld => {
            use super::start_hold::HoldEnd;
            let end =
                super::start_hold::hold_end(&label, &item.ticket_source_id, &item.start_holds);
            let action = match end {
                Some(HoldEnd::TakeLabelOff(command)) => RequestAction {
                    action: ActionKind::AnswerOnTicket {
                        url: item.ticket_url.clone(),
                    },
                    does: format!("Read the ticket, then take the label off: `{command}`."),
                },
                Some(HoldEnd::Approve(command)) => RequestAction {
                    action: ActionKind::StartAnyway,
                    does: format!("Starts the ticket once you have read it: `{command}`."),
                },
                None => RequestAction {
                    action: ActionKind::StartAnyway,
                    does: format!(
                        "Starts the ticket once you have read it: `{}`.",
                        super::start_hold::approve_command(&label)
                    ),
                },
            };
            (PersonRequestKind::NotReady, vec![action], None)
        }
        // A person merges its PR (#3920), which needs nothing from the queue: no request. A
        // settling item (#4220) waits for the runner's re-check, and a retrying one (#4265) for
        // the runner's retry of its merge, not for a person.
        ParkKind::Waiting | ParkKind::Held | ParkKind::Settling | ParkKind::TransientRetry => {
            return None
        }
    };
    Some(PersonRequest::new(
        kind,
        subject,
        None,
        item.updated_at.clone(),
        actions,
        claim,
    ))
}

/// The request of a running script step of `item`'s run that waits for a person (#4616): the
/// script's message, with no actions, since nothing in conductor answers it. The item's own
/// request ([`person_request`]), from a gate or a park, comes first, so this is for an item that
/// has none.
pub fn script_wait_request(item: &QueueItem, wait: &PersonScriptWait) -> PersonRequest {
    let subject = Subject::QueueItem {
        id: item.id.clone(),
    };
    crate::waits::script_wait_request(wait, subject)
}

/// [`person_request`], then the request of the script wait `script_wait` when there is no other.
pub fn person_request_with_script_wait(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    gate_kind: Option<PersonRequestKind>,
    retry: Option<&RetryPlan>,
    script_wait: Option<&PersonScriptWait>,
    now: DateTime<Utc>,
) -> Option<PersonRequest> {
    person_request(item, waiting_gate, gate_kind, retry, now)
        .or_else(|| script_wait.map(|wait| script_wait_request(item, wait)))
}

/// The kind of the request a just-parked `item` puts to a person at `now`, for its
/// `queue.item_parked` notification (#3928): `Failed`, `MergeSignOff` or `AlreadyFixed`. A
/// park that notifies always asks a person, so anything else (a dependency park, a check
/// hold, which has its own `queue.items_not_ready`) is logged and reported as `Failed`.
pub(super) fn park_notice_kind(item: &QueueItem, now: DateTime<Utc>) -> PersonRequestKind {
    match person_request(item, None, None, None, now).map(|r| r.kind) {
        Some(PersonRequestKind::NotReady) | None => {
            tracing::warn!(
                item = %item.id,
                "a parked item that notifies asks no decision of a person; reporting it as failed"
            );
            PersonRequestKind::Failed
        }
        Some(kind) => kind,
    }
}

/// Approve or reject an open gate.
fn gate_actions(gate: &WaitGateSummary) -> Vec<RequestAction> {
    vec![
        RequestAction {
            action: ActionKind::Approve,
            does: format!(
                "Approves the gate, so the run goes on: `{}`.",
                gate.approve_command()
            ),
        },
        RequestAction {
            action: ActionKind::Reject,
            does: format!(
                "Rejects the gate, which fails the run unless the gate continues on a rejection: \
                 `{}`.",
                gate.reject_command()
            ),
        },
    ]
}

/// A retry with the plan's options, the recommended one first. No plan, no action.
fn retry_actions(retry: Option<&RetryPlan>) -> Vec<RequestAction> {
    let Some(plan) = retry else {
        return Vec::new();
    };
    let Some(recommended) = plan.recommended() else {
        return Vec::new();
    };
    vec![RequestAction {
        action: ActionKind::Retry {
            options: plan
                .options
                .iter()
                .map(|o| o.action.as_str().to_string())
                .collect(),
        },
        does: recommended.description.clone(),
    }]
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
    needs_person_at(item, waiting_gate, Utc::now())
}

/// [`needs_person`] at `now`.
pub fn needs_person_at(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    now: DateTime<Utc>,
) -> bool {
    needs_person_reason_at(item, waiting_gate, now).is_some()
}

/// Why an item needs a person (#3867). [`needs_person`] is `needs_person_reason(..).is_some()`,
/// so callers that need the cause (`queue wait`, the colors of `queue status`) map from this one
/// result instead of re-deriving it. It derives from the item's person request
/// ([`person_request`], #3924): see [`NeedsPerson::from_request`].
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
    /// A script step of the item's run waits for a person (#4616). The item stays `running`.
    ScriptWait,
}

impl NeedsPerson {
    /// The reason `req` gives if it needs a person at `now`, or `None` while a claim holds it.
    pub fn of_request(req: &PersonRequest, from_gate: bool, now: DateTime<Utc>) -> Option<Self> {
        req.needs_person_at(now)
            .then(|| Self::from_request(req, from_gate))
    }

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
            PersonRequestKind::ScriptWait => NeedsPerson::ScriptWait,
            _ => NeedsPerson::Gate,
        }
    }
}

/// The reason `item` needs a person now, or `None` when it doesn't. A gate comes first. The
/// item's person request ([`person_request`]), unless a claim holds it (a
/// failure marked as being fixed, until the mark runs out).
pub fn needs_person_reason(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
) -> Option<NeedsPerson> {
    needs_person_reason_at(item, waiting_gate, Utc::now())
}

/// [`needs_person_reason`] at `now`.
pub fn needs_person_reason_at(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    now: DateTime<Utc>,
) -> Option<NeedsPerson> {
    let req = person_request(item, waiting_gate, None, None, now)?;
    NeedsPerson::of_request(&req, waiting_gate.is_some(), now)
}

/// The command a person runs to answer the queue item `item_id`'s request of `kind`, for a
/// client that shows one line (the TUI's Needs you list, #3930). The same `next:` commands
/// `conductor queue wait` prints: a sign-off is approved, a not-ready ticket is answered on
/// the ticket or started anyway, and a failed or already-fixed item takes the retry its plan
/// recommends. `None` for any other kind, or when the item is gone.
pub fn recommended_command(
    conn: &rusqlite::Connection,
    item_id: &str,
    kind: &PersonRequestKind,
) -> crate::error::Result<Option<String>> {
    let Some(item) = super::find_item(conn, item_id)? else {
        return Ok(None);
    };
    let label = item.label();
    Ok(match kind {
        PersonRequestKind::MergeSignOff { .. } => Some(super::start_hold::approve_command(&label)),
        // Held before it starts (#4600): take the label off, or start it once read.
        PersonRequestKind::NotReady if !item.start_holds.is_empty() => {
            super::start_hold::next_command(&label, &item.ticket_source_id, &item.start_holds)
        }
        PersonRequestKind::NotReady => Some(format!(
            "answer on the ticket ({}), or {}",
            item.ticket_url,
            super::start_hold::approve_command(&label)
        )),
        PersonRequestKind::Failed | PersonRequestKind::AlreadyFixed => {
            Some(match super::retry::retry_plan_or_none(conn, &item) {
                Some(plan) => plan.command(&label),
                None => format!("conductor queue retry {label}"),
            })
        }
        _ => None,
    })
}
