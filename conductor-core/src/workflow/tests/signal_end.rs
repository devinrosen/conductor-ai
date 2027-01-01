//! A check that a machine's shutdown stopped (#4767), through conductor's persistence and the
//! engine's script executor: the step a SIGTERM ended is recorded only after a wait
//! (runkon#527), so an engine the same shutdown stops leaves it `running`. A resume after the
//! restart, as the queue runner makes one for a dead engine (`ResumeReason::Died`), runs the check
//! again, and the fix step that a failed check would start never runs. A person's cancel during
//! the wait ends the run at once.
//!
//! The first engine stands for the one the shutdown stops: it runs on its own thread with a
//! wait far longer than the test. Its run is taken over in the wait as the queue does for a dead
//! engine, once the lease ran out.

use std::time::{Duration, Instant};

use runkon_queue::{ResumeReason, RunResume};

use super::stop::{conn, env, script_step, steps_named, wf, write_script, Env};
use super::*;
use crate::workflow::types::WorkflowResumeStandalone;

/// A wait far longer than the test: a step that waited would not end in time.
const LONG_WAIT: Duration = Duration::from_secs(60);
/// The most a test waits for the engine to do what it must.
const DEADLINE: Duration = Duration::from_secs(40);
/// Time for an engine that doesn't wait to record the step, before a test checks it didn't.
const SETTLE: Duration = Duration::from_millis(500);

/// Clears a run's wait override when the test ends, however it ends.
struct WaitOverride(String);

impl WaitOverride {
    fn set(run_id: &str, wait: Duration) -> Self {
        runkon_flow::test_helpers::set_signal_end_wait(run_id, wait);
        Self(run_id.to_string())
    }
}

impl Drop for WaitOverride {
    fn drop(&mut self) {
        runkon_flow::test_helpers::clear_signal_end_wait(&self.0);
    }
}

fn file(e: &Env, name: &str) -> std::path::PathBuf {
    e.ws.path().join(name)
}

/// `check` counts its runs in `count` and writes its pid to `pid`. The first time, it waits for
/// `go` and then ends itself with SIGTERM, as the shutdown ends it; after that it passes. `fix`,
/// the step a failed check starts (the fix agent's place), appends to `fixed`.
fn write_scripts(e: &Env) {
    write_script(
        e,
        "check",
        &format!(
            "echo ran >> '{count}'\n\
             echo $$ > '{pid}'\n\
             if [ ! -f '{first}' ]; then\n\
             touch '{first}'\n\
             while [ ! -f '{go}' ]; do sleep 0.05; done\n\
             kill -TERM $$\n\
             sleep 5\n\
             fi\n\
             exit 0\n",
            count = file(e, "count").display(),
            pid = file(e, "pid").display(),
            first = file(e, "first-done").display(),
            go = file(e, "go").display(),
        ),
    );
    write_script(
        e,
        "fix",
        &format!("echo fixed >> '{}'\n", file(e, "fixed").display()),
    );
}

fn def() -> runkon_flow::dsl::WorkflowDef {
    let body = format!(
        "{}\n if check.has_failures {{\n{}\n }}",
        script_step("check"),
        script_step("fix")
    );
    runkon_flow::dsl::parse_workflow_str(&wf("restart", &body), "<test>").unwrap()
}

fn runs_of_check(e: &Env) -> usize {
    std::fs::read_to_string(file(e, "count"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

/// Whether the process whose pid is in `pid` has been reaped.
fn reaped(e: &Env) -> bool {
    let Some(pid) = std::fs::read_to_string(file(e, "pid"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true);
    !alive
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

type EngineThread = std::thread::JoinHandle<crate::error::Result<crate::workflow::WorkflowResult>>;

/// The engine the shutdown stops, on its own thread, with its run.
struct FirstEngine {
    run_id: String,
    handle: EngineThread,
    _wait: WaitOverride,
}

/// Start the workflow on the first engine and let `check` end itself by SIGTERM once the run
/// waits far longer than the test after a signal end. Returns once the check's process is gone.
fn start_and_end_the_check(e: &Env) -> FirstEngine {
    write_scripts(e);
    let (handle, run_id) =
        super::gates::spawn_standalone_in(def(), e.ws.path(), &e.db_path, Some(("w1", "r1")));
    let wait = WaitOverride::set(&run_id, LONG_WAIT);
    std::fs::write(file(e, "go"), "").unwrap();
    wait_until("the check's end", || reaped(e));
    FirstEngine {
        run_id,
        handle,
        _wait: wait,
    }
}

/// The check ended but nothing was recorded: its row is `running`, `fix` never started, and the
/// first engine is still in the wait.
fn assert_left_running(e: &Env, first: &FirstEngine) {
    std::thread::sleep(SETTLE);
    assert!(
        !first.handle.is_finished(),
        "the first engine is in the wait"
    );
    let check = steps_named(e, &first.run_id, "check");
    assert_eq!(check.len(), 1, "{check:?}");
    assert_eq!(check[0].status, WorkflowStepStatus::Running, "{check:?}");
    assert!(steps_named(e, &first.run_id, "fix").is_empty());
    let run = crate::workflow::get_workflow_run(&conn(e), &first.run_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, WorkflowRunStatus::Running);
}

/// Wait for the first engine's thread to end, and take what it returned.
fn join(first: FirstEngine) -> crate::error::Result<crate::workflow::WorkflowResult> {
    wait_until("the first engine's end", || first.handle.is_finished());
    first.handle.join().unwrap()
}

fn resume_params(e: &Env, run_id: &str) -> WorkflowResumeStandalone {
    WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: run_id.to_string(),
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        branch_build: None,
        shutdown: None,
        event_sinks: Vec::new(),
        usage_admission: Default::default(),
    }
}

#[test]
fn a_check_stopped_by_sigterm_with_its_engine_resumes_at_the_check_and_no_fix_runs() {
    let e = env();
    let first = start_and_end_the_check(&e);
    assert_left_running(&e, &first);

    // The shutdown stopped the first engine: its lease runs out, and the queue runner resumes
    // the run as one whose engine died.
    conn(&e)
        .execute(
            "UPDATE workflow_runs SET owner_token = 'stopped-engine', \
             lease_until = datetime('now', '-60 seconds') WHERE id = ?1",
            [&first.run_id],
        )
        .unwrap();
    let resumed = crate::workflow::resume_run_in_pools(
        &resume_params(&e, &first.run_id),
        &RunResume {
            reason: ResumeReason::Died,
            pool_priority: 0,
            agent_pool: None,
            start_place: None,
            gate_place: None,
        },
    )
    .unwrap();
    let run_id = first.run_id.clone();
    // The first engine lost the run, so its wait ends and it writes nothing more.
    let _ = join(first);

    assert!(resumed.all_succeeded, "the resumed run succeeded");
    assert_eq!(runs_of_check(&e), 2, "the resume ran the check again");
    let check = steps_named(&e, &run_id, "check");
    assert!(
        check
            .iter()
            .any(|s| s.status == WorkflowStepStatus::Completed),
        "the check ran again and passed: {check:?}"
    );
    assert!(
        check.iter().all(|s| s.status != WorkflowStepStatus::Failed
            || s.step_error
                .as_deref()
                .is_some_and(|e| e.starts_with("interrupted:"))),
        "the interrupted check isn't a failure: {check:?}"
    );
    assert!(steps_named(&e, &run_id, "fix").is_empty());
    assert!(!file(&e, "fixed").exists(), "no fix ran");
    let run = crate::workflow::get_workflow_run(&conn(&e), &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, WorkflowRunStatus::Completed);
}

#[test]
fn a_persons_cancel_during_the_signal_wait_ends_the_run_at_once() {
    let e = env();
    let first = start_and_end_the_check(&e);
    assert_left_running(&e, &first);

    let cancelled_at = Instant::now();
    crate::workflow::cancel_run(&conn(&e), &first.run_id, "Cancelled by user").unwrap();
    let run_id = first.run_id.clone();
    let _ = join(first);

    let took = cancelled_at.elapsed();
    assert!(took < LONG_WAIT / 2, "the cancel waited {took:?}");
    let run = crate::workflow::get_workflow_run(&conn(&e), &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, WorkflowRunStatus::Cancelled);
    assert_eq!(runs_of_check(&e), 1, "the check didn't run again");
    assert!(steps_named(&e, &run_id, "fix").is_empty());
    assert!(!file(&e, "fixed").exists(), "no fix ran");
}
