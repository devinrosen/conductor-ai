//! How many statements `GET /api/workflows/runs/{id}`, its steps (#4536), `GET /api/pools` and
//! `GET /api/pool-assignments` run (#4498): at most a fixed number, the same with 5 as with 50
//! steps or places. The statements of opening a connection aren't counted, and neither are those
//! runkon-pool runs itself to read the pools (`PoolOps::list`): they are a fixed number that
//! conductor can't lower, taken off the count as `RUNKON_POOL_READS`, so the limits cover
//! conductor's own statements (#4498).
//!
//! `GET /api/milestones` and the run list `GET /api/workflows/runs` run the same number with 2 as
//! with 20 milestones, started queue items or release runs (#4716): `worked_here` and
//! `releases_milestone` are read in a fixed number of statements. The run list runs the same number
//! with 1 as with 20 runs that the queue replaced (#4799): `replaced_by` is read in a fixed number
//! too.
//!
//! The last test checks that the run detail is what the single-run functions give, for every run
//! of the queue fixture.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use chrono::{DateTime, Utc};
use conductor_core::config::Config;
use conductor_core::db::{open_database, open_database_read_only, with_statement_sink};
use conductor_core::milestones::test_support::{
    set_github, store_synced, SeedMilestone, SeedTicket,
};
use conductor_core::milestones::MilestoneIssueState;
use conductor_core::queue::pools::open_pools;
use conductor_core::queue::step_pools::StepPools;
use conductor_core::queue::{self, QueueState};
use conductor_core::test_helpers::queue_fixture as fx;
use conductor_core::test_helpers::{
    insert_test_repo, insert_test_wf_run, insert_test_wf_step, insert_test_worktree,
    open_test_db_file, place_test_wf_run, set_test_wf_run_repo, test_wf_run_ids,
};
use conductor_server::auth::KeyCheck;
use conductor_server::checks::with_checks;
use conductor_server::fallback::app_router;
use conductor_server::state::AppState;
use conductor_server::{pool_assignments, pools};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

const PORT: u16 = 3000;
const HOST: &str = "localhost:3000";
const RUN_DETAIL: &str = "/api/workflows/runs/{id}";
const POOLS: &str = "/api/pools";
const ASSIGNMENTS: &str = "/api/pool-assignments";
const STEPS: &str = "/api/workflows/runs/{id}/steps";
const MILESTONES: &str = "/api/milestones";
const RUN_LIST: &str = "/api/workflows/runs";
/// The run list with the stopped runs, which it leaves out by default.
const STOPPED_RUNS: &str = "/api/workflows/runs?status=stopped";

/// The most statements each route may run.
const RUN_DETAIL_LIMIT: u64 = 25;
const POOLS_LIMIT: u64 = 20;
const ASSIGNMENTS_LIMIT: u64 = 20;
const STEPS_LIMIT: u64 = 15;
/// With the statements of reading the queue's items through runkon's store, for `worked_here`.
const MILESTONES_LIMIT: u64 = 60;
const RUN_LIST_LIMIT: u64 = 60;

/// The statements runkon-pool runs when a route reads the pools: opening its store checks the
/// schema (4), and `PoolOps::list` reads the places and waiters (6) and then the specs twice (8
/// each, with a schema check apiece). They come from the runkon crate, are the same for any number
/// of places, and are not conductor's to lower. The limits below cover the rest.
const RUNKON_POOL_READS: u64 = 26;

/// A database file, seeded, and the server's state on it.
struct Db {
    _dir: tempfile::TempDir,
    state: AppState,
    path: PathBuf,
}

impl Db {
    /// A database that `seed` fills at `now`.
    fn new(seed: impl FnOnce(&Connection, DateTime<Utc>)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        seed(&conn, Utc::now());
        let state = AppState::new(conn, Config::default(), path.clone(), 64);
        Db {
            _dir: dir,
            state,
            path,
        }
    }

    /// The app, wired as in `main.rs`.
    fn app(&self) -> Router {
        let bind = [127, 0, 0, 1].into();
        let config = pools::http_config(bind, PORT, &[]).unwrap();
        let pool_ops = open_pools(&self.path).unwrap();
        let keys = KeyCheck::open(&self.path).unwrap();
        let routes = pools::router(pool_ops, &self.path, config.clone(), keys.clone())
            .merge(pool_assignments::router(keys.clone()));
        with_checks(
            app_router().merge(routes),
            &config,
            keys,
            PORT,
            self.state.timings.clone(),
        )
        .with_state(self.state.clone())
    }

    /// The JSON answer to `GET path`, which must succeed.
    async fn get(&self, path: &str) -> Value {
        let request = Request::builder()
            .method("GET")
            .uri(path)
            .header("host", HOST)
            .body(Body::empty())
            .unwrap();
        let response = self.app().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, 200, "GET {path}: {text}");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("GET {path}: {e}: {text}"))
    }

    /// The statements the one request to `route` ran, less `opens`.
    fn statements(&self, route: &str, opens: u64) -> u64 {
        let stats = self
            .state
            .timings
            .route(route, "GET")
            .expect("the route was asked");
        assert_eq!(stats.count(), 1, "{route} was asked once");
        stats.statements.max() - opens
    }

    /// The statements one open of the database runs, by `open`.
    fn opens<T>(&self, open: impl FnOnce(&Path) -> T) -> u64 {
        let sink = Arc::new(AtomicU64::new(0));
        let conn = with_statement_sink(&sink, || open(&self.path));
        drop(conn);
        sink.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------------------
// Seeding
// ---------------------------------------------------------------------------------------

/// A pool key or holder from its JSON, for a crate without runkon-pool.
fn from_json<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn run_holder(run_id: &str, step: &str) -> Value {
    json!({"kind": "run", "run_id": run_id, "step": step})
}

fn item_holder(item_id: &str, phase: &str) -> Value {
    json!({"kind": "queue_item", "item_id": item_id, "phase": phase})
}

/// `holder` has a place in `pool`.
fn take(conn: &Connection, pool: &str, holder: Value, now: DateTime<Utc>) {
    let key = from_json(json!(pool));
    let holder = from_json(holder);
    queue::take_place_at(conn, &key, &holder, now);
}

/// `holder` waits for a place in `pool`.
fn join(conn: &Connection, pool: &str, holder: Value, now: DateTime<Utc>) {
    let key = from_json(json!(pool));
    let holder = from_json(holder);
    queue::join_pool_at(conn, &key, &holder, now);
}

/// A run of `workflow` with `status`, under `parent` if given, in the worktree `w1`.
fn run(conn: &Connection, id: &str, workflow: &str, status: &str, parent: Option<&str>) {
    insert_test_wf_run(conn, id, workflow, status, None);
    place_test_wf_run(conn, id, parent, "w1");
}

fn step(conn: &Connection, run_id: &str, name: &str, status: &str, position: i64) {
    let id = format!("{run_id}-{name}");
    let started = "2026-12-21T10:00:00Z";
    insert_test_wf_step(
        conn, &id, run_id, name, "actor", status, position, started, None, None,
    );
}

/// A live queue item `label` whose ticket run `run_id` is running. Returns the item's ID.
fn queued_run(conn: &Connection, label: &str, run_id: &str) -> String {
    let item = queue::insert_item(conn, "r1", label);
    run(conn, run_id, "ticket-to-pr", "running", None);
    queue::set_run(conn, &item, run_id).unwrap();
    queue::set_state(conn, &item, QueueState::Running, None).unwrap();
    item
}

/// The repo `r1` (made by the first queue item) and its worktree `w1`.
fn worktree(conn: &Connection) {
    queue::insert_item(conn, "r1", "first");
    insert_test_worktree(conn, "w1", "r1", "feat-1", "/nonexistent/w1");
}

/// `n` places taken or waited for, of every kind of holder: a queue item for its run, a queue
/// item's run, a child run of one, a run started outside the queue, and a waiting outside run.
/// Each queue item's run has a running step, and a fifth as many runs outside the queue have a
/// running step in no pool.
fn places(conn: &Connection, n: usize, now: DateTime<Utc>) {
    worktree(conn);
    for i in 0..n {
        match i % 5 {
            0 => {
                let run_id = format!("item-run-{i}");
                let item = queued_run(conn, &format!("q{i}"), &run_id);
                take(conn, "agent", item_holder(&item, "run"), now);
                step(conn, &run_id, "implement", "running", 0);
                // A run of its own in no pool.
                let free = format!("free-{i}");
                run(conn, &free, "review-pr", "running", None);
                step(conn, &free, "lint", "running", 0);
            }
            1 => {
                let run_id = format!("item-run-{i}");
                queued_run(conn, &format!("q{i}"), &run_id);
                take(conn, "compute", run_holder(&run_id, "verify"), now);
                step(conn, &run_id, "verify", "running", 0);
            }
            2 => {
                let run_id = format!("item-run-{i}");
                queued_run(conn, &format!("q{i}"), &run_id);
                let child = format!("child-{i}");
                run(conn, &child, "iterate-pr", "running", Some(&run_id));
                take(conn, "simulator", run_holder(&child, "tests"), now);
                step(conn, &child, "tests", "running", 0);
            }
            3 => {
                let outside = format!("outside-{i}");
                run(conn, &outside, "review-pr", "running", None);
                take(conn, "compute", run_holder(&outside, "build"), now);
                step(conn, &outside, "build", "running", 0);
            }
            _ => {
                let outside = format!("waiting-{i}");
                run(conn, &outside, "review-pr", "waiting", None);
                join(conn, "agent", run_holder(&outside, "implement"), now);
            }
        }
    }
}

/// The run `main-run` of a live queue item, with `n` steps: a third running, each with a place
/// or waiting for one, the rest completed or failed. A fifth as many other live items hold a
/// place for their run, and the run has a child.
fn run_with_steps(conn: &Connection, n: usize, now: DateTime<Utc>) {
    worktree(conn);
    queued_run(conn, "main", "main-run");
    run(
        conn,
        "main-child",
        "iterate-pr",
        "running",
        Some("main-run"),
    );
    for j in 0..n {
        let name = format!("step-{j}");
        let position = i64::try_from(j).unwrap();
        match j % 3 {
            0 => {
                step(conn, "main-run", &name, "running", position);
                if j % 2 == 0 {
                    take(conn, "compute", run_holder("main-run", &name), now);
                } else if j == 3 {
                    // A run waits in a pool with one step only: the line keys it by the run.
                    join(conn, "agent", run_holder("main-run", &name), now);
                } else {
                    take(conn, "simulator", run_holder("main-run", &name), now);
                }
            }
            1 => step(conn, "main-run", &name, "completed", position),
            _ => step(conn, "main-run", &name, "failed", position),
        }
    }
    for k in 0..n.div_ceil(5) {
        let run_id = format!("other-run-{k}");
        let item = queued_run(conn, &format!("other{k}"), &run_id);
        take(conn, "agent", item_holder(&item, "run"), now);
    }
}

/// A live assignment: `review-pr` runs started outside the queue use the agents' pool for two
/// hours.
fn assign_review_runs(conn: &Connection, now: DateTime<Utc>) {
    use conductor_core::queue::assignments::{assign, AssignRequest, RunsChoice};
    let request = AssignRequest {
        workflow: "review-pr".to_string(),
        pool: "agent".to_string(),
        repo: None,
        runs: Some(RunsChoice::Outside),
        capacity: None,
        for_: Some("2h".to_string()),
    };
    assign(conn, &Config::default().queue, &request, now).unwrap();
}

/// A run `gates-run` with `n` gates, each approved with the server key `iPhone` (#4536).
fn run_with_answered_gates(conn: &Connection, n: usize, now: DateTime<Utc>) {
    use conductor_core::queue::{record_action, ActionRecord, Caller, QueueActionKind};
    worktree(conn);
    run(conn, "gates-run", "ticket-to-pr", "running", None);
    let caller = Caller::person().with_key(queue::RecordedKey {
        id: "01MB0A7Q2M".into(),
        name: "iPhone".into(),
    });
    let at = "2026-12-21T10:00:00Z";
    for j in 0..n {
        let step = format!("gate-{j}");
        let position = i64::try_from(j).unwrap();
        conductor_core::test_helpers::insert_test_approval_gate(
            conn,
            &step,
            "gates-run",
            position,
            at,
            "completed",
            Some("sam"),
            Some(at),
            None,
        );
        let record = ActionRecord {
            run_id: Some("gates-run".into()),
            step_id: Some(step),
            ..ActionRecord::default()
        };
        record_action(conn, &caller, QueueActionKind::GateApprove, record, now);
    }
}

// ---------------------------------------------------------------------------------------
// The counts
// ---------------------------------------------------------------------------------------

/// `n` open milestones of the GitHub repo `r1` (`acme/app`), each with one ticket that this
/// server's queue merged or whose run started.
fn worked_milestones(conn: &Connection, n: u64, now: DateTime<Utc>) {
    insert_test_repo(conn, "r1", "app", "/nonexistent/app");
    set_github(conn, "r1", "acme/app");
    let milestones: Vec<SeedMilestone> = (1..=n)
        .map(|i| SeedMilestone::new("acme/app", i, &format!("0.{i}.0"), None))
        .collect();
    let tickets: Vec<SeedTicket> = (1..=n)
        .map(|i| SeedTicket::new(i, i, MilestoneIssueState::Open))
        .collect();
    store_synced(conn, "r1", "acme/app", &milestones, &tickets, now);
    for i in 1..=n {
        let item = queue::insert_item(conn, "r1", &i.to_string());
        if i % 2 == 0 {
            queue::set_state(conn, &item, QueueState::Merged, None).unwrap();
        } else {
            queue::set_run(conn, &item, &format!("run-{i}")).unwrap();
            queue::set_state(conn, &item, QueueState::Running, None).unwrap();
        }
    }
}

/// `n` running `release` runs of the repo `r1`, of the versions `0.1.0` to `0.n.0`, and each
/// version's open milestone.
fn release_runs(conn: &Connection, n: u64, now: DateTime<Utc>) {
    insert_test_repo(conn, "r1", "app", "/nonexistent/app");
    let milestones: Vec<SeedMilestone> = (1..=n)
        .map(|i| SeedMilestone::new("acme/app", i, &format!("0.{i}.0"), None))
        .collect();
    store_synced(conn, "r1", "acme/app", &milestones, &[], now);
    for i in 1..=n {
        let id = format!("release-{i}");
        insert_test_wf_run(conn, &id, "release", "running", None);
        set_test_wf_run_repo(conn, &id, "r1");
        let inputs = HashMap::from([("version".to_string(), format!("0.{i}.0"))]);
        conductor_core::workflow::set_workflow_run_inputs(conn, &id, &inputs).unwrap();
    }
}

/// `n` stopped `prepare-merge` runs, each in a worktree of its own whose queue item prepares with a
/// newer `prepare-merge` (#4799). The newer runs are dry runs, so the run list shows only the `n`
/// replaced ones.
fn replaced_runs(conn: &Connection, n: u64) {
    insert_test_repo(conn, "r1", "app", "/nonexistent/app");
    for i in 1..=n {
        let worktree = format!("w{i}");
        insert_test_worktree(
            conn,
            &worktree,
            "r1",
            &format!("feat-{i}"),
            &format!("/nonexistent/{worktree}"),
        );
        let (old, new) = (format!("old-{i}"), format!("new-{i}"));
        for (id, status, started) in [
            (&old, "stopped", "2026-12-21T10:00:00Z"),
            (&new, "running", "2026-12-21T11:00:00Z"),
        ] {
            insert_test_wf_run(conn, id, "prepare-merge", status, None);
            place_test_wf_run(conn, id, None, &worktree);
            set_test_wf_run_repo(conn, id, "r1");
            conn.execute(
                "UPDATE workflow_runs SET started_at = ?2 WHERE id = ?1",
                [id.as_str(), started],
            )
            .unwrap();
        }
        conn.execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1", [&new])
            .unwrap();
        let item = queue::insert_item(conn, "r1", &i.to_string());
        queue::edit_item(conn, &item, |item| {
            item.state = QueueState::Preparing;
            item.worktree_id = Some(worktree.clone());
            item.prepare_run_id = Some(new.clone());
        })
        .unwrap();
    }
}

/// Assert that `counts`, one per size, are at most `limit` and all equal.
fn assert_bounded(route: &str, limit: u64, counts: &[(usize, u64)]) {
    for (size, count) in counts {
        assert!(
            *count <= limit,
            "{route} ran {count} statements with {size}, more than {limit}: {counts:?}"
        );
    }
    let first = counts[0].1;
    assert!(
        counts.iter().all(|(_, count)| *count == first),
        "{route} ran a number of statements that grows: {counts:?} (size, statements)"
    );
    println!("{route}: {counts:?} (size, statements)");
}

#[tokio::test]
async fn the_run_detail_runs_a_bounded_number_of_statements() {
    let mut counts = Vec::new();
    for n in [5, 50] {
        let db = Db::new(|conn, now| run_with_steps(conn, n, now));
        let detail = db.get("/api/workflows/runs/main-run").await;
        let active = detail["active_steps"].as_array().map_or(0, Vec::len);
        assert_eq!(active, n.div_ceil(3), "{detail}");
        // The run detail uses the server's own connection: it opens none. It reads the pools once.
        counts.push((n, db.statements(RUN_DETAIL, RUNKON_POOL_READS)));
    }
    assert_bounded(RUN_DETAIL, RUN_DETAIL_LIMIT, &counts);
}

/// The keys of a run's answered gates are read in one statement for the whole list, not one for
/// each step (#4536).
#[tokio::test]
async fn the_steps_list_reads_the_keys_of_its_gates_in_one_statement() {
    let mut counts = Vec::new();
    for n in [5, 50] {
        let db = Db::new(|conn, now| run_with_answered_gates(conn, n, now));
        let steps = db.get("/api/workflows/runs/gates-run/steps").await;
        let steps = steps.as_array().unwrap();
        assert_eq!(steps.len(), n);
        for step in steps {
            assert_eq!(step["gate_approved_by"], "sam", "{step}");
            assert_eq!(
                step["gate_approved_key"],
                json!({"id": "01MB0A7Q2M", "name": "iPhone"}),
                "{step}"
            );
        }
        // The steps use the server's own connection: it opens none.
        counts.push((n, db.statements(STEPS, 0)));
    }
    assert_bounded(STEPS, STEPS_LIMIT, &counts);
}

#[tokio::test]
async fn the_pool_list_runs_a_bounded_number_of_statements() {
    let mut counts = Vec::new();
    for n in [5, 50] {
        let db = Db::new(|conn, now| places(conn, n, now));
        let list = db.get(POOLS).await;
        let unpooled = list["unpooled"].as_array().map_or(0, Vec::len);
        assert_eq!(unpooled, n.div_ceil(5), "{list}");
        let opens = db.opens(|path| open_database_read_only(path).unwrap());
        counts.push((n, db.statements(POOLS, opens + RUNKON_POOL_READS)));
    }
    assert_bounded(POOLS, POOLS_LIMIT, &counts);
}

#[tokio::test]
async fn the_pool_assignments_run_a_bounded_number_of_statements() {
    let mut counts = Vec::new();
    for n in [5, 50] {
        let db = Db::new(|conn, now| {
            places(conn, n, now);
            assign_review_runs(conn, now);
        });
        let list = db.get(ASSIGNMENTS).await;
        assert!(list["assignments"].is_array(), "{list}");
        let opens = db.opens(|path| open_database(path).unwrap());
        counts.push((n, db.statements(ASSIGNMENTS, opens)));
    }
    assert_bounded(ASSIGNMENTS, ASSIGNMENTS_LIMIT, &counts);
}

#[tokio::test]
async fn the_milestone_list_runs_a_bounded_number_of_statements() {
    let mut counts = Vec::new();
    for n in [2, 20] {
        let db = Db::new(|conn, now| worked_milestones(conn, n, now));
        let list = db.get(MILESTONES).await;
        let milestones = list["repos"][0]["milestones"].as_array().unwrap();
        assert_eq!(milestones.len(), n as usize, "{list}");
        assert!(
            milestones.iter().all(|m| m["worked_here"] == true),
            "{list}"
        );
        let opens = db.opens(|path| open_database(path).unwrap());
        counts.push((n as usize, db.statements(MILESTONES, opens)));
    }
    assert_bounded(MILESTONES, MILESTONES_LIMIT, &counts);
}

#[tokio::test]
async fn the_run_list_runs_a_bounded_number_of_statements_for_release_runs() {
    let mut counts = Vec::new();
    for n in [2, 20] {
        let db = Db::new(|conn, now| release_runs(conn, n, now));
        let list = db.get(RUN_LIST).await;
        let runs = list.as_array().unwrap();
        assert_eq!(runs.len(), n as usize, "{list}");
        for run in runs {
            let version = run["inputs"]["version"].as_str().unwrap();
            assert_eq!(run["releases_milestone"]["title"], version, "{run}");
            assert_eq!(run["releases_milestone"]["repo"], "app", "{run}");
        }
        // The run list uses the server's own connection: it opens none.
        counts.push((n as usize, db.statements(RUN_LIST, 0)));
    }
    assert_bounded(RUN_LIST, RUN_LIST_LIMIT, &counts);
}

#[tokio::test]
async fn the_run_list_runs_the_same_number_of_statements_for_replaced_runs() {
    let mut counts = Vec::new();
    for n in [1, 20] {
        let db = Db::new(|conn, _| replaced_runs(conn, n));
        let list = db.get(STOPPED_RUNS).await;
        let runs = list.as_array().unwrap();
        assert_eq!(runs.len(), n as usize, "{list}");
        for run in runs {
            let old = run["id"].as_str().unwrap();
            let new = old.replace("old-", "new-");
            assert_eq!(run["replaced_by"], json!({ "run_id": new }), "{run}");
        }
        // The run list uses the server's own connection: it opens none.
        counts.push((n as usize, db.statements(RUN_LIST, 0)));
    }
    assert_bounded(RUN_LIST, RUN_LIST_LIMIT, &counts);
}

// ---------------------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------------------

/// What the route answers for the run `id`, built from the functions that read one thing at a
/// time: each step's pool from the pools read per queue item and per run, and the run's wait.
fn detail_one_by_one(db: &Db, id: &str) -> Value {
    let conn = open_database(&db.path).unwrap();
    let run = conductor_core::workflow::get_workflow_run(&conn, id)
        .unwrap()
        .unwrap();
    let gates = conductor_core::workflow::gates_to_report(&conn, &run).unwrap();
    let steps = if run.status.is_terminal() {
        Vec::new()
    } else {
        conductor_core::workflow::get_active_steps_for_runs(&conn, &[id])
            .unwrap()
            .remove(id)
            .unwrap_or_default()
    };
    let mut detail = serde_json::Map::new();
    if !gates.is_empty() {
        detail.insert(
            "waiting_gates".into(),
            serde_json::to_value(&gates).unwrap(),
        );
    }
    if !steps.is_empty() {
        let views = open_pools(&db.path).unwrap().list(Utc::now()).unwrap();
        // No live items given: each queue item's place is read on its own.
        let pools = StepPools::read_with(&conn, &views, &[]).unwrap();
        let answered: Vec<(&str, &str)> = steps
            .iter()
            .filter(|step| step.gate_approved_by.is_some())
            .map(|step| (step.workflow_run_id.as_str(), step.id.as_str()))
            .collect();
        let keys = conductor_core::queue::gate_keys(&conn, &answered).unwrap();
        let active: Vec<Value> = steps
            .iter()
            .map(|step| {
                let pool = pools
                    .pool_of(&conn, &step.workflow_run_id, &step.step_name)
                    .unwrap();
                let mut value = serde_json::to_value(step).unwrap();
                value["gate_approved_key"] = json!(keys.get(&step.id));
                value["pool"] = json!(pool);
                value
            })
            .collect();
        detail.insert("active_steps".into(), Value::Array(active));
    }
    let wait = queue::run_wait_for(&conn, &run);
    let person = match &wait {
        Some(conductor_core::waits::Wait::Person(request)) => Some(request.clone()),
        _ => None,
    };
    detail.insert(
        "person_request".into(),
        serde_json::to_value(person).unwrap(),
    );
    detail.insert("wait".into(), serde_json::to_value(&wait).unwrap());
    Value::Object(detail)
}

/// The parts of a run detail that the pools, the queue and the gates give.
fn changed_parts(detail: &Value) -> Value {
    let mut parts = serde_json::Map::new();
    for key in ["waiting_gates", "active_steps", "person_request", "wait"] {
        if let Some(value) = detail.get(key) {
            parts.insert(key.into(), value.clone());
        }
    }
    Value::Object(parts)
}

#[tokio::test]
async fn the_run_detail_of_every_fixture_run_is_the_one_by_one_answer() {
    let db = Db::new(|conn, now| {
        let fixture = fx::seed_at(conn, now);
        fx::pools_at(conn, &fixture, now);
        fx::prepare_waiter_at(conn, &fixture, now);
    });
    let ids: Vec<String> = test_wf_run_ids(&open_database(&db.path).unwrap());
    assert!(ids.len() > 5, "the fixture has runs in several states");
    let mut with_steps = 0;
    let mut with_wait = 0;
    for id in &ids {
        let got = db.get(&format!("/api/workflows/runs/{id}")).await;
        with_steps += usize::from(got.get("active_steps").is_some());
        with_wait += usize::from(!got["wait"].is_null());
        assert_eq!(changed_parts(&got), detail_one_by_one(&db, id), "run {id}");
    }
    assert!(with_steps > 0, "no fixture run has an active step");
    assert!(with_wait > 0, "no fixture run waits");
}
