use std::sync::Arc;

use conductor_core::config::Config;
use tempfile::NamedTempFile;
use tokio::sync::{Mutex, RwLock};

use crate::events::EventBus;
use crate::state::AppState;

/// Create an AppState backed by a temporary on-disk SQLite database.
/// Both `state.db` and `state.db_path` point to the same file so that
/// `spawn_blocking` closures opening their own connection see the same data.
///
/// The caller must hold the returned `NamedTempFile` alive for the duration
/// of the test — dropping it deletes the file.
fn state_with_file_db(setup: impl FnOnce(&rusqlite::Connection)) -> (AppState, NamedTempFile) {
    let tmp = NamedTempFile::new().expect("create temp db file");
    let conn = conductor_core::db::open_database(tmp.path()).expect("open temp db");
    setup(&conn);
    let db_path = tmp.path().to_path_buf();
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        config: Arc::new(RwLock::new(Config::default())),
        events: EventBus::new(1),
        db_path,
        opened_sessions: Default::default(),
    };
    (state, tmp)
}

/// AppState backed by a fresh on-disk DB with migrations applied. No seed data.
pub fn empty_state() -> (AppState, NamedTempFile) {
    state_with_file_db(|_| {})
}

/// AppState with repo `r1` + worktree `w1` pre-seeded.
pub fn seeded_state() -> (AppState, NamedTempFile) {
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
pub fn seeded_state_with_agent_run() -> (AppState, NamedTempFile) {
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
