//! `queue add --release` and `queue remove --release` (#4454) refuse a release with tickets, or
//! with the options of a ticket's item, as a usage error (exit 2), and change nothing. A release
//! that can't be queued or unqueued is refused with exit 27.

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

/// Queue release 1.0.0 of the repo `r1`, waiting to start.
fn insert_waiting(conn: &rusqlite::Connection) {
    conn.execute(
        "INSERT INTO queue_releases (id, repo_id, version, state, added_at) \
         VALUES ('q1', 'r1', '1.0.0', 'waiting', '2026-12-01T00:00:00Z')",
        [],
    )
    .unwrap();
}

#[test]
fn queue_remove_release_with_tickets_is_refused_with_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "app", "/nonexistent/app");
    insert_waiting(&conn);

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

/// A release that can't be queued, or that isn't, exits with 27 and says why (#4454). None of
/// these refusals asks GitHub.
#[test]
fn a_refused_release_exits_27_and_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "app", checkout.path().to_str().unwrap());
    let refused = |args: &[&str], why: &str| {
        let before = queued(&conn);
        let out = conductor_cmd(home.path())
            .arg("queue")
            .args(args)
            .assert()
            .code(27)
            .get_output()
            .clone();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(why), "{args:?}: {said}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert_eq!(queued(&conn), before, "{args:?}");
    };

    refused(
        &["remove", "app", "--release", "1.0.0"],
        "release app 1.0.0 isn't queued",
    );
    refused(
        &["add", "app", "--release", "1.0.0"],
        "app has no `release` workflow",
    );

    // With a `release` workflow, the same release is refused once it is queued.
    let workflows = checkout.path().join(".conductor/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(workflows.join("release.wf"), "").unwrap();
    insert_waiting(&conn);
    refused(
        &["add", "app", "--release", "1.0.0"],
        "release app 1.0.0 is queued already",
    );
}
