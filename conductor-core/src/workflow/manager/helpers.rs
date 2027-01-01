use crate::error::Result;
use crate::workflow::types::{ConductorWorkflowRun, RunFigures, UsageLimitState};
use crate::workflow::{WaitingOn, WorkflowRun, WorkflowRunStep};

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

/// A run's stored `blocked_on` value: runkon's `WaitingOn` shape, or the `BlockedOn` shape
/// runkon 0.15 and conductor 0.33 wrote, which reads as a `Person` or `Automatic` wait
/// (`WaitingOn::from_stored_json`). An old value has no run id or start time, so it takes the
/// run's own. A malformed value is logged and read as no wait.
pub(in crate::workflow) fn read_waiting_on(
    json: Option<&str>,
    run_id: &str,
    started_at: &str,
) -> Option<WaitingOn> {
    let mut waiting_on = match WaitingOn::from_stored_json(json?) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!("Malformed blocked_on JSON in workflow run {run_id}: {e}");
            return None;
        }
    };
    let (id, since) = match &mut waiting_on {
        WaitingOn::Person(w) | WaitingOn::Automatic(w) => (&mut w.run_id, &mut w.since),
        WaitingOn::Resource { run_id, since, .. } | WaitingOn::Paused { run_id, since, .. } => {
            (run_id, since)
        }
    };
    if id.is_empty() {
        *id = run_id.to_string();
    }
    if since.is_empty() {
        *since = started_at.to_string();
    }
    Some(waiting_on)
}

/// The pause asked for a run's tree, from the columns of runkon-flow's schema 10 (migration
/// 115): a request when `pause_requested_by` is set. A statement that doesn't select the columns
/// reads as no request.
fn read_pause(row: &rusqlite::Row) -> rusqlite::Result<Option<runkon_flow::types::PauseRequest>> {
    if row.as_ref().column_index("pause_requested_by").is_err() {
        return Ok(None);
    }
    let Some(by) = row.get::<_, Option<String>>("pause_requested_by")? else {
        return Ok(None);
    };
    Ok(Some(runkon_flow::types::PauseRequest {
        by,
        reason: row.get("pause_reason")?,
        requested_at: row
            .get::<_, Option<String>>("pause_requested_at")?
            .unwrap_or_default(),
    }))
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
    let started_at: String = row.get("started_at")?;
    let blocked_on_json: Option<String> = row.get("blocked_on")?;
    let waiting_on = read_waiting_on(blocked_on_json.as_deref(), &id, &started_at);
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
    let pause = read_pause(row)?;
    let mut run = WorkflowRun {
        id,
        workflow_name: row.get("workflow_name")?,
        parent_run_id: row.get("parent_run_id")?,
        status: row.get("status")?,
        dry_run: dry_run_int != 0,
        trigger: row.get("trigger")?,
        started_at,
        ended_at: row.get("ended_at")?,
        result_summary: row.get("result_summary")?,
        error,
        definition_snapshot,
        inputs,
        parent_workflow_run_id,
        iteration,
        waiting_on,
        workflow_title,
        total_duration_ms,
        extensions: Default::default(),
        dismissed: dismissed_int != 0,
        pause,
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
/// and then reading the conductor-specific columns appended by `CONDUCTOR_RUN_EXTRA`.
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
    // Figures from before a resume don't describe the run any more (see `run_figures`).
    let figures_ended_at: Option<String> = row.get("figures_ended_at")?;
    let figures = if run.status.is_terminal()
        && figures_ended_at.is_some()
        && figures_ended_at == run.ended_at
    {
        RunFigures {
            total_cost_usd: row.get("tree_cost_usd")?,
            active_duration_ms: row.get("active_duration_ms")?,
            cost_percentile: row.get("cost_percentile")?,
            duration_percentile: row.get("duration_percentile")?,
        }
    } else {
        RunFigures::default()
    };
    Ok(ConductorWorkflowRun {
        run,
        figures,
        releases_milestone: None,
        pull_request: None,
        replaced_by: None,
        waits_so_far: Default::default(),
        usage_limit,
        stop_reason: None,
        refused: None,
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
        progress: parse_step_progress(
            row.get::<_, Option<String>>("progress")?.as_deref(),
            &row.get::<_, String>("id")?,
        ),
        progress_at: row.get("progress_at")?,
        last_output_at: row.get("last_output_at")?,
        script_file: row.get("script_file")?,
        script_layer: row.get("script_layer")?,
        failure_cause: parse_failure_cause(
            row.get::<_, Option<String>>("failure_cause")?.as_deref(),
            &row.get::<_, String>("id")?,
        ),
        script_wait: parse_script_wait(
            row.get::<_, Option<String>>("script_wait")?.as_deref(),
            &row.get::<_, String>("id")?,
        ),
    })
}

/// The stored `failure_cause` of step `step_id`, as runkon's store reads it: a value that doesn't
/// parse, or a cause this build doesn't know, is logged and reads as none.
fn parse_failure_cause(
    json: Option<&str>,
    step_id: &str,
) -> Option<runkon_flow::types::StepFailureCause> {
    let json = json?;
    let cause = runkon_flow::types::StepFailureCause::from_json(json);
    if cause.is_none() {
        tracing::warn!("Unreadable failure_cause JSON in step {step_id}: {json}");
    }
    cause
}

/// The stored `script_wait` of step `step_id`, as runkon's store reads it: a value that doesn't
/// parse, or a kind this build doesn't know, is logged and reads as none.
pub(in crate::workflow) fn parse_script_wait(
    json: Option<&str>,
    step_id: &str,
) -> Option<runkon_flow::types::ScriptWait> {
    let json = json?;
    let wait = runkon_flow::types::ScriptWait::from_json(json);
    if wait.is_none() {
        tracing::warn!("Unreadable script_wait JSON in step {step_id}: {json}");
    }
    wait
}

/// The stored `progress` of step `step_id`, as runkon's store reads it: a value that doesn't parse is
/// logged and reads as none, since progress is for display only and must never fail a read.
pub(in crate::workflow) fn parse_step_progress(
    json: Option<&str>,
    step_id: &str,
) -> Option<runkon_flow::types::StepProgress> {
    serde_json::from_str(json?)
        .map_err(|e| tracing::warn!("Malformed progress JSON in step {step_id}: {e}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{insert_test_wf_run, setup_db};
    use crate::workflow::{BlockedOn, GateKind, GateWait};

    const LEGACY_REVIEW: &str =
        r#"{"type":"human_review","gate_name":"plan-review","prompt":"p","options":[]}"#;

    /// A `blocked_on` value stored before runkon 0.16 (conductor 0.33 and earlier wrote the
    /// `BlockedOn` shape) still loads, as a `Person` wait with the run's own id and start time,
    /// and `/api` shows it as it was stored (#3982).
    #[test]
    fn an_old_shape_blocked_on_still_loads_and_shows_as_stored() {
        let conn = setup_db();
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?1 WHERE id = 'run1'",
            [LEGACY_REVIEW],
        )
        .unwrap();
        let run = crate::workflow::get_workflow_run(&conn, "run1")
            .unwrap()
            .unwrap();
        assert_eq!(
            run.waiting_on,
            Some(WaitingOn::Person(GateWait {
                run_id: "run1".into(),
                step_id: None,
                gate_name: "plan-review".into(),
                kind: GateKind::HumanReview,
                prompt: Some("p".into()),
                options: vec![],
                approvals_needed: None,
                since: "2026-01-01T00:00:00Z".into(),
            }))
        );

        let api = serde_json::to_value(&run).unwrap();
        let stored: serde_json::Value = serde_json::from_str(LEGACY_REVIEW).unwrap();
        assert_eq!(api["blocked_on"], stored);
        assert!(api.get("waiting_on").is_none(), "{api}");
        assert_eq!(api["id"], "run1");
        assert_eq!(api["status"], "waiting");
    }

    /// What a conductor 0.33.x binary sharing the database does with a `blocked_on` value a
    /// 0.34 run stored: 0.33's row mapper reads the column as `Option<BlockedOn>` with
    /// `json_or_warn`, the new `WaitingOn` shape doesn't parse as `BlockedOn`, and so it logs
    /// `Malformed blocked_on JSON` and shows the run with no `blocked_on` (`null` in `/api`).
    /// It doesn't fail: its waits and gates come from the gate step rows, so they still show.
    /// For the 0.34.0 upgrade note: upgrade every binary together.
    #[test]
    fn a_new_shape_value_reads_as_no_blocked_on_in_0_33() {
        let new_shape = serde_json::to_string(&WaitingOn::Person(GateWait {
            run_id: "run1".into(),
            step_id: None,
            gate_name: "plan-review".into(),
            kind: GateKind::HumanReview,
            prompt: Some("p".into()),
            options: vec![],
            approvals_needed: None,
            since: "2026-01-01T00:00:00Z".into(),
        }))
        .unwrap();
        // `BlockedOn` is 0.33's type, kept byte for byte.
        assert!(serde_json::from_str::<BlockedOn>(&new_shape).is_err());
        let read: Option<BlockedOn> = json_or_warn(Some(&new_shape), || "0.33.x".into());
        assert_eq!(read, None);
        // An old value still reads the same way in 0.33.
        let old: Option<BlockedOn> = json_or_warn(Some(LEGACY_REVIEW), || "0.33.x".into());
        assert!(matches!(old, Some(BlockedOn::HumanReview { .. })));
    }

    #[test]
    fn read_waiting_on_keeps_a_new_values_own_run_and_time() {
        let json = r#"{"type":"person","run_id":"child","gate_name":"g","kind":"human_approval","prompt":null,"options":[],"approvals_needed":null,"since":"2026-02-02T00:00:00Z"}"#;
        let wait = read_waiting_on(Some(json), "parent", "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(wait.run_id(), "child");
        assert_eq!(wait.since(), "2026-02-02T00:00:00Z");
        assert_eq!(
            read_waiting_on(Some("{\"type\":\"stale\"}"), "r", "t"),
            None
        );
        assert_eq!(read_waiting_on(None, "r", "t"), None);
    }
}
