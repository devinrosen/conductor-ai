use std::collections::HashMap;

use chrono::{DateTime, Utc};
use runkon_stats::Interval;
use rusqlite::{named_params, OptionalExtension};

use crate::config::Config;
use crate::db::{query_by_ids, query_collect, sql_placeholders};
use crate::error::{ConductorError, Result};

use super::helpers::{
    row_to_conductor_run, row_to_workflow_run, row_to_workflow_step, waiting_gate_step_row_mapper,
};
use super::wait::{ANCESTORS_OF_CTE, RUN_TREE_CTE};
use crate::workflow::constants::{
    CONDUCTOR_METRICS_COLUMNS, CONDUCTOR_RUN_EXTRA, FAILED_OR_STOPPED_SQL, RUN_COLUMNS,
    STEP_COLUMNS_WITH_PREFIX, TERMINAL_RUN_STATUSES_SQL,
};
use crate::workflow::estimation::{
    CompletedRunTimeline, TimelineStep, WorkflowHistory, HISTORY_RUN_LIMIT,
};
use crate::workflow::helpers::{gate_step_sql, takes_answer_sql};
use crate::workflow::run_figures::{
    current_figures_sql, fill_waits_so_far, load_run_waits_by_step, StepWait, RANKED_RUN_STATUSES,
};
use crate::workflow::working_time::working_ms;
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
/// A run that is not dismissed (#4078): the one predicate every run list shares.
const NOT_DISMISSED: &str = "workflow_runs.dismissed = 0";

/// The `:exclude_dismissed` switch around [`NOT_DISMISSED`], for the queries that bind it.
fn dismissed_filter() -> String {
    format!("(:exclude_dismissed = 0 OR {NOT_DISMISSED})")
}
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
    /// Leave out runs whose `dismissed` flag is set (#4078).
    pub exclude_dismissed: bool,
}

/// SQL fragment that filters to runs whose worktree is active or which have no worktree.
const ACTIVE_WORKTREE_GUARD: &str =
    "workflow_runs.worktree_id IS NULL OR worktrees.status = 'active'";
use crate::workflow::types::{ActiveWorkflowCounts, ConductorWorkflowRun, WorkflowRunContext};
use crate::workflow::{WorkflowRun, WorkflowRunStep, WorkflowStepStatus, WorkflowStepSummary};

/// Common SELECT clause for step queries. Token / cost / duration columns
/// live on `workflow_run_steps` directly since migration 081 — no JOIN to
/// `agent_runs` required.
const STEP_SELECT_WITH_TOKENS: &str = "SELECT {cols} FROM workflow_run_steps s";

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
///   deepest stopped step's reason, else `"stopped"`; and `refused` when that reason begins
///   with the reserved `refused: ` (#4077), never on any other run;
/// - on a `Failed` run whose deepest failed step is a deliberate stop (a legacy
///   `conductor-stop:` line or a person's gate rejection, see
///   [`super::failure_chain::run_stop_reason`]).
///
/// Other runs are left as they are. `chain_reason` is the run's
/// [`super::failure_chain::run_stop_reason`], read for all the runs of a list at once.
fn fill_stop_reason(run: &mut ConductorWorkflowRun, chain_reason: Option<String>) {
    match run.status {
        WorkflowRunStatus::Stopped => {
            run.stop_reason = own_stop_reason(run)
                .map(String::from)
                .or(chain_reason)
                .or_else(|| Some(super::failure_chain::DEFAULT_STOP_REASON.to_string()));
            run.refused = run
                .stop_reason
                .as_deref()
                .and_then(super::failure_chain::refusal_in)
                .map(|reason| crate::workflow::RunRefusal { reason });
        }
        WorkflowRunStatus::Failed => {
            run.stop_reason = chain_reason;
            run.refused = None;
        }
        _ => {}
    }
}

/// The reason a `Stopped` run gives itself: its own `error`, when it has one. The one rule
/// [`fill_stop_reason`] and [`needs_chain_reason`] share.
fn own_stop_reason(run: &ConductorWorkflowRun) -> Option<&str> {
    super::failure_chain::first_nonempty([run.error.as_deref()])
}

/// Whether [`fill_stop_reason`] reads `run`'s failure chain: a `Failed` run, or a `Stopped` one
/// whose own `error` gives no reason.
fn needs_chain_reason(run: &ConductorWorkflowRun) -> bool {
    match run.status {
        WorkflowRunStatus::Failed => true,
        WorkflowRunStatus::Stopped => own_stop_reason(run).is_none(),
        _ => false,
    }
}

/// Fill `stop_reason` on each `Failed` or `Stopped` run and `waits_so_far` on each one in
/// progress.
///
/// Run lists and the single-run lookup both enrich through here. The failure chains of all the
/// `Failed` runs, and of the `Stopped` runs without an `error`, are walked together: one
/// last-failed-step query for each level below them (at most `MAX_DEPTH`), whatever the number
/// of runs (#4495). The waits of all runs in progress take one query together, and none when
/// the list has no such run.
fn enrich_runs(conn: &Connection, runs: &mut [ConductorWorkflowRun]) {
    let chained: Vec<String> = runs
        .iter()
        .filter(|run| needs_chain_reason(run))
        .map(|run| run.id.clone())
        .collect();
    let reasons = super::failure_chain::run_stop_reasons(conn, &chained);
    for run in runs.iter_mut() {
        let chain_reason = if needs_chain_reason(run) {
            reasons.get(&run.id).cloned()
        } else {
            None
        };
        fill_stop_reason(run, chain_reason);
    }
    fill_waits_so_far(conn, runs);
    fill_releases_milestone(conn, runs);
    fill_pull_requests(conn, runs);
    fill_replaced_by(conn, runs);
}

/// Set `replaced_by` of each failed or stopped root run that a newer run of its queue item
/// replaced (#4799), by [`crate::queue::replaced::replacements`]: no query when no run can be
/// replaced, and a fixed number for any number that can. On an error the runs keep `null`, with a
/// warning.
fn fill_replaced_by(conn: &Connection, runs: &mut [ConductorWorkflowRun]) {
    let listed: Vec<&ConductorWorkflowRun> = runs.iter().collect();
    let found = match crate::queue::replaced::replacements(conn, &listed) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("could not read which queue runs replaced failed or stopped runs: {e}");
            return;
        }
    };
    if found.is_empty() {
        return;
    }
    for run in runs.iter_mut() {
        if let Some(replacement) = found.get(&run.id) {
            run.replaced_by = Some(crate::workflow::RunReplacement {
                run_id: replacement.run_id.clone(),
            });
        }
    }
}

/// Set `releases_milestone` of each `release` run that releases a version of its repo's open
/// milestone (#4716). No query when no run releases a version, and one for any number that do. On
/// an error the runs keep `null`, with a warning.
fn fill_releases_milestone(conn: &Connection, runs: &mut [ConductorWorkflowRun]) {
    let wanted: Vec<(usize, (&str, &str))> = runs
        .iter()
        .enumerate()
        .filter_map(|(at, run)| {
            let repo_id = run.repo_id.as_deref()?;
            let version = crate::queue::release_wait::run_release_version(&run.run)?;
            Some((at, (repo_id, version)))
        })
        .collect();
    if wanted.is_empty() {
        return;
    }
    let pairs: Vec<(&str, &str)> = wanted.iter().map(|(_, pair)| *pair).collect();
    let found = match crate::milestones::released_milestones(conn, &pairs) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("could not read the milestones that release runs release: {e}");
            return;
        }
    };
    let filled: Vec<(usize, crate::milestones::ReleasedMilestone)> = wanted
        .iter()
        .filter_map(|(at, (repo_id, version))| {
            let key = (repo_id.to_string(), version.to_string());
            Some((*at, found.get(&key)?.clone()))
        })
        .collect();
    for (at, milestone) in filled {
        runs[at].releases_milestone = Some(milestone);
    }
}

/// The candidates for the PR of each root run of `:roots`, in one statement: each run of its
/// tree in the root's repo gives its `pr_number` input (kind 0) and the `pr_number` in the
/// output of each of its completed script steps (kind 1). Agent steps are never read: their text
/// can name another PR. Each row: root, depth, kind, time, position, value, the root repo's
/// remote.
fn pull_request_candidates_sql() -> String {
    let tree = crate::workflow::ROOTS_TREE_CTE;
    let input = "CASE WHEN json_valid(r.inputs) THEN json_extract(r.inputs, '$.pr_number') END";
    let output = "CASE WHEN json_valid(s.structured_output) \
                  THEN json_extract(s.structured_output, '$.pr_number') END";
    format!(
        "{tree}
         SELECT t.root, t.depth, 0, r.started_at, 0, {input}, p.remote_url
         FROM tree t
         CROSS JOIN workflow_runs o ON o.id = t.root
         CROSS JOIN workflow_runs r ON r.id = t.id
         CROSS JOIN repos p ON p.id = o.repo_id
         WHERE r.repo_id = o.repo_id AND ({input}) IS NOT NULL
         UNION ALL
         SELECT t.root, t.depth, 1, COALESCE(s.ended_at, s.started_at), s.position, {output},
                p.remote_url
         FROM tree t
         CROSS JOIN workflow_runs o ON o.id = t.root
         CROSS JOIN workflow_runs r ON r.id = t.id
         CROSS JOIN repos p ON p.id = o.repo_id
         CROSS JOIN workflow_run_steps s ON s.workflow_run_id = t.id
         WHERE r.repo_id = o.repo_id AND +s.role = 'script' AND +s.status = 'completed'
           AND ({output}) IS NOT NULL"
    )
}

/// One candidate of [`pull_request_candidates_sql`].
struct PullRequestCandidate {
    root: String,
    depth: i64,
    kind: i64,
    at: Option<String>,
    position: i64,
    value: rusqlite::types::Value,
    remote_url: String,
}

/// A PR number: a whole number above 0, as an integer or as text. `None` for anything else, such
/// as `""`, `"0"` or an unfilled `{{pr_number}}`.
fn pr_number_of(value: &rusqlite::types::Value) -> Option<u64> {
    use rusqlite::types::Value;
    let number = match value {
        Value::Integer(n) => u64::try_from(*n).ok(),
        Value::Text(t) => t.trim().parse::<u64>().ok(),
        _ => None,
    };
    number.filter(|n| *n > 0)
}

/// Set `pull_request` of each run with a repo (#4794): the first whole number above 0 of the
/// run's `pr_number` input, then of `pr_number` in the output of its newest completed script
/// step, then the same in its child runs in the same repo, nearest level first. The URL is built
/// from the repo's remote; a repo not on github.com gives none. One statement for any number of
/// runs, none when no run has a repo. On an error the runs keep `null`, with a warning.
pub(super) fn fill_pull_requests(conn: &Connection, runs: &mut [ConductorWorkflowRun]) {
    let mut roots: Vec<&str> = runs
        .iter()
        .filter(|run| run.repo_id.is_some())
        .map(|run| run.id.as_str())
        .collect();
    roots.sort_unstable();
    roots.dedup();
    if roots.is_empty() {
        return;
    }
    let roots = serde_json::to_string(&roots).unwrap_or_else(|_| "[]".into());
    let mut candidates = match query_collect(
        conn,
        &pull_request_candidates_sql(),
        named_params! { ":roots": roots },
        |row| {
            Ok(PullRequestCandidate {
                root: row.get(0)?,
                depth: row.get(1)?,
                kind: row.get(2)?,
                at: row.get(3)?,
                position: row.get(4)?,
                value: row.get(5)?,
                remote_url: row.get(6)?,
            })
        },
    ) {
        Ok(candidates) => candidates,
        Err(e) => {
            tracing::warn!("could not read the pull requests of runs: {e}");
            return;
        }
    };
    // Nearest level first, the input before the script steps, and the newest step first.
    candidates.sort_by(|a, b| {
        (a.depth, a.kind)
            .cmp(&(b.depth, b.kind))
            .then_with(|| (&b.at, b.position).cmp(&(&a.at, a.position)))
    });
    let mut found: HashMap<&str, Option<crate::workflow::RunPullRequest>> = HashMap::new();
    for candidate in &candidates {
        if found.contains_key(candidate.root.as_str()) {
            continue;
        }
        let Some(number) = pr_number_of(&candidate.value) else {
            continue;
        };
        let pull_request = crate::github::pr_url(&candidate.remote_url, number)
            .map(|url| crate::workflow::RunPullRequest { number, url });
        found.insert(candidate.root.as_str(), pull_request);
    }
    for run in runs.iter_mut() {
        if let Some(Some(pull_request)) = found.get(run.id.as_str()) {
            run.pull_request = Some(pull_request.clone());
        }
    }
}

/// Run a list query that selects run rows, and enrich them with [`enrich_runs`].
///
/// Every run-list query goes through here so none can forget the enrichment.
fn query_runs<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<ConductorWorkflowRun>> {
    let mut runs = query_collect(conn, sql, params, row_to_conductor_run)?;
    enrich_runs(conn, &mut runs);
    Ok(runs)
}

pub fn get_workflow_run(conn: &Connection, id: &str) -> Result<Option<ConductorWorkflowRun>> {
    let mut run = get_workflow_run_unenriched(conn, id)?;
    if let Some(r) = run.as_mut() {
        enrich_runs(conn, std::slice::from_mut(r));
    }
    Ok(run)
}

/// Run lookup that leaves `stop_reason` unset. The stop classifier walks runs through this,
/// so reading a run to classify it never classifies again. Also for a caller that reads only the
/// run's own columns.
pub(crate) fn get_workflow_run_unenriched(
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

/// [`get_workflow_run_unenriched`] for many runs in one query: run ID → run. An ID with no run is
/// absent. For a caller that reads only the runs' own columns.
pub(crate) fn get_workflow_runs_unenriched(
    conn: &Connection,
    ids: &[&str],
) -> Result<HashMap<String, ConductorWorkflowRun>> {
    let runs = query_by_ids(
        conn,
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE id IN (SELECT value FROM json_each(:ids))"
        ),
        ids,
        row_to_conductor_run,
    )?;
    Ok(runs.into_iter().map(|run| (run.id.clone(), run)).collect())
}

/// The runs of `ids` and each of their ancestors, up to the 64 above a run, in one query
/// (#4494): run ID → run. An ID with no run is absent. For a caller that reads only the runs'
/// own columns and follows `parent_workflow_run_id` up in the map.
pub(crate) fn get_runs_with_ancestors(
    conn: &Connection,
    ids: &[&str],
) -> Result<HashMap<String, ConductorWorkflowRun>> {
    let runs = query_by_ids(
        conn,
        &format!(
            "{ANCESTORS_OF_CTE}
             SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE id IN (SELECT id FROM up)"
        ),
        ids,
        row_to_conductor_run,
    )?;
    Ok(runs.into_iter().map(|run| (run.id.clone(), run)).collect())
}

/// Every run of the tree of `root` (the root and its descendants) in one query, unenriched
/// (#4501). For a check that reads only a run's own columns, such as its owner and lease.
pub(crate) fn get_run_tree_unenriched(
    conn: &Connection,
    root: &str,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_collect(
        conn,
        &format!(
            "{RUN_TREE_CTE}
             SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
             WHERE id IN (SELECT id FROM tree)"
        ),
        named_params! { ":root": root },
        row_to_conductor_run,
    )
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

/// A top-level run that the queue started for a ticket, as [`queue_root_runs`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueRootRun {
    pub id: String,
    /// The run's ticket, with its source ID; `None` when the run has none, or the ticket was
    /// deleted.
    pub ticket: Option<(String, String)>,
    pub status: WorkflowRunStatus,
    pub started_at: String,
    pub ended_at: Option<String>,
}

/// The top-level runs of the queue's tickets on `base` in the repo `repo_id`, oldest first: the
/// runs `item_runs`, which the queue's items record, and those the queue started on a worktree
/// with that base. The latter include runs that a retry replaced and runs of items that left the
/// queue. A run from before conductor kept who started it counts only for the tickets
/// `item_tickets`. Dry runs and runs of the workflow `except` are left out, unless an item records
/// them.
pub(crate) fn queue_root_runs(
    conn: &Connection,
    repo_id: &str,
    base: &str,
    item_runs: &[String],
    item_tickets: &[String],
    except: &str,
) -> Result<Vec<QueueRootRun>> {
    query_collect(
        conn,
        &format!(
            "WITH roots(id) AS (
               SELECT value FROM json_each(:item_runs)
               UNION
               SELECT workflow_runs.id FROM worktrees w
               JOIN workflow_runs ON workflow_runs.worktree_id = w.id
               WHERE w.repo_id = :repo AND w.base_branch = :base
                 AND {root} AND {NOT_DRY_RUN} AND workflow_runs.workflow_name != :except
                 AND (workflow_runs.started_by = 'queue'
                   OR (workflow_runs.started_by IS NULL
                     AND workflow_runs.ticket_id IN (SELECT value FROM json_each(:item_tickets))))
             )
             SELECT r.id, t.id AS ticket_id, t.source_id, r.status, r.started_at, r.ended_at
             FROM roots JOIN workflow_runs r ON r.id = roots.id
             LEFT JOIN tickets t ON t.id = r.ticket_id
             ORDER BY datetime(r.started_at), r.id",
            root = top_level_predicate!(),
        ),
        named_params! {
            ":item_runs": serde_json::json!(item_runs).to_string(),
            ":repo": repo_id,
            ":base": base,
            ":except": except,
            ":item_tickets": serde_json::json!(item_tickets).to_string(),
        },
        |row| {
            let ticket_id: Option<String> = row.get("ticket_id")?;
            let source_id: Option<String> = row.get("source_id")?;
            Ok(QueueRootRun {
                id: row.get("id")?,
                ticket: ticket_id.zip(source_id),
                status: row.get("status")?,
                started_at: row.get("started_at")?,
                ended_at: row.get("ended_at")?,
            })
        },
    )
}

/// The most runs [`failed_root_runs_since`] returns.
pub(crate) const MAX_FAILED_ROOT_RUNS: usize = 500;

/// A failed top-level run, as [`failed_root_runs_since`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedRootRun {
    pub id: String,
    /// The source ID of the run's ticket; `None` when it has none, or the ticket was deleted.
    pub ticket: Option<String>,
    pub ended_at: String,
}

/// The failed top-level runs of the repo `repo_id` that ended at or after `since` (RFC 3339),
/// newest first, at most [`MAX_FAILED_ROOT_RUNS`]. Dry runs are left out. For the failures of
/// `GET /api/queue/trends` (#4383).
pub(crate) fn failed_root_runs_since(
    conn: &Connection,
    repo_id: &str,
    since: &str,
) -> Result<Vec<FailedRootRun>> {
    query_collect(
        conn,
        &format!(
            "SELECT workflow_runs.id, t.source_id, workflow_runs.ended_at \
             FROM workflow_runs \
             LEFT JOIN tickets t ON t.id = workflow_runs.ticket_id \
             WHERE workflow_runs.repo_id = :repo_id \
               AND {root} AND {NOT_DRY_RUN} \
               AND +workflow_runs.status = 'failed' \
               AND workflow_runs.ended_at IS NOT NULL \
               AND julianday(workflow_runs.ended_at) >= julianday(:since) \
             ORDER BY julianday(workflow_runs.ended_at) DESC, workflow_runs.id DESC \
             LIMIT :limit",
            root = top_level_predicate!(),
        ),
        named_params! {
            ":repo_id": repo_id,
            ":since": since,
            ":limit": MAX_FAILED_ROOT_RUNS as i64,
        },
        |row| {
            Ok(FailedRootRun {
                id: row.get(0)?,
                ticket: row.get(1)?,
                ended_at: row.get(2)?,
            })
        },
    )
}

/// A top-level run that failed, stopped or needs a resume, as [`recent_failed_root_runs`] finds it.
#[derive(Debug, Clone)]
pub(crate) struct RecentFailedRun {
    /// The run, unenriched: `stop_reason` and `refused` aren't set.
    pub run: ConductorWorkflowRun,
    /// Whether the queue started it. False for a run from before conductor kept that.
    pub by_queue: bool,
    /// When it failed, as stored: its end. A run that needs a resume has no end, so its newest
    /// step's end, else its start.
    pub failed_at: String,
}

/// The top-level runs that failed, stopped or need a resume at or after `since` (RFC 3339), and
/// that nobody has dealt with since (#4637): not dismissed, and no newer top-level run in the same
/// worktree, whatever that one's status. A run without a worktree has no newer run. Dry runs and
/// runs of the workflow `except` are left out. In one query, by ID.
pub(crate) fn recent_failed_root_runs(
    conn: &Connection,
    since: &str,
    except: &str,
) -> Result<Vec<RecentFailedRun>> {
    const FAILED_AT: &str = "COALESCE(workflow_runs.ended_at, \
         CASE WHEN workflow_runs.status = 'needs_resume' THEN COALESCE( \
           (SELECT s.ended_at FROM workflow_run_steps s \
            WHERE s.workflow_run_id = workflow_runs.id AND s.ended_at IS NOT NULL \
            ORDER BY julianday(s.ended_at) DESC LIMIT 1), \
           workflow_runs.started_at) END)";
    query_collect(
        conn,
        // The unary `+` keeps SQLite off the parent index, which every top-level run matches: the
        // runs are found by status, and the newer ones by worktree.
        &format!(
            "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA}, \
                    started_by = 'queue' AS by_queue, {FAILED_AT} AS failed_at \
             FROM workflow_runs \
             WHERE workflow_runs.status IN ('failed', 'stopped', 'needs_resume') \
               AND +{root} AND {NOT_DRY_RUN} AND {NOT_DISMISSED} \
               AND workflow_runs.workflow_name != :except \
               AND julianday({FAILED_AT}) >= julianday(:since) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM workflow_runs newer \
                 WHERE newer.worktree_id = workflow_runs.worktree_id \
                   AND +newer.parent_workflow_run_id IS NULL AND newer.dry_run = 0 \
                   AND (julianday(newer.started_at), newer.id) \
                     > (julianday(workflow_runs.started_at), workflow_runs.id)) \
             ORDER BY workflow_runs.id",
            root = top_level_predicate!(),
        ),
        named_params! { ":since": since, ":except": except },
        |row| {
            Ok(RecentFailedRun {
                run: row_to_conductor_run(row)?,
                by_queue: row.get::<_, Option<bool>>("by_queue")?.unwrap_or(false),
                failed_at: row.get("failed_at")?,
            })
        },
    )
}

/// The ids of the top-level runs of `workflow_name` that aren't dry runs, started at or after
/// `since` (RFC 3339), with a gate that a person approved (#4454): one with an approval time whose
/// answer isn't a resolver's. Oldest first. The queue runner reads the `release` runs with it,
/// for the install pause.
pub(crate) fn approved_gate_root_runs(
    conn: &Connection,
    workflow_name: &str,
    since: &str,
) -> Result<Vec<String>> {
    query_collect(
        conn,
        &format!(
            "SELECT workflow_runs.id FROM workflow_runs \
             WHERE workflow_runs.started_at >= :since AND +workflow_runs.workflow_name = :name \
               AND +{root} AND {NOT_DRY_RUN} \
               AND EXISTS ( \
                 SELECT 1 FROM workflow_run_steps s \
                 WHERE s.workflow_run_id = workflow_runs.id AND s.gate_type IS NOT NULL \
                   AND s.gate_approved_at IS NOT NULL AND s.gate_approved_by IS NOT NULL \
                   AND s.gate_approved_by NOT LIKE :resolver || ':%') \
             ORDER BY workflow_runs.started_at, workflow_runs.id",
            root = top_level_predicate!(),
        ),
        named_params! {
            ":since": since,
            ":name": workflow_name,
            ":resolver": runkon_flow::executors::gate::GATE_RESOLVER_ACTOR_PREFIX,
        },
        |row| row.get(0),
    )
}

/// The feedback a person gave when rejecting the gate of run `run_id` (#4454): the last gate
/// step that has an answer and no approval time. `None` when there is none or it is blank.
pub(crate) fn rejected_gate_feedback(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT gate_feedback FROM workflow_run_steps \
             WHERE workflow_run_id = :run AND gate_type IS NOT NULL \
             AND gate_approved_by IS NOT NULL AND gate_approved_at IS NULL \
             ORDER BY position DESC LIMIT 1",
            named_params! { ":run": run_id },
            |r| r.get(0),
        )
        .optional()?
        .flatten())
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
    Ok(get_last_failed_steps(conn, &[workflow_run_id.to_string()])?.remove(workflow_run_id))
}

/// [`get_last_failed_step`] for many runs in one query: run ID → its last failed or stopped step.
/// A run with none is absent.
pub(crate) fn get_last_failed_steps(
    conn: &Connection,
    run_ids: &[String],
) -> Result<HashMap<String, WorkflowRunStep>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(run_ids)
        .map_err(|e| crate::error::ConductorError::InvalidInput(e.to_string()))?;
    let steps = query_collect(
        conn,
        &format!(
            "{} \
                 WHERE s.id IN ( \
                     SELECT id FROM ( \
                         SELECT f.id, ROW_NUMBER() OVER ( \
                             PARTITION BY f.workflow_run_id \
                             ORDER BY f.started_at DESC, f.position DESC) AS rn \
                         FROM workflow_run_steps f \
                         WHERE f.workflow_run_id IN (SELECT value FROM json_each(:ids)) \
                           AND +f.status IN ({FAILED_OR_STOPPED_SQL})) \
                     WHERE rn = 1)",
            *STEP_SELECT_EXPANDED
        ),
        named_params! { ":ids": ids },
        row_to_workflow_step,
    )?;
    Ok(steps
        .into_iter()
        .map(|s| (s.workflow_run_id.clone(), s))
        .collect())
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

/// The steps a run list shows, read in one query (#4495).
#[derive(Debug, Default)]
pub struct ListSteps {
    /// The running and waiting steps of each run, as [`get_active_steps_for_runs`] gives them.
    pub active: HashMap<String, Vec<WorkflowRunStep>>,
    /// Every step of each run of `all_of`, as [`get_steps_for_runs`] gives them.
    pub all: HashMap<String, Vec<WorkflowRunStep>>,
}

/// [`get_active_steps_for_runs`] of `run_ids` and [`get_steps_for_runs`] of `all_of` in one
/// query, each in the same order. `all_of` are some of `run_ids`: a run that isn't among them
/// has no steps in `all`.
pub fn get_list_steps_for_runs(
    conn: &Connection,
    run_ids: &[&str],
    all_of: &[&str],
) -> Result<ListSteps> {
    if run_ids.is_empty() {
        return Ok(ListSteps::default());
    }
    let ids = serde_json::json!(run_ids).to_string();
    let all_ids = serde_json::json!(all_of).to_string();
    // `+s.status`: the steps are looked up by run (#4339).
    let sql = format!(
        "{} \
         WHERE s.workflow_run_id IN (SELECT value FROM json_each(:ids)) \
           AND (+s.status IN ('running', 'waiting') \
                OR +s.workflow_run_id IN (SELECT value FROM json_each(:all))) \
         ORDER BY s.workflow_run_id, s.position, s.id",
        *STEP_SELECT_EXPANDED
    );
    let steps = query_collect(
        conn,
        &sql,
        named_params! { ":ids": ids, ":all": all_ids },
        row_to_workflow_step,
    )?;
    let all_set: std::collections::HashSet<&str> = all_of.iter().copied().collect();
    let mut out = ListSteps::default();
    for step in steps {
        let run = step.workflow_run_id.as_str();
        let is_active = matches!(
            step.status,
            WorkflowStepStatus::Running | WorkflowStepStatus::Waiting
        );
        if is_active {
            out.active
                .entry(step.workflow_run_id.clone())
                .or_default()
                .push(step.clone());
        }
        if all_set.contains(run) {
            out.all
                .entry(step.workflow_run_id.clone())
                .or_default()
                .push(step);
        }
    }
    Ok(out)
}

/// The step statuses [`get_progress_steps_for_runs`] reads.
const PROGRESS_STATUSES: &[&str] = &["running", "waiting", "failed"];

/// Batch-fetch running, waiting, and failed steps for multiple runs.
/// Used by the API to compute progress for both active and failed workflows.
pub fn get_progress_steps_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    fetch_steps_for_runs_filtered(conn, run_ids, Some(PROGRESS_STATUSES))
}

/// The steps of `run_count` runs, optionally of `status_filter` only. Binds the run ids, then
/// the statuses.
///
/// The unary `+` keeps SQLite, which has no statistics here, off the status index, so it looks the
/// steps up by run (#4339).
fn steps_for_runs_sql(run_count: usize, status_filter: Option<&[&str]>) -> String {
    let placeholders = sql_placeholders(run_count);
    // Status placeholders must be offset so their ?N indices don't collide
    // with the run_id placeholders (which use ?1..?run_count).
    let status_clause = if let Some(statuses) = status_filter {
        let status_placeholders = (1..=statuses.len())
            .map(|i| format!("?{}", run_count + i))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" AND +s.status IN ({status_placeholders})")
    } else {
        String::new()
    };
    format!(
        "{} \
             WHERE s.workflow_run_id IN ({placeholders}){status_clause} \
             ORDER BY s.workflow_run_id, s.position, s.id",
        *STEP_SELECT_EXPANDED
    )
}

fn fetch_steps_for_runs_filtered(
    conn: &Connection,
    run_ids: &[&str],
    status_filter: Option<&[&str]>,
) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = steps_for_runs_sql(run_ids.len(), status_filter);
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

/// [`get_step_by_id`] for many steps in one query: step ID → step. An ID with no step is absent.
pub(crate) fn get_steps_by_ids(
    conn: &Connection,
    ids: &[&str],
) -> Result<HashMap<String, WorkflowRunStep>> {
    let steps = query_by_ids(
        conn,
        &format!(
            "{} \
                 WHERE s.id IN (SELECT value FROM json_each(:ids))",
            *STEP_SELECT_EXPANDED
        ),
        ids,
        row_to_workflow_step,
    )?;
    Ok(steps
        .into_iter()
        .map(|step| (step.id.clone(), step))
        .collect())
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
        // `+status`: look the runs up by worktree, not by status (#4339).
        query_runs(
            conn,
            &format!(
                "SELECT {RUN_COLUMNS}{CONDUCTOR_METRICS_COLUMNS}{CONDUCTOR_RUN_EXTRA} FROM workflow_runs \
                     WHERE worktree_id = :worktree_id AND +status = :status \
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
                   AND {dismissed} \
                 ORDER BY workflow_runs.started_at DESC LIMIT :limit OFFSET :offset",
            dismissed = dismissed_filter()
        ),
        named_params! { ":repo_id": repo_id, ":status": status_str, ":top_level_only": flags.top_level_only, ":include_dry_run": flags.include_dry_run, ":exclude_dismissed": flags.exclude_dismissed, ":limit": limit as i64, ":offset": offset as i64 },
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
                   AND {dismissed} \
                 ORDER BY started_at DESC LIMIT :limit OFFSET :offset",
            dismissed = dismissed_filter()
        ),
        named_params! { ":worktree_id": worktree_id, ":status": status_str, ":top_level_only": flags.top_level_only, ":include_dry_run": flags.include_dry_run, ":exclude_dismissed": flags.exclude_dismissed, ":limit": limit as i64, ":offset": offset as i64 },
    )
}

/// List recent workflow runs across all worktrees, ordered by started_at DESC.
/// Only includes runs whose associated worktree is `active` (or runs with no
/// worktree, i.e. ephemeral/repo-targeted runs). Dry runs are hidden.
///
/// Every row meets the bound on `started_at`. It makes SQLite search `idx_workflow_runs_started`
/// from its newest end instead of reading the table, and `rowid` keeps runs that started at the
/// same time in the order of insertion.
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
                 WHERE workflow_runs.started_at >= '' \
                   AND ({ACTIVE_WORKTREE_GUARD}) \
                   AND {NOT_DRY_RUN} \
                 ORDER BY workflow_runs.started_at DESC, workflow_runs.rowid LIMIT :limit"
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

/// The statuses a run list includes: `statuses`, or when that is empty
/// `WorkflowRunStatus::ACTIVE`. A search for `outliers` then includes the ranked statuses instead,
/// because a run in progress has no percentiles.
pub fn effective_run_statuses(
    statuses: &[WorkflowRunStatus],
    outliers: bool,
) -> &[WorkflowRunStatus] {
    if !statuses.is_empty() {
        statuses
    } else if outliers {
        &RANKED_RUN_STATUSES
    } else {
        &WorkflowRunStatus::ACTIVE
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
            ticket: None,
            min_percentile: None,
            include_inactive: false,
            // This list has never hidden dry runs; a running smoke is active.
            include_dry_run: true,
            top_level_only: false,
            limit: 500,
            offset: 0,
            exclude_dismissed: false,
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
            ticket: None,
            min_percentile: None,
            include_inactive: flags.include_inactive,
            include_dry_run: flags.include_dry_run,
            top_level_only: flags.top_level_only,
            exclude_dismissed: flags.exclude_dismissed,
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

/// How many root workflow runs are `running` now, dry runs left out. A root run stays `running`
/// while a child of it waits at a gate, so it counts then too.
pub fn count_running_root_runs(conn: &Connection) -> Result<u32> {
    Ok(conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM workflow_runs \
                 WHERE {} AND {NOT_DRY_RUN} AND workflow_runs.status = 'running'",
            top_level_predicate!()
        ),
        [],
        |r| r.get(0),
    )?)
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
/// Matches via `workflow_runs.repo_id` OR via the repo's worktrees, since worktree-targeted
/// runs may have `repo_id = NULL` and are only linked to the repo through `worktrees.repo_id`.
///
/// The inner statement chooses the runs by id, so only those are read and sorted whole: a row is
/// about 10 KB. The `+` keeps SQLite from walking the index on `started_at` for the outer order.
pub fn list_workflow_runs_for_repo(
    conn: &Connection,
    repo_id: &str,
    limit: usize,
) -> Result<Vec<ConductorWorkflowRun>> {
    query_runs(
        conn,
        &format!(
            "SELECT * FROM workflow_runs \
             WHERE id IN ( \
                 SELECT id FROM workflow_runs \
                 WHERE (repo_id = :repo_id \
                        OR worktree_id IN (SELECT id FROM worktrees WHERE repo_id = :repo_id)) \
                   AND {NOT_DRY_RUN} \
                 ORDER BY started_at DESC, rowid LIMIT :limit \
             ) \
             ORDER BY +started_at DESC, rowid"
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
            ticket: None,
            min_percentile: None,
            // A running smoke is genuinely active for its few seconds.
            include_inactive: false,
            include_dry_run: true,
            top_level_only: false,
            limit: 500,
            offset: 0,
            exclude_dismissed: false,
        },
    )
}

/// The text a ticket search looks for: `ticket` trimmed, or `None` when it is blank and so
/// doesn't filter.
pub fn ticket_search_text(ticket: Option<&str>) -> Option<&str> {
    ticket.map(str::trim).filter(|t| !t.is_empty())
}

/// Escape `text` so a `LIKE ... ESCAPE '\'` pattern matches it literally.
fn escape_like(text: &str) -> String {
    text.replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_")
}

/// The predicate on a `tickets` row `t` for a ticket search, and its parameters in order.
/// `text` comes from [`ticket_search_text`]. The rule is on [`WorkflowRunListFilter::ticket`].
fn ticket_match(text: &str) -> (&'static str, Vec<String>) {
    let number = text.strip_prefix('#').unwrap_or(text);
    if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
        // Digits hold no LIKE or GLOB wildcard, so nothing needs escaping.
        (
            "t.source_id = ? OR t.source_id LIKE ? OR (' ' || t.title || ' ') GLOB ?",
            vec![
                number.to_owned(),
                format!("%-{number}"),
                format!("*[^0-9]{number}[^0-9]*"),
            ],
        )
    } else {
        let pattern = format!("%{}%", escape_like(text));
        (
            r"t.source_id LIKE ? ESCAPE '\' OR t.title LIKE ? ESCAPE '\'",
            vec![pattern.clone(), pattern],
        )
    }
}

/// Filter for [`list_workflow_runs_page`].
pub struct WorkflowRunListFilter<'a> {
    /// Statuses to include. Empty defaults to `[running, waiting, pending]`, or with
    /// `min_percentile` to `[completed, failed, stopped]` (see [`effective_run_statuses`]).
    pub statuses: &'a [WorkflowRunStatus],
    /// Restrict to a repo (direct `repo_id` or via the run's worktree).
    pub repo_id: Option<&'a str>,
    /// Restrict to a single worktree.
    pub worktree_id: Option<&'a str>,
    /// Restrict to runs whose own ticket, or whose worktree's ticket, matches this text.
    /// Digits with an optional leading `#` match a whole number: the source ID, the number
    /// of a Jira key, or a number in the title. Other text matches any part of the source ID
    /// or title, ignoring case for ASCII letters only. Blank text doesn't filter (see
    /// [`ticket_search_text`]).
    pub ticket: Option<&'a str>,
    /// Restrict to finished runs whose cost or duration percentile is at least this
    /// ([`crate::workflow::RunFigures`]).
    pub min_percentile: Option<f64>,
    /// Include runs on merged and abandoned worktrees.
    pub include_inactive: bool,
    /// Include dry-run runs and their child runs.
    pub include_dry_run: bool,
    /// Drop child runs (those with a parent workflow run) before `limit`/`offset` apply.
    pub top_level_only: bool,
    /// Leave out runs whose `dismissed` flag is set, before `limit`/`offset` apply (#4078).
    pub exclude_dismissed: bool,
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
    let statuses = effective_run_statuses(f.statuses, f.min_percentile.is_some());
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
    if let Some(text) = ticket_search_text(f.ticket) {
        let (matches, values) = ticket_match(text);
        // EXISTS, not a join: a run whose own and worktree tickets both match stays one row.
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM tickets t \
             WHERE t.id IN (workflow_runs.ticket_id, worktrees.ticket_id) AND ({matches}))"
        ));
        params.extend(values.into_iter().map(rusqlite::types::Value::Text));
    }
    if let Some(min) = f.min_percentile {
        clauses.push(format!(
            "(workflow_runs.cost_percentile >= ? OR workflow_runs.duration_percentile >= ?) \
             AND {}",
            current_figures_sql()
        ));
        params.push(rusqlite::types::Value::Real(min));
        params.push(rusqlite::types::Value::Real(min));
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
    if f.exclude_dismissed {
        clauses.push(NOT_DISMISSED.to_string());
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
/// Returns a map from workflow_run_id → the newest gate of that run that can still take an
/// answer ([`takes_answer_sql`]). Runs that have no such gate are absent from the map.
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
             WHERE s.workflow_run_id IN ({placeholders}) AND {open} \
             ORDER BY s.workflow_run_id, s.position DESC",
        *STEP_SELECT_EXPANDED,
        // `+s`: look the steps up by run, not by status (#4339).
        open = takes_answer_sql("+s"),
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

/// Find the newest gate of a workflow run that can still take an answer
/// ([`takes_answer_sql`]): any gate type, `running` or `waiting`, not answered.
pub fn find_waiting_gate(
    conn: &Connection,
    workflow_run_id: &str,
) -> Result<Option<WorkflowRunStep>> {
    Ok(conn
        .query_row(
            &format!(
                "{} \
                     WHERE s.workflow_run_id = :workflow_run_id AND {open} \
                     ORDER BY s.position DESC LIMIT 1",
                *STEP_SELECT_EXPANDED,
                open = takes_answer_sql("s"),
            ),
            named_params! { ":workflow_run_id": workflow_run_id },
            row_to_workflow_step,
        )
        .optional()?
        .map(crate::workflow::helpers::backfill_gate_type))
}

/// List all gate steps currently in `waiting` status across all workflow runs.
///
/// Returns `(step, workflow_name, target_label)` tuples. The TUI and server pollers
/// use it for `gate.pending_too_long`, and the server for its `WorkflowGateWaiting` event.
///
/// Unlike the shared predicates in `workflow::helpers`, this lists every `waiting` gate type,
/// `pr_checks` included, answered or not. `gate.waiting` announces only the gates that wait
/// for a person: [`crate::workflow::list_person_waiting_gates`] (#3928).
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
    // `+status`: look the steps up by run, not by status (#4339).
    let sql = format!(
        "SELECT id, workflow_run_id, step_name, iteration \
             FROM workflow_run_steps \
             WHERE workflow_run_id IN ({placeholders}) AND +status = 'running' \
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
/// A completed step of a run: its row id, its name and its start and end times.
struct TimedStep {
    id: String,
    name: String,
    started: DateTime<Utc>,
    ended: DateTime<Utc>,
}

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

/// Load the history that time estimates for the runs of `workflow_name` in the repo `repo_id` are
/// built from: the completed runs of that workflow in that repo. Runs without a repo have the
/// history of the workflow's other runs without one.
pub fn load_workflow_history(
    conn: &Connection,
    repo_id: Option<&str>,
    workflow_name: &str,
) -> Result<WorkflowHistory> {
    get_completed_run_timelines(conn, repo_id, workflow_name, HISTORY_RUN_LIMIT)
        .map(WorkflowHistory::from_timelines)
}

/// Whose history a [`WorkflowHistory`] is: the repo, if any, and the workflow name.
pub type HistoryKey = (Option<String>, String);

/// What a run list estimates its runs in progress from: the history of each workflow in each
/// repo, by [`HistoryKey`], and the waits of each run, by run id (#4495).
#[derive(Debug, Default)]
pub struct HistoriesAndWaits {
    pub histories: HashMap<HistoryKey, WorkflowHistory>,
    /// The waits of the runs asked for, as
    /// [`load_run_waits`](crate::workflow::load_run_waits) gives them.
    pub waits: HashMap<String, Vec<Interval>>,
}

/// [`load_workflow_history`] of each of the `(repo, workflow)` pairs `keys`, and
/// [`load_run_waits`] of the runs `waits_for`: one query for the history runs of all the pairs
/// with their completed steps, and one for the waits of those runs and of `waits_for` together
/// (#4495). A pair without completed runs has an empty history.
///
/// [`load_run_waits`]: crate::workflow::load_run_waits
///
/// A failed read is an error for all the workflows together, where one read per workflow failed
/// for that workflow alone: the reads are the same statements over the same tables, so a failure
/// reaches all of them.
pub fn load_workflow_histories(
    conn: &Connection,
    keys: &[(Option<&str>, &str)],
    waits_for: &[&str],
) -> Result<HistoriesAndWaits> {
    let mut runs = recent_completed_runs_with_steps(conn, keys, HISTORY_RUN_LIMIT)?;
    let mut ids: Vec<&str> = runs
        .values()
        .flatten()
        .map(|(run, _)| run.id.as_str())
        .collect();
    ids.extend(waits_for.iter().copied());
    ids.sort_unstable();
    ids.dedup();
    let waits = load_run_waits_by_step(conn, &ids, Utc::now())?;
    let histories = keys
        .iter()
        .map(|(repo, name)| {
            let key = (repo.map(str::to_string), name.to_string());
            let lines = timelines_of(runs.remove(&key).unwrap_or_default(), &waits);
            (key, WorkflowHistory::from_timelines(lines))
        })
        .collect();
    let waits = waits_for
        .iter()
        .filter_map(|id| {
            let waits = waits.get(*id)?.iter().map(|(wait, _)| *wait).collect();
            Some((id.to_string(), waits))
        })
        .collect();
    Ok(HistoriesAndWaits { histories, waits })
}

/// The newest `limit` completed runs of each of the `(repo, workflow)` pairs `keys`, by pair,
/// newest first, without dry runs and runs whose timestamps don't give a positive duration, each
/// with its completed steps ordered by start, in one query. The one read of a workflow's
/// history, for one pair or many. A pair without a repo matches the workflow's runs without one.
///
/// The filter on the names alone lets SQLite use the index on `workflow_name`; the pairs are
/// matched after it. The unary `+` on the step's status keeps SQLite off the status index, which
/// would read every completed step in the database (#4339).
#[allow(clippy::type_complexity)]
fn recent_completed_runs_with_steps(
    conn: &Connection,
    keys: &[(Option<&str>, &str)],
    limit: usize,
) -> Result<HashMap<HistoryKey, Vec<(CompletedRun, Vec<TimedStep>)>>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    // By the stored start, because steps around a wait can have the same offset.
    let sql = format!(
        "WITH recent AS (
           SELECT repo_id, workflow_name, id, started_at, ended_at, n FROM (
             SELECT repo_id, workflow_name, id, started_at, ended_at,
                    ROW_NUMBER() OVER (
                      PARTITION BY repo_id, workflow_name ORDER BY ended_at DESC
                    ) AS n
             FROM workflow_runs
             WHERE workflow_name IN (SELECT json_extract(value, '$[1]') FROM json_each(:keys))
               AND EXISTS (
                 SELECT 1 FROM json_each(:keys) k
                 WHERE json_extract(k.value, '$[1]') = workflow_name
                   AND json_extract(k.value, '$[0]') IS repo_id
               )
               AND status = 'completed'
               AND {NOT_DRY_RUN}
               AND julianday(ended_at) > julianday(started_at)
           )
           WHERE n <= :limit
         )
         SELECT r.repo_id, r.workflow_name, r.id, r.started_at, r.ended_at,
                s.id, s.step_name, s.started_at, s.ended_at
         FROM recent r
         LEFT JOIN workflow_run_steps s
           ON s.workflow_run_id = r.id
          AND +s.status = 'completed'
          AND julianday(s.ended_at) >= julianday(s.started_at)
         ORDER BY r.repo_id, r.workflow_name, r.n, julianday(s.started_at), s.position"
    );
    struct Row {
        repo: Option<String>,
        name: String,
        id: String,
        started: String,
        ended: String,
        step: Option<(String, String, String, String)>,
    }
    let keys_json = serde_json::json!(keys).to_string();
    let rows: Vec<Row> = query_collect(
        conn,
        &sql,
        named_params! { ":keys": keys_json, ":limit": limit as i64 },
        |row| {
            let step_id: Option<String> = row.get(5)?;
            let step_name: Option<String> = row.get(6)?;
            let step_started: Option<String> = row.get(7)?;
            let step_ended: Option<String> = row.get(8)?;
            Ok(Row {
                repo: row.get(0)?,
                name: row.get(1)?,
                id: row.get(2)?,
                started: row.get(3)?,
                ended: row.get(4)?,
                step: step_id
                    .zip(step_name)
                    .zip(step_started)
                    .zip(step_ended)
                    .map(|(((id, name), from), to)| (id, name, from, to)),
            })
        },
    )?;
    let mut out: HashMap<HistoryKey, Vec<(CompletedRun, Vec<TimedStep>)>> = HashMap::new();
    for Row {
        repo,
        name,
        id,
        started,
        ended,
        step,
    } in rows
    {
        let runs = out.entry((repo, name)).or_default();
        if runs.last().is_none_or(|(run, _)| run.id != id) {
            let times = WorkflowRun::parse_stored_time(&started)
                .zip(WorkflowRun::parse_stored_time(&ended));
            let Some((started, ended)) = times else {
                continue;
            };
            runs.push((CompletedRun { id, started, ended }, Vec::new()));
        }
        let Some((step_id, step, step_started, step_ended)) = step else {
            continue;
        };
        let times = WorkflowRun::parse_stored_time(&step_started)
            .zip(WorkflowRun::parse_stored_time(&step_ended));
        if let (Some((from, to)), Some((_, steps))) = (times, runs.last_mut()) {
            steps.push(TimedStep {
                id: step_id,
                name: step,
                started: from,
                ended: to,
            });
        }
    }
    Ok(out)
}

/// A completed run and the times it started and ended.
struct CompletedRun {
    id: String,
    started: DateTime<Utc>,
    ended: DateTime<Utc>,
}

/// Return when each completed step ran in the most recent completed runs of a workflow in the
/// repo `repo_id`, newest run first, with steps ordered by start. Dry runs are excluded.
///
/// Offsets are milliseconds of working time since the run's `started_at`: the run's waits
/// ([`load_run_waits`](crate::workflow::load_run_waits)) are left out. A step's `duration_ms`
/// counts its own waits for an outside source.
pub fn get_completed_run_timelines(
    conn: &Connection,
    repo_id: Option<&str>,
    workflow_name: &str,
    limit_runs: usize,
) -> Result<Vec<CompletedRunTimeline>> {
    let key = (repo_id.map(str::to_string), workflow_name.to_string());
    let mut by_key =
        recent_completed_runs_with_steps(conn, &[(repo_id, workflow_name)], limit_runs)?;
    let runs = by_key.remove(&key).unwrap_or_default();
    if runs.is_empty() {
        return Ok(Vec::new());
    }
    let run_ids: Vec<&str> = runs.iter().map(|(run, _)| run.id.as_str()).collect();
    let waits = load_run_waits_by_step(conn, &run_ids, Utc::now())?;
    Ok(timelines_of(runs, &waits))
}

/// The timelines of `runs` with their completed steps, in order, with their waits `waits`
/// ([`load_run_waits_by_step`]).
fn timelines_of(
    runs: Vec<(CompletedRun, Vec<TimedStep>)>,
    waits: &HashMap<String, Vec<StepWait>>,
) -> Vec<CompletedRunTimeline> {
    runs.into_iter()
        .map(|(run, steps)| {
            let waits = waits.get(&run.id).map(Vec::as_slice).unwrap_or_default();
            timeline_of(&run, steps, waits)
        })
        .collect()
}

/// The timeline of the completed run `run` with its completed `steps`, in working time: its
/// `waits` are left out. A step's duration leaves out all of them but its own waits for an
/// outside source.
fn timeline_of(
    run: &CompletedRun,
    steps: Vec<TimedStep>,
    waits: &[StepWait],
) -> CompletedRunTimeline {
    let all: Vec<Interval> = waits.iter().map(|(wait, _)| *wait).collect();
    let offset_ms = |to| working_ms(Interval::new(run.started, to), &all);
    CompletedRunTimeline {
        ended_ms: offset_ms(run.ended),
        steps: steps
            .into_iter()
            .map(|step| {
                let others: Vec<Interval> = waits
                    .iter()
                    .filter(|(_, own)| own.as_deref() != Some(step.id.as_str()))
                    .map(|(wait, _)| *wait)
                    .collect();
                TimelineStep {
                    started_ms: offset_ms(step.started),
                    ended_ms: offset_ms(step.ended),
                    duration_ms: working_ms(Interval::new(step.started, step.ended), &others),
                    step_name: step.name,
                }
            })
            .collect(),
    }
}

/// Batch-fetch the LLM `estimated_minutes` from plan-step structured output
/// for the given run IDs. Returns a map of `run_id → estimate_ms`, from the steps of the runs as
/// [`get_steps_for_runs`] gives them: the one selection rule is [`plan_estimates_of_steps`].
pub fn get_plan_estimates_for_runs(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, i64>> {
    Ok(plan_estimates_of_steps(&get_steps_for_runs(conn, run_ids)?))
}

/// The `estimated_minutes` of a step's structured output, in milliseconds.
fn plan_estimate_ms(structured_output: &str) -> Option<i64> {
    let val = serde_json::from_str::<serde_json::Value>(structured_output).ok()?;
    let minutes = val.get("estimated_minutes").and_then(|v| v.as_f64())?;
    Some((minutes * 60_000.0) as i64)
}

/// The plan estimate of each run, from its steps in position order, as [`get_steps_for_runs`]
/// gives them (#4495): the first completed step whose structured output has an
/// `estimated_minutes`. The one selection rule; the steps must be in position order.
pub fn plan_estimates_of_steps(
    steps_by_run: &HashMap<String, Vec<WorkflowRunStep>>,
) -> HashMap<String, i64> {
    steps_by_run
        .iter()
        .filter_map(|(run_id, steps)| {
            let ms = steps
                .iter()
                .filter(|step| step.status == WorkflowStepStatus::Completed)
                .filter_map(|step| step.structured_output.as_deref())
                .find_map(plan_estimate_ms)?;
            Some((run_id.clone(), ms))
        })
        .collect()
}

/// The slugs a run list shows: of every repo, and of each of the worktrees `worktree_ids`, by
/// id, in one query (#4495).
#[derive(Debug, Default)]
pub struct RunListSlugs {
    pub repos: HashMap<String, String>,
    pub worktrees: HashMap<String, String>,
}

/// [`RunListSlugs`] of the worktrees `worktree_ids`.
pub fn run_list_slugs(conn: &Connection, worktree_ids: &[&str]) -> Result<RunListSlugs> {
    let ids = serde_json::json!(worktree_ids).to_string();
    let rows: Vec<(i64, String, String)> = query_collect(
        conn,
        "SELECT 0, id, slug FROM repos
         UNION ALL
         SELECT 1, id, slug FROM worktrees WHERE id IN (SELECT value FROM json_each(:ids))",
        named_params! { ":ids": ids },
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut slugs = RunListSlugs::default();
    for (kind, id, slug) in rows {
        match kind {
            0 => slugs.repos.insert(id, slug),
            _ => slugs.worktrees.insert(id, slug),
        };
    }
    Ok(slugs)
}

/// Compute the 30-day spike detection baseline for a workflow.
///
/// The totals are recorded when a run ends (`run_figures`, #4057). Dry runs are left out.
///
/// Returns `None` when fewer than `min_runs` completed root runs exist in the window,
/// or when `avg_cost_usd` is NULL (all runs have no cost data).
pub fn get_workflow_spike_baseline(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
    min_runs: usize,
) -> crate::error::Result<Option<crate::workflow::SpikeBaseline>> {
    get_workflow_spike_baseline_at(conn, workflow_name, days, min_runs, chrono::Utc::now())
}

/// [`get_workflow_spike_baseline`] of the `days` days before `now`.
pub fn get_workflow_spike_baseline_at(
    conn: &Connection,
    workflow_name: &str,
    days: u32,
    min_runs: usize,
    now: chrono::DateTime<chrono::Utc>,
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
                 AND dry_run = 0 \
                 AND started_at >= datetime(:now, '-' || :days || ' days') \
                 AND total_duration_ms IS NOT NULL \
             ) \
             SELECT \
               AVG(total_cost_usd) AS avg_cost_usd, \
               AVG(CASE WHEN rn_dur = (cnt * 75 + 99) / 100 THEN total_duration_ms END) AS p75_duration_ms, \
               MAX(cnt) AS run_count \
             FROM ranked",
        )?;
    let row = stmt.query_row(
        named_params! { ":workflow_name": workflow_name, ":days": days, ":now": now.to_rfc3339() },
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

#[cfg(test)]
mod tests {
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

    /// SQLite's choice can change with the number of ids, so several are checked.
    #[test]
    fn steps_of_a_list_of_runs_are_looked_up_by_run() {
        let conn = setup_db();
        for n in [1, 2, 20] {
            for sql in [
                super::steps_for_runs_sql(n, Some(super::PROGRESS_STATUSES)),
                super::steps_for_runs_sql(n, Some(&["running", "waiting"])),
            ] {
                crate::test_helpers::assert_steps_looked_up_by_run(&conn, &sql);
            }
        }
    }
}
