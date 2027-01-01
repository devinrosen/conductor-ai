use std::collections::HashMap;

use runkon_flow::dsl::GateKind;
use runkon_flow::status::WorkflowRunStatus;
use runkon_flow::types::{WaitingOn, WorkflowRun};
use serde::{Deserialize, Serialize};

// The run serializes through `ApiWorkflowRun`, runkon 0.15's field list, so `/api` keeps
// `blocked_on` in its old shape and never shows runkon's `waiting_on` (#3982). Not part of the
// doc comment below, which is the schema's description in docs/api/.
/// Conductor-specific metadata alongside a harness-neutral WorkflowRun.
///
/// `#[serde(flatten)]` preserves the JSON wire shape — all fields appear at the
/// top level of the serialised object, identical to the old `WorkflowRun` layout.
/// `Deref` lets call sites read harness-neutral fields (`run.id`, `run.status`, …)
/// without changing anything.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct ConductorWorkflowRun {
    #[serde(flatten, serialize_with = "serialize_api_run")]
    #[cfg_attr(feature = "openapi", schema(value_type = ApiWorkflowRun))]
    pub run: runkon_flow::types::WorkflowRun,
    pub worktree_id: Option<String>,
    pub ticket_id: Option<String>,
    pub repo_id: Option<String>,
    pub target_label: Option<String>,
    pub default_bot_name: Option<String>,
    /// Set on a run that failed on a Claude usage limit and can resume later (#3492).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub usage_limit: Option<UsageLimitState>,
    /// Set on a run that ended on purpose, so every surface can show it as stopped: a
    /// `stopped` run (#3747, a `FLOW_STOP:` script or a `stop` statement; the reason comes
    /// from the run's `error`), or a `failed` run whose deepest failed step is a legacy
    /// `conductor-stop:` line or a person's gate rejection (#3611; its status stays `failed`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Set on a `stopped` run that a recipe or script refused on purpose (#4077): its stop
    /// reason begins with the reserved `refused: `. Such a run is not a failure and can't be
    /// resumed, since it would refuse again. No other run has the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub refused: Option<RunRefusal>,
    /// The milestone a `release` run releases (#4716): the repo's open milestone whose title is
    /// the run's version (its `version` input, or else the version in its base branch
    /// `release/<version>`). `null` for every other workflow, for a dry run, for a run that
    /// another run started, and when the repo has no open milestone of that title. The run's own
    /// `status` and gate say how the release goes.
    pub releases_milestone: Option<crate::milestones::ReleasedMilestone>,
    /// The pull request the run is about (#4794): the first whole number above 0 of the run's
    /// `pr_number` input, then of `pr_number` in the output of its newest completed script step,
    /// then the same in its child runs in the same repo, nearest level first. Agent steps are
    /// not read. The URL is built from the repo's remote. `null` when the run isn't about a PR,
    /// hasn't opened it yet, or its repo isn't on github.com.
    pub pull_request: Option<RunPullRequest>,
    /// The run that replaced this one (#4799): a newer run of the same role of the queue item of
    /// the run's ticket or worktree, which took over from this failed or stopped run. Such a run
    /// can't be resumed. The roles are the ticket's work (the item's workflow) and its merge
    /// (`prepare-merge`, `merge-prepared` and `verify-and-merge`). `null` when nothing replaced
    /// the run: it isn't a failed or stopped top-level run, it is one of its item's current runs,
    /// the newest item of its ticket or worktree has no newer run of its role, it is a run such
    /// as `review-pr` that has neither role, it has no queue item (or its item was removed), or
    /// the queue couldn't be read.
    pub replaced_by: Option<RunReplacement>,
    #[serde(flatten)]
    pub figures: RunFigures,
    #[serde(flatten)]
    pub waits_so_far: RunWaitsSoFar,
}

/// What a finished run cost and took, and how that ranks among the recent runs of its workflow.
/// Computed when the run ends. Every field is `null` while the run is in progress.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RunFigures {
    /// The run's recorded cost in US dollars, including all its child runs, as
    /// `conductor workflow run-stats` adds it up. `null` when no cost was recorded.
    pub total_cost_usd: Option<f64>,
    /// The time the run worked, in milliseconds: from its start to its end, less the time it
    /// waited for a person at a gate, for a place in a pool (such as a free queue slot), for an
    /// outside source, or for a usage limit to reset. Waits in child runs count too. The time
    /// between the run's failure or stop and its resume is left out as well, but not that of a
    /// child run. For runs that ended before conductor 0.35.0, only the time at gates is left out,
    /// and for runs resumed before 0.42.0 the time before the resume isn't, because those waits
    /// weren't recorded.
    pub active_duration_ms: Option<i64>,
    /// How the run's cost ranks, 0 to 100: the share of comparison runs that cost less, in whole
    /// percent, so a run that cost more than all of them has 100. A run that cost the same counts
    /// half. For runs that ended before conductor 0.42.0, it counts as not cheaper and the share
    /// isn't rounded. It is compared with the completed, failed and stopped runs of the same
    /// workflow that started in the 30 days before it. Child runs and top-level runs are compared
    /// separately, and dry runs are left out. `null` with fewer than 20 such runs, without a cost,
    /// and for cancelled runs and dry runs.
    pub cost_percentile: Option<f64>,
    /// How the run's `active_duration_ms` ranks, by the same rule as `cost_percentile`.
    pub duration_percentile: Option<f64>,
}

/// How long a run in progress has waited so far, by the same rules as `active_duration_ms`: for a
/// person at a gate, for a place in a pool (such as a free queue slot), for an outside source, or
/// for a usage limit to reset, child runs included, and between a failure or stop and the resume.
/// The time it has worked so far is `(waiting_since ?? now) - started_at - waited_ms`, which
/// stands still while the run waits. Both fields are `null` once the run has ended.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RunWaitsSoFar {
    /// The time the run has waited, in milliseconds, up to `waiting_since`, or up to now when it
    /// isn't waiting. Overlapping waits count once. 0 for a run that hasn't waited, `null` for a
    /// run that has ended or when a time can't be read.
    pub waited_ms: Option<i64>,
    /// When the wait the run is in now started (RFC 3339): the earliest one, when several are
    /// open. `null` when the run isn't waiting, has ended, or when a time can't be read.
    pub waiting_since: Option<String>,
}

// What a waiting run is blocked on, in the shape `/api` and conductor 0.33 and earlier use:
// runkon 0.15's `BlockedOn`, kept by conductor when runkon replaced it with `WaitingOn`
// (#3982), so the iPhone app needs no change. Build one with `BlockedOn::from_waiting_on`.
// The doc comment below is runkon 0.15's word for word: it is the schema's description in
// docs/api/.
/// Describes what a workflow run is currently blocked on when in `Waiting` status.
///
/// `gate_name` is the gate step's `step_name`. Hosts find the step row by run id plus
/// `step_name` with status `waiting`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockedOn {
    HumanApproval {
        gate_name: String,
        prompt: Option<String>,
        #[serde(default)]
        options: Vec<String>,
    },
    HumanReview {
        gate_name: String,
        prompt: Option<String>,
        #[serde(default)]
        options: Vec<String>,
    },
    PrApproval {
        gate_name: String,
        approvals_needed: u32,
    },
    PrChecks {
        gate_name: String,
    },
    /// A gate whose type has no dedicated variant (for example a custom resolver type).
    Gate {
        gate_name: String,
        gate_type: String,
        prompt: Option<String>,
        #[serde(default)]
        options: Vec<String>,
    },
}

impl BlockedOn {
    /// The old shape of a wait. A resource-pool wait has none, so it is `None`: the
    /// run's [`crate::waits::Wait`] names the pool. A `pr_approval` wait rebuilt from a gate row doesn't
    /// know its approvals and says 1.
    pub fn from_waiting_on(waiting_on: &WaitingOn) -> Option<Self> {
        let (WaitingOn::Person(w) | WaitingOn::Automatic(w)) = waiting_on else {
            return None;
        };
        let gate_name = w.gate_name.clone();
        let prompt = w.prompt.clone();
        let options = w.options.clone();
        Some(match &w.kind {
            GateKind::HumanApproval => Self::HumanApproval {
                gate_name,
                prompt,
                options,
            },
            GateKind::HumanReview => Self::HumanReview {
                gate_name,
                prompt,
                options,
            },
            GateKind::PrApproval => Self::PrApproval {
                gate_name,
                approvals_needed: w.approvals_needed.unwrap_or(1),
            },
            GateKind::PrChecks => Self::PrChecks { gate_name },
            kind @ (GateKind::Quality | GateKind::Custom(_)) => Self::Gate {
                gate_name,
                gate_type: kind.as_str().to_string(),
                prompt,
                options,
            },
        })
    }
}

// The run as `/api` shows it, and the run as a list shows it (#4496): one macro writes the
// fields they share and the copy from a `WorkflowRun` once. Each view names only the fields
// between `error` and `parent_workflow_run_id` that set it apart, and how to fill them.
macro_rules! api_run_view {
    (
        $(#[$meta:meta])*
        $name:ident, |$run:ident| { $($prelude:tt)* }
        { $($(#[$fmeta:meta])* $field:ident : $ty:ty = $init:expr),* $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Serialize)]
        pub struct $name {
            pub id: String,
            pub workflow_name: String,
            pub parent_run_id: String,
            pub status: WorkflowRunStatus,
            pub dry_run: bool,
            pub trigger: String,
            pub started_at: String,
            pub ended_at: Option<String>,
            pub result_summary: Option<String>,
            /// Why the run failed, or, for a [`WorkflowRunStatus::Stopped`] run, the reason it
            /// stopped.
            ///
            /// [`WorkflowRunStatus::Stopped`]: crate::status::WorkflowRunStatus::Stopped
            pub error: Option<String>,
            $($(#[$fmeta])* pub $field: $ty,)*
            pub parent_workflow_run_id: Option<String>,
            pub iteration: i64,
            pub blocked_on: Option<BlockedOn>,
            pub workflow_title: Option<String>,
            pub total_duration_ms: Option<i64>,
            pub dismissed: bool,
        }

        impl From<&WorkflowRun> for $name {
            fn from($run: &WorkflowRun) -> Self {
                $($prelude)*
                Self {
                    id: $run.id.clone(),
                    workflow_name: $run.workflow_name.clone(),
                    parent_run_id: $run.parent_run_id.clone(),
                    status: $run.status.clone(),
                    dry_run: $run.dry_run,
                    trigger: $run.trigger.clone(),
                    started_at: $run.started_at.clone(),
                    ended_at: $run.ended_at.clone(),
                    result_summary: $run.result_summary.clone(),
                    error: $run.error.clone(),
                    $($field: $init,)*
                    parent_workflow_run_id: $run.parent_workflow_run_id.clone(),
                    iteration: $run.iteration,
                    blocked_on: $run
                        .waiting_on
                        .as_ref()
                        .and_then(BlockedOn::from_waiting_on),
                    workflow_title: $run.workflow_title.clone(),
                    total_duration_ms: $run.total_duration_ms,
                    dismissed: $run.dismissed,
                }
            }
        }
    };
}

// A run as `/api` shows it: runkon 0.15's `WorkflowRun`, with `blocked_on` in the old shape
// in place of runkon's `waiting_on` (#3982). Its schema keeps the name `WorkflowRun` and
// runkon 0.15's doc comments, so docs/api/ is unchanged.
api_run_view! {
    /// A workflow run record from the database.
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
    #[cfg_attr(feature = "openapi", schema(as = WorkflowRun))]
    ApiWorkflowRun, |run| {}
    {
        definition_snapshot: Option<String> = run.definition_snapshot.clone(),
        inputs: HashMap<String, String> = run.inputs.clone(),
    }
}

fn serialize_api_run<S: serde::Serializer>(
    run: &WorkflowRun,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    ApiWorkflowRun::from(run).serialize(serializer)
}

/// The longest input value, in characters (not bytes), that a run list sends in `inputs` (#4496).
pub const LISTED_INPUT_MAX_CHARS: usize = 1000;

api_run_view! {
    /// A workflow run as a run list shows it: without `definition_snapshot`, and without the
    /// inputs longer than 1,000 characters, which `inputs_left_out` names.
    /// `GET /api/workflows/runs/{id}` has both in full.
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
    #[cfg_attr(feature = "openapi", schema(as = ListedWorkflowRun))]
    ApiListedWorkflowRun, |run| {
        let (long, short): (Vec<_>, Vec<_>) = run
            .inputs
            .iter()
            .partition(|(_, value)| value.chars().count() > LISTED_INPUT_MAX_CHARS);
        let mut left_out: Vec<String> = long.into_iter().map(|(name, _)| name.clone()).collect();
        left_out.sort();
        let kept: HashMap<String, String> = short
            .into_iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
    }
    {
        /// Every input of at most 1,000 characters; the longer ones are named in
        /// `inputs_left_out`.
        inputs: HashMap<String, String> = kept,
        /// The names of the inputs left out of `inputs` because they are longer than 1,000
        /// characters, sorted. Empty when none was. `GET /api/workflows/runs/{id}` has them.
        inputs_left_out: Vec<String> = left_out,
    }
}

// The conductor fields and skip rules repeat `ConductorWorkflowRun`'s; the test
// `listed_run_has_the_keys_of_a_run_less_the_left_out_ones` fails when they drift apart.
/// A workflow run as `GET /api/workflows/runs` lists it, with its conductor metadata. It leaves
/// out `definition_snapshot` and the inputs longer than 1,000 characters, which it names in
/// `inputs_left_out`. `GET /api/workflows/runs/{id}` has both in full.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct ListedConductorWorkflowRun {
    #[serde(flatten)]
    pub run: ApiListedWorkflowRun,
    pub worktree_id: Option<String>,
    pub ticket_id: Option<String>,
    pub repo_id: Option<String>,
    pub target_label: Option<String>,
    pub default_bot_name: Option<String>,
    /// Set on a run that failed on a Claude usage limit and can resume later.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub usage_limit: Option<UsageLimitState>,
    /// Set on a run that ended on purpose, as on `GET /api/workflows/runs/{id}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Set on a `stopped` run that a recipe or script refused on purpose, as on
    /// `GET /api/workflows/runs/{id}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub refused: Option<RunRefusal>,
    /// The milestone a `release` run releases (#4716): the repo's open milestone whose title is
    /// the run's version (its `version` input, or else the version in its base branch
    /// `release/<version>`). `null` for every other workflow, for a dry run, for a run that
    /// another run started, and when the repo has no open milestone of that title. The run's own
    /// `status` and gate say how the release goes.
    pub releases_milestone: Option<crate::milestones::ReleasedMilestone>,
    /// The pull request the run is about (#4794): the first whole number above 0 of the run's
    /// `pr_number` input, then of `pr_number` in the output of its newest completed script step,
    /// then the same in its child runs in the same repo, nearest level first. Agent steps are
    /// not read. The URL is built from the repo's remote. `null` when the run isn't about a PR,
    /// hasn't opened it yet, or its repo isn't on github.com.
    pub pull_request: Option<RunPullRequest>,
    /// The run that replaced this one (#4799): a newer run of the same role of the queue item of
    /// the run's ticket or worktree, which took over from this failed or stopped run. Such a run
    /// can't be resumed. The roles are the ticket's work (the item's workflow) and its merge
    /// (`prepare-merge`, `merge-prepared` and `verify-and-merge`). `null` when nothing replaced
    /// the run: it isn't a failed or stopped top-level run, it is one of its item's current runs,
    /// the newest item of its ticket or worktree has no newer run of its role, it is a run such
    /// as `review-pr` that has neither role, it has no queue item (or its item was removed), or
    /// the queue couldn't be read.
    pub replaced_by: Option<RunReplacement>,
    #[serde(flatten)]
    pub figures: RunFigures,
    #[serde(flatten)]
    pub waits_so_far: RunWaitsSoFar,
}

impl From<&ConductorWorkflowRun> for ListedConductorWorkflowRun {
    fn from(run: &ConductorWorkflowRun) -> Self {
        Self {
            run: ApiListedWorkflowRun::from(&run.run),
            worktree_id: run.worktree_id.clone(),
            ticket_id: run.ticket_id.clone(),
            repo_id: run.repo_id.clone(),
            target_label: run.target_label.clone(),
            default_bot_name: run.default_bot_name.clone(),
            usage_limit: run.usage_limit.clone(),
            stop_reason: run.stop_reason.clone(),
            refused: run.refused.clone(),
            releases_milestone: run.releases_milestone.clone(),
            pull_request: run.pull_request.clone(),
            replaced_by: run.replaced_by.clone(),
            figures: run.figures.clone(),
            waits_so_far: run.waits_so_far.clone(),
        }
    }
}

/// Serializes a [`ConductorWorkflowRun`] as a run list shows it: as a
/// [`ListedConductorWorkflowRun`]. For `#[serde(serialize_with)]` on a list's run field.
pub fn serialize_listed_conductor_run<S: serde::Serializer>(
    run: &ConductorWorkflowRun,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    ListedConductorWorkflowRun::from(run).serialize(serializer)
}

/// The one definition of "ended badly or on purpose" for a run or step status: `failed` or
/// `stopped`. Surfaces that show a cause (failure chains, stop reasons, the TUI) ask this
/// instead of spelling the pair out, so a new status is added in one place (#3747).
pub trait FailedOrStopped {
    fn is_failed_or_stopped(&self) -> bool;
}

impl FailedOrStopped for runkon_flow::status::WorkflowRunStatus {
    fn is_failed_or_stopped(&self) -> bool {
        matches!(self, Self::Failed | Self::Stopped)
    }
}

impl FailedOrStopped for runkon_flow::status::WorkflowStepStatus {
    fn is_failed_or_stopped(&self) -> bool {
        matches!(self, Self::Failed | Self::Stopped)
    }
}

/// The pull request a run is about (#4794).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPullRequest {
    pub number: u64,
    /// The PR's page on github.com.
    pub url: String,
}

/// Why a run was refused on purpose (#4077), such as a verify recipe's rule that
/// verify-and-merge must not merge the PR.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRefusal {
    /// The refusal's reason: the run's stop reason without its `refused: ` prefix.
    pub reason: String,
}

/// The run that replaced a failed or stopped run (#4799).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReplacement {
    /// The ID of the newer run of the queue item that took over.
    pub run_id: String,
}

/// A usage-limit failure waiting for its window to reset.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageLimitState {
    /// RFC 3339 time the rejected window resets.
    pub resume_after: String,
    /// PID of the detached waiter, while one is waiting.
    pub waiter_pid: Option<i64>,
    /// Automatic resumes so far.
    pub auto_resumes: i64,
}

impl std::ops::Deref for ConductorWorkflowRun {
    type Target = runkon_flow::types::WorkflowRun;
    fn deref(&self) -> &Self::Target {
        &self.run
    }
}

/// Per-step Claude-SDK metrics sourced from `agent_runs` via `child_run_id` JOIN.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize)]
pub struct AgentRunMetrics {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_input_tokens: Option<i64>,
    pub cache_creation_input_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub num_turns: Option<i64>,
    pub duration_ms: Option<i64>,
}

/// A WorkflowRunStep with per-step metrics sourced from the `agent_runs` JOIN.
///
/// `#[serde(flatten)]` on both inner fields preserves the flat JSON wire shape.
/// `Deref` lets call sites read step fields (`step.child_run_id`, `step.status`, …)
/// without changing anything.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize)]
pub struct WorkflowRunStepWithMetrics {
    #[serde(flatten)]
    pub step: runkon_flow::types::WorkflowRunStep,
    #[serde(flatten)]
    pub metrics: AgentRunMetrics,
}

impl std::ops::Deref for WorkflowRunStepWithMetrics {
    type Target = runkon_flow::types::WorkflowRunStep;
    fn deref(&self) -> &Self::Target {
        &self.step
    }
}

/// A step key is a `(name, iteration)` pair used for skip-set and step-map lookups.
pub(super) type StepKey = (String, u32);

/// Shared slot used to communicate the workflow run ID from [`super::execute_workflow`] back to
/// the caller before any steps execute. The `Condvar` is notified once the ID is written.
pub type RunIdSlot = std::sync::Arc<(std::sync::Mutex<Option<String>>, std::sync::Condvar)>;

/// Resolved execution context for a workflow that targets a prior workflow run.
/// Returned by [`WorkflowManager::resolve_run_context`].
#[derive(Debug, Clone)]
pub struct WorkflowRunContext {
    /// Directory the workflow should execute in (worktree path, or repo root if no worktree).
    pub working_dir: String,
    /// Root path of the repository.
    pub repo_path: String,
    /// Worktree ID from the prior run (if any).
    pub worktree_id: Option<String>,
    /// Repo ID from the prior run (if any).
    pub repo_id: Option<String>,
}

/// Counts of active workflow runs (pending / running / waiting) for a single repo.
#[derive(Debug, Clone, Default)]
pub struct ActiveWorkflowCounts {
    pub pending: u32,
    pub running: u32,
    pub waiting: u32,
}

/// Input parameters for workflow execution.
pub struct WorkflowExecInput<'a> {
    pub conn: &'a rusqlite::Connection,
    pub config: &'a crate::config::Config,
    pub workflow: &'a runkon_flow::dsl::WorkflowDef,
    /// `None` for ephemeral PR runs with no registered worktree.
    pub worktree_id: Option<&'a str>,
    pub working_dir: &'a str,
    pub repo_path: &'a str,
    pub model: Option<&'a str>,
    /// Workflow-run-level runtime override. When `Some`, the executor uses
    /// this runtime regardless of the agent file's `runtime:` frontmatter.
    /// Set when the host explicitly chose a runtime (e.g. from the model
    /// picker); `None` lets the adapter derive a runtime from `model` or fall
    /// back to the agent file.
    pub runtime: Option<&'a str>,
    pub exec_config: &'a runkon_flow::types::WorkflowExecConfig,
    pub inputs: HashMap<String, String>,
    pub ticket_id: Option<&'a str>,
    pub repo_id: Option<&'a str>,
    /// Current nesting depth for sub-workflow calls (0 = top-level).
    pub depth: u32,
    /// The parent workflow run ID when this is a sub-workflow invocation.
    pub parent_workflow_run_id: Option<&'a str>,
    /// Human-readable label for the target (e.g. `repo_slug/wt_slug`, `owner/repo#N`).
    pub target_label: Option<&'a str>,
    /// Default named GitHub App bot identity for call nodes that have no explicit `as =`.
    /// Set by a `call workflow { as = "..." }` node when it invokes a sub-workflow.
    pub default_bot_name: Option<String>,
    /// Loop iteration number (0-indexed) from the parent's loop context.
    /// Stored on the child `WorkflowRun` record so the TUI can filter
    /// children to show only the latest loop iteration without cross-referencing
    /// parent step records.
    pub iteration: u32,
    /// If set, the workflow run ID is written here immediately after the run record is
    /// created (before any steps execute). Used by callers that need to return the ID
    /// to an external client while execution continues in the background.
    ///
    /// The `Condvar` is notified once the ID has been written, allowing waiters to
    /// block efficiently instead of spinning.
    pub run_id_notify: Option<RunIdSlot>,
    /// Whether this run was triggered by a workflow hook (prevents infinite chains).
    pub triggered_by_hook: bool,
    /// Directory containing the conductor binary, injected into script step PATH.
    /// Resolved by the caller (binary crate) so the library doesn't call `current_exe()`.
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    /// When true, bypass the WorkflowRunAlreadyActive guard by cancelling the
    /// existing run before starting a new one. Only applies to top-level runs
    /// (depth == 0); not propagated to child workflows or hook-triggered runs.
    /// Part of: process-escape-hatch@1.0.0
    pub force: bool,
    /// Additional plugin directories passed via `--plugin-dir` CLI flag.
    /// Appended to repo-level `plugin_dirs` when spawning agent sessions.
    pub extra_plugin_dirs: Vec<String>,
    /// The parent step ID that triggered this child workflow invocation.
    /// When set, `execute_workflow` writes the child run ID back to the parent
    /// step record immediately after the child run is created, enabling TUI
    /// drill-in while the child is still running.
    pub parent_step_id: Option<String>,
}

/// Whether a run start or resume goes through the usage admission check (#3491).
///
/// `Skip` is the default, so child runs, smokes, dry runs, hook runs and
/// automatic resumes never check. Hosts that start a run for a person set
/// `Check`, or `Admitted` when they already ran the check themselves (a
/// detached child must not repeat a probe that can take a minute).
#[derive(Debug, Clone, Default)]
pub enum UsageAdmission {
    #[default]
    Skip,
    Check {
        /// Start even if the check refuses; recorded on the run.
        force: bool,
    },
    Admitted(Box<crate::usage::admission::AdmissionDecision>),
}

/// Owned inputs for [`execute_workflow_standalone`], avoiding lifetime issues
/// when spawning background threads.
pub struct WorkflowExecStandalone {
    pub config: crate::config::Config,
    pub workflow: runkon_flow::dsl::WorkflowDef,
    /// `None` for ephemeral PR runs with no registered worktree.
    pub worktree_id: Option<String>,
    pub working_dir: String,
    pub repo_path: String,
    pub ticket_id: Option<String>,
    pub repo_id: Option<String>,
    pub model: Option<String>,
    /// Workflow-run-level runtime override (see `WorkflowExecInput::runtime`).
    pub runtime: Option<String>,
    pub exec_config: runkon_flow::types::WorkflowExecConfig,
    pub inputs: HashMap<String, String>,
    /// Human-readable label for the target (e.g. `repo_slug/wt_slug`, `owner/repo#N`).
    pub target_label: Option<String>,
    /// If set, the workflow run ID is written here immediately after the run record is
    /// created (before any steps execute). See [`WorkflowExecInput::run_id_notify`].
    pub run_id_notify: Option<RunIdSlot>,
    /// Whether this run was triggered by a workflow hook (prevents infinite chains).
    pub triggered_by_hook: bool,
    /// Directory containing the conductor binary, injected into script step PATH.
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    /// The queue's build of the run's base branch, exported to script steps as
    /// `CONDUCTOR_BRANCH_BUILD` (#4752).
    pub branch_build: Option<std::path::PathBuf>,
    /// When true, bypass the WorkflowRunAlreadyActive guard. Part of: process-escape-hatch@1.0.0
    pub force: bool,
    /// Additional plugin directories passed via `--plugin-dir` CLI flag.
    /// Appended to repo-level `plugin_dirs` when spawning agent sessions.
    pub extra_plugin_dirs: Vec<String>,
    /// Override the database path. Uses the default conductor db when `None`.
    /// Useful for tests that operate on a temporary database.
    pub db_path: Option<std::path::PathBuf>,
    /// Optional parent workflow run ID. Links this run as a child of a foreach step.
    pub parent_workflow_run_id: Option<String>,
    /// Current nesting depth (0 = top-level). Used to skip the active-run guard
    /// for child workflows dispatched from foreach / call steps.
    pub depth: u32,
    /// ID of the parent step that dispatched this run. Written back to that step
    /// record immediately after the child run is created, enabling TUI drill-in.
    pub parent_step_id: Option<String>,
    /// Default bot name for the workflow run (propagated from foreach context).
    pub default_bot_name: Option<String>,
    /// Iteration number for foreach child runs (0 for top-level runs).
    pub iteration: u32,
    /// Smoke mode (`workflow validate --dry-run`): an engine dry run (no script
    /// executes, gates auto-approve) that stops and cancels at the first agent
    /// step, never running an agent. Inherited by
    /// child workflows. See [`crate::workflow::smoke_run_workflow`].
    pub smoke: Option<crate::workflow::SmokeStop>,
    /// Usage admission check for a top-level start (#3491).
    pub usage_admission: UsageAdmission,
    /// The pipeline (pinned base) this run resolves its files from. `None`: resolve it at
    /// start, fetching a pinned base that isn't cached. A child run gets its parent's.
    pub pipeline: Option<crate::pipeline::RunPipeline>,
    /// Who starts the run, which decides its pool (#4086). Only read for a top-level run.
    pub started_by: crate::queue::assignments::Runs,
    /// `owner/repo` on GitHub, for a run that names no registered repo: pool assignments for the
    /// registered repo with that remote apply to it.
    pub github_repo: Option<String>,
    /// For tests only: the binary the run's agent steps run instead of `conductor agent run`.
    /// `None` (always, outside tests) runs the sibling or installed `conductor`. `pub` so that
    /// other crates can still build this struct with `..WorkflowExecStandalone::new(..)`.
    #[doc(hidden)]
    pub agent_bin: Option<std::path::PathBuf>,
}

impl WorkflowExecStandalone {
    /// Build a top-level run with every optional field at its neutral default
    /// (no worktree/ticket/repo, no model or runtime override, depth 0, not a
    /// hook run, no smoke mode). Callers override fields with struct-update
    /// syntax: `WorkflowExecStandalone { model, ..WorkflowExecStandalone::new(..) }`,
    /// so a new field only needs an edit here.
    pub fn new(
        config: crate::config::Config,
        workflow: runkon_flow::dsl::WorkflowDef,
        working_dir: String,
        repo_path: String,
        exec_config: runkon_flow::types::WorkflowExecConfig,
    ) -> Self {
        Self {
            config,
            workflow,
            worktree_id: None,
            working_dir,
            repo_path,
            ticket_id: None,
            repo_id: None,
            model: None,
            runtime: None,
            exec_config,
            inputs: HashMap::new(),
            target_label: None,
            run_id_notify: None,
            triggered_by_hook: false,
            conductor_bin_dir: None,
            branch_build: None,
            force: false,
            extra_plugin_dirs: vec![],
            db_path: None,
            parent_workflow_run_id: None,
            depth: 0,
            parent_step_id: None,
            default_bot_name: None,
            iteration: 0,
            smoke: None,
            usage_admission: UsageAdmission::Skip,
            pipeline: None,
            started_by: crate::queue::assignments::Runs::Outside,
            github_repo: None,
            agent_bin: None,
        }
    }
}

/// What [`drive_pending_run`](crate::workflow::drive_pending_run) starts (#4020).
pub struct PendingRunStart {
    pub config: crate::config::Config,
    /// The run [`create_pending_run`](crate::workflow::create_pending_run) made.
    pub run_id: String,
    /// The place and pool the queue gives it.
    pub start: runkon_queue::RunStart,
    /// The database the run lives in; `None` means the default one.
    pub db_path: Option<std::path::PathBuf>,
    /// Directory containing the conductor binary, injected into script step PATH.
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    /// The queue's build of the run's base branch, exported to script steps as
    /// `CONDUCTOR_BRANCH_BUILD` (#4752).
    pub branch_build: Option<std::path::PathBuf>,
}

/// Owned inputs for [`resume_workflow_standalone`], avoiding lifetime issues
/// when spawning background threads.
pub struct WorkflowResumeStandalone {
    pub config: crate::config::Config,
    pub workflow_run_id: String,
    pub model: Option<String>,
    /// Workflow-run-level runtime override (see `WorkflowExecInput::runtime`).
    pub runtime: Option<String>,
    pub from_step: Option<String>,
    pub restart: bool,
    /// Override the database path. Uses the default conductor db when `None`.
    /// Useful for tests that operate on a temporary database.
    pub db_path: Option<std::path::PathBuf>,
    /// Directory containing the conductor binary, injected into script step PATH.
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    /// The queue's build of the run's base branch, exported to script steps as
    /// `CONDUCTOR_BRANCH_BUILD` (#4752).
    pub branch_build: Option<std::path::PathBuf>,
    /// Shutdown signal for graceful cancellation. `None` means the run cannot
    /// be aborted externally.
    pub shutdown: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Event sinks for run observability. Defaults to empty (no sinks).
    pub event_sinks: Vec<std::sync::Arc<dyn runkon_flow::events::EventSink>>,
    /// Usage admission check for a top-level resume (#3491).
    pub usage_admission: UsageAdmission,
}

/// Input parameters for resuming a workflow run.
///
/// `resume_workflow` is fully self-contained: it opens its own database connection
/// from `db_path` (defaulting to `crate::config::db_path()` when `None`), using
/// a single connection for both the pre-execution phase and the FlowEngine execution
/// phase. This matches the `execute_workflow_standalone` pattern.
pub struct WorkflowResumeInput<'a> {
    pub config: &'a crate::config::Config,
    pub workflow_run_id: &'a str,
    /// Optional model override for agent steps.
    pub model: Option<&'a str>,
    /// Optional workflow-run-level runtime override
    /// (see `WorkflowExecInput::runtime`).
    pub runtime: Option<&'a str>,
    /// Resume from a specific step name (re-runs steps from that point).
    pub from_step: Option<&'a str>,
    /// Restart from the beginning (clear all step results).
    pub restart: bool,
    /// Directory containing the conductor binary, injected into script step PATH.
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    /// The queue's build of the run's base branch, exported to script steps as
    /// `CONDUCTOR_BRANCH_BUILD` (#4752).
    pub branch_build: Option<std::path::PathBuf>,
    /// Event sinks for run observability. Defaults to empty (no sinks).
    pub event_sinks: Vec<std::sync::Arc<dyn runkon_flow::events::EventSink>>,
    /// Database path. When `None`, falls back to `crate::config::db_path()`.
    pub db_path: Option<std::path::PathBuf>,
    /// Shutdown signal for graceful cancellation. `None` means the run cannot
    /// be aborted externally.
    pub shutdown: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Usage admission check for a top-level resume (#3491).
    pub usage_admission: UsageAdmission,
}

/// Resolve the directory containing the current executable.
///
/// Binary crates call this once at startup and pass the result into workflow
/// input structs, keeping `current_exe()` out of the library's runtime path.
pub fn resolve_conductor_bin_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// Spike detection baseline for a workflow: average cost and P75 duration over a rolling window.
#[derive(Debug, Clone)]
pub struct SpikeBaseline {
    pub avg_cost_usd: f64,
    pub p75_duration_ms: f64,
    pub run_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use runkon_flow::types::{GateWait, PoolKey};
    use serde_json::{json, Value};

    fn old_shape(kind: &str, approvals_needed: Option<u32>) -> Value {
        let waiting_on = WaitingOn::for_gate(GateWait {
            run_id: "run-1".into(),
            step_id: None,
            gate_name: "review".into(),
            kind: GateKind::parse(kind),
            prompt: Some("ok?".into()),
            options: vec!["a".into()],
            approvals_needed,
            since: "2026-01-01T00:00:00Z".into(),
        });
        serde_json::to_value(BlockedOn::from_waiting_on(&waiting_on)).unwrap()
    }

    #[test]
    fn blocked_on_keeps_the_0_33_api_shape() {
        let person = |kind: &str| json!({"type": kind, "gate_name": "review", "prompt": "ok?", "options": ["a"]});
        let custom = |gate_type: &str| {
            json!({"type": "gate", "gate_name": "review", "gate_type": gate_type,
                   "prompt": "ok?", "options": ["a"]})
        };
        let pr_approval =
            |n: u32| json!({"type": "pr_approval", "gate_name": "review", "approvals_needed": n});
        let cases = [
            ("human_approval", None, person("human_approval")),
            ("human_review", None, person("human_review")),
            ("pr_approval", Some(2), pr_approval(2)),
            ("pr_approval", None, pr_approval(1)),
            (
                "pr_checks",
                None,
                json!({"type": "pr_checks", "gate_name": "review"}),
            ),
            ("quality_gate", None, custom("quality_gate")),
            ("my_gate", None, custom("my_gate")),
        ];
        for (kind, approvals_needed, expected) in cases {
            assert_eq!(old_shape(kind, approvals_needed), expected, "{kind}");
        }

        let resource = WaitingOn::Resource {
            run_id: "run-1".into(),
            pool: PoolKey::new("merge"),
            step: "merge".into(),
            since: "2026-01-01T00:00:00Z".into(),
        };
        assert_eq!(BlockedOn::from_waiting_on(&resource), None);
    }

    fn run_with_inputs(inputs: &[(&str, String)]) -> WorkflowRun {
        WorkflowRun {
            id: "run-1".into(),
            workflow_name: "wf".into(),
            parent_run_id: "parent".into(),
            status: WorkflowRunStatus::Completed,
            dry_run: false,
            trigger: "manual".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            ended_at: Some("2026-01-01T00:01:00Z".into()),
            result_summary: Some("done".into()),
            error: Some("none".into()),
            definition_snapshot: Some("{}".into()),
            inputs: inputs
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
            parent_workflow_run_id: Some("parent-run".into()),
            iteration: 0,
            waiting_on: None,
            workflow_title: Some("Title".into()),
            total_duration_ms: Some(60_000),
            dismissed: false,
            pause: None,
            extensions: Default::default(),
            owner_token: None,
            lease_until: None,
            generation: 0,
        }
    }

    fn listed(inputs: &[(&str, String)]) -> Value {
        serde_json::to_value(ApiListedWorkflowRun::from(&run_with_inputs(inputs))).unwrap()
    }

    #[test]
    fn listed_run_keeps_1000_characters_and_leaves_out_1001() {
        let v = listed(&[
            ("a", "x".repeat(1000)),
            ("b", "x".repeat(1001)),
            ("short", "hi".into()),
        ]);
        assert_eq!(v["inputs"], json!({"a": "x".repeat(1000), "short": "hi"}));
        assert_eq!(v["inputs_left_out"], json!(["b"]));
        assert!(v.get("definition_snapshot").is_none(), "{v}");
    }

    #[test]
    fn listed_run_counts_characters_not_bytes() {
        // 1,000 `é` are 2,000 bytes and stay; 1,001 are left out.
        let v = listed(&[("e", "é".repeat(1000)), ("f", "é".repeat(1001))]);
        assert_eq!(v["inputs"], json!({"e": "é".repeat(1000)}));
        assert_eq!(v["inputs_left_out"], json!(["f"]));
    }

    #[test]
    fn listed_run_names_the_left_out_inputs_sorted() {
        let long = "x".repeat(LISTED_INPUT_MAX_CHARS + 1);
        let v = listed(&[
            ("ticket_raw_json", long.clone()),
            ("a_body", long.clone()),
            ("ticket_body", long),
        ]);
        assert_eq!(
            v["inputs_left_out"],
            json!(["a_body", "ticket_body", "ticket_raw_json"])
        );
        assert_eq!(v["inputs"], json!({}));
    }

    #[test]
    fn listed_run_without_a_long_value_leaves_out_nothing() {
        assert_eq!(listed(&[("a", "1".into())])["inputs_left_out"], json!([]));
        assert_eq!(listed(&[])["inputs_left_out"], json!([]));
    }

    fn keys(v: &Value) -> std::collections::BTreeSet<String> {
        v.as_object().unwrap().keys().cloned().collect()
    }

    /// The listed run repeats `ConductorWorkflowRun`'s fields: a field added there and not to
    /// the list fails here.
    #[test]
    fn listed_run_has_the_keys_of_a_run_less_the_left_out_ones() {
        let run = ConductorWorkflowRun {
            run: run_with_inputs(&[("a", "1".into())]),
            worktree_id: Some("wt".into()),
            ticket_id: Some("t".into()),
            repo_id: Some("r".into()),
            target_label: Some("label".into()),
            default_bot_name: Some("bot".into()),
            usage_limit: Some(UsageLimitState {
                resume_after: "2026-01-01T00:00:00Z".into(),
                waiter_pid: Some(1),
                auto_resumes: 0,
            }),
            stop_reason: Some("stop".into()),
            refused: Some(RunRefusal {
                reason: "no".into(),
            }),
            figures: RunFigures::default(),
            releases_milestone: None,
            pull_request: Some(RunPullRequest {
                number: 7,
                url: "https://github.com/o/r/pull/7".into(),
            }),
            replaced_by: Some(RunReplacement {
                run_id: "new".into(),
            }),
            waits_so_far: RunWaitsSoFar::default(),
        };
        let full = serde_json::to_value(&run).unwrap();
        let mut listed = serde_json::Serializer::new(Vec::new());
        serialize_listed_conductor_run(&run, &mut listed).unwrap();
        let listed: Value = serde_json::from_slice(&listed.into_inner()).unwrap();

        let mut expected = keys(&full);
        assert!(expected.remove("definition_snapshot"));
        expected.insert("inputs_left_out".into());
        assert_eq!(keys(&listed), expected);
        for key in [
            "usage_limit",
            "stop_reason",
            "refused",
            "worktree_id",
            "pull_request",
            "replaced_by",
        ] {
            assert_eq!(listed[key], full[key], "{key}");
        }
    }
}
