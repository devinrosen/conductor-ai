//! `conductor pipeline verify` in a script step passes on the events of the commands it runs
//! (#4760): a command's `progress` event is the step's progress until the command ends, its wait
//! reaches the step, and verify clears a wait the command leaves open. The run is driven by the
//! real detached engine, so the command reports through the real `RUNKON_EVENT`.
#![cfg(unix)]

use std::path::Path;

use assert_cmd::prelude::*;
use conductor_core::test_helpers::{git_fixture, open_test_db_file, write_fixture};
use conductor_core::workflow::{get_workflow_run, WorkflowRunStatus};
use serde_json::{json, Value};

use crate::common;

use common::conductor_cmd;
use common::engine::{
    create_queue_run, put_script, put_workflow, read_pid, wait_for, Engine, START_TIMEOUT,
};

const VERIFIER: &str = r#"workflow verifier {
  meta { trigger = "manual" targets = ["worktree"] }
  script verify {
    run = ".conductor/scripts/verify.sh"
  }
}
"#;

const MESSAGE: &str = "Allow access in the dialog on this Mac";

/// The second command, which waits for `../go2`; short enough that verify's label is all of it.
const SECOND: &str = "while [ ! -e ../go2 ]; do sleep 0.1; done";

/// The test stage's first command: it reports progress and a wait for a person through the event
/// command, then waits for `../go` and ends without clearing the wait.
fn first_command() -> String {
    format!(
        "event() {{ \"${{RUNKON_EVENT:-true}}\" \"$@\"; }}; \
         event progress 'UI tests' 1 3; \
         event wait person '{MESSAGE}'; \
         while [ ! -e ../go ]; do sleep 0.1; done"
    )
}

/// The built `conductor`. Under a nextest archive (CI's split Test jobs) the compile-time path is
/// the build job's and doesn't exist here: `NEXTEST_BIN_EXE_conductor` names the extracted copy.
fn built_exe() -> std::path::PathBuf {
    std::env::var_os("NEXTEST_BIN_EXE_conductor")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_conductor")))
}

/// A repo on `feat` off `main` whose test stage runs [`first_command`] and [`SECOND`]. The
/// workflow and its script are on `main` too, so the change is only `src/x.c`.
fn verify_checkout(checkout: &Path, pid: &Path) {
    git_fixture(checkout, &["init", "-q", "-b", "main"]);
    write_fixture(
        checkout,
        ".conductor/verify.toml",
        format!(
            "[commands]\ntest = [{}, {}]\n",
            json!(first_command()),
            json!(SECOND)
        ),
    );
    put_workflow(checkout, "verifier", VERIFIER);
    put_script(
        checkout,
        "verify.sh",
        &format!(
            "#!/bin/sh\necho $$ > '{pid}'\nexec '{conductor}' pipeline verify --stage test --base main --repo \"$PWD\"\n",
            pid = pid.display(),
            conductor = built_exe().display(),
        ),
    );
    write_fixture(checkout, "src/x.c", "int x;\n");
    git_fixture(checkout, &["add", "-A"]);
    git_fixture(checkout, &["commit", "-q", "-m", "base"]);
    git_fixture(checkout, &["checkout", "-q", "-b", "feat"]);
    write_fixture(checkout, "src/x.c", "int x = 1;\n");
    git_fixture(checkout, &["commit", "-q", "-am", "change"]);
}

/// The only step in the `steps` of `run-show --json`.
fn shown_step(home: &Path, run_id: &str) -> Value {
    let out = conductor_cmd(home)
        .args(["workflow", "run-show", run_id, "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let run: Value = serde_json::from_slice(&out).unwrap();
    run["steps"][0].clone()
}

#[test]
fn verify_passes_on_the_progress_and_the_wait_of_a_command_and_clears_the_wait() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("repo");
    std::fs::create_dir_all(&checkout).unwrap();
    let pid = home.path().join("script.pid");
    verify_checkout(&checkout, &pid);
    let db = home.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let run_id = create_queue_run(&conn, &db, &checkout, "verifier");
    let mut engine = Engine::start(home.path(), &db, &run_id, "verifier");
    let script = wait_for("the script starts", START_TIMEOUT, || read_pid(&pid));
    engine.guard_script(script);

    // The command's event is the step's progress, and its wait the step's.
    let step = wait_for("the command's wait reaches the step", START_TIMEOUT, || {
        Some(shown_step(home.path(), &run_id)).filter(|step| !step["script_wait"].is_null())
    });
    assert_eq!(step["script_wait"]["kind"], "person", "{step}");
    assert_eq!(step["script_wait"]["message"], MESSAGE, "{step}");
    let progress = json!({"doing": "UI tests", "done": 1, "total": 3});
    wait_for(
        "the command's progress is the step's",
        START_TIMEOUT,
        || (shown_step(home.path(), &run_id)["progress"] == progress).then_some(()),
    );
    // Verify's own line doesn't replace it while the command runs (its repeat is after 30 s).
    std::thread::sleep(std::time::Duration::from_secs(3));
    let step = shown_step(home.path(), &run_id);
    assert_eq!(step["progress"], progress, "{step}");

    // The command ends without clearing its wait: verify clears it, and the next command has
    // verify's line.
    std::fs::write(dir.path().join("go"), "").unwrap();
    let next = json!({ "doing": format!("test: {SECOND}") });
    let step = wait_for("verify clears the wait", START_TIMEOUT, || {
        Some(shown_step(home.path(), &run_id))
            .filter(|step| step["script_wait"].is_null() && step["progress"] == next)
    });
    assert_eq!(step["step_name"], "verify");

    // Let verify and its last command end, before the checkout goes.
    std::fs::write(dir.path().join("go2"), "").unwrap();
    wait_for("the run ends", START_TIMEOUT, || {
        let status = get_workflow_run(&conn, &run_id)
            .unwrap()
            .unwrap()
            .run
            .status;
        (!matches!(
            status,
            WorkflowRunStatus::Pending | WorkflowRunStatus::Running
        ))
        .then_some(())
    });
}
