//! What a running script step reports shows the same on every surface (#4123): `run-show`, its JSON,
//! the MCP server and the API, which also sends an event when it changes. The run is driven by the
//! real detached engine, so that runkon reads the script's progress lines itself.
#![cfg(unix)]

use std::io::BufRead;
use std::path::Path;
use std::time::Instant;

use assert_cmd::prelude::*;
use conductor_core::test_helpers::open_test_db_file;
use serde_json::{json, Value};

mod common;

use common::conductor_cmd;
use common::engine::{
    create_queue_run, put_script, put_workflow, read_pid, wait_for, Engine, START_TIMEOUT,
};
use common::mcp::Mcp;
use common::server::{fetch, get, start_server, status_of, TIMEOUT};

conductor_core::isolate_test_home!();

const REPORTER: &str = r#"workflow reporter {
  meta { trigger = "manual" targets = ["worktree"] }
  script verify {
    run = ".conductor/scripts/report.sh"
  }
}
"#;

/// Reports 43 of 74, then 44 once the file `go` is there, and goes on until it is killed.
fn report_script(pid: &Path, go: &Path) -> String {
    let line = |done: u32| {
        format!(
            "echo '<<<PROGRESS>>> {{\"doing\": \"UI tests\", \"done\": {done}, \"total\": 74}}'"
        )
    };
    format!(
        "#!/bin/sh\necho $$ > '{}'\n{}\nwhile [ ! -e '{}' ]; do sleep 0.1; done\n{}\nsleep 600\n",
        pid.display(),
        line(43),
        go.display(),
        line(44),
    )
}

/// What `conductor workflow run-show` prints for `run_id`, with `extra` options.
fn run_show(home: &Path, run_id: &str, extra: &[&str]) -> String {
    let out = conductor_cmd(home)
        .args(["workflow", "run-show", run_id])
        .args(extra)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

/// The only step in the `steps` of `run-show --json`.
fn shown_step(home: &Path, run_id: &str) -> Option<Value> {
    let run: Value = serde_json::from_str(&run_show(home, run_id, &["--json"])).unwrap();
    assert_eq!(run["id"], run_id);
    run["steps"].get(0).cloned()
}

/// The data of the next `workflow_step_progress` in the event stream `events`.
fn next_progress(events: &mut impl BufRead) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    let mut line = String::new();
    while Instant::now() < deadline {
        line.clear();
        let read = events.read_line(&mut line).unwrap();
        assert!(read > 0, "the event stream ended");
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let event: Value = serde_json::from_str(data.trim()).unwrap();
        if event["event"] == "workflow_step_progress" {
            return event["data"].clone();
        }
    }
    panic!("no workflow_step_progress event");
}

#[test]
fn a_scripts_progress_is_the_same_everywhere_and_a_change_sends_an_event() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let (pid, go) = (home.path().join("script.pid"), home.path().join("go"));
    put_workflow(checkout.path(), "reporter", REPORTER);
    put_script(checkout.path(), "report.sh", &report_script(&pid, &go));
    let db = home.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let run_id = create_queue_run(&conn, &db, checkout.path(), "reporter");
    // After the folders, so that its processes are gone first.
    let mut engine = Engine::start(home.path(), &db, &run_id, "reporter");
    let script = wait_for("the script starts", START_TIMEOUT, || read_pid(&pid));
    engine.guard_script(script);

    let progress = json!({"doing": "UI tests", "done": 43, "total": 74});
    let step = wait_for("the progress is stored", START_TIMEOUT, || {
        shown_step(home.path(), &run_id).filter(|step| !step["progress"].is_null())
    });
    assert_eq!(step["progress"], progress);
    assert_eq!(step["step_name"], "verify");
    assert!(step["last_output_at"].is_string(), "{step}");

    let line = "progress: UI tests · 43 of 74 (last output ";
    let text = run_show(home.path(), &run_id, &[]);
    assert!(text.contains(line), "{text}");
    let reply =
        Mcp::start(conductor_cmd(home.path())).call("conductor_get_run", json!({"run_id": run_id}));
    let text = reply["content"][0].as_str().unwrap();
    assert!(text.contains(line), "{text}");

    let (_server, port) = start_server(home.path());
    let mut events = get(port, "/api/events", None).unwrap();
    assert_eq!(status_of(&mut events), "200");
    let (status, response) = fetch(port, &format!("/api/workflows/runs/{run_id}/steps"), None);
    assert_eq!(status, "200", "{response}");
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let steps: Value = serde_json::from_str(body).unwrap();
    assert_eq!(steps[0]["progress"], progress);
    assert_eq!(steps[0]["last_output_at"], step["last_output_at"]);

    // The server's first look only records what is there. Give it time for that.
    std::thread::sleep(std::time::Duration::from_secs(2));
    std::fs::write(&go, "").unwrap();
    let event = next_progress(&mut events);
    assert_eq!(event["run_id"], run_id);
    assert_eq!(event["step_id"], step["id"]);
    assert_eq!(event["step_name"], "verify");
    assert_eq!(
        event["progress"],
        json!({"doing": "UI tests", "done": 44, "total": 74})
    );
    assert!(event["last_output_at"].is_string(), "{event}");
}
