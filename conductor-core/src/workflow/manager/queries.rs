use std::collections::HashMap;

use rusqlite::{named_params, OptionalExtension};

use crate::config::Config;
use crate::db::{query_collect, sql_placeholders};
use crate::error::{ConductorError, Result};

use super::helpers::{
    pending_gate_row_mapper, row_to_conductor_run, row_to_workflow_run, row_to_workflow_step,
    waiting_gate_step_row_mapper,
};
use crate::workflow::constants::{
    CONDUCTOR_METRICS_COLUMNS, CONDUCTOR_RUN_EXTRA, ENDED_RUN_STATUSES_SQL, FAILED_OR_STOPPED_SQL,
    REGRESSION_COST_THRESHOLD_PCT, REGRESSION_DURATION_THRESHOLD_PCT,
    REGRESSION_FAILURE_RATE_THRESHOLD_PP, RUN_COLUMNS, STEP_COLUMNS_WITH_PREFIX,
    TERMINAL_RUN_STATUSES_SQL,
};
use crate::workflow::estimation::{CompletedRunTimeline, TimelineStep};
use crate::workflow::helpers::gate_step_sql;
use rusqlite::Connection;

type WorkflowRunQueryResult = (String, String, String, String, Option<String>);

/// Pre-expanded SELECT clause for step queries with agent-run token/cost columns.
/// Computed once to avoid re-allocating the same `String` on every query.
static STEP_SELECT_EXPANDED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    STEP_SELECT_WITH_TOKENS.replace("{cols}", &STEP_COLUMNS_WITH_PREFIX)
});
use crate::workflow::WorkflowRunStatus;

/// The bare top-level predicate, shared by the named-param [`TOP_LEVEL_FILTER`] and the
/// positional [`list_workflow_runs_page`] builder. A macro because `concat!` takes only literals.
macro_rules! top_level_predicate {
    () => {
        "workflow_runs.parent_workflow_run_id IS NULL"
    };
}

/// Predicate (bound by `:top_level_only`) that drops child runs. Qualified so it works
/// both with and without the `worktrees` join.
const TOP_LEVEL_FILTER: &str = concat!("(:top_level_only = 0 OR ", top_level_predicate!(), ")");

/// Predicate (bound by `:include_dry_run`) that hides dry-run runs: `validate --dry-run`
/// smokes (and their child runs, which carry `dry_run = 1` too) and runs started with
/// `dry_run`. Qualified so it works both with and without the `worktrees` join.
const DRY_RUN_FILTER: &str = "(:include_dry_run = 1 OR workflow_runs.dry_run = 0)";

/// Predicate for lists that never show dry-run runs (no `include_dry_run` opt-in).
/// Qualified so it works both with and without the `worktrees` join.
const NOT_DRY_RUN: &str = "workflow_runs.dry_run = 0";

/// Flags shared by the filtered run lists. `include_dry_run` is off by default, so
/// smokes stay out of display lists unless asked for.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunListFlags {
    /// Include runs on merged and abandoned worktrees.
    pub include_inactive: bool,
    /// Exclude child runs (those with a parent workflow run).
    pub top_level_only: bool,
    /// Include dry-run runs and their child runs.
    pub include_dry_run: bool,
}

/// SQL fragment that filters to runs whose worktree is active or which have no worktree.
const ACTIVE_WORKTREE_GUARD: &str =
    "workflow_runs.worktree_id IS NULL OR worktrees.status = 'active'";
use crate::workflow::types::{
    ActiveWorkflowCounts, ConductorWorkflowRun, GateAnalyticsRow, PendingGateAnalyticsRow,
    PendingGateRow, StepFailureHeatmapRow, StepRetryAnalyticsRow, StepTokenHeatmapRow,
    TimeGranularity, WorkflowFailureRateTrendRow, WorkflowPercentiles, WorkflowRegressionSignal,
    WorkflowRunContext, WorkflowRunMetricsRow, WorkflowTokenAggregate, WorkflowTokenTrendRow,
};
use crate::workflow::{WorkflowRun, WorkflowRunStep, WorkflowStepSummary};

/// Returns `(recent - baseline) / baseline * 100` when both values are present and baseline > 0.
fn pct_change(recent: Option<f64>, baseline: Option<f64>) -> Option<f64> {
    match (recent, baseline) {
        (Some(r), Some(b)) if b > 0.0 => Some((r - b) / b * 100.0),
        _ => None,
    }
}

/// Returns the SQLite strftime format string for the given time granularity.
/// This is a database-specific helper for formatting time periods in SQL queries.
fn granularity_to_strftime_format(granularity: TimeGranularity) -> &'static str {
    match granularity {
        TimeGranularity::Daily => "%Y-%m-%d",
        TimeGranularity::Weekly => "%Y-%W",
    }
}

/// Common SELECT clause for step queries. Token / cost / duration columns
/// live on `workflow_run_steps` directly since migration 081 — no JOIN to
/// `agent_runs` required.
const STEP_SELECT_WITH_TOKENS: &str = "SELECT {cols} FROM workflow_run_steps s";

/// Common subquery to get N most recent completed runs for a workflow.
const N_RECENT_COMPLETED_RUNS_SUBQUERY: &str = "SELECT id FROM workflow_runs \
             WHERE workflow_name = ?1 AND status = 'completed' \
             ORDER BY started_at DESC LIMIT ?2";

/// Common subquery to get N most recent ended runs (completed, failed or stopped) for a
/// workflow. A stopped run counts as ended, never as failed.
fn n_recent_ended_runs_subquery() -> String {
    format!(
        "SELECT id FROM workflow_runs \
             WHERE workflow_name = ?1 AND status IN ({ENDED_RUN_STATUSES_SQL}) \
             ORDER BY started_at DESC LIMIT ?2"
    )
}

/// Returns counts of active workflow runs (pending / running / waiting) per repo_id.
/// Repos with no active runs are absent from the map. Rows where repo_id IS NULL are skipped.
pub fn active_run_counts_by_repo(
    conn: &Connection,
) -> Result<HashMap<String, ActiveWorkflowCounts>> {
    let placeholders = sql_placeholders(WorkflowRunStatus::ACTIVE.len());
    let sql = format!(
        "SELECT repo_id, status, COUNT(*) AS cnt \
             FROM workflow_runs \
             WHERE status IN ({placeholders}) \
               AND repo_id IS NOT NULL \
             GROUP BY repo_id, status"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(WorkflowRunStatus::active_strings().iter()),
        |row| {
            let repo_id: String = row.get("repo_id")?;
            let status: String = row.get("status")?;
            let cnt: u32 = row.get("cnt")?;
            Ok((repo_id, status, cnt))
        },
    )?;
    let mut map: HashMap<String, ActiveWorkflowCounts> = HashMap::new();
    for row in rows {
        let (repo_id, status, cnt) = row?;
        let entry = map.entry(repo_id).or_default();
        match status.as_str() {
            "pending" => entry.pending += cnt,
            "running" => entry.running += cnt,
            "waiting" => entry.waiting += cnt,
            _ => {}
        }
    }
    Ok(map)
}

pub fn is_run_cancelled(conn: &Connection, run_id: &str) -> Result<bool> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1",
            rusqlite::params![run_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(matches!(
        status.as_deref(),
        Some("cancelled") | Some("cancelling")
    ))
}

/// Return the raw `status` string for a workflow run, or `None` if no row exists.
pub fn get_workflow_run_status(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params![":id": run_id],
            |row| row.get("status"),
        )
        .optional()?)
}

/// Set `stop_reason`, the one field every surface reads to show a run as stopped:
/// - on a `Stopped` run, from the run's `error` (where runkon stores the reason), else the
///   deepest stopped step's reason, else `"stopped"`;
/// - on a `Failed` run whose deepest failed step is a deliberate stop (a legacy
///   `conductor-stop:` line or a person's gate rejection, see
///   [`super::failure_chain::run_stop_reason`]).
///
/// Other runs are left as they are.
pub(super) fn fill_stop_reason(conn: &Connection, run: &mut ConductorWorkflowRun) {
    match run.status {
        WorkflowRunStatus::Stopped => {
            run.stop_reason = super::failure_chain::first_nonempty([run.error.as_deref()])
                .map(String::from)
                .or_else(|| super::failure_chain::run_stop_reason(conn, &run.id))
                .or_else(|| Some(super::failure_chain::DEFAULT_STOP_REASON.to_string()));
        }
        WorkflowRunStatus::Failed => {
            run.stop_reason = super::failure_chain::run_stop_reason(conn, &run.id);
        }
        _ => {}
    }
}

/// Run a list query that selects run rows and fill `stop_reason` on each `Failed` or
/// `Stopped` one.
///
/// Every run-list query goes through here so none can forget the enrichment. Each `Failed`
/// row costs a last-failed-step lookup plus one per child run below it (at most
/// `MAX_DEPTH`), on every poll of the TUI and web lists; a `Stopped` row reads its own
/// `error` and other rows cost nothing.
fn query_runs<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<ConductorWorkflowRun>> {
    let mut runs = query_collect(conn, sql, params, row_to_conductor_run)?;
    for run in &mut runs {
        fill_stop_reason(conn, run);
    }
    Ok(runs)
}

pub fn get_workflow_run(conn: &Connection, id: &str) -> Result<Option<ConductorWorkflowRun>> {
    let mut run = get_workflow_run_unenriched(conn, id)?;
    if let Some(r) = run.as_mut() {
        fill_stop_reason(conn, r);
    }
    Ok(run)
}

/// Run lookup that leaves `stop_reason` unset. The stop classifier walks runs through this,
/// so reading a run to classify it never classifies again.
pub(super) fn get_workflow_run_unenriched(
    conn: &Connection,
    id: &str,
) -> Result<Option<ConductorWorkflowRun>> {
    Ok(conn
        .query_row(
            &format!("SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs WHERE id = :id"),
            named_params! { ":id": id },
            row_to_conductor_run,
        )
        .optional()?)
}

/// Failed runs that are waiting for a usage window to reset (`resume_after` set),
/// soonest first (#3492).
pub fn list_pending_usage_resumes(conn: &Connection) -> Result<Vec<ConductorWorkflowRun>> {
    query_collect(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE status = 'failed' AND resume_after IS NOT NULL \
             ORDER BY resume_after ASC"
        ),
        [],
        row_to_conductor_run,
    )
}

pub fn list_runs_by_status(
    conn: &Connection,
    statuses: &[&str],
    workflow_name: Option<&str>,
) -> Result<Vec<WorkflowRunQueryResult>> {
    let placeholders = sql_placeholders(statuses.len());
    let mut conditions = vec![
        format!("status IN ({placeholders})"),
        NOT_DRY_RUN.to_string(),
    ];
    let mut param_values: Vec<String> = statuses.iter().map(|s| s.to_string()).collect();

    if let Some(name) = workflow_name {
        param_values.push(name.to_string());
        conditions.push(format!("workflow_name = ?{}", param_values.len()));
    }

    let sql = format!(
        "SELECT id, workflow_name, status, started_at, ticket_id FROM workflow_runs WHERE {} ORDER BY started_at ASC",
        conditions.join(" AND ")
    );

    query_collect(
        conn,
        &sql,
        rusqlite::params_from_iter(param_values.iter()),
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        },
    )
}

/// List child workflow runs for a given parent run, ordered by start time.
pub fn list_child_workflow_runs(
    conn: &Connection,
    parent_run_id: &str,
) -> Result<Vec<WorkflowRun>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS} FROM workflow_runs \
             WHERE parent_workflow_run_id = :parent_workflow_run_id \
             ORDER BY started_at ASC"
    ))?;
    let rows = stmt.query_map(
        named_params! { ":parent_workflow_run_id": parent_run_id },
        row_to_workflow_run,
    )?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Resolve the execution context (working directory, repo path, and IDs) for
/// a workflow that targets a prior workflow run.
///
/// The prior run must have either a `worktree_id` or a `repo_id` set.
/// Returns an error if the run is not found or its paths no longer exist on disk.
pub fn resolve_run_context(
    conn: &Connection,
    run_id: &str,
    config: &Config,
) -> Result<WorkflowRunContext> {
    let prior_run = get_workflow_run(conn, run_id)?
        .ok_or_else(|| ConductorError::Workflow(format!("workflow run '{run_id}' not found")))?;

    if let Some(ref wt_id) = prior_run.worktree_id {
        let wt_mgr = crate::worktree::WorktreeManager::new(conn, config);
        let wt = wt_mgr.get_by_id(wt_id)?;
        if !std::path::Path::new(&wt.path).exists() {
            return Err(ConductorError::Workflow(format!(
                "worktree path '{}' no longer exists on disk",
                wt.path
            )));
        }
        let repo = crate::repo::RepoManager::new(conn, config).get_by_id(&wt.repo_id)?;
        Ok(WorkflowRunContext {
            working_dir: wt.path,
            repo_path: repo.local_path,
            worktree_id: Some(wt_id.clone()),
            repo_id: Some(wt.repo_id),
        })
    } else if let Some(ref repo_id) = prior_run.repo_id {
        let repo = crate::repo::RepoManager::new(conn, config).get_by_id(repo_id)?;
        Ok(WorkflowRunContext {
            working_dir: repo.local_path.clone(),
            repo_path: repo.local_path,
            worktree_id: None,
            repo_id: Some(repo_id.clone()),
        })
    } else {
        Err(ConductorError::Workflow(format!(
            "workflow run '{run_id}' has no associated worktree or repo"
        )))
    }
}

pub fn get_workflow_steps(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<Vec<WorkflowRunStep>> {
    query_collect(
        conn,
        &format!(
            "{} \
                 WHERE s.workflow_run_id = :workflow_run_id \
                 ORDER BY s.position, s.id",
            *STEP_SELECT_EXPANDED
        ),
        named_params! { ":workflow_run_id": workflow_run_id },
        row_to_workflow_step,
    )
}

/// The failed or stopped step to blame for a run: latest `started_at`, then highest
/// `position` (so the last retry attempt wins). `None` when no step failed or stopped.
///
/// A `stopped` step counts so the failure chain, stop reasons and the queue's step
/// lookups reach the step that stopped a run, and follow a stopped `call workflow` step
/// into its child.
pub fn get_last_failed_step(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<Option<WorkflowRunStep>> {
    let mut rows = query_collect(
        conn,
        &format!(
            "{} \
                 WHERE s.workflow_run_id = :workflow_run_id AND s.status IN ({FAILED_OR_STOPPED_SQL}) \
                 ORDER BY s.started_at DESC, s.position DESC \
                 LIMIT 1",
            *STEP_SELECT_EXPANDED
        ),
        named_params! { ":workflow_run_id": workflow_run_id },
        row_to_workflow_step,
    )?;
    Ok(rows.pop())
}

/// Batch-fetch steps for multiple runs in a single query.
/// Returns a map of run_id → steps (sorted by position).
pub fn get_steps_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    fetch_steps_for_runs_filtered(conn, run_ids, None)
}

/// Batch-fetch only running/waiting steps for multiple runs in a single query.
/// Returns a map of run_id → active steps (sorted by position).
pub fn get_active_steps_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    fetch_steps_for_runs_filtered(conn, run_ids, Some(&["running", "waiting"]))
}

/// Batch-fetch running, waiting, and failed steps for multiple runs.
/// Used by the API to compute progress for both active and failed workflows.
pub fn get_progress_steps_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    fetch_steps_for_runs_filtered(conn, run_ids, Some(&["running", "waiting", "failed"]))
}

fn fetch_steps_for_runs_filtered(
    conn: &Connection,
    run_ids: &[&str],
    status_filter: Option<&[&str]>,
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = sql_placeholders(run_ids.len());
    // Status placeholders must be offset so their ?N indices don't collide
    // with the run_id placeholders (which use ?1..?run_ids.len()).
    let status_clause = if let Some(statuses) = status_filter {
        let offset = run_ids.len();
        let status_placeholders = (1..=statuses.len())
            .map(|i| format!("?{}", offset + i))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" AND s.status IN ({status_placeholders})")
    } else {
        String::new()
    };
    let sql = format!(
        "{} \
             WHERE s.workflow_run_id IN ({placeholders}){status_clause} \
             ORDER BY s.workflow_run_id, s.position, s.id",
        *STEP_SELECT_EXPANDED
    );
    let combined = run_ids
        .iter()
        .copied()
        .chain(status_filter.unwrap_or_default().iter().copied());
    let mut stmt = conn.prepare_cached(&sql)?;
    let steps = stmt
        .query_map(rusqlite::params_from_iter(combined), row_to_workflow_step)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut map: HashMap<String, Vec<WorkflowRunStep>> = HashMap::new();
    for step in steps {
        map.entry(step.workflow_run_id.clone())
            .or_default()
            .push(step);
    }
    Ok(map)
}

pub fn get_step_by_id(conn: &Connection, step_id: &str) -> Result<Option<WorkflowRunStep>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{} \
             WHERE s.id = :id",
        *STEP_SELECT_EXPANDED
    ))?;
    let mut rows = stmt.query_map(named_params! { ":id": step_id }, row_to_workflow_step)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

/// Find the most recent non-completed step for a given `(workflow_run_id, step_name, iteration)`.
///
/// Returns `None` when no such row exists (fresh execution) or when the most recent
/// matching row is completed. Used by `execute_foreach` on resume to detect and reuse
/// a prior interrupted step rather than creating a duplicate row, which would make the
/// old step's fan_out_items invisible and violate `max_parallel`.
pub fn find_step_by_name_and_iteration(
    conn: &Connection,
    workflow_run_id: &str,
    step_name: &str,
    iteration: i64,
) -> Result<Option<WorkflowRunStep>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{} \
             WHERE s.workflow_run_id = :workflow_run_id \
               AND s.step_name = :step_name \
               AND s.iteration = :iteration \
               AND s.status != 'completed' \
             ORDER BY s.id DESC \
             LIMIT 1",
        *STEP_SELECT_EXPANDED
    ))?;
    let mut rows = stmt.query_map(
        named_params! {
            ":workflow_run_id": workflow_run_id,
            ":step_name": step_name,
            ":iteration": iteration,
        },
        row_to_workflow_step,
    )?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

/// Return the first active (pending/running/waiting) top-level workflow run for a worktree,
/// or `None` if none exist.
pub fn get_active_run_for_worktree(
    conn: &Connection,
    worktree_id: &str,
) -> Result<Option<ConductorWorkflowRun>> {
    let placeholders = sql_placeholders(WorkflowRunStatus::ACTIVE.len());
    let active_strings = WorkflowRunStatus::active_strings();
    let sql = format!(
        "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE worktree_id = ? AND status IN ({placeholders}) \
             ORDER BY (parent_workflow_run_id IS NULL) DESC, started_at DESC \
             LIMIT 1"
    );
    let mut all_params: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Text(worktree_id.to_owned())];
    all_params.extend(
        active_strings
            .iter()
            .map(|s| rusqlite::types::Value::Text(s.to_string())),
    );
    Ok(conn
        .query_row(
            &sql,
            rusqlite::params_from_iter(all_params.iter()),
            row_to_conductor_run,
        )
        .optional()?)
}

/// All runs of a worktree, newest first. Dry runs are hidden; see
/// [`list_workflow_runs_for_worktree`] to show them.
pub fn list_workflow_runs(
    conn: &Connection,
    worktree_id: &str,
) -> Result<Vec<ConductorWorkflowRun>> {
    list_workflow_runs_for_worktree(conn, worktree_id, false)
}

/// All runs of a worktree, newest first. `include_dry_run` also returns dry-run runs
/// (smokes and their children).
pub fn list_workflow_runs_for_worktree(
    conn: &Connection,
    worktree_id: &str,
    include_dry_run: bool,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE worktree_id = :worktree_id AND {DRY_RUN_FILTER} ORDER BY started_at DESC"
        ),
        named_params! { ":worktree_id": worktree_id, ":include_dry_run": include_dry_run },
    )
}

pub fn list_workflow_runs_filtered(
    conn: &Connection,
    worktree_id: &str,
    status: Option<WorkflowRunStatus>,
    include_dry_run: bool,
) -> Result<Vec<ConductorWorkflowRun>> {
    if let Some(s) = status {
        let status_str = s.to_string();
        query_runs(
            conn,
            &format!(
                "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
                     WHERE worktree_id = :worktree_id AND status = :status \
                       AND {DRY_RUN_FILTER} \
                     ORDER BY started_at DESC"
            ),
            named_params! { ":worktree_id": worktree_id, ":status": status_str, ":include_dry_run": include_dry_run },
        )
    } else {
        list_workflow_runs_for_worktree(conn, worktree_id, include_dry_run)
    }
}

/// Like `list_workflow_runs_by_repo_id` but with an optional status filter.
/// When `include_inactive` is false, only runs on `active` worktrees (or with no
/// worktree) are returned; when true, runs on merged and abandoned worktrees are
/// returned too. When `top_level_only` is true, child runs (those with a parent
/// workflow run) are excluded before `limit`/`offset` apply. Dry runs are hidden unless
/// `include_dry_run` is set. Ordered by `started_at DESC`.
pub fn list_workflow_runs_by_repo_id_filtered(
    conn: &Connection,
    repo_id: &str,
    limit: usize,
    offset: usize,
    status: Option<WorkflowRunStatus>,
    flags: RunListFlags,
) -> Result<Vec<ConductorWorkflowRun>> {
    let guard = if flags.include_inactive {
        "1 = 1"
    } else {
        ACTIVE_WORKTREE_GUARD
    };
    let status_str = status.map(|s| s.to_string());
    query_runs(
        conn,
        &format!(
            "SELECT workflow_runs.* \
                 FROM workflow_runs \
                 LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
                 WHERE workflow_runs.repo_id = :repo_id \
                   AND ({guard}) \
                   AND (:status IS NULL OR workflow_runs.status = :status) \
                   AND {TOP_LEVEL_FILTER} \
                   AND {DRY_RUN_FILTER} \
                 ORDER BY workflow_runs.started_at DESC LIMIT :limit OFFSET :offset"
        ),
        named_params! { ":repo_id": repo_id, ":status": status_str, ":top_level_only": flags.top_level_only, ":include_dry_run": flags.include_dry_run, ":limit": limit as i64, ":offset": offset as i64 },
    )
}

/// Like `list_workflow_runs_filtered` but with explicit limit and offset for pagination.
/// When `flags.top_level_only` is true, child runs are excluded before `limit`/`offset`
/// apply. `flags.include_inactive` is ignored (the list is worktree-scoped). Dry runs are
/// hidden unless `flags.include_dry_run` is set.
pub fn list_workflow_runs_filtered_paginated(
    conn: &Connection,
    worktree_id: &str,
    status: Option<WorkflowRunStatus>,
    limit: usize,
    offset: usize,
    flags: RunListFlags,
) -> Result<Vec<ConductorWorkflowRun>> {
    let status_str = status.map(|s| s.to_string());
    query_runs(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
                 WHERE worktree_id = :worktree_id \
                   AND (:status IS NULL OR status = :status) \
                   AND {TOP_LEVEL_FILTER} \
                   AND {DRY_RUN_FILTER} \
                 ORDER BY started_at DESC LIMIT :limit OFFSET :offset"
        ),
        named_params! { ":worktree_id": worktree_id, ":status": status_str, ":top_level_only": flags.top_level_only, ":include_dry_run": flags.include_dry_run, ":limit": limit as i64, ":offset": offset as i64 },
    )
}

/// List recent workflow runs across all worktrees, ordered by started_at DESC.
/// Only includes runs whose associated worktree is `active` (or runs with no
/// worktree, i.e. ephemeral/repo-targeted runs). Dry runs are hidden.
pub fn list_all_workflow_runs(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT workflow_runs.* \
                 FROM workflow_runs \
                 LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
                 WHERE ({ACTIVE_WORKTREE_GUARD}) \
                   AND {NOT_DRY_RUN} \
                 ORDER BY workflow_runs.started_at DESC LIMIT :limit"
        ),
        named_params! { ":limit": limit as i64 },
    )
}

/// Every [`WorkflowRunStatus`], for a list with no status filter. `all_run_statuses_is_exhaustive`
/// stops compiling when runkon-flow adds a variant, so this can't silently fall behind.
const ALL_RUN_STATUSES: [WorkflowRunStatus; 9] = [
    WorkflowRunStatus::Pending,
    WorkflowRunStatus::Running,
    WorkflowRunStatus::Completed,
    WorkflowRunStatus::Failed,
    WorkflowRunStatus::Cancelled,
    WorkflowRunStatus::Waiting,
    WorkflowRunStatus::Stopped,
    WorkflowRunStatus::NeedsResume,
    WorkflowRunStatus::Cancelling,
];

#[allow(dead_code)]
fn all_run_statuses_is_exhaustive(s: WorkflowRunStatus) {
    // Add any new variant here and to ALL_RUN_STATUSES.
    match s {
        WorkflowRunStatus::Pending
        | WorkflowRunStatus::Running
        | WorkflowRunStatus::Completed
        | WorkflowRunStatus::Failed
        | WorkflowRunStatus::Cancelled
        | WorkflowRunStatus::Waiting
        | WorkflowRunStatus::Stopped
        | WorkflowRunStatus::NeedsResume
        | WorkflowRunStatus::Cancelling => {}
    }
}

/// When `statuses` is empty, returns `WorkflowRunStatus::ACTIVE`; otherwise returns `statuses`.
fn effective_statuses(statuses: &[WorkflowRunStatus]) -> &[WorkflowRunStatus] {
    if statuses.is_empty() {
        &WorkflowRunStatus::ACTIVE
    } else {
        statuses
    }
}

/// List workflow runs across all worktrees filtered by a set of statuses.
/// When `statuses` is empty, defaults to `[running, waiting, pending]`.
/// Only includes runs whose associated worktree is `active` (or runs with no worktree).
/// Ordered by `started_at DESC`.
pub fn list_active_workflow_runs(
    conn: &Connection,
    statuses: &[WorkflowRunStatus],
) -> Result<Vec<ConductorWorkflowRun>> {
    list_workflow_runs_page(
        conn,
        &WorkflowRunListFilter {
            statuses,
            repo_id: None,
            worktree_id: None,
            include_inactive: false,
            // This list has never hidden dry runs; a running smoke is active.
            include_dry_run: true,
            top_level_only: false,
            limit: 500,
            offset: 0,
        },
    )
}

/// Like `list_all_workflow_runs` but with an optional status filter and pagination offset.
/// Covers all repos. When `include_inactive` is false the active-worktree guard is
/// identical to `list_all_workflow_runs`; when true, runs on merged and abandoned
/// worktrees are returned too. When `top_level_only` is true, child runs are
/// excluded before `limit`/`offset` apply. Dry runs are hidden unless `include_dry_run`
/// is set.
pub fn list_all_workflow_runs_filtered_paginated(
    conn: &Connection,
    status: Option<WorkflowRunStatus>,
    limit: usize,
    offset: usize,
    flags: RunListFlags,
) -> Result<Vec<ConductorWorkflowRun>> {
    let one;
    let statuses: &[WorkflowRunStatus] = match status {
        Some(s) => {
            one = [s];
            &one
        }
        None => &ALL_RUN_STATUSES,
    };
    list_workflow_runs_page(
        conn,
        &WorkflowRunListFilter {
            statuses,
            repo_id: None,
            worktree_id: None,
            include_inactive: flags.include_inactive,
            include_dry_run: flags.include_dry_run,
            top_level_only: flags.top_level_only,
            limit,
            offset,
        },
    )
}

/// List recent workflow runs for a specific repo, ordered by started_at DESC.
/// Unlike `list_all_workflow_runs` + filter, this queries directly by `repo_id`
/// so older per-repo runs beyond a global cap are never silently omitted.
/// Only includes runs whose associated worktree is `active` (or runs with no worktree).
/// Dry runs are hidden.
pub fn list_workflow_runs_by_repo_id(
    conn: &Connection,
    repo_id: &str,
    limit: usize,
    offset: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT workflow_runs.* \
                 FROM workflow_runs \
                 LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
                 WHERE workflow_runs.repo_id = :repo_id \
                   AND ({ACTIVE_WORKTREE_GUARD}) \
                   AND {NOT_DRY_RUN} \
                 ORDER BY workflow_runs.started_at DESC LIMIT :limit OFFSET :offset"
        ),
        named_params! { ":repo_id": repo_id, ":limit": limit as i64, ":offset": offset as i64 },
    )
}

/// Like `list_workflow_runs` but with explicit limit and offset for pagination.
/// `list_workflow_runs` is kept for TUI callers that return all runs.
pub fn list_workflow_runs_paginated(
    conn: &Connection,
    worktree_id: &str,
    limit: usize,
    offset: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    list_workflow_runs_filtered_paginated(
        conn,
        worktree_id,
        None,
        limit,
        offset,
        RunListFlags::default(),
    )
}

/// List recent root workflow runs (those with no parent workflow run) across all
/// worktrees, ordered by started_at DESC.  Used in the TUI per-worktree slot so that
/// the root run wins over any concurrently-active child run.
pub fn list_root_workflow_runs(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
                 WHERE parent_workflow_run_id IS NULL AND {NOT_DRY_RUN} \
                 ORDER BY started_at DESC LIMIT :limit"
        ),
        named_params! { ":limit": limit as i64 },
    )
}

/// List active (running or waiting) and recently-terminated root workflow runs that have no
/// associated worktree (`worktree_id IS NULL`).  These are repo- or ticket-targeted
/// workflows (e.g. `label-all-tickets`) that the TUI status bar would otherwise
/// never show.
///
/// Recently-terminated runs (ended within the last 60 seconds) are included so that the
/// terminal-transition detector has at least one poll tick to observe the
/// `running → completed/failed` flip and fire the corresponding notification.
pub fn list_active_non_worktree_workflow_runs(
    conn: &Connection,
    limit: i64,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
                 WHERE parent_workflow_run_id IS NULL \
                   AND {NOT_DRY_RUN} \
                   AND worktree_id IS NULL \
                   AND (\
                       status IN ('running', 'waiting') \
                       OR (\
                           status IN ({TERMINAL_RUN_STATUSES_SQL}) \
                           AND ended_at >= datetime('now', '-60 seconds')\
                       )\
                   ) \
                 ORDER BY started_at DESC LIMIT :limit"
        ),
        named_params! { ":limit": limit },
    )
}

/// Walk the active child chain starting from `root_run_id` and return the
/// ordered list of `(id, workflow_name)` pairs below the root (the root is
/// excluded — the caller already has it).
///
/// Iterates at most `MAX_WORKFLOW_DEPTH` times to match the execution depth cap.
pub fn get_active_chain_for_run(
    conn: &Connection,
    root_run_id: &str,
) -> Result<Vec<(String, String)>> {
    const MAX_DEPTH: usize = 5;
    let mut chain: Vec<(String, String)> = Vec::new();
    let mut current_id = root_run_id.to_string();
    for _ in 0..MAX_DEPTH {
        let mut stmt = conn.prepare_cached(
            "SELECT id, workflow_name FROM workflow_runs \
                 WHERE parent_workflow_run_id = :parent_workflow_run_id \
                   AND status IN ('running', 'waiting') \
                 LIMIT 1",
        )?;
        let result: Option<(String, String)> = stmt
            .query_row(
                named_params! { ":parent_workflow_run_id": current_id },
                |row| Ok((row.get("id")?, row.get("workflow_name")?)),
            )
            .optional()?;
        match result {
            Some((child_id, child_name)) => {
                chain.push((child_id.clone(), child_name));
                current_id = child_id;
            }
            None => break,
        }
    }
    Ok(chain)
}

/// Load runs for a single worktree, or the most recent `global_limit` runs across all
/// worktrees when `worktree_id` is `None`. Consolidates the scoped-vs-global branching
/// that would otherwise be duplicated at every call site.
pub fn list_workflow_runs_for_scope(
    conn: &Connection,
    worktree_id: Option<&str>,
    global_limit: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    match worktree_id {
        Some(wt_id) => list_workflow_runs(conn, wt_id),
        None => list_all_workflow_runs(conn, global_limit),
    }
}

/// List recent workflow runs for a specific repo, ordered by started_at DESC.
/// Includes runs from all worktrees belonging to the repo, plus any repo-targeted runs.
/// Matches via `workflow_runs.repo_id` OR via the worktree join, since worktree-targeted
/// runs may have `repo_id = NULL` and are only linked to the repo through `worktrees.repo_id`.
pub fn list_workflow_runs_for_repo(
    conn: &Connection,
    repo_id: &str,
    limit: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT DISTINCT workflow_runs.* \
             FROM workflow_runs \
             LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
             WHERE (workflow_runs.repo_id = :repo_id OR worktrees.repo_id = :repo_id) \
               AND {NOT_DRY_RUN} \
             ORDER BY workflow_runs.started_at DESC LIMIT :limit"
        ),
        named_params! { ":repo_id": repo_id, ":limit": limit as i64 },
    )
}

/// List workflow runs filtered by a set of statuses and scoped to a single repo.
/// Covers both direct association (`workflow_runs.repo_id = repo_id`) and indirect
/// association via a worktree (`worktrees.repo_id = repo_id`).
/// When `statuses` is empty, defaults to `[running, waiting, pending]`.
/// Only includes runs whose associated worktree is `active` (or runs with no worktree).
/// Ordered by `started_at DESC`.
pub fn list_active_workflow_runs_for_repo(
    conn: &Connection,
    repo_id: &str,
    statuses: &[WorkflowRunStatus],
) -> Result<Vec<ConductorWorkflowRun>> {
    list_workflow_runs_page(
        conn,
        &WorkflowRunListFilter {
            statuses,
            repo_id: Some(repo_id),
            worktree_id: None,
            // A running smoke is genuinely active for its few seconds.
            include_inactive: false,
            include_dry_run: true,
            top_level_only: false,
            limit: 500,
            offset: 0,
        },
    )
}

/// Filter for [`list_workflow_runs_page`].
pub struct WorkflowRunListFilter<'a> {
    /// Statuses to include. Empty defaults to `[running, waiting, pending]`.
    pub statuses: &'a [WorkflowRunStatus],
    /// Restrict to a repo (direct `repo_id` or via the run's worktree).
    pub repo_id: Option<&'a str>,
    /// Restrict to a single worktree.
    pub worktree_id: Option<&'a str>,
    /// Include runs on merged and abandoned worktrees.
    pub include_inactive: bool,
    /// Include dry-run runs and their child runs.
    pub include_dry_run: bool,
    /// Drop child runs (those with a parent workflow run) before `limit`/`offset` apply.
    pub top_level_only: bool,
    pub limit: usize,
    pub offset: usize,
}

/// List workflow runs matching `f`, newest first (`started_at DESC, id DESC`, the
/// second key keeps offset pages stable when two runs share a start time).
///
/// The one SELECT/JOIN/guard/ORDER BY behind every cross-worktree run list: used by
/// `list_active_workflow_runs`, `list_active_workflow_runs_for_repo`,
/// `list_all_workflow_runs_filtered_paginated` and the `GET /api/workflows/runs` route.
/// No `DISTINCT`: `worktrees.id` is the primary key, so the join yields at most one row
/// per run.
pub fn list_workflow_runs_page(
    conn: &Connection,
    f: &WorkflowRunListFilter,
) -> Result<Vec<ConductorWorkflowRun>> {
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    let statuses = effective_statuses(f.statuses);
    clauses.push(format!(
        "workflow_runs.status IN ({})",
        sql_placeholders(statuses.len())
    ));
    params.extend(
        statuses
            .iter()
            .map(|s| rusqlite::types::Value::Text(s.to_string())),
    );
    if let Some(repo_id) = f.repo_id {
        clauses.push("(workflow_runs.repo_id = ? OR worktrees.repo_id = ?)".to_string());
        params.push(rusqlite::types::Value::Text(repo_id.to_owned()));
        params.push(rusqlite::types::Value::Text(repo_id.to_owned()));
    }
    if let Some(wt) = f.worktree_id {
        clauses.push("workflow_runs.worktree_id = ?".to_string());
        params.push(rusqlite::types::Value::Text(wt.to_owned()));
    }
    if !f.include_inactive {
        clauses.push(format!("({ACTIVE_WORKTREE_GUARD})"));
    }
    if f.top_level_only {
        clauses.push(top_level_predicate!().to_string());
    }
    if !f.include_dry_run {
        clauses.push(NOT_DRY_RUN.to_string());
    }
    let where_sql = if clauses.is_empty() {
        "1 = 1".to_string()
    } else {
        clauses.join(" AND ")
    };
    params.push(rusqlite::types::Value::Integer(f.limit as i64));
    params.push(rusqlite::types::Value::Integer(f.offset as i64));

    let sql = format!(
        "SELECT workflow_runs.* \
             FROM workflow_runs \
             LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
             WHERE {where_sql} \
             ORDER BY workflow_runs.started_at DESC, workflow_runs.id DESC \
             LIMIT ? OFFSET ?"
    );
    query_runs(conn, &sql, rusqlite::params_from_iter(params.iter()))
}

/// Batch-lookup the parent `workflow_run_id` for a set of agent run IDs.
///
/// Uses `workflow_run_steps.child_run_id` to find the link.  Returns a map
/// of `agent_run_id → workflow_run_id`.  Agent runs that are not linked to
/// any workflow step are simply absent from the map.
///
/// Avoids N+1 queries — one SQL round-trip regardless of slice size.
pub fn get_workflow_run_ids_for_agent_runs(
    conn: &Connection,
    agent_run_ids: &[&str],
) -> Result<std::collections::HashMap<String, String>> {
    if agent_run_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = sql_placeholders(agent_run_ids.len());
    let sql = format!(
        "SELECT child_run_id, workflow_run_id \
             FROM workflow_run_steps \
             WHERE child_run_id IN ({placeholders}) \
             GROUP BY child_run_id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut map = std::collections::HashMap::new();
    let params_iter = rusqlite::params_from_iter(agent_run_ids.iter());
    let rows = stmt.query_map(params_iter, |row| {
        Ok((
            row.get::<_, String>("child_run_id")?,
            row.get::<_, String>("workflow_run_id")?,
        ))
    })?;
    for row in rows {
        let (child_run_id, workflow_run_id) = row?;
        map.insert(child_run_id, workflow_run_id);
    }
    Ok(map)
}

/// Fetch the active waiting gate step for each of the given run IDs in one query.
///
/// Returns a map from workflow_run_id → the single `running`/`waiting` gate step for that
/// run.  Runs that have no waiting gate are absent from the map.
pub fn find_waiting_gates_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, WorkflowRunStep>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = sql_placeholders(run_ids.len());
    let sql = format!(
        "{} \
             WHERE s.workflow_run_id IN ({placeholders}) AND {gate_pred} \
               AND s.gate_approved_at IS NULL \
               AND s.status IN ('running', 'waiting') \
             ORDER BY s.workflow_run_id, s.position DESC",
        *STEP_SELECT_EXPANDED,
        gate_pred = gate_step_sql("s"),
    );
    let steps: Vec<WorkflowRunStep> = {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(run_ids.iter().copied()),
            row_to_workflow_step,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let steps: Vec<WorkflowRunStep> = steps
        .into_iter()
        .map(crate::workflow::helpers::backfill_gate_type)
        .collect();
    // Keep only the highest-position step per run (ORDER BY position DESC means
    // the first row for each run_id is the one we want).
    let mut map: HashMap<String, WorkflowRunStep> = HashMap::new();
    for step in steps {
        map.entry(step.workflow_run_id.clone()).or_insert(step);
    }
    Ok(map)
}

/// Find the waiting gate step for a workflow run.
pub fn find_waiting_gate(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<Option<WorkflowRunStep>> {
    Ok(conn
            .query_row(
                &format!(
                    "{} \
                     WHERE s.workflow_run_id = :workflow_run_id AND {gate_pred} AND s.gate_approved_at IS NULL \
                       AND s.status IN ('running', 'waiting') \
                     ORDER BY s.position DESC LIMIT 1",
                    *STEP_SELECT_EXPANDED,
                    gate_pred = gate_step_sql("s"),
                ),
                named_params! { ":workflow_run_id": workflow_run_id },
                row_to_workflow_step,
            )
            .optional()?
            .map(crate::workflow::helpers::backfill_gate_type))
}

/// List all gate steps currently in `waiting` status across all workflow runs.
///
/// Returns `(step, workflow_name, target_label)` tuples. Used by the TUI and
/// conductor-web pollers to fire cross-process gate-waiting notifications.
pub fn list_all_waiting_gate_steps(
    conn: &Connection,
) -> Result<Vec<(WorkflowRunStep, String, Option<String>)>> {
    let placeholders = sql_placeholders(WorkflowRunStatus::ACTIVE.len());
    let sql = format!(
        "SELECT {cols}, r.workflow_name, r.target_label \
             FROM workflow_run_steps s \
             JOIN workflow_runs r ON r.id = s.workflow_run_id \
             WHERE {gate_pred} AND s.status = 'waiting' \
             AND r.status IN ({placeholders}) \
             ORDER BY s.started_at",
        cols = *STEP_COLUMNS_WITH_PREFIX,
        gate_pred = gate_step_sql("s"),
    );
    crate::db::query_collect(
        conn,
        &sql,
        rusqlite::params_from_iter(WorkflowRunStatus::active_strings().iter()),
        waiting_gate_step_row_mapper,
    )
}

/// List gate steps currently in `waiting` status for a specific repo.
///
/// Returns enriched [`PendingGateRow`] values that include the worktree branch and linked
/// ticket source_id so the TUI can display context without additional queries.
pub fn list_waiting_gate_steps_for_repo(
    conn: &Connection,
    repo_id: &str,
) -> Result<Vec<PendingGateRow>> {
    let active_strings = WorkflowRunStatus::active_strings();
    let status_placeholders = sql_placeholders(active_strings.len());
    let sql = format!(
            "SELECT {cols}, r.workflow_name, r.target_label, wt.branch, t.source_id AS ticket_ref, r.workflow_title \
             FROM workflow_run_steps s \
             JOIN workflow_runs r ON r.id = s.workflow_run_id \
             LEFT JOIN worktrees wt ON wt.id = r.worktree_id \
             LEFT JOIN tickets t ON t.id = r.ticket_id \
             WHERE {gate_pred} AND s.status = 'waiting' \
             AND r.status IN ({status_placeholders}) \
             AND (r.repo_id = ? OR wt.repo_id = ?) \
             ORDER BY s.started_at",
            cols = *STEP_COLUMNS_WITH_PREFIX,
            gate_pred = gate_step_sql("s"),
        );
    let mut all_params: Vec<rusqlite::types::Value> = active_strings
        .iter()
        .map(|s| rusqlite::types::Value::Text(s.to_string()))
        .collect();
    // repo_id appears twice in the WHERE clause (once for r.repo_id, once for wt.repo_id)
    all_params.push(rusqlite::types::Value::Text(repo_id.to_owned()));
    all_params.push(rusqlite::types::Value::Text(repo_id.to_owned()));
    crate::db::query_collect(
        conn,
        &sql,
        rusqlite::params_from_iter(all_params.iter()),
        pending_gate_row_mapper,
    )
}

/// Batch-walk active child chains for all given root run IDs in a single recursive CTE query.
///
/// Returns a map from `root_run_id` to the ordered list of `(child_id, child_workflow_name)`
/// pairs below that root (depth >= 1, ascending). Roots with no active children are absent
/// from the map. Depth is capped at 5 to match `get_active_chain_for_run`.
fn get_active_chains_for_runs_batch(
    conn: &Connection,
    root_ids: &[&str],
) -> Result<HashMap<String, Vec<(String, String)>>> {
    if root_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = sql_placeholders(root_ids.len());
    // Seed the CTE with the root runs themselves (depth = 0), then recursively
    // follow active children up to depth 5 (= MAX_DEPTH in get_active_chain_for_run).
    let sql = format!(
        "WITH RECURSIVE chain(root_id, id, workflow_name, depth) AS (\
               SELECT id, id, workflow_name, 0 \
               FROM workflow_runs WHERE id IN ({placeholders}) \
               UNION ALL \
               SELECT c.root_id, r.id, r.workflow_name, c.depth + 1 \
               FROM chain c \
               JOIN workflow_runs r ON r.parent_workflow_run_id = c.id \
               WHERE r.status IN ('running', 'waiting') \
                 AND c.depth < 5 \
             ) \
             SELECT root_id, id, workflow_name, depth \
             FROM chain \
             WHERE depth >= 1 \
             ORDER BY root_id, depth"
    );
    let params: Vec<rusqlite::types::Value> = root_ids
        .iter()
        .map(|s| rusqlite::types::Value::Text(s.to_string()))
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let root_id: String = row.get(0)?;
        let child_id: String = row.get(1)?;
        let child_name: String = row.get(2)?;
        map.entry(root_id).or_default().push((child_id, child_name));
    }
    Ok(map)
}

/// The first running step of a leaf run.
struct RunningStep {
    step_id: String,
    step_name: String,
    iteration: i64,
}

/// Batch-fetch the first running step for each of the given leaf run IDs.
///
/// Returns a map from `leaf_run_id` to its [`RunningStep`]. The first running step
/// by ascending position is returned per run, matching the per-leaf `LIMIT 1` semantics.
fn get_running_steps_for_leaf_runs(
    conn: &Connection,
    leaf_ids: &[String],
) -> Result<HashMap<String, RunningStep>> {
    if leaf_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = sql_placeholders(leaf_ids.len());
    let sql = format!(
        "SELECT id, workflow_run_id, step_name, iteration \
             FROM workflow_run_steps \
             WHERE workflow_run_id IN ({placeholders}) AND status = 'running' \
             ORDER BY workflow_run_id, position ASC"
    );
    let params: Vec<rusqlite::types::Value> = leaf_ids
        .iter()
        .map(|s| rusqlite::types::Value::Text(s.clone()))
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut map: HashMap<String, RunningStep> = HashMap::new();
    while let Some(row) = rows.next()? {
        let run_id: String = row.get("workflow_run_id")?;
        // Take only the first (lowest-position) row per run_id.
        map.entry(run_id).or_insert_with(|| {
            let step_id: String = row.get("id").unwrap_or_else(|e| {
                tracing::warn!("row.get('id') failed: {e}");
                String::new()
            });
            let step_name: String = row.get("step_name").unwrap_or_else(|e| {
                tracing::warn!("row.get('step_name') failed: {e}");
                String::new()
            });
            let iteration: i64 = row.get("iteration").unwrap_or_else(|e| {
                tracing::warn!("row.get('iteration') failed: {e}");
                0
            });
            RunningStep {
                step_id,
                step_name,
                iteration,
            }
        });
    }
    Ok(map)
}

/// Fetch the currently-running step for each of the given (root) workflow run IDs.
/// Returns a map from root `workflow_run_id` to a `WorkflowStepSummary`.
///
/// For each root run the method walks down the active child chain to find the
/// deepest active sub-workflow run (the *leaf*), queries its running step, and
/// populates `workflow_chain` with the ordered workflow names from the root down
/// to (but not including) the leaf's own name — which is already available via
/// the `workflow_name` field of the root's `WorkflowRun`.
///
/// An empty `run_ids` slice returns an empty map without hitting the DB.
/// Uses batch queries (3 total) regardless of N to avoid N+1 round-trips.
pub fn get_step_summaries_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, WorkflowStepSummary>> {
    step_summaries_impl(conn, run_ids, false).map(|(summaries, _)| summaries)
}

/// [`get_step_summaries_for_runs`] plus the attempt label of each root's running step (see
/// [`get_current_step_attempts_for_runs`]), resolving the active chains and running steps
/// once instead of once per function.
pub fn get_step_summaries_and_attempts_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<(
    HashMap<String, WorkflowStepSummary>,
    HashMap<String, crate::workflow::StepAttempt>,
)> {
    step_summaries_impl(conn, run_ids, true)
}

type StepSummaries = HashMap<String, WorkflowStepSummary>;
type StepAttempts = HashMap<String, crate::workflow::StepAttempt>;

fn step_summaries_impl(
    conn: &Connection,
    run_ids: &[&str],
    with_attempts: bool,
) -> Result<(StepSummaries, StepAttempts)> {
    if run_ids.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }

    // 1. Fetch workflow names for the root runs (single query).
    let placeholders = sql_placeholders(run_ids.len());
    let name_sql =
        format!("SELECT id, workflow_name FROM workflow_runs WHERE id IN ({placeholders})");
    let name_params: Vec<&dyn rusqlite::ToSql> =
        run_ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let mut name_stmt = conn.prepare(&name_sql)?;
    let mut name_rows = name_stmt.query(name_params.as_slice())?;
    let mut root_names: HashMap<String, String> = HashMap::new();
    while let Some(row) = name_rows.next()? {
        let id: String = row.get("id")?;
        let name: String = row.get("workflow_name")?;
        root_names.insert(id, name);
    }

    // 2. Walk all active child chains for all roots in one recursive CTE query.
    let chains_map = get_active_chains_for_runs_batch(conn, run_ids)?;

    // Derive the leaf run ID per root (deepest child, or root itself).
    let leaf_ids: Vec<String> = run_ids
        .iter()
        .map(|root_id| leaf_run_id(&chains_map, root_id).to_string())
        .collect();

    // 3. Batch-fetch the running step for all leaf runs (single query).
    let steps_map = get_running_steps_for_leaf_runs(conn, &leaf_ids)?;

    // Re-assemble WorkflowStepSummary entries.
    let mut map: HashMap<String, WorkflowStepSummary> = HashMap::new();
    let mut attempts_map: StepAttempts = HashMap::new();
    // Each leaf run's labels, computed once however many roots share it.
    let mut by_leaf: HashMap<String, StepAttempts> = HashMap::new();
    for root_id in run_ids {
        let Some(root_name) = root_names.get(*root_id) else {
            continue;
        };

        let child_chain = chains_map.get(*root_id).map(Vec::as_slice).unwrap_or(&[]);

        let leaf_id = leaf_run_id(&chains_map, root_id);

        if let Some(RunningStep {
            step_name,
            step_id,
            iteration,
            ..
        }) = steps_map.get(leaf_id)
        {
            if with_attempts {
                let attempts = match by_leaf.entry(leaf_id.to_string()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        // Best effort: a failed label lookup leaves this leaf unlabelled
                        // and must not discard the step summaries.
                        let attempts =
                            crate::workflow::step_attempts_for_run_or_empty(conn, e.key());
                        e.insert(attempts)
                    }
                };
                if let Some(a) = attempts.get(step_id) {
                    attempts_map.insert(root_id.to_string(), *a);
                }
            }

            // For single-level (no children), expose an empty vec to keep
            // existing rendering unchanged. Otherwise build:
            // root_name + child names excluding the leaf (which owns the step).
            let workflow_chain = if child_chain.is_empty() {
                Vec::new()
            } else {
                let mut wc = vec![root_name.clone()];
                // child_chain is (id, name); exclude the last entry (the leaf).
                wc.extend(
                    child_chain[..child_chain.len() - 1]
                        .iter()
                        .map(|(_, name)| name.clone()),
                );
                wc
            };

            map.insert(
                root_id.to_string(),
                WorkflowStepSummary {
                    step_name: step_name.clone(),
                    iteration: *iteration,
                    workflow_chain,
                },
            );
        }
    }
    Ok((map, attempts_map))
}

/// The run that owns the current step of `root_id`: the deepest active child run in
/// `chains` (as from [`get_active_chains_for_runs_batch`]), else the root itself.
fn leaf_run_id<'a>(
    chains: &'a HashMap<String, Vec<(String, String)>>,
    root_id: &'a str,
) -> &'a str {
    chains
        .get(root_id)
        .and_then(|chain| chain.last())
        .map(|(id, _)| id.as_str())
        .unwrap_or(root_id)
}

/// The attempt label of the currently-running step for each of the given (root) run IDs.
///
/// Resolves the running step the same way as [`get_step_summaries_for_runs`] (the deepest
/// active child run, else the root) and labels it from that run's own definition and rows
/// (see [`crate::workflow::step_attempts_for_run`]). Keyed by root run id; a root whose
/// running step can run only once, or that has no running step, is absent.
pub fn get_current_step_attempts_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, crate::workflow::StepAttempt>> {
    step_summaries_impl(conn, run_ids, true).map(|(_, attempts)| attempts)
}

/// Lightweight cancellation check — queries only the status column.
///
/// Returns `true` when the run exists and its status is `cancelled`.
/// Returns `false` for any other status or if the run is not found.
/// Propagates DB errors so callers can decide how to handle them.
pub fn is_workflow_cancelled(conn: &Connection, run_id: &str) -> Result<bool> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |row| row.get("status"),
        )
        .optional()?;
    Ok(status.as_deref() == Some("cancelled"))
}

/// Return the start-to-end times in milliseconds of the most recent completed runs of
/// the given workflow name. Returns up to `limit` durations, newest first.
///
/// Computed from `started_at`/`ended_at`, because production runs never get a
/// `total_duration_ms`. Dry runs are excluded.
pub fn get_completed_run_durations(
    conn: &Connection,
    workflow_name: &str,
    limit: usize,
) -> Result<Vec<i64>> {
    Ok(recent_completed_runs(conn, workflow_name, limit)?
        .into_iter()
        .map(|(_, duration_ms)| duration_ms)
        .collect())
}

/// The newest completed runs of a workflow as `(run_id, duration_ms)`, without dry runs and
/// runs whose timestamps don't give a positive duration.
fn recent_completed_runs(
    conn: &Connection,
    workflow_name: &str,
    limit: usize,
) -> Result<Vec<(String, i64)>> {
    let sql = format!(
        "SELECT id, \
                CAST(ROUND((julianday(ended_at) - julianday(started_at)) * 86400000) AS INTEGER) AS duration_ms \
         FROM workflow_runs \
         WHERE workflow_name = :workflow_name \
           AND status = 'completed' \
           AND {NOT_DRY_RUN} \
           AND julianday(ended_at) > julianday(started_at) \
         ORDER BY ended_at DESC \
         LIMIT :limit"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(
        named_params! { ":workflow_name": workflow_name, ":limit": limit as i64 },
        |row| Ok((row.get("id")?, row.get("duration_ms")?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Return when each completed step ran in the most recent completed runs of a workflow,
/// newest run first, with steps ordered by start. Dry runs are excluded.
///
/// Offsets are milliseconds since the run's `started_at`.
pub fn get_completed_run_timelines(
    conn: &Connection,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<Vec<CompletedRunTimeline>> {
    let runs = recent_completed_runs(conn, workflow_name, limit_runs)?;
    if runs.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders = sql_placeholders(runs.len());
    let step_sql = format!(
        "SELECT s.workflow_run_id, s.step_name, \
                CAST(ROUND((julianday(s.started_at) - julianday(r.started_at)) * 86400000) AS INTEGER) AS started_ms, \
                CAST(ROUND((julianday(s.ended_at) - julianday(r.started_at)) * 86400000) AS INTEGER) AS ended_ms \
         FROM workflow_run_steps s \
         JOIN workflow_runs r ON r.id = s.workflow_run_id \
         WHERE s.workflow_run_id IN ({placeholders}) \
           AND s.status = 'completed' \
           AND julianday(s.ended_at) >= julianday(s.started_at) \
         ORDER BY started_ms, s.position"
    );
    let mut stmt = conn.prepare(&step_sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(runs.iter().map(|(id, _)| id)),
        |row| {
            let run_id: String = row.get("workflow_run_id")?;
            let step = TimelineStep {
                step_name: row.get("step_name")?,
                started_ms: row.get("started_ms")?,
                ended_ms: row.get("ended_ms")?,
            };
            Ok((run_id, step))
        },
    )?;
    let mut steps_by_run: HashMap<String, Vec<TimelineStep>> = HashMap::new();
    for row in rows {
        let (run_id, step) = row?;
        steps_by_run.entry(run_id).or_default().push(step);
    }

    Ok(runs
        .into_iter()
        .map(|(id, ended_ms)| CompletedRunTimeline {
            ended_ms,
            steps: steps_by_run.remove(&id).unwrap_or_default(),
        })
        .collect())
}

/// Batch-fetch the LLM `estimated_minutes` from plan-step structured output
/// for the given run IDs. Returns a map of `run_id → estimate_ms`.
///
/// Scans completed steps with non-null `structured_output` and parses the
/// JSON to find an `estimated_minutes` field. Only the first match per run
/// is returned.
pub fn get_plan_estimates_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, i64>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = sql_placeholders(run_ids.len());
    let sql = format!(
        "SELECT workflow_run_id, structured_output FROM workflow_run_steps \
             WHERE workflow_run_id IN ({placeholders}) \
               AND status = 'completed' \
               AND structured_output IS NOT NULL \
             ORDER BY position ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
        let run_id: String = row.get(0)?;
        let json_str: String = row.get(1)?;
        Ok((run_id, json_str))
    })?;

    let mut result: HashMap<String, i64> = HashMap::new();
    for row in rows {
        let (run_id, json_str) = row?;
        // Only keep the first match per run
        if result.contains_key(&run_id) {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_str) {
            if let Some(minutes) = val.get("estimated_minutes").and_then(|v| v.as_f64()) {
                result.insert(run_id, (minutes * 60_000.0) as i64);
            }
        }
    }
    Ok(result)
}

/// Return historical step durations grouped by step_name for a given workflow.
///
/// Queries completed steps from the most recent completed runs, without dry runs. Duration is
/// computed from `started_at`/`ended_at` timestamps since there is no
/// pre-computed duration column on steps.
///
/// Returns `step_name → Vec<duration_ms>`.
pub fn get_completed_step_durations(
    conn: &Connection,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<HashMap<String, Vec<i64>>> {
    // Phase 1: get IDs of recent completed runs
    let run_sql = format!(
        "SELECT id FROM workflow_runs \
         WHERE workflow_name = :workflow_name \
           AND status = 'completed' \
           AND {NOT_DRY_RUN} \
         ORDER BY ended_at DESC \
         LIMIT :limit"
    );
    let mut run_stmt = conn.prepare_cached(&run_sql)?;
    let run_ids: Vec<String> = run_stmt
        .query_map(
            named_params! { ":workflow_name": workflow_name, ":limit": limit_runs as i64 },
            |row| row.get("id"),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }

    // Phase 2: get step durations from those runs
    let placeholders = sql_placeholders(run_ids.len());
    let step_sql = format!(
            "SELECT step_name, \
                    CAST((julianday(ended_at) - julianday(started_at)) * 86400000 AS INTEGER) AS duration_ms \
             FROM workflow_run_steps \
             WHERE workflow_run_id IN ({placeholders}) \
               AND status = 'completed' \
               AND started_at IS NOT NULL \
               AND ended_at IS NOT NULL"
        );
    let mut step_stmt = conn.prepare(&step_sql)?;
    let rows = step_stmt.query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
        let name: String = row.get("step_name")?;
        let dur: i64 = row.get("duration_ms")?;
        Ok((name, dur))
    })?;

    let mut result: HashMap<String, Vec<i64>> = HashMap::new();
    for row in rows {
        let (name, dur) = row?;
        if dur > 0 {
            result.entry(name).or_default().push(dur);
        }
    }
    Ok(result)
}

/// Aggregate token usage per workflow name across all terminal runs (completed + failed).
/// Token averages are computed only over completed runs to avoid skewing with failed runs.
/// When `repo_id` is `Some`, restricts to runs for that repo.
pub fn get_workflow_token_aggregates(
    conn: &Connection,
    repo_id: Option<&str>,
) -> Result<Vec<WorkflowTokenAggregate>> {
    let mut stmt = conn.prepare_cached(&format!(
            "SELECT workflow_name, \
                    COALESCE(AVG(CASE WHEN status='completed' THEN total_input_tokens END), 0.0) AS avg_input, \
                    COALESCE(AVG(CASE WHEN status='completed' THEN total_output_tokens END), 0.0) AS avg_output, \
                    COALESCE(AVG(CASE WHEN status='completed' THEN total_cache_read_input_tokens END), 0.0) AS avg_cache_read, \
                    COALESCE(AVG(CASE WHEN status='completed' THEN total_cache_creation_input_tokens END), 0.0) AS avg_cache_creation, \
                    COUNT(*) AS run_count, \
                    COALESCE(CAST(SUM(CASE WHEN status='completed' THEN 1 ELSE 0 END) AS REAL) / NULLIF(COUNT(*), 0) * 100.0, 0.0) AS success_rate, \
                    MAX(workflow_title) AS workflow_title \
             FROM workflow_runs \
             WHERE status IN ({ENDED_RUN_STATUSES_SQL}) \
               AND (:repo_id IS NULL OR repo_id = :repo_id) \
             GROUP BY workflow_name \
             ORDER BY avg_input + avg_output DESC, run_count DESC"
        ))?;
    let rows = stmt.query_map(named_params! { ":repo_id": repo_id }, |row| {
        let workflow_title: Option<String> = row.get("workflow_title")?;
        Ok(WorkflowTokenAggregate {
            workflow_name: row.get("workflow_name")?,
            avg_input: row.get("avg_input")?,
            avg_output: row.get("avg_output")?,
            avg_cache_read: row.get("avg_cache_read")?,
            avg_cache_creation: row.get("avg_cache_creation")?,
            run_count: row.get("run_count")?,
            success_rate: row.get("success_rate")?,
            workflow_title,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Token totals grouped by time period (daily or weekly) for a specific workflow.
pub fn get_workflow_token_trend(
    conn: &Connection,
    workflow_name: &str,
    granularity: TimeGranularity,
) -> Result<Vec<WorkflowTokenTrendRow>> {
    let fmt = granularity_to_strftime_format(granularity);
    let sql = format!(
            "SELECT strftime('{fmt}', started_at) as period, \
                    COALESCE(SUM(total_input_tokens), 0) as total_input, \
                    COALESCE(SUM(total_output_tokens), 0) as total_output, \
                    COALESCE(SUM(total_cache_read_input_tokens), 0) as total_cache_read, \
                    COALESCE(SUM(total_cache_creation_input_tokens), 0) as total_cache_creation \
             FROM workflow_runs \
             WHERE workflow_name = :workflow_name AND status = 'completed' AND total_input_tokens IS NOT NULL \
             GROUP BY period \
             ORDER BY period DESC \
             LIMIT 30"
        );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(named_params! { ":workflow_name": workflow_name }, |row| {
        Ok(WorkflowTokenTrendRow {
            period: row.get("period")?,
            total_input: row.get("total_input")?,
            total_output: row.get("total_output")?,
            total_cache_read: row.get("total_cache_read")?,
            total_cache_creation: row.get("total_cache_creation")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Per-step average token usage across the N most recent completed runs of a workflow.
pub fn get_step_token_heatmap(
    conn: &Connection,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<Vec<StepTokenHeatmapRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT wrs.step_name, \
                    COALESCE(AVG(ar.input_tokens), 0.0) as avg_input, \
                    COALESCE(AVG(ar.output_tokens), 0.0) as avg_output, \
                    COALESCE(AVG(ar.cache_read_input_tokens), 0.0) as avg_cache_read, \
                    COUNT(DISTINCT wr.id) as run_count \
             FROM workflow_runs wr \
             JOIN workflow_run_steps wrs ON wrs.workflow_run_id = wr.id \
             JOIN agent_runs ar ON ar.id = wrs.child_run_id \
             WHERE wr.workflow_name = ?1 AND wr.status = 'completed' \
               AND wr.id IN ( \
                 {} \
               ) \
             GROUP BY wrs.step_name \
             ORDER BY (AVG(ar.input_tokens) + AVG(ar.output_tokens)) DESC",
        N_RECENT_COMPLETED_RUNS_SUBQUERY
    ))?;
    let rows = stmt.query_map(rusqlite::params![workflow_name, limit_runs as i64], |row| {
        Ok(StepTokenHeatmapRow {
            step_name: row.get("step_name")?,
            avg_input: row.get("avg_input")?,
            avg_output: row.get("avg_output")?,
            avg_cache_read: row.get("avg_cache_read")?,
            run_count: row.get("run_count")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Failure rate grouped by time period (daily or weekly) for a specific workflow.
/// Counts all terminal runs (completed + failed) per period and computes success rate.
pub fn get_workflow_failure_rate_trend(
    conn: &Connection,
    workflow_name: &str,
    granularity: TimeGranularity,
) -> Result<Vec<WorkflowFailureRateTrendRow>> {
    let fmt = granularity_to_strftime_format(granularity);
    let sql = format!(
            "SELECT strftime('{fmt}', started_at) AS period, \
                    COUNT(*) AS total_runs, \
                    SUM(CASE WHEN status='failed' THEN 1 ELSE 0 END) AS failed_runs, \
                    COALESCE(CAST(SUM(CASE WHEN status='completed' THEN 1 ELSE 0 END) AS REAL) / NULLIF(COUNT(*), 0) * 100.0, 0.0) AS success_rate \
             FROM workflow_runs \
             WHERE workflow_name = :workflow_name AND status IN ({ENDED_RUN_STATUSES_SQL}) \
             GROUP BY period \
             ORDER BY period DESC \
             LIMIT 30"
        );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(named_params! { ":workflow_name": workflow_name }, |row| {
        Ok(WorkflowFailureRateTrendRow {
            period: row.get("period")?,
            total_runs: row.get("total_runs")?,
            failed_runs: row.get("failed_runs")?,
            success_rate: row.get("success_rate")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Per-step failure statistics across the N most recent terminal runs of a workflow.
/// Only counts steps with status `completed` or `failed` (skipped steps are excluded).
pub fn get_step_failure_heatmap(
    conn: &Connection,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<Vec<StepFailureHeatmapRow>> {
    let mut stmt = conn.prepare_cached(&format!(
            "SELECT wrs.step_name, \
                    COUNT(*) AS total_executions, \
                    SUM(CASE WHEN wrs.status='failed' THEN 1 ELSE 0 END) AS failed_executions, \
                    COALESCE(CAST(SUM(CASE WHEN wrs.status='failed' THEN 1 ELSE 0 END) AS REAL) / NULLIF(COUNT(*), 0) * 100.0, 0.0) AS failure_rate, \
                    COALESCE(AVG(wrs.retry_count), 0.0) AS avg_retry_count \
             FROM workflow_runs wr \
             JOIN workflow_run_steps wrs ON wrs.workflow_run_id = wr.id \
             WHERE wr.workflow_name = ?1 \
               AND wr.status IN ({ENDED_RUN_STATUSES_SQL}) \
               AND wrs.status IN ('completed', 'failed') \
               AND wr.id IN ( \
                 {} \
               ) \
             GROUP BY wrs.step_name \
             ORDER BY failure_rate DESC, total_executions DESC",
            n_recent_ended_runs_subquery()
        ))?;
    let rows = stmt.query_map(rusqlite::params![workflow_name, limit_runs as i64], |row| {
        Ok(StepFailureHeatmapRow {
            step_name: row.get("step_name")?,
            total_executions: row.get("total_executions")?,
            failed_executions: row.get("failed_executions")?,
            failure_rate: row.get("failure_rate")?,
            avg_retry_count: row.get("avg_retry_count")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Per-step retry statistics across the N most recent terminal runs of a workflow.
/// Only counts steps with status `completed` or `failed` (skipped steps are excluded).
pub fn get_step_retry_analytics(
    conn: &Connection,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<Vec<StepRetryAnalyticsRow>> {
    let mut stmt = conn.prepare_cached(&format!(
            "SELECT wrs.step_name, \
                    COUNT(*) AS total_executions, \
                    SUM(CASE WHEN wrs.retry_count > 0 THEN 1 ELSE 0 END) AS executions_with_retries, \
                    COALESCE( \
                        CAST(SUM(CASE WHEN wrs.retry_count > 0 THEN 1 ELSE 0 END) AS REAL) \
                        / NULLIF(COUNT(*), 0) * 100.0, \
                        0.0 \
                    ) AS retry_rate, \
                    COALESCE(AVG(CASE WHEN wrs.retry_count > 0 THEN CAST(wrs.retry_count AS REAL) END), 0.0) AS avg_retry_count, \
                    COALESCE( \
                        CAST(SUM(CASE WHEN wrs.retry_count > 0 AND wrs.status = 'completed' THEN 1 ELSE 0 END) AS REAL) \
                        / NULLIF(SUM(CASE WHEN wrs.retry_count > 0 THEN 1 ELSE 0 END), 0) * 100.0, \
                        0.0 \
                    ) AS retry_success_rate \
             FROM workflow_runs wr \
             JOIN workflow_run_steps wrs ON wrs.workflow_run_id = wr.id \
             WHERE wr.workflow_name = ?1 \
               AND wr.status IN ({ENDED_RUN_STATUSES_SQL}) \
               AND wrs.status IN ('completed', 'failed') \
               AND wr.id IN ( \
                 {} \
               ) \
             GROUP BY wrs.step_name \
             ORDER BY retry_rate DESC, total_executions DESC",
            n_recent_ended_runs_subquery()
        ))?;
    let rows = stmt.query_map(rusqlite::params![workflow_name, limit_runs as i64], |row| {
        Ok(StepRetryAnalyticsRow {
            step_name: row.get("step_name")?,
            total_executions: row.get("total_executions")?,
            executions_with_retries: row.get("executions_with_retries")?,
            retry_rate: row.get("retry_rate")?,
            avg_retry_count: row.get("avg_retry_count")?,
            retry_success_rate: row.get("retry_success_rate")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Raw per-run metrics for completed runs of a workflow within the given day window.
/// Returns one row per run with duration_ms, input_tokens, output_tokens.
/// Binning happens client-side to avoid extra round-trips when switching metric toggles.
pub fn get_run_metrics(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
) -> Result<Vec<WorkflowRunMetricsRow>> {
    let mut stmt = conn.prepare_cached(
            "SELECT id, started_at, total_duration_ms, total_input_tokens, total_output_tokens, worktree_id, repo_id \
             FROM workflow_runs \
             WHERE workflow_name = :workflow_name \
               AND status = 'completed' \
               AND started_at >= datetime('now', '-' || :days || ' days') \
               AND (COALESCE(total_input_tokens, 0) > 0 OR COALESCE(total_output_tokens, 0) > 0 OR COALESCE(total_duration_ms, 0) > 0) \
             ORDER BY started_at DESC \
             LIMIT 10000",
        )?;
    let rows = stmt.query_map(
        named_params! { ":workflow_name": workflow_name, ":days": days },
        |row| {
            Ok(WorkflowRunMetricsRow {
                run_id: row.get("id")?,
                started_at: row.get("started_at")?,
                duration_ms: row.get("total_duration_ms")?,
                input_tokens: row.get("total_input_tokens")?,
                output_tokens: row.get("total_output_tokens")?,
                worktree_id: row.get("worktree_id")?,
                repo_id: row.get("repo_id")?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Compute P50/P75/P95/P99 percentiles for duration, cost, and total tokens.
///
/// Returns `None` when there are no qualifying completed runs with duration data.
pub fn get_workflow_percentiles(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
) -> crate::error::Result<Option<WorkflowPercentiles>> {
    let mut stmt = conn.prepare_cached(
            "WITH ranked AS ( \
               SELECT \
                 total_duration_ms, \
                 total_cost_usd, \
                 (COALESCE(total_input_tokens, 0) + COALESCE(total_output_tokens, 0)) AS total_tokens, \
                 ROW_NUMBER() OVER (ORDER BY total_duration_ms)   AS rn_dur, \
                 ROW_NUMBER() OVER (ORDER BY total_cost_usd)      AS rn_cost, \
                 ROW_NUMBER() OVER (ORDER BY (COALESCE(total_input_tokens,0) + COALESCE(total_output_tokens,0))) AS rn_tok, \
                 COUNT(*) OVER () AS cnt \
               FROM workflow_runs \
               WHERE workflow_name = :workflow_name \
                 AND status = 'completed' \
                 AND started_at >= datetime('now', '-' || :days || ' days') \
                 AND total_duration_ms IS NOT NULL \
             ) \
             SELECT \
               AVG(CASE WHEN rn_dur  = (cnt * 50 + 99) / 100 THEN total_duration_ms END) AS p50_duration_ms, \
               AVG(CASE WHEN rn_dur  = (cnt * 75 + 99) / 100 THEN total_duration_ms END) AS p75_duration_ms, \
               AVG(CASE WHEN rn_dur  = (cnt * 95 + 99) / 100 THEN total_duration_ms END) AS p95_duration_ms, \
               AVG(CASE WHEN rn_dur  = (cnt * 99 + 99) / 100 THEN total_duration_ms END) AS p99_duration_ms, \
               AVG(CASE WHEN rn_cost = (cnt * 50 + 99) / 100 THEN total_cost_usd    END) AS p50_cost_usd, \
               AVG(CASE WHEN rn_cost = (cnt * 75 + 99) / 100 THEN total_cost_usd    END) AS p75_cost_usd, \
               AVG(CASE WHEN rn_cost = (cnt * 95 + 99) / 100 THEN total_cost_usd    END) AS p95_cost_usd, \
               AVG(CASE WHEN rn_cost = (cnt * 99 + 99) / 100 THEN total_cost_usd    END) AS p99_cost_usd, \
               AVG(CASE WHEN rn_tok  = (cnt * 50 + 99) / 100 THEN total_tokens      END) AS p50_total_tokens, \
               AVG(CASE WHEN rn_tok  = (cnt * 75 + 99) / 100 THEN total_tokens      END) AS p75_total_tokens, \
               AVG(CASE WHEN rn_tok  = (cnt * 95 + 99) / 100 THEN total_tokens      END) AS p95_total_tokens, \
               AVG(CASE WHEN rn_tok  = (cnt * 99 + 99) / 100 THEN total_tokens      END) AS p99_total_tokens, \
               MAX(cnt) AS run_count \
             FROM ranked",
        )?;
    let row = stmt.query_row(
        named_params! { ":workflow_name": workflow_name, ":days": days },
        |row| {
            let run_count: Option<i64> = row.get("run_count")?;
            Ok((
                row.get::<_, Option<f64>>("p50_duration_ms")?,
                row.get::<_, Option<f64>>("p75_duration_ms")?,
                row.get::<_, Option<f64>>("p95_duration_ms")?,
                row.get::<_, Option<f64>>("p99_duration_ms")?,
                row.get::<_, Option<f64>>("p50_cost_usd")?,
                row.get::<_, Option<f64>>("p75_cost_usd")?,
                row.get::<_, Option<f64>>("p95_cost_usd")?,
                row.get::<_, Option<f64>>("p99_cost_usd")?,
                row.get::<_, Option<f64>>("p50_total_tokens")?,
                row.get::<_, Option<f64>>("p75_total_tokens")?,
                row.get::<_, Option<f64>>("p95_total_tokens")?,
                row.get::<_, Option<f64>>("p99_total_tokens")?,
                run_count,
            ))
        },
    )?;
    let run_count = row.12.unwrap_or(0);
    if run_count == 0 {
        return Ok(None);
    }
    Ok(Some(WorkflowPercentiles {
        p50_duration_ms: row.0,
        p75_duration_ms: row.1,
        p95_duration_ms: row.2,
        p99_duration_ms: row.3,
        p50_cost_usd: row.4,
        p75_cost_usd: row.5,
        p95_cost_usd: row.6,
        p99_cost_usd: row.7,
        p50_total_tokens: row.8,
        p75_total_tokens: row.9,
        p95_total_tokens: row.10,
        p99_total_tokens: row.11,
        run_count,
    }))
}

/// Compute the 30-day spike detection baseline for a workflow.
///
/// Returns `None` when fewer than `min_runs` completed root runs exist in the window,
/// or when `avg_cost_usd` is NULL (all runs have no cost data).
pub fn get_workflow_spike_baseline(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
    min_runs: usize,
) -> crate::error::Result<Option<crate::workflow::SpikeBaseline>> {
    let mut stmt = conn.prepare_cached(
            "WITH ranked AS ( \
               SELECT \
                 total_cost_usd, \
                 total_duration_ms, \
                 ROW_NUMBER() OVER (ORDER BY total_duration_ms) AS rn_dur, \
                 COUNT(*) OVER () AS cnt \
               FROM workflow_runs \
               WHERE workflow_name = :workflow_name \
                 AND status = 'completed' \
                 AND parent_workflow_run_id IS NULL \
                 AND started_at >= datetime('now', '-' || :days || ' days') \
                 AND total_duration_ms IS NOT NULL \
             ) \
             SELECT \
               AVG(total_cost_usd) AS avg_cost_usd, \
               AVG(CASE WHEN rn_dur = (cnt * 75 + 99) / 100 THEN total_duration_ms END) AS p75_duration_ms, \
               MAX(cnt) AS run_count \
             FROM ranked",
        )?;
    let row = stmt.query_row(
        named_params! { ":workflow_name": workflow_name, ":days": days },
        |row| {
            Ok((
                row.get::<_, Option<f64>>("avg_cost_usd")?,
                row.get::<_, Option<f64>>("p75_duration_ms")?,
                row.get::<_, Option<i64>>("run_count")?,
            ))
        },
    )?;
    let run_count = row.2.unwrap_or(0);
    if run_count < min_runs as i64 {
        return Ok(None);
    }
    let avg_cost_usd = match row.0 {
        Some(v) => v,
        None => return Ok(None),
    };
    let p75_duration_ms = row.1.unwrap_or(0.0);
    Ok(Some(crate::workflow::SpikeBaseline {
        avg_cost_usd,
        p75_duration_ms,
        run_count,
    }))
}

/// Compute passive regression signals for all workflows with sufficient recent run history.
///
/// Compares a recent window (`recent_days`) against a baseline window
/// (`[recent_days, recent_days + baseline_days]` days ago) using P75 for duration and
/// cost, and failure rate (percentage) for the third signal. Workflows with fewer than
/// `min_recent_runs` completed runs in the recent window are excluded.
///
/// Regression boolean flags are applied in Rust after the query using the threshold
/// constants from `constants.rs`, keeping the SQL readable and the raw numbers available
/// for display in the UI.
pub fn get_workflow_regression_signals(
    conn: &Connection,
    min_recent_runs: i64,
    recent_days: i64,
    baseline_days: i64,
) -> Result<Vec<WorkflowRegressionSignal>> {
    let mut stmt = conn.prepare_cached(&format!(
            // Two CTEs each computing per-workflow P75 for duration and cost via
            // ROW_NUMBER() OVER (PARTITION BY workflow_name), plus failure-rate aggregates.
            // INNER JOIN ensures workflows with no baseline history are excluded.
            "WITH recent_ranked AS (
               SELECT
                 workflow_name,
                 total_duration_ms,
                 total_cost_usd,
                 status,
                 workflow_title,
                 ROW_NUMBER() OVER (PARTITION BY workflow_name ORDER BY total_duration_ms) AS rn_dur,
                 ROW_NUMBER() OVER (PARTITION BY workflow_name ORDER BY total_cost_usd)   AS rn_cost,
                 COUNT(*) OVER (PARTITION BY workflow_name)                               AS cnt
               FROM workflow_runs
               WHERE status IN ({ENDED_RUN_STATUSES_SQL})
                 AND started_at >= datetime('now', '-' || :recent_days || ' days')
             ),
             recent AS (
               SELECT
                 workflow_name,
                 COUNT(*) AS total_runs,
                 SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) AS completed_runs,
                 AVG(CASE WHEN rn_dur  = (cnt * 75 + 99) / 100 THEN total_duration_ms END) AS p75_duration_ms,
                 AVG(CASE WHEN rn_cost = (cnt * 75 + 99) / 100 THEN total_cost_usd    END) AS p75_cost_usd,
                 COALESCE(CAST(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS REAL)
                   / NULLIF(COUNT(*), 0) * 100.0, 0.0)                                    AS failure_rate,
                 MAX(workflow_title)                                                        AS workflow_title
               FROM recent_ranked
               GROUP BY workflow_name
               HAVING COUNT(*) >= :min_recent_runs
             ),
             baseline_ranked AS (
               SELECT
                 workflow_name,
                 total_duration_ms,
                 total_cost_usd,
                 status,
                 ROW_NUMBER() OVER (PARTITION BY workflow_name ORDER BY total_duration_ms) AS rn_dur,
                 ROW_NUMBER() OVER (PARTITION BY workflow_name ORDER BY total_cost_usd)   AS rn_cost,
                 COUNT(*) OVER (PARTITION BY workflow_name)                               AS cnt
               FROM workflow_runs
               WHERE status IN ({ENDED_RUN_STATUSES_SQL})
                 AND started_at >= datetime('now', '-' || (:recent_days + :baseline_days) || ' days')
                 AND started_at <  datetime('now', '-' || :recent_days || ' days')
             ),
             baseline AS (
               SELECT
                 workflow_name,
                 COUNT(*) AS total_runs,
                 AVG(CASE WHEN rn_dur  = (cnt * 75 + 99) / 100 THEN total_duration_ms END) AS p75_duration_ms,
                 AVG(CASE WHEN rn_cost = (cnt * 75 + 99) / 100 THEN total_cost_usd    END) AS p75_cost_usd,
                 COALESCE(CAST(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS REAL)
                   / NULLIF(COUNT(*), 0) * 100.0, 0.0)                                    AS failure_rate
               FROM baseline_ranked
               GROUP BY workflow_name
             )
             SELECT
               r.workflow_name,
               r.total_runs          AS recent_runs,
               b.total_runs          AS baseline_runs,
               r.p75_duration_ms     AS recent_p75_duration_ms,
               b.p75_duration_ms     AS baseline_p75_duration_ms,
               r.p75_cost_usd        AS recent_p75_cost_usd,
               b.p75_cost_usd        AS baseline_p75_cost_usd,
               r.failure_rate        AS recent_failure_rate,
               b.failure_rate        AS baseline_failure_rate,
               r.workflow_title
             FROM recent r
             INNER JOIN baseline b ON r.workflow_name = b.workflow_name
             ORDER BY r.workflow_name"
        ))?;

    let rows = stmt.query_map(
            named_params! { ":recent_days": recent_days, ":min_recent_runs": min_recent_runs, ":baseline_days": baseline_days },
            |row| {
                let recent_runs: i64 = row.get("recent_runs")?;
                let baseline_runs: i64 = row.get("baseline_runs")?;
                let recent_p75_duration_ms: Option<f64> = row.get("recent_p75_duration_ms")?;
                let baseline_p75_duration_ms: Option<f64> = row.get("baseline_p75_duration_ms")?;
                let recent_p75_cost_usd: Option<f64> = row.get("recent_p75_cost_usd")?;
                let baseline_p75_cost_usd: Option<f64> = row.get("baseline_p75_cost_usd")?;
                let recent_failure_rate: f64 = row.get("recent_failure_rate")?;
                let baseline_failure_rate: f64 = row.get("baseline_failure_rate")?;
                let workflow_title: Option<String> = row.get("workflow_title")?;

                // Compute percentage change for duration and cost.
                let duration_change_pct =
                    pct_change(recent_p75_duration_ms, baseline_p75_duration_ms);
                let cost_change_pct = pct_change(recent_p75_cost_usd, baseline_p75_cost_usd);
                let failure_rate_change_pp = recent_failure_rate - baseline_failure_rate;

                Ok(WorkflowRegressionSignal {
                    workflow_name: row.get("workflow_name")?,
                    workflow_title,
                    recent_runs,
                    baseline_runs,
                    recent_p75_duration_ms,
                    baseline_p75_duration_ms,
                    duration_change_pct,
                    recent_p75_cost_usd,
                    baseline_p75_cost_usd,
                    cost_change_pct,
                    recent_failure_rate,
                    baseline_failure_rate,
                    failure_rate_change_pp,
                    // Flags set to false here; applied below using threshold constants.
                    duration_regressed: false,
                    cost_regressed: false,
                    failure_rate_regressed: false,
                })
            },
        )?;

    let mut signals: Vec<WorkflowRegressionSignal> = rows.collect::<rusqlite::Result<_>>()?;

    // Apply threshold flags in Rust so thresholds are co-located with their constants.
    for s in &mut signals {
        s.duration_regressed = s
            .duration_change_pct
            .map(|pct| pct > REGRESSION_DURATION_THRESHOLD_PCT)
            .unwrap_or(false);
        s.cost_regressed = s
            .cost_change_pct
            .map(|pct| pct > REGRESSION_COST_THRESHOLD_PCT)
            .unwrap_or(false);
        s.failure_rate_regressed = s.failure_rate_change_pp > REGRESSION_FAILURE_RATE_THRESHOLD_PP;
    }

    Ok(signals)
}

/// Per-gate-step aggregate analytics for a workflow within the given day window.
///
/// Only counts terminal gate steps (`status IN ('completed', 'failed')`).
/// Approval is inferred from `status`: `completed` = approved, `failed` = rejected.
/// Wait time is computed via julianday arithmetic on `started_at` / `ended_at`.
/// P50 and P95 percentiles are computed per step using the ROW_NUMBER CTE pattern.
pub fn get_gate_analytics(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
) -> Result<Vec<GateAnalyticsRow>> {
    let mut stmt = conn.prepare_cached(
            "WITH gate_rows AS ( \
               SELECT \
                 wrs.step_name, \
                 wrs.status, \
                 ROUND((julianday(wrs.ended_at) - julianday(wrs.started_at)) * 86400000) AS wait_ms, \
                 wrs.gate_feedback \
               FROM workflow_runs wr \
               JOIN workflow_run_steps wrs ON wrs.workflow_run_id = wr.id \
               WHERE wr.workflow_name = :workflow_name \
                 AND wrs.gate_type IS NOT NULL \
                 AND wrs.status IN ('completed', 'failed') \
                 AND wr.started_at >= datetime('now', '-' || :days || ' days') \
             ), \
             ranked AS ( \
               SELECT \
                 step_name, \
                 status, \
                 wait_ms, \
                 gate_feedback, \
                 ROW_NUMBER() OVER (PARTITION BY step_name ORDER BY wait_ms) AS rn, \
                 COUNT(*) OVER (PARTITION BY step_name) AS cnt \
               FROM gate_rows \
             ) \
             SELECT \
               step_name, \
               COUNT(*) AS total_gate_hits, \
               SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) AS approved_count, \
               SUM(CASE WHEN status = 'failed'    THEN 1 ELSE 0 END) AS rejected_count, \
               COALESCE(CAST(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) AS REAL) \
                 / NULLIF(COUNT(*), 0) * 100.0, 0.0) AS approval_rate, \
               AVG(wait_ms) AS avg_wait_ms, \
               AVG(CASE WHEN rn = (cnt * 50 + 99) / 100 THEN wait_ms END) AS p50_wait_ms, \
               AVG(CASE WHEN rn = (cnt * 95 + 99) / 100 THEN wait_ms END) AS p95_wait_ms, \
               AVG(CAST(LENGTH(gate_feedback) AS REAL)) AS avg_feedback_length \
             FROM ranked \
             GROUP BY step_name \
             ORDER BY total_gate_hits DESC, step_name",
        )?;
    let rows = stmt.query_map(
        named_params! { ":workflow_name": workflow_name, ":days": days },
        |row| {
            Ok(GateAnalyticsRow {
                step_name: row.get("step_name")?,
                total_gate_hits: row.get("total_gate_hits")?,
                approved_count: row.get("approved_count")?,
                rejected_count: row.get("rejected_count")?,
                approval_rate: row.get("approval_rate")?,
                avg_wait_ms: row.get("avg_wait_ms")?,
                p50_wait_ms: row.get("p50_wait_ms")?,
                p95_wait_ms: row.get("p95_wait_ms")?,
                avg_feedback_length: row.get("avg_feedback_length")?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Cross-workflow snapshot of all currently-waiting gate steps, ordered by `started_at` ASC
/// (longest-waiting first). `wait_ms_so_far` is computed via julianday arithmetic.
pub fn get_all_pending_gates(conn: &Connection) -> Result<Vec<PendingGateAnalyticsRow>> {
    let sql = format!(
            "SELECT \
               wrs.id AS step_id, \
               wrs.step_name, \
               COALESCE(wrs.gate_type, wrs.step_name) AS gate_type, \
               wrs.gate_prompt, \
               wr.workflow_name, \
               wr.id AS workflow_run_id, \
               COALESCE(wrs.started_at, datetime('now')) AS started_at, \
               CAST(ROUND((julianday('now') - julianday(COALESCE(wrs.started_at, datetime('now')))) * 86400000) AS INTEGER) AS wait_ms_so_far \
             FROM workflow_run_steps wrs \
             JOIN workflow_runs wr ON wr.id = wrs.workflow_run_id \
             WHERE wrs.status = 'waiting' \
               AND {gate_pred} \
             ORDER BY wrs.started_at ASC",
            gate_pred = gate_step_sql("wrs"),
        );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(PendingGateAnalyticsRow {
            step_id: row.get("step_id")?,
            step_name: row.get("step_name")?,
            gate_type: row.get("gate_type")?,
            gate_prompt: row.get("gate_prompt")?,
            workflow_name: row.get("workflow_name")?,
            workflow_run_id: row.get("workflow_run_id")?,
            started_at: row.get("started_at")?,
            wait_ms_so_far: row.get("wait_ms_so_far")?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::pct_change;
    use rusqlite::Connection;

    fn setup_db() -> Connection {
        crate::test_helpers::create_test_conn_fk_off()
    }

    #[test]
    fn list_active_non_worktree_returns_running_run() {
        let conn = setup_db();
        // foreign_keys = OFF so the parent_run_id FK is not enforced; value just needs to be non-null
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
             VALUES ('run-active', 'test-workflow', NULL, 'dummy-ar', 'running', datetime('now', '-10 seconds'))",
            [],
        )
        .unwrap();
        let runs = super::list_active_non_worktree_workflow_runs(&conn, 10).unwrap();
        assert!(
            runs.iter().any(|r| r.id == "run-active"),
            "active running run should be returned"
        );
    }

    #[test]
    fn list_active_non_worktree_returns_recently_completed_run() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at, ended_at) \
             VALUES ('run-recent', 'test-workflow', NULL, 'dummy-ar', 'completed', \
                     datetime('now', '-10 seconds'), datetime('now', '-5 seconds'))",
            [],
        )
        .unwrap();
        let runs = super::list_active_non_worktree_workflow_runs(&conn, 10).unwrap();
        assert!(
            runs.iter().any(|r| r.id == "run-recent"),
            "recently-completed run (ended 5s ago) should be returned"
        );
    }

    #[test]
    fn list_active_non_worktree_excludes_old_completed_run() {
        let conn = setup_db();
        // ended_at = 120 seconds ago → outside the 60 s window
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at, ended_at) \
             VALUES ('run-old', 'test-workflow', NULL, 'dummy-ar', 'completed', \
                     datetime('now', '-200 seconds'), datetime('now', '-120 seconds'))",
            [],
        )
        .unwrap();
        let runs = super::list_active_non_worktree_workflow_runs(&conn, 10).unwrap();
        assert!(
            !runs.iter().any(|r| r.id == "run-old"),
            "completed run ended 120s ago should NOT be returned"
        );
    }

    #[test]
    fn test_pct_change_helper() {
        // Both None → None.
        assert_eq!(pct_change(None, None), None);
        // Recent None → None.
        assert_eq!(pct_change(None, Some(100.0)), None);
        // Baseline None → None.
        assert_eq!(pct_change(Some(100.0), None), None);
        // Baseline zero → None (avoids division by zero).
        assert_eq!(pct_change(Some(100.0), Some(0.0)), None);
        // No change → 0%.
        let v = pct_change(Some(100.0), Some(100.0)).unwrap();
        assert!((v - 0.0).abs() < 1e-9, "expected 0% got {v}");
        // Positive change → positive pct.
        let v = pct_change(Some(150.0), Some(100.0)).unwrap();
        assert!((v - 50.0).abs() < 1e-9, "expected 50% got {v}");
        // Negative change → negative pct.
        let v = pct_change(Some(80.0), Some(100.0)).unwrap();
        assert!((v - (-20.0)).abs() < 1e-9, "expected -20% got {v}");
    }

    /// Regression test for #2130: get_plan_estimates_for_runs previously used
    /// `prepare_cached` which panics with variable-length IN clauses. Verify
    /// that querying multiple run IDs in a single call works correctly.
    #[test]
    fn get_plan_estimates_for_runs_multiple_ids() {
        let conn = setup_db();

        // Insert two workflow runs (foreign_keys = OFF, so no workflow needed).
        for id in &["run-est-1", "run-est-2"] {
            conn.execute(
                "INSERT INTO workflow_runs \
                 (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
                 VALUES (:id, 'test-wf', NULL, 'dummy-ar', 'completed', datetime('now'))",
                rusqlite::named_params! { ":id": id },
            )
            .unwrap();
        }

        // Insert a completed step with structured_output for run-est-1 (30 min → 1_800_000 ms).
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, structured_output) \
             VALUES ('step-1', 'run-est-1', 'plan', 'actor', 'completed', 0, '{\"estimated_minutes\": 30}')",
            [],
        )
        .unwrap();

        // Insert a completed step with structured_output for run-est-2 (10 min → 600_000 ms).
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, structured_output) \
             VALUES ('step-2', 'run-est-2', 'plan', 'actor', 'completed', 0, '{\"estimated_minutes\": 10}')",
            [],
        )
        .unwrap();

        // Insert a step without structured_output — should be ignored.
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, structured_output) \
             VALUES ('step-3', 'run-est-1', 'build', 'actor', 'completed', 1, NULL)",
            [],
        )
        .unwrap();

        // Query both runs at once — this exercises the variable-length IN clause that
        // previously triggered the prepare_cached bug.
        let estimates =
            super::get_plan_estimates_for_runs(&conn, &["run-est-1", "run-est-2"]).unwrap();

        assert_eq!(
            estimates.get("run-est-1"),
            Some(&1_800_000i64),
            "30 min → 1_800_000 ms"
        );
        assert_eq!(
            estimates.get("run-est-2"),
            Some(&600_000i64),
            "10 min → 600_000 ms"
        );

        // Empty input should return an empty map without querying the DB.
        let empty = super::get_plan_estimates_for_runs(&conn, &[]).unwrap();
        assert!(empty.is_empty(), "empty input → empty result");
    }

    /// Verify that token values stored on `workflow_run_steps` (Path X.1) surface
    /// on `WorkflowRunStep` when fetched via `find_waiting_gate` (which uses
    /// `STEP_SELECT_WITH_TOKENS` + `row_to_workflow_step`). Tokens used to come
    /// from a JOIN to `agent_runs`; after migration 081 they live directly on
    /// the step row.
    #[test]
    fn find_waiting_gate_propagates_step_tokens() {
        let conn = setup_db();

        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
             VALUES ('run-gate-1', 'test-wf', NULL, 'dummy-ar', 'running', datetime('now'))",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, \
              gate_type, child_run_id, \
              input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens) \
             VALUES ('step-gate-1', 'run-gate-1', 'review', 'gate', 'waiting', 0, \
                     'human_approval', NULL, 1000, 200, 50, 75)",
            [],
        )
        .unwrap();

        super::find_waiting_gate(&conn, "run-gate-1")
            .unwrap()
            .expect("should find a waiting gate step");

        let (input_tokens, output_tokens, cache_read, cache_creation): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_input_tokens, \
                 cache_creation_input_tokens FROM workflow_run_steps WHERE id = 'step-gate-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(input_tokens, Some(1000));
        assert_eq!(output_tokens, Some(200));
        assert_eq!(cache_read, Some(50));
        assert_eq!(cache_creation, Some(75));
    }

    #[test]
    fn find_waiting_gates_for_runs_empty_input_returns_empty() {
        let conn = setup_db();
        let result = super::find_waiting_gates_for_runs(&conn, &[]).unwrap();
        assert!(
            result.is_empty(),
            "empty input should return empty map without querying DB"
        );
    }

    #[test]
    fn waiting_gate_with_null_gate_type_is_found_and_backfilled() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at, repo_id) \
             VALUES ('run-null', 'test-wf', NULL, 'dummy-ar', 'waiting', datetime('now'), 'repo-null')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position) \
             VALUES ('s-null', 'run-null', 'human_approval', 'gate', 'waiting', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position) \
             VALUES ('s-actor', 'run-null', 'human_review', 'actor', 'waiting', 1)",
            [],
        )
        .unwrap();

        // A quality_gate row with NULL gate_type must never surface as approvable.
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position) \
             VALUES ('s-quality', 'run-null', 'quality_gate', 'gate', 'waiting', 2)",
            [],
        )
        .unwrap();

        let step = super::find_waiting_gate(&conn, "run-null")
            .unwrap()
            .expect("NULL-type gate row must be found");
        assert_eq!(step.id, "s-null");
        assert_eq!(step.gate_type.as_deref(), Some("human_approval"));

        let map = super::find_waiting_gates_for_runs(&conn, &["run-null"]).unwrap();
        assert_eq!(map["run-null"].id, "s-null");
        assert_eq!(map["run-null"].gate_type.as_deref(), Some("human_approval"));

        let all = super::list_all_waiting_gate_steps(&conn).unwrap();
        assert_eq!(all.len(), 1, "non-gate waiting rows must be excluded");
        assert_eq!(all[0].0.gate_type.as_deref(), Some("human_approval"));

        let repo_rows = super::list_waiting_gate_steps_for_repo(&conn, "repo-null").unwrap();
        assert_eq!(repo_rows.len(), 1, "quality_gate and actor rows excluded");
        assert_eq!(repo_rows[0].step.id, "s-null");
        assert_eq!(
            repo_rows[0].step.gate_type.as_deref(),
            Some("human_approval")
        );

        let pending = super::get_all_pending_gates(&conn).unwrap();
        assert_eq!(pending.len(), 1, "quality_gate and actor rows excluded");
        assert_eq!(pending[0].step_id, "s-null");
        assert_eq!(pending[0].gate_type, "human_approval");
    }

    #[test]
    fn find_waiting_gates_for_runs_returns_highest_position_gate_per_run() {
        let conn = setup_db();

        for run_id in &["run-g-1", "run-g-2"] {
            conn.execute(
                "INSERT INTO workflow_runs \
                 (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
                 VALUES (:id, 'test-wf', NULL, 'dummy-ar', 'running', datetime('now'))",
                rusqlite::named_params! { ":id": run_id },
            )
            .unwrap();
        }

        // run-g-1: two gate steps at positions 0 and 2 — should return position 2
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type) \
             VALUES ('sg-1a', 'run-g-1', 'approve-a', 'gate', 'waiting', 0, 'human_approval')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type) \
             VALUES ('sg-1b', 'run-g-1', 'approve-b', 'gate', 'running', 2, 'human_approval')",
            [],
        )
        .unwrap();

        // run-g-2: one gate step at position 1
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type) \
             VALUES ('sg-2', 'run-g-2', 'review', 'gate', 'waiting', 1, 'human_review')",
            [],
        )
        .unwrap();

        let result = super::find_waiting_gates_for_runs(&conn, &["run-g-1", "run-g-2"]).unwrap();

        assert_eq!(result.len(), 2, "both runs should have an entry");
        assert_eq!(
            result["run-g-1"].id, "sg-1b",
            "run-g-1 should return the highest-position gate (position 2)"
        );
        assert_eq!(
            result["run-g-2"].id, "sg-2",
            "run-g-2 should return its only gate step"
        );
    }

    #[test]
    fn find_waiting_gates_for_runs_excludes_runs_with_no_waiting_gate() {
        let conn = setup_db();

        for run_id in &["run-h-1", "run-h-2"] {
            conn.execute(
                "INSERT INTO workflow_runs \
                 (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
                 VALUES (:id, 'test-wf', NULL, 'dummy-ar', 'running', datetime('now'))",
                rusqlite::named_params! { ":id": run_id },
            )
            .unwrap();
        }

        // run-h-1: a completed (already approved) gate — should NOT appear
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type, gate_approved_at) \
             VALUES ('sh-1', 'run-h-1', 'approve', 'gate', 'completed', 0, 'human_approval', datetime('now'))",
            [],
        )
        .unwrap();

        // run-h-2: a waiting gate — should appear
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type) \
             VALUES ('sh-2', 'run-h-2', 'review', 'gate', 'waiting', 0, 'human_review')",
            [],
        )
        .unwrap();

        let result = super::find_waiting_gates_for_runs(&conn, &["run-h-1", "run-h-2"]).unwrap();

        assert!(
            !result.contains_key("run-h-1"),
            "run with no unapproved gate should be absent"
        );
        assert!(
            result.contains_key("run-h-2"),
            "run with waiting gate should be present"
        );
    }

    /// Verify that `find_waiting_gate` returns `None` for a token-only step that has no
    /// linked `agent_run` — token fields should be `None` rather than causing an error.
    #[test]
    fn find_waiting_gate_no_agent_run_tokens_are_none() {
        let conn = setup_db();

        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
             VALUES ('run-gate-2', 'test-wf', NULL, 'dummy-ar', 'running', datetime('now'))",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, status, position, gate_type) \
             VALUES ('step-gate-2', 'run-gate-2', 'review', 'gate', 'waiting', 0, 'human_approval')",
            [],
        )
        .unwrap();

        super::find_waiting_gate(&conn, "run-gate-2")
            .unwrap()
            .expect("should find a waiting gate step");

        let (input_tokens, output_tokens, cache_read, cache_creation): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_input_tokens, \
                 cache_creation_input_tokens FROM workflow_run_steps WHERE id = 'step-gate-2'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            input_tokens, None,
            "no agent_run → input_tokens should be None"
        );
        assert_eq!(
            output_tokens, None,
            "no agent_run → output_tokens should be None"
        );
        assert_eq!(cache_read, None);
        assert_eq!(cache_creation, None);
    }

    /// Regression test for #2757: `list_workflow_runs_for_repo` previously interpolated
    /// `LIMIT {limit}` directly into the SQL string, defeating `prepare_cached`.
    /// Verify that the named-param binding works, the limit is respected, and calling
    /// the function multiple times (exercising `prepare_cached`) does not panic.
    #[test]
    fn list_workflow_runs_for_repo_respects_limit() {
        let conn = setup_db();
        let repo_id = "repo-2757";

        for i in 0..5u8 {
            conn.execute(
                "INSERT INTO workflow_runs \
                 (id, workflow_name, worktree_id, parent_run_id, status, started_at, repo_id) \
                 VALUES (:id, 'test-wf', NULL, 'dummy-ar', 'completed', \
                         datetime('now', :offset), :repo_id)",
                rusqlite::named_params! {
                    ":id": format!("run-2757-{i}"),
                    ":offset": format!("-{i} seconds"),
                    ":repo_id": repo_id,
                },
            )
            .unwrap();
        }

        // Limit smaller than total — result must be capped.
        let runs = super::list_workflow_runs_for_repo(&conn, repo_id, 2).unwrap();
        assert_eq!(runs.len(), 2, "limit=2 should return exactly 2 runs");

        // Second call reuses the prepared statement; must not panic.
        let runs_all = super::list_workflow_runs_for_repo(&conn, repo_id, 10).unwrap();
        assert_eq!(runs_all.len(), 5, "limit=10 should return all 5 runs");

        // Unknown repo → empty result, not an error.
        let empty = super::list_workflow_runs_for_repo(&conn, "no-such-repo", 10).unwrap();
        assert!(empty.is_empty(), "unknown repo_id should return empty vec");
    }

    fn failed_step_id(conn: &Connection, run: &str) -> Option<String> {
        super::get_last_failed_step(conn, run)
            .unwrap()
            .map(|s| s.id)
    }

    #[test]
    fn get_last_failed_step_none_without_failed_step() {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "r1", "wf", "failed", None);
        assert_eq!(failed_step_id(&conn, "r1"), None);
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "r1",
            "ok",
            "script",
            "completed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        assert_eq!(failed_step_id(&conn, "r1"), None);
    }

    #[test]
    fn get_last_failed_step_prefers_latest_started_at() {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "r1", "wf", "failed", None);
        // Earlier-started step has the higher position: started_at must win.
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "late",
            "r1",
            "a",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:09Z",
            None,
            None,
        );
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "early",
            "r1",
            "b",
            "script",
            "failed",
            5,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        assert_eq!(failed_step_id(&conn, "r1").as_deref(), Some("late"));
    }

    #[test]
    fn get_last_failed_step_breaks_started_at_tie_by_position() {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "r1", "wf", "failed", None);
        for (id, pos) in [("p1", 1), ("p3", 3), ("p2", 2)] {
            crate::test_helpers::insert_test_wf_step(
                &conn,
                id,
                "r1",
                "retry",
                "script",
                "failed",
                pos,
                "2026-01-01T00:00:01Z",
                None,
                None,
            );
        }
        assert_eq!(failed_step_id(&conn, "r1").as_deref(), Some("p3"));
    }

    #[test]
    fn get_last_failed_step_ignores_later_non_failed_and_other_runs() {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "r1", "wf", "failed", None);
        crate::test_helpers::insert_test_wf_run(&conn, "r2", "wf", "failed", None);
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "bad",
            "r1",
            "a",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "later-ok",
            "r1",
            "b",
            "script",
            "completed",
            1,
            "2026-01-01T00:00:09Z",
            None,
            None,
        );
        crate::test_helpers::insert_test_wf_step(
            &conn,
            "other",
            "r2",
            "c",
            "script",
            "failed",
            2,
            "2026-01-01T00:00:20Z",
            None,
            None,
        );
        assert_eq!(failed_step_id(&conn, "r1").as_deref(), Some("bad"));
    }
}
