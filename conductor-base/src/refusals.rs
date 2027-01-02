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

/// What is in the way, as the list of an "is in use" sentence.
fn in_use_blockers(blockers: &[RemovalBlocker]) -> String {
    blockers
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl RepoInUse {
    /// Stable code for API clients, and the prefix of the MCP tool's error.
    pub const CODE: &'static str = "repo_in_use";

    /// The sentence to show a person: what is in the way, and what to do.
    pub fn message(&self) -> String {
        format!(
            "{} is in use: {}. Let them finish or cancel them, then remove the repo.",
            self.slug,
            in_use_blockers(&self.blockers)
        )
    }
}

/// A commit that is on no remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnpushedCommit {
    pub sha: String,
    pub subject: String,
}

/// What deleting a worktree removes, and what keeps it from being deleted now (#4827). A count
/// that git couldn't give is `null`, and then the worktree counts as having work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WorktreeRemoval {
    pub worktree_id: String,
    pub repo_slug: String,
    pub slug: String,
    pub branch: String,
    /// The files `git status` shows, each untracked one counted; 0 when the folder is gone.
    /// `null` when git couldn't say.
    pub uncommitted_files: Option<u64>,
    /// The commits on no remote and in no merged PR of the branch, newest first, at most 20.
    /// `null` when git couldn't say.
    pub unpushed_commits: Option<Vec<UnpushedCommit>>,
    /// The number of all of them; `null` when git couldn't say.
    pub unpushed_commit_count: Option<u64>,
    /// What uses the worktree; empty when it can be deleted.
    pub blockers: Vec<RemovalBlocker>,
}

impl WorktreeRemoval {
    /// The most commits `unpushed_commits` lists.
    pub const MAX_LISTED_COMMITS: usize = 20;

    /// Whether a delete loses work, or git couldn't say.
    pub fn has_work(&self) -> bool {
        self.unknown()
            || self.uncommitted_files.is_some_and(|n| n > 0)
            || self.unpushed_commit_count.is_some_and(|n| n > 0)
    }

    /// Whether git couldn't give a count.
    pub fn unknown(&self) -> bool {
        self.uncommitted_files.is_none() || self.unpushed_commit_count.is_none()
    }

    /// What a delete would lose, as a sentence without its full stop: `fix-41-login has 2
    /// uncommitted files and 1 commit that is on no remote`. A count git couldn't give is said to
    /// be unchecked.
    pub fn work_sentence(&self) -> String {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        match self.uncommitted_files {
            Some(0) => {}
            Some(1) => known.push("1 uncommitted file".to_string()),
            Some(n) => known.push(format!("{n} uncommitted files")),
            None => unknown.push("uncommitted files"),
        }
        match self.unpushed_commit_count {
            Some(0) => {}
            Some(1) => known.push("1 commit that is on no remote".to_string()),
            Some(n) => known.push(format!("{n} commits that are on no remote")),
            None => unknown.push("commits that are on no remote"),
        }
        let slug = &self.slug;
        let known = known.join(" and ");
        let unknown = unknown.join(" or ");
        match (known.is_empty(), unknown.is_empty()) {
            (true, true) => format!("{slug} has no unsaved work"),
            (false, true) => format!("{slug} has {known}"),
            (true, false) => format!("{slug} couldn't be checked for {unknown}"),
            (false, false) => format!("{slug} has {known}, and couldn't be checked for {unknown}"),
        }
    }
}

refusal_reasons! {
    /// Why a worktree delete was refused (#4827).
    WorktreeDeleteRefusalReason {
        /// A workflow or agent run in it hasn't ended, or a queue item that isn't finished has
        /// it. `discard_work` doesn't change that.
        InUse => "worktree_in_use",
        /// It has uncommitted files or commits that are on no remote, or git couldn't say.
        /// `discard_work` deletes it anyway.
        HasWork => "worktree_has_work",
        /// It is `merged` or `abandoned` already.
        AlreadyRemoved => "worktree_already_removed",
    }
}

/// A refused worktree delete (#4827). Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeDeleteRefusal {
    pub reason: WorktreeDeleteRefusalReason,
    pub slug: String,
    /// The worktree's status: `merged` or `abandoned` for one removed already.
    pub status: String,
    /// What a delete would remove and what is in the way; `None` for one removed already.
    pub removal: Option<WorktreeRemoval>,
}

impl WorktreeDeleteRefusal {
    /// The sentence to show a person, with `discard` as the way to delete it anyway
    /// (`discard_work`, `--discard-work`).
    pub fn message_with(&self, discard: &str) -> String {
        match (self.reason, &self.removal) {
            (WorktreeDeleteRefusalReason::HasWork, Some(removal)) => format!(
                "{}. Push or save them, or delete it with {discard}.",
                removal.work_sentence()
            ),
            (WorktreeDeleteRefusalReason::InUse, Some(removal)) => {
                let it = if removal.blockers.len() > 1 {
                    "them"
                } else {
                    "it"
                };
                format!(
                    "{} is in use: {}. Let {it} finish or cancel {it}, then delete the worktree.",
                    self.slug,
                    in_use_blockers(&removal.blockers)
                )
            }
            _ => format!(
                "{} is {} already: there is nothing to delete.",
                self.slug, self.status
            ),
        }
    }

    /// The API's wording.
    pub fn message(&self) -> String {
        self.message_with("discard_work")
    }

    /// The MCP tool's wording: a worktree with work says to ask the person before it is deleted
    /// anyway.
    pub fn mcp_message(&self) -> String {
        match (self.reason, &self.removal) {
            (WorktreeDeleteRefusalReason::HasWork, Some(removal)) => format!(
                "{}. Push or save them. To delete it anyway, show the person what would be lost, \
                 and call again with discard_work once they agreed.",
                removal.work_sentence()
            ),
            _ => self.message(),
        }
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

    fn removal(files: Option<u64>, commits: Option<u64>) -> WorktreeRemoval {
        WorktreeRemoval {
            worktree_id: "w1".into(),
            repo_slug: "my-app".into(),
            slug: "fix-41-login".into(),
            branch: "fix/41-login".into(),
            uncommitted_files: files,
            unpushed_commits: commits.map(|n| {
                (0..n)
                    .map(|i| UnpushedCommit {
                        sha: format!("sha{i}"),
                        subject: "s".into(),
                    })
                    .collect()
            }),
            unpushed_commit_count: commits,
            blockers: vec![],
        }
    }

    fn has_work(files: Option<u64>, commits: Option<u64>) -> WorktreeDeleteRefusal {
        WorktreeDeleteRefusal {
            reason: WorktreeDeleteRefusalReason::HasWork,
            slug: "fix-41-login".into(),
            status: "active".into(),
            removal: Some(removal(files, commits)),
        }
    }

    #[test]
    fn a_worktree_with_work_says_what_would_be_lost_with_the_right_plurals() {
        assert_eq!(
            has_work(Some(2), Some(1)).message(),
            "fix-41-login has 2 uncommitted files and 1 commit that is on no remote. Push or \
             save them, or delete it with discard_work."
        );
        assert_eq!(
            has_work(Some(2), Some(1)).message_with("--discard-work"),
            "fix-41-login has 2 uncommitted files and 1 commit that is on no remote. Push or \
             save them, or delete it with --discard-work."
        );
        assert_eq!(
            has_work(Some(1), Some(0)).message(),
            "fix-41-login has 1 uncommitted file. Push or save them, or delete it with \
             discard_work."
        );
        assert_eq!(
            has_work(Some(0), Some(3)).message(),
            "fix-41-login has 3 commits that are on no remote. Push or save them, or delete it \
             with discard_work."
        );
        assert_eq!(
            has_work(Some(2), Some(1)).mcp_message(),
            "fix-41-login has 2 uncommitted files and 1 commit that is on no remote. Push or \
             save them. To delete it anyway, show the person what would be lost, and call again \
             with discard_work once they agreed."
        );
    }

    #[test]
    fn work_git_couldnt_check_counts_as_work_and_says_so() {
        assert!(removal(None, Some(0)).has_work());
        assert!(removal(Some(0), None).has_work());
        assert!(!removal(Some(0), Some(0)).has_work());
        assert!(removal(Some(0), Some(1)).has_work());
        assert_eq!(
            has_work(None, None).message(),
            "fix-41-login couldn't be checked for uncommitted files or commits that are on no \
             remote. Push or save them, or delete it with discard_work."
        );
        assert_eq!(
            removal(Some(2), None).work_sentence(),
            "fix-41-login has 2 uncommitted files, and couldn't be checked for commits that are \
             on no remote"
        );
    }

    #[test]
    fn a_worktree_in_use_or_removed_already_says_so_and_each_refusal_has_its_code() {
        let mut in_use = removal(Some(0), Some(0));
        in_use.blockers = vec![RemovalBlocker::QueueItem {
            id: "q1".into(),
            ticket: "#41".into(),
            state: "running".into(),
        }];
        let mut refusal = WorktreeDeleteRefusal {
            reason: WorktreeDeleteRefusalReason::InUse,
            slug: "fix-41-login".into(),
            status: "active".into(),
            removal: Some(in_use),
        };
        assert_eq!(
            refusal.message(),
            "fix-41-login is in use: queue item #41 (running). Let it finish or cancel it, then \
             delete the worktree."
        );
        assert_eq!(refusal.mcp_message(), refusal.message());
        if let Some(r) = refusal.removal.as_mut() {
            r.blockers.push(RemovalBlocker::AgentRun {
                id: "a1".into(),
                status: "running".into(),
            });
        }
        assert_eq!(
            refusal.message(),
            "fix-41-login is in use: queue item #41 (running), agent run a1 (running). Let them \
             finish or cancel them, then delete the worktree."
        );
        let removed = WorktreeDeleteRefusal {
            reason: WorktreeDeleteRefusalReason::AlreadyRemoved,
            slug: "fix-41-login".into(),
            status: "merged".into(),
            removal: None,
        };
        assert_eq!(
            removed.message(),
            "fix-41-login is merged already: there is nothing to delete."
        );
        let codes: Vec<&str> = WorktreeDeleteRefusalReason::ALL
            .iter()
            .map(|r| r.code())
            .collect();
        assert_eq!(
            codes,
            [
                "worktree_in_use",
                "worktree_has_work",
                "worktree_already_removed"
            ]
        );
    }

    #[test]
    fn a_removal_keeps_its_null_counts_in_json() {
        assert_eq!(
            serde_json::to_value(removal(None, None)).unwrap(),
            serde_json::json!({
                "worktree_id": "w1", "repo_slug": "my-app", "slug": "fix-41-login",
                "branch": "fix/41-login", "uncommitted_files": null, "unpushed_commits": null,
                "unpushed_commit_count": null, "blockers": []
            })
        );
    }
}
