//! A script step reports through `RUNKON_EVENT` that it waits for a person (#4616): the engine
//! gives the step the command, the call reaches the step's row, and `needs-you` and `run-show`
//! show the script's message until the script clears the wait. The run is driven by the real
//! detached engine, so that the command is the `conductor` binary under its other name.
#![cfg(unix)]

use std::path::Path;

use assert_cmd::prelude::*;
use conductor_core::test_helpers::open_test_db_file;
use serde_json::{json, Value};

use crate::common;

use common::conductor_cmd;
use common::engine::{
    create_queue_run, put_script, put_workflow, read_pid, wait_for, Engine, START_TIMEOUT,
};

const WAITER: &str = r#"workflow waiter {
  meta { trigger = "manual" targets = ["worktree"] }
  script verify {
    run = ".conductor/scripts/wait.sh"
  }
}
"#;

const MESSAGE: &str = "Allow access in the dialog on this Mac";

/// Writes its `RUNKON_EVENT` to `command`, reports progress and that it waits for a person, then
/// clears the wait once the file `go` is there, and goes on until it is killed.
fn wait_script(pid: &Path, command: &Path, go: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         event() {{ \"${{RUNKON_EVENT:-true}}\" \"$@\"; }}\n\
         echo $$ > '{pid}'\n\
         printf '%s\\n' \"$RUNKON_EVENT\" > '{command}'\n\
         event progress 'Signing' 1 3\n\
         event wait person '{MESSAGE}'\n\
         while [ ! -e '{go}' ]; do sleep 0.1; done\n\
         event wait clear\n\
         sleep 600\n",
        pid = pid.display(),
        command = command.display(),
        go = go.display(),
    )
}

/// The stdout of a successful `conductor` call with `args`.
fn stdout_of(home: &Path, args: &[&str]) -> String {
    let out = conductor_cmd(home)
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

/// The only step in the `steps` of `run-show --json`.
fn shown_step(home: &Path, run_id: &str) -> Value {
    let run: Value = serde_json::from_str(&stdout_of(
        home,
        &["workflow", "run-show", run_id, "--json"],
    ))
    .unwrap();
    run["steps"][0].clone()
}

#[test]
fn a_script_that_waits_for_a_person_says_so_through_runkon_event() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let (pid, command, go) = (
        home.path().join("script.pid"),
        home.path().join("command"),
        home.path().join("go"),
    );
    put_workflow(checkout.path(), "waiter", WAITER);
    put_script(
        checkout.path(),
        "wait.sh",
        &wait_script(&pid, &command, &go),
    );
    let db = home.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let run_id = create_queue_run(&conn, &db, checkout.path(), "waiter");
    let mut engine = Engine::start(home.path(), &db, &run_id, "waiter");
    let script = wait_for("the script starts", START_TIMEOUT, || read_pid(&pid));
    engine.guard_script(script);

    // The step got the command: this build, under the home it runs with.
    let given = wait_for("the script writes its RUNKON_EVENT", START_TIMEOUT, || {
        std::fs::read_to_string(&command)
            .ok()
            .filter(|text| text.ends_with('\n'))
    });
    let given = Path::new(given.trim_end());
    assert_eq!(
        given.file_name().and_then(|n| n.to_str()),
        Some("runkon-event")
    );
    assert!(
        given.starts_with(home.path().join("event-command")),
        "{}",
        given.display()
    );

    let step = wait_for("the wait is stored", START_TIMEOUT, || {
        Some(shown_step(home.path(), &run_id)).filter(|step| !step["script_wait"].is_null())
    });
    assert_eq!(step["step_name"], "verify");
    assert_eq!(step["script_wait"]["kind"], "person");
    assert_eq!(step["script_wait"]["message"], MESSAGE);
    assert!(step["script_wait"]["since_at"].is_string(), "{step}");
    assert_eq!(
        step["progress"],
        json!({"doing": "Signing", "done": 1, "total": 3})
    );

    let text = stdout_of(home.path(), &["workflow", "run-show", &run_id]);
    assert!(
        text.contains(&format!("waits for you: {MESSAGE}")),
        "{text}"
    );

    // A run outside the queue: the request is the run's.
    let report: Value =
        serde_json::from_str(&stdout_of(home.path(), &["needs-you", "--json"])).unwrap();
    let requests = report["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{report}");
    let request = &requests[0]["request"];
    assert_eq!(request["kind"], "script_wait");
    assert_eq!(request["asks"], MESSAGE);
    assert_eq!(request["actions"], json!([]));
    assert_eq!(request["subject"], json!({"type": "run", "id": run_id}));
    assert_eq!(request["asker"], json!({"type": "run", "id": run_id}));
    let text = stdout_of(home.path(), &["needs-you"]);
    assert!(text.contains("Script waits for you"), "{text}");
    assert!(text.contains(MESSAGE), "{text}");

    // The script clears it: gone from the step and from what needs a person.
    std::fs::write(&go, "").unwrap();
    wait_for("the wait is cleared", START_TIMEOUT, || {
        shown_step(home.path(), &run_id)["script_wait"]
            .is_null()
            .then_some(())
    });
    let text = stdout_of(home.path(), &["workflow", "run-show", &run_id]);
    assert!(!text.contains("waits for you"), "{text}");
    assert_eq!(
        stdout_of(home.path(), &["needs-you"]),
        "Nothing needs you.\n"
    );
}
