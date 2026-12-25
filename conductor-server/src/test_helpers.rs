use std::sync::Arc;

use conductor_core::config::Config;
use conductor_core::test_helpers::{StubTicketFetch, TestDb};

use crate::state::AppState;

/// Create an AppState backed by a temporary on-disk SQLite database, whose ticket syncs fetch no
/// tickets ([`AppState::with_ticket_fetch`] gives a test its own fetch).
/// Both `state.db` and `state.db_path` point to the same file so that
/// `spawn_blocking` closures opening their own connection see the same data.
///
/// The caller must hold the returned [`TestDb`] for the duration of the test: dropping it
/// deletes the database. It comes first, so that `let (_db, state) = …` drops the state before it.
fn state_with_file_db(setup: impl FnOnce(&rusqlite::Connection)) -> (TestDb, AppState) {
    let tmp = TestDb::new();
    let conn = conductor_core::db::open_database(tmp.path()).expect("open temp db");
    setup(&conn);
    let db_path = tmp.path().to_path_buf();
    // No test runs `gh`: a ticket sync finds no tickets.
    let state = AppState::new(conn, Config::default(), db_path, 1)
        .with_ticket_fetch(Arc::new(StubTicketFetch::default()));
    (tmp, state)
}

/// AppState backed by a fresh on-disk DB with migrations applied. No seed data.
pub fn empty_state() -> (TestDb, AppState) {
    state_with_file_db(|_| {})
}

/// AppState with repo `r1` + worktree `w1` pre-seeded.
pub fn seeded_state() -> (TestDb, AppState) {
    state_with_file_db(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "test-repo", "/tmp/repo");
        conductor_core::test_helpers::insert_test_worktree(
            conn,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
    })
}

/// AppState with repo `r1`, worktree `w1`, and agent_run `ar1` pre-seeded.
pub fn seeded_state_with_agent_run() -> (TestDb, AppState) {
    state_with_file_db(|conn| {
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "test-repo", "/tmp/repo");
        conductor_core::test_helpers::insert_test_worktree(
            conn,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
        conductor_core::test_helpers::insert_test_agent_run(conn, "ar1", "w1");
    })
}

/// Repos `repo-a` (id `ra`, remote `acme/a`) and `repo-b` (id `rb`, remote `acme/b`).
pub fn two_repos(conn: &rusqlite::Connection) {
    for (id, slug, remote) in [
        ("ra", "repo-a", "https://github.com/acme/a.git"),
        ("rb", "repo-b", "https://github.com/acme/b.git"),
    ] {
        conductor_core::test_helpers::insert_test_repo(conn, id, slug, &format!("/tmp/{slug}"));
        conn.execute(
            "UPDATE repos SET remote_url = :remote WHERE id = :id",
            rusqlite::named_params! { ":remote": remote, ":id": id },
        )
        .unwrap();
    }
}
