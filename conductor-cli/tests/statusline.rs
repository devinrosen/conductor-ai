//! `conductor statusline` as Claude Code runs it: the printed line, its cache, and the silence on
//! every error (#4012).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::Utc;
use conductor_core::agent::AgentManager;
use conductor_core::config::Config;
use conductor_core::db::migrations::LATEST_SCHEMA_VERSION;
use conductor_core::queue;
use conductor_core::test_helpers::{
    insert_test_agent_run, insert_test_repo, insert_test_wf_run, insert_test_wf_step,
    insert_test_worktree, make_ticket, open_test_db_file,
};
use conductor_core::tickets::TicketSyncer;
use rusqlite::Connection;

mod common;

conductor_core::isolate_test_home!();

const REQUESTS: &str = "● 1 decide ● 1 answer ● 1 fix";
const WITH_RUNNING: &str = "● 1 decide ● 1 answer ● 1 fix  │  ▶ 1 running";
const FULL: &str = "● 1 decide ● 1 answer ● 1 fix  │  ▶ 1 running  │  queue 2 · running · parked 1";

fn db_file(home: &Path) -> PathBuf {
    home.join("conductor.db")
}

fn cache_file(home: &Path) -> PathBuf {
    home.join("cache").join("statusline.json")
}

/// One request of each group, one running run, and a queue with a parked and a pending item
/// whose runner is this test process.
fn seed(home: &Path) -> Connection {
    let conn = open_test_db_file(&db_file(home));
    insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
    insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");

    insert_test_agent_run(&conn, "a1", "w1");
    AgentManager::new(&conn)
        .request_feedback("a1", "Which base?", None)
        .unwrap();

    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets("r1", &[make_ticket("1", "one"), make_ticket("2", "two")])
        .unwrap();
    let tickets = ["1", "2"].map(|n| syncer.get_by_source_id("r1", n).unwrap());
    let repo = queue::find_repo(&conn, &Config::default(), "test-repo").unwrap();
    let added = queue::add_items(&conn, &repo, &tickets, "main", "ticket-to-pr")
        .unwrap()
        .added;
    let from = queue::ParkedFrom::Run;
    queue::park_item(&conn, &added[0].id, "boom", from, None, None, None).unwrap();
    // The binary reads the real clock (#4448).
    queue::seed_runner_at(
        &conn,
        std::process::id(),
        "test",
        chrono::Duration::hours(1),
        chrono::Utc::now(),
    );

    insert_test_wf_run(&conn, "running", "my-flow", "running", None);
    insert_test_wf_run(&conn, "gated", "my-flow", "waiting", None);
    insert_test_wf_step(
        &conn,
        "gate",
        "gated",
        "human_approval",
        "gate",
        "waiting",
        1,
        "2026-12-16T10:00:00Z",
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = 'gate'",
        [],
    )
    .unwrap();
    conn
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = common::conductor_cmd(home);
    cmd.arg("statusline").args(args);
    cmd
}

/// What the command prints, which has to exit 0 with nothing on stderr.
fn stdout(mut cmd: Command) -> String {
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(String::from_utf8(stderr).unwrap(), "");
    String::from_utf8(stdout).unwrap()
}

#[test]
fn prints_the_line_plain_or_with_colored_dots() {
    let home = tempfile::tempdir().unwrap();
    let _conn = seed(home.path());

    // Colored although stdout is a pipe.
    let colored = stdout(command(home.path(), &[]));
    assert!(colored.contains('\x1b'), "{colored:?}");
    let stripped = anstream::adapter::strip_str(&colored).to_string();
    assert_eq!(stripped, format!("{FULL}\n"));

    let plain = stdout(command(home.path(), &["--no-color"]));
    assert_eq!(plain, format!("{FULL}\n"));
    let mut no_color = command(home.path(), &[]);
    no_color.env("NO_COLOR", "1");
    assert_eq!(stdout(no_color), format!("{FULL}\n"));
}

#[test]
fn columns_limits_the_width_and_the_flag_wins() {
    let home = tempfile::tempdir().unwrap();
    let _conn = seed(home.path());
    for (columns, args, want) in [
        ("60", vec!["--no-color"], WITH_RUNNING),
        ("10", vec!["--no-color"], REQUESTS),
        ("0", vec!["--no-color"], FULL),
        ("10", vec!["--no-color", "--max-width", "200"], FULL),
        ("200", vec!["--no-color", "--max-width", "30"], REQUESTS),
    ] {
        let mut cmd = command(home.path(), &args);
        cmd.env("COLUMNS", columns);
        assert_eq!(stdout(cmd), format!("{want}\n"), "{columns} {args:?}");
    }
}

#[test]
fn a_change_shows_once_the_cache_is_ten_seconds_old() {
    let home = tempfile::tempdir().unwrap();
    let conn = seed(home.path());
    let line = || stdout(command(home.path(), &["--no-color"]));
    // Dates the cache from `ago_ms` ago, so the test neither sleeps nor depends on its speed.
    // The `conductor` it runs reads the real clock (#4448), so the dates are 5 s inside and 5 s
    // past the cache's 10 s, which a slow test or a clock step of less than that doesn't flip.
    // `the_cache_answers_for_ten_seconds` pins the 10 s at fixed times.
    let date_cache = |ago_ms: i64| {
        let file = cache_file(home.path());
        let mut cached: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        cached["read_at_ms"] = (Utc::now().timestamp_millis() - ago_ms).into();
        std::fs::write(&file, cached.to_string()).unwrap();
    };
    assert_eq!(line(), format!("{FULL}\n"));

    for item in queue::list_items(&conn).unwrap() {
        queue::remove_item(&conn, &item.id).unwrap();
    }
    date_cache(5_000);
    assert_eq!(line(), format!("{FULL}\n"), "from the cache");

    date_cache(15_000);
    assert_eq!(
        line(),
        "● 1 decide ● 1 answer  │  ▶ 1 running\n",
        "read again"
    );
}

#[test]
fn no_database_prints_nothing_and_creates_none() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(stdout(command(home.path(), &[])), "");
    assert!(!db_file(home.path()).exists());
    assert!(!cache_file(home.path()).exists());
}

#[test]
fn another_schema_version_prints_nothing_and_stays() {
    for version in [LATEST_SCHEMA_VERSION - 1, LATEST_SCHEMA_VERSION + 1] {
        let home = tempfile::tempdir().unwrap();
        let conn = seed(home.path());
        conn.execute(
            "UPDATE _conductor_meta SET value = ?1 WHERE key = 'schema_version'",
            [version.to_string()],
        )
        .unwrap();
        assert_eq!(stdout(command(home.path(), &[])), "", "schema {version}");
        let stored: String = conn
            .query_row(
                "SELECT value FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, version.to_string());
        assert!(!cache_file(home.path()).exists());
    }
}

#[test]
fn nothing_to_show_is_an_empty_line() {
    let home = tempfile::tempdir().unwrap();
    let _conn = open_test_db_file(&db_file(home.path()));
    assert_eq!(stdout(command(home.path(), &[])), "\n");
}

/// With nothing running and a failed queue item, the idle reason takes the queue's place, though
/// no server or TUI keeps the idle spell (#4044).
#[test]
fn idle_shows_its_reason_in_place_of_the_queue() {
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&db_file(home.path()));
    insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets("r1", &[make_ticket("1", "one")])
        .unwrap();
    let ticket = syncer.get_by_source_id("r1", "1").unwrap();
    let repo = queue::find_repo(&conn, &Config::default(), "test-repo").unwrap();
    let added = queue::add_items(&conn, &repo, &[ticket], "main", "ticket-to-pr")
        .unwrap()
        .added;
    let from = queue::ParkedFrom::Run;
    queue::park_item(&conn, &added[0].id, "boom", from, None, None, None).unwrap();

    assert_eq!(
        stdout(command(home.path(), &["--no-color"])),
        "● 1 fix  │  idle · needs you\n"
    );
}
