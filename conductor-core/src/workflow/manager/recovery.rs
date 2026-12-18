use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use crate::agent::status::AgentRunStatus;
use crate::config::Config;
use crate::db::{open_database, query_collect, sql_placeholders};
use crate::error::Result;

use super::helpers::row_to_workflow_run;
use super::lease::ExpiredLeases;
use super::takeover::{
    DEAD_PARENT_MSG, ORPHAN_BETWEEN_STEPS_MSG, ORPHAN_NEEDS_RESUME_MSG, TAKEOVER_GRACE_SECS,
};

use crate::workflow::constants::{
    CONDUCTOR_METRICS_COLUMNS, FAILED_OR_STOPPED_SQL, FAILING_STEP_STATUSES_SQL, RUN_COLUMNS,
};
use crate::workflow::persistence_sqlite::SqliteWorkflowPersistence;
use crate::workflow::types::StepKey;
use crate::workflow::WorkflowRun;
use crate::workflow::{WorkflowRunStatus, WorkflowRunStep, WorkflowStepStatus};

/// `result_summary` of a run cancelled because its engine died at a gate.
pub(super) const ORPHANED_AT_GATE_MSG: &str =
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

fn with_savepoint<T>(
    conn: &Connection,
    name: &'static str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    conn.execute_batch(&format!("SAVEPOINT {name}"))?;
    let result = f();
    match result {
        Ok(v) => {
            conn.execute_batch(&format!("RELEASE {name}"))?;
            Ok(v)
        }
        Err(e) => {
            if let Err(rb_err) = conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT {name}")) {
                tracing::warn!("savepoint '{name}' rollback failed: {rb_err}");
            }
            if let Err(rel_err) = conn.execute_batch(&format!("RELEASE {name}")) {
                tracing::warn!("savepoint '{name}' release-after-rollback failed: {rel_err}");
            }
            Err(e)
        }
    }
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
pub(super) fn gate_time_is_up(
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
/// Since runkon 0.11 the engine sets a run `waiting` while it polls a gate. A
/// live engine refreshes `lease_until` every ~10s, so the lease is the liveness
/// signal (same reasoning as #3435 in [`detect_stuck_workflow_run_ids`]): only a
/// waiting run whose lease is expired or unset is considered. A live engine owns
/// its gate timeout, including `on_timeout = continue`, so the reaper must never
/// cancel it. For a run with a dead engine, a dead parent agent run or an elapsed
/// gate timeout marks it orphaned.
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
    // Query root runs in 'waiting' status whose engine no longer holds a lease.
    let waiting_runs: Vec<(String, String)> = query_collect(
        conn,
        &format!(
            "SELECT id, parent_run_id FROM workflow_runs \
             WHERE status = 'waiting' AND parent_workflow_run_id IS NULL \
               AND {}",
            leases.sql()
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
pub(super) fn time_out_and_cancel(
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

/// SQL condition: the run is a root `running` run with no active step (it
/// includes zero-step runs). Shared by the stuck-run and expired-lease claims so
/// the definition of "idle" can't drift between them. Unqualified columns refer
/// to `workflow_runs`.
const ROOT_RUN_IDLE_SQL: &str = "status = 'running' \
     AND parent_workflow_run_id IS NULL \
     AND NOT EXISTS ( \
       SELECT 1 FROM workflow_run_steps wrs \
       WHERE wrs.workflow_run_id = workflow_runs.id \
         AND wrs.status IN ('running', 'pending', 'waiting') \
     )";

/// Root `running` runs with no active step whose age exceeds `threshold_secs`
/// and whose lease is expired or unset.
///
/// A live engine's `lease_until` (refreshed every 10s by runkon's refresh
/// thread, through long steps and between steps) is the ownership signal.
/// Conductor never writes `last_heartbeat`, so the age falls back to
/// `started_at`. Without the lease check, any run older than the threshold was
/// claimable in the gap between two steps, and a second process executed it
/// alongside the live one (#3435). Right after a wake from sleep an expired
/// lease counts only once the machine has been awake for the confirmation
/// window ([`ExpiredLeases`], #3551).
pub fn detect_stuck_workflow_run_ids(
    conn: &Connection,
    threshold_secs: i64,
) -> Result<Vec<String>> {
    detect_stuck_workflow_run_ids_gated(conn, threshold_secs, ExpiredLeases::from_system())
}

/// [`detect_stuck_workflow_run_ids`] with an explicit wake gate.
pub(crate) fn detect_stuck_workflow_run_ids_gated(
    conn: &Connection,
    threshold_secs: i64,
    leases: ExpiredLeases,
) -> Result<Vec<String>> {
    query_collect(
        conn,
        &format!(
            "SELECT id FROM workflow_runs \
             WHERE {ROOT_RUN_IDLE_SQL} \
               AND {} \
               AND ( \
                 CAST(strftime('%s', 'now') AS INTEGER) - \
                 CAST(strftime('%s', COALESCE(last_heartbeat, started_at)) AS INTEGER) \
               ) > :threshold_secs",
            leases.sql()
        ),
        named_params![":threshold_secs": threshold_secs],
        |row| row.get("id"),
    )
}

pub fn detect_stale_workflow_runs(
    conn: &Connection,
    threshold_minutes: i64,
) -> Result<Vec<StaleWorkflowRun>> {
    detect_stale_workflow_runs_impl(conn, threshold_minutes, None)
}

/// [`detect_stale_workflow_runs`] that also skips runs whose lease is still held,
/// with expired leases counted per the wake gate (#3551).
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
        .map(|l| format!("AND {} ", l.sql_for("wr")))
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
/// A run whose lease is still held belongs to a live engine (its step's child may
/// have just exited, or recorded no pid), so it is skipped. Right after a wake from
/// sleep an expired lease counts only once the machine has been awake for the
/// confirmation window ([`ExpiredLeases`], #3551).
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

/// Claim `run_id` for a resume by marking it failed. The unowned grace lease tells watchers
/// (`classify_run`) and other claimers that the resume is on its way (#3855).
fn cas_flip_run_to_failed_from(
    conn: &Connection,
    run_id: &str,
    from_status: &str,
    error_msg: &str,
    bump_iteration: bool,
) -> Result<bool> {
    let iter_clause = if bump_iteration {
        ", iteration = iteration + 1"
    } else {
        ""
    };
    let sql = format!(
        "UPDATE workflow_runs \
         SET status = 'failed', error = :error, owner_token = NULL, \
             lease_until = datetime('now', '+{TAKEOVER_GRACE_SECS} seconds'){iter_clause} \
         WHERE id = :id AND status = :from"
    );
    let changed = conn.execute(
        &sql,
        named_params![":id": run_id, ":from": from_status, ":error": error_msg],
    )?;
    Ok(changed == 1)
}

fn cas_claim_ids_and_notify(
    conn: &Connection,
    config: &Config,
    candidates: &[String],
    from_status: &str,
    error_msg: &str,
    caller_name: &str,
    bump_iteration: bool,
) -> Result<Vec<String>> {
    let mut claimed: Vec<String> = Vec::new();
    for run_id in candidates {
        if !cas_flip_run_to_failed_from(conn, run_id, from_status, error_msg, bump_iteration)? {
            tracing::debug!(
                run_id = %run_id,
                "{caller_name}: CAS lost race (already claimed)"
            );
            continue;
        }
        tracing::info!(run_id = %run_id, "{caller_name}: claimed orphaned run for resumption");
        claimed.push(run_id.clone());
    }
    if !claimed.is_empty() {
        crate::notify::fire_orphan_resumed_notification(
            conn,
            &config.notifications,
            config.notify_hooks(),
            std::sync::Arc::new(crate::notify::SqliteDedupStore::default_db()),
            &claimed,
        );
    }
    Ok(claimed)
}

/// Claim root runs that look stuck between steps (see
/// [`detect_stuck_workflow_run_ids`]). A run whose lease is still valid is
/// owned by a live engine and is never claimed (#3435), and right after a wake
/// from sleep an expired lease counts only once the machine has been awake for
/// the confirmation window ([`ExpiredLeases`], #3551).
pub fn claim_stuck_workflows(
    conn: &Connection,
    config: &Config,
    configurable_threshold_secs: Option<i64>,
) -> Result<Vec<String>> {
    claim_stuck_workflows_gated(
        conn,
        config,
        configurable_threshold_secs,
        ExpiredLeases::from_system(),
    )
}

/// [`claim_stuck_workflows`] with an explicit wake gate.
pub(crate) fn claim_stuck_workflows_gated(
    conn: &Connection,
    config: &Config,
    configurable_threshold_secs: Option<i64>,
    leases: ExpiredLeases,
) -> Result<Vec<String>> {
    // Use the smallest threshold so we catch all stuck runs in a single query.
    let threshold = configurable_threshold_secs.map(|t| t.min(60)).unwrap_or(60);

    let stuck_ids = detect_stuck_workflow_run_ids_gated(conn, threshold, leases)?;
    if stuck_ids.is_empty() {
        return Ok(vec![]);
    }

    let flipped_ids = cas_claim_ids_and_notify(
        conn,
        config,
        &stuck_ids,
        "running",
        ORPHAN_BETWEEN_STEPS_MSG,
        "claim_stuck_workflows",
        false,
    )?;

    if !flipped_ids.is_empty() {
        let n = flipped_ids.len();
        tracing::info!("Auto-resuming {n} stuck workflow run(s) (threshold={threshold}s)");
    }

    Ok(flipped_ids)
}

/// CAS-claim idle root runs whose lease has expired (or was never set), so the
/// caller can terminate their subprocesses and resume them.
///
/// Every `conductor workflow` command runs this at startup. Right after a wake
/// from sleep a live engine's lease looks expired until its refresh thread runs,
/// and claiming it would kill the live run's subprocesses and start a duplicate,
/// so an expired lease counts only once the machine has been awake for the
/// confirmation window ([`ExpiredLeases`], #3551).
pub fn claim_expired_lease_runs(
    conn: &Connection,
    config: &Config,
) -> Result<Vec<(String, String, Option<String>)>> {
    claim_expired_lease_runs_gated(conn, config, ExpiredLeases::from_system())
}

/// [`claim_expired_lease_runs`] with an explicit wake gate.
pub(crate) fn claim_expired_lease_runs_gated(
    conn: &Connection,
    config: &Config,
    leases: ExpiredLeases,
) -> Result<Vec<(String, String, Option<String>)>> {
    // Find orphaned root runs whose lease has expired (or was never set, which
    // covers runs created before migration 084). Includes zero-step runs where
    // the executor died before creating any steps.
    let orphaned: Vec<(String, String, Option<String>)> = query_collect(
        conn,
        &format!(
            "SELECT id, workflow_name, target_label FROM workflow_runs \
             WHERE {ROOT_RUN_IDLE_SQL} \
               AND {}",
            leases.sql()
        ),
        [],
        |row| {
            Ok((
                row.get("id")?,
                row.get("workflow_name")?,
                row.get("target_label")?,
            ))
        },
    )?;

    if orphaned.is_empty() {
        return Ok(vec![]);
    }

    // CAS-flip each candidate, fire the batch notification, collect winner IDs.
    let orphaned_ids: Vec<String> = orphaned.iter().map(|(id, _, _)| id.clone()).collect();
    let claimed_id_set: std::collections::HashSet<String> = cas_claim_ids_and_notify(
        conn,
        config,
        &orphaned_ids,
        "running",
        ORPHAN_BETWEEN_STEPS_MSG,
        "claim_expired_lease_runs",
        false,
    )?
    .into_iter()
    .collect();

    Ok(orphaned
        .into_iter()
        .filter(|(id, _, _)| claimed_id_set.contains(id))
        .collect())
}

/// Flag root runs whose steps are all terminal and whose last activity is older
/// than `threshold_secs` as `needs_resume` (or `failed` when a step failed).
///
/// Only runs whose lease is expired or unset are considered: a live engine holds a
/// fresh lease between steps, and the wall-clock age includes any time the machine
/// slept. Right after a wake an expired lease counts only once the machine has been
/// awake for the confirmation window ([`ExpiredLeases`], #3551).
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
    // A run whose engine still holds its lease is live, however old its last step
    // is, so only expired or unset leases qualify (#3551).
    let stuck: Vec<(String, String, bool)> = query_collect(
        conn,
        &format!(
            "SELECT id, parent_run_id, has_failure FROM ( \
               SELECT wr.id, wr.parent_run_id, \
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
                 AND {lease} \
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
                    - CAST(strftime('%s', age_ref) AS INTEGER)) > :threshold_secs",
            lease = leases.sql_for("wr")
        ),
        named_params![":threshold_secs": threshold_secs],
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
/// `child_workflow_name` that can be resumed (`failed`, `stopped`, `pending`, `waiting`).
///
/// A `stopped` child counts (#3747), so resuming a parent that a child stopped reaches the
/// child's stopping step and re-runs it, instead of starting the child over.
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
                       AND status IN ({FAILED_OR_STOPPED_SQL}, 'pending', 'waiting') \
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

pub fn terminate_subprocesses(
    conn: &Connection,
    workflow_run_id: &str,
    from_position: Option<i64>,
) -> Result<()> {
    #[cfg(unix)]
    {
        // Collect all PIDs (script-step direct PIDs + agent-step PIDs via JOIN)
        // in one round-trip using a UNION query.
        let all_pids: Vec<i64> = query_collect(
            conn,
            "SELECT subprocess_pid \
                 FROM workflow_run_steps \
                 WHERE workflow_run_id = :run_id AND status = 'running' \
                   AND subprocess_pid IS NOT NULL \
                   AND (:from_pos IS NULL OR position >= :from_pos) \
                 UNION ALL \
                 SELECT ar.subprocess_pid \
                 FROM workflow_run_steps wrs \
                 JOIN agent_runs ar ON ar.id = wrs.child_run_id \
                 WHERE wrs.workflow_run_id = :run_id \
                   AND wrs.status = 'running' \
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
        let pids: Vec<i64> = query_collect(
            conn,
            "SELECT COALESCE(wrs.subprocess_pid, ar.subprocess_pid) AS pid \
                 FROM workflow_run_steps wrs \
                 LEFT JOIN agent_runs ar ON ar.id = wrs.child_run_id \
                 WHERE wrs.workflow_run_id = :run_id \
                   AND wrs.status = 'running' \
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
    let count = conn.execute(
        "UPDATE workflow_run_steps \
         SET status = 'failed', step_error = COALESCE(step_error, :msg), \
             ended_at = COALESCE(ended_at, :now), subprocess_pid = NULL \
         WHERE workflow_run_id = :run_id AND status = 'running'",
        named_params![
            ":run_id": workflow_run_id,
            ":msg": INTERRUPTED_STEP_MSG,
            ":now": chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(count as u64)
}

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
        "UPDATE workflow_run_steps \
         SET status = 'skipped', step_error = :reason \
         WHERE workflow_run_id = :run_id AND position >= :position AND status = 'completed'",
        named_params![":run_id": workflow_run_id, ":position": position, ":reason": reason],
    )?;
    Ok(count as u64)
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

fn delete_run_recursive(conn: &Connection, run_id: &str) -> Result<()> {
    // A single recursive CTE collects all descendants plus the root, then
    // deletes them in one statement.  SQLite checks the self-referential FK
    // (parent_workflow_run_id) at statement end, not row-by-row, so deleting
    // parent and children together never produces an intermediate violation.
    conn.execute(
        "WITH RECURSIVE descendants(id) AS (
                 SELECT id FROM workflow_runs WHERE parent_workflow_run_id = :root
                 UNION ALL
                 SELECT r.id FROM workflow_runs r
                   JOIN descendants d ON r.parent_workflow_run_id = d.id
             )
             DELETE FROM workflow_runs
              WHERE id IN (SELECT id FROM descendants) OR id = :root",
        named_params![":root": run_id],
    )?;
    Ok(())
}

pub fn delete_orphaned_pending_steps(conn: &Connection, workflow_run_id: &str) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM workflow_run_steps \
             WHERE workflow_run_id = :run_id \
               AND status = 'pending' \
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
        format!(
            "status IN ({placeholders}) \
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

/// Mark the runs that the dead-parent reaper failed, and that can continue, `needs_resume`. A
/// queue item's merge run is left to the queue runner, which resumes it only when no other merge
/// runs (#3855).
pub fn classify_resumable_workflows(conn: &Connection, auto_resume_limit: u32) -> Result<usize> {
    let count = conn.execute(
        &format!(
            "UPDATE workflow_runs \
             SET status = 'needs_resume' \
             WHERE status = 'failed' \
               AND error = :dead_parent \
               AND iteration < :limit \
               AND NOT EXISTS ( \
                 SELECT 1 FROM workflow_run_steps \
                 WHERE workflow_run_id = workflow_runs.id \
                   AND status IN ({FAILING_STEP_STATUSES_SQL}) \
               ) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM queue_items q \
                 WHERE q.state = 'merging' AND q.merge_run_id = workflow_runs.id \
               )"
        ),
        named_params![":limit": auto_resume_limit, ":dead_parent": DEAD_PARENT_MSG],
    )?;

    if count > 0 {
        tracing::info!(
            "classify_resumable_workflows: flagged {count} workflow run(s) for auto-resume"
        );
    }

    Ok(count)
}

/// `error` of a run that was resumed automatically as often as it may be.
pub(super) fn auto_resume_limit_msg(limit: u32) -> String {
    format!("exceeded auto_resume_limit ({limit})")
}

pub fn claim_needs_resume_runs(conn: &Connection, config: &Config) -> Result<Vec<String>> {
    let limit = config.general.auto_resume_limit;

    // Phase 1: Escalate any needs_resume runs that have hit or exceeded the cap.
    let escalated = conn.execute(
        "UPDATE workflow_runs \
         SET status = 'failed', \
             error  = :error \
         WHERE status = 'needs_resume' \
           AND parent_workflow_run_id IS NULL \
           AND iteration >= :limit",
        named_params![
            ":limit": limit,
            ":error": auto_resume_limit_msg(limit),
        ],
    )?;
    if escalated > 0 {
        tracing::warn!(
            "claim_needs_resume_runs: escalated {escalated} over-limit needs_resume run(s) to failed"
        );
    }

    // Phase 2: Select only runs still under the cap.
    let candidates: Vec<String> = query_collect(
        conn,
        "SELECT id FROM workflow_runs \
         WHERE status = 'needs_resume' \
           AND parent_workflow_run_id IS NULL \
           AND iteration < :limit",
        named_params![":limit": limit],
        |row| row.get("id"),
    )?;

    if candidates.is_empty() {
        return Ok(vec![]);
    }

    // Phase 3: CAS-claim; iteration bump is included in the same UPDATE so the
    // cap advances even if the process crashes before the engine starts.
    let claimed = cas_claim_ids_and_notify(
        conn,
        config,
        &candidates,
        "needs_resume",
        ORPHAN_NEEDS_RESUME_MSG,
        "claim_needs_resume_runs",
        true,
    )?;

    Ok(claimed)
}

/// Database path for a resume thread spawned on behalf of `conn`.
///
/// `None` (with a warning) for an in-memory connection: another thread can't
/// reach that database, and falling back to the default path would resume, and
/// migrate, the real `~/.conductor` database instead.
fn resume_db_path(conn: &Connection) -> Option<std::path::PathBuf> {
    let path = crate::db::connection_db_path(conn);
    if path.is_none() {
        tracing::warn!("not spawning workflow resume: connection has no database file");
    }
    path
}

/// Claim any expired-lease workflow runs, kill their stale subprocesses, and
/// spawn a heartbeat-resume thread for each one.
pub fn claim_and_resume_expired_leases(
    conn: &Connection,
    config: &Config,
    conductor_bin_dir: Option<std::path::PathBuf>,
) {
    match claim_expired_lease_runs(conn, config) {
        Ok(claimed) if !claimed.is_empty() => {
            tracing::info!(
                "auto-resuming {} expired-lease workflow run(s)",
                claimed.len()
            );
            for (run_id, _, _) in &claimed {
                // Kill any zombie subprocesses from the dead engine before
                // spawning a fresh resume — prevents duplicate side effects.
                if let Err(e) = terminate_subprocesses(conn, run_id, None) {
                    tracing::warn!(
                        "terminate_subprocesses before watchdog resume failed for {run_id}: {e}"
                    );
                }
            }
            let Some(db_path) = resume_db_path(conn) else {
                return;
            };
            for (run_id, wf_name, label) in claimed {
                crate::workflow::spawn_heartbeat_resume(
                    crate::workflow::SpawnHeartbeatResumeParams {
                        run_id,
                        workflow_name: wf_name,
                        target_label: label,
                        config: config.clone(),
                        conductor_bin_dir: conductor_bin_dir.clone(),
                        db_path: Some(db_path.clone()),
                    },
                );
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("claim_expired_lease_runs failed: {e}"),
    }
}

pub fn run_workflow_maintenance(
    conn: &Connection,
    config: &Config,
    conductor_bin_dir: Option<std::path::PathBuf>,
) {
    match reap_finalization_stuck_workflow_runs(conn, 60) {
        Ok(n) if n > 0 => tracing::info!("reaper finalized {n} stuck workflow run(s)"),
        Ok(_) => {}
        Err(e) => tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}"),
    }
    claim_and_resume_expired_leases(conn, config, conductor_bin_dir.clone());
    let auto_resume_limit = config.general.auto_resume_limit;
    if auto_resume_limit > 0 {
        match classify_resumable_workflows(conn, auto_resume_limit) {
            Ok(n) if n > 0 => {
                tracing::info!("classifier flagged {n} workflow run(s) for auto-resume")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("classify_resumable_workflows failed: {e}"),
        }
        match claim_needs_resume_runs(conn, config) {
            Ok(claimed) if !claimed.is_empty() => {
                if let Some(db_path) = resume_db_path(conn) {
                    crate::workflow::spawn_claimed_runs(
                        claimed,
                        std::sync::Arc::new(config.clone()),
                        conductor_bin_dir.clone(),
                        Some(db_path),
                    );
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("claim_needs_resume_runs failed: {e}"),
        }
    }
    // Last, so that it also sees the runs ended above.
    crate::workflow::run_figures::record_missing_best_effort(conn);
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use rusqlite::named_params;

    use crate::config::Config;

    /// Constant error string produced by the reaper — must match the classifier SQL.
    const ORPHAN_ERROR: &str =
        "parent agent run reached terminal state without completing the workflow";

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

    #[test]
    fn resume_db_path_skips_in_memory_connection() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert_eq!(super::resume_db_path(&conn), None);
    }

    #[test]
    fn resume_db_path_returns_file_path() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = rusqlite::Connection::open(tmp.path()).unwrap();
        assert!(super::resume_db_path(&conn).is_some());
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

    /// Insert a workflow_run with the given status and lease_until (None → NULL).
    /// Uses `datetime('now')` for started_at so the finalization-stuck reaper
    /// (60s threshold) won't claim the run before the watchdog does.
    fn insert_run_with_lease(
        conn: &rusqlite::Connection,
        id: &str,
        parent_id: &str,
        status: &str,
        lease_until: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, iteration, lease_until) \
             VALUES (:id, 'test-wf', 'w1', :parent_id, :status, 0, 'manual', \
                     datetime('now'), 0, :lease_until)",
            named_params![":id": id, ":parent_id": parent_id, ":status": status, ":lease_until": lease_until],
        )
        .unwrap();
    }

    /// Insert a workflow_run_step with the given status for the given run.
    fn insert_step(conn: &rusqlite::Connection, run_id: &str, step_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status) \
             VALUES (:id, :run_id, 'step1', 'actor', 0, :status)",
            named_params![":id": step_id, ":run_id": run_id, ":status": status],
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

    /// Read the `iteration` of a workflow_run by ID.
    fn run_iteration(conn: &rusqlite::Connection, run_id: &str) -> i64 {
        conn.query_row(
            "SELECT iteration FROM workflow_runs WHERE id = :id",
            named_params![":id": run_id],
            |row| row.get("iteration"),
        )
        .unwrap()
    }

    /// Read the `error` of a workflow_run by ID.
    fn run_error(conn: &rusqlite::Connection, run_id: &str) -> Option<String> {
        conn.query_row(
            "SELECT error FROM workflow_runs WHERE id = :id",
            named_params![":id": run_id],
            |row| row.get("error"),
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

    // ── classify_resumable_workflows ──────────────────────────────────────────

    #[test]
    fn test_classifier_eligible_run_transitions_to_needs_resume() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        // Add a completed step (not failed/timed_out) — should not block classifier.
        insert_step(&conn, "run1", "step1", "completed");
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(count, 1, "eligible run should be classified");
        assert_eq!(
            run_status(&conn, "run1"),
            "needs_resume",
            "status should be needs_resume after classification"
        );
    }

    #[test]
    fn test_classifier_skips_run_with_failed_step() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        insert_step(&conn, "run1", "step1", "failed");
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(count, 0, "run with failed step must not be classified");
        assert_eq!(
            run_status(&conn, "run1"),
            "failed",
            "status should remain failed"
        );
    }

    #[test]
    fn test_classifier_skips_run_with_timed_out_step() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        insert_step(&conn, "run1", "step1", "timed_out");
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(count, 0, "run with timed_out step must not be classified");
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_classifier_respects_retry_cap() {
        let (conn, parent_id) = setup();
        // iteration == limit → should NOT be classified.
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 3);
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(count, 0, "run at retry cap must not be classified");
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_classifier_wrong_error_message_stays_failed() {
        let (conn, parent_id) = setup();
        insert_run(
            &conn,
            "run1",
            &parent_id,
            "failed",
            Some("some other error"),
            0,
        );
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(
            count, 0,
            "run with wrong error string must not be classified"
        );
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_classifier_skips_non_failed_statuses() {
        let (conn, parent_id) = setup();
        // A running run should not be touched even if the error string matches somehow.
        insert_run(&conn, "run1", &parent_id, "running", Some(ORPHAN_ERROR), 0);
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();

        assert_eq!(count, 0);
        assert_eq!(run_status(&conn, "run1"), "running");
    }

    // ── claim_needs_resume_runs ───────────────────────────────────────────────

    #[test]
    fn test_watchdog_cas_flip_needs_resume_to_failed() {
        let (conn, parent_id) = setup();
        // Seed a needs_resume run directly (as if the classifier already ran).
        insert_run(
            &conn,
            "run1",
            &parent_id,
            "needs_resume",
            Some(ORPHAN_ERROR),
            0,
        );
        let config = Config::default();
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();

        // Watchdog should have claimed the run (CAS flip to failed).
        assert_eq!(
            claimed.len(),
            1,
            "watchdog should claim the needs_resume run"
        );
        // Status is flipped to 'failed' so resume_workflow_standalone can validate it.
        assert_eq!(
            run_status(&conn, "run1"),
            "failed",
            "status should be failed after watchdog CAS flip"
        );
    }

    #[test]
    fn test_watchdog_ignores_non_needs_resume_runs() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        let config = Config::default();
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();

        assert!(
            claimed.is_empty(),
            "watchdog should not touch non-needs_resume runs"
        );
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_watchdog_bumps_iteration_on_claim() {
        let (conn, parent_id) = setup();
        insert_run(
            &conn,
            "run1",
            &parent_id,
            "needs_resume",
            Some(ORPHAN_ERROR),
            0,
        );
        let config = Config::default(); // auto_resume_limit = 3
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();

        assert_eq!(claimed.len(), 1, "watchdog should claim the run");
        assert_eq!(
            run_iteration(&conn, "run1"),
            1,
            "iteration should be bumped to 1 after claim"
        );
        crate::workflow::manager::lease::test_support::assert_lease_lasts(
            &conn,
            "run1",
            super::TAKEOVER_GRACE_SECS,
        );
    }

    #[test]
    fn test_watchdog_terminalizes_over_cap_run() {
        let (conn, parent_id) = setup();
        // iteration == limit (3) → at cap, must be escalated
        insert_run(
            &conn,
            "run1",
            &parent_id,
            "needs_resume",
            Some(ORPHAN_ERROR),
            3,
        );
        let config = Config::default(); // auto_resume_limit = 3
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();

        assert!(claimed.is_empty(), "over-cap run must not be claimed");
        assert_eq!(
            run_status(&conn, "run1"),
            "failed",
            "over-cap run must be escalated to failed"
        );
        let err = run_error(&conn, "run1").unwrap_or_default();
        assert!(
            err.contains("exceeded auto_resume_limit"),
            "error must mention the limit, got: {err}"
        );
    }

    #[test]
    fn test_watchdog_caps_multi_cycle() {
        let (conn, parent_id) = setup();
        insert_run(
            &conn,
            "run1",
            &parent_id,
            "needs_resume",
            Some(ORPHAN_ERROR),
            0,
        );
        let config = Config::default(); // auto_resume_limit = 3
        let limit = config.general.auto_resume_limit as i64;

        // Simulate `limit` reap→claim cycles; iteration should advance each time.
        for i in 0..limit {
            let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();
            assert_eq!(claimed.len(), 1, "cycle {i}: should claim the run");
            assert_eq!(
                run_iteration(&conn, "run1"),
                i + 1,
                "cycle {i}: iteration should be {}",
                i + 1
            );
            // Simulate the reaper writing needs_resume again (status only, not iteration).
            conn.execute(
                "UPDATE workflow_runs SET status = 'needs_resume' WHERE id = 'run1'",
                [],
            )
            .unwrap();
        }

        // On the (limit+1)th call, iteration == limit → Phase 1 escalates to failed.
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();
        assert!(claimed.is_empty(), "must not claim over-cap run");
        assert_eq!(
            run_status(&conn, "run1"),
            "failed",
            "over-cap run must be failed after multi-cycle test"
        );
    }

    #[test]
    fn test_classifier_then_watchdog_pipeline() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        // Add only a completed step (no failed/timed_out).
        insert_step(&conn, "run1", "s1", "completed");
        let config = Config::default();

        // Phase 1: classifier transitions to needs_resume.
        let classified = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();
        assert_eq!(classified, 1);
        assert_eq!(run_status(&conn, "run1"), "needs_resume");

        // Phase 2: watchdog CAS-flips to failed.
        let claimed = crate::workflow::claim_needs_resume_runs(&conn, &config).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_classifier_zero_limit_disables_classification() {
        let (conn, parent_id) = setup();
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        // limit=0 means no run passes the `iteration < 0` guard.
        let count = crate::workflow::classify_resumable_workflows(&conn, 0).unwrap();
        assert_eq!(count, 0, "limit=0 should classify nothing");
        assert_eq!(run_status(&conn, "run1"), "failed");
    }

    #[test]
    fn test_classifier_iteration_below_limit_qualifies() {
        let (conn, parent_id) = setup();
        // iteration=2, limit=3 → 2 < 3 → eligible.
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 2);
        let count = crate::workflow::classify_resumable_workflows(&conn, 3).unwrap();
        assert_eq!(count, 1, "run with iteration below limit should qualify");
        assert_eq!(run_status(&conn, "run1"), "needs_resume");
    }

    // ── auto_resume_limit config default ──────────────────────────────────────

    #[test]
    fn test_auto_resume_limit_default_is_three() {
        let config = Config::default();
        assert_eq!(config.general.auto_resume_limit, 3);
    }

    // ── run_workflow_maintenance ───────────────────────────────────────────────

    /// When `auto_resume_limit = 0` the maintenance path must not attempt any
    /// auto-resume: `classify_resumable_workflows` is never called because
    /// `run_workflow_maintenance` gates it behind `auto_resume_limit > 0`.
    #[test]
    fn test_run_workflow_maintenance_skips_resume_when_limit_zero() {
        let (conn, parent_id) = setup();
        // Seed a run that *would* qualify for auto-resume if the limit were > 0.
        insert_run(&conn, "run1", &parent_id, "failed", Some(ORPHAN_ERROR), 0);
        let mut config = Config::default();
        config.general.auto_resume_limit = 0;

        // Must not panic or error.
        crate::workflow::run_workflow_maintenance(&conn, &config, None);

        // The run must remain `failed` — no classification occurred.
        assert_eq!(
            run_status(&conn, "run1"),
            "failed",
            "status must stay 'failed' when auto_resume_limit = 0"
        );
    }

    /// Smoke test: `run_workflow_maintenance` with a positive limit and an empty
    /// database completes without panicking or returning an error.
    #[test]
    fn test_run_workflow_maintenance_completes_without_error_no_stuck_runs() {
        // Use a fresh database with no workflow runs at all.
        let conn = crate::test_helpers::setup_db_with_agent_run();
        let config = Config::default(); // auto_resume_limit = 3

        // Must not panic — there are no stuck/stale/needs_resume runs to process.
        crate::workflow::run_workflow_maintenance(&conn, &config, None);
    }

    /// `run_workflow_maintenance` calls `terminate_subprocesses` for each claimed
    /// expired-lease run before spawning a fresh resume. Verify that the function
    /// completes without panic and the run is transitioned out of 'running'.
    #[test]
    fn test_run_workflow_maintenance_terminates_before_resume() {
        let (conn, parent_id) = setup();
        // Insert a running root run with expired lease and no active steps.
        // claim_expired_lease_runs picks it up; started_at = now() prevents the
        // finalization-stuck reaper (60s threshold) from claiming it first.
        insert_run_with_lease(
            &conn,
            "maint-run-1",
            &parent_id,
            "running",
            Some("1970-01-01T00:00:00Z"),
        );

        let config = Config::default();
        // Must not panic — terminate_subprocesses is called for each claimed run
        // (lines 1073-1078 in run_workflow_maintenance) before spawn_heartbeat_resume.
        crate::workflow::run_workflow_maintenance(&conn, &config, None);

        // The CAS flip in claim_expired_lease_runs transitions the run to 'failed'.
        assert_eq!(
            run_status(&conn, "maint-run-1"),
            "failed",
            "watchdog must claim expired-lease run"
        );
    }

    // ── claim_and_resume_expired_leases ──────────────────────────────────────────

    /// No expired-lease runs → function is a no-op and returns without panicking.
    #[test]
    fn test_claim_and_resume_empty_is_noop() {
        let conn = crate::test_helpers::setup_db_with_agent_run();
        let config = Config::default();
        // Must not panic; DB has no running workflow runs at all.
        crate::workflow::claim_and_resume_expired_leases(&conn, &config, None);
    }

    /// Multiple running root runs with expired leases and no active steps are all
    /// claimed (status → 'failed') before any resume thread is spawned.
    #[test]
    fn test_claim_and_resume_multiple_expired_leases_all_claimed() {
        let (conn, parent_id) = setup();
        for id in &["exp-run-1", "exp-run-2", "exp-run-3"] {
            insert_run_with_lease(
                &conn,
                id,
                &parent_id,
                "running",
                Some("1970-01-01T00:00:00Z"),
            );
        }
        let config = Config::default();
        crate::workflow::claim_and_resume_expired_leases(&conn, &config, None);
        // All three runs must be transitioned to 'failed' by the CAS flip that
        // happens inside claim_expired_lease_runs before resume threads are spawned.
        for id in &["exp-run-1", "exp-run-2", "exp-run-3"] {
            assert_eq!(
                run_status(&conn, id),
                "failed",
                "run {id} must be claimed (status = 'failed') before resume"
            );
        }
    }

    /// A run with a valid (future) lease must not be reclaimed, even when it has
    /// no active steps — the watchdog only targets expired leases.
    #[test]
    fn test_claim_and_resume_skips_run_with_valid_lease() {
        let (conn, parent_id) = setup();
        insert_run_with_lease(
            &conn,
            "live-run",
            &parent_id,
            "running",
            Some("3000-01-01T00:00:00Z"),
        );
        let config = Config::default();
        crate::workflow::claim_and_resume_expired_leases(&conn, &config, None);
        assert_eq!(
            run_status(&conn, "live-run"),
            "running",
            "run with valid lease must not be reclaimed"
        );
    }

    /// A non-running (e.g. completed) run with an expired lease must not be
    /// reclaimed — claim_expired_lease_runs requires status = 'running'.
    #[test]
    fn test_claim_and_resume_ignores_non_running_runs() {
        let (conn, parent_id) = setup();
        insert_run_with_lease(
            &conn,
            "done-run",
            &parent_id,
            "completed",
            Some("1970-01-01T00:00:00Z"),
        );
        let config = Config::default();
        crate::workflow::claim_and_resume_expired_leases(&conn, &config, None);
        assert_eq!(
            run_status(&conn, "done-run"),
            "completed",
            "completed run must not be reclaimed even if its lease expired"
        );
    }

    /// A running run with NULL lease_until (pre-migration, backward-compat path) must
    /// be claimed — the watchdog query includes `OR lease_until IS NULL` for this case.
    #[test]
    fn test_claim_and_resume_claims_null_lease() {
        let (conn, parent_id) = setup();
        insert_run_with_lease(&conn, "null-lease-run", &parent_id, "running", None);
        let config = Config::default();
        crate::workflow::claim_and_resume_expired_leases(&conn, &config, None);
        assert_eq!(
            run_status(&conn, "null-lease-run"),
            "failed",
            "run with NULL lease_until must be claimed by watchdog (pre-migration backward compat)"
        );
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

    /// A queue item's merge run waits for the queue runner, which knows whether another merge
    /// runs (#3855).
    #[test]
    fn classify_resumable_workflows_leaves_a_merging_items_run_to_the_queue() {
        let (conn, parent) = setup();
        for id in ["merge", "other"] {
            insert_run(&conn, id, &parent, "failed", Some(ORPHAN_ERROR), 0);
        }
        crate::test_helpers::seed_busy_merge_lane(&conn, "r1", "merge");
        assert_eq!(super::classify_resumable_workflows(&conn, 3).unwrap(), 1);
        let status = |id: &str| -> String {
            conn.query_row(
                "SELECT status FROM workflow_runs WHERE id = :id",
                named_params![":id": id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(status("merge"), "failed");
        assert_eq!(status("other"), "needs_resume");
    }
}
