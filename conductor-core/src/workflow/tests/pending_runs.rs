//! A run a queue creates first and drives later (#4020): `create_pending_run`,
//! `claim_pending_run`, `drive_pending_run`, and the pools a queue's run takes places in.

use runkon_flow::types::{GatePlace, NO_AGENT_POOL};
use runkon_pool::{Holder, PoolKey, PoolSpec, PoolStore, SchemaStore, SqlitePoolStore};
use runkon_queue::{PhaseLaunch, ResumeReason, RunResume, RunStart};
use rusqlite::{Connection, OptionalExtension};

use super::*;
use crate::queue::assignments::Runs;
use crate::test_helpers::t0;
use crate::workflow::types::{PendingRunStart, WorkflowExecStandalone, WorkflowResumeStandalone};
use crate::workflow::{
    claim_pending_run, create_pending_run, drive_pending_run, resume_run_in_pools,
};

/// The lease of a place another run holds: taken at [`t0`], it lasts until long after the real
/// clock, which the run under test reads, so the place never lapses while the test runs.
pub(super) fn held_long() -> chrono::Duration {
    chrono::Duration::days(365 * 100)
}

pub(super) struct Env {
    _tmp: TestDb,
    pub(super) db_path: std::path::PathBuf,
    pub(super) ws: tempfile::TempDir,
}

pub(super) fn env() -> Env {
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    {
        let c = crate::db::open_database(&db_path).unwrap();
        let p = ws.path().to_str().unwrap();
        c.execute("UPDATE repos SET local_path = ?1 WHERE id = 'r1'", [p])
            .unwrap();
        c.execute("UPDATE worktrees SET path = ?1 WHERE id = 'w1'", [p])
            .unwrap();
    }
    Env {
        _tmp: tmp,
        db_path,
        ws,
    }
}

pub(super) fn write(e: &Env, path: &str, body: &str) {
    let path = e.ws.path().join(".conductor").join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

pub(super) fn params(e: &Env, body: &str) -> WorkflowExecStandalone {
    let def = runkon_flow::dsl::parse_workflow_str(
        &format!(
            "workflow w {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             inputs {{ who default = \"nobody\" }}\n {body}\n}}\n"
        ),
        "<test>",
    )
    .unwrap();
    let ws = e.ws.path().to_str().unwrap().to_string();
    WorkflowExecStandalone {
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(e.db_path.clone()),
        inputs: HashMap::from([("who".to_string(), "queue".to_string())]),
        started_by: Runs::Queue,
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    }
}

fn pending(e: &Env, run_id: &str, agent_pool: Option<PoolKey>) -> PendingRunStart {
    PendingRunStart {
        config: Config::default(),
        run_id: run_id.to_string(),
        start: RunStart {
            launch: PhaseLaunch {
                workflow: "w".into(),
                inputs: HashMap::new(),
            },
            start_place: None,
            agent_pool,
            pool_priority: 0,
            gate_place: None,
        },
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
    }
}

pub(super) fn resume_params(e: &Env, run_id: &str) -> WorkflowResumeStandalone {
    WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: run_id.to_string(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: Vec::new(),
        usage_admission: Default::default(),
    }
}

pub(super) fn conn(e: &Env) -> Connection {
    crate::db::open_database(&e.db_path).unwrap()
}

const SCRIPT_STEP: &str = "script a { run = \".conductor/scripts/a.sh\" }";

/// A workflow of one script, which appends a line to `ran` each time it runs.
fn script_params(e: &Env) -> WorkflowExecStandalone {
    use std::os::unix::fs::PermissionsExt;
    let ran = e.ws.path().join("ran");
    write(
        e,
        "scripts/a.sh",
        &format!("#!/bin/sh\necho ran >> '{}'\n", ran.display()),
    );
    std::fs::set_permissions(
        e.ws.path().join(".conductor/scripts/a.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    params(e, SCRIPT_STEP)
}

#[test]
fn a_pending_run_is_claimed_once_and_only_while_unowned() {
    let e = env();
    let c = conn(&e);
    let claimed = create_child_run(&c);
    assert!(claim_pending_run(&c, &claimed).unwrap());
    assert!(!claim_pending_run(&c, &claimed).unwrap());
    assert_eq!(run_status_of(&c, &claimed).as_deref(), Some("running"));

    for change in ["owner_token = 'someone'", "status = 'cancelled'"] {
        let run = create_child_run(&c);
        c.execute(
            &format!("UPDATE workflow_runs SET {change} WHERE id = ?1"),
            [&run],
        )
        .unwrap();
        let before = run_status_of(&c, &run);
        assert!(!claim_pending_run(&c, &run).unwrap(), "{change}");
        assert_eq!(run_status_of(&c, &run), before, "{change}");
    }
}

#[test]
fn a_created_run_waits_with_its_inputs_and_is_driven_once() {
    let e = env();
    let run_id = create_pending_run(&script_params(&e)).unwrap();

    let run = crate::workflow::get_workflow_run(&conn(&e), &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        run_status_of(&conn(&e), &run_id).as_deref(),
        Some("pending")
    );
    assert_eq!(run.inputs.get("who").map(String::as_str), Some("queue"));
    assert!(!e.ws.path().join("ran").exists());

    let first = drive_pending_run(&pending(&e, &run_id, None)).unwrap();
    assert!(first.expect("the run is driven").all_succeeded);
    let second = drive_pending_run(&pending(&e, &run_id, None)).unwrap();
    assert!(second.is_none());
    let ran = std::fs::read_to_string(e.ws.path().join("ran")).unwrap();
    assert_eq!(ran.lines().count(), 1);
}

#[test]
fn a_run_that_fails_after_its_row_is_written_is_marked_failed() {
    let e = env();
    let params = script_params(&e);
    conn(&e)
        .execute_batch(
            "CREATE TRIGGER no_inputs BEFORE UPDATE OF inputs ON workflow_runs \
             BEGIN SELECT RAISE(ABORT, 'boom'); END",
        )
        .unwrap();

    create_pending_run(&params).unwrap_err();

    let status: String = conn(&e)
        .query_row("SELECT status FROM workflow_runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "failed");
}

/// A run whose agent pool has no free place suspends, on its start and on a resume, and its
/// parent agent run stays open.
#[test]
fn a_run_with_a_full_pool_suspends_and_keeps_its_parent_open() {
    let e = env();
    write(&e, "agents/a.md", "---\nrole: actor\n---\nDo it.\n");
    let pool = PoolKey::new("agents");
    let run_id = create_pending_run(&params(&e, "call a")).unwrap();
    let store = SqlitePoolStore::open(&e.db_path, vec![PoolSpec::new("agents", 1)]).unwrap();
    // The queue creates the pool tables, not conductor's migrations.
    store.migrate().unwrap();
    store
        .acquire(
            &pool,
            &Holder::run("other", "step"),
            0,
            held_long(),
            t0(),
        )
        .unwrap()
        .expect("the only place");

    let parent_status = |c: &Connection| -> String {
        c.query_row(
            "SELECT a.status FROM agent_runs a JOIN workflow_runs r ON r.parent_run_id = a.id \
             WHERE r.id = ?1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap()
    };

    let started = drive_pending_run(&pending(&e, &run_id, Some(pool.clone())))
        .unwrap()
        .expect("the run is driven");
    assert!(started.suspended.is_some());
    assert_eq!(parent_status(&conn(&e)), "running");

    let resumed = resume_run_in_pools(
        &resume_params(&e, &run_id),
        &RunResume {
            reason: ResumeReason::Granted { pool: pool.clone() },
            pool_priority: 0,
            agent_pool: Some(pool),
            start_place: None,
            gate_place: None,
        },
    )
    .unwrap();
    assert!(resumed.suspended.is_some());
    assert_eq!(parent_status(&conn(&e)), "running");
}

/// A merge run whose child asks a person, and the item's place in the merge pool.
fn run_that_asks_in_a_child(
    e: &Env,
    before_the_gate: &str,
) -> (String, SqlitePoolStore, GatePlace) {
    write(
        e,
        "workflows/child.wf",
        &format!(
            "workflow child {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             {before_the_gate}\n gate human_approval {{ prompt = \"Go?\" timeout = \"1h\" }}\n}}\n"
        ),
    );
    let run_id = create_pending_run(&params(e, "call workflow child")).unwrap();
    let gate_place = GatePlace {
        pool: PoolKey::new("merge:r/main"),
        holder: Holder::queue_item("i1", "merge"),
        priority: 0,
    };
    let store = SqlitePoolStore::open(&e.db_path, vec![PoolSpec::new("merge:*", 1)]).unwrap();
    store.migrate().unwrap();
    store
        .acquire(
            &gate_place.pool,
            &gate_place.holder,
            0,
            held_long(),
            t0(),
        )
        .unwrap()
        .expect("the only place");
    (run_id, store, gate_place)
}

/// Run `drive`, which reaches a person's gate, and approve the gate once the merge place is
/// free. Returns whether the place was given back, and what `drive` returned.
fn approve_at_gate(
    e: &Env,
    store: &SqlitePoolStore,
    drive: impl FnOnce() -> bool + Send,
) -> (bool, bool) {
    use std::time::{Duration, Instant};
    std::thread::scope(|scope| {
        let run = scope.spawn(drive);
        let c = conn(e);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut gate: Option<String> = None;
        let mut given_back = false;
        while !given_back && !run.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            gate = c
                .query_row(
                    "SELECT id FROM workflow_run_steps WHERE role = 'gate' AND status = 'waiting'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            let pools = store.status(t0()).unwrap();
            given_back = gate.is_some() && pools.iter().all(|p| p.places.is_empty());
        }
        // Answered also when the place was kept, so that the run ends.
        if let Some(gate) = gate {
            crate::workflow::approve_gate(&c, &gate, "tester", None, None).unwrap();
        }
        (given_back, run.join().unwrap())
    })
}

/// A gate in a child run gives back the place of the item whose run the root is (#4085).
#[test]
fn a_child_run_at_a_gate_gives_the_items_place_back() {
    let e = env();
    let (run_id, store, gate_place) = run_that_asks_in_a_child(&e, "");
    let mut start = pending(&e, &run_id, Some(PoolKey::new(NO_AGENT_POOL)));
    start.start.gate_place = Some(gate_place);

    let (given_back, succeeded) = approve_at_gate(&e, &store, move || {
        let result = drive_pending_run(&start).unwrap();
        result.expect("the run is driven").all_succeeded
    });

    assert!(given_back, "the place must be free while the child waits");
    assert!(succeeded);
}

/// The same when a resume reaches the gate, in the child run it resumes.
#[test]
fn a_resumed_child_run_at_a_gate_gives_the_items_place_back() {
    let e = env();
    let ready = e.ws.path().join("ready");
    let (run_id, store, gate_place) = run_that_asks_in_a_child(
        &e,
        &format!("script ready {{ run = \"test -e '{}'\" }}", ready.display()),
    );
    let mut start = pending(&e, &run_id, Some(PoolKey::new(NO_AGENT_POOL)));
    start.start.gate_place = Some(gate_place.clone());
    let failed = drive_pending_run(&start).unwrap();
    assert!(!failed.expect("the run is driven").all_succeeded);

    std::fs::write(&ready, "").unwrap();
    let resume = resume_params(&e, &run_id);
    let pools = RunResume {
        reason: ResumeReason::Died,
        pool_priority: 0,
        agent_pool: Some(PoolKey::new(NO_AGENT_POOL)),
        start_place: None,
        gate_place: Some(gate_place),
    };
    let (given_back, succeeded) = approve_at_gate(&e, &store, move || {
        resume_run_in_pools(&resume, &pools).unwrap().all_succeeded
    });

    assert!(given_back, "the place must be free while the child waits");
    assert!(succeeded);
    let children: i64 = conn(&e)
        .query_row(
            "SELECT COUNT(*) FROM workflow_runs WHERE parent_workflow_run_id = ?1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(children, 1, "the child run is resumed, not started again");
}

pub(super) const VERIFY_STEP: &str = "script verify { run = \".conductor/scripts/verify.sh\" }";

/// Give the checkout at `root` a `verify.sh` that appends a line to `started` and ends once
/// `go` exists, and a `pipeline.toml` that gives the step `verify` the pool `simulator`.
pub(super) fn verify_in_a_pool(e: &Env, root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = root.join(".conductor/scripts/verify.sh");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    let shared = e.ws.path().display();
    // It gives up after a while, so that a failed test doesn't hang.
    let body = format!(
        "#!/bin/sh\necho ran >> '{shared}/started'\nn=0\n\
         while [ ! -e '{shared}/go' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done\n"
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join(crate::pipeline::pin::PIN_FILE),
        "[resources]\nverify = \"simulator\"\n",
    )
    .unwrap();
}

/// How often `verify.sh` was started.
pub(super) fn verifies_started(e: &Env) -> usize {
    std::fs::read_to_string(e.ws.path().join("started")).map_or(0, |text| text.lines().count())
}

fn resume_with_a_simulator(e: &Env, run_id: &str) -> bool {
    resume_with_a_place(e, run_id, "simulator")
}

fn resume_with_a_place(e: &Env, run_id: &str, pool: &str) -> bool {
    let pools = RunResume {
        reason: ResumeReason::Granted {
            pool: PoolKey::new(pool),
        },
        pool_priority: 0,
        agent_pool: Some(PoolKey::new("agent")),
        start_place: None,
        gate_place: None,
    };
    resume_run_in_pools(&resume_params(e, run_id), &pools)
        .unwrap()
        .all_succeeded
}

/// Two queued runs never run `verify` at once (#4094): the second is suspended, with no script
/// started, and goes on after the first one's. Nobody sized the pool, so it has one place.
#[test]
fn two_runs_take_turns_at_a_step_that_the_repo_gave_a_pool() {
    let e = env();
    let other = tempfile::tempdir().unwrap();
    let other_path = other.path().to_str().unwrap().to_string();
    crate::test_helpers::insert_test_worktree(&conn(&e), "w2", "r1", "feat-2", &other_path);
    verify_in_a_pool(&e, e.ws.path());
    verify_in_a_pool(&e, other.path());
    let first = create_pending_run(&params(&e, VERIFY_STEP)).unwrap();
    let second = create_pending_run(&WorkflowExecStandalone {
        worktree_id: Some("w2".to_string()),
        working_dir: other_path,
        ..params(&e, VERIFY_STEP)
    })
    .unwrap();
    let store = SqlitePoolStore::open(&e.db_path, Vec::new()).unwrap();
    store.migrate().unwrap();
    let agent = Some(PoolKey::new("agent"));

    std::thread::scope(|scope| {
        let start = pending(&e, &first, agent.clone());
        let verifying = scope.spawn(move || {
            let result = drive_pending_run(&start).unwrap();
            result.expect("the run is driven").all_succeeded
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while verifies_started(&e) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let waits = drive_pending_run(&pending(&e, &second, agent.clone())).unwrap();
        let started = verifies_started(&e);
        std::fs::write(e.ws.path().join("go"), "").unwrap();
        assert!(verifying.join().unwrap());
        let suspended = waits.expect("the run is driven").suspended;
        let suspended = suspended.expect("it waits");
        assert_eq!(suspended.pool().expect("a pool wait").as_str(), "simulator");
        assert_eq!(started, 1, "only the first run's script was started");
    });
    assert_eq!(
        run_status_of(&conn(&e), &second).as_deref(),
        Some("waiting")
    );

    assert!(resume_with_a_simulator(&e, &second));
    assert_eq!(verifies_started(&e), 2);
}

/// The step is in a child workflow, as in `ticket-to-pr`.
#[test]
fn a_child_runs_step_waits_for_the_pool_the_repo_gave_it() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    write(
        &e,
        "workflows/child.wf",
        &format!(
            "workflow child {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             {VERIFY_STEP}\n}}\n"
        ),
    );
    let run_id = create_pending_run(&params(&e, "call workflow child")).unwrap();
    let simulator = PoolKey::new("simulator");
    let store = SqlitePoolStore::open(&e.db_path, vec![PoolSpec::new("simulator", 1)]).unwrap();
    store.migrate().unwrap();
    let holder = Holder::run("other", "verify");
    let taken = store
        .acquire(
            &simulator,
            &holder,
            0,
            held_long(),
            t0(),
        )
        .unwrap()
        .expect("the only place");

    let start = pending(&e, &run_id, Some(PoolKey::new("agent")));
    let waits = drive_pending_run(&start).unwrap();
    assert!(waits.expect("the run is driven").suspended.is_some());
    assert_eq!(verifies_started(&e), 0);

    assert!(store.release(&taken).unwrap().is_applied());
    assert!(resume_with_a_simulator(&e, &run_id));
    assert_eq!(verifies_started(&e), 1);
}

/// The waits of `run_id` in runkon's table, as `(kind, detail, whether it ended)`.
fn waits_of(e: &Env, run_id: &str) -> Vec<(String, String, bool)> {
    crate::db::query_collect(
        &conn(e),
        "SELECT kind, detail, ended_at IS NOT NULL FROM workflow_run_waits WHERE run_id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// runkon's store records a run's wait for a place, and conductor doesn't record it again (#4286).
#[test]
fn a_wait_for_an_agent_place_is_one_pool_wait_and_not_working_time() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(
        e.ws.path().join(crate::pipeline::pin::PIN_FILE),
        "[resources]\nverify = \"agent\"\n",
    )
    .unwrap();
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    let run_id = create_pending_run(&params(&e, VERIFY_STEP)).unwrap();
    let agent = PoolKey::new("agent");
    let store = SqlitePoolStore::open(&e.db_path, vec![PoolSpec::new("agent", 1)]).unwrap();
    store.migrate().unwrap();
    let holder = Holder::run("other", "implement");
    let taken = store
        .acquire(&agent, &holder, 0, held_long(), t0())
        .unwrap()
        .expect("the only place");

    let waits = drive_pending_run(&pending(&e, &run_id, Some(agent))).unwrap();
    let suspended = waits.expect("the run is driven").suspended;
    let suspended = suspended.expect("it waits");
    assert_eq!(suspended.pool().expect("a pool wait").as_str(), "agent");
    let pool_wait = |ended| ("pool".to_string(), "agent".to_string(), ended);
    assert_eq!(waits_of(&e, &run_id), [pool_wait(false)]);

    // It started 61 minutes ago and has waited for 60 of them. The real clock, because runkon's
    // engine ends the wait and the run at the real clock, which the test can't set. Only the
    // difference of the two counts, which a step of the clock moves both of.
    let ago = |minutes| (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
    let c = conn(&e);
    c.execute("UPDATE workflow_runs SET started_at = ?1", [ago(61)])
        .unwrap();
    c.execute("UPDATE workflow_run_waits SET started_at = ?1", [ago(60)])
        .unwrap();

    assert!(store.release(&taken).unwrap().is_applied());
    assert!(resume_with_a_place(&e, &run_id, "agent"));
    assert_eq!(waits_of(&e, &run_id), [pool_wait(true)]);
    let run = crate::workflow::get_workflow_run(&c, &run_id)
        .unwrap()
        .unwrap();
    let active = run.figures.active_duration_ms.expect("the run has ended");
    let minute = 60_000;
    assert!((minute..30 * minute).contains(&active), "{active} ms");
}

/// A step in the `external` pool (#4274) runs at once, and runkon records its time as one wait on
/// an outside source. Nobody sized the pool.
#[test]
fn a_step_in_the_external_pool_is_one_external_wait() {
    let e = env();
    verify_in_a_pool(&e, e.ws.path());
    std::fs::write(
        e.ws.path().join(crate::pipeline::pin::PIN_FILE),
        "[resources]\nverify = \"external\"\n",
    )
    .unwrap();
    std::fs::write(e.ws.path().join("go"), "").unwrap();
    let run_id = create_pending_run(&params(&e, VERIFY_STEP)).unwrap();
    let store = SqlitePoolStore::open(&e.db_path, Vec::new()).unwrap();
    store.migrate().unwrap();

    let waits = drive_pending_run(&pending(&e, &run_id, Some(PoolKey::new("agent")))).unwrap();
    assert!(waits.expect("the run is driven").suspended.is_none());
    assert_eq!(verifies_started(&e), 1);
    let external = ("external".to_string(), "external".to_string(), true);
    assert_eq!(waits_of(&e, &run_id), [external]);
    let status = store.status(t0()).unwrap();
    let pool = status.iter().find(|s| s.pool.as_str() == "external");
    let pool = pool.expect("the run recorded the pool");
    assert!(pool.external && pool.places.is_empty(), "{pool:?}");
}

/// The snapshot of a run has the pool, and is the definition as it is without `[resources]`.
#[test]
fn only_a_repo_with_resources_gets_another_definition_snapshot() {
    let snapshot = |e: &Env, params: &WorkflowExecStandalone| {
        let run_id = create_pending_run(params).unwrap();
        let run = crate::workflow::get_workflow_run(&conn(e), &run_id);
        run.unwrap().unwrap().definition_snapshot.clone().unwrap()
    };
    let plain = env();
    let without = script_params(&plain);
    let written = serde_json::to_string(&without.workflow).unwrap();
    assert_eq!(snapshot(&plain, &without), written);

    let pooled = env();
    verify_in_a_pool(&pooled, pooled.ws.path());
    let with = snapshot(&pooled, &params(&pooled, VERIFY_STEP));
    let def: runkon_flow::dsl::WorkflowDef = serde_json::from_str(&with).unwrap();
    let scripts = crate::workflow::batch_validate::script_nodes(&def);
    assert_eq!(scripts[0].resource.as_deref(), Some("simulator"));
}

/// Without `[resources]` the base's `verify` takes a `compute` place (#4189). The repo's table and
/// the workflow file's own `resource` win over that default.
#[test]
fn a_base_step_takes_compute_unless_the_repo_or_the_file_names_another_pool() {
    // A fresh checkout for each run: one worktree has one active run.
    let resource_of = |repo_table: bool, body: &str| {
        let e = env();
        verify_in_a_pool(&e, e.ws.path());
        if !repo_table {
            std::fs::remove_file(e.ws.path().join(crate::pipeline::pin::PIN_FILE)).unwrap();
        }
        let run_id = create_pending_run(&params(&e, body)).unwrap();
        let run = crate::workflow::get_workflow_run(&conn(&e), &run_id);
        let snapshot = run.unwrap().unwrap().definition_snapshot.clone().unwrap();
        let def: runkon_flow::dsl::WorkflowDef = serde_json::from_str(&snapshot).unwrap();
        let resource = crate::workflow::batch_validate::script_nodes(&def)[0]
            .resource
            .clone();
        resource
    };
    let compute = crate::queue::runkon::item::COMPUTE_POOL;
    let own = "script verify { run = \".conductor/scripts/verify.sh\" resource = \"x\" }";

    assert_eq!(resource_of(false, VERIFY_STEP).as_deref(), Some(compute));
    assert_eq!(resource_of(false, own).as_deref(), Some("x"));
    assert_eq!(resource_of(true, VERIFY_STEP).as_deref(), Some("simulator"));
    assert_eq!(resource_of(true, own).as_deref(), Some("x"));
}
