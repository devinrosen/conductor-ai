use std::collections::HashMap;

use chrono::{DateTime, Utc};
use runkon_flow::traits::persistence::RunStatusWrite;
use runkon_queue::cancel::is_held;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde_json;

use super::usage_resume::{release_ended_lease, CLEAR_USAGE_LIMIT_SET};
use crate::agent::AgentManager;
use crate::error::{ConductorError, Result};
use crate::queue::run_ops::cancel_through_ops;

use crate::workflow::run_figures::{
    close_pool_waits, close_usage_waits, record_best_effort, record_stopped_gap,
};
use crate::workflow::types::ConductorWorkflowRun;
use crate::workflow::{extract_workflow_title, WorkflowRun};
use crate::workflow::{WorkflowRunStatus, WorkflowStepStatus};

pub fn create_workflow_run(
    conn: &Connection,
    workflow_name: &str,
    worktree_id: Option<&str>,
    parent_run_id: &str,
    dry_run: bool,
    trigger: &str,
    definition_snapshot: Option<&str>,
) -> Result<ConductorWorkflowRun> {
    create_workflow_run_at(
        conn,
        workflow_name,
        worktree_id,
        parent_run_id,
        dry_run,
        trigger,
        definition_snapshot,
        Utc::now(),
    )
}

/// [`create_workflow_run`], started at `now`.
#[allow(clippy::too_many_arguments)]
pub fn create_workflow_run_at(
    conn: &Connection,
    workflow_name: &str,
    worktree_id: Option<&str>,
    parent_run_id: &str,
    dry_run: bool,
    trigger: &str,
    definition_snapshot: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ConductorWorkflowRun> {
    create_workflow_run_with_targets_at(
        conn,
        workflow_name,
        worktree_id,
        None,
        None,
        parent_run_id,
        dry_run,
        trigger,
        definition_snapshot,
        None,
        None,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn create_workflow_run_with_targets(
    conn: &Connection,
    workflow_name: &str,
    worktree_id: Option<&str>,
    ticket_id: Option<&str>,
    repo_id: Option<&str>,
    parent_run_id: &str,
    dry_run: bool,
    trigger: &str,
    definition_snapshot: Option<&str>,
    parent_workflow_run_id: Option<&str>,
    target_label: Option<&str>,
) -> Result<ConductorWorkflowRun> {
    create_workflow_run_with_targets_at(
        conn,
        workflow_name,
        worktree_id,
        ticket_id,
        repo_id,
        parent_run_id,
        dry_run,
        trigger,
        definition_snapshot,
        parent_workflow_run_id,
        target_label,
        Utc::now(),
    )
}

/// [`create_workflow_run_with_targets`], started at `now`.
#[allow(clippy::too_many_arguments)]
pub fn create_workflow_run_with_targets_at(
    conn: &Connection,
    workflow_name: &str,
    worktree_id: Option<&str>,
    ticket_id: Option<&str>,
    repo_id: Option<&str>,
    parent_run_id: &str,
    dry_run: bool,
    trigger: &str,
    definition_snapshot: Option<&str>,
    parent_workflow_run_id: Option<&str>,
    target_label: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ConductorWorkflowRun> {
    let id = crate::new_id();
    let now = now.to_rfc3339();

    let workflow_title = extract_workflow_title(definition_snapshot);
    conn.execute(
        "INSERT INTO workflow_runs (id, workflow_name, worktree_id, ticket_id, repo_id, \
             parent_run_id, status, dry_run, trigger, started_at, definition_snapshot, \
             parent_workflow_run_id, target_label, workflow_title) \
             VALUES (:id, :workflow_name, :worktree_id, :ticket_id, :repo_id, :parent_run_id, \
             :status, :dry_run, :trigger, :started_at, :definition_snapshot, \
             :parent_workflow_run_id, :target_label, :workflow_title)",
        named_params![
            ":id": id,
            ":workflow_name": workflow_name,
            ":worktree_id": worktree_id,
            ":ticket_id": ticket_id,
            ":repo_id": repo_id,
            ":parent_run_id": parent_run_id,
            ":status": "pending",
            ":dry_run": dry_run as i64,
            ":trigger": trigger,
            ":started_at": now,
            ":definition_snapshot": definition_snapshot,
            ":parent_workflow_run_id": parent_workflow_run_id,
            ":target_label": target_label,
            ":workflow_title": workflow_title,
        ],
    )?;
    Ok(ConductorWorkflowRun {
        run: WorkflowRun {
            id,
            workflow_name: workflow_name.to_string(),
            parent_run_id: parent_run_id.to_string(),
            status: WorkflowRunStatus::Pending,
            dry_run,
            trigger: trigger.to_string(),
            started_at: now,
            ended_at: None,
            result_summary: None,
            error: None,
            definition_snapshot: definition_snapshot.map(String::from),
            inputs: HashMap::new(),
            parent_workflow_run_id: parent_workflow_run_id.map(String::from),
            iteration: 0,
            waiting_on: None,
            workflow_title,
            total_duration_ms: None,
            extensions: Default::default(),
            dismissed: false,
            pause: None,
            owner_token: None,
            lease_until: None,
            generation: 0,
        },
        worktree_id: worktree_id.map(String::from),
        ticket_id: ticket_id.map(String::from),
        repo_id: repo_id.map(String::from),
        target_label: target_label.map(String::from),
        default_bot_name: None,
        usage_limit: None,
        stop_reason: None,
        refused: None,
        figures: Default::default(),
        releases_milestone: None,
        pull_request: None,
        replaced_by: None,
        waits_so_far: Default::default(),
    })
}

pub fn set_workflow_run_iteration(conn: &Connection, run_id: &str, iteration: i64) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET iteration = :iteration WHERE id = :id",
        named_params![":iteration": iteration, ":id": run_id],
    )?;
    Ok(())
}

pub fn set_workflow_run_default_bot_name(
    conn: &Connection,
    run_id: &str,
    bot_name: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET default_bot_name = :bot_name WHERE id = :id",
        named_params![":bot_name": bot_name, ":id": run_id],
    )?;
    Ok(())
}

/// The pipeline base a run resolved at start (#3543), as recorded on its row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecordedPipeline {
    pub base_version: String,
    pub base_sha256: String,
    /// Repo files (relative to `.conductor/`) that shadow a base file.
    pub overrides: Vec<String>,
}

/// Record the pipeline a run resolved. A run without a base records nothing (NULL columns).
pub fn set_workflow_run_pipeline(
    conn: &Connection,
    run_id: &str,
    pipeline: &crate::pipeline::RunPipeline,
) -> Result<()> {
    let (Some(version), Some(sha)) = (pipeline.base_version(), pipeline.base_sha256()) else {
        return Ok(());
    };
    let overrides = serde_json::to_string(&pipeline.overrides).map_err(|e| {
        ConductorError::Workflow(format!("Failed to serialize pipeline overrides: {e}"))
    })?;
    conn.execute(
        "UPDATE workflow_runs SET pipeline_base_version = :version, \
         pipeline_base_sha256 = :sha, pipeline_overrides = :overrides WHERE id = :id",
        named_params![":version": version, ":sha": sha, ":overrides": overrides, ":id": run_id],
    )?;
    Ok(())
}

/// Record a base a run moved to after it started: the first pin of a run that had none
/// (#3618, `expected = None`) or a newer pin its worktree set (#3663, `expected` = the base
/// the run used until now). Writes only while the row still records `expected`, so a
/// concurrent follower (a child in the same worktree) is never overwritten blindly. Returns
/// whether it wrote the row.
pub fn record_followed_workflow_run_pipeline(
    conn: &Connection,
    run_id: &str,
    pipeline: &crate::pipeline::RunPipeline,
    expected: Option<&str>,
) -> Result<bool> {
    let (Some(version), Some(sha)) = (pipeline.base_version(), pipeline.base_sha256()) else {
        return Ok(false);
    };
    let overrides = serde_json::to_string(&pipeline.overrides).map_err(|e| {
        ConductorError::Workflow(format!("Failed to serialize pipeline overrides: {e}"))
    })?;
    let n = conn.execute(
        "UPDATE workflow_runs SET pipeline_base_version = :version, \
         pipeline_base_sha256 = :sha, pipeline_overrides = :overrides \
         WHERE id = :id AND pipeline_base_version IS :expected",
        named_params![
            ":version": version,
            ":sha": sha,
            ":overrides": overrides,
            ":id": run_id,
            ":expected": expected,
        ],
    )?;
    Ok(n > 0)
}

/// The pipeline base recorded on a run; `None` for a run without one.
pub fn get_workflow_run_pipeline(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<RecordedPipeline>> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT pipeline_base_version, pipeline_base_sha256, pipeline_overrides \
             FROM workflow_runs WHERE id = :id",
            named_params![":id": run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((Some(base_version), Some(base_sha256), overrides)) => Some(RecordedPipeline {
            base_version,
            base_sha256,
            overrides: match overrides {
                None => Vec::new(),
                Some(j) => serde_json::from_str(&j).unwrap_or_else(|e| {
                    tracing::warn!(
                        run_id,
                        error = %e,
                        "workflow run has an unparsable pipeline_overrides value; treating it as empty"
                    );
                    Vec::new()
                }),
            },
        }),
        _ => None,
    })
}

pub fn set_workflow_run_inputs(
    conn: &Connection,
    run_id: &str,
    inputs: &HashMap<String, String>,
) -> Result<()> {
    let inputs_json = serde_json::to_string(inputs).map_err(|e| {
        ConductorError::Workflow(format!("Failed to serialize workflow inputs: {e}"))
    })?;
    conn.execute(
        "UPDATE workflow_runs SET inputs = :inputs_json WHERE id = :id",
        named_params![":inputs_json": inputs_json, ":id": run_id],
    )?;
    Ok(())
}

/// Grace period a resumed run's lease gets before its engine takes it over.
pub(crate) const RESUME_GRACE_LEASE_SECS: i64 = 60;

/// Move a run back to `running` for resume, holding it with an unowned grace
/// lease until the engine acquires its own.
///
/// Without the lease, the run is `running` with an expired (or null) lease
/// until the engine starts, and `reap_workflow_runs_with_dead_parent` in any
/// conductor process can fail it in that window: a resumed run's
/// `parent_run_id` usually points at an agent run that is already terminal.
/// `owner_token` is cleared so `acquire_lease` (which accepts a null owner)
/// succeeds immediately, bumping `generation` and fencing any old engine. See #3076.
///
/// The status reset and the lease are written in one transaction, so another
/// process's reaper never sees the run `running` without the grace lease.
///
/// The gate the run waited at stays in `blocked_on`: from it the engine knows a rejection that was
/// given while no engine ran, and clears it.
///
/// A paused run (#3911) keeps its `blocked_on` too: by it the engine knows that the run was paused
/// and ends the pause request. Without it the resumed run would pause again before its first step.
///
/// This is conductor's own write on conductor-owned tables, made only on the resume path after
/// `validate_resume_preconditions` and just before `FlowEngine::resume`, which takes the
/// `running` run over (runkon's own reopen is `reopen_ended_run`). It never reopens a
/// `completed` or `cancelled` run, which runkon 0.16+ treats as final (#3982).
///
/// Because the engine then finds nothing to reopen, what `reopen_ended_run_at` writes about waits
/// is written here, in the same transaction: the gap since a `failed` or `stopped` run ended, and
/// the end of the waits that are still open.
pub fn mark_run_resuming(conn: &Connection, workflow_run_id: &str) -> Result<()> {
    mark_run_resuming_at(conn, workflow_run_id, Utc::now())
}

/// [`mark_run_resuming`] at `now`.
pub fn mark_run_resuming_at(
    conn: &Connection,
    workflow_run_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let lease_now = now.to_rfc3339();
    let now = lease_now.as_str();
    // First, while the row still has the status and the end the run ended with.
    record_stopped_gap(&tx, workflow_run_id, now)?;
    let changed = tx.execute(
        "UPDATE workflow_runs SET status = :status, result_summary = NULL, ended_at = NULL, \
             blocked_on = CASE WHEN json_valid(blocked_on) \
                 AND json_extract(blocked_on, '$.type') IN ('person', 'automatic', 'paused') \
               THEN blocked_on END, \
             error = NULL, total_cost_usd = NULL, total_duration_ms = NULL \
         WHERE id = :id AND status NOT IN ('completed', 'cancelled')",
        named_params![":status": WorkflowRunStatus::Running, ":id": workflow_run_id],
    )?;
    if changed == 0 {
        let status = super::queries::get_workflow_run_status(&tx, workflow_run_id)?;
        return Err(ConductorError::Workflow(match status {
            Some(status) => format!(
                "Cannot resume workflow run {workflow_run_id}: it is {status}, which is final"
            ),
            None => format!("Workflow run not found: {workflow_run_id}"),
        }));
    }
    tx.execute(
        &format!(
            "UPDATE workflow_runs SET owner_token = NULL, \
                 lease_until = datetime(:now, '+' || :grace || ' seconds'), \
                 {CLEAR_USAGE_LIMIT_SET} \
             WHERE id = :id"
        ),
        named_params![
            ":now": now,
            ":grace": RESUME_GRACE_LEASE_SECS,
            ":id": workflow_run_id
        ],
    )?;
    // The pause for a usage limit ends here, and so does the wait of a run that was suspended for
    // a pool place, or whose engine died in one.
    close_usage_waits(&tx, workflow_run_id, now)?;
    close_pool_waits(&tx, workflow_run_id, now)?;
    tx.commit()?;
    Ok(())
}

/// Mark the `pending` run `workflow_run_id`, which no engine has taken, `running` for the engine
/// about to drive it, under the grace lease of [`mark_run_resuming`] (#4020). False, with nothing
/// changed, when the run isn't pending or has an owner: of two processes told to start one run,
/// only the first does.
pub fn claim_pending_run(conn: &Connection, workflow_run_id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE workflow_runs SET status = 'running', \
             lease_until = datetime('now', '+' || :grace || ' seconds') \
         WHERE id = :id AND status = 'pending' AND owner_token IS NULL",
        named_params![":grace": RESUME_GRACE_LEASE_SECS, ":id": workflow_run_id],
    )?;
    Ok(n > 0)
}

/// Renew the unowned grace lease of the `running` run `workflow_run_id` for another
/// [`RESUME_GRACE_LEASE_SECS`], for the process that started the run and is still building its
/// engine (#4441). The engine takes the lease only once it is built, which on a busy machine can
/// take longer than the grace lease of [`claim_pending_run`] or [`mark_run_resuming`] lasts.
///
/// False, with nothing changed, once an engine owns the run or the run is no longer `running`
/// (it ended, or a reaper flagged it): the start is over, and the caller stops renewing.
pub(crate) fn renew_start_lease(conn: &Connection, workflow_run_id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE workflow_runs SET lease_until = datetime('now', '+' || :grace || ' seconds') \
         WHERE id = :id AND owner_token IS NULL AND status = 'running'",
        named_params![":grace": RESUME_GRACE_LEASE_SECS, ":id": workflow_run_id],
    )?;
    Ok(n > 0)
}

/// `Waiting` is only entered through [`set_waiting_on`], which also records what the run
/// waits for.
fn reject_waiting_status(status: &WorkflowRunStatus) -> Result<()> {
    if matches!(status, WorkflowRunStatus::Waiting) {
        return Err(ConductorError::InvalidInput(
            "Use set_waiting_on() to transition to Waiting status".into(),
        ));
    }
    Ok(())
}

pub fn update_workflow_status(
    conn: &Connection,
    workflow_run_id: &str,
    status: WorkflowRunStatus,
    result_summary: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    update_workflow_status_at(
        conn,
        workflow_run_id,
        status,
        result_summary,
        error,
        Utc::now(),
    )
}

/// [`update_workflow_status`] at `now`.
pub fn update_workflow_status_at(
    conn: &Connection,
    workflow_run_id: &str,
    status: WorkflowRunStatus,
    result_summary: Option<&str>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    reject_waiting_status(&status)?;
    write_status(
        conn,
        workflow_run_id,
        &status,
        result_summary,
        error,
        None,
        now,
    )?;
    Ok(())
}

/// Write a run's status, only while it is `only_from` when that is given. Returns the rows
/// changed.
fn write_status(
    conn: &Connection,
    workflow_run_id: &str,
    status: &WorkflowRunStatus,
    result_summary: Option<&str>,
    error: Option<&str>,
    only_from: Option<&WorkflowRunStatus>,
    now: DateTime<Utc>,
) -> Result<usize> {
    let now = now.to_rfc3339();
    let ended_at = status.is_terminal().then_some(now.as_str());

    // Always clear blocked_on — the only way to enter Waiting (which sets
    // blocked_on) is through set_waiting_on().
    let changed = crate::db::with_savepoint(conn, "write_run_status", || {
        let changed = conn.execute(
            "UPDATE workflow_runs SET status = :status, result_summary = :result_summary, \
                 ended_at = :ended_at, blocked_on = NULL, error = :error \
             WHERE id = :id AND (:only_from IS NULL OR status = :only_from)",
            named_params![
                ":status": status,
                ":result_summary": result_summary,
                ":ended_at": ended_at,
                ":error": error,
                ":id": workflow_run_id,
                ":only_from": only_from,
            ],
        )?;
        if changed > 0 {
            close_pool_waits(conn, workflow_run_id, &now)?;
            // A run's end can let its queue item move on (#4130).
            if status.is_terminal() {
                crate::db::raise_wake(conn)?;
            }
        }
        Ok(changed)
    })?;
    if changed > 0 && status.is_terminal() {
        record_best_effort(conn, workflow_run_id);
    }
    Ok(changed)
}

/// [`update_workflow_status`], guarded like runkon's run-status writes: a run that already
/// ended keeps its status, and a `cancelling` run can only become `cancelled`. The write is a
/// compare-and-set on the status it read, so an engine that ends the run meanwhile wins.
pub fn update_workflow_status_guarded(
    conn: &Connection,
    workflow_run_id: &str,
    status: WorkflowRunStatus,
    result_summary: Option<&str>,
    error: Option<&str>,
) -> Result<RunStatusWrite> {
    update_workflow_status_guarded_at(
        conn,
        workflow_run_id,
        status,
        result_summary,
        error,
        Utc::now(),
    )
}

/// [`update_workflow_status_guarded`] at `now`.
pub fn update_workflow_status_guarded_at(
    conn: &Connection,
    workflow_run_id: &str,
    status: WorkflowRunStatus,
    result_summary: Option<&str>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<RunStatusWrite> {
    reject_waiting_status(&status)?;
    // A few tries, in case another writer changes the status between the read and the write.
    for _ in 0..3 {
        let current: WorkflowRunStatus = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = ?1",
                [workflow_run_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                ConductorError::Workflow(format!("Workflow run not found: {workflow_run_id}"))
            })?;
        if !current.can_transition_to(&status) {
            return Ok(RunStatusWrite::Kept { status: current });
        }
        let changed = write_status(
            conn,
            workflow_run_id,
            &status,
            result_summary,
            error,
            Some(&current),
            now,
        )?;
        if changed > 0 {
            return Ok(RunStatusWrite::Applied);
        }
    }
    Err(ConductorError::Workflow(format!(
        "Workflow run {workflow_run_id}: its status kept changing; {status} was not written"
    )))
}

/// Set the run waiting at `waiting_on`. The value is stored in the `blocked_on` column in
/// runkon's `WaitingOn` shape, as the engine writes it.
pub fn set_waiting_on(
    conn: &Connection,
    workflow_run_id: &str,
    waiting_on: &crate::workflow::WaitingOn,
) -> Result<()> {
    let json = serde_json::to_string(waiting_on)
        .map_err(|e| ConductorError::Workflow(format!("Failed to serialize waiting_on: {e}")))?;
    conn.execute(
            "UPDATE workflow_runs SET status = :status, blocked_on = :blocked_on WHERE id = :id",
            named_params![":status": WorkflowRunStatus::Waiting, ":blocked_on": json, ":id": workflow_run_id],
        )?;
    Ok(())
}

/// Drop the planned resume of `run_id`, which failed on a usage limit and was just cancelled
/// through runkon-ops ([`crate::queue::run_ops`]): clear its usage limit, close its usage wait and
/// stop its waiter. Even if the signal misses, the waiter exits at its next re-check because the
/// run is no longer `failed`.
pub(crate) fn drop_usage_resume(conn: &Connection, run_id: &str) -> Result<()> {
    let waiter = super::queries::get_workflow_run(conn, run_id)?
        .and_then(|run| run.usage_limit)
        .and_then(|limit| limit.waiter_pid);
    let now = Utc::now().to_rfc3339();
    crate::db::with_savepoint(conn, "drop_usage_resume", || {
        conn.execute(
            &format!("UPDATE workflow_runs SET {CLEAR_USAGE_LIMIT_SET} WHERE id = :id"),
            named_params![":id": run_id],
        )?;
        close_usage_waits(conn, run_id, &now)
    })?;
    stop_usage_waiter(waiter);
    record_best_effort(conn, run_id);
    Ok(())
}

/// End the usage wait of the failed run `run_id`, which stays as it failed: its status, error and
/// end. Its waiter exits at its next re-check, because the run no longer has its pid.
///
/// An error, with nothing changed, when the run doesn't wait any more: its waiter is resuming it.
fn end_usage_wait(conn: &Connection, run_id: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    crate::db::with_savepoint(conn, "end_usage_wait", || {
        let changed = conn.execute(
            &format!(
                "UPDATE workflow_runs SET {CLEAR_USAGE_LIMIT_SET} \
                 WHERE id = :id AND status = 'failed' AND resume_after IS NOT NULL"
            ),
            named_params![":id": run_id],
        )?;
        if changed == 0 {
            return Err(ConductorError::Workflow(format!(
                "Run {run_id} no longer waits for a usage reset: it was resumed meanwhile"
            )));
        }
        // The closed pause also tells `classify_run` that no resume is coming.
        close_usage_waits(conn, run_id, &now)?;
        close_pool_waits(conn, run_id, &now)?;
        // The queue item can move on.
        crate::db::raise_wake(conn)
    })
}

/// Stop the waiter `pid`, if it is a live registered one, so a recycled PID is never signalled.
fn stop_usage_waiter(pid: Option<i64>) {
    let Some(pid) = pid.and_then(|p| u32::try_from(p).ok()) else {
        return;
    };
    let live_waiter = crate::process_registry::list_live()
        .iter()
        .any(|r| r.pid == pid && r.kind == crate::process_registry::ProcessKind::Waiter);
    #[cfg(unix)]
    if live_waiter {
        // SAFETY: plain signal to a PID verified against the process registry.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    #[cfg(not(unix))]
    let _ = live_waiter;
}

/// What [`cancel_run`] did to the run, so a front end can word it without reading the run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The run ended `cancelled`.
    Cancelled,
    /// The run had failed on a usage limit and waited for its reset; it ended `cancelled`.
    UsageWaitCancelled,
    /// The run is a queue item's current ticket run that waited for a usage reset: the wait ended
    /// and the run stays `failed`, so that a retry of the item can resume it (#4361).
    UsageWaitEnded,
}

impl CancelOutcome {
    /// The run's status after the cancel.
    pub fn status(self) -> WorkflowRunStatus {
        match self {
            Self::Cancelled | Self::UsageWaitCancelled => WorkflowRunStatus::Cancelled,
            Self::UsageWaitEnded => WorkflowRunStatus::Failed,
        }
    }

    /// What happened, to follow the run's name in a sentence.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled.",
            Self::UsageWaitCancelled => "cancelled; its pending usage-limit waiter was stopped.",
            Self::UsageWaitEnded => {
                "no longer waits for its usage reset. It stays failed, and its queue item can be \
                 retried after the queue runner's next poll (see `conductor queue status`)."
            }
        }
    }
}

/// Cancel a run: stop its agents, fail its open steps, cancel its child runs and end it
/// `cancelled` with `reason`.
///
/// The cancel itself is runkon-ops' (#4149): it marks the run `cancelling`, and ends it, frees its
/// pool places and ends the runs under it when neither an engine nor a queue runner is left to do
/// that.
///
/// While an engine holds the run, that comes first. Stopping an agent can take seconds, and the
/// engine sees the stopped agent as a failed attempt: it then reads the run's status (and its
/// ancestors') to decide whether to start a retry or `on_fail`, so the cancel must be stored before
/// the agent is stopped (runkon/runkon#301). A run no engine holds has none that could retry, so
/// its agents are stopped first, and it never shows as ended while they still run.
///
/// A run that is `cancelling` already is only given to runkon-ops again, which ends it if nothing
/// is left to do that.
///
/// A failed run that waits for a usage reset has nothing to stop but that wait. It ends `cancelled`
/// too, except the current ticket run of a queue item, which stays `failed` so that a retry of the
/// item can resume it (#4361).
///
/// `conn` must not be in a transaction.
///
/// A running script step isn't stopped here: the engine that runs it owns the process. It reads
/// the stored cancel (the run's or an ancestor's) about once a second, stops the script's process
/// group (SIGTERM, then SIGKILL after 10 s) and then frees the step's pool place, so both happen
/// shortly after this returns (runkon/runkon#429). With no live engine, nothing stops a script
/// left behind.
pub fn cancel_run(conn: &Connection, run_id: &str, reason: &str) -> Result<CancelOutcome> {
    let run = super::queries::get_workflow_run(conn, run_id)?
        .ok_or_else(|| ConductorError::Workflow(format!("Workflow run not found: {run_id}")))?;

    // A run failed by a usage limit that is waiting to resume: cancel that instead. runkon-ops
    // asks conductor whether a resume is planned, and conductor drops it once the run is cancelled
    // ([`drop_usage_resume`]).
    if run.status == WorkflowRunStatus::Failed {
        if let Some(limit) = &run.usage_limit {
            // The current ticket run of a queue item stays `failed` instead, so that a retry of the
            // item can resume it (#4361): see [`end_usage_wait`].
            if crate::queue::is_current_ticket_run(conn, run_id)? {
                end_usage_wait(conn, run_id)?;
                stop_usage_waiter(limit.waiter_pid);
                return Ok(CancelOutcome::UsageWaitEnded);
            }
            // The one write past runkon-ops here, named in docs/architecture.md: its cancel refuses
            // a run whose finished engine's lease hasn't run out yet.
            release_ended_lease(conn, run_id)?;
            cancel_through_ops(conn, run_id, reason)?;
            return Ok(CancelOutcome::UsageWaitCancelled);
        }
    }

    if run.status.is_terminal() {
        return Err(ConductorError::Workflow(format!(
            "Run {run_id} is already in terminal state: {}",
            run.status
        )));
    }

    // The first cancel is in progress: stopping the agents again would race its engine.
    if run.status == WorkflowRunStatus::Cancelling {
        return cancel_through_ops(conn, run_id, reason).map(|()| CancelOutcome::Cancelled);
    }

    // The final write below reports a lasting problem, so an error here stops nothing.
    let cancel = || {
        if let Err(e) = cancel_through_ops(conn, run_id, reason) {
            tracing::warn!("run {run_id}: could not mark it cancelling: {e}");
        }
    };
    let held = is_held(&run, Utc::now());
    if held {
        cancel();
    }

    let agent_mgr = AgentManager::new(conn);
    if let Ok(steps) = super::queries::get_workflow_steps(conn, run_id) {
        for step in steps {
            if step.status.is_terminal() {
                continue;
            }
            if let Some(ref child_id) = step.child_run_id {
                let subprocess_pid = agent_mgr
                    .get_run(child_id)
                    .ok()
                    .flatten()
                    .and_then(|r| r.subprocess_pid);
                if let Err(e) = agent_mgr.cancel_run(child_id, subprocess_pid) {
                    tracing::warn!(
                        step_id = %step.id,
                        child_run_id = %child_id,
                        "Failed to cancel child agent run during workflow cancellation: {e}"
                    );
                }
            }
            if let Err(e) = super::steps::update_step_status(
                conn,
                &step.id,
                WorkflowStepStatus::Failed,
                step.child_run_id.as_deref(),
                Some(reason),
                None,
                None,
                None,
            ) {
                tracing::warn!(
                    step_id = %step.id,
                    "Failed to update step status to Failed during workflow cancellation: {e}"
                );
            }
        }
    }

    // Recursively cancel child workflow runs (sub-workflows spawned by call_workflow steps)
    if let Ok(children) = super::queries::list_child_workflow_runs(conn, run_id) {
        for child in children {
            if matches!(
                child.status,
                WorkflowRunStatus::Running
                    | WorkflowRunStatus::Pending
                    | WorkflowRunStatus::Waiting
            ) {
                if let Err(e) = cancel_run(conn, &child.id, reason) {
                    tracing::warn!(
                        child_run_id = %child.id,
                        "Failed to cancel child workflow run during parent cancellation: {e}"
                    );
                }
            }
        }
    }

    if !held {
        cancel();
    }

    // The run may have ended while its steps were cancelled: its status stands. If it ended
    // `cancelled` the cancel took effect; otherwise the person hears that it came too late.
    match update_workflow_status_guarded(
        conn,
        run_id,
        WorkflowRunStatus::Cancelled,
        Some(reason),
        None,
    )? {
        RunStatusWrite::Applied => Ok(CancelOutcome::Cancelled),
        RunStatusWrite::Kept {
            status: WorkflowRunStatus::Cancelled,
        } => {
            // The engine or runkon-ops ended the run first, with its own summary or none.
            conn.execute(
                "UPDATE workflow_runs SET result_summary = :reason \
                 WHERE id = :id AND status = 'cancelled'",
                named_params![":reason": reason, ":id": run_id],
            )?;
            Ok(CancelOutcome::Cancelled)
        }
        RunStatusWrite::Kept { status } => Err(ConductorError::Workflow(format!(
            "Run {run_id} already ended {status}; it was not cancelled"
        ))),
    }
}

/// Writes accumulated metrics to the `workflow_runs` row.
///
/// Called from the conductor-core action-executor path (not the runkon-flow
/// engine). The engine previously called `WorkflowPersistence::persist_metrics`
/// which has been removed from the trait; this helper remains as the
/// conductor-core API-layer write path for executor-side metric flushing.
#[allow(clippy::too_many_arguments)]
pub fn persist_workflow_metrics(
    conn: &Connection,
    workflow_run_id: &str,
    total_input_tokens: i64,
    total_output_tokens: i64,
    total_cache_read_input_tokens: i64,
    total_cache_creation_input_tokens: i64,
    total_turns: i64,
    total_cost_usd: f64,
    total_duration_ms: i64,
    model: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET \
             total_input_tokens = :total_input_tokens, \
             total_output_tokens = :total_output_tokens, \
             total_cache_read_input_tokens = :total_cache_read_input_tokens, \
             total_cache_creation_input_tokens = :total_cache_creation_input_tokens, \
             total_turns = :total_turns, \
             total_cost_usd = :total_cost_usd, \
             total_duration_ms = :total_duration_ms, \
             model = :model \
             WHERE id = :id",
        named_params![
            ":total_input_tokens": total_input_tokens,
            ":total_output_tokens": total_output_tokens,
            ":total_cache_read_input_tokens": total_cache_read_input_tokens,
            ":total_cache_creation_input_tokens": total_cache_creation_input_tokens,
            ":total_turns": total_turns,
            ":total_cost_usd": total_cost_usd,
            ":total_duration_ms": total_duration_ms,
            ":model": model,
            ":id": workflow_run_id,
        ],
    )?;
    Ok(())
}

pub fn set_dismissed(conn: &Connection, run_id: &str, dismissed: bool) -> Result<()> {
    let val: i64 = if dismissed { 1 } else { 0 };
    conn.execute(
        "UPDATE workflow_runs SET dismissed = ?1 WHERE id = ?2",
        rusqlite::params![val, run_id],
    )?;
    Ok(())
}

/// Whether a run with `status` has ended for dismissal and `purge --run`: a terminal status
/// (`completed`, `failed`, `stopped`, `cancelled`) or `needs_resume`. A `pending`, `running`,
/// `waiting` or `cancelling` run is still live.
pub fn is_ended_for_dismissal(status: &WorkflowRunStatus) -> bool {
    status.is_terminal() || *status == WorkflowRunStatus::NeedsResume
}

/// The ended statuses, as the refusals for dismissing and purging a live run list them.
pub(crate) const ENDED_STATUSES_TEXT: &str =
    "completed, failed, stopped, needs_resume or cancelled";

/// Set or clear the run's `dismissed` flag and return the run as it now is (#4078).
///
/// Dismissing needs an ended run ([`is_ended_for_dismissal`]); a live run is refused with
/// [`ConductorError::RunNotDismissable`]. Undo (`dismissed == false`) is allowed in any status. The
/// run keeps its status and history. An unknown id gives
/// [`ConductorError::WorkflowRunNotFound`].
pub fn dismiss_run(
    conn: &Connection,
    run_id: &str,
    dismissed: bool,
) -> Result<ConductorWorkflowRun> {
    let run = super::queries::get_workflow_run(conn, run_id)?.ok_or_else(|| {
        ConductorError::WorkflowRunNotFound {
            id: run_id.to_string(),
        }
    })?;
    if dismissed && !is_ended_for_dismissal(&run.status) {
        return Err(ConductorError::RunNotDismissable(format!(
            "cannot dismiss run '{run_id}': status is '{}'; only an ended run \
             ({ENDED_STATUSES_TEXT}) can be dismissed. Cancel a live run first.",
            run.status
        )));
    }
    set_dismissed(conn, run_id, dismissed)?;
    super::queries::get_workflow_run(conn, run_id)?.ok_or_else(|| {
        ConductorError::WorkflowRunNotFound {
            id: run_id.to_string(),
        }
    })
}

/// What [`fail_workflow_run`] did to the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedRunWrite {
    pub parent_run_id: String,
    /// The run's status after the call.
    pub status: WorkflowRunStatus,
    /// Whether this call wrote `status`. `false` means the run had already ended and kept it.
    pub written: bool,
}

/// Mark a run failed after its process ended badly, guarded like
/// [`update_workflow_status_guarded`]:
///
/// - A `pending`, `running` or `waiting` run becomes `failed`.
/// - A `cancelling` run becomes `cancelled`: its process has ended, so the cancel is done.
/// - A run that already ended (`completed`, `cancelled`, `failed`, `stopped`) keeps its
///   status, summary and error.
///
/// The written status carries `error_msg` as both summary and error.
pub fn fail_workflow_run(
    conn: &Connection,
    workflow_run_id: &str,
    error_msg: &str,
) -> Result<FailedRunWrite> {
    fail_workflow_run_at(conn, workflow_run_id, error_msg, Utc::now())
}

/// [`fail_workflow_run`] at `now`.
pub fn fail_workflow_run_at(
    conn: &Connection,
    workflow_run_id: &str,
    error_msg: &str,
    now: DateTime<Utc>,
) -> Result<FailedRunWrite> {
    let write = |status| {
        update_workflow_status_guarded_at(
            conn,
            workflow_run_id,
            status,
            Some(error_msg),
            Some(error_msg),
            now,
        )
    };
    let (status, written) = match write(WorkflowRunStatus::Failed)? {
        RunStatusWrite::Applied => (WorkflowRunStatus::Failed, true),
        RunStatusWrite::Kept {
            status: WorkflowRunStatus::Cancelling,
        } => match write(WorkflowRunStatus::Cancelled)? {
            RunStatusWrite::Applied => (WorkflowRunStatus::Cancelled, true),
            RunStatusWrite::Kept { status } => (status, false),
        },
        RunStatusWrite::Kept { status } => (status, false),
    };
    let run = super::queries::get_workflow_run(conn, workflow_run_id)?.ok_or_else(|| {
        ConductorError::InvalidInput(format!("Workflow run not found: {workflow_run_id}"))
    })?;
    Ok(FailedRunWrite {
        parent_run_id: run.parent_run_id.clone(),
        status,
        written,
    })
}

#[cfg(test)]
mod usage_wait_tests {
    use super::*;
    use crate::test_helpers::{create_test_conn, insert_test_wf_run, wake_count};

    #[test]
    fn a_run_resumed_meanwhile_is_left_alone() {
        let conn = create_test_conn();
        insert_test_wf_run(&conn, "r1", "wf", "running", None);
        let before = wake_count(&conn);
        let error = end_usage_wait(&conn, "r1").unwrap_err().to_string();
        assert!(error.contains("resumed meanwhile"), "{error}");
        let run = crate::workflow::get_workflow_run(&conn, "r1")
            .unwrap()
            .unwrap();
        assert_eq!(run.status, WorkflowRunStatus::Running);
        assert_eq!(wake_count(&conn), before);
    }
}
