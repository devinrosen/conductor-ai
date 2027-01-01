//! The wait model's types. Everything serializes with snake_case names.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

use super::who::who_may_act;
use crate::queue::runkon::item::AGENT_POOL;

/// What a piece of work waits on, by who has to act.
///
/// Externally tagged: `{"person": {...}}` or `{"resource": {...}}`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
// A person request is built once per wait; boxing it would complicate the public API.
#[allow(clippy::large_enum_variant)]
pub enum Wait {
    /// A person has to answer.
    Person(PersonRequest),
    /// The work waits on something that frees up without a person.
    Resource(ResourceWait),
    // Agent(AgentRequest): reserved, not built. A request that an agent, not a person,
    // can answer (#3922).
}

/// What a person is asked to do. Serialized as a top-level string `kind`, with any data
/// (such as `criteria_count`) beside it.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersonRequestKind {
    /// A plan waits for its open decisions to be answered or approved.
    PlanDecisions,
    /// The review loop stopped without a clean review.
    ReviewStopped,
    /// The agent pushed back on review findings.
    ReviewPushback,
    /// A release waits for approval.
    Release,
    /// The PR changes the review pipeline, so a person signs off the merge.
    MergeSignOff { criteria_count: u32 },
    /// The merge waits on acceptance criteria only a person can check.
    MergeCheck { criteria_count: u32 },
    /// The run was started with `confirm`, so it asks before merging.
    MergeConfirm,
    /// A gate the mapping doesn't know more about.
    Gate,
    /// A ticket isn't ready to start.
    NotReady,
    /// The work failed and needs a decision: a queue item, or a run outside the queue (#4637).
    Failed,
    /// The ticket looks already fixed.
    AlreadyFixed,
    /// An agent asked a question.
    Question,
    /// The device suites failed twice on a base branch, so the queue merges nothing more into it
    /// (#4491). Its subject is the branch.
    BranchSuitesFailed,
    /// A running script step says it waits for a person (#4616), such as for a system dialog on
    /// the machine. `asks` is the script's message. Nothing in conductor answers it, so it has no
    /// actions; it ends when the script clears the wait, or the step ends.
    ScriptWait,
    /// An interactive Claude Code session waits for a person to allow a tool (#4802). Only the
    /// program the session runs in answers it, so it has no actions; it ends when the tool has
    /// run, the person writes the next prompt or the session ends.
    Permission,
}

/// What a person request asks for, in three broad groups. A short summary such as
/// `conductor statusline` counts requests by group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonRequestGroup {
    /// Make a decision: approve, sign off, confirm.
    Decide,
    /// Answer an open question.
    Answer,
    /// Fix something that failed.
    Fix,
}

impl PersonRequestGroup {
    /// The group of the request kind named `kind` ([`PersonRequestKind::as_str`]). A name this
    /// build doesn't know is in [`Self::Decide`].
    pub fn of_kind(kind: &str) -> Self {
        match kind {
            "question" | "not_ready" | "script_wait" | "permission" => Self::Answer,
            "failed" | "branch_suites_failed" => Self::Fix,
            _ => Self::Decide,
        }
    }
}

fn criteria(n: u32) -> String {
    if n == 1 {
        "the 1 acceptance criterion".to_string()
    } else {
        format!("the {n} acceptance criteria")
    }
}

impl PersonRequestKind {
    /// The snake_case name, as serialized in `kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlanDecisions => "plan_decisions",
            Self::ReviewStopped => "review_stopped",
            Self::ReviewPushback => "review_pushback",
            Self::Release => "release",
            Self::MergeSignOff { .. } => "merge_sign_off",
            Self::MergeCheck { .. } => "merge_check",
            Self::MergeConfirm => "merge_confirm",
            Self::Gate => "gate",
            Self::NotReady => "not_ready",
            Self::Failed => "failed",
            Self::AlreadyFixed => "already_fixed",
            Self::Question => "question",
            Self::BranchSuitesFailed => "branch_suites_failed",
            Self::ScriptWait => "script_wait",
            Self::Permission => "permission",
        }
    }

    /// The group the kind belongs to.
    pub fn group(&self) -> PersonRequestGroup {
        PersonRequestGroup::of_kind(self.as_str())
    }

    /// A short label for a person: the CLI's `needs-you` list and the TUI (#3930) show it.
    pub fn label(&self) -> &'static str {
        match self {
            Self::PlanDecisions => "Plan decisions",
            Self::ReviewStopped => "Review stopped",
            Self::ReviewPushback => "Review pushback",
            Self::Release => "Release",
            Self::MergeSignOff { .. } => "Merge: pipeline change",
            Self::MergeCheck { .. } => "Merge: needs your check",
            Self::MergeConfirm => "Merge",
            Self::Gate => "Gate",
            Self::NotReady => "Not ready",
            Self::Failed => "Failed",
            Self::AlreadyFixed => "Already fixed",
            Self::Question => "Question",
            Self::BranchSuitesFailed => "Device suites failed",
            Self::ScriptWait => "Script waits for you",
            Self::Permission => "Permission",
        }
    }

    /// One line, written for a person, saying what they are asked to do.
    pub fn asks(&self) -> String {
        match self {
            Self::PlanDecisions => {
                "Answer the plan's open decisions, or approve it with the defaults.".into()
            }
            Self::ReviewStopped => {
                "The review loop stopped before a clean review: decide whether the PR can go ahead."
                    .into()
            }
            Self::ReviewPushback => {
                "The agent pushed back on review findings: read its reasons and approve or reject."
                    .into()
            }
            Self::Release => "Check the release and approve it.".into(),
            Self::MergeSignOff { criteria_count: 0 } => {
                "The PR changes the review pipeline: check its changes by hand and approve.".into()
            }
            Self::MergeSignOff { criteria_count } => format!(
                "The PR changes the review pipeline: check its changes by hand, check {} and approve.",
                criteria(*criteria_count)
            ),
            Self::MergeCheck { criteria_count } => format!(
                "Check {} the merge waits on and approve.",
                criteria(*criteria_count)
            ),
            Self::MergeConfirm => "Confirm the merge: the run was started to ask first.".into(),
            Self::Gate => "Answer the gate the run waits at.".into(),
            Self::NotReady => "The ticket isn't ready: fix it, or start it anyway.".into(),
            Self::Failed => "The work failed: retry it, or decide what to do.".into(),
            Self::AlreadyFixed => {
                "The ticket looks already fixed: close it as fixed, or start it anyway.".into()
            }
            Self::Question => "An agent asked a question: reply to it.".into(),
            Self::BranchSuitesFailed => {
                "The device suites failed twice on a base branch, so the queue merges nothing \
                 more into it: fix it and run them again, or accept the failure."
                    .into()
            }
            Self::ScriptWait => "A script waits for you: see its log.".into(),
            Self::Permission => {
                "A Claude session waits for a permission: answer it where the session runs.".into()
            }
        }
    }
}

/// Who may act on a request: only a person, only an agent, or either. Generic: it names no
/// conductor type. Nothing claims an `Agent` or `Either` request yet (#3941).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Eligible {
    /// Only a person may act.
    Person,
    /// Only an agent may act.
    Agent,
    /// A person or an agent may act.
    Either,
}

/// A request for a person to act. Built with `PersonRequest::new`, which sets `who`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonRequest {
    /// What the person is asked to do: `kind`, and any data beside it.
    #[serde(flatten)]
    pub kind: PersonRequestKind,
    /// The work that waits.
    pub subject: Subject,
    /// Who asks, when it isn't the subject itself.
    pub asker: Option<Subject>,
    /// One line saying what the person is asked to do.
    pub asks: String,
    /// Who may act: `person`, `agent` or `either`. Set only from `kind`, by `who_may_act`.
    who: Eligible,
    /// When the wait began, RFC 3339 or `YYYY-MM-DD HH:MM:SS` UTC.
    pub since: String,
    /// The answers the person can give.
    pub actions: Vec<RequestAction>,
    /// Someone has taken the request on.
    pub claim: Option<Claim>,
    /// The gate that asks, with the IDs an answer names. `None` when no gate asks.
    pub gate: Option<RequestGate>,
}

/// The gate behind a person request. Both IDs are what `gate-approve` and `gate-reject` take.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestGate {
    /// The run that holds the gate: a child run, maybe, not always the subject.
    pub run_id: String,
    /// The gate's step.
    pub step_id: String,
}

impl PersonRequest {
    /// Build a request. `asks` comes from `kind`, and `who` from [`who_may_act`], so a
    /// source never chooses who may act.
    pub fn new(
        kind: PersonRequestKind,
        subject: Subject,
        asker: Option<Subject>,
        since: String,
        actions: Vec<RequestAction>,
        claim: Option<Claim>,
    ) -> Self {
        Self {
            asks: kind.asks(),
            who: who_may_act(&kind),
            kind,
            subject,
            asker,
            since,
            actions,
            claim,
            gate: None,
        }
    }

    /// The request, asked by the gate `step_id` of run `run_id`.
    pub fn with_gate(mut self, run_id: &str, step_id: &str) -> Self {
        self.gate = Some(RequestGate {
            run_id: run_id.to_string(),
            step_id: step_id.to_string(),
        });
        self
    }

    /// The request, asking `asks` instead of its kind's line: what a script said it waits for
    /// ([`PersonRequestKind::ScriptWait`]). An empty text keeps the kind's line.
    pub fn with_asks(mut self, asks: String) -> Self {
        if !asks.trim().is_empty() {
            self.asks = asks;
        }
        self
    }

    /// Who may act on the request.
    pub fn who(&self) -> Eligible {
        self.who
    }

    /// Whether the request needs a person at `now`. A claimed request doesn't, until its
    /// `until` passes. A claim with no `until` holds until it is released. An `until` that
    /// can't be read counts as run out, so the request is shown.
    pub fn needs_person_at(&self, now: DateTime<Utc>) -> bool {
        // `who` isn't read here: nothing claims an `Agent` or `Either` request yet (#3941).
        let Some(claim) = &self.claim else {
            return true;
        };
        let Some(until) = &claim.until else {
            return false;
        };
        match parse_since(until) {
            Some(until) => until <= now,
            None => true,
        }
    }

    /// [`Self::needs_person_at`] now.
    pub fn needs_person(&self) -> bool {
        self.needs_person_at(Utc::now())
    }
}

/// Someone has taken a request on. Every key is always serialized.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// Who holds the claim.
    pub by: Claimant,
    /// What the claimant said about it.
    pub note: Option<String>,
    /// When the claim was made.
    pub since: String,
    /// When the claim runs out. `None` holds it until it is released.
    pub until: Option<String>,
}

/// Who holds a claim.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Claimant {
    /// A person, named when known.
    Person { name: Option<String> },
    /// An agent session.
    Agent { session: String },
    // Machine { host }: reserved for workers on other machines (runkon/runkon#264), not built.
}

/// Something the work waits on that frees up without a person.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceWait {
    /// The usage window is full until it resets.
    Usage { resets_at: String },
    /// A place in a pool of the queue frees up: a slot for the run's next agent step, or a place
    /// in a pool that the repo's `[step_pools]` name for a script step (#4094).
    Slot {
        /// The gate in `answered_gate` when there is one, else the step in `step`.
        after_step: String,
        /// The pool: `agent`, or the one `[step_pools]` names.
        #[serde(default)]
        pool: String,
        /// The step that waits for the place.
        #[serde(default)]
        step: String,
        /// The gate a person answered, when the run has done nothing since.
        #[serde(default)]
        answered_gate: Option<String>,
    },
    /// Another ticket's PR has to merge first.
    Merge { ticket: String, pr: Option<u64> },
    /// Blocking tickets have to close first.
    Blocker { tickets: Vec<String> },
    /// A PR's checks or approvals.
    PrChecks,
    /// Queued behind other work.
    InLine { position: u32 },
    /// The runner that would start the work isn't running.
    RunnerStopped,
    /// The queue is paused (`conductor queue pause`, #4040): nothing new starts until it is
    /// resumed, or until `until` when the pause was given a length. `reason` is the one given.
    QueuePaused {
        reason: Option<String>,
        until: Option<String>,
    },
    /// The queue's runner holds the work's start for now. `reason` says why, in one line.
    StartHeld { reason: String },
    /// A merge failed on a transient GitHub error, and the queue's runner runs it again itself
    /// at `at` (RFC 3339, #4265).
    TransientRetry { at: String },
    /// Merging the new base into the approved item's PR conflicts in `files` (#4143). Its own
    /// merge run resolves the conflict at its turn, with no person.
    BaseConflict { files: Vec<String> },
    /// The run was paused (`conductor workflow pause`, #3911) and goes on before `step` when it
    /// is resumed. Not a failure, and nothing a person is asked for: whoever paused it (`by`,
    /// for `reason`, since `since`) resumes it. A pause asked for while a step ran takes effect
    /// once that step ends.
    Paused {
        by: String,
        reason: Option<String>,
        since: String,
        step: String,
    },
}

impl ResourceWait {
    /// The wait for a start the runner holds for `reason`, whose white space becomes single
    /// spaces so that it is one line.
    pub(crate) fn start_held(reason: &str) -> Self {
        Self::StartHeld {
            reason: reason.split_whitespace().collect::<Vec<_>>().join(" "),
        }
    }

    /// The wait for another ticket's merge: `ticket` is its label, `pr` its stored PR number (a
    /// negative one gives `None`). The one constructor of a `Merge` from an item.
    pub(crate) fn merge_of(ticket: String, pr: Option<i64>) -> Self {
        Self::Merge {
            ticket,
            pr: pr.and_then(|n| u64::try_from(n).ok()),
        }
    }
}

/// A thing's one wait: the `person` request if there is one, else the `resource` that holds it.
/// The one place that decides person before resource, for queue items and runs alike.
pub fn run_wait(person: Option<PersonRequest>, resource: Option<ResourceWait>) -> Option<Wait> {
    match person {
        Some(request) => Some(Wait::Person(request)),
        None => resource.map(Wait::Resource),
    }
}

/// The pool of a slot wait when it isn't the agent's: `None` for `agent`, and for a wait that
/// names no pool. Both wordings of the wait ask here, here and in `queue status`.
pub(crate) fn named_pool(pool: &str) -> Option<&str> {
    (!pool.is_empty() && pool != AGENT_POOL).then_some(pool)
}

/// `n` with its English ordinal suffix: 1st, 2nd, 3rd, 4th, 11th, 21st.
fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

impl ResourceWait {
    /// One line, written for a person, saying what the work waits on. The MCP run resource
    /// shows it (#3929).
    pub fn describe(&self) -> String {
        match self {
            Self::Usage { resets_at } => format!("Held by the usage limit until {resets_at}"),
            Self::Slot {
                after_step,
                pool,
                step,
                answered_gate,
            } => match (answered_gate, named_pool(pool)) {
                (Some(gate), None) => {
                    format!("Waiting for a free queue slot (answered at {gate})")
                }
                (Some(gate), Some(pool)) => {
                    format!("Waiting for {pool} ({step}; answered at {gate})")
                }
                (None, None) => format!("Waiting for a free queue slot ({after_step})"),
                (None, Some(pool)) => format!("Waiting for {pool} ({step})"),
            },
            Self::Merge {
                ticket,
                pr: Some(pr),
            } => format!("Waiting for {ticket} (PR #{pr}) to merge"),
            Self::Merge { ticket, pr: None } => format!("Waiting for {ticket} to merge"),
            Self::Blocker { tickets } if tickets.is_empty() => {
                "Waiting for a blocking ticket".to_string()
            }
            Self::Blocker { tickets } => {
                format!("Waiting for blocking tickets: {}", tickets.join(", "))
            }
            Self::PrChecks => "Waiting for the PR's checks".to_string(),
            Self::InLine { position } => format!("In line: {} to start", ordinal(*position)),
            Self::RunnerStopped => "Waiting for the queue runner to start".to_string(),
            Self::QueuePaused { reason, until } => {
                let mut line = "Held by the queue pause".to_string();
                if let Some(until) = until {
                    line.push_str(&format!(" until {until}"));
                }
                if let Some(reason) = reason {
                    line.push_str(&format!(": {reason}"));
                }
                line
            }
            Self::StartHeld { reason } => format!("Not started yet: {reason}"),
            Self::TransientRetry { at } => {
                format!("Merging again at {at}, after a transient GitHub error")
            }
            Self::BaseConflict { files } => format!(
                "Waiting for its turn; merging the base conflicts in {}, which its merge resolves",
                files.join(", ")
            ),
            Self::Paused {
                by,
                reason,
                since,
                step,
            } => {
                let mut line = format!("Paused by {by} since {since}, before step {step}");
                if let Some(reason) = reason {
                    line.push_str(&format!(": {reason}"));
                }
                line
            }
        }
    }
}

/// The work that waits: its type and its id.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Subject {
    /// A workflow run: the root of its run tree.
    Run { id: String },
    /// A queue item.
    QueueItem { id: String },
    /// An agent run outside a workflow.
    AgentRun { id: String },
    /// A base branch of a repo: the device suites that `[queue.branch_suites]` runs on it
    /// (#4491).
    Branch { repo_id: String, base: String },
}

/// One answer a person can give, and what it does.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestAction {
    /// The answer: `action`, and any data beside it.
    #[serde(flatten)]
    pub action: ActionKind,
    /// One line saying what the answer does.
    pub does: String,
}

/// The answers a person request can take.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionKind {
    /// Approve: answer a gate yes, or sign off.
    Approve,
    /// Reject the gate.
    Reject,
    /// Retry the failed work, with the retry options in `options`, the recommended one first.
    Retry { options: Vec<String> },
    /// Close the ticket as already fixed.
    CloseAsFixed,
    /// Start the ticket anyway.
    StartAnyway,
    /// Answer the questions on the ticket at `url`.
    AnswerOnTicket { url: String },
    /// Reply to an agent's question.
    Reply,
    /// Take a failed run outside the queue off the list (#4637):
    /// `POST /api/workflows/runs/{id}/dismiss`, or `conductor workflow dismiss <run>`. The run
    /// stays in the history.
    Dismiss,
}

/// Parse a stored timestamp: RFC 3339, or SQLite's `YYYY-MM-DD HH:MM:SS` taken as UTC. The
/// database holds both forms (#3076).
pub fn parse_since(s: &str) -> Option<DateTime<Utc>> {
    if let Some(t) = crate::usage::parse_time(s) {
        return Some(t);
    }
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| t.and_utc())
}

/// How long a request that began at `since` has waited at `now`. `None` when `since` can't
/// be read; a `since` after `now` gives zero. Reads both stored forms ([`parse_since`]).
pub fn waited_for(since: &str, now: DateTime<Utc>) -> Option<chrono::Duration> {
    let since = parse_since(since)?;
    Some((now - since).max(chrono::Duration::zero()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(kind: PersonRequestKind, claim: Option<Claim>) -> PersonRequest {
        PersonRequest::new(
            kind,
            Subject::Run { id: "r1".into() },
            None,
            "2026-12-15T10:00:00Z".into(),
            vec![RequestAction {
                action: ActionKind::Approve,
                does: "Merges the PR.".into(),
            }],
            claim,
        )
    }

    fn claim_until(until: Option<&str>) -> Claim {
        Claim {
            by: Claimant::Agent {
                session: "s1".into(),
            },
            note: Some("looking".into()),
            since: "2026-12-15T10:00:00Z".into(),
            until: until.map(str::to_string),
        }
    }

    fn all_kinds() -> Vec<PersonRequestKind> {
        use PersonRequestKind::*;
        vec![
            PlanDecisions,
            ReviewStopped,
            ReviewPushback,
            Release,
            MergeSignOff { criteria_count: 0 },
            MergeSignOff { criteria_count: 2 },
            MergeCheck { criteria_count: 1 },
            MergeCheck { criteria_count: 2 },
            MergeConfirm,
            Gate,
            NotReady,
            Failed,
            AlreadyFixed,
            Question,
            ScriptWait,
            Permission,
        ]
    }

    #[test]
    fn person_request_has_a_top_level_kind() {
        let r = request(PersonRequestKind::MergeSignOff { criteria_count: 2 }, None);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["kind"], "merge_sign_off");
        assert_eq!(v["criteria_count"], 2);
        assert_eq!(v["subject"], json!({"type": "run", "id": "r1"}));
        assert_eq!(v["asker"], json!(null));
        assert_eq!(v["claim"], json!(null));
        assert_eq!(v["gate"], json!(null));
        assert_eq!(v["who"], "person");
        assert_eq!(
            v["actions"],
            json!([{"action": "approve", "does": "Merges the PR."}])
        );
        let back: PersonRequest = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);

        let v = serde_json::to_value(r.with_gate("child", "s1")).unwrap();
        assert_eq!(v["gate"], json!({"run_id": "child", "step_id": "s1"}));
    }

    #[test]
    fn a_script_wait_asks_the_scripts_message_and_has_no_actions() {
        let r = PersonRequest::new(
            PersonRequestKind::ScriptWait,
            Subject::QueueItem { id: "item".into() },
            Some(Subject::Run { id: "run".into() }),
            "2026-12-31T18:02:11Z".into(),
            vec![],
            None,
        )
        .with_asks("Allow access in the dialog on this Mac".into());
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({
                "kind": "script_wait",
                "asks": "Allow access in the dialog on this Mac",
                "who": "person",
                "subject": {"type": "queue_item", "id": "item"},
                "asker": {"type": "run", "id": "run"},
                "since": "2026-12-31T18:02:11Z",
                "actions": [],
                "claim": null,
                "gate": null,
            })
        );
        assert_eq!(r.kind.label(), "Script waits for you");
        assert_eq!(r.kind.group(), PersonRequestGroup::Answer);
        // An empty message keeps the kind's line.
        assert_eq!(
            r.with_asks(" ".into()).asks,
            "Allow access in the dialog on this Mac"
        );
    }

    #[test]
    fn eligible_serializes_lowercase_and_round_trips() {
        for (who, name) in [
            (Eligible::Person, "person"),
            (Eligible::Agent, "agent"),
            (Eligible::Either, "either"),
        ] {
            let v = serde_json::to_value(who).unwrap();
            assert_eq!(v, json!(name));
            let back: Eligible = serde_json::from_value(v).unwrap();
            assert_eq!(back, who);
        }
    }

    #[test]
    fn wait_is_externally_tagged() {
        let w = Wait::Person(request(PersonRequestKind::Gate, None));
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["person"]["kind"], "gate");
        assert_eq!(serde_json::from_value::<Wait>(v).unwrap(), w);

        let w = Wait::Resource(ResourceWait::PrChecks);
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v, json!({"resource": {"kind": "pr_checks"}}));
        assert_eq!(serde_json::from_value::<Wait>(v).unwrap(), w);
    }

    #[test]
    fn every_person_kind_serializes_snake_case_and_round_trips() {
        for kind in all_kinds() {
            let v = serde_json::to_value(&kind).unwrap();
            assert_eq!(v["kind"], kind.as_str(), "{kind:?}");
            let back: PersonRequestKind = serde_json::from_value(v).unwrap();
            assert_eq!(back, kind);
            let r = request(kind.clone(), None);
            let back: PersonRequest =
                serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
            assert_eq!(back, r);
        }
        assert_eq!(
            serde_json::to_value(PersonRequestKind::MergeCheck { criteria_count: 3 }).unwrap(),
            json!({"kind": "merge_check", "criteria_count": 3})
        );
        assert_eq!(
            serde_json::to_value(PersonRequestKind::AlreadyFixed).unwrap(),
            json!({"kind": "already_fixed"})
        );
    }

    #[test]
    fn every_resource_wait_serializes_snake_case_and_round_trips() {
        let cases = [
            (
                ResourceWait::Usage {
                    resets_at: "2026-12-15T12:00:00Z".into(),
                },
                json!({"kind": "usage", "resets_at": "2026-12-15T12:00:00Z"}),
            ),
            (
                ResourceWait::Slot {
                    after_step: "verify".into(),
                    pool: "simulator".into(),
                    step: "verify".into(),
                    answered_gate: None,
                },
                json!({
                    "kind": "slot",
                    "after_step": "verify",
                    "pool": "simulator",
                    "step": "verify",
                    "answered_gate": null,
                }),
            ),
            (
                ResourceWait::Merge {
                    ticket: "12".into(),
                    pr: Some(34),
                },
                json!({"kind": "merge", "ticket": "12", "pr": 34}),
            ),
            (
                ResourceWait::Blocker {
                    tickets: vec!["5".into()],
                },
                json!({"kind": "blocker", "tickets": ["5"]}),
            ),
            (ResourceWait::PrChecks, json!({"kind": "pr_checks"})),
            (
                ResourceWait::InLine { position: 2 },
                json!({"kind": "in_line", "position": 2}),
            ),
            (
                ResourceWait::RunnerStopped,
                json!({"kind": "runner_stopped"}),
            ),
            (
                ResourceWait::QueuePaused {
                    reason: Some("release".into()),
                    until: None,
                },
                json!({"kind": "queue_paused", "reason": "release", "until": null}),
            ),
            (
                ResourceWait::StartHeld {
                    reason: "alpha#3 is checked first".into(),
                },
                json!({"kind": "start_held", "reason": "alpha#3 is checked first"}),
            ),
            (
                ResourceWait::TransientRetry {
                    at: "2026-12-22T14:32:00+00:00".into(),
                },
                json!({"kind": "transient_retry", "at": "2026-12-22T14:32:00+00:00"}),
            ),
            (
                ResourceWait::BaseConflict {
                    files: vec!["a.rs".into(), "b.rs".into()],
                },
                json!({"kind": "base_conflict", "files": ["a.rs", "b.rs"]}),
            ),
            (
                ResourceWait::Paused {
                    by: "devin".into(),
                    reason: Some("release".into()),
                    since: "2026-12-24T10:00:00Z".into(),
                    step: "review".into(),
                },
                json!({
                    "kind": "paused",
                    "by": "devin",
                    "reason": "release",
                    "since": "2026-12-24T10:00:00Z",
                    "step": "review",
                }),
            ),
        ];
        for (wait, want) in cases {
            let v = serde_json::to_value(&wait).unwrap();
            assert_eq!(v, want);
            assert_eq!(serde_json::from_value::<ResourceWait>(v).unwrap(), wait);
        }
    }

    #[test]
    fn subjects_and_actions_serialize_snake_case() {
        assert_eq!(
            serde_json::to_value(Subject::QueueItem { id: "q".into() }).unwrap(),
            json!({"type": "queue_item", "id": "q"})
        );
        assert_eq!(
            serde_json::to_value(Subject::AgentRun { id: "a".into() }).unwrap(),
            json!({"type": "agent_run", "id": "a"})
        );
        let actions = [
            (ActionKind::Reject, json!({"action": "reject", "does": "d"})),
            (
                ActionKind::Retry {
                    options: vec!["from_step".into()],
                },
                json!({"action": "retry", "options": ["from_step"], "does": "d"}),
            ),
            (
                ActionKind::CloseAsFixed,
                json!({"action": "close_as_fixed", "does": "d"}),
            ),
            (
                ActionKind::StartAnyway,
                json!({"action": "start_anyway", "does": "d"}),
            ),
            (
                ActionKind::AnswerOnTicket { url: "u".into() },
                json!({"action": "answer_on_ticket", "url": "u", "does": "d"}),
            ),
            (ActionKind::Reply, json!({"action": "reply", "does": "d"})),
            (
                ActionKind::Dismiss,
                json!({"action": "dismiss", "does": "d"}),
            ),
        ];
        for (action, want) in actions {
            let a = RequestAction {
                action,
                does: "d".into(),
            };
            let v = serde_json::to_value(&a).unwrap();
            assert_eq!(v, want);
            assert_eq!(serde_json::from_value::<RequestAction>(v).unwrap(), a);
        }
    }

    #[test]
    fn claim_serializes_every_key() {
        let c = claim_until(None);
        let v = serde_json::to_value(&c).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["by", "note", "since", "until"]);
        assert_eq!(v["by"], json!({"type": "agent", "session": "s1"}));
        assert_eq!(v["until"], json!(null));
        assert_eq!(serde_json::from_value::<Claim>(v).unwrap(), c);

        let c = Claim {
            by: Claimant::Person { name: None },
            note: None,
            since: "2026-12-15 10:00:00".into(),
            until: Some("2026-12-15 11:00:00".into()),
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["by"], json!({"type": "person", "name": null}));
        assert_eq!(v["note"], json!(null));
        assert_eq!(serde_json::from_value::<Claim>(v).unwrap(), c);
    }

    #[test]
    fn claim_expiry_decides_whether_a_person_is_needed() {
        let now = parse_since("2026-12-15T12:00:00Z").unwrap();
        let needs = |claim| request(PersonRequestKind::Gate, claim).needs_person_at(now);
        assert!(needs(None), "unclaimed");
        assert!(
            !needs(Some(claim_until(Some("2026-12-15T13:00:00Z")))),
            "future"
        );
        assert!(
            !needs(Some(claim_until(Some("2026-12-15 13:00:00")))),
            "future, sqlite"
        );
        assert!(
            needs(Some(claim_until(Some("2026-12-15T11:00:00Z")))),
            "run out"
        );
        assert!(
            needs(Some(claim_until(Some("2026-12-15 11:00:00")))),
            "run out, sqlite"
        );
        assert!(
            needs(Some(claim_until(Some("2026-12-15T12:00:00Z")))),
            "until == now"
        );
        assert!(!needs(Some(claim_until(None))), "held until released");
        assert!(needs(Some(claim_until(Some("soon")))), "unreadable until");
    }

    #[test]
    fn needs_person_uses_the_clock() {
        assert!(request(PersonRequestKind::Gate, None).needs_person());
        let past = request(
            PersonRequestKind::Gate,
            Some(claim_until(Some("2000-01-01T00:00:00Z"))),
        );
        assert!(past.needs_person());
        let future = request(
            PersonRequestKind::Gate,
            Some(claim_until(Some("2999-01-01T00:00:00Z"))),
        );
        assert!(!future.needs_person());
    }

    #[test]
    fn parse_since_reads_both_formats() {
        let a = parse_since("2026-12-15T10:00:00Z").unwrap();
        let b = parse_since("2026-12-15 10:00:00").unwrap();
        let c = parse_since("2026-12-15T11:00:00+01:00").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert!(parse_since("").is_none());
        assert!(parse_since("yesterday").is_none());
    }

    #[test]
    fn waited_for_reads_both_formats() {
        let now = parse_since("2026-12-15T12:00:00Z").unwrap();
        assert_eq!(
            waited_for("2026-12-15T10:00:00Z", now),
            Some(chrono::Duration::hours(2))
        );
        assert_eq!(
            waited_for("2026-12-15 11:30:00", now),
            Some(chrono::Duration::minutes(30))
        );
        assert_eq!(
            waited_for("2026-12-15T12:00:00Z", now),
            Some(chrono::Duration::zero())
        );
    }

    #[test]
    fn waited_for_is_none_for_an_unreadable_time() {
        let now = parse_since("2026-12-15T12:00:00Z").unwrap();
        assert_eq!(waited_for("", now), None);
        assert_eq!(waited_for("yesterday", now), None);
    }

    #[test]
    fn waited_for_is_zero_for_a_future_time() {
        let now = parse_since("2026-12-15T12:00:00Z").unwrap();
        assert_eq!(
            waited_for("2026-12-15T13:00:00Z", now),
            Some(chrono::Duration::zero())
        );
        assert_eq!(
            waited_for("2026-12-16 00:00:00", now),
            Some(chrono::Duration::zero())
        );
    }

    #[test]
    fn every_kind_has_its_group() {
        use PersonRequestGroup::{Answer, Decide, Fix};
        let groups = [
            ("plan_decisions", Decide),
            ("review_stopped", Decide),
            ("review_pushback", Decide),
            ("release", Decide),
            ("merge_sign_off", Decide),
            ("merge_check", Decide),
            ("merge_confirm", Decide),
            ("gate", Decide),
            ("not_ready", Answer),
            ("failed", Fix),
            ("already_fixed", Decide),
            ("question", Answer),
            ("branch_suites_failed", Fix),
            ("script_wait", Answer),
            ("permission", Answer),
        ];
        for kind in crate::waits::test_support::every_kind() {
            let (_, want) = groups
                .iter()
                .find(|(name, _)| *name == kind.as_str())
                .unwrap_or_else(|| panic!("{kind:?} isn't in the table"));
            assert_eq!(kind.group(), *want, "{kind:?}");
        }
        assert_eq!(PersonRequestGroup::of_kind("from_a_newer_build"), Decide);
    }

    #[test]
    fn label_is_one_distinct_line_for_every_kind() {
        let mut seen = std::collections::HashMap::new();
        for kind in all_kinds() {
            let label = kind.label();
            assert!(!label.trim().is_empty(), "{kind:?}");
            assert!(!label.contains('\n'), "{kind:?}: {label}");
            // Kinds that differ only in their data share a label.
            if let Some(other) = seen.insert(label, kind.as_str()) {
                assert_eq!(other, kind.as_str(), "{label} is used twice");
            }
        }
        assert_eq!(seen.len(), 14);
    }

    #[test]
    fn asks_is_one_line_for_every_kind() {
        for kind in all_kinds() {
            let asks = kind.asks();
            assert!(!asks.trim().is_empty(), "{kind:?}");
            assert!(!asks.contains('\n'), "{kind:?}: {asks}");
        }
    }

    /// The step `verify` waits for a place in `pool`.
    fn slot(pool: &str, answered_gate: Option<&str>) -> ResourceWait {
        ResourceWait::Slot {
            after_step: answered_gate.unwrap_or("verify").into(),
            pool: pool.into(),
            step: "verify".into(),
            answered_gate: answered_gate.map(str::to_string),
        }
    }

    #[test]
    fn a_slot_wait_names_its_pool_and_step_and_an_answered_gate() {
        for (wait, want) in [
            (
                slot("agent", None),
                "Waiting for a free queue slot (verify)",
            ),
            (
                slot("agent", Some("review")),
                "Waiting for a free queue slot (answered at review)",
            ),
            (slot("simulator", None), "Waiting for simulator (verify)"),
            (
                slot("simulator", Some("review")),
                "Waiting for simulator (verify; answered at review)",
            ),
        ] {
            assert_eq!(wait.describe(), want);
        }
    }

    fn all_resource_waits() -> Vec<ResourceWait> {
        vec![
            ResourceWait::Usage {
                resets_at: "2026-12-15T12:00:00Z".into(),
            },
            slot("agent", None),
            slot("agent", Some("review")),
            slot("simulator", None),
            slot("simulator", Some("review")),
            ResourceWait::Merge {
                ticket: "alpha#12".into(),
                pr: Some(34),
            },
            ResourceWait::Merge {
                ticket: "alpha#12".into(),
                pr: None,
            },
            ResourceWait::Blocker {
                tickets: vec!["alpha#5".into(), "beta#6".into()],
            },
            ResourceWait::Blocker { tickets: vec![] },
            ResourceWait::PrChecks,
            ResourceWait::InLine { position: 2 },
            ResourceWait::RunnerStopped,
            ResourceWait::QueuePaused {
                reason: None,
                until: None,
            },
            ResourceWait::QueuePaused {
                reason: Some("cutting 0.34.2".into()),
                until: Some("2026-12-17T18:00:00Z".into()),
            },
            ResourceWait::start_held("the admission check:\n  over the limit"),
            ResourceWait::TransientRetry {
                at: "2026-12-22T14:32:00Z".into(),
            },
            ResourceWait::BaseConflict {
                files: vec!["a.rs".into()],
            },
            ResourceWait::Paused {
                by: "devin".into(),
                reason: None,
                since: "2026-12-24T10:00:00Z".into(),
                step: "review".into(),
            },
        ]
    }

    #[test]
    fn a_merge_wait_keeps_a_stored_pr_number_and_drops_a_negative_one() {
        let merge = |pr| ResourceWait::merge_of("r#1".into(), pr);
        assert_eq!(
            merge(Some(7)),
            ResourceWait::Merge {
                ticket: "r#1".into(),
                pr: Some(7)
            }
        );
        assert_eq!(
            merge(Some(-1)),
            ResourceWait::Merge {
                ticket: "r#1".into(),
                pr: None
            }
        );
        assert_eq!(run_wait(None, None), None);
        assert_eq!(
            run_wait(None, Some(ResourceWait::RunnerStopped)),
            Some(Wait::Resource(ResourceWait::RunnerStopped))
        );
    }

    #[test]
    fn describe_is_one_line_for_every_resource_wait() {
        for wait in all_resource_waits() {
            let line = wait.describe();
            assert!(!line.trim().is_empty(), "{wait:?}");
            assert!(!line.contains('\n'), "{wait:?}: {line}");
        }
        assert_eq!(
            ResourceWait::Merge {
                ticket: "alpha#12".into(),
                pr: Some(34)
            }
            .describe(),
            "Waiting for alpha#12 (PR #34) to merge"
        );
        assert_eq!(
            ResourceWait::InLine { position: 2 }.describe(),
            "In line: 2nd to start"
        );
        assert_eq!(
            ResourceWait::QueuePaused {
                reason: Some("cutting 0.34.2".into()),
                until: Some("2026-12-17T18:00:00Z".into()),
            }
            .describe(),
            "Held by the queue pause until 2026-12-17T18:00:00Z: cutting 0.34.2"
        );
        assert_eq!(
            ResourceWait::Paused {
                by: "devin".into(),
                reason: Some("an upgrade".into()),
                since: "2026-12-24T10:00:00Z".into(),
                step: "review".into(),
            }
            .describe(),
            "Paused by devin since 2026-12-24T10:00:00Z, before step review: an upgrade"
        );
        assert_eq!(
            ResourceWait::start_held(" the admission check:\n  over the limit\n").describe(),
            "Not started yet: the admission check: over the limit"
        );
    }

    #[test]
    fn ordinals_have_english_suffixes() {
        let got: Vec<_> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 101, 111]
            .into_iter()
            .map(ordinal)
            .collect();
        assert_eq!(
            got,
            [
                "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "101st",
                "111th"
            ]
        );
    }

    #[test]
    fn asks_counts_criteria() {
        use PersonRequestKind::*;
        assert_eq!(
            MergeCheck { criteria_count: 2 }.asks(),
            "Check the 2 acceptance criteria the merge waits on and approve."
        );
        assert_eq!(
            MergeCheck { criteria_count: 1 }.asks(),
            "Check the 1 acceptance criterion the merge waits on and approve."
        );
        assert_eq!(
            MergeSignOff { criteria_count: 0 }.asks(),
            "The PR changes the review pipeline: check its changes by hand and approve."
        );
        assert_eq!(
            MergeSignOff { criteria_count: 1 }.asks(),
            "The PR changes the review pipeline: check its changes by hand, check the 1 \
             acceptance criterion and approve."
        );
        assert_eq!(
            MergeSignOff { criteria_count: 2 }.asks(),
            "The PR changes the review pipeline: check its changes by hand, check the 2 \
             acceptance criteria and approve."
        );
    }
}
