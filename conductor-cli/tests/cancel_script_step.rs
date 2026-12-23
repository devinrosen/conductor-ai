//! Cancelling a run stops its running script step and frees the step's pool place (#4291), in a
//! nested run too. The run is driven by the real detached engine, because the bug was between two
//! processes: one stores the cancel, and the other owns the script.
#![cfg(unix)]

use std::path::Path;
use std::time::{Duration, Instant};

use assert_cmd::prelude::*;
use conductor_core::test_helpers::open_test_db_file;
use conductor_core::workflow::{get_workflow_run, list_child_workflow_runs, WorkflowRunStatus};
use rusqlite::Connection;
use serde_json::{json, Value};

mod common;

use common::conductor_cmd;
use common::engine::{
    create_queue_run, put_script, put_workflow, read_pid, wait_for, Engine, START_TIMEOUT,
};
use common::mcp::Mcp;

conductor_core::isolate_test_home!();

/// How long a cancel may take: the engine's 10 s grace, its check of the store once a second, and
/// some slack.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);

const OUTER: &str = r#"workflow outer {
  meta { trigger = "manual" targets = ["worktree"] }
  call workflow sleeper
}
"#;

const SLEEPER: &str = r#"workflow sleeper {
  meta { trigger = "manual" targets = ["worktree"] }
  script hold {
    run = ".conductor/scripts/hold.sh"
    resource = "simulator"
  }
}
"#;

/// Whether `target`, a PID or a negated process group ID, names no process any more.
fn gone(target: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the target exists.
    let ret = unsafe { libc::kill(target, 0) };
    ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// A run of `outer` whose nested `sleeper` run is in its script step.
struct Running {
    /// First, so that its processes are gone before their folders.
    engine: Engine,
    home: tempfile::TempDir,
    _checkout: tempfile::TempDir,
    conn: Connection,
    root: String,
    /// The nested run, and the `sleep` the script left in the background. Known once the script
    /// runs.
    nested: String,
    background: libc::pid_t,
}

impl Running {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let script_pid = home.path().join("script.pid");
        let background_pid = home.path().join("background.pid");
        write_checkout(checkout.path(), &script_pid, &background_pid);

        let db = home.path().join("conductor.db");
        let conn = open_test_db_file(&db);
        let root = create_queue_run(&conn, &db, checkout.path(), "outer");
        let engine = Engine::start(home.path(), &db, &root, "outer");
        let mut running = Running {
            engine,
            home,
            _checkout: checkout,
            conn,
            root,
            nested: String::new(),
            background: 0,
        };

        let script = wait_for("the script starts", START_TIMEOUT, || read_pid(&script_pid));
        running.engine.guard_script(script);
        running.background = wait_for("the background sleep starts", START_TIMEOUT, || {
            read_pid(&background_pid)
        });

        let children = list_child_workflow_runs(&running.conn, &running.root).unwrap();
        assert_eq!(children.len(), 1, "outer has one nested run");
        running.nested = children[0].id.clone();
        running
    }

    /// The holders of the `simulator` pool, as `queue pool list --json` shows them.
    fn holders(&self) -> Vec<Value> {
        let out = conductor_cmd(self.home.path())
            .args(["queue", "pool", "list", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let list: Value = serde_json::from_slice(&out).unwrap();
        list["pools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|pool| pool["key"] == "simulator")
            .flat_map(|pool| pool["holders"].as_array().unwrap().clone())
            .map(|entry| entry["holder"].clone())
            .collect()
    }

    fn status(&self, run_id: &str) -> WorkflowRunStatus {
        get_workflow_run(&self.conn, run_id)
            .unwrap()
            .unwrap()
            .run
            .status
    }
}

/// The two workflows, and the script, which writes its PID and that of a background `sleep`.
fn write_checkout(checkout: &Path, script_pid: &Path, background_pid: &Path) {
    let script = format!(
        "#!/bin/sh\necho $$ > '{}'\nsleep 600 &\necho $! > '{}'\nsleep 600\n",
        script_pid.display(),
        background_pid.display()
    );
    put_workflow(checkout, "outer", OUTER);
    put_workflow(checkout, "sleeper", SLEEPER);
    put_script(checkout, "hold.sh", &script);
}

/// Cancel the root run with `cancel`, given the conductor home and the run's ID. The nested run's
/// script has to stop and give its place back.
fn check_cancel(cancel: impl FnOnce(&Path, &str)) {
    let mut run = Running::start();
    let group = run.engine.group.unwrap();
    assert_eq!(
        run.holders(),
        [json!({"kind": "run", "run_id": run.nested, "step": "hold"})]
    );
    assert!(!gone(-group) && !gone(run.background));

    cancel(run.home.path(), &run.root);

    let deadline = Instant::now() + CANCEL_TIMEOUT;
    let left = || deadline.saturating_duration_since(Instant::now());
    wait_for("the script's process group is gone", left(), || {
        gone(-group).then_some(())
    });
    // Its PID may be reused from here on, so the drop guard must not signal it.
    run.engine.group = None;
    wait_for("the background sleep is gone", left(), || {
        gone(run.background).then_some(())
    });
    wait_for("the simulator pool has no holder", left(), || {
        run.holders().is_empty().then_some(())
    });
    wait_for("the engine exits", left(), || {
        run.engine.child.try_wait().unwrap()
    });
    assert_eq!(run.status(&run.root), WorkflowRunStatus::Cancelled);
    assert_eq!(run.status(&run.nested), WorkflowRunStatus::Cancelled);
}

#[test]
fn workflow_cancel_stops_a_nested_script_and_frees_its_place() {
    check_cancel(|home, run_id| {
        conductor_cmd(home)
            .args(["workflow", "cancel", run_id])
            .assert()
            .success();
    });
}

#[test]
fn mcp_cancel_run_stops_a_nested_script_and_frees_its_place() {
    check_cancel(|home, run_id| {
        let reply =
            Mcp::start(conductor_cmd(home)).call("conductor_cancel_run", json!({"run_id": run_id}));
        assert_eq!(reply["isError"], false, "{reply}");
    });
}
