//! What a finished run cost and took, and how that ranks among the recent runs of its workflow
//! (#4009).
//!
//! The figures are computed when a run ends and stored on its `workflow_runs` row, with the
//! `ended_at` they were computed for. They are *current* only while the run has ended and
//! `figures_ended_at = ended_at` (see [`current_figures_sql`]): a run that was resumed shows none
//! until it ends again, and [`record_missing`] finds a run that ended without being recorded.
//!
//! Working time leaves out the waits for a person, a queue slot and a usage limit. Gate steps
//! give the first. The other two are in `workflow_run_waits`, see [`open_wait`].
//!
//! Migration 104 calls [`backfill`], so the queries here name their columns themselves and never
//! use `RUN_COLUMNS` or a row mapper, which a later migration can extend.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::constants::TERMINAL_RUN_STATUSES_SQL;
use super::helpers::person_gate_sql;
use super::run_stats::tree_cost;
use super::{WorkflowRun, WorkflowRunStatus};
use crate::db::{immediate, query_collect};
use crate::error::{ConductorError, Result};

/// Fewer comparison runs than this give no percentile.
const MIN_COMPARISON_RUNS: i64 = 20;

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

/// A wait that no step row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitKind {
    /// For a place in a pool: a free `[queue] max_concurrent` slot, or the merge lane.
    Slot,
    /// From the moment a usage limit ended the run until its resume.
    UsageLimit,
}

impl WaitKind {
    fn as_str(self) -> &'static str {
        match self {
            WaitKind::Slot => "slot",
            WaitKind::UsageLimit => "usage_limit",
        }
    }
}

/// Record that `run_id` waits since `started_at`. A wait of that kind that is still open stays.
pub(crate) fn open_wait(
    conn: &Connection,
    run_id: &str,
    kind: WaitKind,
    started_at: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO workflow_run_waits (id, workflow_run_id, kind, started_at) \
         VALUES (:id, :run, :kind, :started_at)",
        named_params! {
            ":id": crate::new_id(),
            ":run": run_id,
            ":kind": kind.as_str(),
            ":started_at": started_at,
        },
    )?;
    Ok(())
}

/// End the open waits of `run_id`, of one `kind` or of all.
pub(crate) fn close_waits(
    conn: &Connection,
    run_id: &str,
    kind: Option<WaitKind>,
    now: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "UPDATE workflow_run_waits SET ended_at = :now \
         WHERE workflow_run_id = :run AND ended_at IS NULL AND (:kind IS NULL OR kind = :kind)",
        named_params! {
            ":now": now.to_rfc3339(),
            ":run": run_id,
            ":kind": kind.map(WaitKind::as_str),
        },
    )?;
    Ok(())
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
        let measures = measure(conn, &run)?;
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
    let ids: Vec<String> = query_collect(
        conn,
        &format!(
            "SELECT id FROM workflow_runs \
             WHERE status IN ({TERMINAL_RUN_STATUSES_SQL}) AND ended_at IS NOT NULL \
               AND NOT {current} \
               AND datetime(ended_at) >= datetime('now', '-{WINDOW_DAYS} days')",
            current = current_figures_sql()
        ),
        [],
        |r| r.get(0),
    )?;
    if ids.is_empty() {
        return Ok(0);
    }
    // One transaction, so that no run is left with its cost but without its percentiles. The
    // caller may have one open already.
    let tx = conn.is_autocommit().then(|| immediate(conn)).transpose()?;
    record_all(conn, &ids, |_| true);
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
/// or a usage limit.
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
    record_all(conn, &with_comparison_runs, |id| targets.contains(id));
    Ok(())
}

/// Store the cost and working time of every run in `ids` first, then the percentiles of those
/// `is_target` names, so runs recorded together are compared with each other. A run that can't be
/// ranked is left without current figures, so that [`record_missing`] tries it again.
fn record_all(conn: &Connection, ids: &[String], is_target: impl Fn(&str) -> bool) {
    let skip = |id: &str, e: ConductorError| {
        tracing::warn!("run {id}: cost and working time not recorded: {e}")
    };
    let measure_one = |id: &str| -> Result<Option<(EndedRun, Measures)>> {
        let Some(run) = load_ended(conn, id)? else {
            return Ok(None);
        };
        let measures = measure(conn, &run)?;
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

fn measure(conn: &Connection, run: &EndedRun) -> Result<Measures> {
    Ok(Measures {
        cost_usd: tree_cost(conn, &run.id)?,
        active_ms: active_ms(conn, run)?,
    })
}

/// Store the figures, unless the run was resumed since it was read.
fn store(conn: &Connection, run: &EndedRun, m: Measures, p: Percentiles) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE workflow_runs SET tree_cost_usd = :cost, active_duration_ms = :active, \
                 cost_percentile = :cost_percentile, \
                 duration_percentile = :duration_percentile, figures_ended_at = ended_at \
             WHERE id = :id AND ended_at = :ended_at \
               AND status IN ({TERMINAL_RUN_STATUSES_SQL})"
        ),
        named_params! {
            ":cost": m.cost_usd,
            ":active": m.active_ms,
            ":cost_percentile": p.cost,
            ":duration_percentile": p.duration,
            ":id": run.id,
            ":ended_at": run.ended_at,
        },
    )?;
    Ok(())
}

/// The run's wall time less the time it waited: at a gate for a person, or for a slot, in the run
/// or any run below it, and for a usage limit, which can also have paused a run above it. `None`
/// when a time can't be read.
fn active_ms(conn: &Connection, run: &EndedRun) -> Result<Option<i64>> {
    let parse = |stored: &str| {
        let time = WorkflowRun::parse_stored_time(stored);
        if time.is_none() {
            tracing::warn!(
                "run {}: unreadable time '{stored}': no working time",
                run.id
            );
        }
        time
    };
    let (Some(start), Some(end)) = (parse(&run.started_at), parse(&run.ended_at)) else {
        return Ok(None);
    };
    // A wait that is still open ends with the run it belongs to. A run above this one that a
    // usage limit paused ended when its wait began, so that wait is cut at this run's end.
    let sql = format!(
        "WITH RECURSIVE tree(id) AS (
           SELECT :run
           UNION
           SELECT r.id FROM workflow_runs r JOIN tree ON r.parent_workflow_run_id = tree.id
         ),
         up(id) AS (
           SELECT parent_workflow_run_id FROM workflow_runs
           WHERE id = :run AND parent_workflow_run_id IS NOT NULL
           UNION
           SELECT r.parent_workflow_run_id FROM workflow_runs r JOIN up ON r.id = up.id
           WHERE r.parent_workflow_run_id IS NOT NULL
         )
         SELECT s.started_at, COALESCE(s.ended_at, r.ended_at)
           FROM workflow_run_steps s JOIN workflow_runs r ON r.id = s.workflow_run_id
           WHERE r.id IN (SELECT id FROM tree) AND s.started_at IS NOT NULL AND {person_gate}
         UNION ALL
         SELECT w.started_at, COALESCE(w.ended_at, r.ended_at)
           FROM workflow_run_waits w JOIN workflow_runs r ON r.id = w.workflow_run_id
           WHERE r.id IN (SELECT id FROM tree)
         UNION ALL
         SELECT w.started_at, w.ended_at FROM workflow_run_waits w
           WHERE w.workflow_run_id IN (SELECT id FROM up) AND w.kind = 'usage_limit'",
        person_gate = person_gate_sql("s"),
    );
    let stored: Vec<(String, Option<String>)> =
        query_collect(conn, &sql, named_params! { ":run": run.id }, |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let mut waits = Vec::with_capacity(stored.len());
    for (from, to) in &stored {
        let to = to.as_deref().map_or(Some(end), parse);
        let (Some(from), Some(to)) = (parse(from), to) else {
            return Ok(None);
        };
        waits.push((from, to));
    }
    let active = (end - start) - time_covered(waits, start, end);
    Ok(Some(active.num_milliseconds().max(0)))
}

/// How much of `start..end` the intervals cover. Time in several of them counts once.
pub(crate) fn time_covered(
    mut intervals: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Duration {
    intervals.sort();
    let mut covered = Duration::zero();
    let mut counted_to = start;
    for (from, to) in intervals {
        let (from, to) = (from.max(counted_to), to.min(end));
        if from < to {
            covered += to - from;
            counted_to = to;
        }
    }
    covered
}

/// The share of comparison runs below this one on each measure, 0 to 100. The comparison runs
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
    let (costs, cheaper, durations, shorter) = conn.query_row(
        &format!(
            "SELECT COUNT(tree_cost_usd), SUM(tree_cost_usd < :cost), \
                    COUNT(active_duration_ms), SUM(active_duration_ms < :active) \
             FROM workflow_runs \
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
            ":cost": m.cost_usd,
            ":active": m.active_ms,
            ":workflow": run.workflow_name,
            ":from_day": day(start - Duration::days(WINDOW_DAYS + 1)),
            ":until_day": day(start + Duration::days(2)),
            ":started_at": run.started_at,
            ":is_root": run.is_root,
            ":id": run.id,
        },
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        },
    )?;
    // `lower` is NULL when this run has no value to compare.
    let percentile = |runs: i64, lower: Option<i64>| {
        lower
            .filter(|_| runs >= MIN_COMPARISON_RUNS)
            .map(|lower| 100.0 * lower as f64 / runs as f64)
    };
    Ok(Percentiles {
        cost: percentile(costs, cheaper),
        duration: percentile(durations, shorter),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};
    use crate::workflow::types::RunFigures;
    use crate::workflow::{
        get_workflow_run, mark_run_resuming, update_workflow_status, WorkflowRunStatus,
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

    fn wait(conn: &Connection, run: &str, kind: WaitKind, from: i64, to: Option<i64>) {
        open_wait(conn, run, kind, &at(from)).unwrap();
        if let Some(to) = to {
            let to = WorkflowRun::parse_stored_time(&at(to)).unwrap();
            close_waits(conn, run, Some(kind), to).unwrap();
        }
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
        wait(&conn, "r", WaitKind::Slot, 45, Some(60));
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
        wait(&conn, "r", WaitKind::Slot, 10, Some(40));
        assert_eq!(active_minutes(&conn, "r"), 30);
    }

    #[test]
    fn a_usage_pause_comes_out_of_the_run_and_its_child() {
        let conn = setup_db();
        ended_run(&conn, "r", 0, 300, None);
        ended_run(&conn, "c", 10, 290, Some("r"));
        wait(&conn, "r", WaitKind::UsageLimit, 20, Some(260));
        assert_eq!(active_minutes(&conn, "r"), 60);
        assert_eq!(active_minutes(&conn, "c"), 40);
        // Another child's slot wait is not this child's.
        ended_run(&conn, "d", 265, 295, Some("r"));
        wait(&conn, "d", WaitKind::Slot, 270, Some(280));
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
        // Ten of twenty are lower. The one that ties isn't.
        assert_eq!(percentiles(&recorded(&conn, "r")), (Some(50.0), Some(50.0)));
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
            "EXPLAIN QUERY PLAN SELECT COUNT(tree_cost_usd), SUM(active_duration_ms < 1) \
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

    /// A run of `wf` that started `minutes` ago and is still running.
    fn running_run(conn: &Connection, id: &str, minutes: i64) {
        insert_test_wf_run(conn, id, "wf", "running", None);
        conn.execute(
            "UPDATE workflow_runs SET started_at = ?2, parent_run_id = 'agent-' || id \
             WHERE id = ?1",
            params![id, (Utc::now() - Duration::minutes(minutes)).to_rfc3339()],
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
        assert_eq!(first.active_duration_ms.unwrap() / 60_000, 60);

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
        let since = |min| (Utc::now() - Duration::minutes(min)).to_rfc3339();
        open_wait(&conn, "r", WaitKind::Slot, &since(50)).unwrap();
        open_wait(&conn, "r", WaitKind::UsageLimit, &since(40)).unwrap();
        // A second open wait of the same kind is the same wait.
        open_wait(&conn, "r", WaitKind::Slot, &since(10)).unwrap();
        update_workflow_status(&conn, "r", WorkflowRunStatus::Failed, None, None).unwrap();
        mark_run_resuming(&conn, "r").unwrap();
        let (rows, open): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(ended_at IS NULL) FROM workflow_run_waits",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rows, open), (2, 0));
        update_workflow_status(&conn, "r", WorkflowRunStatus::Completed, None, None).unwrap();
        assert_eq!(figures(&conn, "r").active_duration_ms.unwrap() / 60_000, 10);
    }

    #[test]
    fn a_run_that_could_not_be_ranked_is_recorded_again() {
        let conn = setup_db();
        running_run(&conn, "r", 30);
        let ended = Utc::now().to_rfc3339();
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
        let ended = Utc::now().to_rfc3339();
        set(
            &conn,
            "r",
            &format!("status = 'failed', ended_at = '{ended}'"),
        );
        let long_ago = (Utc::now() - Duration::days(31)).to_rfc3339();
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
