//! The refusals a [`ConductorError`](crate::error::ConductorError) holds (#4708): plain types that
//! say why something was refused, and what a person reads then. The modules that refuse make them
//! and re-export them: `conductor_core::queue`, `conductor_core::workflow` and `conductor_core::usage`.

use std::fmt;

use chrono::{DateTime, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// Parse an RFC 3339 timestamp; `None` when it doesn't parse.
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Who answered, with the name of the key they answered with when there was one: `sam (iPhone)`,
/// as text for a person shows it (#4536).
pub fn answerer_with_key(by: &str, key_name: Option<&str>) -> String {
    match key_name {
        Some(key) => format!("{by} ({key})"),
        None => by.to_string(),
    }
}

/// Declares an enum of refusal reasons with each reason's code, so that its `ALL` can't miss one.
macro_rules! refusal_reasons {
    ($(#[$about:meta])* $name:ident { $($(#[$doc:meta])* $reason:ident => $code:literal,)+ }) => {
        $(#[$about])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($(#[$doc])* $reason,)+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$reason),+];

            /// Stable code for API clients.
            pub fn code(self) -> &'static str {
                match self {
                    $(Self::$reason => $code,)+
                }
            }
        }
    };
}

refusal_reasons! {
    /// Why a retry was refused.
    RetryRefusalReason {
        /// No queue item has the ID.
        NotFound => "queue_item_not_found",
        /// The item is in another state than failed (or already fixed).
        NotFailed => "queue_item_not_failed",
        /// The item waits behind another one.
        Waiting => "queue_item_waiting",
        NeedsSignOff => "queue_item_needs_sign_off",
        /// The action or step doesn't apply to the item, or its run can't be resumed (also by a
        /// retry without options, #4450).
        Unavailable => "queue_retry_unavailable",
        /// Someone else moved the item between the read and the write.
        Changed => "queue_item_changed",
    }
}

/// A refused retry. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRefusal {
    pub reason: RetryRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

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

refusal_reasons! {
    /// Why `queue answer` refused an answer of its own accord. The refusals it shares with
    /// `queue recheck` are a [`RecheckRefusal`], those of an agent's permission a
    /// [`AgentRefusal`], and a private name a
    /// [`crate::private_names::PrivateNamesRefusal`].
    AnswerRefusalReason {
        /// The item isn't held as not ready: there is no question to answer.
        NotHeld => "queue_item_not_held",
        /// The ticket isn't a GitHub issue, or its repo isn't on GitHub.
        NotGithub => "queue_answer_not_github",
        /// The text is empty.
        EmptyText => "queue_answer_empty",
    }
}

/// A refused answer. Nothing was posted or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerRefusal {
    pub reason: AnswerRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

/// The step that failed after the comment was posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerStep {
    /// Reading the issue, or one of its blockers, again.
    Sync,
    /// Making the check due.
    Recheck,
}

/// An answer that was posted, after which the sync or the recheck failed. The comment stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerUnfinished {
    /// The posted comment, when `gh` printed its URL.
    pub comment_url: Option<String>,
    pub failed: AnswerStep,
    /// The command (or commands, in order) to run next.
    pub next: String,
    /// The sentence to show a person: that the comment was posted, what failed, and `next`.
    pub message: String,
}

/// Who refused an agent's action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RefusedBy {
    /// The watch mode in force doesn't allow it.
    Mode,
    /// The repo's `[queue.agent]` doesn't allow it, or the repo has none.
    Policy,
    /// Only a person takes it, in every mode.
    Person,
}

impl RefusedBy {
    pub fn name(self) -> &'static str {
        match self {
            RefusedBy::Mode => "mode",
            RefusedBy::Policy => "policy",
            RefusedBy::Person => "person",
        }
    }
}

/// An agent's action that was refused. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentRefusal {
    /// The command refused: `queue retry`, `answering a gate`, …
    pub action: String,
    /// The key that refused it (`retry`, `answer_gates`, …), or `person` for an action only a
    /// person takes.
    pub key: String,
    /// The watch mode in force.
    pub mode: String,
    /// Whether the mode, the repo's policy or the rule that only a person takes it refused it.
    pub by: RefusedBy,
    /// The repo's slug, when the action has one.
    pub repo: Option<String>,
    /// The refusal in words, naming all of the above.
    pub message: String,
}

impl fmt::Display for AgentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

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
                let by = answerer_with_key(by, key.as_deref());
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AdmissionReason {
    /// The projection is within the thresholds.
    Fits,
    /// The 5-hour projection is over the threshold but the window resets before
    /// the run would end.
    ResetsBeforeEnd,
    /// `[usage] enabled = false`.
    Disabled,
    NoAgentSteps,
    /// Neither window has a reading and the probe gave none: admitted rather than
    /// blocking all work.
    UnknownUsage,
    /// The 7-day estimate is within its threshold and there is no 5-hour figure to
    /// project against.
    NoFiveHourReading,
    FiveHourOver,
    SevenDayOver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunSizeSource {
    /// Median of the workflow's runs in this repo.
    Repo,
    /// Median of the workflow's runs in every repo.
    AllRepos,
    /// `[usage] default_run_cost_usd` / `default_run_minutes`.
    Default,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunSize {
    pub cost_usd: f64,
    pub duration_secs: i64,
    pub samples: usize,
    pub source: RunSizeSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WindowCheck {
    pub estimated_pct: f64,
    /// Points per dollar.
    pub k: f64,
    pub projected_points: f64,
    pub projected_pct: f64,
    pub threshold_pct: f64,
    /// RFC 3339.
    pub resets_at: Option<String>,
    /// `resets_at` in local time, as shown to the user.
    pub resets_at_local: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdmissionDecision {
    pub admitted: bool,
    /// Admitted only because of `force`: the check would have refused.
    pub forced: bool,
    pub reason: AdmissionReason,
    pub workflow: String,
    pub repo_id: Option<String>,
    pub size: RunSize,
    pub five_hour: Option<WindowCheck>,
    pub seven_day: Option<WindowCheck>,
    pub checked_at: String,
    pub probed: bool,
    pub probe_error: Option<String>,
    /// The human sentence; the text of the refusal error.
    pub message: String,
}

/// What keeps a repo from being removed (#4586): work of it that hasn't ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemovalBlocker {
    /// A queue item of the repo that isn't finished.
    QueueItem {
        id: String,
        /// The ticket, as the queue labels it: `my-app#41`.
        ticket: String,
        state: String,
    },
    /// A workflow run of the repo that hasn't ended; `status` is `paused` for a paused one.
    WorkflowRun {
        id: String,
        workflow: String,
        status: String,
    },
    /// An agent run of the repo that hasn't ended.
    AgentRun { id: String, status: String },
}

impl fmt::Display for RemovalBlocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemovalBlocker::QueueItem { ticket, state, .. } => {
                write!(f, "queue item {ticket} ({state})")
            }
            RemovalBlocker::WorkflowRun {
                id,
                workflow,
                status,
            } => write!(f, "run {id} ({workflow}, {status})"),
            RemovalBlocker::AgentRun { id, status } => write!(f, "agent run {id} ({status})"),
        }
    }
}

/// A refused removal of a repo that is in use (#4586). Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInUse {
    pub slug: String,
    /// Never empty.
    pub blockers: Vec<RemovalBlocker>,
}

impl RepoInUse {
    /// Stable code for API clients, and the prefix of the MCP tool's error.
    pub const CODE: &'static str = "repo_in_use";

    /// The sentence to show a person: what is in the way, and what to do.
    pub fn message(&self) -> String {
        let blockers: Vec<String> = self.blockers.iter().map(ToString::to_string).collect();
        format!(
            "{} is in use: {}. Let them finish or cancel them, then remove the repo.",
            self.slug,
            blockers.join(", ")
        )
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
    fn a_repo_in_use_names_what_is_in_the_way_and_what_to_do() {
        let refusal = RepoInUse {
            slug: "my-app".into(),
            blockers: vec![
                RemovalBlocker::QueueItem {
                    id: "q1".into(),
                    ticket: "my-app#41".into(),
                    state: "running".into(),
                },
                RemovalBlocker::WorkflowRun {
                    id: "run1".into(),
                    workflow: "iterate-pr".into(),
                    status: "paused".into(),
                },
                RemovalBlocker::AgentRun {
                    id: "a1".into(),
                    status: "running".into(),
                },
            ],
        };
        assert_eq!(
            refusal.message(),
            "my-app is in use: queue item my-app#41 (running), run run1 (iterate-pr, paused), \
             agent run a1 (running). Let them finish or cancel them, then remove the repo."
        );
        assert_eq!(RepoInUse::CODE, "repo_in_use");
        assert_eq!(
            serde_json::to_value(&refusal.blockers[0]).unwrap(),
            serde_json::json!({"kind": "queue_item", "id": "q1", "ticket": "my-app#41", "state": "running"})
        );
    }
}
