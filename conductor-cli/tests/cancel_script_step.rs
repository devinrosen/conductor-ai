//! Cancelling a run stops its running script step and frees the step's pool place (#4291), in a
//! nested run too. The run is driven by the real detached engine, because the bug was between two
//! processes: one stores the cancel, and the other owns the script.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::prelude::*;
use conductor_core::config::Config;
use conductor_core::queue::assignments::Runs;
use conductor_core::repo::RepoManager;
use conductor_core::test_helpers::open_test_db_file;
use conductor_core::workflow::{
    create_pending_run, get_workflow_run, list_child_workflow_runs, load_def_for_run,
    WorkflowExecConfig, WorkflowExecStandalone, WorkflowRunStatus,
};
use rusqlite::Connection;
use serde_json::{json, Value};

mod common;

use common::conductor_cmd;
use common::mcp::Mcp;

conductor_core::isolate_test_home!();

/// How long the script may take to start and hold its place.
const START_TIMEOUT: Duration = Duration::from_secs(20);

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

/// Poll `done` until it gives a value; fail the test with `what` after `timeout`.
fn wait_for<T>(what: &str, timeout: Duration, mut done: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = done() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "not within {}s: {what}",
            timeout.as_secs()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether `target`, a PID or a negated process group ID, names no process any more.
fn gone(target: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the target exists.
    let ret = unsafe { libc::kill(target, 0) };
    ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The PID the script wrote to `file`, once its line is complete.
fn read_pid(file: &Path) -> Option<libc::pid_t> {
    let text = std::fs::read_to_string(file).ok()?;
    text.strip_suffix('\n')?.trim().parse().ok()
}

/// A run of `outer` whose nested `sleeper` run is in its script step.
struct Running {
    home: tempfile::TempDir,
    _checkout: tempfile::TempDir,
    conn: Connection,
    engine: Child,
    root: String,
    /// The nested run, the script's process group and the `sleep` it left in the background.
    /// Known once the script runs.
    nested: String,
    group: Option<libc::pid_t>,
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
        let root = create_root_run(&conn, &db, checkout.path());
        let engine = spawn_engine(home.path(), &db, &root);
        let mut running = Running {
            home,
            _checkout: checkout,
            conn,
            engine,
            root,
            nested: String::new(),
            group: None,
            background: 0,
        };

        let script = wait_for("the script starts", START_TIMEOUT, || read_pid(&script_pid));
        // `sh -c` may or may not exec the script, so its PID isn't always the group's.
        // SAFETY: `getpgid` only reads.
        let group = unsafe { libc::getpgid(script) };
        assert!(group > 1, "no process group for the script {script}");
        // SAFETY: `getpgrp` only reads.
        let own = unsafe { libc::getpgrp() };
        assert!(
            group != own && group != running.engine.id() as libc::pid_t,
            "the script has no process group of its own"
        );
        running.group = Some(group);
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

impl Drop for Running {
    /// Leave no process behind, also when the test fails.
    fn drop(&mut self) {
        if let Some(group) = self.group {
            // SAFETY: a plain signal to the script's own group, checked in `start`.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        let _ = self.engine.kill();
        let _ = self.engine.wait();
    }
}

/// The two workflows, and the script, which writes its PID and that of a background `sleep`.
fn write_checkout(checkout: &Path, script_pid: &Path, background_pid: &Path) {
    let workflows = checkout.join(".conductor/workflows");
    let scripts = checkout.join(".conductor/scripts");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(workflows.join("outer.wf"), OUTER).unwrap();
    std::fs::write(workflows.join("sleeper.wf"), SLEEPER).unwrap();
    let script = scripts.join("hold.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nsleep 600 &\necho $! > '{}'\nsleep 600\n",
            script_pid.display(),
            background_pid.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Register `checkout` as a repo with a worktree, and create the run as the queue does: only a
/// run the queue started takes the places its steps name.
fn create_root_run(conn: &Connection, db: &Path, checkout: &Path) -> String {
    let config = Config::default();
    let path = checkout.to_str().unwrap();
    // Not a GitHub remote, so nothing calls `gh`.
    let repo = RepoManager::new(conn, &config)
        .register("r", path, "/tmp/not-github.git", None)
        .unwrap();
    let worktree_id = conductor_core::new_id();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES (?1, ?2, 'wt', 'feat/wt', ?3, 'active', '2026-01-01T00:00:00Z')",
        rusqlite::params![worktree_id, repo.id, path],
    )
    .unwrap();
    let outer = load_def_for_run(path, path, "outer").unwrap();
    create_pending_run(&WorkflowExecStandalone {
        worktree_id: Some(worktree_id),
        repo_id: Some(repo.id),
        db_path: Some(db.to_path_buf()),
        started_by: Runs::Queue,
        ..WorkflowExecStandalone::new(
            config,
            outer,
            path.to_string(),
            path.to_string(),
            WorkflowExecConfig::default(),
        )
    })
    .unwrap()
}

/// Start the detached engine of `run_id`, as the queue's runner does. The agent pool makes the
/// run open the pool store.
fn spawn_engine(home: &Path, db: &Path, run_id: &str) -> Child {
    let spec = json!({
        "kind": "start",
        "run_id": run_id,
        "start": {
            "launch": {"workflow": "outer", "inputs": {}},
            "start_place": null,
            "agent_pool": "agent",
            "pool_priority": 0,
        },
        "db_path": db,
    });
    let mut engine = conductor_cmd(home)
        .args(["workflow", "launch-detached", "--notify-fd", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    // Dropping the pipe is the engine's end of input.
    let mut stdin = engine.stdin.take().unwrap();
    stdin.write_all(spec.to_string().as_bytes()).unwrap();
    engine
}

/// Cancel the root run with `cancel`, given the conductor home and the run's ID. The nested run's
/// script has to stop and give its place back.
fn check_cancel(cancel: impl FnOnce(&Path, &str)) {
    let mut run = Running::start();
    let group = run.group.unwrap();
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
    run.group = None;
    wait_for("the background sleep is gone", left(), || {
        gone(run.background).then_some(())
    });
    wait_for("the simulator pool has no holder", left(), || {
        run.holders().is_empty().then_some(())
    });
    wait_for("the engine exits", left(), || {
        run.engine.try_wait().unwrap()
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
