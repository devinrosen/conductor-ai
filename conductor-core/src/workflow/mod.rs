//! Workflow engine: execute multi-step workflow definitions with conditional
//! branching, loops, parallel execution, gates, and actor/reviewer agent roles.
//!
//! Builds on top of the existing `AgentManager` and orchestrator infrastructure,
//! adding workflow-level tracking in `workflow_runs` / `workflow_run_steps`.

mod batch_validate;
pub(crate) mod engine_keys;
pub use runkon_flow::events::{EngineEvent, EngineEventData, EventSink};
pub use runkon_flow_executors::ChannelEventSink;
pub(crate) mod constants;
pub(crate) mod coordinator;
mod declared_reviewers;
pub mod diagram;
pub(crate) mod engine_error;
pub(crate) mod engine_store;
pub mod estimation;
pub mod event_command;
pub(crate) mod executors;
pub(crate) mod gate_refusal;
pub mod helpers;
pub mod review_acceptance;
pub mod review_report;
pub(crate) mod run_figures;
pub mod run_stats;
#[cfg(test)]
mod stats_snapshot;
pub use helpers::{format_waiting_on, gate_type_or_name, is_gate_step, is_waiting_gate};
pub(crate) mod item_provider;
pub(crate) mod manager;
pub(crate) mod output;
mod output_excerpt;
pub(crate) mod placeholder_scan;
// `pub(crate)` so binary crates (CLI, TUI, web) cannot construct
// `SqliteWorkflowPersistence` directly. They must use the higher-level
// wrappers in this module (e.g. `recover_stuck_steps_from_db`).
// Internal callers address the type via the full path
// `crate::workflow::persistence_sqlite::SqliteWorkflowPersistence`.
pub mod gate_types;
pub use gate_refusal::{GateRefusal, GateRefusalReason, OpenGate};
pub use gate_types::GateType;
pub(crate) mod persistence_sqlite;
pub(crate) mod prompt_builder;
pub(crate) mod reviewer_convention;
pub(crate) mod run_context;
pub(crate) mod runkon_bridge;
pub mod script_wait;
mod smoke;
pub(crate) mod stats_history;
mod step_attempts;
pub mod step_delay;
pub mod step_env;
pub(crate) mod step_log;
mod step_progress;
pub mod stuck_signs;
pub mod turn_limit;
pub(crate) mod types;
pub(crate) mod working_time;

// Re-export batch validation from the workflow layer (not DSL).
pub use batch_validate::{
    validate_template_sources, validate_workflows_batch, BatchValidationResult,
    BatchValidationWarning, WorkflowValidationEntry,
};

// Re-export all public types and functions to preserve existing import paths.
pub use constants::{STEP_ROLE_FOREACH, STEP_ROLE_WORKFLOW};
pub use runkon_flow::constants::FLOW_OUTPUT_INSTRUCTION;
/// Returns the list of variable keys that the workflow engine injects automatically
/// from run context (ticket and repo metadata, plus `workflow_run_id`).
///
/// Use this instead of importing `ENGINE_INJECTED_KEYS` directly.
pub fn injected_variable_keys() -> &'static [&'static str] {
    engine_keys::ENGINE_INJECTED_KEYS
}

pub use coordinator::{
    apply_workflow_input_defaults, check_required_workflow_inputs, create_pending_run,
    dismissed_run_refusal, drive_pending_run, execute_workflow_standalone, fill_ticket_id_input,
    final_run_refusal, missing_required_workflow_inputs, refuse_mismatched_ticket_input,
    refused_in_tree, refused_run_refusal, resolve_ticket_input, resume_run_in_pools,
    resume_workflow, resume_workflow_standalone, validate_resume_preconditions,
};
pub(crate) use coordinator::{engine_is_gone, ALREADY_RUNNING, RESTART_WITH_STEP};
pub use diagram::{
    draw as draw_diagram, draw_for_config as draw_diagram_for_config, DiagramFormat,
    DiagramOptions, DiagramSource,
};
pub use estimation::{
    CompletedRunTimeline, Confidence, Estimate, LiveEstimate, RunEstimate, StepEstimates,
    TimelineStep, WorkflowHistory,
};
pub use manager::definitions::{
    list_defs, list_defs_with_pipeline, load_def_by_name, load_def_by_name_with_pipeline,
    load_def_for_run, load_def_for_validation, validate_single,
};
pub use manager::failure_chain::{
    chain_or_empty, child_failure_chain, failed_call_step_chain, format_failure_cause,
    is_workflow_call_step, refusal_in, render_failure_tree, render_step_failure_tree,
    run_chain_if_failed, run_failure_cause, run_failure_chain, run_stop_reason, stop_reason_in,
    FailureLink, LEGACY_STOP_MARKER, REFUSED_PREFIX,
};
pub(crate) use manager::failure_chain::{run_errors, runs_stopped_by_a_rejection};
pub use manager::fan_out::{
    cancel_fan_out_items, get_existing_fan_out_item_ids, get_fan_out_items,
    get_fan_out_items_for_steps, insert_fan_out_item, insert_fan_out_item_with_context,
    refresh_fan_out_counters, reset_running_items_without_child_run, set_fan_out_total,
    skip_fan_out_items_by_item_ids, update_fan_out_item_running, update_fan_out_item_terminal,
};
pub use manager::gate_plan::{
    read_gate_plan, resolve_gate_plan_target, GatePlan, GatePlanTarget, GATE_PLAN_MAX_BYTES,
};
pub(crate) use manager::lifecycle::drop_usage_resume;
pub use manager::lifecycle::{
    cancel_run, claim_pending_run, create_workflow_run, create_workflow_run_at,
    create_workflow_run_with_targets, create_workflow_run_with_targets_at, dismiss_run,
    fail_workflow_run, fail_workflow_run_at, get_workflow_run_pipeline, is_ended_for_dismissal,
    mark_run_resuming, persist_workflow_metrics, record_followed_workflow_run_pipeline,
    set_dismissed, set_waiting_on, set_workflow_run_default_bot_name, set_workflow_run_inputs,
    set_workflow_run_iteration, set_workflow_run_pipeline, update_workflow_status,
    update_workflow_status_at, update_workflow_status_guarded, update_workflow_status_guarded_at,
    CancelOutcome, FailedRunWrite, RecordedPipeline,
};
pub use manager::place::{
    get_run_place, mark_script_places_since, set_outside_run_without_pool, set_run_place,
    takes_script_places, RunPlace, OUTSIDE_SCRIPT_PLACES_SINCE,
};
pub use manager::queries::{
    active_run_counts_by_repo, count_running_root_runs, effective_run_statuses,
    find_step_by_name_and_iteration, find_waiting_gate, find_waiting_gates_for_runs,
    get_active_chain_for_run, get_active_run_for_worktree, get_active_steps_for_runs,
    get_completed_run_timelines, get_current_step_attempts_for_runs, get_list_steps_for_runs,
    get_plan_estimates_for_runs, get_progress_steps_for_runs, get_step_by_id,
    get_step_summaries_and_attempts_for_runs, get_step_summaries_for_runs, get_steps_for_runs,
    get_workflow_run, get_workflow_run_ids_for_agent_runs, get_workflow_run_status,
    get_workflow_spike_baseline, get_workflow_spike_baseline_at, get_workflow_steps,
    is_run_cancelled, is_workflow_cancelled, list_active_non_worktree_workflow_runs,
    list_active_workflow_runs, list_active_workflow_runs_for_repo, list_all_waiting_gate_steps,
    list_all_workflow_runs, list_all_workflow_runs_filtered_paginated, list_child_workflow_runs,
    list_pending_usage_resumes, list_root_workflow_runs, list_runs_by_status, list_workflow_runs,
    list_workflow_runs_by_repo_id, list_workflow_runs_by_repo_id_filtered,
    list_workflow_runs_filtered, list_workflow_runs_filtered_paginated,
    list_workflow_runs_for_repo, list_workflow_runs_for_scope, list_workflow_runs_for_worktree,
    list_workflow_runs_page, list_workflow_runs_paginated, load_workflow_histories,
    load_workflow_history, plan_estimates_of_steps, resolve_run_context, run_list_slugs,
    ticket_search_text, HistoriesAndWaits, HistoryKey, ListSteps, RunListFlags, RunListSlugs,
    WorkflowRunListFilter,
};
pub(crate) use manager::queries::{
    approved_gate_root_runs, failed_root_runs_since, get_last_failed_steps,
    get_run_tree_unenriched, get_runs_with_ancestors, get_steps_by_ids,
    get_workflow_run_unenriched, get_workflow_runs_unenriched, queue_root_runs,
    recent_failed_root_runs, rejected_gate_feedback, RecentFailedRun,
};
pub use manager::recovery::{
    delete_orphaned_pending_steps, delete_run, detect_stale_workflow_runs, end_replaced_children,
    find_resumable_child_run, get_completed_step_keys, mark_interrupted_steps_failed, purge,
    purge_count, purge_runs, reap_finalization_stuck_workflow_runs, reap_orphaned_script_steps,
    reap_orphaned_workflow_runs, reap_stale_workflow_runs, recover_stuck_steps_from_db,
    replaced_on_resume_msg, run_workflow_maintenance, supersede_steps_from_position,
    superseded_from_step_msg, ReapedStaleRun, StaleWorkflowRun, INTERRUPTED_STEP_MSG,
    SUPERSEDED_ON_RESTART_MSG,
};
// These two are `pub(crate)` (internal-only), so they aren't
// part of the public re-export above. Re-export them at crate-internal visibility
// so internal callers (coordinator, etc.) can address them via the standard
// `crate::workflow::` path instead of reaching into `manager::recovery::`.
pub use manager::recovery::terminate_subprocesses;
pub(crate) use manager::recovery::{clear_recycled_pids, count_live_subprocess_steps};
pub use manager::steps::{
    active_step_exists, add_step_metrics_from_agent_run, approve_gate, get_gate_approval_state,
    insert_step, insert_step_running, mark_step_pending, mark_step_running, mark_step_terminal,
    predecessor_completed, reject_gate, set_step_gate_info, set_step_gate_options,
    set_step_output_file, set_step_parallel_group, set_step_subprocess_pid,
    supersede_waiting_gates, update_step_child_run_id, update_step_status, update_step_status_full,
};
#[cfg(test)]
pub(crate) use manager::wait::person_gates_in_tree;
#[cfg(test)]
pub(crate) use manager::wait::ANCESTORS_CTE;
pub use manager::wait::{
    classify_run, classify_run_at, format_wait_progress, format_wait_summary, gates_to_report,
    list_person_waiting_gates, open_gates, review_line, running_step_chain, wait_for_workflow_run,
    wait_for_workflow_run_with_progress, RunClass, RunningLink, WaitGateSummary, WaitOptions,
    WaitOutcome, WaitProgress, WaitStepSummary, WaitSummary,
};
pub(crate) use manager::wait::{
    person_gates_in_trees, person_gates_outside, waiting_gates_in_tree, waiting_gates_in_trees,
    AncestorRow, RunAncestry, TreeGate, ANCESTORS_SEEDED_CTE, DEFAULT_POLL_INTERVAL,
    DEFAULT_PROGRESS_INTERVAL, ROOTS_RUNS_CTE, ROOTS_TREE_CTE, RUN_TREE_CTE,
};
pub use output::{parse_flow_output, FlowOutput};
pub use output_excerpt::{
    flow_output_excerpt, is_output_parse_error, script_stderr_block, script_stderr_excerpt,
    step_gave_up_on_transient, step_has_output_error, step_output_error_excerpt,
    GH_RETRY_GAVE_UP_MARKER, STDERR_EXCERPT_LINES,
};
pub use review_report::{review_for_wait, BlockingFinding, WaitReview};
pub use run_figures::{load_run_waits, load_run_waits_or_none, waits_of};
pub use runkon_flow::traits::persistence::{
    FanOutItemStatus, FanOutItemUpdate, GateApprovalState, NewRun, NewStep, RunStatusWrite,
    StepUpdate, WorkflowPersistence,
};
pub use runkon_flow::types::FanOutItemRow;
pub use runkon_stats::Interval;
pub use script_wait::PersonScriptWait;
pub(crate) use smoke::{deepest_failed_step, find_failed_step};
pub use smoke::{
    failed_step_gave_up_on_transient, failed_step_message, smoke_run_workflow, SmokeOutcome,
    SmokeResult, SmokeStop, SmokeStopKind, SmokeStopPoint, UnresolvedEnvInput, SMOKE_REASON_PREFIX,
};
pub use step_attempts::{
    compute_step_attempts, run_definition_snapshot, step_attempts_for_run,
    step_attempts_for_run_or_empty, step_attempts_for_steps, step_attempts_from_snapshot,
    step_attempts_or_empty, AttemptKind, RetryAttempt, StepAttempt,
};
pub use step_delay::{
    running_scripts, DelayLevel, LimitSource, RunningStep, StepDelay, StepLimit, StepLimits,
};
pub use step_log::{
    render_step_log, resolve_step_log_target, running_step_progress, StepLogMode, StepLogSource,
    StepLogTarget,
};
pub(crate) use step_progress::progress_line_with_clock;
pub use step_progress::{
    progress_text, script_progress, script_progress_line, script_wait_message, script_wait_text,
    step_script_wait_text, ScriptProgress,
};
pub use types::FailedOrStopped;
pub use types::UsageAdmission;
pub use types::{
    resolve_conductor_bin_dir, serialize_listed_conductor_run, ActiveWorkflowCounts,
    AgentRunMetrics, ApiListedWorkflowRun, ApiWorkflowRun, BlockedOn, ConductorWorkflowRun,
    ListedConductorWorkflowRun, PendingRunStart, RunFigures, RunIdSlot, RunPullRequest, RunRefusal,
    RunReplacement, RunWaitsSoFar, SpikeBaseline, UsageLimitState, WorkflowExecInput,
    WorkflowExecStandalone, WorkflowResumeInput, WorkflowResumeStandalone, WorkflowRunContext,
    WorkflowRunStepWithMetrics, LISTED_INPUT_MAX_CHARS,
};

// Re-export DSL types and helpers that downstream crates (conductor-server,
// conductor-cli, etc.) import through `conductor_core::workflow`.
pub use runkon_flow::dsl::{
    collect_agent_names, collect_workflow_refs, detect_workflow_cycles, parse_workflow_str,
    resolve_script_path, validate_workflow_semantics, AgentRef, AlwaysNode, CallNode,
    CallWorkflowNode, Condition, DoNode, DoWhileNode, GateKind, GateNode, IfNode, InputDecl,
    InputType, OnChildStop, OnFail, OnMaxIter, ParallelNode, StopNode, UnlessNode,
    ValidationContext, ValidationError, ValidationReport, WhileNode, WorkflowDef, WorkflowNode,
    WorkflowTrigger, WorkflowWarning, LOOP_OVER_BUDGET_MARKER, MAX_WORKFLOW_DEPTH,
};

// Re-export unified runkon-flow types so downstream crates can import them from
// `conductor_core::workflow` as before.
pub use runkon_flow::extensions::LlmRunMetrics;
pub use runkon_flow::status::{WorkflowRunStatus, WorkflowStepStatus};
pub use runkon_flow::types::{
    extract_workflow_title, ContextEntry, GateWait, PoolKey, ScriptWait, StepProgress, StepResult,
    WaitingOn, WorkflowExecConfig, WorkflowResult, WorkflowRun, WorkflowRunStep,
    WorkflowStepSummary,
};

use crate::agent_config::AgentSpec;

/// Why a run stopped on purpose (#3747): the reason in the `RunStopCause` runkon puts in
/// the result of a run that ended `stopped`. `None` for any other result.
pub fn result_stop_reason(result: &WorkflowResult) -> Option<String> {
    result
        .extensions
        .get::<runkon_flow::RunStopCause>()
        .map(|c| c.reason.clone())
}

/// What a run that didn't end but waits for a place in a pool, or was paused (#3911), does, to
/// follow "the workflow". `None` for a run that ended. Check it before `all_succeeded`, which is
/// false for such a run.
pub fn result_wait(result: &WorkflowResult) -> Option<String> {
    let wait = result.suspended.as_ref()?;
    Some(match &wait.kind {
        runkon_flow::types::SuspensionKind::Pool { pool } => format!(
            "waits for a place in the pool {pool} for the step {}, and goes on by itself once \
             it has one",
            wait.step
        ),
        runkon_flow::types::SuspensionKind::Paused { by, reason } => format!(
            "is paused before the step {} by {by}{}, and goes on when it is resumed \
             (`conductor workflow resume {}`)",
            wait.step,
            reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default(),
            result.workflow_run_id
        ),
    })
}

/// Convert a DSL `AgentRef` to the `agent_config` layer's `AgentSpec`.
///
/// This is the boundary where the workflow DSL concern (`AgentRef`) maps to
/// the resolution concern (`AgentSpec`).
impl From<&AgentRef> for AgentSpec {
    fn from(r: &AgentRef) -> Self {
        match r {
            AgentRef::Name(s) => AgentSpec::Name(s.clone()),
            AgentRef::Path(s) => AgentSpec::Path(s.clone()),
        }
    }
}

#[cfg(test)]
mod tests;
