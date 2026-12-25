//! Runs started outside the queue that have a pool (#4086): which one they get and keep, what
//! takes places, and how they wait. Their script steps take places as a queued run's (#4416).

use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
use std::time::{Duration, Instant};

use runkon_pool::{Holder, Place, PoolKey, PoolSpec, PoolStore, SchemaStore, SqlitePoolStore};

use super::pending_runs::{
    conn, env, held_long, params, resume_params, verifies_started, verify_in_a_pool, write, Env,
    VERIFY_STEP,
};
use super::*;
use crate::queue::assignments::{assign, AssignRequest, Runs, RunsChoice};
use crate::test_helpers::{at, t0};
use crate::workflow::types::WorkflowExecStandalone;
use crate::workflow::{
    create_pending_run, execute_workflow_standalone, get_run_place, resume_workflow_standalone,
    RunPlace,
};

const POOL: &str = "reviews";

/// `conductor queue pool assign w reviews --capacity 1`, for one repo when `repo` says so.
fn assign_reviews(e: &Env, repo: Option<&str>) {
    // The queue creates the pool tables, not conductor's migrations.
    let store = SqlitePoolStore::open(&e.db_path, Vec::new()).unwrap();
    store.migrate().unwrap();
    let request = AssignRequest {
        workflow: "w".into(),
        pool: POOL.into(),
        repo: repo.map(str::to_string),
        runs: Some(RunsChoice::Outside),
        capacity: Some(1),
        for_: None,
    };
    assign(&conn(e), &Config::default().queue, &request, t0()).unwrap();
}

fn store(e: &Env) -> SqlitePoolStore {
    SqlitePoolStore::open(&e.db_path, Vec::new()).unwrap()
}

fn take_the_place(e: &Env) -> Place {
    let holder = Holder::run("other", "review");
    store(e)
        .acquire(&PoolKey::new(POOL), &holder, 0, held_long(), t0())
        .unwrap()
        .expect("the only place")
}

/// [`params`] of a run that a person starts.
fn outside_params(e: &Env, body: &str) -> WorkflowExecStandalone {
    WorkflowExecStandalone {
        started_by: Runs::Outside,
        ..params(e, body)
    }
}

/// A run in a temporary checkout, which nothing can resume.
fn ephemeral_params(e: &Env, body: &str) -> WorkflowExecStandalone {
    WorkflowExecStandalone {
        worktree_id: None,
        repo_id: None,
        ticket_id: None,
        ..outside_params(e, body)
    }
}

fn place_of(e: &Env, run_id: &str) -> RunPlace {
    get_run_place(&conn(e), run_id).unwrap()
}

fn outside_in(pool: Option<&str>) -> RunPlace {
    RunPlace {
        started_by: Some(Runs::Outside),
        pool: pool.map(PoolKey::new),
    }
}

/// The last top-level run.
fn last_run(e: &Env) -> Option<String> {
    let c = conn(e);
    let sql = "SELECT id FROM workflow_runs WHERE parent_workflow_run_id IS NULL \
               ORDER BY id DESC LIMIT 1";
    rusqlite::OptionalExtension::optional(c.query_row(sql, [], |r| r.get(0))).unwrap()
}

fn waiters(e: &Env) -> usize {
    let status = store(e).status(t0()).unwrap();
    status.iter().map(|pool| pool.waiters.len()).sum()
}

/// How long a test waits for a run to reach a state, and how often it looks.
type Patience = (Duration, Duration);

/// The wait for a run to start its step or its wait.
const STARTUP_WAIT: Patience = (Duration::from_secs(20), Duration::from_millis(20));

/// The wait for a cancelled run to end.
const CANCEL_WAIT: Patience = (Duration::from_secs(60), Duration::from_millis(50));

/// Wait until `until` holds, the run ends, or `patience` runs out.
fn wait_while_running<T>(
    run: &std::thread::ScopedJoinHandle<'_, T>,
    (timeout, tick): Patience,
    mut until: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + timeout;
    while !until() && !run.is_finished() && Instant::now() < deadline {
        std::thread::sleep(tick);
    }
}

fn write_agent(e: &Env) {
    write(e, "agents/a.md", "---\nrole: actor\n---\nDo it.\n");
}

#[test]
fn a_run_keeps_the_pool_that_was_assigned_when_it_started() {
    let e = env();
    let body = "script a { run = \"true\" }";
    let without = create_pending_run(&outside_params(&e, body)).unwrap();
    assert_eq!(place_of(&e, &without), outside_in(None));
    conn(&e)
        .execute("UPDATE workflow_runs SET status = 'completed'", [])
        .unwrap();

    assign_reviews(&e, Some("test-repo"));
    let with = create_pending_run(&outside_params(&e, body)).unwrap();
    assert_eq!(place_of(&e, &with), outside_in(Some(POOL)));
    assert_eq!(place_of(&e, &without), outside_in(None));
    conn(&e)
        .execute("UPDATE workflow_runs SET status = 'completed'", [])
        .unwrap();

    // Which pool a run of the queue has, the queue says.
    let queued = create_pending_run(&params(&e, body)).unwrap();
    let place = place_of(&e, &queued);
    assert_eq!((place.started_by, place.pool), (Some(Runs::Queue), None));
}

/// A `--pr` run names no repo, but its PR is in one.
#[test]
fn an_assignment_for_a_repo_counts_for_a_run_on_its_github_repo() {
    let e = env();
    assign_reviews(&e, Some("test-repo"));
    conn(&e)
        .execute(
            "UPDATE repos SET remote_url = 'https://github.com/Acme/Widgets.git'",
            [],
        )
        .unwrap();
    for (github, pool) in [("acme/widgets", Some(POOL)), ("acme/other", None)] {
        let run = create_pending_run(&WorkflowExecStandalone {
            github_repo: Some(github.into()),
            ..ephemeral_params(&e, "script a { run = \"true\" }")
        })
        .unwrap();
        assert_eq!(place_of(&e, &run), outside_in(pool), "{github}");
    }
}

/// It suspends at its first agent step, and a resume takes the pool from the run's row: also after
/// the assignment is gone.
#[test]
fn a_run_suspends_while_its_pool_is_full() {
    let e = env();
    write_agent(&e);
    assign_reviews(&e, None);
    take_the_place(&e);

    let result = execute_workflow_standalone(&outside_params(&e, "call a")).unwrap();
    let suspended = result.suspended.expect("the pool is full");
    assert_eq!(suspended.pool().expect("a pool wait").as_str(), POOL);
    let run_id = last_run(&e).unwrap();
    assert_eq!(
        run_status_of(&conn(&e), &run_id).as_deref(),
        Some("waiting")
    );
    let status = store(&e).status(t0()).unwrap();
    let line = status.iter().flat_map(|pool| &pool.waiters);
    let line: Vec<_> = line.map(|w| (w.holder.id(), w.priority)).collect();
    let expected = [(run_id.as_str(), crate::queue::outside::OUTSIDE_PRIORITY)];
    assert_eq!(line, expected);

    conn(&e)
        .execute("DELETE FROM queue_pool_assignments", [])
        .unwrap();
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    let still = resumed.suspended.expect("still full");
    assert_eq!(still.pool().expect("a pool wait").as_str(), POOL);
}

/// A step that fails until the checkout has a file `ready`.
fn not_ready_step(e: &Env) -> String {
    let ready = e.ws.path().join("ready");
    format!(
        "script not-ready {{ run = \"test -e '{}'\" }}",
        ready.display()
    )
}

/// Fill `pool`, sized to one place, with another run's step. The place is returned.
fn fill(e: &Env, pool: &str) -> Place {
    let store = SqlitePoolStore::open(&e.db_path, vec![PoolSpec::new(pool, 1)]).unwrap();
    store.migrate().unwrap();
    let holder = Holder::run("other", "verify");
    store
        .acquire(&PoolKey::new(pool), &holder, 0, held_long(), t0())
        .unwrap()
        .expect("the only place")
}

fn release(e: &Env, place: &Place) {
    assert!(store(e).release(place).unwrap().is_applied());
}

/// The run's pool wait: the pool, and who waits in line for it with which priority.
fn line_of(e: &Env) -> Vec<(String, String, i64)> {
    let status = store(e).status(t0()).unwrap();
    let waiters = status.iter().flat_map(|pool| {
        let key = pool.pool.as_str().to_string();
        pool.waiters
            .iter()
            .map(move |w| (key.clone(), w.holder.id().to_string(), w.priority))
    });
    waiters.collect()
}

/// `[resources]` counts for an outside run's script steps as for a queued run's (#4416): in the
/// run itself, and in a child run, also when it is resumed. The repo's pool is full here.
#[test]
fn the_repos_resources_count_for_an_outside_run() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(e.ws.path().join("go"), "").unwrap();

    // In the run itself.
    let taken = fill(&e, "simulator");
    let root = execute_workflow_standalone(&outside_params(&e, VERIFY_STEP)).unwrap();
    let suspended = root.suspended.expect("the simulator is full");
    assert_eq!(suspended.pool().expect("a pool wait").as_str(), "simulator");
    assert_eq!(verifies_started(&e), 0);
    let run_id = last_run(&e).unwrap();
    let priority = crate::queue::outside::OUTSIDE_PRIORITY;
    assert_eq!(
        line_of(&e),
        [("simulator".into(), run_id.clone(), priority)]
    );
    release(&e, &taken);
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded);
    assert_eq!(verifies_started(&e), 1);

    // In a child run.
    write(
        &e,
        "workflows/child.wf",
        &format!(
            "workflow child {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             {VERIFY_STEP}\n}}\n"
        ),
    );
    let taken = fill(&e, "simulator");
    let waits = execute_workflow_standalone(&outside_params(&e, "call workflow child")).unwrap();
    let suspended = waits.suspended.expect("the simulator is full");
    assert_eq!(suspended.pool().expect("a pool wait").as_str(), "simulator");
    assert_eq!(verifies_started(&e), 1);
    release(&e, &taken);
    let run_id = last_run(&e).unwrap();
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded);
    assert_eq!(verifies_started(&e), 2);
    assert_eq!(waiters(&e), 0);
}

/// The base's `compute` defaults (#4189) count for an outside run too (#4416): with `compute` full
/// its `verify` doesn't start, the run is suspended ahead of the queue's runs, and it goes on once
/// it is resumed with a free place.
#[test]
fn the_base_compute_defaults_count_for_an_outside_run() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    let compute = crate::queue::runkon::item::COMPUTE_POOL;
    let taken = fill(&e, compute);

    let root = execute_workflow_standalone(&outside_params(&e, VERIFY_STEP)).unwrap();
    let suspended = root.suspended.expect("compute is full");
    assert_eq!(suspended.pool().expect("a pool wait").as_str(), compute);
    assert_eq!(verifies_started(&e), 0);
    let run_id = last_run(&e).unwrap();
    assert_eq!(
        run_status_of(&conn(&e), &run_id).as_deref(),
        Some("waiting")
    );
    let priority = crate::queue::outside::OUTSIDE_PRIORITY;
    assert_eq!(line_of(&e), [(compute.into(), run_id.clone(), priority)]);

    release(&e, &taken);
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded);
    assert_eq!(verifies_started(&e), 1);
    assert_eq!(waiters(&e), 0);
}

/// The holders of `pool` as `queue pool list --json` shows them.
fn listed_holders(e: &Env, pool: &str) -> Vec<Holder> {
    let c = conn(e);
    let overview =
        crate::queue::pools::pool_overview(&c, &Config::default().queue, t0()).unwrap();
    let json = serde_json::to_value(&overview).unwrap();
    let pools = json["pools"].as_array().expect("a list of pools").iter();
    let view = pools.into_iter().find(|view| view["key"] == pool);
    view.map_or_else(Vec::new, |view| {
        let holders = view["holders"].as_array().expect("its holders").iter();
        let holders = holders.map(|h| serde_json::from_value(h["holder"].clone()).unwrap());
        holders.collect()
    })
}

/// In a run started outside the queue, a step named in `[resources]`, a base `compute` step and a
/// base `external` step each hold their pool's place while they run, as the pool list shows, and
/// give it back at the end (#4416).
#[test]
fn an_outside_runs_script_step_holds_its_pools_place_while_it_runs() {
    let compute = crate::queue::runkon::item::COMPUTE_POOL;
    let external = crate::queue::runkon::item::EXTERNAL_POOL;
    let external_step = "script wait-for-pr-checks { run = \".conductor/scripts/verify.sh\" }";
    for (step, body, pool, repo_table) in [
        ("verify", VERIFY_STEP, "simulator", true),
        ("verify", VERIFY_STEP, compute, false),
        ("wait-for-pr-checks", external_step, external, false),
    ] {
        let e = env();
        verify_in_a_pool(&e, e.ws.path());
        if !repo_table {
            std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
        }
        let params = outside_params(&e, body);
        std::thread::scope(|scope| {
            let run = scope.spawn(move || execute_workflow_standalone(&params));
            wait_while_running(&run, STARTUP_WAIT, || verifies_started(&e) != 0);
            let run_id = last_run(&e).unwrap();
            let held = listed_holders(&e, pool);
            std::fs::write(e.ws.path().join("go"), "").unwrap();
            let result = run.join().unwrap().unwrap();
            assert!(result.all_succeeded, "{pool}");
            assert_eq!(held, [Holder::run(run_id.as_str(), step)], "{pool}");
        });
        assert_eq!(
            listed_holders(&e, pool),
            [],
            "{pool}: the place is given back"
        );
        assert_eq!(waiters(&e), 0, "{pool}");
    }
}

/// A command in the step that wraps itself in `conductor queue pool run compute` runs under the
/// run's own `compute` place: it doesn't wait for itself, although the pool has one place.
#[test]
fn a_pool_run_inside_an_outside_runs_step_runs_under_its_place() {
    use crate::queue::pool_run::{Caller, PoolLine, Turn};
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
    let compute = crate::queue::runkon::item::COMPUTE_POOL;
    let place = fill(&e, compute);
    release(&e, &place);
    let params = outside_params(&e, VERIFY_STEP);

    std::thread::scope(|scope| {
        let run = scope.spawn(move || execute_workflow_standalone(&params));
        wait_while_running(&run, STARTUP_WAIT, || verifies_started(&e) != 0);
        let run_id = last_run(&e).unwrap();
        let caller = |run_id: Option<String>| Caller {
            step: run_id.as_ref().map(|_| "verify".to_string()),
            run_id,
            under: Vec::new(),
            pid: std::process::id(),
            label: None,
            worktree: None,
        };
        let c = conn(&e);
        let config = Config::default();
        let command = ["./ui-test.sh".to_string()];
        let turn = |caller: &Caller| {
            let pool = PoolKey::new(compute);
            let mut line = PoolLine::new(&c, &config, pool, caller, &command).unwrap();
            let turn = line.try_start(t0()).unwrap();
            line.leave().unwrap();
            turn
        };
        let own = turn(&caller(Some(run_id)));
        let stranger = turn(&caller(None));
        std::fs::write(e.ws.path().join("go"), "").unwrap();
        assert!(run.join().unwrap().unwrap().all_succeeded);
        assert_eq!(own, Turn::RunsUnder);
        assert_eq!(stranger, Turn::Waits, "the run holds the only place");
    });
    assert_eq!(waiters(&e), 0);
}

/// A workflow assigned to `none` takes no place for its script steps either: its `verify` runs
/// while the repo's pool and `compute` are full.
#[test]
fn a_workflow_assigned_to_none_takes_no_place_for_its_script_steps() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    let request = AssignRequest {
        workflow: "w".into(),
        pool: crate::queue::assignments::NO_POOL.into(),
        repo: None,
        runs: Some(RunsChoice::Outside),
        capacity: None,
        for_: None,
    };
    assign(&conn(&e), &Config::default().queue, &request, t0()).unwrap();
    fill(&e, "simulator");
    fill(&e, crate::queue::runkon::item::COMPUTE_POOL);

    let root = execute_workflow_standalone(&outside_params(&e, VERIFY_STEP)).unwrap();
    assert!(root.all_succeeded && root.suspended.is_none());
    assert_eq!(verifies_started(&e), 1);
    let run_id = last_run(&e).unwrap();
    assert_eq!(place_of(&e, &run_id), outside_in(None));

    // Also with the base's `compute` default, and after a resume.
    std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
    let body = format!("{}\n {VERIFY_STEP}", not_ready_step(&e));
    let failed = execute_workflow_standalone(&outside_params(&e, &body)).unwrap();
    assert!(!failed.all_succeeded && failed.suspended.is_none());
    assert_eq!(verifies_started(&e), 1);
    std::fs::write(e.ws.path().join("ready"), "").unwrap();
    let run_id = last_run(&e).unwrap();
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded && resumed.suspended.is_none());
    assert_eq!(verifies_started(&e), 2);
    assert_eq!(waiters(&e), 0);
}

/// An agent that answers at once.
fn stub_agent(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let stub = dir.join("agent.sh");
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"done\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    std::fs::write(
        &stub,
        format!("#!/bin/sh\nprintf '%s\\n' '{init}' '{result}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

/// The agent steps of a run with no assignment take no place, while its script steps do: its
/// `call a` runs while the `agent` pool is full.
#[test]
fn an_unassigned_outside_runs_agent_step_takes_no_place() {
    let e = env();
    write_agent(&e);
    fill(&e, crate::queue::runkon::item::AGENT_POOL);
    let stubs = tempfile::tempdir().unwrap();

    let result = execute_workflow_standalone(&WorkflowExecStandalone {
        agent_bin: Some(stub_agent(stubs.path())),
        ..outside_params(&e, "call a")
    })
    .unwrap();
    assert!(result.suspended.is_none(), "it doesn't wait for agent");
    assert!(result.all_succeeded);
    assert_eq!(waiters(&e), 0);
    let run_id = last_run(&e).unwrap();
    assert_eq!(place_of(&e, &run_id), outside_in(None));
}

/// A run started outside the queue before the upgrade keeps taking no place for its script steps,
/// also when it is resumed: its id is older than the one the upgrade marked.
#[test]
fn an_outside_run_from_before_the_upgrade_takes_no_place_for_its_script_steps() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    fill(&e, "simulator");
    // The first run of the new build comes after this one. The run's id comes from the real
    // clock, so the mark is a fixed time long after it.
    let later = std::time::SystemTime::from(at("2100-01-01T00:00:00Z"));
    conn(&e)
        .execute(
            "INSERT INTO _conductor_meta (key, value) VALUES (?1, ?2)",
            [
                crate::workflow::OUTSIDE_SCRIPT_PLACES_SINCE.to_string(),
                ulid::Ulid::from_datetime(later).to_string(),
            ],
        )
        .unwrap();

    // It stops before `verify`, which a resume then runs.
    let body = format!("{}\n {VERIFY_STEP}", not_ready_step(&e));
    let failed = execute_workflow_standalone(&outside_params(&e, &body)).unwrap();
    assert!(!failed.all_succeeded && failed.suspended.is_none());
    let run_id = last_run(&e).unwrap();
    assert!(!crate::workflow::takes_script_places(&conn(&e), &run_id).unwrap());
    std::fs::write(e.ws.path().join("ready"), "").unwrap();
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded && resumed.suspended.is_none());
    assert_eq!(verifies_started(&e), 1);
    assert_eq!(waiters(&e), 0);

    // Without the mark, no run is from after the upgrade.
    conn(&e)
        .execute(
            "DELETE FROM _conductor_meta WHERE key = ?1",
            [crate::workflow::OUTSIDE_SCRIPT_PLACES_SINCE],
        )
        .unwrap();
    assert!(!crate::workflow::takes_script_places(&conn(&e), &run_id).unwrap());
}

/// How a test ends a run that waits in its own process.
enum EndWait {
    /// Ask the process to shut down.
    Shutdown,
    /// Cancel the run, and see whether that ends the wait.
    Cancel,
}

/// What a run in a temporary checkout did while its pool was full.
struct InProcessWait {
    run_id: String,
    /// Waiters in the pools' lines while it waited.
    waits: usize,
    /// Its process was still running while it waited.
    goes_on: bool,
    /// The wait ended before the process was asked to shut down.
    ended: bool,
    result: crate::error::Result<crate::workflow::WorkflowResult>,
}

/// Run `body` on a PR without a worktree, which nothing can resume, while a pool is full, and end
/// it as `end` says.
fn run_that_waits_in_its_process(e: &Env, body: &str, end: EndWait) -> InProcessWait {
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut params = ephemeral_params(e, body);
    params.exec_config.shutdown = Some(shutdown.clone());
    std::thread::scope(|scope| {
        let run = scope.spawn(move || execute_workflow_standalone(&params));
        wait_while_running(&run, STARTUP_WAIT, || waiters(e) != 0);
        let waits = waiters(e);
        let goes_on = !run.is_finished();
        let run_id = last_run(e).unwrap();
        let ended = match end {
            EndWait::Shutdown => false,
            EndWait::Cancel => {
                crate::workflow::cancel_run(&conn(e), &run_id, "cancelled by the test").unwrap();
                wait_while_running(&run, CANCEL_WAIT, || false);
                run.is_finished()
            }
        };
        // Don't hang on a failed test.
        shutdown.store(true, Ordering::SeqCst);
        InProcessWait {
            run_id,
            waits,
            goes_on,
            ended,
            result: run.join().unwrap(),
        }
    })
}

/// A run that can't be resumed doesn't suspend. Stopping it takes it out of line.
#[test]
fn a_run_in_a_temporary_checkout_waits_in_its_process() {
    let e = env();
    write_agent(&e);
    assign_reviews(&e, None);
    take_the_place(&e);
    let waited = run_that_waits_in_its_process(&e, "call a", EndWait::Shutdown);
    assert_eq!(waited.waits, 1);
    assert!(waited.goes_on, "its process waits");
    if let Ok(result) = waited.result {
        assert!(result.suspended.is_none() && !result.all_succeeded);
    }
    assert_eq!(waiters(&e), 0);
    assert_ne!(
        run_status_of(&conn(&e), &waited.run_id).as_deref(),
        Some("waiting")
    );
}

/// A run on a PR without a worktree, which nothing can resume, waits for `compute` in its own
/// process for its script step, and a cancel takes it out of line.
#[test]
fn a_run_in_a_temporary_checkout_waits_for_compute_in_its_process() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    fill(&e, crate::queue::runkon::item::COMPUTE_POOL);
    let waited = run_that_waits_in_its_process(&e, VERIFY_STEP, EndWait::Cancel);
    assert_eq!(place_of(&e, &waited.run_id), outside_in(None));
    assert_eq!(waited.waits, 1);
    assert!(waited.goes_on, "its process waits");
    assert!(waited.ended, "the cancel ends the wait");
    if let Ok(result) = waited.result {
        assert!(result.suspended.is_none() && !result.all_succeeded);
    }
    assert_eq!(waiters(&e), 0);
    assert_eq!(verifies_started(&e), 0);
}

/// The engine drives a run that waits in its process as if it were a child run. Its row still says
/// that it is a root, with the inputs it was given.
#[test]
fn a_run_that_would_wait_in_its_process_is_still_a_root() {
    type Row = (String, Option<String>, String, Option<String>, bool);
    let body = "script a { run = \"true\" }";
    let row_of = |assigned: bool| -> Row {
        let e = env();
        if assigned {
            assign_reviews(&e, None);
        }
        let result = execute_workflow_standalone(&ephemeral_params(&e, body)).unwrap();
        assert!(result.all_succeeded);
        let run_id = last_run(&e).expect("it has no parent run");
        assert_eq!(place_of(&e, &run_id), outside_in(assigned.then_some(POOL)));
        conn(&e)
            .query_row(
                "SELECT r.status, r.parent_workflow_run_id, r.inputs, r.error, \
                 EXISTS (SELECT 1 FROM agent_runs a WHERE a.id = r.parent_run_id \
                         AND a.status = 'completed') \
                 FROM workflow_runs r WHERE r.id = ?1",
                [&run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
    };
    let normal = row_of(false);
    assert_eq!(normal.0, "completed");
    assert_eq!(row_of(true), normal);
}
