//! Pausing a run at its next step and resuming it in a new process (#3911), with the real
//! detached engine and a scratch conductor home. Between the pause and the resume the database
//! is taken back to the schema before migration 115, as an install of a release with a
//! migration finds it, so the resume's process migrates it first.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use assert_cmd::prelude::*;
use conductor_core::config::Config;
use conductor_core::repo::RepoManager;
use conductor_core::test_helpers::open_test_db_file;
use conductor_core::workflow::{
    create_pending_run, get_workflow_run, get_workflow_steps, load_def_for_run, WaitingOn,
    WorkflowExecConfig, WorkflowExecStandalone, WorkflowRunStatus,
};
use rusqlite::Connection;

mod common;

use common::conductor_cmd;
use common::engine::{put_script, put_workflow, wait_for, Engine, START_TIMEOUT};

conductor_core::isolate_test_home!();

/// How long the engine may take to see the pause and end, once the step ended.
const PAUSE_TIMEOUT: Duration = Duration::from_secs(30);

const PAUSABLE: &str = r#"workflow pausable {
  meta { trigger = "manual" targets = ["worktree"] }
  script first { run = ".conductor/scripts/first.sh" }
  script slow { run = ".conductor/scripts/slow.sh" }
  script after { run = ".conductor/scripts/after.sh" }
}
"#;

/// The three scripts: each writes its name to `ran`, and `slow` waits for `release` after it
/// wrote `started`.
fn write_checkout(checkout: &Path, ran: &Path, started: &Path, release: &Path) {
    put_workflow(checkout, "pausable", PAUSABLE);
    for name in ["first", "after"] {
        put_script(
            checkout,
            &format!("{name}.sh"),
            &format!("#!/bin/sh\necho {name} >> '{}'\n", ran.display()),
        );
    }
    put_script(
        checkout,
        "slow.sh",
        &format!(
            "#!/bin/sh\necho slow >> '{ran}'\ntouch '{started}'\nn=0\n\
             while [ ! -f '{release}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done\n",
            ran = ran.display(),
            started = started.display(),
            release = release.display()
        ),
    );
}

/// Register `checkout` as a repo with a worktree, and create a run of `workflow` on it, as
/// `conductor workflow run` does outside the queue.
fn create_run(conn: &Connection, db: &Path, checkout: &Path, workflow: &str) -> String {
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
    let def = load_def_for_run(path, path, workflow).unwrap();
    create_pending_run(&WorkflowExecStandalone {
        worktree_id: Some(worktree_id),
        repo_id: Some(repo.id),
        db_path: Some(db.to_path_buf()),
        ..WorkflowExecStandalone::new(
            config,
            def,
            path.to_string(),
            path.to_string(),
            WorkflowExecConfig::default(),
        )
    })
    .unwrap()
}

fn schema_version(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// A run paused mid-step lets the step finish, is `paused` before its next step and its process
/// ends. Resumed by a new process after a release with a migration, it goes on from that step on
/// the installed build and runs no finished step again.
#[test]
fn a_run_paused_on_one_build_goes_on_after_a_migration_from_its_next_step() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let ran = home.path().join("ran");
    let started = home.path().join("started");
    let release = home.path().join("release");
    write_checkout(checkout.path(), &ran, &started, &release);

    let db = home.path().join("conductor.db");
    let conn = open_test_db_file(&db);
    let root = create_run(&conn, &db, checkout.path(), "pausable");
    let mut engine = Engine::start(home.path(), &db, &root, "pausable");
    wait_for("the step `slow` starts", START_TIMEOUT, || {
        started.exists().then_some(())
    });

    let out = conductor_cmd(home.path())
        .args(["workflow", "pause", &root, "--reason", "installing 0.46.0"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let said = String::from_utf8(out).unwrap();
    assert!(said.contains("'slow'"), "the answer names the step: {said}");

    std::fs::write(&release, "").unwrap();
    wait_for("the engine's process ends", PAUSE_TIMEOUT, || {
        engine.child.try_wait().unwrap()
    });
    let paused = get_workflow_run(&conn, &root).unwrap().unwrap();
    assert_eq!(paused.run.status, WorkflowRunStatus::Waiting);
    match &paused.run.waiting_on {
        Some(WaitingOn::Paused { step, reason, .. }) => {
            assert_eq!(step, "after");
            assert_eq!(reason.as_deref(), Some("installing 0.46.0"));
        }
        other => panic!("the run is paused: {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "first\nslow\n");

    // The release installed next has a migration this database hasn't had.
    conn.execute(
        "UPDATE _conductor_meta SET value = '114' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();

    conductor_cmd(home.path())
        .args(["workflow", "resume", &root])
        .assert()
        .success();

    assert_eq!(
        schema_version(&conn),
        i64::from(conductor_core::db::migrations::LATEST_SCHEMA_VERSION),
        "the resume's process migrated"
    );
    let resumed = get_workflow_run(&conn, &root).unwrap().unwrap();
    assert_eq!(resumed.run.status, WorkflowRunStatus::Completed);
    assert!(resumed.run.pause.is_none(), "the resume ends the pause");
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap(),
        "first\nslow\nafter\n",
        "no finished step ran again"
    );
    let steps = get_workflow_steps(&conn, &root).unwrap();
    for name in ["first", "slow", "after"] {
        let of: Vec<_> = steps.iter().filter(|s| s.step_name == name).collect();
        assert_eq!(of.len(), 1, "{name}: {of:?}");
    }
}
