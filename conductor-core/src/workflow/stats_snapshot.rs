//! Prints the figures that come from run history, and how long they take to read, from a copy of
//! a real database (#4132). Run it before and after a change to those figures and compare:
//!
//! ```bash
//! sqlite3 ~/.conductor/conductor.db ".backup '/tmp/stats.db'"
//! CONDUCTOR_STATS_DB=/tmp/stats.db cargo test --release -p conductor-core --lib \
//!     stats_snapshot -- --ignored --nocapture > after.txt
//! ```
//!
//! For the numbers before, copy this file to the older checkout, declare it in `workflow/mod.rs`
//! as here and, where `estimate_run` takes no waits, leave them out of [`estimate`] and its imports.
//! Everything else is there too. Give each checkout a copy of its own: opening one migrates it.
//!
//! The lines that start with `timing` differ in every run. The others don't, except that a time
//! left can round differently, because the estimate reads the clock.

use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};

use super::estimation::extract_llm_estimate_ms;
use super::step_delay::StepDelays;
use super::{
    get_steps_for_runs, get_workflow_run, load_run_waits, load_workflow_history, run_figures,
    Interval, RunEstimate, StepDelay, StepLimits, WorkflowHistory, WorkflowRun, WorkflowRunStep,
    WorkflowStepStatus,
};
use crate::config::{Config, QueueConfig};
use crate::db::query_collect;

const DB_VAR: &str = "CONDUCTOR_STATS_DB";

/// The newest completed runs of each workflow that are looked at.
const RUNS_PER_WORKFLOW: i64 = 5;

const TIMING_ROUNDS: u32 = 10;

struct PastRun {
    id: String,
    repo: Option<String>,
    workflow: String,
    started: DateTime<Utc>,
    steps: Vec<WorkflowRunStep>,
}

/// The time left in `run` with only `steps` recorded, all of whose times are moved by `shift`.
fn estimate(
    conn: &Connection,
    history: &WorkflowHistory,
    run: &PastRun,
    steps: &[WorkflowRunStep],
    shift: Duration,
) -> RunEstimate {
    let waits: Vec<Interval> = load_run_waits(conn, &[&run.id], Utc::now())
        .unwrap()
        .remove(&run.id)
        .unwrap_or_default()
        .into_iter()
        .map(|wait| Interval::new(wait.start + shift, wait.end + shift))
        .collect();
    let started_at = (run.started + shift).to_rfc3339();
    history.estimate_run(steps, extract_llm_estimate_ms(steps), &started_at, &waits)
}

fn time(stored: Option<&str>) -> Option<DateTime<Utc>> {
    WorkflowRun::parse_stored_time(stored?)
}

fn minutes(ms: i64) -> String {
    format!("{:.1}", ms as f64 / 60_000.0)
}

/// The copy that [`DB_VAR`] names. Refuses the real database, because opening one migrates it.
fn database_copy() -> PathBuf {
    let path = std::env::var_os(DB_VAR).unwrap_or_else(|| panic!("set {DB_VAR} to a copy"));
    let path = Path::new(&path)
        .canonicalize()
        .unwrap_or_else(|e| panic!("{DB_VAR}: {e}"));
    let default = dirs::home_dir().map(|home| home.join(".conductor").join("conductor.db"));
    for real in default.into_iter().chain([crate::config::db_path()]) {
        let is_real = real.canonicalize().is_ok_and(|real| real == path);
        assert!(!is_real, "{DB_VAR} is the real database: give a copy");
    }
    path
}

fn past_runs(conn: &Connection) -> Vec<PastRun> {
    let rows: Vec<(String, Option<String>, String, String)> = query_collect(
        conn,
        "SELECT id, repo_id, workflow_name, started_at FROM ( \
           SELECT id, repo_id, workflow_name, started_at, ended_at, ROW_NUMBER() OVER ( \
             PARTITION BY repo_id, workflow_name ORDER BY datetime(ended_at) DESC, id) AS n \
           FROM workflow_runs \
           WHERE status = 'completed' AND dry_run = 0 AND ended_at IS NOT NULL) \
         WHERE n <= ?1 ORDER BY repo_id, workflow_name, n",
        [RUNS_PER_WORKFLOW],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap();
    rows.into_iter()
        .filter_map(|(id, repo, workflow, started)| {
            let steps = get_steps_for_runs(conn, &[&id]).unwrap().remove(&id);
            Some(PastRun {
                started: time(Some(&started))?,
                steps: steps.unwrap_or_default(),
                id,
                repo,
                workflow,
            })
        })
        .collect()
}

/// The steps of `run` as they were at `at`, with their times moved by `shift`.
fn steps_at(run: &PastRun, at: DateTime<Utc>, shift: Duration) -> Vec<WorkflowRunStep> {
    let mut steps = Vec::new();
    for step in &run.steps {
        let Some(started) = time(step.started_at.as_deref()).filter(|t| *t <= at) else {
            continue;
        };
        let mut step = step.clone();
        step.started_at = Some((started + shift).to_rfc3339());
        match time(step.ended_at.as_deref()).filter(|t| *t <= at) {
            Some(ended) => step.ended_at = Some((ended + shift).to_rfc3339()),
            None => {
                step.status = WorkflowStepStatus::Running;
                step.ended_at = None;
                step.structured_output = None;
            }
        }
        steps.push(step);
    }
    steps
}

/// The delay that `step` of `run` would have been reported with at `now`, had it still been
/// running then.
fn delay_at(
    conn: &Connection,
    run: &PastRun,
    step: &WorkflowRunStep,
    config: &QueueConfig,
    limits: &mut StepLimits,
    now: DateTime<Utc>,
) -> Option<StepDelay> {
    // Dropped without a commit, so it is rolled back.
    let tx = conn.unchecked_transaction().unwrap();
    for (table, id) in [("workflow_runs", &run.id), ("workflow_run_steps", &step.id)] {
        let sql = format!("UPDATE {table} SET status = 'running' WHERE id = ?1");
        tx.execute(&sql, params![id]).unwrap();
    }
    StepDelays::new(config, limits)
        .of_run(&tx, &run.id, now, None)
        .unwrap()
        .into_iter()
        .find(|delay| delay.step_id == step.id)
}

fn print_usual_times_and_time_left(conn: &Connection, runs: &[PastRun]) {
    for of_workflow in runs.chunk_by(|a, b| (&a.repo, &a.workflow) == (&b.repo, &b.workflow)) {
        let workflow = &of_workflow[0].workflow;
        let history =
            load_workflow_history(conn, of_workflow[0].repo.as_deref(), workflow).unwrap();
        let mut usual: Vec<_> = history.step_estimates().iter().collect();
        usual.sort_by_key(|(name, _)| *name);
        for (name, e) in usual {
            println!(
                "usual {workflow}/{name}: {} ms ({}..{}) {:?}",
                e.point_ms, e.low_ms, e.high_ms, e.confidence
            );
        }
        for run in of_workflow {
            for step in &run.steps {
                let times = time(step.started_at.as_deref()).zip(time(step.ended_at.as_deref()));
                let Some((started, ended)) = times else {
                    continue;
                };
                let halfway = started + (ended - started) / 2;
                let shift = Utc::now() - halfway;
                let steps = steps_at(run, halfway, shift);
                let est = estimate(conn, &history, run, &steps, shift);
                let whole = est.whole_run.map(|e| minutes(e.point_ms));
                let left = est.remaining.map(|e| {
                    let (low, high) = (e.low_remaining_ms, e.high_remaining_ms);
                    let (point, low, high) = (minutes(e.remaining_ms), minutes(low), minutes(high));
                    format!("{point} ({low}..{high}) {:?}", e.confidence)
                });
                println!(
                    "left {workflow} {} halfway {}#{}: {} of {} min",
                    run.id,
                    step.step_name,
                    step.iteration,
                    left.as_deref().unwrap_or("-"),
                    whole.as_deref().unwrap_or("-")
                );
            }
        }
    }
}

/// Ranks every run again, as if it had just ended.
fn print_ranks(conn: &Connection, runs: &[PastRun]) {
    for run in runs {
        let tx = conn.unchecked_transaction().unwrap();
        run_figures::record(&tx, &run.id).unwrap();
        let figures = get_workflow_run(&tx, &run.id).unwrap().unwrap().figures;
        println!(
            "rank {} {}: cost {:?}, duration {:?}, active {:?} ms",
            run.workflow,
            run.id,
            figures.cost_percentile,
            figures.duration_percentile,
            figures.active_duration_ms
        );
    }
}

fn print_limits_and_slow_steps(conn: &Connection, runs: &[PastRun]) {
    // So long after the runs that every step is past its limit, which a delay then shows.
    let much_later = Utc::now() + Duration::days(3650);
    let all_history = QueueConfig {
        stall_window_days: 36_500,
        ..QueueConfig::default()
    };
    let mut limits = StepLimits::default();
    let mut limit_lines = std::collections::BTreeSet::new();
    let config = QueueConfig::default();
    for run in runs {
        for step in &run.steps {
            let delay = delay_at(conn, run, step, &all_history, &mut limits, much_later);
            if let Some(StepDelay { limit, .. }) = delay {
                limit_lines.insert(format!(
                    "limit {}/{} in {:?}: {} ms, p95 {:?}, {} samples, {:?}",
                    run.workflow,
                    step.step_name,
                    limit.repo.as_ref().map(|(slug, _)| slug),
                    limit.limit_ms,
                    limit.p95_ms,
                    limit.samples,
                    limit.source
                ));
            }
            let Some(ended) = time(step.ended_at.as_deref()) else {
                continue;
            };
            let fresh = &mut StepLimits::default();
            if let Some(delay) = delay_at(conn, run, step, &config, fresh, ended) {
                println!("slow {} {}: {}", run.workflow, run.id, delay.describe());
            }
        }
    }
    for line in limit_lines {
        println!("{line}");
    }
}

fn print_timing(what: &str, mut read: impl FnMut()) {
    // The first read fills SQLite's cache.
    read();
    let start = Instant::now();
    for _ in 0..TIMING_ROUNDS {
        read();
    }
    println!("timing {what}: {:?}", start.elapsed() / TIMING_ROUNDS);
}

#[test]
#[ignore = "needs a copy of a real database in CONDUCTOR_STATS_DB"]
fn stats_snapshot() {
    let conn = crate::db::open_database(&database_copy()).unwrap();
    let runs = past_runs(&conn);
    assert!(!runs.is_empty(), "the database has no completed run");

    print_usual_times_and_time_left(&conn, &runs);
    print_ranks(&conn, &runs);
    print_limits_and_slow_steps(&conn, &runs);

    let mut workflows: Vec<(Option<&str>, &str)> = runs
        .iter()
        .map(|run| (run.repo.as_deref(), run.workflow.as_str()))
        .collect();
    workflows.dedup();
    print_timing(&format!("history of {} workflows", workflows.len()), || {
        for (repo, workflow) in &workflows {
            load_workflow_history(&conn, *repo, workflow).unwrap();
        }
    });
    let history = WorkflowHistory::default();
    print_timing(&format!("estimate of {} runs", runs.len()), || {
        for run in &runs {
            estimate(&conn, &history, run, &run.steps, Duration::zero());
        }
    });
    let config = Config::default();
    print_timing("queue snapshot", || {
        crate::queue::readiness::snapshot(&conn, &config).unwrap();
    });
}
