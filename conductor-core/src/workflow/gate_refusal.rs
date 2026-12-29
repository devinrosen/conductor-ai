//! Why a gate answer was refused (#3822).
//!
//! Every answer names its gate by step ID. One that names no gate, a gate that was already
//! answered, or a step that isn't a waiting gate changes nothing, and gets a [`GateRefusal`]
//! that says what happened and which gates wait now.

use std::fmt;

use chrono::{DateTime, Local, TimeZone};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::helpers::{gate_step_sql, gate_type_or_name, takes_answer_sql};
use super::manager::wait::{open_gates, WaitGateSummary};
use super::WorkflowRunStep;
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;

/// A gate that can be answered now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OpenGate {
    /// The run that owns the gate (a child's, maybe): the one to answer.
    pub run_id: String,
    /// The gate's step, which an answer has to name.
    pub step_id: String,
    pub step_name: String,
    pub gate_type: String,
}

impl From<WaitGateSummary> for OpenGate {
    fn from(gate: WaitGateSummary) -> Self {
        Self {
            run_id: gate.run_id,
            step_id: gate.step_id,
            step_name: gate.step_name,
            gate_type: gate.gate_type,
        }
    }
}

impl From<WorkflowRunStep> for OpenGate {
    fn from(step: WorkflowRunStep) -> Self {
        Self {
            gate_type: gate_type_or_name(&step).to_string(),
            run_id: step.workflow_run_id,
            step_id: step.id,
            step_name: step.step_name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusalReason {
    /// The answer named no gate.
    StepIdMissing,
    AlreadyAnswered {
        approved: bool,
        by: String,
        /// The name of the server key the answer came with (#4536); `None` without one.
        key: Option<String>,
        /// As stored, RFC 3339.
        at: Option<String>,
    },
    /// The step timed out, was cancelled, isn't a gate, or isn't a step of the named run.
    NotWaiting { step_id: String, detail: String },
}

/// A refused gate answer. Its `Display` is the message plus the gates waiting now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRefusal {
    pub reason: GateRefusalReason,
    /// The gates waiting in the named run and its children when the answer was refused.
    pub waiting_gates: Vec<OpenGate>,
}

impl GateRefusal {
    /// Stable code for API clients.
    pub fn code(&self) -> &'static str {
        match self.reason {
            GateRefusalReason::StepIdMissing => "gate_step_id_required",
            GateRefusalReason::AlreadyAnswered { .. } => "gate_already_answered",
            GateRefusalReason::NotWaiting { .. } => "gate_not_waiting",
        }
    }

    /// What happened, without the gates waiting now: `already approved by devin at 14:32`, or
    /// `already approved by devin (iPhone) at 14:32` for an answer with a server key.
    pub fn message(&self) -> String {
        self.message_at(&Local::now())
    }

    /// [`Self::message`], with the answer's time shown against `now`.
    pub fn message_at(&self, now: &DateTime<Local>) -> String {
        match &self.reason {
            GateRefusalReason::StepIdMissing => {
                "the answer must name its gate by step ID".to_string()
            }
            GateRefusalReason::AlreadyAnswered {
                approved,
                by,
                key,
                at,
            } => {
                let verb = if *approved { "approved" } else { "rejected" };
                let by = crate::queue::actor::answerer_with_key(by, key.as_deref());
                match at.as_deref().and_then(parse_time) {
                    Some(at) => {
                        let at = answer_time(&at.with_timezone(&Local), now);
                        format!("already {verb} by {by} at {at}")
                    }
                    None => format!("already {verb} by {by}"),
                }
            }
            GateRefusalReason::NotWaiting { step_id, detail } => {
                format!("step {step_id} is not a waiting gate of this run: {detail}")
            }
        }
    }
}

impl fmt::Display for GateRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; ", self.message())?;
        let gates: Vec<String> = self
            .waiting_gates
            .iter()
            .map(|g| format!("{} (run {}, step ID {})", g.step_name, g.run_id, g.step_id))
            .collect();
        match gates.as_slice() {
            [] => write!(f, "no gate is waiting in this run"),
            [gate] => write!(f, "waiting now: gate {gate}"),
            _ => write!(f, "waiting now: gates {}", gates.join(", ")),
        }
    }
}

/// `HH:MM` for a time on the same day as `now`, else with the date.
fn answer_time<Tz: TimeZone>(at: &DateTime<Tz>, now: &DateTime<Tz>) -> String
where
    Tz::Offset: fmt::Display,
{
    let format = if at.date_naive() == now.date_naive() {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    at.format(format).to_string()
}

/// What an answer needs to know about the step it names.
pub(crate) struct AnswerTarget {
    pub run_id: String,
    pub step_name: String,
    is_gate: bool,
    pub is_open: bool,
    status: String,
    pub answered_by: Option<String>,
    /// The name of the server key of the gate's newest recorded answer (#4536).
    answer_key: Option<String>,
    approved_at: Option<String>,
    ended_at: Option<String>,
}

pub(crate) fn answer_target(conn: &Connection, step_id: &str) -> Result<Option<AnswerTarget>> {
    let sql = format!(
        "SELECT s.workflow_run_id, s.step_name, {gate}, {open}, s.status, s.gate_approved_by,
                s.gate_approved_at, s.ended_at
         FROM workflow_run_steps s WHERE s.id = :id",
        gate = gate_step_sql("s"),
        open = takes_answer_sql("s"),
    );
    let target = conn
        .query_row(&sql, named_params! { ":id": step_id }, |r| {
            Ok(AnswerTarget {
                run_id: r.get(0)?,
                step_name: r.get(1)?,
                is_gate: r.get(2)?,
                is_open: r.get(3)?,
                status: r.get(4)?,
                answered_by: r.get(5)?,
                approved_at: r.get(6)?,
                ended_at: r.get(7)?,
                answer_key: None,
            })
        })
        .optional()?;
    // The key comes from the one lookup of the keys of answered gates.
    Ok(match target {
        Some(mut target) => {
            let mut keys = crate::queue::gate_keys(conn, &[(target.run_id.as_str(), step_id)])?;
            target.answer_key = keys.remove(step_id).map(|key| key.name);
            Some(target)
        }
        None => None,
    })
}

impl AnswerTarget {
    /// Why this step takes no answer. Only for a step that isn't open.
    pub(crate) fn closed_reason(&self, step_id: &str) -> GateRefusalReason {
        // `on_reject = continue` turns a rejected step `completed`, so the status doesn't tell
        // a rejection from an approval. Only an approval has a `gate_approved_at`.
        let answer = match (&self.approved_at, &self.answered_by) {
            (Some(at), by) => Some((true, by.clone(), Some(at.clone()))),
            (None, Some(by)) if !matches!(self.status.as_str(), "running" | "waiting") => {
                Some((false, Some(by.clone()), self.ended_at.clone()))
            }
            _ => None,
        };
        if let Some((approved, by, at)) = answer {
            return GateRefusalReason::AlreadyAnswered {
                approved,
                by: by.unwrap_or_else(|| "someone".to_string()),
                key: self.answer_key.clone(),
                at,
            };
        }
        let detail = if !self.is_gate {
            "it is not a gate".to_string()
        } else if self.status == "timed_out" {
            "it timed out".to_string()
        } else if self.status == "skipped" {
            // Nobody would read the answer (#3855).
            "the run was resumed from an earlier step, so this gate is closed; it asks again at \
             a new gate, and that one takes the answer"
                .to_string()
        } else {
            format!("its status is {}", self.status)
        };
        GateRefusalReason::NotWaiting {
            step_id: step_id.to_string(),
            detail,
        }
    }
}

/// The error for an answer refused for `reason`. `run_id` is the run whose waiting gates it
/// names.
pub(crate) fn refused(
    conn: &Connection,
    run_id: Option<&str>,
    reason: GateRefusalReason,
) -> ConductorError {
    let waiting_gates = match run_id.map(|id| open_gates(conn, id)).transpose() {
        Ok(gates) => gates.unwrap_or_default(),
        Err(e) => return e,
    };
    ConductorError::GateAnswerRefused(Box::new(GateRefusal {
        reason,
        waiting_gates,
    }))
}

/// The error for an answer to `step_id`, which is not open.
pub(crate) fn refused_step(conn: &Connection, step_id: &str) -> ConductorError {
    match answer_target(conn, step_id) {
        Ok(Some(target)) => refused(conn, Some(&target.run_id), target.closed_reason(step_id)),
        Ok(None) => refused(conn, None, no_such_step(step_id)),
        Err(e) => e,
    }
}

pub(crate) fn no_such_step(step_id: &str) -> GateRefusalReason {
    GateRefusalReason::NotWaiting {
        step_id: step_id.to_string(),
        detail: "there is no such step".to_string(),
    }
}

/// An error unless `step_id` is a gate that can be answered now.
pub(crate) fn ensure_open(conn: &Connection, step_id: &str) -> Result<()> {
    match answer_target(conn, step_id)? {
        Some(target) if target.is_open => Ok(()),
        _ => Err(refused_step(conn, step_id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn refusal(reason: GateRefusalReason, waiting: &[&str]) -> GateRefusal {
        GateRefusal {
            reason,
            waiting_gates: waiting
                .iter()
                .map(|name| OpenGate {
                    run_id: "run1".into(),
                    step_id: format!("{name}-id"),
                    step_name: (*name).into(),
                    gate_type: "human_review".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn the_time_has_a_date_only_on_another_day() {
        let zone = FixedOffset::east_opt(2 * 3600).unwrap();
        let time = |s: &str| parse_time(s).unwrap().with_timezone(&zone);
        let now = time("2026-12-13T20:00:00Z");
        assert_eq!(answer_time(&time("2026-12-13T12:32:10Z"), &now), "14:32");
        assert_eq!(
            answer_time(&time("2026-12-11T12:32:10Z"), &now),
            "2026-12-11 14:32"
        );
        // 23:30 UTC is already the 13th in this zone.
        assert_eq!(answer_time(&time("2026-12-12T23:30:00Z"), &now), "01:30");
    }

    #[test]
    fn an_answered_gate_says_who_and_when() {
        let now = crate::test_helpers::t0();
        let local_now = now.with_timezone(&Local);
        let answered = |approved, at| {
            refusal(
                GateRefusalReason::AlreadyAnswered {
                    approved,
                    by: "devin".into(),
                    key: None,
                    at,
                },
                &[],
            )
        };
        let r = answered(true, Some(now.to_rfc3339()));
        let local = now.with_timezone(&Local).format("%H:%M").to_string();
        assert_eq!(
            r.message_at(&local_now),
            format!("already approved by devin at {local}")
        );
        // A day later, the time has its date.
        let day = local_now.format("%Y-%m-%d").to_string();
        assert_eq!(
            r.message_at(&(local_now + chrono::Duration::days(1))),
            format!("already approved by devin at {day} {local}")
        );
        assert_eq!(r.code(), "gate_already_answered");
        assert_eq!(
            answered(false, None).message_at(&local_now),
            "already rejected by devin"
        );
    }

    #[test]
    fn an_answer_with_a_key_names_the_person_and_the_key() {
        let now = crate::test_helpers::t0();
        let local_now = now.with_timezone(&Local);
        let local = local_now.format("%H:%M").to_string();
        let answered = |approved, key: Option<&str>| {
            refusal(
                GateRefusalReason::AlreadyAnswered {
                    approved,
                    by: "sam".into(),
                    key: key.map(str::to_string),
                    at: Some(now.to_rfc3339()),
                },
                &[],
            )
            .message_at(&local_now)
        };
        assert_eq!(
            answered(true, Some("iPhone")),
            format!("already approved by sam (iPhone) at {local}")
        );
        assert_eq!(
            answered(false, Some("iPhone")),
            format!("already rejected by sam (iPhone) at {local}")
        );
        assert_eq!(
            answered(true, None),
            format!("already approved by sam at {local}")
        );
    }

    #[test]
    fn the_refusal_names_the_gates_waiting_now() {
        let missing = |waiting: &[&str]| refusal(GateRefusalReason::StepIdMissing, waiting);
        assert_eq!(missing(&[]).code(), "gate_step_id_required");
        assert_eq!(
            missing(&[]).to_string(),
            "the answer must name its gate by step ID; no gate is waiting in this run"
        );
        assert_eq!(
            missing(&["plan"]).to_string(),
            "the answer must name its gate by step ID; waiting now: gate plan (run run1, step \
             ID plan-id)"
        );
        assert_eq!(
            missing(&["a", "b"]).to_string(),
            "the answer must name its gate by step ID; waiting now: gates a (run run1, step ID \
             a-id), b (run run1, step ID b-id)"
        );
    }

    #[test]
    fn a_step_that_is_not_waiting_says_why() {
        let r = refusal(no_such_step("s9"), &[]);
        assert_eq!(r.code(), "gate_not_waiting");
        assert_eq!(
            r.message(),
            "step s9 is not a waiting gate of this run: there is no such step"
        );
    }
}
