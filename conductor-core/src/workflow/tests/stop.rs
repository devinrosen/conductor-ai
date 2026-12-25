//! Stopped runs and loop cost ceilings through conductor's SQLite persistence (#3747).
//!
//! A script that writes `FLOW_STOP: <reason>` stops its run; a stopped child stops its
//! parent unless `on_child_stop = continue`; resuming the parent re-runs the child's
//! stopping step; a loop that leaves on `max_cost_usd` with `on_max_cost = continue` writes
//! its `loop` row; `workflow wait` reports `stopped` for a real stop and for a legacy
//! `conductor-stop:` run.

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

struct Env {
    _tmp: TestDb,
    db_path: std::path::PathBuf,
    ws: tempfile::TempDir,
}

fn env() -> Env {
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".conductor/workflows")).unwrap();
    // Point the registered repo and worktree at the workspace, so a resume finds the scripts.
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

fn ws_str(e: &Env) -> String {
    e.ws.path().to_str().unwrap().to_string()
}

fn write_script(e: &Env, name: &str, body: &str) {
    let path =
        e.ws.path()
            .join(".conductor/scripts")
            .join(format!("{name}.sh"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

fn script_step(name: &str) -> String {
    format!(" script {name} {{ run = \".conductor/scripts/{name}.sh\" }}")
}

fn write_workflow(e: &Env, name: &str, body: &str) {
    std::fs::write(
        e.ws.path()
            .join(".conductor/workflows")
            .join(format!("{name}.wf")),
        wf(name, body),
    )
    .unwrap();
}

fn run(e: &Env, name: &str, body: &str) {
    let def = runkon_flow::dsl::parse_workflow_str(&wf(name, body), "<test>").unwrap();
    let ws = ws_str(e);
    let params = WorkflowExecStandalone {
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(e.db_path.clone()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    };
    // A stopped or failed run may come back as Ok with all_succeeded = false or as an
    // error; the assertions read the stored rows either way.
    let _ = crate::workflow::execute_workflow_standalone(&params);
}

fn conn(e: &Env) -> rusqlite::Connection {
    crate::db::open_database(&e.db_path).unwrap()
}

fn run_ids_of(e: &Env, workflow: &str) -> Vec<String> {
    let c = conn(e);
    let mut stmt = c
        .prepare("SELECT id FROM workflow_runs WHERE workflow_name = ?1 ORDER BY id")
        .unwrap();
    stmt.query_map([workflow], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
}

fn run_of(e: &Env, workflow: &str) -> ConductorWorkflowRun {
    let ids = run_ids_of(e, workflow);
    assert_eq!(ids.len(), 1, "one run of {workflow}: {ids:?}");
    crate::workflow::get_workflow_run(&conn(e), &ids[0])
        .unwrap()
        .expect("run row")
}

fn steps_named(e: &Env, run_id: &str, step: &str) -> Vec<WorkflowRunStep> {
    crate::workflow::get_workflow_steps(&conn(e), run_id)
        .unwrap()
        .into_iter()
        .filter(|s| s.step_name == step)
        .collect()
}

fn wait_outcome(e: &Env, run_id: &str) -> (WaitOutcome, Option<String>) {
    let opts = WaitOptions {
        timeout: Some(std::time::Duration::from_secs(10)),
        poll_interval: std::time::Duration::from_millis(20),
        ..WaitOptions::default()
    };
    let summary = crate::workflow::wait_for_workflow_run(&conn(e), run_id, &opts).unwrap();
    (summary.outcome, summary.stop_reason)
}

const STOP_X: &str = "echo 'working' >&2\necho 'FLOW_STOP: x' >&2\nexit 1\n";

#[test]
fn a_flow_stop_script_ends_the_run_stopped_with_its_reason() {
    let e = env();
    write_script(&e, "check", STOP_X);
    write_script(&e, "after", "exit 0\n");
    run(
        &e,
        "solo",
        &format!("{}\n{}", script_step("check"), script_step("after")),
    );

    let r = run_of(&e, "solo");
    assert_eq!(r.status, WorkflowRunStatus::Stopped);
    assert_eq!(r.error.as_deref(), Some("x"));
    assert_eq!(r.stop_reason.as_deref(), Some("x"));

    let check = steps_named(&e, &r.id, "check");
    assert_eq!(check.len(), 1, "{check:?}");
    assert_eq!(check[0].status, WorkflowStepStatus::Stopped);
    assert!(
        steps_named(&e, &r.id, "after").is_empty(),
        "nothing runs after a stop"
    );

    let class = crate::workflow::classify_run(&conn(&e), &r.id).unwrap();
    assert_eq!(
        class,
        RunClass::Stopped {
            reason: "x".to_string()
        }
    );
    let (outcome, reason) = wait_outcome(&e, &r.id);
    assert_eq!(outcome, WaitOutcome::Stopped);
    assert_eq!(outcome.exit_code(), 1);
    assert_eq!(reason.as_deref(), Some("x"));
}

#[test]
fn workflow_wait_reports_a_legacy_conductor_stop_run_as_stopped() {
    let e = env();
    write_script(&e, "check", "echo 'conductor-stop: y' >&2\nexit 1\n");
    run(&e, "legacy", &script_step("check"));

    let r = run_of(&e, "legacy");
    // Not translated: the engine records a plain failure.
    assert_eq!(r.status, WorkflowRunStatus::Failed);
    assert_eq!(r.stop_reason.as_deref(), Some("y"));
    let (outcome, reason) = wait_outcome(&e, &r.id);
    assert_eq!(outcome, WaitOutcome::Stopped);
    assert_eq!(outcome.exit_code(), 1);
    assert_eq!(reason.as_deref(), Some("y"));
}

#[test]
fn a_stopped_child_stops_its_parent() {
    let e = env();
    write_script(&e, "check", STOP_X);
    write_script(&e, "after", "exit 0\n");
    write_workflow(&e, "child", &script_step("check"));
    run(
        &e,
        "parent",
        &format!(" call workflow child\n{}", script_step("after")),
    );

    let parent = run_of(&e, "parent");
    let child = run_of(&e, "child");
    assert_eq!(child.status, WorkflowRunStatus::Stopped);
    assert_eq!(parent.status, WorkflowRunStatus::Stopped);
    assert_eq!(parent.stop_reason.as_deref(), Some("x"));

    let call = steps_named(&e, &parent.id, "workflow:child");
    assert_eq!(call.len(), 1, "{call:?}");
    assert_eq!(call[0].status, WorkflowStepStatus::Stopped);
    assert_eq!(call[0].child_run_id.as_deref(), Some(child.id.as_str()));
    assert!(steps_named(&e, &parent.id, "after").is_empty());

    let (outcome, reason) = wait_outcome(&e, &parent.id);
    assert_eq!(outcome, WaitOutcome::Stopped);
    assert_eq!(reason.as_deref(), Some("x"));
}

#[test]
fn on_child_stop_continue_skips_the_call_and_the_parent_goes_on() {
    let e = env();
    write_script(&e, "check", STOP_X);
    write_script(&e, "after", "exit 0\n");
    write_workflow(&e, "child", &script_step("check"));
    run(
        &e,
        "parent",
        &format!(
            " call workflow child {{ on_child_stop = continue }}\n{}",
            script_step("after")
        ),
    );

    let parent = run_of(&e, "parent");
    assert_eq!(parent.status, WorkflowRunStatus::Completed);
    let call = steps_named(&e, &parent.id, "workflow:child");
    assert_eq!(call.len(), 1, "{call:?}");
    assert_eq!(call[0].status, WorkflowStepStatus::Skipped);
    let after = steps_named(&e, &parent.id, "after");
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].status, WorkflowStepStatus::Completed);
}

#[test]
fn resuming_the_parent_reruns_the_childs_stopping_step() {
    let e = env();
    let flag = e.ws.path().join("fixed");
    // Stops the first time (and records that it did); completes once the flag exists.
    write_script(
        &e,
        "check",
        &format!(
            "if [ -f '{f}' ]; then exit 0; fi\ntouch '{f}'\necho 'FLOW_STOP: x' >&2\nexit 1\n",
            f = flag.display()
        ),
    );
    write_script(&e, "after", "exit 0\n");
    write_workflow(&e, "child", &script_step("check"));
    run(
        &e,
        "parent",
        &format!(" call workflow child\n{}", script_step("after")),
    );
    let parent = run_of(&e, "parent");
    assert_eq!(parent.status, WorkflowRunStatus::Stopped);
    let child = run_of(&e, "child");

    let params = WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: parent.id.clone(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: vec![],
        usage_admission: crate::workflow::UsageAdmission::Skip,
    };
    let _ = crate::workflow::resume_workflow_standalone(&params);

    let parent = crate::workflow::get_workflow_run(&conn(&e), &parent.id)
        .unwrap()
        .unwrap();
    assert_eq!(parent.status, WorkflowRunStatus::Completed);
    // The stopped child is resumed, not replaced.
    assert_eq!(run_ids_of(&e, "child"), vec![child.id.clone()]);
    let child = crate::workflow::get_workflow_run(&conn(&e), &child.id)
        .unwrap()
        .unwrap();
    assert_eq!(child.status, WorkflowRunStatus::Completed);
    let checks: Vec<_> = steps_named(&e, &child.id, "check")
        .into_iter()
        .map(|s| s.status)
        .collect();
    assert_eq!(
        checks,
        vec![WorkflowStepStatus::Stopped, WorkflowStepStatus::Completed],
        "the stopping step runs again on resume"
    );
    let after = steps_named(&e, &parent.id, "after");
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].status, WorkflowStepStatus::Completed);
}

/// A run stopped by a `FLOW_STOP:` script stays resumable with runkon 0.17 (runkon#279): a
/// resume re-runs the stopping step, and the run completes once its cause is fixed (#3982).
#[test]
fn resuming_a_stopped_run_reruns_its_stopping_step() {
    let e = env();
    let flag = e.ws.path().join("fixed");
    write_script(
        &e,
        "check",
        &format!(
            "if [ -f '{f}' ]; then exit 0; fi\ntouch '{f}'\necho 'FLOW_STOP: x' >&2\nexit 1\n",
            f = flag.display()
        ),
    );
    run(&e, "solo", &script_step("check"));
    let stopped = run_of(&e, "solo");
    assert_eq!(stopped.status, WorkflowRunStatus::Stopped);

    let params = WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: stopped.id.clone(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: vec![],
        usage_admission: crate::workflow::UsageAdmission::Skip,
    };
    let _ = crate::workflow::resume_workflow_standalone(&params);

    let resumed = crate::workflow::get_workflow_run(&conn(&e), &stopped.id)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.status, WorkflowRunStatus::Completed);
    let checks: Vec<_> = steps_named(&e, &stopped.id, "check")
        .into_iter()
        .map(|s| s.status)
        .collect();
    assert_eq!(
        checks,
        vec![WorkflowStepStatus::Stopped, WorkflowStepStatus::Completed],
        "the stopping step runs again on resume"
    );
}

// ---------------------------------------------------------------------------
// Loop cost ceiling
// ---------------------------------------------------------------------------

/// Reports `cost` (when set) and `markers` on every run, and counts its runs. Script
/// steps report no cost, so the ceiling test registers this action instead.
struct CostExecutor {
    name: &'static str,
    cost: Option<f64>,
    markers: Vec<String>,
    runs: Arc<AtomicUsize>,
}

impl runkon_flow::traits::action_executor::ActionExecutor for CostExecutor {
    fn name(&self) -> &str {
        self.name
    }

    fn execute(
        &self,
        _ctx: &dyn runkon_flow::traits::run_context::RunContext,
        _info: &runkon_flow::traits::action_executor::StepInfo,
        _params: &runkon_flow::traits::action_executor::ActionParams,
    ) -> runkon_flow::engine_error::Result<runkon_flow::traits::action_executor::ActionOutput> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let mut metadata = HashMap::new();
        if let Some(cost) = self.cost {
            metadata.insert(
                runkon_flow::constants::metadata_keys::COST_USD.to_string(),
                cost.to_string(),
            );
        }
        Ok(runkon_flow::traits::action_executor::ActionOutput {
            markers: self.markers.clone(),
            metadata,
            ..Default::default()
        })
    }
}

#[test]
fn a_loop_over_its_cost_ceiling_with_continue_writes_its_loop_row() {
    use runkon_flow::traits::action_executor::{ActionExecutor, ActionRegistry};
    use runkon_flow::traits::persistence::prelude::*;
    use runkon_flow::traits::persistence::NewRun;

    let db = setup_db();
    let parent = crate::agent::AgentManager::new(&db)
        .create_run(Some("w1"), "workflow", None)
        .unwrap();
    let shared = Arc::new(Mutex::new(db));
    let persistence = Arc::new(
        crate::workflow::persistence_sqlite::SqliteWorkflowPersistence::from_shared_connection(
            Arc::clone(&shared),
        ),
    );

    let review = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(AtomicUsize::new(0));
    let executors = || -> Vec<Box<dyn ActionExecutor>> {
        vec![
            Box::new(CostExecutor {
                name: "review",
                cost: Some(3.0),
                markers: vec!["blocking".to_string()],
                runs: Arc::clone(&review),
            }),
            Box::new(CostExecutor {
                name: "notify",
                cost: None,
                markers: vec![],
                runs: Arc::clone(&notify),
            }),
        ]
    };

    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "budget",
            r#" do {
    max_iterations = 10
    max_cost_usd = 5
    on_max_cost = continue
    call review
  } while review.blocking
  if review.over_budget {
    call notify
  }"#,
        ),
        "<test>",
    )
    .unwrap();
    let engine = executors()
        .into_iter()
        .fold(runkon_flow::FlowEngineBuilder::new(), |b, x| b.action(x))
        .build()
        .unwrap();
    let run = persistence
        .create_run(
            NewRun {
                workflow_name: "budget".to_string(),
                parent_run_id: parent.id,
                dry_run: false,
                trigger: "manual".to_string(),
                definition_snapshot: None,
                parent_workflow_run_id: None,
            },
            chrono::Utc::now(),
        )
        .unwrap();
    let mut state = runkon_flow::test_helpers::make_test_execution_state(
        Arc::clone(&persistence) as Arc<dyn WorkflowPersistence>,
        run.id.clone(),
    );
    state.workflow_name = "budget".to_string();
    state.action_registry = Arc::new(ActionRegistry::from_executors(
        executors()
            .into_iter()
            .map(|x| (x.name().to_string(), x))
            .collect(),
        None,
    ));
    let result = engine.run(&def, &mut state);
    let stored_error = persistence
        .get_run(&run.id)
        .ok()
        .flatten()
        .and_then(|r| r.error);
    let result = result.unwrap_or_else(|e| {
        panic!("the run completes: engine error {e}; stored run error {stored_error:?}")
    });
    assert!(result.all_succeeded);
    // Two iterations ($6 > $5), then the over-budget branch.
    assert_eq!(review.load(Ordering::SeqCst), 2);
    assert_eq!(notify.load(Ordering::SeqCst), 1);

    let conn = shared.lock().unwrap();
    let (role, status, markers): (String, String, Option<String>) = conn
        .query_row(
            "SELECT role, status, markers_out FROM workflow_run_steps \
             WHERE workflow_run_id = ?1 AND step_name = ?2",
            rusqlite::params![run.id, "review.blocking:over_budget"],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the loop records its over-budget row");
    assert_eq!(role, runkon_flow::constants::STEP_ROLE_LOOP);
    assert_eq!(status, "completed");
    assert_eq!(markers.as_deref(), Some(r#"["over_budget"]"#));
}

/// Cancelling a run during a step with retries starts no further attempt (runkon/runkon#301).
#[test]
fn cancelling_a_run_during_a_step_with_retries_starts_no_retry() {
    let e = env();
    let attempts = e.ws.path().join("attempts");
    let release = e.ws.path().join("release");
    // Waits for the release file, for about 30 seconds at most, then fails.
    write_script(
        &e,
        "flaky",
        &format!(
            "echo attempt >> '{}'\nn=0\n\
             while [ ! -f '{}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done\nexit 1\n",
            attempts.display(),
            release.display()
        ),
    );
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "retrying",
            " script flaky { run = \".conductor/scripts/flaky.sh\" retries = 2 }",
        ),
        "<test>",
    )
    .unwrap();
    let (engine, run_id) = super::gates::spawn_standalone(def, e.ws.path(), &e.db_path);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !attempts.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first attempt never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    crate::workflow::cancel_run(&conn(&e), &run_id, "Cancelled by user").unwrap();
    std::fs::write(&release, "").unwrap();
    // A cancelled run comes back as an error or as a failed result; the rows decide.
    let _ = engine.join().unwrap();

    let ran = std::fs::read_to_string(&attempts).unwrap();
    assert_eq!(ran.lines().count(), 1, "one attempt: {ran:?}");
    let steps = steps_named(&e, &run_id, "flaky");
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0].status, WorkflowStepStatus::Failed);
    let run = run_of(&e, "retrying");
    assert_eq!(run.status, WorkflowRunStatus::Cancelled);
    assert_eq!(run.result_summary.as_deref(), Some("Cancelled by user"));
}

// ---------------------------------------------------------------------------
// Pausing a run at its next step (#3911)
// ---------------------------------------------------------------------------

/// A run of `first`, `slow` and `after`, each counting its runs in a file; `slow` waits for
/// `release`: the run id, and the paths of `release` and the counts.
struct PausedRun {
    run_id: String,
    release: std::path::PathBuf,
    ran: std::path::PathBuf,
}

type Engine = std::thread::JoinHandle<crate::error::Result<crate::workflow::WorkflowResult>>;

/// Start the run, and return once `slow` runs.
fn start_three_step_run(e: &Env) -> (Engine, PausedRun) {
    let ran = e.ws.path().join("ran");
    let started = e.ws.path().join("slow-started");
    let release = e.ws.path().join("release");
    write_script(e, "first", &format!("echo first >> '{}'\n", ran.display()));
    write_script(
        e,
        "slow",
        &format!(
            "echo slow >> '{ran}'\ntouch '{started}'\nn=0\n\
             while [ ! -f '{release}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done\n",
            ran = ran.display(),
            started = started.display(),
            release = release.display()
        ),
    );
    write_script(e, "after", &format!("echo after >> '{}'\n", ran.display()));
    let body = format!(
        "{}\n{}\n{}",
        script_step("first"),
        script_step("slow"),
        script_step("after")
    );
    write_workflow(e, "pausable", &body);
    let def = runkon_flow::dsl::parse_workflow_str(&wf("pausable", &body), "<test>").unwrap();
    // With a worktree and a repo: a run without them waits for its places in its own process,
    // and a pause doesn't suspend it (#4416).
    let ws = ws_str(e);
    let params = WorkflowExecStandalone {
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        db_path: Some(e.db_path.clone()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig {
                poll_interval: std::time::Duration::from_millis(50),
                ..Default::default()
            },
        )
    };
    let engine: Engine =
        std::thread::spawn(move || crate::workflow::execute_workflow_standalone(&params));
    let conn = conn(e);
    let run_id = loop {
        if let Ok(id) = conn.query_row("SELECT id FROM workflow_runs LIMIT 1", [], |r| {
            r.get::<_, String>(0)
        }) {
            break id;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the step `slow` never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    (
        engine,
        PausedRun {
            run_id,
            release,
            ran,
        },
    )
}

/// Pause the run while `slow` runs, let `slow` end, and wait for the engine to return.
fn pause_mid_step(
    e: &Env,
) -> (
    PausedRun,
    crate::queue::RunPause,
    crate::workflow::WorkflowResult,
) {
    let (engine, run) = start_three_step_run(e);
    let answer = crate::queue::pause_run(&conn(e), &run.run_id, "devin", Some("upgrading"))
        .expect("the pause is asked for");
    std::fs::write(&run.release, "").unwrap();
    let result = engine.join().unwrap().expect("a paused run is no error");
    (run, answer, result)
}

fn ran_lines(run: &PausedRun) -> Vec<String> {
    std::fs::read_to_string(&run.ran)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Pausing a run mid-step lets the step finish, then the run is `paused` before its next step,
/// and its engine returns (the process ends).
#[test]
fn a_pause_mid_step_lets_the_step_finish_then_the_run_is_paused_at_its_next_step() {
    let e = env();
    let (run, answer, result) = pause_mid_step(&e);

    assert!(
        !answer.in_effect,
        "a running step finishes first: {answer:?}"
    );
    assert!(!answer.already_requested);
    assert_eq!(answer.step.as_deref(), Some("slow"), "{answer:?}");
    assert!(answer.message.contains("slow"), "{}", answer.message);

    // The engine returned: a pause suspends the run, it doesn't end or fail it.
    let suspended = result.suspended.as_ref().expect("the run suspended");
    assert_eq!(suspended.step, "after");
    assert!(
        matches!(
            &suspended.kind,
            runkon_flow::types::SuspensionKind::Paused { by, .. } if by == "devin"
        ),
        "{:?}",
        suspended.kind
    );
    let said = crate::workflow::result_wait(&result).expect("a wait");
    assert!(said.contains("paused before the step after"), "{said}");

    let stored = crate::workflow::get_workflow_run(&conn(&e), &run.run_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, WorkflowRunStatus::Waiting);
    match &stored.waiting_on {
        Some(runkon_flow::types::WaitingOn::Paused {
            by, reason, step, ..
        }) => {
            assert_eq!(by, "devin");
            assert_eq!(reason.as_deref(), Some("upgrading"));
            assert_eq!(step, "after");
        }
        other => panic!("the run waits on its pause: {other:?}"),
    }
    let slow = steps_named(&e, &run.run_id, "slow");
    assert_eq!(slow.len(), 1, "{slow:?}");
    assert_eq!(slow[0].status, WorkflowStepStatus::Completed);
    assert!(steps_named(&e, &run.run_id, "after").is_empty());
    assert_eq!(ran_lines(&run), vec!["first", "slow"]);
}

/// Resuming a paused run goes on from its next step and runs no finished step again.
#[test]
fn resuming_a_paused_run_goes_on_from_its_next_step_and_runs_no_finished_step_again() {
    let e = env();
    let (run, _, _) = pause_mid_step(&e);
    let params = WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: run.run_id.clone(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: vec![],
        usage_admission: crate::workflow::UsageAdmission::Skip,
    };
    let result = crate::workflow::resume_workflow_standalone(&params).expect("the resume runs");
    assert!(result.suspended.is_none(), "{:?}", result.suspended);

    let stored = crate::workflow::get_workflow_run(&conn(&e), &run.run_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, WorkflowRunStatus::Completed);
    assert!(stored.pause.is_none(), "the resume ends the pause request");
    assert_eq!(ran_lines(&run), vec!["first", "slow", "after"]);
    for step in ["first", "slow", "after"] {
        assert_eq!(steps_named(&e, &run.run_id, step).len(), 1, "{step}");
    }
}
