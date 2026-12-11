use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Conductor-specific metadata alongside a harness-neutral WorkflowRun.
///
/// `#[serde(flatten)]` preserves the JSON wire shape — all fields appear at the
/// top level of the serialised object, identical to the old `WorkflowRun` layout.
/// `Deref` lets call sites read harness-neutral fields (`run.id`, `run.status`, …)
/// without changing anything.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct ConductorWorkflowRun {
    #[serde(flatten)]
    pub run: runkon_flow::types::WorkflowRun,
    pub worktree_id: Option<String>,
    pub ticket_id: Option<String>,
    pub repo_id: Option<String>,
    pub target_label: Option<String>,
    pub default_bot_name: Option<String>,
    /// Set on a run that failed on a Claude usage limit and can resume later (#3492).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_limit: Option<UsageLimitState>,
    /// Set on a run that ended on purpose, so every surface can show it as stopped: a
    /// `stopped` run (#3747, a `FLOW_STOP:` script or a `stop` statement; the reason comes
    /// from the run's `error`), or a `failed` run whose deepest failed step is a legacy
    /// `conductor-stop:` line or a person's gate rejection (#3611; its status stays `failed`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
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

/// Time granularity for workflow analytics queries.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeGranularity {
    Daily,
    Weekly,
}

impl std::str::FromStr for TimeGranularity {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "daily" => Ok(TimeGranularity::Daily),
            "weekly" => Ok(TimeGranularity::Weekly),
            _ => Err(format!(
                "Invalid granularity: {s}. Must be 'daily' or 'weekly'"
            )),
        }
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

/// An enriched pending gate row used by the TUI repo detail pane (right workflow column).
#[derive(Debug, Clone)]
pub struct PendingGateRow {
    pub step: runkon_flow::types::WorkflowRunStep,
    pub workflow_name: String,
    pub target_label: Option<String>,
    /// Worktree branch (None for ephemeral PR runs).
    pub branch: Option<String>,
    /// Ticket source_id (e.g. "1151") from the linked ticket, if any.
    pub ticket_ref: Option<String>,
    /// Human-readable title extracted from `definition_snapshot`. Use `display_name()` for rendering.
    pub workflow_title: Option<String>,
}

impl PendingGateRow {
    /// Returns the human-readable display name for this gate's workflow.
    /// Uses `workflow_title` if present; falls back to `workflow_name`.
    pub fn display_name(&self) -> &str {
        self.workflow_title
            .as_deref()
            .unwrap_or(&self.workflow_name)
    }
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
        }
    }
}

/// Parameters for [`spawn_heartbeat_resume`].
///
/// Groups execution parameters (`run_id`, `config`, …) together with
/// notification-only parameters (`workflow_name`, `target_label`) so the
/// execution API surface does not expose notification concerns as positional
/// arguments.
pub struct SpawnHeartbeatResumeParams {
    pub run_id: String,
    /// Workflow name — used only in the stuck-run failure notification.
    pub workflow_name: String,
    /// Target label — used only in the stuck-run failure notification.
    pub target_label: Option<String>,
    pub config: crate::config::Config,
    pub conductor_bin_dir: Option<std::path::PathBuf>,
    pub db_path: Option<std::path::PathBuf>,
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
    /// Shutdown signal for graceful cancellation. `None` means the run cannot
    /// be aborted externally (e.g. auto-resume watchdog threads).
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
    /// Event sinks for run observability. Defaults to empty (no sinks).
    pub event_sinks: Vec<std::sync::Arc<dyn runkon_flow::events::EventSink>>,
    /// Database path. When `None`, falls back to `crate::config::db_path()`.
    pub db_path: Option<std::path::PathBuf>,
    /// Shutdown signal for graceful cancellation. `None` means the run cannot
    /// be aborted externally (e.g. auto-resume watchdog threads).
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

/// Per-workflow aggregate token usage, averaged across completed runs.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowTokenAggregate {
    pub workflow_name: String,
    pub avg_input: f64,
    pub avg_output: f64,
    pub avg_cache_read: f64,
    pub avg_cache_creation: f64,
    pub run_count: i64,
    /// Percentage of terminal runs (completed or failed) that completed successfully.
    /// Range: 0.0–100.0.
    pub success_rate: f64,
    /// Human-readable title extracted from any definition_snapshot for this workflow.
    pub workflow_title: Option<String>,
}

/// Token totals for a time-series trend row (daily or weekly bucket).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowTokenTrendRow {
    pub period: String,
    pub total_input: i64,
    pub total_output: i64,
    pub total_cache_read: i64,
    pub total_cache_creation: i64,
}

/// Per-step token averages across recent runs of the same workflow.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct StepTokenHeatmapRow {
    pub step_name: String,
    pub avg_input: f64,
    pub avg_output: f64,
    pub avg_cache_read: f64,
    pub run_count: i64,
}

/// Failure rate per time period for a specific workflow.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowFailureRateTrendRow {
    pub period: String,
    pub total_runs: i64,
    pub failed_runs: i64,
    /// Percentage of runs in this period that completed successfully. Range: 0.0–100.0.
    pub success_rate: f64,
}

/// Per-step failure statistics across recent terminal runs of a workflow.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct StepFailureHeatmapRow {
    pub step_name: String,
    pub total_executions: i64,
    pub failed_executions: i64,
    /// Percentage of executions that failed. Range: 0.0–100.0.
    pub failure_rate: f64,
    pub avg_retry_count: f64,
}

/// Per-step retry statistics across recent terminal runs of a workflow.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct StepRetryAnalyticsRow {
    pub step_name: String,
    pub total_executions: i64,
    pub executions_with_retries: i64,
    /// Percentage of executions that needed at least one retry. Range: 0.0–100.0.
    pub retry_rate: f64,
    /// Average retry count among executions that had at least one retry.
    pub avg_retry_count: f64,
    /// Percentage of retried executions that completed successfully. Range: 0.0–100.0.
    pub retry_success_rate: f64,
}

/// P50/P75/P95/P99 percentile distributions for duration, cost, and tokens.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowPercentiles {
    // Duration percentiles (milliseconds)
    pub p50_duration_ms: Option<f64>,
    pub p75_duration_ms: Option<f64>,
    pub p95_duration_ms: Option<f64>,
    pub p99_duration_ms: Option<f64>,
    // Cost percentiles (USD)
    pub p50_cost_usd: Option<f64>,
    pub p75_cost_usd: Option<f64>,
    pub p95_cost_usd: Option<f64>,
    pub p99_cost_usd: Option<f64>,
    // Total token percentiles (input + output)
    pub p50_total_tokens: Option<f64>,
    pub p75_total_tokens: Option<f64>,
    pub p95_total_tokens: Option<f64>,
    pub p99_total_tokens: Option<f64>,
    pub run_count: i64,
}

/// Spike detection baseline for a workflow: average cost and P75 duration over a rolling window.
#[derive(Debug, Clone)]
pub struct SpikeBaseline {
    pub avg_cost_usd: f64,
    pub p75_duration_ms: f64,
    pub run_count: i64,
}

/// Passive regression signal for a single workflow.
///
/// Compares a recent window (last N days) against a baseline window (prior M days)
/// across three signals: P75 duration, P75 cost, and failure rate.
/// Boolean regression flags are set in Rust after the query, using threshold constants.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRegressionSignal {
    pub workflow_name: String,
    pub workflow_title: Option<String>,
    pub recent_runs: i64,
    pub baseline_runs: i64,
    // Duration (ms) — P75
    pub recent_p75_duration_ms: Option<f64>,
    pub baseline_p75_duration_ms: Option<f64>,
    pub duration_change_pct: Option<f64>,
    // Cost (USD) — P75
    pub recent_p75_cost_usd: Option<f64>,
    pub baseline_p75_cost_usd: Option<f64>,
    pub cost_change_pct: Option<f64>,
    // Failure rate (0–100 %)
    pub recent_failure_rate: f64,
    pub baseline_failure_rate: f64,
    pub failure_rate_change_pp: f64,
    // Regression flags
    pub duration_regressed: bool,
    pub cost_regressed: bool,
    pub failure_rate_regressed: bool,
}

/// Per-gate-step aggregate analytics for a workflow (one row per step_name).
/// Approval is inferred from status: completed = approved, failed = rejected.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateAnalyticsRow {
    pub step_name: String,
    pub total_gate_hits: i64,
    pub approved_count: i64,
    pub rejected_count: i64,
    pub approval_rate: f64, // 0–100 %
    pub avg_wait_ms: Option<f64>,
    pub p50_wait_ms: Option<f64>,
    pub p95_wait_ms: Option<f64>,
    pub avg_feedback_length: Option<f64>, // proxy for feedback quality
}

/// Cross-workflow snapshot of all currently-waiting gate steps (one row per step).
/// Distinct from `PendingGateRow` which is TUI-enriched and repo-scoped.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingGateAnalyticsRow {
    pub step_id: String,
    pub step_name: String,
    pub gate_type: String,
    pub gate_prompt: Option<String>,
    pub workflow_name: String,
    pub workflow_run_id: String,
    pub started_at: String,
    pub wait_ms_so_far: i64,
}

/// Raw per-run metrics for histogram distribution (one row per completed run).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunMetricsRow {
    pub run_id: String,
    pub started_at: String,
    pub duration_ms: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub worktree_id: Option<String>,
    pub repo_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_granularity_from_str_success() {
        use std::str::FromStr;
        assert_eq!(
            TimeGranularity::from_str("daily"),
            Ok(TimeGranularity::Daily)
        );
        assert_eq!(
            TimeGranularity::from_str("weekly"),
            Ok(TimeGranularity::Weekly)
        );
    }

    #[test]
    fn time_granularity_from_str_error() {
        use std::str::FromStr;
        let result = TimeGranularity::from_str("monthly");
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            "Invalid granularity: monthly. Must be 'daily' or 'weekly'"
        );

        let result = TimeGranularity::from_str("invalid");
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            "Invalid granularity: invalid. Must be 'daily' or 'weekly'"
        );
    }
}
