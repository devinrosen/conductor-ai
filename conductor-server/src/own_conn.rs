//! The connection a polling task of its own keeps (#4305, #4123).
//!
//! A task that can wait on a hook's `git` must not use the shared connection. It opens its own,
//! keeps it between ticks, and drops it when a tick panicked.

use std::path::Path;

use rusqlite::Connection;

/// Take the connection kept in `slot`, or open one on `db_path` without blocking the runtime.
/// `None` after a warning naming `who`: the caller skips the tick.
pub async fn take_or_open(
    slot: &mut Option<Connection>,
    db_path: &Path,
    who: &str,
) -> Option<Connection> {
    if let Some(conn) = slot.take() {
        return Some(conn);
    }
    let path = db_path.to_path_buf();
    match tokio::task::spawn_blocking(move || conductor_core::db::open_database(&path)).await {
        Ok(Ok(conn)) => Some(conn),
        Ok(Err(e)) => {
            tracing::warn!("{who} can't open the database: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("{who} panicked opening the database: {e}");
            None
        }
    }
}
