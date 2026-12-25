//! Runs started outside the queue that have a pool (#4086): which one they get and keep, what
//! takes places, and how they wait.

use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
use std::time::{Duration, Instant};

use chrono::Utc;
use runkon_pool::{Holder, Place, PoolKey, PoolStore, SchemaStore, SqlitePoolStore};

use super::pending_runs::{
    conn, env, params, resume_params, verifies_started, verify_in_a_pool, write, Env, VERIFY_STEP,
};
use super::*;
use crate::queue::assignments::{assign, AssignRequest, Runs, RunsChoice};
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
    assign(&conn(e), &Config::default().queue, &request, Utc::now()).unwrap();
}

fn store(e: &Env) -> SqlitePoolStore {
    SqlitePoolStore::open(&e.db_path, Vec::new()).unwrap()
}

fn take_the_place(e: &Env) -> Place {
    let holder = Holder::run("other", "review");
    let day = chrono::Duration::days(1);
    store(e)
        .acquire(&PoolKey::new(POOL), &holder, 0, day, Utc::now())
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
    let status = store(e).status(Utc::now()).unwrap();
    status.iter().map(|pool| pool.waiters.len()).sum()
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
    let status = store(&e).status(Utc::now()).unwrap();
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

/// `[resources]` is for the queue's runs: an outside run takes places for agent steps only. The
/// repo's pool is full here, and so is the run's own.
#[test]
fn the_repos_resources_do_not_count_for_an_outside_run() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    assign_reviews(&e, None);
    take_the_place(&e);
    SqlitePoolStore::open(&e.db_path, vec![runkon_pool::PoolSpec::new("simulator", 0)]).unwrap();

    // In the run itself.
    let root = execute_workflow_standalone(&outside_params(&e, VERIFY_STEP)).unwrap();
    assert!(root.all_succeeded);
    assert_eq!(verifies_started(&e), 1);

    // In a child run, before and after a resume.
    let ready = e.ws.path().join("ready");
    write(
        &e,
        "workflows/child.wf",
        &format!(
            "workflow child {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             script ready {{ run = \"test -e '{}'\" }}\n {VERIFY_STEP}\n}}\n",
            ready.display()
        ),
    );
    let body = format!("{VERIFY_STEP}\n call workflow child");
    let failed = execute_workflow_standalone(&outside_params(&e, &body)).unwrap();
    assert!(!failed.all_succeeded);
    assert_eq!(verifies_started(&e), 2);
    std::fs::write(&ready, "").unwrap();
    let run_id = last_run(&e).unwrap();
    let resumed = resume_workflow_standalone(&resume_params(&e, &run_id)).unwrap();
    assert!(resumed.all_succeeded);
    assert_eq!(verifies_started(&e), 3);
    assert_eq!(waiters(&e), 0);
}

/// The base's `compute` defaults (#4189) are for the queue's runs too: an outside run's `verify`
/// starts while the `compute` pool has no free place.
#[test]
fn the_base_compute_defaults_do_not_count_for_an_outside_run() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    let compute = crate::queue::runkon::item::COMPUTE_POOL;
    SqlitePoolStore::open(&e.db_path, vec![runkon_pool::PoolSpec::new(compute, 0)]).unwrap();

    let root = execute_workflow_standalone(&outside_params(&e, VERIFY_STEP)).unwrap();
    assert!(root.all_succeeded);
    assert_eq!(verifies_started(&e), 1);
    assert_eq!(waiters(&e), 0);
}

/// A run that can't be resumed doesn't suspend. Stopping it takes it out of line.
#[test]
fn a_run_in_a_temporary_checkout_waits_in_its_process() {
    let e = env();
    write_agent(&e);
    assign_reviews(&e, None);
    take_the_place(&e);
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut params = ephemeral_params(&e, "call a");
    params.exec_config.shutdown = Some(shutdown.clone());

    std::thread::scope(|scope| {
        let run = scope.spawn(move || execute_workflow_standalone(&params));
        let deadline = Instant::now() + Duration::from_secs(20);
        while waiters(&e) == 0 && !run.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let waits = waiters(&e);
        let goes_on = !run.is_finished();
        shutdown.store(true, Ordering::SeqCst);
        let result = run.join().unwrap();
        assert_eq!(waits, 1);
        assert!(goes_on, "its process waits");
        if let Ok(result) = result {
            assert!(result.suspended.is_none() && !result.all_succeeded);
        }
    });
    assert_eq!(waiters(&e), 0);
    let run_id = last_run(&e).unwrap();
    assert_ne!(
        run_status_of(&conn(&e), &run_id).as_deref(),
        Some("waiting")
    );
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
