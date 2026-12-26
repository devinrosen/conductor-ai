use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use crate::agent::status::AgentRunStatus;
use crate::db::{open_database, query_collect, sql_placeholders, with_savepoint};
use crate::error::Result;

use super::helpers::row_to_workflow_run;
use super::lease::ExpiredLeases;

use crate::workflow::constants::{
    CONDUCTOR_METRICS_COLUMNS, FAILED_OR_STOPPED_SQL, FAILING_STEP_STATUSES_SQL, RUN_COLUMNS,
};
use crate::workflow::persistence_sqlite::SqliteWorkflowPersistence;
use crate::workflow::types::StepKey;
use crate::workflow::WorkflowRun;
use crate::workflow::{WorkflowRunStatus, WorkflowRunStep, WorkflowStepStatus};

/// `result_summary` of a run cancelled because its engine died at a gate.
const ORPHANED_AT_GATE_MSG: &str =
    "Orphaned: executor died while waiting for gate \u{2014} run was automatically cancelled";

/// A workflow run whose active step has been running longer than the
/// configured threshold without progress.
#[derive(Debug, Clone)]
pub struct StaleWorkflowRun {
    pub run_id: String,
    pub workflow_name: String,
    pub target_label: Option<String>,
    pub step_name: String,
    /// How many minutes the step has been running.
    pub running_minutes: i64,
    /// The workflow_run_steps row ID (needed to mark the step as failed).
    pub step_id: String,
    /// The child agent_run ID for this step (if any).
    pub child_run_id: Option<String>,
    /// The subprocess PID for the child agent run (if any).
    pub subprocess_pid: Option<i64>,
}

/// Result of reaping a stale workflow run whose agent process is confirmed dead.
#[derive(Debug, Clone)]
pub struct ReapedStaleRun {
    pub run_id: String,
    pub workflow_name: String,
    pub target_label: Option<String>,
    pub step_name: String,
    pub running_minutes: i64,
}

pub fn reap_orphaned_script_steps(conn: &Connection) -> Result<usize> {
    // Query script steps that are stuck in 'running' and have a subprocess_pid.
    // child_run_id IS NULL discriminates script steps from agent steps.
    let candidates: Vec<(String, i64, Option<String>)> = query_collect(
        conn,
        "SELECT id, subprocess_pid, started_at \
             FROM workflow_run_steps \
             WHERE status = 'running' \
               AND child_run_id IS NULL \
               AND subprocess_pid IS NOT NULL",
        [],
        |row| {
            Ok((
                row.get("id")?,
                row.get("subprocess_pid")?,
                row.get("started_at")?,
            ))
        },
    )?;

    if candidates.is_empty() {
        return Ok(0);
    }

    let mut reaped = 0usize;

    for (step_id, raw_pid, started_at) in candidates {
        let pid = raw_pid as u32;

        #[cfg(unix)]
        {
            if crate::process_utils::pid_is_alive(pid) {
                // PID is alive — check for OS PID reuse using the process start
                // time recorded at spawn vs. the OS-reported start time now.
                let recycled = started_at
                    .as_deref()
                    .is_some_and(|at| crate::process_utils::pid_was_recycled(pid, at));
                if !recycled {
                    // Process is genuinely still running — leave it alone.
                    continue;
                }
                tracing::warn!(
                    step_id = %step_id,
                    pid,
                    "reap_orphaned_script_steps: PID recycled — original script process is gone"
                );
                fail_step_with_message(
                    conn,
                    &step_id,
                    "subprocess PID recycled — original script process is gone",
                )?;
                reaped += 1;
                continue;
            }

            tracing::warn!(
                step_id = %step_id,
                pid,
                "reap_orphaned_script_steps: subprocess lost — script process exited while conductor was not running"
            );
            fail_step_with_message(
                conn,
                &step_id,
                "subprocess lost — script process exited while conductor was not running",
            )?;
            reaped += 1;
        }

        // On non-Unix platforms (Windows) we cannot check liveness via kill(0).
        // Skip the step to avoid false-positive reaping.
        #[cfg(not(unix))]
        let _ = (step_id, pid, started_at);
    }

    if reaped > 0 {
        tracing::info!("reap_orphaned_script_steps: reaped {reaped} orphaned script step(s)");
    }

    Ok(reaped)
}

fn fail_step_with_message(conn: &Connection, step_id: &str, error_message: &str) -> Result<()> {
    super::steps::update_step_status(
        conn,
        step_id,
        WorkflowStepStatus::Failed,
        None,
        Some(error_message),
        None,
        None,
        None,
    )
}

/// Recover steps that are still `running` but whose child agent run has reached
/// a terminal state. Conductor-domain operation: reads via `conn` and writes
/// via `persistence`'s inherent `bulk_recover_steps` method (NOT a trait
/// method — see #2853 disambiguation).
///
/// `pub(crate)` — the only external entry point is `recover_stuck_steps_from_db`,
/// which opens its own write connection internally. Keeping this function
/// crate-private prevents binary crates that take `runkon-flow` as a direct
/// dependency from constructing `SqliteWorkflowPersistence` themselves and
/// bypassing the wrapper, which would undo the layer-boundary enforcement that
/// `pub(crate) mod persistence_sqlite` provides.
pub(crate) fn recover_stuck_steps(
    conn: &Connection,
    persistence: &SqliteWorkflowPersistence,
) -> Result<usize> {
    // Step 1: fetch running workflow steps that have a child_run_id.
    let running_steps: Vec<(String, String)> = query_collect(
        conn,
        "SELECT id, child_run_id FROM workflow_run_steps \
             WHERE status = 'running' AND child_run_id IS NOT NULL",
        [],
        |row| Ok((row.get("id")?, row.get("child_run_id")?)),
    )?;

    if running_steps.is_empty() {
        return Ok(0);
    }

    // Step 2: batch-fetch the agent runs via AgentManager.
    let agent_mgr = crate::agent::AgentManager::new(conn);
    let child_ids: Vec<&str> = running_steps.iter().map(|(_, id)| id.as_str()).collect();
    let child_runs = agent_mgr.get_runs_by_ids(&child_ids)?;

    // Filter in Rust to those with terminal statuses.
    let stuck: Vec<(String, WorkflowStepStatus, Option<String>)> = running_steps
        .into_iter()
        .filter_map(|(step_id, child_run_id)| {
            let Some(run) = child_runs.get(&child_run_id) else {
                tracing::warn!(
                    step_id = %step_id,
                    child_run_id = %child_run_id,
                    "recover_stuck_steps: running step references a child_run_id not found \
                     in agent_runs — the agent run may have been purged; \
                     step will remain in 'running' status"
                );
                return None;
            };
            let step_status = match run.status {
                AgentRunStatus::Completed => WorkflowStepStatus::Completed,
                AgentRunStatus::Failed | AgentRunStatus::Cancelled => WorkflowStepStatus::Failed,
                _ => return None,
            };
            Some((step_id, step_status, run.result_text.clone()))
        })
        .collect();

    let ended_at = chrono::Utc::now().to_rfc3339();
    let n = stuck.len();
    persistence
        .bulk_recover_steps(&stuck, &ended_at)
        .map_err(|e| {
            crate::error::ConductorError::Workflow(format!(
                "recover_stuck_steps: bulk_recover_steps for {n} stuck step(s) failed: {e}"
            ))
        })?;
    Ok(n)
}

/// Open a write connection from `db_path`, construct the SQLite persistence,
/// and run `recover_stuck_steps`. Use this from binary crates (TUI, web)
/// instead of constructing `SqliteWorkflowPersistence` directly.
///
/// The TUI background poll uses a separate write connection from the read
/// `conn` to avoid mutex contention inside `SqliteWorkflowPersistence`.
pub fn recover_stuck_steps_from_db(read_conn: &Connection, db_path: &Path) -> Result<usize> {
    let write_conn = open_database(db_path)?;
    // conductor owns the workflow tables and their migrations (runkon#131), so it uses the
    // unchecked constructor and never calls `SchemaStore::migrate` or `open_checked`.
    let persistence =
        SqliteWorkflowPersistence::from_shared_connection(Arc::new(Mutex::new(write_conn)));
    recover_stuck_steps(read_conn, &persistence)
}

/// Has the gate `step` of `run_id` waited for its whole timeout, by the wall clock? A timeout or
/// start time that can't be read is logged and never ends the wait.
///
/// A `NULL` `gate_timeout` is a gate with no time limit (`timeout = none` on a human gate,
/// runkon 0.17): it is never up, and nothing is logged for it.
fn gate_time_is_up(
    run_id: &str,
    step: &crate::workflow::WorkflowRunStep,
    now: DateTime<Utc>,
) -> bool {
    let timeout_secs = step.gate_timeout.as_deref().and_then(|s| {
        let result = crate::workflow::helpers::parse_gate_timeout_secs(s);
        if result.is_none() {
            tracing::warn!(
                run_id = %run_id,
                gate_timeout = %s,
                "gate_timeout value could not be parsed — timeout will not be enforced"
            );
        }
        result
    });
    let started_at =
        step.started_at
            .as_deref()
            .and_then(|s| match DateTime::parse_from_rfc3339(s) {
                Ok(dt) => Some(dt.with_timezone(&Utc)),
                Err(_) => {
                    tracing::warn!(
                        run_id = %run_id,
                        started_at = %s,
                        "gate step started_at could not be parsed — timeout will not be enforced"
                    );
                    None
                }
            });
    match (timeout_secs, started_at) {
        (Some(secs), Some(start)) => (now - start).num_seconds() >= secs,
        _ => false,
    }
}

/// Cancel root runs left `waiting` at a gate by an executor that died.
///
/// Since runkon 0.11 the engine sets a run `waiting` while it polls a gate. A run an
/// engine owns is never cancelled here: a live engine owns its gate timeout, including
/// `on_timeout = continue`, and the queue runner resumes the run of a dead one. Nor is a
/// run that waits for a pool place ([`ExpiredLeases::reapable_sql`]). For any other
/// waiting run, a dead parent agent run or an elapsed gate timeout marks it orphaned.
///
/// Right after the machine wakes from sleep every lease looks expired until the
/// engine's refresh thread runs, so an expired lease counts only once the machine
/// has been awake for the confirmation window ([`ExpiredLeases`], #3551).
pub fn reap_orphaned_workflow_runs(conn: &Connection) -> Result<usize> {
    reap_orphaned_workflow_runs_gated(conn, ExpiredLeases::from_system())
}

/// [`reap_orphaned_workflow_runs`] with an explicit wake gate.
pub(crate) fn reap_orphaned_workflow_runs_gated(
    conn: &Connection,
    leases: ExpiredLeases,
) -> Result<usize> {
    // Query root runs in 'waiting' status that no engine owns.
    let waiting_runs: Vec<(String, String)> = query_collect(
        conn,
        &format!(
            "SELECT id, parent_run_id FROM workflow_runs \
             WHERE status = 'waiting' AND parent_workflow_run_id IS NULL \
               AND {}",
            leases.reapable_sql("workflow_runs")
        ),
        [],
        |row| Ok((row.get("id")?, row.get("parent_run_id")?)),
    )?;

    if waiting_runs.is_empty() {
        return Ok(0);
    }

    // Batch-fetch all parent agent runs via AgentManager to avoid N+1 lookups.
    let agent_mgr = crate::agent::AgentManager::new(conn);
    let id_refs: Vec<&str> = waiting_runs.iter().map(|(_, id)| id.as_str()).collect();
    let parent_runs = agent_mgr.get_runs_by_ids(&id_refs)?;

    // Batch-fetch the active waiting gate step for each run to avoid N+1 queries.
    let run_id_refs: Vec<&str> = waiting_runs.iter().map(|(id, _)| id.as_str()).collect();
    let gate_steps = super::queries::find_waiting_gates_for_runs(conn, &run_id_refs)?;

    let mut reaped = 0usize;
    let now = Utc::now();

    for (run_id, parent_run_id) in waiting_runs {
        // A missing parent (None) is also treated as dead — if the agent run
        // has been purged from the DB its executor is certainly gone.
        let dead_parent = !parent_runs
            .get(&parent_run_id)
            .is_some_and(|r| r.is_active());

        // Check if the active gate step's timeout has elapsed.
        let gate_step = gate_steps.get(&run_id);
        let gate_timed_out = gate_step.is_some_and(|step| gate_time_is_up(&run_id, step, now));

        if !dead_parent && !gate_timed_out {
            continue;
        }

        time_out_and_cancel(conn, &run_id, gate_step)?;
        tracing::info!(run_id = %run_id, "Reaped orphaned workflow run");
        reaped += 1;
    }

    Ok(reaped)
}

/// End a run orphaned at a gate: its waiting `gate` step, if it has one, timed out, and the run
/// is cancelled.
fn time_out_and_cancel(
    conn: &Connection,
    run_id: &str,
    gate: Option<&WorkflowRunStep>,
) -> Result<()> {
    if let Some(step) = gate {
        super::steps::update_step_status(
            conn,
            &step.id,
            WorkflowStepStatus::TimedOut,
            None,
            None,
            None,
            None,
            None,
        )?;
    }
    super::lifecycle::update_workflow_status(
        conn,
        run_id,
        WorkflowRunStatus::Cancelled,
        Some(ORPHANED_AT_GATE_MSG),
        None,
    )
}

pub fn detect_stale_workflow_runs(
    conn: &Connection,
    threshold_minutes: i64,
) -> Result<Vec<StaleWorkflowRun>> {
    detect_stale_workflow_runs_impl(conn, threshold_minutes, None)
}

/// [`detect_stale_workflow_runs`] with only the runs a reaper may touch
/// ([`ExpiredLeases::reapable_sql`]).
pub(crate) fn detect_stale_workflow_runs_gated(
    conn: &Connection,
    threshold_minutes: i64,
    leases: ExpiredLeases,
) -> Result<Vec<StaleWorkflowRun>> {
    detect_stale_workflow_runs_impl(conn, threshold_minutes, Some(leases))
}

fn detect_stale_workflow_runs_impl(
    conn: &Connection,
    threshold_minutes: i64,
    leases: Option<ExpiredLeases>,
) -> Result<Vec<StaleWorkflowRun>> {
    if threshold_minutes <= 0 {
        return Ok(vec![]);
    }
    let lease_clause = leases
        .map(|l| format!("AND {} ", l.reapable_sql("wr")))
        .unwrap_or_default();
    query_collect(
        conn,
        &format!(
            "SELECT wr.id AS run_id, wr.workflow_name, wr.target_label, \
                    wrs.step_name, \
                    (CAST(strftime('%s', 'now') AS INTEGER) \
                     - CAST(strftime('%s', wrs.started_at) AS INTEGER)) / 60 AS running_minutes, \
                    wrs.id AS step_id, wrs.child_run_id, \
                    COALESCE(wrs.subprocess_pid, ar.subprocess_pid) AS subprocess_pid \
             FROM workflow_runs wr \
             JOIN workflow_run_steps wrs ON wrs.workflow_run_id = wr.id \
             LEFT JOIN agent_runs ar ON ar.id = wrs.child_run_id \
             WHERE wr.status = 'running' \
               AND wr.parent_workflow_run_id IS NULL \
               AND wrs.status = 'running' \
               AND wrs.started_at IS NOT NULL \
               AND (CAST(strftime('%s', 'now') AS INTEGER) \
                    - CAST(strftime('%s', wrs.started_at) AS INTEGER)) > :threshold_minutes * 60 \
               AND NOT EXISTS ( \
                 SELECT 1 FROM workflow_runs child \
                 WHERE child.parent_workflow_run_id = wr.id \
                   AND child.status IN ('running', 'pending', 'waiting') \
               ) \
               {lease_clause}"
        ),
        named_params![":threshold_minutes": threshold_minutes],
        |row| {
            Ok(StaleWorkflowRun {
                run_id: row.get("run_id")?,
                workflow_name: row.get("workflow_name")?,
                target_label: row.get("target_label")?,
                step_name: row.get("step_name")?,
                running_minutes: row.get("running_minutes")?,
                step_id: row.get("step_id")?,
                child_run_id: row.get("child_run_id")?,
                subprocess_pid: row.get("subprocess_pid")?,
            })
        },
    )
}

/// Fail root runs whose running step is older than `threshold_minutes` and whose
/// agent process is dead or unknown.
///
/// A run an engine owns is skipped ([`ExpiredLeases::reapable_sql`]): the step's child may
/// have just exited, or recorded no pid, and the queue runner resumes the run of a dead
/// engine. Right after a wake from sleep an expired lease counts only once the machine has
/// been awake for the confirmation window ([`ExpiredLeases`], #3551).
pub fn reap_stale_workflow_runs(
    conn: &Connection,
    threshold_minutes: i64,
) -> Result<Vec<ReapedStaleRun>> {
    reap_stale_workflow_runs_gated(conn, threshold_minutes, ExpiredLeases::from_system())
}

/// [`reap_stale_workflow_runs`] with an explicit wake gate.
pub(crate) fn reap_stale_workflow_runs_gated(
    conn: &Connection,
    threshold_minutes: i64,
    leases: ExpiredLeases,
) -> Result<Vec<ReapedStaleRun>> {
    let stale = detect_stale_workflow_runs_gated(conn, threshold_minutes, leases)?;
    if stale.is_empty() {
        return Ok(vec![]);
    }

    let agent_mgr = crate::agent::AgentManager::new(conn);

    // Wrap all updates in a savepoint so they commit in one round-trip instead
    // of N separate auto-commit transactions (mirrors recover_stuck_steps).
    with_savepoint(conn, "reap_stale_workflow_runs", || {
        let mut reaped = Vec::new();

        for s in stale {
            // If the subprocess is still alive, the agent is running — just slow.
            #[cfg(unix)]
            if let Some(pid) = s.subprocess_pid {
                if crate::process_utils::pid_is_alive(pid as u32) {
                    continue;
                }
            }

            // Agent process is dead. Mark child agent run as failed.
            if let Some(child_run_id) = &s.child_run_id {
                if let Err(e) = agent_mgr
                    .update_run_failed(child_run_id, "Stale workflow watchdog: agent process died")
                {
                    tracing::warn!(
                        child_run_id = %child_run_id,
                        error = %e,
                        "Failed to mark child agent run as failed during stale workflow cleanup"
                    );
                }
            }

            // Mark the workflow step as failed.
            fail_step_with_message(
                conn,
                &s.step_id,
                "Agent process died — marked by stale workflow watchdog",
            )?;

            // Mark the workflow run as failed.
            super::lifecycle::update_workflow_status(
                conn,
                &s.run_id,
                WorkflowRunStatus::Failed,
                Some("Stale workflow watchdog: agent process died, run marked as failed"),
                None,
            )?;

            tracing::info!(
                run_id = %s.run_id,
                step_name = %s.step_name,
                running_minutes = s.running_minutes,
                "Reaped stale workflow run — agent process was dead"
            );

            reaped.push(ReapedStaleRun {
                run_id: s.run_id,
                workflow_name: s.workflow_name,
                target_label: s.target_label,
                step_name: s.step_name,
                running_minutes: s.running_minutes,
            });
        }

        Ok(reaped)
    })
}

/// How long a run with no steps and no lease at all is left alone, at least (#4441). It was
/// started by a process that holds no start lease ([`super::lease::StartLease`]), an older
/// binary, so whether that process is still building the run's engine can't be known. The same
/// limit as a never-started agent run's (`NEVER_STARTED_AFTER_MINS` in `agent/manager/orphans.rs`).
const UNKNOWN_CREATOR_START_SECS: i64 = 600;

/// Flag root runs whose steps are all terminal and whose last activity is older
/// than `threshold_secs` as `needs_resume` (or `failed` when a step failed).
///
/// Only runs no engine owns are considered ([`ExpiredLeases::reapable_sql`]): a live engine
/// is between steps, and the queue runner resumes the run of a dead one. Right after a wake
/// an expired lease counts only once the machine has been awake for the confirmation window
/// ([`ExpiredLeases`], #3551).
///
/// A run with no steps hasn't started yet (#4441). While the process that starts it is alive it
/// holds the run's start lease, so the run isn't reapable; once that lease has run out, the
/// process is gone and the run is flagged after `threshold_secs` like any other. A run with no
/// steps and no lease at all comes from a process that holds no start lease, and waits at least
/// [`UNKNOWN_CREATOR_START_SECS`].
pub fn reap_finalization_stuck_workflow_runs(
    conn: &Connection,
    threshold_secs: i64,
) -> crate::error::Result<usize> {
    reap_finalization_stuck_workflow_runs_gated(conn, threshold_secs, ExpiredLeases::from_system())
}

/// [`reap_finalization_stuck_workflow_runs`] with an explicit wake gate.
pub(crate) fn reap_finalization_stuck_workflow_runs_gated(
    conn: &Connection,
    threshold_secs: i64,
    leases: ExpiredLeases,
) -> crate::error::Result<usize> {
    // Find root running workflow runs where all steps are terminal and
    // the last step (or the run itself) ended more than threshold_secs ago.
    //
    // Actor steps mark their step record terminal as soon as the agent
    // emits FLOW_OUTPUT, but the agent subprocess continues for cleanup
    // (final SDK message, log flush, prompt-file removal, child wait) and
    // the workflow engine waits for the actual process exit before
    // scheduling the next step. For long actors, that gap can exceed
    // `threshold_secs` and trip the false-positive branch of this reaper.
    // Skip parents whose latest actor step still has a `running`
    // `agent_run` — see issue #2787.
    //
    // A run an engine owns is live, or the queue runner's to resume, however old its last
    // step is (#3551).
    //
    // A run with no steps whose creator holds its start lease isn't reapable. One with no steps
    // and no lease at all has a creator that can't be known, and waits at least
    // `UNKNOWN_CREATOR_START_SECS` (#4441).
    let stuck: Vec<(String, String, bool)> = query_collect(
        conn,
        &format!(
            "SELECT id, parent_run_id, has_failure FROM ( \
               SELECT wr.id, wr.parent_run_id, \
                 wr.lease_until IS NULL AS no_lease, \
                 NOT EXISTS ( \
                   SELECT 1 FROM workflow_run_steps wrs4 \
                   WHERE wrs4.workflow_run_id = wr.id \
                 ) AS no_steps, \
                 COALESCE( \
                   (SELECT MAX(ended_at) FROM workflow_run_steps wrs2 \
                    WHERE wrs2.workflow_run_id = wr.id), \
                   wr.started_at \
                 ) AS age_ref, \
                 EXISTS ( \
                   SELECT 1 FROM workflow_run_steps wrs3 \
                   WHERE wrs3.workflow_run_id = wr.id \
                     AND wrs3.status IN ({FAILING_STEP_STATUSES_SQL}) \
                 ) AS has_failure \
               FROM workflow_runs wr \
               WHERE wr.status = 'running' \
                 AND wr.parent_workflow_run_id IS NULL \
                 AND {reapable} \
                 AND NOT EXISTS ( \
                   SELECT 1 FROM workflow_run_steps wrs \
                   WHERE wrs.workflow_run_id = wr.id \
                     AND wrs.status IN ('running', 'pending', 'waiting') \
                 ) \
                 AND NOT EXISTS ( \
                   SELECT 1 FROM workflow_run_steps wrs_act \
                   JOIN agent_runs ar ON ar.id = wrs_act.child_run_id \
                   WHERE wrs_act.workflow_run_id = wr.id \
                     AND ar.status = 'running' \
                 ) \
             ) \
             WHERE age_ref IS NOT NULL \
               AND (CAST(strftime('%s', 'now') AS INTEGER) \
                    - CAST(strftime('%s', age_ref) AS INTEGER)) > \
                   CASE WHEN no_lease AND no_steps \
                     THEN MAX(:threshold_secs, :unknown_creator_secs) \
                     ELSE :threshold_secs END",
            reapable = leases.reapable_sql("wr")
        ),
        named_params![
            ":threshold_secs": threshold_secs,
            ":unknown_creator_secs": UNKNOWN_CREATOR_START_SECS,
        ],
        |row| {
            Ok((
                row.get("id")?,
                row.get("parent_run_id")?,
                row.get("has_failure")?,
            ))
        },
    )?;

    // Wrap all updates in a savepoint so they commit in one round-trip instead
    // of N separate auto-commit transactions (mirrors recover_stuck_steps).
    with_savepoint(conn, "reap_finalization_stuck_workflow_runs", || {
        let mut finalized = 0usize;
        // Constructed once here rather than inside the loop — AgentManager is
        // stateless (wraps &Connection) so rebuilding it per iteration is wasteful.
        let agent_mgr = crate::agent::AgentManager::new(conn);

        const SUMMARY_FAILED: &str =
            "Auto-finalized by reaper: step failure detected, status was stuck in 'running'";
        const SUMMARY_NEEDS_RESUME: &str =
            "Reaper detected stuck run with all-terminal steps — flagged for resume";

        for (run_id, parent_run_id, has_failure) in stuck {
            let (final_status, summary) = if has_failure {
                (WorkflowRunStatus::Failed, SUMMARY_FAILED)
            } else {
                // Never auto-finalize to Completed: the run may have crashed
                // mid-body before scheduling the next step. NeedsResume lets
                // the resume pipeline determine the true outcome; for runs
                // whose body was already complete, resume is a no-op.
                (WorkflowRunStatus::NeedsResume, SUMMARY_NEEDS_RESUME)
            };

            super::lifecycle::update_workflow_status(
                conn,
                &run_id,
                final_status.clone(),
                Some(summary),
                None,
            )?;
            tracing::info!(
                run_id = %run_id,
                status = %final_status,
                "Reaper flagged stuck workflow run"
            );

            // Best-effort: update the parent agent_runs row if still running.
            // For NeedsResume, use update_run_failed_if_running — the engine
            // died, so the parent is not completing normally. Calling
            // update_run_completed_if_running here would be the same data-loss
            // class on the parent row that this fix eliminates on the child.
            let update_result = agent_mgr.update_run_failed_if_running(&parent_run_id, summary);
            if let Err(e) = update_result {
                tracing::warn!(
                    run_id = %run_id,
                    parent_run_id = %parent_run_id,
                    "Failed to update parent agent_runs row (best-effort, non-fatal): {e}"
                );
            }

            finalized += 1;
        }

        Ok(finalized)
    })
}

/// Find the newest child run of `parent_workflow_run_id` named
/// `child_workflow_name` that can be resumed (`failed`, `stopped`, `pending`, `waiting`,
/// `needs_resume`).
///
/// A `stopped` child counts (#3747), so resuming a parent that a child stopped reaches the
/// child's stopping step and re-runs it, instead of starting the child over. So does a
/// `needs_resume` one: the queue runner marks every run of a dead tree so, then resumes the root.
///
/// This is a pure query; `ConductorChildWorkflowRunner` decides whether to use it.
pub fn find_resumable_child_run(
    conn: &Connection,
    parent_workflow_run_id: &str,
    child_workflow_name: &str,
) -> Result<Option<WorkflowRun>> {
    let run = conn
        .query_row(
            &format!(
                "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS} FROM workflow_runs \
                     WHERE parent_workflow_run_id = :parent_workflow_run_id \
                       AND workflow_name = :child_workflow_name \
                       AND status IN ({FAILED_OR_STOPPED_SQL}, 'pending', 'waiting', \
                                      'needs_resume') \
                     ORDER BY started_at DESC \
                     LIMIT 1"
            ),
            named_params![":parent_workflow_run_id": parent_workflow_run_id, ":child_workflow_name": child_workflow_name],
            row_to_workflow_run,
        )
        .optional()?;
    Ok(run)
}

/// `step_error` on a `running` row that a resume found still unfinished.
pub const INTERRUPTED_STEP_MSG: &str = "interrupted: run was resumed before this step finished";

/// `step_error` on the completed rows a restart supersedes.
pub const SUPERSEDED_ON_RESTART_MSG: &str = "superseded: run restarted";

/// `step_error` on the completed rows a `from_step` resume supersedes.
pub fn superseded_from_step_msg(from_step: &str) -> String {
    format!("superseded: run resumed from step '{from_step}'")
}

/// Forget the PIDs of `run_id`'s running steps that now belong to another program, as they can
/// after a reboot. The resume signals every PID it finds on such a step.
pub(crate) fn clear_recycled_pids(conn: &Connection, run_id: &str) -> Result<()> {
    let recycled = |pid: i64, started: Option<&str>| {
        u32::try_from(pid).is_ok_and(|pid| {
            started.is_some_and(|at| crate::process_utils::pid_was_recycled(pid, at))
        })
    };
    // The PIDs a script step records itself, and those of the agent runs of the other steps.
    // `+status`: look the steps up by run, not by status (#4339).
    let candidates: Vec<(bool, String, i64, Option<String>)> = query_collect(
        conn,
        "SELECT 0, id, subprocess_pid, started_at FROM workflow_run_steps \
         WHERE workflow_run_id = :id AND +status = 'running' AND subprocess_pid IS NOT NULL \
         UNION ALL \
         SELECT 1, a.id, a.subprocess_pid, COALESCE(a.subprocess_started_at, a.started_at) \
         FROM workflow_run_steps s JOIN agent_runs a ON a.id = s.child_run_id \
         WHERE s.workflow_run_id = :id AND +s.status = 'running' \
           AND a.subprocess_pid IS NOT NULL",
        named_params! { ":id": run_id },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    for (is_agent, row_id, pid, started) in candidates {
        if !recycled(pid, started.as_deref()) {
            continue;
        }
        tracing::info!(run_id, pid, is_agent, "PID recycled; not signalling it");
        if is_agent {
            conn.execute(
                "UPDATE agent_runs SET subprocess_pid = NULL WHERE id = :id",
                named_params! { ":id": row_id },
            )?;
        } else {
            super::steps::set_step_subprocess_pid(conn, &row_id, None)?;
        }
    }
    Ok(())
}

pub fn terminate_subprocesses(
    conn: &Connection,
    workflow_run_id: &str,
    from_position: Option<i64>,
) -> Result<()> {
    #[cfg(unix)]
    {
        // Collect all PIDs (script-step direct PIDs + agent-step PIDs via JOIN)
        // in one round-trip using a UNION query. `+status`: look the steps up by run, not by
        // status (#4339).
        let all_pids: Vec<i64> = query_collect(
            conn,
            "SELECT subprocess_pid \
                 FROM workflow_run_steps \
                 WHERE workflow_run_id = :run_id AND +status = 'running' \
                   AND subprocess_pid IS NOT NULL \
                   AND (:from_pos IS NULL OR position >= :from_pos) \
                 UNION ALL \
                 SELECT ar.subprocess_pid \
                 FROM workflow_run_steps wrs \
                 JOIN agent_runs ar ON ar.id = wrs.child_run_id \
                 WHERE wrs.workflow_run_id = :run_id \
                   AND +wrs.status = 'running' \
                   AND wrs.subprocess_pid IS NULL \
                   AND ar.subprocess_pid IS NOT NULL \
                   AND (:from_pos IS NULL OR wrs.position >= :from_pos)",
            named_params![":run_id": workflow_run_id, ":from_pos": from_position],
            |row| row.get("subprocess_pid"),
        )?;

        let handles: Vec<_> = all_pids
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .map(|pid| std::thread::spawn(move || crate::process_utils::cancel_subprocess(pid)))
            .collect();
        for h in handles {
            if let Err(e) = h.join() {
                tracing::warn!("subprocess cancel thread panicked: {:?}", e);
            }
        }
    }
    Ok(())
}

pub(crate) fn count_live_subprocess_steps(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<usize> {
    #[cfg(unix)]
    {
        // `+status`: look the steps up by run, not by status (#4339).
        let pids: Vec<i64> = query_collect(
            conn,
            "SELECT COALESCE(wrs.subprocess_pid, ar.subprocess_pid) AS pid \
                 FROM workflow_run_steps wrs \
                 LEFT JOIN agent_runs ar ON ar.id = wrs.child_run_id \
                 WHERE wrs.workflow_run_id = :run_id \
                   AND +wrs.status = 'running' \
                   AND COALESCE(wrs.subprocess_pid, ar.subprocess_pid) IS NOT NULL",
            named_params![":run_id": workflow_run_id],
            |row| row.get("pid"),
        )?;

        let count = pids
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .filter(|&pid| crate::process_utils::pid_is_alive(pid))
            .count();

        Ok(count)
    }
    #[cfg(not(unix))]
    Ok(0)
}

/// Mark steps a crashed or killed attempt left `running` as `failed`, so a
/// resume doesn't leave them unfinished beside the rows that re-run them.
///
/// `failed` and `timed_out` rows are deliberately left as they are. runkon
/// groups rows per position as one occurrence and re-runs any occurrence with
/// no `completed` row, recording the re-run as a new row at the same position
/// (like a DSL retry), so the earlier attempt stays readable as history. A
/// failed row also keeps its `child_run_id`, which runkon's prior-attempt
/// recovery (runkon#143) reads.
pub fn mark_interrupted_steps_failed(conn: &Connection, workflow_run_id: &str) -> Result<u64> {
    terminate_subprocesses(conn, workflow_run_id, None)?;
    // `+status`: look the steps up by run, not by status (#4339).
    let count = conn.execute(
        "UPDATE workflow_run_steps \
         SET status = 'failed', step_error = COALESCE(step_error, :msg), \
             ended_at = COALESCE(ended_at, :now), subprocess_pid = NULL \
         WHERE workflow_run_id = :run_id AND +status = 'running'",
        named_params![
            ":run_id": workflow_run_id,
            ":msg": INTERRUPTED_STEP_MSG,
            ":now": chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(count as u64)
}

/// `+status`: the unary `+` keeps SQLite off the status index, which would read every completed
/// step in the database (#4339).
const SUPERSEDE_STEPS_SQL: &str = "UPDATE workflow_run_steps \
     SET status = 'skipped', step_error = :reason \
     WHERE workflow_run_id = :run_id AND position >= :position AND +status = 'completed'";

/// Mark `completed` rows at or after `position` as `skipped` with `reason`, so
/// runkon re-runs them on resume (it only skips occurrences with a `completed`
/// row). Output, context, `child_run_id` and timestamps are kept, so the
/// earlier attempt stays readable. Use position 0 to cover every row.
///
/// `skipped` rather than a new status: the status enum belongs to runkon, and
/// runkon ignores `skipped` rows for its skip set and prior-attempt recovery.
///
/// Only touches `completed` rows and sends no signals. Callers pair it with
/// `mark_interrupted_steps_failed`, which terminates each running subprocess
/// once and clears its PID.
pub fn supersede_steps_from_position(
    conn: &Connection,
    workflow_run_id: &str,
    position: i64,
    reason: &str,
) -> Result<u64> {
    let count = conn.execute(
        SUPERSEDE_STEPS_SQL,
        named_params![":run_id": workflow_run_id, ":position": position, ":reason": reason],
    )?;
    Ok(count as u64)
}

/// `error` of a child run that a resume from `from_step` replaced with a fresh one (#4501).
pub fn replaced_on_resume_msg(from_step: Option<&str>) -> String {
    match from_step {
        Some(step) => format!("replaced: the parent run was resumed from step '{step}'"),
        None => "replaced: the parent run was restarted".to_string(),
    }
}

/// The direct children of `:run`, with their workflow names.
const CHILDREN_SQL: &str = "SELECT id, workflow_name FROM workflow_runs \
     WHERE parent_workflow_run_id = :run";

/// The runs of the tree of `:child`, the child included, that are `waiting`. `+status`: look the
/// runs up by id, not by status.
const WAITING_TREE_SQL: &str = "WITH RECURSIVE tree(id, depth) AS (
       SELECT :child, 0
       UNION ALL
       SELECT r.id, t.depth + 1
       FROM workflow_runs r JOIN tree t ON r.parent_workflow_run_id = t.id
       WHERE t.depth < 64
     )
     SELECT w.id FROM workflow_runs w JOIN tree t ON w.id = t.id WHERE +w.status = 'waiting'";

/// End a replaced run that still waits: `cancelled`, with no wait and no pause request.
const END_REPLACED_RUN_SQL: &str = "UPDATE workflow_runs \
     SET status = 'cancelled', blocked_on = NULL, ended_at = :now, error = :reason, \
         pause_requested_by = NULL, pause_reason = NULL, pause_requested_at = NULL \
     WHERE id = :id AND status = 'waiting'";

/// Fail the waiting steps of a replaced run. `+status` as in [`SUPERSEDE_STEPS_SQL`].
const END_REPLACED_STEPS_SQL: &str = "UPDATE workflow_run_steps \
     SET status = 'failed', step_error = :reason, ended_at = :now \
     WHERE workflow_run_id = :id AND +status = 'waiting'";

/// End the child runs of `workflow_run_id` that a resume from a step, or a restart, replaces with
/// fresh ones (#4501): the direct children whose workflow `replaced` names, and their descendants,
/// those of them still `waiting`. Each becomes `cancelled` with `reason`, its wait (`blocked_on`)
/// and pause request cleared, its waiting steps failed and its pool and usage waits closed.
/// Returns how many runs it ended.
///
/// Left waiting, such a child keeps the old wait, such as a pause, and runkon's ancestor-wait
/// recompute copies it back onto the parent at the fresh child's next status write: the parent
/// shows a pause it has gone on from. A child that failed or stopped feeds no such wait, and is
/// left as history.
///
/// A direct write, with no ancestor recompute: the parent keeps its own `blocked_on` for the
/// engine's resume to read.
pub fn end_replaced_children(
    conn: &Connection,
    workflow_run_id: &str,
    replaced: &dyn Fn(&str) -> bool,
    reason: &str,
) -> Result<usize> {
    let children: Vec<(String, String)> = query_collect(
        conn,
        CHILDREN_SQL,
        named_params![":run": workflow_run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let now = Utc::now().to_rfc3339();
    let mut ended = 0;
    for (child, name) in children {
        if !replaced(&name) {
            continue;
        }
        let waiting: Vec<String> = query_collect(
            conn,
            WAITING_TREE_SQL,
            named_params![":child": child],
            |row| row.get(0),
        )?;
        for id in waiting {
            let ended_run = conn.execute(
                END_REPLACED_RUN_SQL,
                named_params![":id": id, ":reason": reason, ":now": now],
            )?;
            if ended_run == 0 {
                continue;
            }
            conn.execute(
                END_REPLACED_STEPS_SQL,
                named_params![":id": id, ":reason": reason, ":now": now],
            )?;
            crate::workflow::run_figures::close_pool_waits(conn, &id, &now)?;
            crate::workflow::run_figures::close_usage_waits(conn, &id, &now)?;
            ended += 1;
        }
    }
    if ended > 0 {
        tracing::info!("run {workflow_run_id}: ended {ended} replaced child run(s): {reason}");
    }
    Ok(ended)
}

pub fn get_completed_step_keys(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<HashSet<StepKey>> {
    let steps = super::queries::get_workflow_steps(conn, workflow_run_id)?;
    Ok(steps
        .iter()
        .filter(|s| s.status == WorkflowStepStatus::Completed)
        .map(|s| (s.step_name.clone(), s.iteration as u32))
        .collect())
}

pub fn delete_run(conn: &Connection, run_id: &str) -> Result<()> {
    use crate::error::ConductorError;

    // Validate the run exists and is terminal.
    let run = conn
        .query_row(
            &format!(
                "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS} FROM workflow_runs WHERE id = :id"
            ),
            named_params![":id": run_id],
            row_to_workflow_run,
        )
        .optional()?
        .ok_or_else(|| ConductorError::WorkflowRunNotFound {
            id: run_id.to_string(),
        })?;

    if !run.status.is_terminal() {
        return Err(ConductorError::InvalidInput(format!(
            "cannot delete run '{run_id}': status is '{}' (must be terminal — cancel it first)",
            run.status
        )));
    }

    delete_run_recursive(conn, run_id)
}

/// The recursive CTE that collects every descendant of `:root` through
/// `parent_workflow_run_id`. The one traversal [`descendant_runs`] and
/// [`delete_run_recursive`] share.
const DESCENDANTS_CTE: &str = "WITH RECURSIVE descendants(id) AS (
         SELECT id FROM workflow_runs WHERE parent_workflow_run_id = :root
         UNION ALL
         SELECT r.id FROM workflow_runs r
           JOIN descendants d ON r.parent_workflow_run_id = d.id
     )";

/// Every descendant of `run_id` as `(id, status)`, not the run itself.
fn descendant_runs(conn: &Connection, run_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{DESCENDANTS_CTE}
         SELECT w.id, w.status FROM workflow_runs w
          WHERE w.id IN (SELECT id FROM descendants)"
    ))?;
    let descendants = stmt
        .query_map(named_params![":root": run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(descendants)
}

fn delete_run_recursive(conn: &Connection, run_id: &str) -> Result<()> {
    // A single recursive CTE collects all descendants plus the root, then
    // deletes them in one statement.  SQLite checks the self-referential FK
    // (parent_workflow_run_id) at statement end, not row-by-row, so deleting
    // parent and children together never produces an intermediate violation.
    conn.execute(
        &format!(
            "{DESCENDANTS_CTE}
             DELETE FROM workflow_runs
              WHERE id IN (SELECT id FROM descendants) OR id = :root"
        ),
        named_params![":root": run_id],
    )?;
    Ok(())
}

/// Delete the named ended runs and all their child runs (`conductor workflow purge --run`,
/// #4078), returning how many runs that is. With `dry_run`, count them and delete nothing.
///
/// Every id is checked before anything is deleted, so a refusal deletes none of them: an
/// unknown id gives [`ConductorError::WorkflowRunNotFound`]; a run that hasn't ended
/// ([`crate::workflow::is_ended_for_dismissal`]), or one with a live child run, gives
/// [`ConductorError::InvalidInput`].
///
/// [`ConductorError::WorkflowRunNotFound`]: crate::error::ConductorError::WorkflowRunNotFound
/// [`ConductorError::InvalidInput`]: crate::error::ConductorError::InvalidInput
pub fn purge_runs(conn: &Connection, run_ids: &[&str], dry_run: bool) -> Result<usize> {
    use crate::error::ConductorError;

    let mut doomed: HashSet<String> = HashSet::new();
    let mut roots: Vec<&str> = Vec::new();
    for &run_id in run_ids {
        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                named_params![":id": run_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| ConductorError::WorkflowRunNotFound {
                id: run_id.to_string(),
            })?;
        let status: WorkflowRunStatus = status.parse().map_err(|_| {
            ConductorError::InvalidInput(format!(
                "cannot purge run '{run_id}': unknown status '{status}'"
            ))
        })?;
        if !crate::workflow::is_ended_for_dismissal(&status) {
            return Err(ConductorError::InvalidInput(format!(
                "cannot purge run '{run_id}': status is '{status}'; only an ended run \
                 ({}) can be purged. Cancel it first.",
                super::lifecycle::ENDED_STATUSES_TEXT
            )));
        }
        for (child_id, child_status) in descendant_runs(conn, run_id)? {
            let live = child_status
                .parse::<WorkflowRunStatus>()
                .map(|s| !crate::workflow::is_ended_for_dismissal(&s))
                .unwrap_or(true);
            if live {
                return Err(ConductorError::InvalidInput(format!(
                    "cannot purge run '{run_id}': its child run '{child_id}' is \
                     '{child_status}'. Cancel it first."
                )));
            }
            doomed.insert(child_id);
        }
        doomed.insert(run_id.to_string());
        roots.push(run_id);
    }

    if dry_run {
        return Ok(doomed.len());
    }
    with_savepoint(conn, "purge_runs", || {
        for root in &roots {
            delete_run_recursive(conn, root)?;
        }
        Ok(())
    })?;
    Ok(doomed.len())
}

pub fn delete_orphaned_pending_steps(conn: &Connection, workflow_run_id: &str) -> Result<usize> {
    // `+status`: look the steps up by run, not by status (#4339).
    let deleted = conn.execute(
        "DELETE FROM workflow_run_steps \
             WHERE workflow_run_id = :run_id \
               AND +status = 'pending' \
               AND started_at IS NULL",
        named_params![":run_id": workflow_run_id],
    )?;

    if deleted > 0 {
        tracing::info!(
            workflow_run_id = %workflow_run_id,
            deleted,
            "delete_orphaned_pending_steps: removed orphaned never-started step row(s)"
        );
    }

    Ok(deleted)
}

fn build_purge_params(
    repo_id: Option<&str>,
    statuses: &[&str],
) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
    let n = statuses.len();
    let placeholders = sql_placeholders(n);
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = statuses
        .iter()
        .map(|s| Box::new(s.to_string()) as Box<dyn rusqlite::ToSql>)
        .collect();
    let where_clause = if let Some(rid) = repo_id {
        params.push(Box::new(rid.to_string()));
        // `+status`: look the runs up by worktree, not by status (#4339).
        format!(
            "+status IN ({placeholders}) \
                 AND worktree_id IN (SELECT id FROM worktrees WHERE repo_id = ?{})",
            n + 1
        )
    } else {
        format!("status IN ({placeholders})")
    };
    (where_clause, params)
}

pub fn purge(conn: &Connection, repo_id: Option<&str>, statuses: &[&str]) -> Result<usize> {
    if statuses.is_empty() {
        return Ok(0);
    }
    let (where_clause, params) = build_purge_params(repo_id, statuses);
    let sql = format!("DELETE FROM workflow_runs WHERE {where_clause}");
    Ok(conn.execute(&sql, rusqlite::params_from_iter(params))?)
}

pub fn purge_count(conn: &Connection, repo_id: Option<&str>, statuses: &[&str]) -> Result<usize> {
    if statuses.is_empty() {
        return Ok(0);
    }
    let (where_clause, params) = build_purge_params(repo_id, statuses);
    let sql = format!("SELECT COUNT(*) FROM workflow_runs WHERE {where_clause}");
    let count: i64 = conn.query_row(&sql, rusqlite::params_from_iter(params), |row| row.get(0))?;
    Ok(count as usize)
}

/// The reapers every `conductor workflow` command runs first. They resume nothing: a run whose
/// engine died is the queue runner's.
pub fn run_workflow_maintenance(conn: &Connection) {
    match reap_finalization_stuck_workflow_runs(conn, 60) {
        Ok(n) if n > 0 => tracing::info!("reaper finalized {n} stuck workflow run(s)"),
        Ok(_) => {}
        Err(e) => tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}"),
    }
    // Last, so that it also sees the runs ended above.
    crate::workflow::run_figures::record_missing_best_effort(conn);
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use rusqlite::named_params;

    use crate::config::Config;
    use crate::workflow::manager::takeover::DEAD_PARENT_MSG;

    /// A gate with `timeout = none` is stored with a `NULL` `gate_timeout`: its time is never
    /// up, however long it waited (#3982).
    #[test]
    fn gate_time_is_up_never_for_a_gate_with_no_limit() {
        let started = "2026-01-01T00:00:00Z";
        let now = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let gate = |timeout: Option<&str>| crate::workflow::WorkflowRunStep {
            step_name: "approve".into(),
            role: "gate".into(),
            gate_type: Some("human_approval".into()),
            gate_timeout: timeout.map(String::from),
            started_at: Some(started.into()),
            ..Default::default()
        };
        assert!(!super::gate_time_is_up("run1", &gate(None), now));
        assert!(super::gate_time_is_up("run1", &gate(Some("60s")), now));
    }

    /// Create a test DB with a repo, worktree, and parent agent run.
    fn setup() -> (rusqlite::Connection, String) {
        let conn = crate::test_helpers::setup_db_with_agent_run();
        let parent_id: String = conn
            .query_row(
                "SELECT id FROM agent_runs WHERE worktree_id = 'w1' LIMIT 1",
                [],
                |row| row.get("id"),
            )
            .unwrap();
        (conn, parent_id)
    }

    /// Insert a workflow_run row with the given status, error, and iteration directly.
    fn insert_run(
        conn: &rusqlite::Connection,
        id: &str,
        parent_id: &str,
        status: &str,
        error: Option<&str>,
        iteration: u32,
    ) {
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, iteration, error) \
             VALUES (:id, 'test-wf', 'w1', :parent_id, :status, 0, 'manual', '2024-01-01T00:00:00Z', :iteration, :error)",
            named_params![":id": id, ":parent_id": parent_id, ":status": status, ":iteration": iteration, ":error": error],
        )
        .unwrap();
    }

    /// Read the `status` of a workflow_run by ID.
    fn run_status(conn: &rusqlite::Connection, run_id: &str) -> String {
        conn.query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params![":id": run_id],
            |row| row.get("status"),
        )
        .unwrap()
    }

    // ── parse_duration_str (runkon_flow::dsl) ────────────────────────────────

    #[test]
    fn parse_duration_secs_hours() {
        assert_eq!(runkon_flow::dsl::parse_duration_str("2h"), Ok(7200));
    }

    #[test]
    fn parse_duration_secs_large_hours() {
        assert_eq!(runkon_flow::dsl::parse_duration_str("48h"), Ok(172800));
    }

    #[test]
    fn parse_duration_secs_minutes() {
        assert_eq!(runkon_flow::dsl::parse_duration_str("30m"), Ok(1800));
    }

    #[test]
    fn parse_duration_secs_seconds_suffix() {
        assert_eq!(runkon_flow::dsl::parse_duration_str("60s"), Ok(60));
    }

    #[test]
    fn parse_duration_secs_plain_integer() {
        assert_eq!(runkon_flow::dsl::parse_duration_str("120"), Ok(120));
    }

    #[test]
    fn parse_duration_secs_quoted_value() {
        // TOML duration values may arrive with surrounding quotes.
        assert_eq!(runkon_flow::dsl::parse_duration_str("\"30m\""), Ok(1800));
    }

    #[test]
    fn parse_duration_secs_invalid_input() {
        assert!(runkon_flow::dsl::parse_duration_str("not-a-number").is_err());
    }

    #[test]
    fn parse_duration_secs_overflow_hours() {
        // A value so large that multiplying by 3600 overflows u64.
        let huge = format!("{}h", u64::MAX);
        assert!(runkon_flow::dsl::parse_duration_str(&huge).is_err());
    }

    // ── auto_resume_limit config default ──────────────────────────────────────

    #[test]
    fn test_auto_resume_limit_default_is_three() {
        let config = Config::default();
        assert_eq!(config.general.auto_resume_limit, 3);
    }

    // ── run_workflow_maintenance ───────────────────────────────────────────────

    /// A command's maintenance resumes no dead run, whatever `auto_resume_limit` says: the queue
    /// runner does.
    #[test]
    fn test_run_workflow_maintenance_resumes_nothing() {
        let (conn, parent_id) = setup();
        insert_run(
            &conn,
            "reaped",
            &parent_id,
            "failed",
            Some(DEAD_PARENT_MSG),
            0,
        );
        insert_run(&conn, "flagged", &parent_id, "needs_resume", None, 0);
        insert_run(&conn, "dead", &parent_id, "running", None, 0);
        conn.execute(
            "UPDATE workflow_runs SET owner_token = 'gone', lease_until = '1970-01-01T00:00:00Z' \
             WHERE id = 'dead'",
            [],
        )
        .unwrap();

        crate::workflow::run_workflow_maintenance(&conn);

        assert_eq!(run_status(&conn, "reaped"), "failed");
        assert_eq!(run_status(&conn, "flagged"), "needs_resume");
        assert_eq!(run_status(&conn, "dead"), "running");
    }

    /// Smoke test: `run_workflow_maintenance` on a database with no workflow runs completes
    /// without panicking.
    #[test]
    fn test_run_workflow_maintenance_completes_without_error_no_stuck_runs() {
        let conn = crate::test_helpers::setup_db_with_agent_run();
        crate::workflow::run_workflow_maintenance(&conn);
    }

    // ── delete_run_recursive: multi-level CTE deletion ────────────────────────

    #[test]
    fn test_delete_run_recursive_removes_root_child_and_grandchild() {
        let (conn, parent_id) = setup();

        // Insert root run (terminal so delete_run validates OK).
        insert_run(&conn, "root", &parent_id, "completed", None, 0);

        // Insert child run parented to root.
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, iteration, parent_workflow_run_id) \
             VALUES ('child', 'test-wf', 'w1', :parent_id, 'completed', 0, 'manual', \
                     '2024-01-01T00:00:00Z', 0, 'root')",
            named_params![":parent_id": parent_id],
        )
        .unwrap();

        // Insert grandchild run parented to child.
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, iteration, parent_workflow_run_id) \
             VALUES ('grandchild', 'test-wf', 'w1', :parent_id, 'completed', 0, 'manual', \
                     '2024-01-01T00:00:00Z', 0, 'child')",
            named_params![":parent_id": parent_id],
        )
        .unwrap();

        // Verify all three rows exist before deletion.
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_runs WHERE id IN ('root', 'child', 'grandchild')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 3, "all three runs should exist before delete");
        crate::workflow::delete_run(&conn, "root").unwrap();

        // All three rows must be gone after delete_run_recursive.
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_runs WHERE id IN ('root', 'child', 'grandchild')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining, 0,
            "root, child, and grandchild must all be deleted"
        );
    }

    // ── terminate_subprocesses: agent PID collection ──────────────────────────

    /// Insert a workflow_run row and return its id.
    fn insert_workflow_run(conn: &rusqlite::Connection, run_id: &str, parent_id: &str) {
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, iteration) \
             VALUES (:id, 'test-wf', 'w1', :parent_id, 'running', 0, 'manual', \
                     '2024-01-01T00:00:00Z', 0)",
            rusqlite::named_params![":id": run_id, ":parent_id": parent_id],
        )
        .unwrap();
    }

    /// Insert an agent_run with an optional subprocess_pid; returns the agent run id.
    fn insert_agent_run_with_pid(conn: &rusqlite::Connection, pid: Option<i64>) -> String {
        let agent_mgr = crate::agent::AgentManager::new(conn);
        let run = agent_mgr.create_run(Some("w1"), "prompt", None).unwrap();
        if let Some(p) = pid {
            conn.execute(
                "UPDATE agent_runs SET subprocess_pid = :pid WHERE id = :id",
                rusqlite::named_params![":pid": p, ":id": run.id],
            )
            .unwrap();
        }
        run.id
    }

    /// Insert a running step with a child_run_id (agent step) and no wrs.subprocess_pid.
    fn insert_running_agent_step(
        conn: &rusqlite::Connection,
        run_id: &str,
        step_id: &str,
        child_run_id: &str,
        position: i64,
    ) {
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration, \
              child_run_id, started_at) \
             VALUES (:id, :run_id, 'implement', 'actor', :position, 'running', 0, :child_run_id, \
                     '2024-01-01T00:00:00Z')",
            rusqlite::named_params![":id": step_id, ":run_id": run_id, ":position": position, ":child_run_id": child_run_id],
        )
        .unwrap();
    }

    /// Running step with child_run_id pointing to an agent_run with a subprocess_pid —
    /// terminate_subprocesses must collect that agent PID (query returns the row).
    #[test]
    fn test_terminate_subprocesses_collects_agent_pids() {
        let (conn, parent_id) = setup();
        insert_workflow_run(&conn, "wfrun1", &parent_id);

        // Use a harmless placeholder PID (1 = init/systemd — always alive but we
        // don't actually send signals; we just verify the query path is correct).
        let agent_run_id = insert_agent_run_with_pid(&conn, Some(99999));
        insert_running_agent_step(&conn, "wfrun1", "step1", &agent_run_id, 0);

        // Verify the agent PID query returns the row by checking count_live_subprocess_steps
        // returns a non-error (the count itself depends on whether PID 99999 is alive,
        // but the function must not panic or error).
        let result = super::count_live_subprocess_steps(&conn, "wfrun1");
        assert!(
            result.is_ok(),
            "count_live_subprocess_steps should not error: {:?}",
            result
        );

        // Verify terminate_subprocesses itself completes without error.
        let term_result = crate::workflow::mark_interrupted_steps_failed(&conn, "wfrun1");
        assert!(
            term_result.is_ok(),
            "mark_interrupted_steps_failed should not error: {:?}",
            term_result
        );

        // After the update, the interrupted step must be 'failed'.
        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_run_steps WHERE id = 'step1'",
                [],
                |r| r.get("status"),
            )
            .unwrap();
        assert_eq!(status, "failed");
    }

    /// A step with both wrs.subprocess_pid AND ar.subprocess_pid must contribute
    /// only the wrs.subprocess_pid to the kill list (the agent PID query filters
    /// on wrs.subprocess_pid IS NULL to avoid double-counting).
    #[test]
    fn test_terminate_subprocesses_no_double_kill() {
        let (conn, parent_id) = setup();
        insert_workflow_run(&conn, "wfrun2", &parent_id);

        let agent_run_id = insert_agent_run_with_pid(&conn, Some(99998));

        // Step has both wrs.subprocess_pid (88888) and child_run_id → ar.subprocess_pid (99998).
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration, \
              child_run_id, subprocess_pid, started_at) \
             VALUES ('step2', 'wfrun2', 'script', 'actor', 0, 'running', 0, :agent_run_id, 88888, \
                     '2024-01-01T00:00:00Z')",
            rusqlite::named_params![":agent_run_id": agent_run_id],
        )
        .unwrap();

        // count_live_subprocess_steps uses COALESCE so wrs.subprocess_pid wins.
        // The agent PID query (wrs.subprocess_pid IS NULL) must NOT return this step.
        // Both terminate_subprocesses and count_live_subprocess_steps must complete cleanly.
        assert!(super::count_live_subprocess_steps(&conn, "wfrun2").is_ok());
        assert!(crate::workflow::mark_interrupted_steps_failed(&conn, "wfrun2").is_ok());

        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_run_steps WHERE id = 'step2'",
                [],
                |r| r.get("status"),
            )
            .unwrap();
        assert_eq!(status, "failed");
    }

    // ── recover_stuck_steps bulk UPDATE ──────────────────────────────────────

    /// Regression: multiple stuck steps with mixed statuses (completed with
    /// result_text, failed with NULL result_text) must all be recovered in a
    /// single `recover_stuck_steps` call via the bulk CASE-expression UPDATE.
    ///
    /// Uses a file-based DB (tempfile) so that `conn` (reads) and the separate
    /// `SqliteWorkflowPersistence` connection (writes) share the same data.
    #[test]
    fn test_recover_stuck_steps_bulk() {
        use crate::workflow::persistence_sqlite::SqliteWorkflowPersistence;

        // File-based DB so two connections see each other's committed writes.
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("test.db");
        let conn = crate::test_helpers::open_test_db_file(&db_path);

        // Replicate what setup_db_with_agent_run() provides.
        crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
        crate::test_helpers::insert_test_worktree(
            &conn,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
        let parent_id = crate::agent::AgentManager::new(&conn)
            .create_run(Some("w1"), "workflow", None)
            .unwrap()
            .id;

        insert_workflow_run(&conn, "wfrun-bulk", &parent_id);

        // Create two agent runs and mark them terminal.
        let agent_mgr = crate::agent::AgentManager::new(&conn);
        let run_completed = agent_mgr.create_run(Some("w1"), "prompt", None).unwrap();
        let run_failed = agent_mgr.create_run(Some("w1"), "prompt", None).unwrap();

        conn.execute(
            "UPDATE agent_runs SET status = 'completed', result_text = 'the result' WHERE id = :id",
            rusqlite::named_params![":id": run_completed.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'failed' WHERE id = :id",
            rusqlite::named_params![":id": run_failed.id],
        )
        .unwrap();

        // Insert two running steps pointing to those agent runs.
        insert_running_agent_step(&conn, "wfrun-bulk", "step-c", &run_completed.id, 0);
        insert_running_agent_step(&conn, "wfrun-bulk", "step-f", &run_failed.id, 1);

        // Second connection for writes: shares the same file-based DB.
        let write_persistence = SqliteWorkflowPersistence::open(&db_path).unwrap();
        let recovered = super::recover_stuck_steps(&conn, &write_persistence).unwrap();
        assert_eq!(recovered, 2, "both stuck steps must be recovered");

        let (status_c, result_text_c, ended_at_c): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, result_text, ended_at FROM workflow_run_steps WHERE id = 'step-c'",
                [],
                |r| Ok((r.get("status")?, r.get("result_text")?, r.get("ended_at")?)),
            )
            .unwrap();
        assert_eq!(status_c, "completed");
        assert_eq!(result_text_c.as_deref(), Some("the result"));
        assert!(
            ended_at_c.is_some(),
            "ended_at must be set for completed step"
        );

        let (status_f, result_text_f, ended_at_f): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, result_text, ended_at FROM workflow_run_steps WHERE id = 'step-f'",
                [],
                |r| Ok((r.get("status")?, r.get("result_text")?, r.get("ended_at")?)),
            )
            .unwrap();
        assert_eq!(status_f, "failed");
        assert!(
            result_text_f.is_none(),
            "failed step result_text must be NULL"
        );
        assert!(ended_at_f.is_some(), "ended_at must be set for failed step");
    }

    /// `recover_stuck_steps_from_db` is the binary-crate-facing wrapper that
    /// opens its own write connection internally. Exercises the open →
    /// construct → recover path end-to-end so binary crates don't have to
    /// touch `SqliteWorkflowPersistence` directly. Mirrors the bulk-path test
    /// above but goes through the wrapper.
    #[test]
    fn test_recover_stuck_steps_from_db_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("test.db");
        let conn = crate::test_helpers::open_test_db_file(&db_path);

        crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
        crate::test_helpers::insert_test_worktree(
            &conn,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
        let parent_id = crate::agent::AgentManager::new(&conn)
            .create_run(Some("w1"), "workflow", None)
            .unwrap()
            .id;
        insert_workflow_run(&conn, "wfrun-wrapper", &parent_id);

        let agent_run = crate::agent::AgentManager::new(&conn)
            .create_run(Some("w1"), "prompt", None)
            .unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'completed', result_text = 'wrapped' WHERE id = :id",
            rusqlite::named_params![":id": agent_run.id],
        )
        .unwrap();
        insert_running_agent_step(&conn, "wfrun-wrapper", "step-w", &agent_run.id, 0);

        let recovered = crate::workflow::recover_stuck_steps_from_db(&conn, &db_path).unwrap();
        assert_eq!(recovered, 1);

        let (status, result_text): (String, Option<String>) = conn
            .query_row(
                "SELECT status, result_text FROM workflow_run_steps WHERE id = 'step-w'",
                [],
                |r| Ok((r.get("status")?, r.get("result_text")?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(result_text.as_deref(), Some("wrapped"));
    }

    /// Regression test: terminate_subprocesses must complete without error even when
    /// cancel threads join on PIDs that no longer exist. Exercises the actual production
    /// code path (mark_interrupted_steps_failed → terminate_subprocesses → thread spawn + join)
    /// with a real script step subprocess_pid, proving the `if let Err` guard in the
    /// join loop does not propagate errors from cancel threads.
    #[cfg(unix)]
    #[test]
    fn test_terminate_subprocesses_cancel_threads_join_without_error() {
        let (conn, parent_id) = setup();
        insert_workflow_run(&conn, "wfrun-cancel", &parent_id);

        // Insert a running script step with a nonexistent PID — cancel_subprocess
        // will send SIGTERM safely (no-op for a dead PID) and return, so the thread
        // won't panic. What matters is that mark_interrupted_steps_failed returns Ok(()) and
        // the step is reset to pending via the same code path that contains the fix.
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration, \
              subprocess_pid, started_at) \
             VALUES ('step-cancel', 'wfrun-cancel', 'script', 'script', 0, 'running', 0, \
                     99999, '2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        // mark_interrupted_steps_failed calls terminate_subprocesses which spawns a cancel thread
        // for PID 99999 and joins it. The `if let Err` guard must not propagate any error.
        let result = crate::workflow::mark_interrupted_steps_failed(&conn, "wfrun-cancel");
        assert!(
            result.is_ok(),
            "terminate_subprocesses cancel threads must not propagate errors: {:?}",
            result
        );

        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_run_steps WHERE id = 'step-cancel'",
                [],
                |r| r.get("status"),
            )
            .unwrap();
        assert_eq!(
            status, "failed",
            "step must be marked failed after terminate_subprocesses"
        );
    }

    // ── clear_recycled_pids ───────────────────────────────────────────────────

    /// After a reboot the PID a step recorded can belong to another program: this test.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_recycled_pid_is_forgotten() {
        let (conn, parent_id) = setup();
        insert_workflow_run(&conn, "run", &parent_id);
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration, \
              subprocess_pid, started_at) \
             VALUES ('script', 'run', 'script', 'script', 0, 'running', 0, ?1, \
                     '2020-01-01T00:00:00Z')",
            [std::process::id()],
        )
        .unwrap();
        super::clear_recycled_pids(&conn, "run").unwrap();
        let pid: Option<i64> = conn
            .query_row(
                "SELECT subprocess_pid FROM workflow_run_steps WHERE id = 'script'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pid, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_recycled_agent_pid_is_forgotten() {
        let (conn, parent_id) = setup();
        insert_workflow_run(&conn, "run", &parent_id);
        let agent = insert_agent_run_with_pid(&conn, Some(i64::from(std::process::id())));
        conn.execute(
            "UPDATE agent_runs SET subprocess_started_at = NULL, \
             started_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            [&agent],
        )
        .unwrap();
        insert_running_agent_step(&conn, "run", "actor", &agent, 0);
        super::clear_recycled_pids(&conn, "run").unwrap();
        let pid: Option<i64> = conn
            .query_row(
                "SELECT subprocess_pid FROM agent_runs WHERE id = ?1",
                [&agent],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pid, None);
    }

    #[test]
    fn superseded_steps_are_looked_up_by_run() {
        let conn = crate::test_helpers::setup_db();
        crate::test_helpers::assert_steps_looked_up_by_run(&conn, super::SUPERSEDE_STEPS_SQL);
    }
}
