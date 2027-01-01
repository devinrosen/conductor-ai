//! What a finished run cost and took, and how that ranks among the recent runs of its workflow
//! (#4009).
//!
//! The figures are computed when a run ends and stored on its `workflow_runs` row, with the
//! `ended_at` they were computed for. They are *current* only while the run has ended and
//! `figures_ended_at = ended_at` (see [`current_figures_sql`]): a run that was resumed shows none
//! until it ends again, and [`record_missing`] finds a run that ended without being recorded.
//!
//! Working time leaves out these waits:
//!
//! - for a person: the gate steps give them;
//! - for a pool place (such as a queue slot), for an outside source, and the gap between a failed
//!   or stopped run's end and its resume: `workflow_run_waits`, runkon's table (#4286). Its store
//!   writes the first two. Conductor reopens a run before runkon's engine starts, so the gap
//!   comes from [`record_stopped_gap`];
//! - for a usage limit: conductor's own `conductor_usage_waits`, see [`open_usage_wait`].
//!
//! The same update stores the run's total cost and wall time in `total_cost_usd` and
//! `total_duration_ms` (#4057), which the API, the run-end notifications and the spike baseline
//! read. The cost is the same run-tree cost as `tree_cost_usd`, so the two never disagree.
//!
//! A run in progress has no figures. How long it has waited so far is worked out from the same
//! waits each time the run is read, see [`fill_waits_so_far`] (#4084).
//!
//! Migration 104 calls [`backfill`], so the queries here name their columns themselves and never
//! use `RUN_COLUMNS` or a row mapper, which a later migration can extend.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use runkon_stats::interval::{clip, total};
use runkon_stats::{rank_percent, Interval};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::constants::TERMINAL_RUN_STATUSES_SQL;
use super::helpers::person_gate_sql;
use super::run_stats::tree_cost;
use super::types::{ConductorWorkflowRun, RunWaitsSoFar};
use super::working_time::working_ms;
use super::{WorkflowRun, WorkflowRunStatus};
use crate::db::{immediate, query_collect};
use crate::error::{ConductorError, Result};

/// Fewer comparison runs than this give no percentile.
const MIN_COMPARISON_RUNS: usize = 20;

/// A run is compared with the runs that started in this many days before it. Runs that ended
/// longer ago are not looked for by [`record_missing`] and [`backfill`].
const WINDOW_DAYS: i64 = 30;

/// SQL list of the statuses a run is ranked with. A cancelled run says nothing about what its
/// workflow usually costs.
const RANKED_RUN_STATUSES_SQL: &str = "'completed', 'failed', 'stopped'";

/// The statuses of [`RANKED_RUN_STATUSES_SQL`], which are also the ones an outlier search lists
/// by default.
pub(crate) const RANKED_RUN_STATUSES: [WorkflowRunStatus; 3] = [
    WorkflowRunStatus::Completed,
    WorkflowRunStatus::Failed,
    WorkflowRunStatus::Stopped,
];

/// SQL condition on `workflow_runs` that holds while a run's stored figures are current. It is
/// true or false, never NULL, so it can be negated. `row_to_conductor_run` makes the same test.
pub(crate) fn current_figures_sql() -> String {
    format!(
        "(workflow_runs.status IN ({TERMINAL_RUN_STATUSES_SQL}) \
         AND workflow_runs.ended_at IS NOT NULL \
         AND workflow_runs.figures_ended_at IS workflow_runs.ended_at)"
    )
}

/// Record that a usage limit has paused `run_id` since `started_at`. A pause that is still open
/// stays. It has a table of its own, because runkon's store refuses to read a run's
/// `workflow_run_waits` when one has a kind it doesn't know.
pub(crate) fn open_usage_wait(conn: &Connection, run_id: &str, started_at: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO conductor_usage_waits (id, run_id, started_at) \
         VALUES (:id, :run, :started_at)",
        named_params! { ":id": crate::new_id(), ":run": run_id, ":started_at": started_at },
    )?;
    Ok(())
}

/// End the open waits of `run_id` in `table` (of `kind`, when it has one) as of `now`.
fn close_open_waits(
    conn: &Connection,
    table: &str,
    kind_filter: &str,
    run_id: &str,
    now: &str,
) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE {table} SET ended_at = :now \
             WHERE run_id = :run {kind_filter} AND ended_at IS NULL"
        ),
        named_params! { ":now": now, ":run": run_id },
    )?;
    Ok(())
}

/// End the open usage-limit pause of `run_id`.
pub(crate) fn close_usage_waits(conn: &Connection, run_id: &str, now: &str) -> Result<()> {
    close_open_waits(conn, "conductor_usage_waits", "", run_id, now)
}

/// Whether the usage-limit pause that began when `run_id` ended at `ended_at` is over. For a run
/// that is still failed, a person cancelled it.
pub(crate) fn usage_wait_is_over(conn: &Connection, run_id: &str, ended_at: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM conductor_usage_waits \
         WHERE run_id = :run AND started_at = :ended_at AND ended_at IS NOT NULL)",
        named_params! { ":run": run_id, ":ended_at": ended_at },
        |r| r.get(0),
    )?)
}

/// End the open waits of `run_id` for a pool place, as runkon's store does in each of its own
/// run-status writes. Only that store opens them.
pub(crate) fn close_pool_waits(conn: &Connection, run_id: &str, now: &str) -> Result<()> {
    close_open_waits(conn, "workflow_run_waits", "AND kind = 'pool'", run_id, now)
}

/// Record the gap from the end of `run_id` to `now`, as runkon's `reopen_ended_run_at` does. For
/// a run that is about to be resumed and still has the status and end it ended with. One that
/// isn't `failed` or `stopped` has no gap, and gets no row.
pub(crate) fn record_stopped_gap(conn: &Connection, run_id: &str, now: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, kind, detail, started_at, ended_at) \
         SELECT :id, id, 'stopped', status, ended_at, :now FROM workflow_runs \
         WHERE id = :run AND status IN ('failed', 'stopped') AND ended_at IS NOT NULL",
        named_params! { ":id": crate::new_id(), ":now": now, ":run": run_id },
    )?;
    Ok(())
}

/// A run's pause for a usage limit; `ended_at` is `None` until the run is resumed or a person
/// cancels the wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageWait {
    pub run_id: String,
    pub started_at: String,
    pub ended_at: Option<String>,
}

/// The usage-limit pauses recorded for the runs `run_ids` themselves, not for the runs above or
/// below them.
pub(crate) fn usage_waits(conn: &Connection, run_ids: &[String]) -> Result<Vec<UsageWait>> {
    query_collect(
        conn,
        "SELECT run_id, started_at, ended_at FROM conductor_usage_waits \
         WHERE run_id IN (SELECT value FROM json_each(:runs))",
        named_params! { ":runs": serde_json::json!(run_ids).to_string() },
        |r| {
            Ok(UsageWait {
                run_id: r.get(0)?,
                started_at: r.get(1)?,
                ended_at: r.get(2)?,
            })
        },
    )
}

/// When conductor began recording the waits for a pool place: when migration 110 brought this
/// database to runkon-flow's schema 9 (#4286). `None` when that isn't recorded or can't be read.
pub(crate) fn pool_waits_recorded_since(conn: &Connection) -> Result<Option<DateTime<Utc>>> {
    let applied_at: Option<String> = conn
        .query_row(
            "SELECT applied_at FROM runkon_flow_schema_versions WHERE version = 9",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(applied_at.and_then(|at| WorkflowRun::parse_stored_time(&at)))
}

/// A run that has ended, as far as its figures need it.
struct EndedRun {
    id: String,
    workflow_name: String,
    is_root: bool,
    /// Whether it gets percentiles: not for a cancelled run or a dry run.
    is_ranked: bool,
    started_at: String,
    ended_at: String,
}

/// The run's own figures, before it is compared with others.
#[derive(Clone, Copy)]
struct Measures {
    cost_usd: Option<f64>,
    active_ms: Option<i64>,
    /// Wall time from start to end, waits included.
    wall_ms: Option<i64>,
}

#[derive(Clone, Copy, Default)]
struct Percentiles {
    cost: Option<f64>,
    duration: Option<f64>,
}

/// Compute and store the figures of `run_id`, if it has ended. A child can end after its parent
/// was reaped, so the figures of its ancestors that have ended are computed again too.
pub(crate) fn record(conn: &Connection, run_id: &str) -> Result<()> {
    let run_and_ancestors: Vec<String> = query_collect(
        conn,
        "WITH RECURSIVE up(id) AS (
           SELECT :run
           UNION
           SELECT r.parent_workflow_run_id FROM workflow_runs r JOIN up ON r.id = up.id
           WHERE r.parent_workflow_run_id IS NOT NULL
         )
         SELECT id FROM up",
        named_params! { ":run": run_id },
        |r| r.get(0),
    )?;
    for id in &run_and_ancestors {
        let Some(run) = load_ended(conn, id)? else {
            continue;
        };
        let measures = measure(conn, &run, WaitSources::All)?;
        let percentiles = rank(conn, &run, measures)?;
        store(conn, &run, measures, percentiles)?;
    }
    Ok(())
}

/// [`record`] for the paths that end a run: an error is logged, because the figures must never
/// fail the write that ended the run. [`record_missing`] tries again later.
pub(crate) fn record_best_effort(conn: &Connection, run_id: &str) {
    if let Err(e) = record(conn, run_id) {
        tracing::warn!("run {run_id}: could not record its cost and working time: {e}");
    }
}

/// Record the runs that ended in the last 30 days and have no current figures: the net for every
/// path that ends a run without calling [`record`]. Returns how many it found.
pub(crate) fn record_missing(conn: &Connection) -> Result<usize> {
    record_missing_at(conn, Utc::now())
}

/// [`record_missing`], for the runs that ended in the 30 days before `now`.
pub(crate) fn record_missing_at(conn: &Connection, now: DateTime<Utc>) -> Result<usize> {
    let ids: Vec<String> = query_collect(
        conn,
        &format!(
            "SELECT id FROM workflow_runs \
             WHERE status IN ({TERMINAL_RUN_STATUSES_SQL}) AND ended_at IS NOT NULL \
               AND NOT {current} \
               AND datetime(ended_at) >= datetime(:now, '-{WINDOW_DAYS} days')",
            current = current_figures_sql()
        ),
        named_params! { ":now": now.to_rfc3339() },
        |r| r.get(0),
    )?;
    if ids.is_empty() {
        return Ok(0);
    }
    // One transaction, so that no run is left with its cost but without its percentiles. The
    // caller may have one open already.
    let tx = conn.is_autocommit().then(|| immediate(conn)).transpose()?;
    record_all(conn, &ids, WaitSources::All, |_| true);
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(ids.len())
}

/// [`record_missing`] for callers that have nothing to do with an error.
pub(crate) fn record_missing_best_effort(conn: &Connection) {
    match record_missing(conn) {
        Ok(0) => {}
        Ok(n) => tracing::debug!("recorded the cost and working time of {n} ended run(s)"),
        Err(e) => tracing::warn!("could not record the figures of ended runs: {e}"),
    }
}

/// Fill in the runs that started or ended in the 30 days before `now`, for migration 104. The
/// runs they are compared with started up to 30 days earlier still, and get their cost and
/// working time but no percentiles. A run that can't be computed is logged and skipped, so one
/// bad row doesn't lock anyone out of the database.
///
/// Only gate time comes out of these runs' working time: nothing recorded their waits for a slot
/// or a usage limit. The tables of the other waits aren't read, because at 104 they don't have
/// the shape that later migrations give them.
pub(crate) fn backfill(conn: &Connection, now: DateTime<Utc>) -> Result<()> {
    let ended = format!("status IN ({TERMINAL_RUN_STATUSES_SQL}) AND ended_at IS NOT NULL");
    let recent = format!(
        "{ended} AND (datetime(started_at) >= datetime(:now, '-{WINDOW_DAYS} days') \
           OR datetime(ended_at) >= datetime(:now, '-{WINDOW_DAYS} days'))"
    );
    let now = now.to_rfc3339();
    let targets: HashSet<String> = query_collect(
        conn,
        &format!("SELECT id FROM workflow_runs WHERE {recent}"),
        named_params! { ":now": now },
        |r| r.get(0),
    )?
    .into_iter()
    .collect();
    let with_comparison_runs: Vec<String> = query_collect(
        conn,
        &format!(
            "SELECT id FROM workflow_runs WHERE {ended} AND datetime(started_at) >= datetime( \
               (SELECT MIN(datetime(started_at)) FROM workflow_runs WHERE {recent}), \
               '-{WINDOW_DAYS} days')"
        ),
        named_params! { ":now": now },
        |r| r.get(0),
    )?;
    record_all(conn, &with_comparison_runs, WaitSources::Gates, |id| {
        targets.contains(id)
    });
    Ok(())
}

/// Store the cost and working time of every run in `ids` first, then the percentiles of those
/// `is_target` names, so runs recorded together are compared with each other. A run that can't be
/// ranked is left without current figures, so that [`record_missing`] tries it again.
fn record_all(
    conn: &Connection,
    ids: &[String],
    sources: WaitSources,
    is_target: impl Fn(&str) -> bool,
) {
    let skip = |id: &str, e: ConductorError| {
        tracing::warn!("run {id}: cost and working time not recorded: {e}")
    };
    let measure_one = |id: &str| -> Result<Option<(EndedRun, Measures)>> {
        let Some(run) = load_ended(conn, id)? else {
            return Ok(None);
        };
        let measures = measure(conn, &run, sources)?;
        store(conn, &run, measures, Percentiles::default())?;
        Ok(Some((run, measures)))
    };
    let mut targets = Vec::new();
    for id in ids {
        match measure_one(id) {
            Ok(Some(measured)) if is_target(id) => targets.push(measured),
            Ok(_) => {}
            Err(e) => skip(id, e),
        }
    }
    for (run, measures) in &targets {
        let ranked = rank(conn, run, *measures).and_then(|p| store(conn, run, *measures, p));
        if let Err(e) = ranked {
            skip(&run.id, e);
            if let Err(e) = discard(conn, run) {
                tracing::warn!("run {}: could not mark it to be ranked again: {e}", run.id);
            }
        }
    }
}

/// Make the stored figures of `run` no longer current.
fn discard(conn: &Connection, run: &EndedRun) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET figures_ended_at = NULL \
         WHERE id = :id AND ended_at = :ended_at",
        named_params! { ":id": run.id, ":ended_at": run.ended_at },
    )?;
    Ok(())
}

fn load_ended(conn: &Connection, run_id: &str) -> Result<Option<EndedRun>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT id, workflow_name, parent_workflow_run_id IS NULL, \
                        status IN ({RANKED_RUN_STATUSES_SQL}) AND dry_run = 0, \
                        started_at, ended_at \
                 FROM workflow_runs \
                 WHERE id = :id AND status IN ({TERMINAL_RUN_STATUSES_SQL}) \
                   AND ended_at IS NOT NULL"
            ),
            named_params! { ":id": run_id },
            |r| {
                Ok(EndedRun {
                    id: r.get(0)?,
                    workflow_name: r.get(1)?,
                    is_root: r.get(2)?,
                    is_ranked: r.get(3)?,
                    started_at: r.get(4)?,
                    ended_at: r.get(5)?,
                })
            },
        )
        .optional()?)
}

fn measure(conn: &Connection, run: &EndedRun, sources: WaitSources) -> Result<Measures> {
    Ok(Measures {
        cost_usd: tree_cost(conn, &run.id)?,
        active_ms: active_ms(conn, run, sources)?,
        wall_ms: wall_ms(run),
    })
}

/// The run's wall time, from start to end. `None` when a time can't be read.
fn wall_ms(run: &EndedRun) -> Option<i64> {
    let start = read_time(&run.id, &run.started_at)?;
    let end = read_time(&run.id, &run.ended_at)?;
    Some((end - start).num_milliseconds().max(0))
}

/// Store the figures, unless the run was resumed since it was read. `total_cost_usd` and
/// `total_duration_ms` are written for every ended run, root or child, cancelled or dry: the
/// spike baseline picks the runs it compares itself.
fn store(conn: &Connection, run: &EndedRun, m: Measures, p: Percentiles) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE workflow_runs SET tree_cost_usd = :cost, active_duration_ms = :active, \
                 total_cost_usd = :cost, total_duration_ms = :wall, \
                 cost_percentile = :cost_percentile, \
                 duration_percentile = :duration_percentile, figures_ended_at = ended_at \
             WHERE id = :id AND ended_at = :ended_at \
               AND status IN ({TERMINAL_RUN_STATUSES_SQL})"
        ),
        named_params! {
            ":cost": m.cost_usd,
            ":active": m.active_ms,
            ":wall": m.wall_ms,
            ":cost_percentile": p.cost,
            ":duration_percentile": p.duration,
            ":id": run.id,
            ":ended_at": run.ended_at,
        },
    )?;
    Ok(())
}

/// A wait as it is stored.
struct StoredWait {
    /// Its start.
    from: String,
    /// Its end, unless it is still open.
    to: Option<String>,
    /// The step it belongs to, when it is that step's own wait for an outside source: a wait of
    /// kind `external` in the run itself, with a step (see [`load_run_waits_by_step`]).
    external_step: Option<String>,
}

/// Where the waits of a run are read from.
#[derive(Clone, Copy)]
enum WaitSources {
    /// Gate steps and the two tables of waits.
    All,
    /// Gate steps only, for the backfill of migration 104.
    Gates,
}

/// The waits of each run in `run_ids`, by run ID: at a gate for a person, for a pool place or for
/// an outside source, in the run or any run below it, and for a usage limit, which can also have
/// paused a run above it. The gap before a resume counts for the resumed run only: a run above it
/// can work on after its child failed. A run that never waited has no entry.
///
/// An open wait in a run that has ended ended with that run. A run above that a usage limit
/// paused ended when its wait began, so that wait stays open until the resume.
fn load_waits(
    conn: &Connection,
    run_ids: &[&str],
    sources: WaitSources,
) -> Result<HashMap<String, Vec<StoredWait>>> {
    let rows: Vec<(String, StoredWait)> = query_collect(
        conn,
        &waits_sql(sources),
        named_params! { ":runs": serde_json::json!(run_ids).to_string() },
        |r| {
            Ok((
                r.get(0)?,
                StoredWait {
                    from: r.get(1)?,
                    to: r.get(2)?,
                    external_step: r.get(3)?,
                },
            ))
        },
    )?;
    let mut waits: HashMap<String, Vec<StoredWait>> = HashMap::new();
    for (root, wait) in rows {
        waits.entry(root).or_default().push(wait);
    }
    Ok(waits)
}

/// The query of [`load_waits`], for the JSON array of run IDs `:runs`. `CROSS JOIN` makes SQLite
/// keep the order of the tables: with plain joins it reads all steps and waits, and a run list
/// runs this on every poll. The fourth column is the step of a run's own wait for an outside
/// source ([`StoredWait::external_step`]), `NULL` for every other wait.
fn waits_sql(sources: WaitSources) -> String {
    let recorded = match sources {
        WaitSources::All => RECORDED_WAITS_SQL,
        WaitSources::Gates => "",
    };
    format!(
        "WITH RECURSIVE tree(root, id) AS (
           SELECT j.value, j.value FROM json_each(:runs) j
           UNION
           SELECT tree.root, r.id
           FROM tree CROSS JOIN workflow_runs r ON r.parent_workflow_run_id = tree.id
         ),
         up(root, id) AS (
           SELECT j.value, r.parent_workflow_run_id
           FROM json_each(:runs) j CROSS JOIN workflow_runs r ON r.id = j.value
           WHERE r.parent_workflow_run_id IS NOT NULL
           UNION
           SELECT up.root, r.parent_workflow_run_id
           FROM up CROSS JOIN workflow_runs r ON r.id = up.id
           WHERE r.parent_workflow_run_id IS NOT NULL
         )
         SELECT tree.root, s.started_at, COALESCE(s.ended_at, r.ended_at), NULL
           FROM tree CROSS JOIN workflow_runs r ON r.id = tree.id
           CROSS JOIN workflow_run_steps s ON s.workflow_run_id = r.id
           WHERE s.started_at IS NOT NULL AND {person_gate}
         {recorded}",
        person_gate = person_gate_sql("s"),
    )
}

/// The part of [`waits_sql`] that reads the waits no step row shows.
const RECORDED_WAITS_SQL: &str = "UNION ALL
         SELECT tree.root, w.started_at, COALESCE(w.ended_at, r.ended_at),
                CASE WHEN w.kind = 'external' AND tree.id = tree.root THEN w.step_id END
           FROM tree CROSS JOIN workflow_runs r ON r.id = tree.id
           CROSS JOIN workflow_run_waits w ON w.run_id = r.id
           WHERE w.kind != 'stopped' OR tree.id = tree.root
         UNION ALL
         SELECT tree.root, u.started_at, COALESCE(u.ended_at, r.ended_at), NULL
           FROM tree CROSS JOIN workflow_runs r ON r.id = tree.id
           CROSS JOIN conductor_usage_waits u ON u.run_id = r.id
         UNION ALL
         SELECT up.root, u.started_at, u.ended_at, NULL
           FROM up CROSS JOIN conductor_usage_waits u ON u.run_id = up.id";

/// The stored time of run `run_id`, or `None` with a warning when it can't be read.
fn read_time(run_id: &str, stored: &str) -> Option<DateTime<Utc>> {
    let time = WorkflowRun::parse_stored_time(stored);
    if time.is_none() {
        tracing::warn!("run {run_id}: unreadable time '{stored}': no working time");
    }
    time
}

/// A wait's start, and its end unless it is still open.
type Wait = (DateTime<Utc>, Option<DateTime<Utc>>);

/// `None` when a time can't be read.
fn read_waits(run_id: &str, stored: &[StoredWait]) -> Option<Vec<Wait>> {
    let read = |time: &str| read_time(run_id, time);
    stored
        .iter()
        .map(|wait| {
            let to = match &wait.to {
                Some(to) => Some(read(to)?),
                None => None,
            };
            Some((read(&wait.from)?, to))
        })
        .collect()
}

/// The run's wall time less the time it waited (see [`load_waits`]). A wait that is still open
/// counts up to the run's end. `None` when a time can't be read.
fn active_ms(conn: &Connection, run: &EndedRun, sources: WaitSources) -> Result<Option<i64>> {
    let read = |time: &str| read_time(&run.id, time);
    let (Some(start), Some(end)) = (read(&run.started_at), read(&run.ended_at)) else {
        return Ok(None);
    };
    let stored = load_waits(conn, &[&run.id], sources)?
        .remove(&run.id)
        .unwrap_or_default();
    let Some(waits) = read_waits(&run.id, &stored) else {
        return Ok(None);
    };
    let waits = close_waits(waits, end);
    Ok(Some(working_ms(Interval::new(start, end), &waits)))
}

/// `waits` as intervals. One that is still open ends at `end`.
fn close_waits(waits: Vec<Wait>, end: DateTime<Utc>) -> Vec<Interval> {
    waits
        .into_iter()
        .map(|(from, to)| Interval::new(from, to.unwrap_or(end)))
        .collect()
}

/// The waits that the working time of each run in `run_ids` leaves out (see [`load_waits`]), by
/// run ID, with one query for all of them. A wait that is still open ends at `now`. A run that
/// never waited has no entry, and neither has one whose waits can't be read, which is logged.
pub fn load_run_waits(
    conn: &Connection,
    run_ids: &[&str],
    now: DateTime<Utc>,
) -> Result<HashMap<String, Vec<Interval>>> {
    Ok(load_run_waits_by_step(conn, run_ids, now)?
        .into_iter()
        .map(|(id, waits)| (id, waits.into_iter().map(|(wait, _)| wait).collect()))
        .collect())
}

/// A wait of a run, with the id of the step it belongs to when it is that step's own wait for an
/// outside source: a wait of kind `external` in the run itself (not in a run below it) that runkon
/// recorded against the step, such as a step's wait for CI in the `external` pool.
pub(crate) type StepWait = (Interval, Option<String>);

/// [`load_run_waits`], with each wait tagged as a [`StepWait`]: the same waits, from the same one
/// query.
pub(crate) fn load_run_waits_by_step(
    conn: &Connection,
    run_ids: &[&str],
    now: DateTime<Utc>,
) -> Result<HashMap<String, Vec<StepWait>>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(load_waits(conn, run_ids, WaitSources::All)?
        .into_iter()
        .filter_map(|(id, stored)| {
            let waits = close_waits(read_waits(&id, &stored)?, now);
            let steps = stored.into_iter().map(|wait| wait.external_step);
            Some((id, waits.into_iter().zip(steps).collect()))
        })
        .collect())
}

/// [`load_run_waits`] for a caller that must not fail on it: an error is logged and the result
/// is no waits at all, so the figures are worked out without them.
pub fn load_run_waits_or_none(
    conn: &Connection,
    run_ids: &[&str],
    now: DateTime<Utc>,
) -> HashMap<String, Vec<Interval>> {
    load_run_waits(conn, run_ids, now).unwrap_or_else(|e| {
        tracing::warn!("load_run_waits failed: {e}");
        HashMap::new()
    })
}

/// The waits of `run_id` in a map from [`load_run_waits`]: none when it has no entry.
pub fn waits_of<'a>(waits: &'a HashMap<String, Vec<Interval>>, run_id: &str) -> &'a [Interval] {
    waits.get(run_id).map(Vec::as_slice).unwrap_or_default()
}

/// Set `waits_so_far` on the runs that are in progress, with one query for all of them. An error
/// is logged and leaves the fields empty, because they must never fail a run lookup.
pub(super) fn fill_waits_so_far(conn: &Connection, runs: &mut [ConductorWorkflowRun]) {
    let in_progress: Vec<&str> = runs
        .iter()
        .filter(|run| !run.status.is_terminal())
        .map(|run| run.id.as_str())
        .collect();
    if in_progress.is_empty() {
        return;
    }
    let waits = match load_waits(conn, &in_progress, WaitSources::All) {
        Ok(waits) => waits,
        Err(e) => {
            tracing::warn!("could not read how long the runs in progress have waited: {e}");
            return;
        }
    };
    for run in runs.iter_mut().filter(|run| !run.status.is_terminal()) {
        let stored = waits.get(&run.id).map(Vec::as_slice).unwrap_or_default();
        let times = read_time(&run.id, &run.started_at).zip(read_waits(&run.id, stored));
        if let Some((start, waits)) = times {
            run.waits_so_far = waits_so_far(start, &waits);
        }
    }
}

/// What a run that started at `start` has waited so far. A wait that ended while an earlier one
/// is still open isn't in `waited_ms`: the open wait stands for that time until it ends, so the
/// working time a client shows never jumps.
fn waits_so_far(start: DateTime<Utc>, waits: &[Wait]) -> RunWaitsSoFar {
    let waiting_since = waits
        .iter()
        .filter(|(_, to)| to.is_none())
        .map(|(from, _)| (*from).max(start))
        .min();
    let ended: Vec<Interval> = waits
        .iter()
        .filter_map(|(from, to)| Some(Interval::new(*from, (*to)?)))
        .collect();
    let until = waiting_since.unwrap_or(DateTime::<Utc>::MAX_UTC);
    RunWaitsSoFar {
        waited_ms: Some(total(&clip(&ended, Interval::new(start, until))).num_milliseconds()),
        waiting_since: waiting_since.map(|since| since.to_rfc3339()),
    }
}

/// How this run ranks among the comparison runs on each measure: the share of them below it, in
/// whole percent, where one with the same value counts half ([`rank_percent`]). Those runs
/// are the others of the same workflow and kind (root or child) that finished, aren't dry runs,
/// started in the 30 days up to this run's start and have a value for the measure.
fn rank(conn: &Connection, run: &EndedRun, m: Measures) -> Result<Percentiles> {
    if !run.is_ranked {
        return Ok(Percentiles::default());
    }
    let Some(start) = WorkflowRun::parse_stored_time(&run.started_at) else {
        return Ok(Percentiles::default());
    };
    // Stored times differ in format, so `datetime()` decides. The plain comparison with a day is
    // wide enough for every format and time zone, and lets the index narrow the rows down.
    let day = |d: DateTime<Utc>| d.format("%Y-%m-%d").to_string();
    let rows: Vec<(Option<f64>, Option<i64>)> = query_collect(
        conn,
        &format!(
            "SELECT tree_cost_usd, active_duration_ms FROM workflow_runs \
             WHERE workflow_name = :workflow \
               AND started_at >= :from_day AND started_at < :until_day \
               AND datetime(started_at) >= datetime(:started_at, '-{WINDOW_DAYS} days') \
               AND datetime(started_at) <= datetime(:started_at) \
               AND (parent_workflow_run_id IS NULL) = :is_root \
               AND status IN ({RANKED_RUN_STATUSES_SQL}) AND dry_run = 0 AND id != :id \
               AND {current}",
            current = current_figures_sql()
        ),
        named_params! {
            ":workflow": run.workflow_name,
            ":from_day": day(start - Duration::days(WINDOW_DAYS + 1)),
            ":until_day": day(start + Duration::days(2)),
            ":started_at": run.started_at,
            ":is_root": run.is_root,
            ":id": run.id,
        },
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let costs: Vec<f64> = rows.iter().filter_map(|(cost, _)| *cost).collect();
    let durations: Vec<i64> = rows.iter().filter_map(|(_, active)| *active).collect();
    Ok(Percentiles {
        cost: m.cost_usd.and_then(|cost| rank_among(cost, &costs)),
        duration: m
            .active_ms
            .and_then(|active| rank_among(active, &durations)),
    })
}

/// `None` with fewer than [`MIN_COMPARISON_RUNS`] others.
fn rank_among<T: PartialOrd>(value: T, others: &[T]) -> Option<f64> {
    if others.len() < MIN_COMPARISON_RUNS {
        return None;
    }
    rank_percent(&value, others).map(f64::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_of_is_the_runs_waits_or_none() {
        let wait = Interval::new(
            DateTime::from_timestamp(1_796_200_000, 0).unwrap(),
            DateTime::from_timestamp(1_796_200_060, 0).unwrap(),
        );
        let map = HashMap::from([("r1".to_string(), vec![wait])]);
        assert_eq!(waits_of(&map, "r1"), &[wait]);
        assert!(waits_of(&map, "r2").is_empty());
    }

    #[test]
    fn load_run_waits_or_none_is_empty_when_the_load_fails() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        // No tables: the query fails and the result is no waits.
        assert!(load_run_waits_or_none(&conn, &["r1"], crate::test_helpers::t0()).is_empty());
    }
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};
    use crate::workflow::types::RunFigures;
    use crate::workflow::{
        get_workflow_run, list_workflow_runs_page, WorkflowRunListFilter, WorkflowRunStatus,
    };
    use rusqlite::params;

    /// `min` minutes after a fixed start.
    fn at(min: i64) -> String {
        let start = DateTime::from_timestamp(1_796_200_000, 0).unwrap();
        (start + Duration::minutes(min)).to_rfc3339()
    }

    const DAY: i64 = 24 * 60;

    /// A completed run of `wf` from minute `from` to `to`, with its own parent agent run.
    fn ended_run(conn: &Connection, id: &str, from: i64, to: i64, parent: Option<&str>) {
        insert_test_wf_run(conn, id, "wf", "completed", None);
        conn.execute(
            "UPDATE workflow_runs SET started_at = ?2, ended_at = ?3, \
             parent_workflow_run_id = ?4, parent_run_id = 'agent-' || id WHERE id = ?1",
            params![id, at(from), at(to), parent],
        )
        .unwrap();
    }

    fn add_cost(conn: &Connection, run: &str, cost: f64) {
        conn.execute(
            "INSERT INTO agent_runs (id, prompt, status, started_at, parent_run_id, cost_usd) \
             VALUES (?1, 'p', 'completed', ?2, 'agent-' || ?3, ?4)",
            params![crate::new_id(), at(0), run, cost],
        )
        .unwrap();
    }

    fn gate(conn: &Connection, run: &str, gate_type: &str, from: i64, to: Option<i64>) {
        let id = crate::new_id();
        let status = if to.is_some() { "completed" } else { "waiting" };
        insert_test_wf_step(
            conn,
            &id,
            run,
            "approve",
            "gate",
            status,
            0,
            &at(from),
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = ?2, ended_at = ?3 WHERE id = ?1",
            params![id, gate_type, to.map(at)],
        )
        .unwrap();
    }

    /// A wait of `kind`: one of runkon's, or `usage_limit`.
    fn wait(conn: &Connection, run: &str, kind: &str, from: i64, to: Option<i64>) {
        if kind == "usage_limit" {
            open_usage_wait(conn, run, &at(from)).unwrap();
            if let Some(to) = to {
                close_usage_waits(conn, run, &at(to)).unwrap();
            }
            return;
        }
        wait_since(conn, run, kind, &at(from), to.map(at).as_deref());
    }

    /// A row of `workflow_run_waits`, as runkon's store writes one.
    fn wait_since(conn: &Connection, run: &str, kind: &str, from: &str, to: Option<&str>) {
        conn.execute(
            "INSERT INTO workflow_run_waits (id, run_id, kind, detail, started_at, ended_at) \
             VALUES (?1, ?2, ?3, 'agent', ?4, ?5)",
            params![crate::new_id(), run, kind, from, to],
        )
        .unwrap();
    }

    fn figures(conn: &Connection, id: &str) -> RunFigures {
        get_workflow_run(conn, id).unwrap().unwrap().figures
    }

    fn recorded(conn: &Connection, id: &str) -> RunFigures {
        record(conn, id).unwrap();
        figures(conn, id)
    }

    fn active_minutes(conn: &Connection, id: &str) -> i64 {
        recorded(conn, id).active_duration_ms.unwrap() / 60_000
    }

    fn set(conn: &Connection, id: &str, assignment: &str) {
        let n = conn
            .execute(
                &format!("UPDATE workflow_runs SET {assignment} WHERE id = ?1"),
                [id],
            )
            .unwrap();
        assert_eq!(n, 1, "{id}");
    }

    // ── Working time ────────────────────────────────────────────────

    #[test]
    fn an_hour_at_a_person_gate_is_not_working_time() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 70, None);
        gate(&conn, "r", "human_approval", 5, Some(65));
        assert_eq!(active_minutes(&conn, "r"), 10);
    }

    #[test]
    fn a_gate_in_a_child_run_comes_out_of_both_runs() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 100, None);
        ended_run(&conn, "c", 10, 90, Some("r"));
        gate(&conn, "c", "human_review", 20, Some(80));
        assert_eq!(active_minutes(&conn, "c"), 20);
        assert_eq!(active_minutes(&conn, "r"), 40);
    }

    #[test]
    fn overlapping_waits_count_once_and_only_inside_the_run() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 100, None);
        gate(&conn, "r", "human_approval", 10, Some(50));
        gate(&conn, "r", "human_review", 20, Some(40));
        wait(&conn, "r", "pool", 45, Some(60));
        // Still open when the run ended.
        gate(&conn, "r", "human_approval", 90, None);
        // Before the run and after it.
        gate(&conn, "r", "human_approval", -30, Some(5));
        gate(&conn, "r", "human_approval", 95, Some(200));
        assert_eq!(active_minutes(&conn, "r"), 100 - 5 - 50 - 10);
    }

    #[test]
    fn automatic_gates_stay_in() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        gate(&conn, "r", "pr_checks", 5, Some(25));
        gate(&conn, "r", "pr_approval", 30, Some(50));
        assert_eq!(active_minutes(&conn, "r"), 60);
    }

    #[test]
    fn a_slot_wait_comes_out() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        wait(&conn, "r", "pool", 10, Some(40));
        assert_eq!(active_minutes(&conn, "r"), 30);
    }

    #[test]
    fn an_external_wait_comes_out_of_the_run_and_the_run_above_it() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        ended_run(&conn, "c", 5, 55, Some("r"));
        wait(&conn, "c", "external", 10, Some(40));
        assert_eq!(active_minutes(&conn, "c"), 20);
        assert_eq!(active_minutes(&conn, "r"), 30);
    }

    #[test]
    fn the_gap_before_a_resume_comes_out_of_the_resumed_run_only() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 100, None);
        ended_run(&conn, "c", 10, 90, Some("r"));
        // The parent worked on while its child was failed.
        wait(&conn, "c", "stopped", 20, Some(70));
        assert_eq!(active_minutes(&conn, "c"), 30);
        assert_eq!(active_minutes(&conn, "r"), 100);
        wait(&conn, "r", "stopped", 30, Some(60));
        assert_eq!(active_minutes(&conn, "r"), 70);
        assert_eq!(active_minutes(&conn, "c"), 30);
    }

    #[test]
    fn a_usage_pause_comes_out_of_the_run_and_its_child() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 300, None);
        ended_run(&conn, "c", 10, 290, Some("r"));
        wait(&conn, "r", "usage_limit", 20, Some(260));
        assert_eq!(active_minutes(&conn, "r"), 60);
        assert_eq!(active_minutes(&conn, "c"), 40);
        // Another child's slot wait is not this child's.
        ended_run(&conn, "d", 265, 295, Some("r"));
        wait(&conn, "d", "pool", 270, Some(280));
        assert_eq!(active_minutes(&conn, "c"), 40);
    }

    #[test]
    fn a_run_that_is_not_over_has_no_figures() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        add_cost(&conn, "r", 1.0);
        set(&conn, "r", "status = 'running', ended_at = NULL");
        assert_eq!(recorded(&conn, "r"), RunFigures::default());
    }

    // ── Waits so far ────────────────────────────────────────────────

    /// A run that started at minute `from` and is still running.
    fn run_in_progress(conn: &Connection, id: &str, from: i64, parent: Option<&str>) {
        ended_run(conn, id, from, from, parent);
        set(conn, id, "status = 'running', ended_at = NULL");
    }

    fn so_far(conn: &Connection, id: &str) -> RunWaitsSoFar {
        get_workflow_run(conn, id).unwrap().unwrap().waits_so_far
    }

    /// `waited` minutes, and waiting since minute `since`.
    fn waited(waited: i64, since: Option<i64>) -> RunWaitsSoFar {
        RunWaitsSoFar {
            waited_ms: Some(waited * 60_000),
            waiting_since: since.map(at),
        }
    }

    /// The working time a client shows at minute `now` for a run that started at minute 0.
    fn clock_ms(shown: &RunWaitsSoFar, now: i64) -> i64 {
        let time = |stored: &str| WorkflowRun::parse_stored_time(stored).unwrap();
        let until = shown.waiting_since.clone().unwrap_or_else(|| at(now));
        (time(&until) - time(&at(0))).num_milliseconds() - shown.waited_ms.unwrap()
    }

    #[test]
    fn an_answered_gate_is_in_the_waits_so_far() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        assert_eq!(so_far(&conn, "r"), waited(0, None));
        gate(&conn, "r", "human_approval", 5, Some(55));
        gate(&conn, "r", "pr_checks", 60, Some(70));
        gate(&conn, "r", "pr_checks", 75, None);
        assert_eq!(so_far(&conn, "r"), waited(50, None));
    }

    #[test]
    fn an_open_gate_shows_since_when_the_run_waits() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        gate(&conn, "r", "human_approval", 5, Some(10));
        gate(&conn, "r", "human_review", 20, None);
        assert_eq!(so_far(&conn, "r"), waited(5, Some(20)));
    }

    #[test]
    fn an_open_gate_in_a_child_run_counts_until_the_child_ends() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        run_in_progress(&conn, "c", 10, Some("r"));
        gate(&conn, "c", "human_approval", 20, None);
        assert_eq!(so_far(&conn, "r"), waited(0, Some(20)));
        assert_eq!(so_far(&conn, "c"), waited(0, Some(20)));
        set(
            &conn,
            "c",
            &format!("status = 'cancelled', ended_at = '{}'", at(50)),
        );
        assert_eq!(so_far(&conn, "r"), waited(30, None));
    }

    #[test]
    fn slot_and_usage_waits_so_far_count_and_overlaps_count_once() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        // Only the part inside the run counts.
        wait(&conn, "r", "pool", -10, Some(5));
        wait(&conn, "r", "usage_limit", 20, Some(50));
        gate(&conn, "r", "human_approval", 40, Some(60));
        assert_eq!(so_far(&conn, "r"), waited(45, None));
        wait(&conn, "r", "pool", 70, None);
        assert_eq!(so_far(&conn, "r"), waited(45, Some(70)));
    }

    #[test]
    fn a_usage_pause_of_the_parent_counts_for_its_child() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        run_in_progress(&conn, "c", 10, Some("r"));
        wait(&conn, "r", "usage_limit", 20, Some(50));
        wait(&conn, "r", "pool", 60, Some(70));
        assert_eq!(so_far(&conn, "c"), waited(30, None));
    }

    #[test]
    fn a_wait_that_ends_inside_an_open_one_does_not_move_the_clock() {
        let conn = setup_db();
        run_in_progress(&conn, "r", 0, None);
        gate(&conn, "r", "human_approval", 10, None);
        wait(&conn, "r", "pool", 20, Some(30));
        assert_eq!(so_far(&conn, "r"), waited(0, Some(10)));
        // The part of a wait before the open one counts.
        wait(&conn, "r", "usage_limit", 5, Some(15));
        let shown = so_far(&conn, "r");
        assert_eq!(shown, waited(5, Some(10)));
        assert_eq!(clock_ms(&shown, 40), 5 * 60_000);
    }

    #[test]
    fn the_clock_at_the_end_of_a_run_shows_its_active_duration() {
        type Waits = &'static [(i64, Option<i64>)];
        let cases: [(Waits, Waits, i64); 6] = [
            (&[], &[], 100),
            (&[(10, Some(40))], &[(60, Some(70))], 60),
            (&[(10, Some(40))], &[(30, Some(70))], 40),
            (&[(10, None)], &[(20, Some(30))], 10),
            (&[(10, None)], &[(5, Some(15))], 5),
            (&[(10, Some(20)), (60, None)], &[(80, None)], 50),
        ];
        for (gates, slots, minutes) in cases {
            let conn = setup_db();
            run_in_progress(&conn, "r", 0, None);
            run_in_progress(&conn, "c", 1, Some("r"));
            for (from, to) in gates {
                gate(&conn, "c", "human_approval", *from, *to);
            }
            for (from, to) in slots {
                wait(&conn, "r", "pool", *from, *to);
            }
            let shown = clock_ms(&so_far(&conn, "r"), 100);
            let ended = format!("status = 'completed', ended_at = '{}'", at(100));
            set(&conn, "c", &ended);
            set(&conn, "r", &ended);
            let case = format!("{gates:?} {slots:?}");
            assert_eq!(shown, minutes * 60_000, "{case}");
            let active = recorded(&conn, "r").active_duration_ms;
            assert_eq!(active, Some(shown), "{case}");
        }
    }

    #[test]
    fn an_ended_run_has_no_waits_so_far() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        gate(&conn, "r", "human_approval", 5, Some(10));
        gate(&conn, "r", "human_approval", 20, None);
        for status in ["completed", "failed", "cancelled", "stopped"] {
            set(&conn, "r", &format!("status = '{status}'"));
            assert_eq!(so_far(&conn, "r"), RunWaitsSoFar::default(), "{status}");
        }
    }

    #[test]
    fn an_unreadable_time_leaves_only_its_own_run_without_waits_so_far() {
        let conn = setup_db();
        for id in ["bad", "good"] {
            run_in_progress(&conn, id, 0, None);
            gate(&conn, id, "human_approval", 5, Some(10));
        }
        conn.execute(
            "UPDATE workflow_run_steps SET ended_at = 'soon' WHERE workflow_run_id = 'bad'",
            [],
        )
        .unwrap();
        let shown = list_in_progress(&conn);
        assert_eq!(shown["bad"], RunWaitsSoFar::default());
        assert_eq!(shown["good"], waited(5, None));
    }

    /// The waits so far of the runs in progress, as a run list gives them.
    fn list_in_progress(conn: &Connection) -> HashMap<String, RunWaitsSoFar> {
        let filter = WorkflowRunListFilter {
            statuses: &[],
            repo_id: None,
            worktree_id: None,
            ticket: None,
            min_percentile: None,
            include_inactive: false,
            include_dry_run: false,
            top_level_only: false,
            limit: 100,
            offset: 0,
            exclude_dismissed: false,
        };
        list_workflow_runs_page(conn, &filter)
            .unwrap()
            .into_iter()
            .map(|run| (run.id.clone(), run.waits_so_far.clone()))
            .collect()
    }

    #[test]
    fn the_waits_of_several_runs_are_loaded_together() {
        let conn = setup_db();
        for id in ["live", "never", "bad"] {
            run_in_progress(&conn, id, 0, None);
        }
        ended_run(&conn, "past", 0, 60, None);
        let spans = |waits: &[(i64, i64)]| -> Vec<Interval> {
            let time = |min| WorkflowRun::parse_stored_time(&at(min)).unwrap();
            waits
                .iter()
                .map(|(from, to)| Interval::new(time(*from), time(*to)))
                .collect()
        };
        gate(&conn, "past", "human_approval", 5, Some(10));
        wait(&conn, "live", "external", 20, None);
        wait_since(&conn, "bad", "pool", "soon", None);

        let now = WorkflowRun::parse_stored_time(&at(90)).unwrap();
        let waits = load_run_waits(&conn, &["past", "live", "never", "bad"], now).unwrap();
        assert_eq!(waits.len(), 2, "{waits:?}");
        assert_eq!(waits["past"], spans(&[(5, 10)]));
        assert_eq!(waits["live"], spans(&[(20, 90)]), "open until now");
        assert!(load_run_waits(&conn, &[], now).unwrap().is_empty());
    }

    #[test]
    fn only_a_runs_own_external_wait_is_tagged_with_its_step() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        ended_run(&conn, "child", 30, 50, Some("r"));
        let step_wait = |run: &str, kind: &str, step: Option<&str>, from: i64, to: i64| {
            conn.execute(
                "INSERT INTO workflow_run_waits \
                 (id, run_id, step_id, kind, detail, started_at, ended_at) \
                 VALUES (?1, ?2, ?3, ?4, 'agent', ?5, ?6)",
                params![crate::new_id(), run, step, kind, at(from), at(to)],
            )
            .unwrap();
        };
        step_wait("r", "external", Some("s1"), 5, 15);
        step_wait("r", "pool", Some("s1"), 1, 2);
        step_wait("r", "external", None, 20, 25);
        step_wait("child", "external", Some("c1"), 35, 40);

        let now = WorkflowRun::parse_stored_time(&at(90)).unwrap();
        let mut waits = load_run_waits_by_step(&conn, &["r"], now).unwrap()["r"].clone();
        waits.sort_by_key(|(wait, _)| wait.start);
        let time = |min| WorkflowRun::parse_stored_time(&at(min)).unwrap();
        let tags: Vec<(i64, Option<&str>)> = waits
            .iter()
            .map(|(wait, step)| ((wait.start - time(0)).num_minutes(), step.as_deref()))
            .collect();
        assert_eq!(
            tags,
            [(1, None), (5, Some("s1")), (20, None), (35, None)],
            "the pool wait, the untagged wait and the child's wait are no step's own"
        );
        let plain = load_run_waits(&conn, &["r"], now).unwrap();
        assert_eq!(plain["r"].len(), 4, "the same waits without the tags");
    }

    thread_local! {
        static STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn listing_more_runs_in_progress_takes_no_more_queries() {
        let statements = [2, 30].map(|n| {
            let mut conn = setup_db();
            for i in 0..n {
                let (run, child) = (format!("r{i}"), format!("c{i}"));
                run_in_progress(&conn, &run, 0, None);
                run_in_progress(&conn, &child, 1, Some(&run));
                gate(&conn, &child, "human_approval", 10, Some(11 + i));
                gate(&conn, &child, "human_approval", 50 + i, None);
            }
            STATEMENTS.set(0);
            conn.trace(Some(|_| STATEMENTS.set(STATEMENTS.get() + 1)));
            let shown = list_in_progress(&conn);
            conn.trace(None);
            assert_eq!(shown.len() as i64, 2 * n);
            for i in 0..n {
                let want = waited(1 + i, Some(50 + i));
                assert_eq!(shown[&format!("r{i}")], want, "r{i}");
                assert_eq!(shown[&format!("c{i}")], want, "c{i}");
            }
            STATEMENTS.get()
        });
        assert_eq!(statements, [2, 2], "the list and the waits");
    }

    /// The waits are read on every poll of a run list, so they must not read whole tables.
    #[test]
    fn the_waits_are_read_through_indexes() {
        let conn = setup_db();
        let sql = format!("EXPLAIN QUERY PLAN {}", waits_sql(WaitSources::All));
        let plan: Vec<String> =
            query_collect(&conn, &sql, named_params! { ":runs": "[]" }, |r| r.get(3)).unwrap();
        for index in [
            "idx_workflow_run_steps_run",
            "idx_workflow_run_waits_run",
            "idx_conductor_usage_waits_run",
        ] {
            assert!(plan.iter().any(|l| l.contains(index)), "{index}: {plan:?}");
        }
        for table in ["r", "s", "w", "u"] {
            let scan = format!("SCAN {table}");
            let scanned = |l: &String| *l == scan || l.starts_with(&format!("{scan} "));
            assert!(!plan.iter().any(scanned), "{scan}: {plan:?}");
        }
    }

    // ── Cost ────────────────────────────────────────────────────────

    #[test]
    fn cost_includes_child_runs_and_is_null_when_none_was_recorded() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        ended_run(&conn, "c", 10, 20, Some("r"));
        assert_eq!(recorded(&conn, "r").total_cost_usd, None);
        add_cost(&conn, "r", 1.5);
        add_cost(&conn, "c", 0.25);
        // Recording the child brings its parent, which has ended, up to date.
        assert_eq!(recorded(&conn, "c").total_cost_usd, Some(0.25));
        assert_eq!(figures(&conn, "r").total_cost_usd, Some(1.75));
    }

    // ── Percentiles ─────────────────────────────────────────────────

    /// `n` recorded runs that took 1, 2, … `n` minutes and cost as many dollars.
    fn comparison_runs(conn: &Connection, n: i64) {
        for i in 1..=n {
            comparison_run(conn, i);
        }
    }

    fn comparison_run(conn: &Connection, i: i64) {
        let id = format!("cmp{i}");
        ended_run(conn, &id, i, 2 * i, None);
        add_cost(conn, &id, i as f64);
        record(conn, &id).unwrap();
    }

    /// A run a day after the comparison runs that took `minutes` and cost `minutes` dollars.
    fn run_of(conn: &Connection, id: &str, minutes: i64) {
        ended_run(conn, id, DAY, DAY + minutes, None);
        add_cost(conn, id, minutes as f64);
    }

    fn percentiles(f: &RunFigures) -> (Option<f64>, Option<f64>) {
        (f.cost_percentile, f.duration_percentile)
    }

    #[test]
    fn nineteen_comparison_runs_give_no_percentile_and_twenty_do() {
        let conn = setup_db();
        comparison_runs(&conn, 19);
        run_of(&conn, "r", 11);
        assert_eq!(percentiles(&recorded(&conn, "r")), (None, None));
        comparison_run(&conn, 20);
        // Ten of twenty are lower, and the one that ties counts half: 52.5, rounded.
        assert_eq!(percentiles(&recorded(&conn, "r")), (Some(53.0), Some(53.0)));
    }

    #[test]
    fn the_top_run_gets_100_and_the_bottom_run_0() {
        let conn = setup_db();
        comparison_runs(&conn, 20);
        run_of(&conn, "top", 500);
        assert_eq!(
            percentiles(&recorded(&conn, "top")),
            (Some(100.0), Some(100.0))
        );
        ended_run(&conn, "bottom", DAY, DAY, None);
        add_cost(&conn, "bottom", 0.0);
        assert_eq!(
            percentiles(&recorded(&conn, "bottom")),
            (Some(0.0), Some(0.0))
        );
    }

    #[test]
    fn each_measure_needs_its_own_twenty_runs() {
        let conn = setup_db();
        comparison_runs(&conn, 20);
        set(&conn, "cmp1", "tree_cost_usd = NULL");
        run_of(&conn, "r", 500);
        assert_eq!(percentiles(&recorded(&conn, "r")), (None, Some(100.0)));
        // A run with no cost has no cost percentile.
        // It starts before `r`, so only the twenty count.
        ended_run(&conn, "free", DAY - 1, DAY + 499, None);
        set(&conn, "cmp1", "tree_cost_usd = 1.0");
        assert_eq!(percentiles(&recorded(&conn, "free")), (None, Some(100.0)));
    }

    #[test]
    fn only_finished_runs_of_the_same_workflow_kind_and_month_are_compared() {
        for left_out in [
            "workflow_name = 'other'",
            "parent_workflow_run_id = 'cmp2'",
            "status = 'cancelled'",
            "status = 'running'",
            "dry_run = 1",
            // 30 days and a minute before the run, and a minute after it.
            "started_at = 'OLD'",
            "started_at = 'NEW'",
            // Resumed and ended again, but not recorded since.
            "ended_at = '2027-01-01T00:00:00Z'",
        ] {
            let conn = setup_db();
            comparison_runs(&conn, 20);
            run_of(&conn, "r", 500);
            assert!(recorded(&conn, "r").cost_percentile.is_some());
            let assignment = left_out
                .replace("OLD", &at(DAY - 30 * DAY - 1))
                .replace("NEW", &at(DAY + 1));
            set(&conn, "cmp1", &assignment);
            assert_eq!(
                percentiles(&recorded(&conn, "r")),
                (None, None),
                "{left_out}"
            );
        }
        // Exactly 30 days before still counts.
        let conn = setup_db();
        comparison_runs(&conn, 20);
        run_of(&conn, "r", 500);
        let oldest = at(DAY - 30 * DAY);
        set(&conn, "cmp1", &format!("started_at = '{oldest}'"));
        assert!(recorded(&conn, "r").cost_percentile.is_some());
    }

    #[test]
    fn child_runs_are_compared_with_child_runs() {
        let conn = setup_db();
        comparison_runs(&conn, 20);
        ended_run(&conn, "parent", 0, 1, None);
        set(&conn, "parent", "workflow_name = 'other'");
        run_of(&conn, "r", 500);
        set(&conn, "r", "parent_workflow_run_id = 'parent'");
        assert_eq!(percentiles(&recorded(&conn, "r")), (None, None));
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'parent' WHERE id LIKE 'cmp%'",
            [],
        )
        .unwrap();
        assert_eq!(
            percentiles(&recorded(&conn, "r")),
            (Some(100.0), Some(100.0))
        );
    }

    #[test]
    fn cancelled_and_dry_runs_have_no_percentiles() {
        for change in ["status = 'cancelled'", "dry_run = 1"] {
            let conn = setup_db();
            comparison_runs(&conn, 20);
            run_of(&conn, "r", 500);
            set(&conn, "r", change);
            let f = recorded(&conn, "r");
            assert_eq!(percentiles(&f), (None, None), "{change}");
            assert_eq!(f.total_cost_usd, Some(500.0), "{change}");
            assert_eq!(f.active_duration_ms, Some(500 * 60_000), "{change}");
        }
    }

    /// The ranking must not read the table: each row's figures sit behind its definition.
    #[test]
    fn the_ranking_reads_only_the_index() {
        let conn = setup_db();
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT tree_cost_usd, active_duration_ms \
             FROM workflow_runs WHERE workflow_name = 'wf' AND started_at >= '2026' \
               AND started_at < '2027' AND (parent_workflow_run_id IS NULL) = 1 \
               AND status IN ('completed') AND dry_run = 0 AND id != 'r' \
               AND {}",
            current_figures_sql()
        );
        let plan: Vec<String> = query_collect(&conn, &sql, [], |r| r.get(3)).unwrap();
        assert!(
            plan.iter()
                .any(|l| l.contains("COVERING INDEX idx_workflow_runs_figures")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_ranked_statuses_match_their_sql_list() {
        let listed = RANKED_RUN_STATUSES.map(|s| format!("'{s}'")).join(", ");
        assert_eq!(listed, RANKED_RUN_STATUSES_SQL);
    }

    /// Whether [`current_figures_sql`] holds for `id`, checked against what its row shows.
    fn is_current(conn: &Connection, id: &str) -> bool {
        let current: bool = conn
            .query_row(
                &format!(
                    "SELECT {} FROM workflow_runs WHERE id = ?1",
                    current_figures_sql()
                ),
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(current, figures(conn, id) != RunFigures::default(), "{id}");
        current
    }

    #[test]
    fn the_sql_and_the_row_agree_on_which_figures_are_current() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 60, None);
        add_cost(&conn, "r", 1.0);
        assert!(!is_current(&conn, "r"), "never recorded");
        record(&conn, "r").unwrap();
        assert!(is_current(&conn, "r"));
        // Resumed, ended again and not recorded since.
        set(&conn, "r", &format!("ended_at = '{}'", at(90)));
        assert!(!is_current(&conn, "r"), "ended again");
        record(&conn, "r").unwrap();
        assert!(is_current(&conn, "r"));
        set(&conn, "r", "status = 'running'");
        assert!(!is_current(&conn, "r"), "running");
        set(
            &conn,
            "r",
            "status = 'failed', ended_at = NULL, figures_ended_at = NULL",
        );
        assert!(!is_current(&conn, "r"), "no end");
    }

    // ── Lifecycle ───────────────────────────────────────────────────

    /// The fixed time the lifecycle tests run at.
    fn now() -> DateTime<Utc> {
        crate::test_helpers::t0()
    }

    /// [`crate::workflow::update_workflow_status`] at [`now`].
    fn update_workflow_status(
        conn: &Connection,
        id: &str,
        status: WorkflowRunStatus,
        summary: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        crate::workflow::update_workflow_status_at(conn, id, status, summary, error, now())
    }

    /// [`crate::workflow::mark_run_resuming`] at [`now`].
    fn mark_run_resuming(conn: &Connection, id: &str) -> Result<()> {
        crate::workflow::manager::lifecycle::mark_run_resuming_at(conn, id, now())
    }

    /// [`record_missing`] at [`now`].
    fn record_missing(conn: &Connection) -> Result<usize> {
        record_missing_at(conn, now())
    }

    /// A run of `wf` that started `minutes` ago and is still running.
    fn running_run(conn: &Connection, id: &str, minutes: i64) {
        insert_test_wf_run(conn, id, "wf", "running", None);
        conn.execute(
            "UPDATE workflow_runs SET started_at = ?2, parent_run_id = 'agent-' || id \
             WHERE id = ?1",
            params![id, (now() - Duration::minutes(minutes)).to_rfc3339()],
        )
        .unwrap();
        add_cost(conn, id, 2.0);
    }

    #[test]
    fn a_resumed_run_hides_its_figures_until_it_ends_again() {
        let conn = setup_db();
        running_run(&conn, "r", 60);
        update_workflow_status(&conn, "r", WorkflowRunStatus::Failed, None, Some("boom")).unwrap();
        let first = figures(&conn, "r");
        assert_eq!(first.total_cost_usd, Some(2.0));
        assert_eq!(first.active_duration_ms, Some(60 * 60_000));

        mark_run_resuming(&conn, "r").unwrap();
        assert_eq!(figures(&conn, "r"), RunFigures::default());

        add_cost(&conn, "r", 1.0);
        update_workflow_status(&conn, "r", WorkflowRunStatus::Completed, None, None).unwrap();
        assert_eq!(figures(&conn, "r").total_cost_usd, Some(3.0));
    }

    #[test]
    fn a_resume_closes_the_open_waits() {
        let conn = setup_db();
        running_run(&conn, "r", 60);
        let since = |min| (now() - Duration::minutes(min)).to_rfc3339();
        wait_since(&conn, "r", "pool", &since(50), None);
        open_usage_wait(&conn, "r", &since(40)).unwrap();
        // A second open pause is the same one.
        open_usage_wait(&conn, "r", &since(10)).unwrap();
        // The engine died, so the run never ended and has no gap.
        mark_run_resuming(&conn, "r").unwrap();
        assert_eq!(rows_and_open(&conn, "workflow_run_waits"), (1, 0));
        assert_eq!(rows_and_open(&conn, "conductor_usage_waits"), (1, 0));
        update_workflow_status(&conn, "r", WorkflowRunStatus::Completed, None, None).unwrap();
        assert_eq!(figures(&conn, "r").active_duration_ms, Some(10 * 60_000));
    }

    /// How many rows a table of waits has, and how many of them are open.
    fn rows_and_open(conn: &Connection, table: &str) -> (i64, i64) {
        let sql = format!("SELECT COUNT(*), TOTAL(ended_at IS NULL) FROM {table}");
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get::<_, f64>(1)? as i64)))
            .unwrap()
    }

    #[test]
    fn a_resume_records_the_gap_since_the_run_ended() {
        for ended in [WorkflowRunStatus::Failed, WorkflowRunStatus::Stopped] {
            let conn = setup_db();
            running_run(&conn, "r", 60);
            update_workflow_status(&conn, "r", ended.clone(), None, None).unwrap();
            let ended_at = (now() - Duration::minutes(45)).to_rfc3339();
            set(&conn, "r", &format!("ended_at = '{ended_at}'"));
            mark_run_resuming(&conn, "r").unwrap();
            // Resuming a run that is running again records nothing more.
            mark_run_resuming(&conn, "r").unwrap();

            let gaps: Vec<(String, String, String, bool)> = query_collect(
                &conn,
                "SELECT kind, detail, started_at, ended_at IS NOT NULL FROM workflow_run_waits",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
            let gap = ("stopped".to_string(), ended.to_string(), ended_at, true);
            assert_eq!(gaps, [gap], "{ended}");
            update_workflow_status(&conn, "r", WorkflowRunStatus::Completed, None, None).unwrap();
            let active = figures(&conn, "r").active_duration_ms.unwrap();
            assert_eq!(active, 15 * 60_000, "{ended}");
        }
    }

    /// A run that conductor cancels while it is suspended has no engine that would end its wait.
    #[test]
    fn a_status_write_ends_the_wait_for_a_pool_place() {
        let conn = setup_db();
        running_run(&conn, "r", 60);
        let since = (now() - Duration::minutes(50)).to_rfc3339();
        wait_since(&conn, "r", "pool", &since, None);
        update_workflow_status(&conn, "r", WorkflowRunStatus::Cancelled, None, None).unwrap();
        assert_eq!(rows_and_open(&conn, "workflow_run_waits"), (1, 0));
        let active = figures(&conn, "r").active_duration_ms.unwrap();
        assert_eq!(active, 10 * 60_000);
    }

    #[test]
    fn a_run_that_could_not_be_ranked_is_recorded_again() {
        let conn = setup_db();
        running_run(&conn, "r", 30);
        let ended = now().to_rfc3339();
        set(
            &conn,
            "r",
            &format!("status = 'failed', ended_at = '{ended}'"),
        );
        // The first store of the figures succeeds and the one with the percentiles fails.
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_ranking BEFORE UPDATE ON workflow_runs \
             WHEN OLD.figures_ended_at IS NOT NULL AND NEW.figures_ended_at IS NOT NULL \
             BEGIN SELECT RAISE(ABORT, 'ranking failed'); END",
        )
        .unwrap();
        assert_eq!(record_missing(&conn).unwrap(), 1);
        assert_eq!(figures(&conn, "r"), RunFigures::default());

        conn.execute_batch("DROP TRIGGER fail_ranking").unwrap();
        assert_eq!(record_missing(&conn).unwrap(), 1);
        assert_eq!(figures(&conn, "r").total_cost_usd, Some(2.0));
        assert_eq!(record_missing(&conn).unwrap(), 0);
    }

    #[test]
    fn record_missing_picks_up_a_run_that_ended_unseen() {
        let conn = setup_db();
        running_run(&conn, "r", 30);
        running_run(&conn, "old", 30);
        running_run(&conn, "busy", 30);
        let ended = now().to_rfc3339();
        set(
            &conn,
            "r",
            &format!("status = 'failed', ended_at = '{ended}'"),
        );
        let long_ago = (now() - Duration::days(31)).to_rfc3339();
        set(
            &conn,
            "old",
            &format!("status = 'failed', ended_at = '{long_ago}'"),
        );
        assert_eq!(figures(&conn, "r"), RunFigures::default());

        assert_eq!(record_missing(&conn).unwrap(), 1);
        assert_eq!(figures(&conn, "r").total_cost_usd, Some(2.0));
        assert_eq!(figures(&conn, "old"), RunFigures::default());
        assert_eq!(record_missing(&conn).unwrap(), 0);

        // Also inside a caller's transaction.
        set(
            &conn,
            "busy",
            &format!("status = 'failed', ended_at = '{ended}'"),
        );
        let tx = conn.unchecked_transaction().unwrap();
        assert_eq!(record_missing(&tx).unwrap(), 1);
        tx.commit().unwrap();
        assert_eq!(figures(&conn, "busy").total_cost_usd, Some(2.0));
    }
}
