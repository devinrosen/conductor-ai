use crate::error::Result;
use crate::workflow::types::{ConductorWorkflowRun, PendingGateRow, UsageLimitState};
use crate::workflow::{BlockedOn, WorkflowRun, WorkflowRunStep};

/// Execute a single SQL `UPDATE` and map the rusqlite error to [`crate::error::ConductorError`].
///
/// Used by sibling manager modules (`steps.rs`, `fan_out.rs`) so each call site
/// stays focused on its SQL string instead of repeating the
/// `conn.execute(sql, params)?; Ok(())` pattern.
pub(super) fn execute_sql(
    conn: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<()> {
    conn.execute(sql, params)?;
    Ok(())
}

/// Deserialize `json` as `T`, returning `T::default()` on missing or malformed input.
///
/// Logs a warning when deserialization fails so data-integrity issues are surfaced
/// rather than silently coerced to the default value.
pub(super) fn json_or_warn<T: serde::de::DeserializeOwned + Default>(
    json: Option<&str>,
    context: impl FnOnce() -> String,
) -> T {
    match json {
        None => T::default(),
        Some(s) => serde_json::from_str(s).unwrap_or_else(|e| {
            tracing::warn!("{}: {e}", context());
            T::default()
        }),
    }
}

pub(in crate::workflow) fn row_to_workflow_run(
    row: &rusqlite::Row,
) -> rusqlite::Result<WorkflowRun> {
    let id: String = row.get("id")?;
    let dry_run_int: i64 = row.get("dry_run")?;
    let inputs_json: Option<String> = row.get("inputs")?;
    let inputs: std::collections::HashMap<String, String> =
        json_or_warn(inputs_json.as_deref(), || {
            format!("Malformed inputs JSON in workflow run {id}")
        });
    let parent_workflow_run_id: Option<String> = row.get("parent_workflow_run_id")?;
    let iteration: i64 = row.get("iteration")?;
    let blocked_on_json: Option<String> = row.get("blocked_on")?;
    let blocked_on: Option<BlockedOn> = json_or_warn(blocked_on_json.as_deref(), || {
        format!("Malformed blocked_on JSON in workflow run {id}")
    });
    let total_input_tokens: Option<i64> = row.get("total_input_tokens")?;
    let total_output_tokens: Option<i64> = row.get("total_output_tokens")?;
    let total_cache_read_input_tokens: Option<i64> = row.get("total_cache_read_input_tokens")?;
    let total_cache_creation_input_tokens: Option<i64> =
        row.get("total_cache_creation_input_tokens")?;
    let total_turns: Option<i64> = row.get("total_turns")?;
    let total_cost_usd: Option<f64> = row.get("total_cost_usd")?;
    let total_duration_ms: Option<i64> = row.get("total_duration_ms")?;
    let model: Option<String> = row.get("model")?;
    let error: Option<String> = row.get("error")?;
    let dismissed_int: i64 = row.get("dismissed")?;
    let definition_snapshot: Option<String> = row.get("definition_snapshot")?;
    let workflow_title: Option<String> = row.get("workflow_title")?;
    let mut run = WorkflowRun {
        id,
        workflow_name: row.get("workflow_name")?,
        parent_run_id: row.get("parent_run_id")?,
        status: row.get("status")?,
        dry_run: dry_run_int != 0,
        trigger: row.get("trigger")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        result_summary: row.get("result_summary")?,
        error,
        definition_snapshot,
        inputs,
        parent_workflow_run_id,
        iteration,
        blocked_on,
        workflow_title,
        total_duration_ms,
        extensions: Default::default(),
        dismissed: dismissed_int != 0,
        owner_token: row.get("owner_token")?,
        lease_until: row.get("lease_until")?,
        generation: row.get("generation")?,
    };
    if total_input_tokens.is_some()
        || total_output_tokens.is_some()
        || total_cache_read_input_tokens.is_some()
        || total_cache_creation_input_tokens.is_some()
        || total_turns.is_some()
        || total_cost_usd.is_some()
        || model.is_some()
    {
        run.extensions.insert(crate::workflow::LlmRunMetrics {
            total_input_tokens,
            total_output_tokens,
            total_cache_read_input_tokens,
            total_cache_creation_input_tokens,
            total_turns,
            total_cost_usd,
            model,
        });
    }
    Ok(run)
}

/// Row mapper that builds a `ConductorWorkflowRun` by calling [`row_to_workflow_run`]
/// and then reading the five conductor-specific columns appended by `CONDUCTOR_RUN_EXTRA`.
pub(in crate::workflow) fn row_to_conductor_run(
    row: &rusqlite::Row,
) -> rusqlite::Result<ConductorWorkflowRun> {
    let run = row_to_workflow_run(row)?;
    let resume_after: Option<String> = row.get("resume_after")?;
    let usage_limit = match resume_after {
        Some(resume_after) => Some(UsageLimitState {
            resume_after,
            waiter_pid: row.get("resume_waiter_pid")?,
            auto_resumes: row.get("usage_limit_resumes")?,
        }),
        None => None,
    };
    Ok(ConductorWorkflowRun {
        run,
        usage_limit,
        stop_reason: None,
        worktree_id: row.get("worktree_id")?,
        ticket_id: row.get("ticket_id")?,
        repo_id: row.get("repo_id")?,
        target_label: row.get("target_label")?,
        default_bot_name: row.get("default_bot_name")?,
    })
}

pub(super) fn waiting_gate_step_row_mapper(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(WorkflowRunStep, String, Option<String>)> {
    let step = crate::workflow::helpers::backfill_gate_type(row_to_workflow_step(row)?);
    let workflow_name: String = row.get("workflow_name")?;
    let target_label: Option<String> = row.get("target_label")?;
    Ok((step, workflow_name, target_label))
}

pub(super) fn pending_gate_row_mapper(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingGateRow> {
    let step = crate::workflow::helpers::backfill_gate_type(row_to_workflow_step(row)?);
    let workflow_name: String = row.get("workflow_name")?;
    let target_label: Option<String> = row.get("target_label")?;
    let branch: Option<String> = row.get("branch")?;
    let ticket_ref: Option<String> = row.get("ticket_ref")?;
    let workflow_title: Option<String> = row.get("workflow_title")?;
    Ok(PendingGateRow {
        step,
        workflow_name,
        target_label,
        branch,
        ticket_ref,
        workflow_title,
    })
}

pub(in crate::workflow) fn row_to_workflow_step(
    row: &rusqlite::Row,
) -> rusqlite::Result<WorkflowRunStep> {
    let can_commit_int: i64 = row.get("can_commit")?;
    let condition_met_int: Option<i64> = row.get("condition_met")?;
    Ok(WorkflowRunStep {
        id: row.get("id")?,
        workflow_run_id: row.get("workflow_run_id")?,
        step_name: row.get("step_name")?,
        role: row.get("role")?,
        can_commit: can_commit_int != 0,
        condition_expr: row.get("condition_expr")?,
        status: row.get("status")?,
        child_run_id: row.get("child_run_id")?,
        position: row.get("position")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        result_text: row.get("result_text")?,
        condition_met: condition_met_int.map(|v| v != 0),
        iteration: row.get("iteration")?,
        parallel_group_id: row.get("parallel_group_id")?,
        context_out: row.get("context_out")?,
        markers_out: row.get("markers_out")?,
        retry_count: row.get("retry_count")?,
        gate_type: row.get("gate_type")?,
        gate_prompt: row.get("gate_prompt")?,
        gate_timeout: row.get("gate_timeout")?,
        gate_approved_by: row.get("gate_approved_by")?,
        gate_approved_at: row.get("gate_approved_at")?,
        gate_feedback: row.get("gate_feedback")?,
        structured_output: row.get("structured_output")?,
        output_file: row.get("output_file")?,
        gate_options: row.get("gate_options")?,
        gate_selections: row.get("gate_selections")?,
        fan_out_total: row.get::<_, Option<i64>>("fan_out_total")?,
        fan_out_completed: row.get::<_, Option<i64>>("fan_out_completed")?.unwrap_or(0),
        fan_out_failed: row.get::<_, Option<i64>>("fan_out_failed")?.unwrap_or(0),
        fan_out_skipped: row.get::<_, Option<i64>>("fan_out_skipped")?.unwrap_or(0),
        step_error: row.get::<_, Option<String>>("step_error")?,
    })
}
