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
    _tmp: tempfile::NamedTempFile,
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
