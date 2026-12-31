//! Why a gate answer was refused (#3822).
//!
//! Every answer names its gate by step ID. One that names no gate, a gate that was already
//! answered, or a step that isn't a waiting gate changes nothing, and gets a [`GateRefusal`]
//! that says what happened and which gates wait now.

use rusqlite::{named_params, Connection, OptionalExtension};

use super::helpers::{gate_step_sql, gate_type_or_name, takes_answer_sql};
use super::manager::wait::{open_gates, WaitGateSummary};
use super::WorkflowRunStep;
use crate::error::{ConductorError, Result};
pub use crate::refusals::{GateRefusal, GateRefusalReason, OpenGate};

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

/// The open gate that `step` is. A function, because neither type is of this crate.
pub(crate) fn open_gate_of_step(step: WorkflowRunStep) -> OpenGate {
    OpenGate {
        gate_type: gate_type_or_name(&step).to_string(),
        run_id: step.workflow_run_id,
        step_id: step.id,
        step_name: step.step_name,
    }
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

    #[test]
    fn a_step_that_is_not_waiting_says_why() {
        let r = GateRefusal {
            reason: no_such_step("s9"),
            waiting_gates: Vec::new(),
        };
        assert_eq!(r.code(), "gate_not_waiting");
        assert_eq!(
            r.message(),
            "step s9 is not a waiting gate of this run: there is no such step"
        );
    }
}
