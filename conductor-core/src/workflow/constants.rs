pub(super) use runkon_flow::constants::{RUN_COLUMNS, STEP_COLUMNS};

/// LLM metric columns kept on `workflow_runs` per D2 (runkon 0.6.0-alpha extracted these
/// from `WorkflowRun` into `Extensions`, but conductor keeps the DB columns for SQL-level
/// reporting). Must be appended to every SELECT that feeds `row_to_workflow_run`.
pub(super) const CONDUCTOR_METRICS_COLUMNS: &str =
    ", total_input_tokens, total_output_tokens, total_cache_read_input_tokens, \
     total_cache_creation_input_tokens, total_turns, total_cost_usd, model";

/// Conductor-specific extra columns on `workflow_runs` that are not part of the
/// harness-neutral `RUN_COLUMNS`. Appended to `RUN_COLUMNS` when conductor-core
/// queries need to populate `ConductorWorkflowRun`.
pub(super) const CONDUCTOR_RUN_EXTRA: &str =
    ", worktree_id, ticket_id, repo_id, target_label, default_bot_name, \
     resume_after, resume_waiter_pid, usage_limit_resumes";
pub use runkon_flow::constants::{STEP_ROLE_FOREACH, STEP_ROLE_WORKFLOW};

/// Minimum number of recent runs required to emit a regression signal.
pub const REGRESSION_MIN_RECENT_RUNS: i64 = 5;
/// Flag duration regression if P75 increased by more than this percentage.
pub const REGRESSION_DURATION_THRESHOLD_PCT: f64 = 25.0;
/// Flag cost regression if P75 increased by more than this percentage.
pub const REGRESSION_COST_THRESHOLD_PCT: f64 = 20.0;
/// Flag failure-rate regression if failure rate increased by more than this many percentage points.
pub const REGRESSION_FAILURE_RATE_THRESHOLD_PP: f64 = 5.0;

/// Table-prefixed variant of `STEP_COLUMNS` for JOIN queries where `s` aliases `workflow_run_steps`.
/// Use this when selecting step columns alongside columns from other tables to avoid ambiguity.
/// Derived from `STEP_COLUMNS` at first access to avoid duplication.
pub(super) static STEP_COLUMNS_WITH_PREFIX: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::db::prefix_columns(STEP_COLUMNS, "s."));

/// SQL list of the run statuses that count as ended for run statistics: a `stopped` run
/// ended on purpose, so it is counted, never as a failure. `cancelled` is left out on
/// purpose (the run did not finish its work). Interpolate inside `IN ( … )`.
pub const ENDED_RUN_STATUSES_SQL: &str = "'completed', 'failed', 'stopped'";

/// SQL list of every terminal run status. Interpolate inside `IN ( … )` / `NOT IN ( … )`.
pub const TERMINAL_RUN_STATUSES_SQL: &str = "'completed', 'failed', 'cancelled', 'stopped'";

/// SQL list of the statuses of a run or step that ended badly or on purpose.
/// Interpolate inside `IN ( … )`.
pub const FAILED_OR_STOPPED_SQL: &str = "'failed', 'stopped'";

/// SQL list of the step statuses that mark a run as having a failing step.
/// Interpolate inside `IN ( … )`.
pub const FAILING_STEP_STATUSES_SQL: &str = "'failed', 'timed_out', 'stopped'";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_step_columns_with_prefix_derivation() {
        assert_eq!(
            STEP_COLUMNS_WITH_PREFIX.as_str(),
            "s.id, s.workflow_run_id, s.step_name, s.role, s.can_commit, s.condition_expr, s.status, \
             s.child_run_id, s.position, s.started_at, s.ended_at, s.result_text, s.condition_met, \
             s.iteration, s.parallel_group_id, s.context_out, s.markers_out, s.retry_count, \
             s.gate_type, s.gate_prompt, s.gate_timeout, s.gate_approved_by, s.gate_approved_at, \
             s.gate_feedback, s.structured_output, s.output_file, s.gate_options, s.gate_selections, \
             s.fan_out_total, s.fan_out_completed, s.fan_out_failed, s.fan_out_skipped, s.step_error"
        );

        let cols: Vec<&str> = STEP_COLUMNS_WITH_PREFIX.split(", ").collect();

        // Verify column count parity.
        assert_eq!(STEP_COLUMNS.split(',').count(), cols.len());

        // Spot-check every entry is prefixed with "s.".
        for col in &cols {
            assert!(col.starts_with("s."), "column {col:?} missing 's.' prefix");
        }

        // Spot-check first and last known columns.
        assert_eq!(cols.first().copied(), Some("s.id"));
        assert_eq!(cols.last().copied(), Some("s.step_error"));
    }
}
