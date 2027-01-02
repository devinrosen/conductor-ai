//! `queue add --release` and `queue remove --release` (#4454) refuse a release with tickets, or
//! with the options of a ticket's item, as a usage error (exit 2), and change nothing.

use assert_cmd::prelude::*;
use conductor_core::test_helpers::{insert_test_repo, open_test_db_file};

use crate::common;

use common::conductor_cmd;

/// The queued releases in `conn`, as `(version, state)`.
fn queued(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut stmt = conn
        .prepare("SELECT version, state FROM queue_releases ORDER BY version")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn queue_remove_release_with_tickets_is_refused_with_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    conn.execute(
        "INSERT INTO queue_releases (id, repo_id, version, state, added_at) \
         VALUES ('q1', 'r1', '1.0.0', 'waiting', '2026-12-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let out = conductor_cmd(home.path())
        .args(["queue", "remove", "app", "--release", "1.0.0", "12"])
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let said = String::from_utf8_lossy(&out);
    assert!(said.contains("--release"), "{said}");
    assert_eq!(
        queued(&conn),
        vec![("1.0.0".to_string(), "waiting".to_string())],
        "still queued"
    );
}

#[test]
fn queue_add_release_with_tickets_or_a_milestone_is_refused_with_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    for extra in [
        &["12"][..],
        &["--milestone", "1.0.0"],
        &["--after-release", "0.9.0"],
        &["--base", "release/1.0.0"],
    ] {
        let mut args = vec!["queue", "add", "app", "--release", "1.0.0"];
        args.extend_from_slice(extra);
        conductor_cmd(home.path()).args(&args).assert().code(2);
    }
    assert_eq!(queued(&conn), Vec::new(), "nothing was added");
}
