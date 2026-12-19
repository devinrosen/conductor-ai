//! The queue as conductor 0.34 stored it (`queue_items`, `queue_runner`, `ticket_checks`), for the
//! tests of the upgrade. Everything else seeds the queue that runs
//! ([`crate::queue::insert_item`], [`crate::queue::edit_item`]).

use chrono::Utc;
use rusqlite::{params, Connection, ToSql};

use crate::queue::check::StoredVerdict;
use crate::queue::runkon::{migrate_queue_to_runkon, QueueCopyReport};
use crate::queue::QueuePause;

/// Queue the ticket `ticket_id` at the end, then set `columns` on its row. Returns its ID.
pub fn insert(
    conn: &Connection,
    repo_id: &str,
    ticket_id: &str,
    base: &str,
    columns: &[(&str, &dyn ToSql)],
) -> String {
    let id = crate::new_id();
    conn.execute(
        "INSERT INTO queue_items \
         (id, repo_id, ticket_id, base_branch, workflow, position, state, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 'ticket-to-pr', \
                 (SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items), 'pending', ?5, ?5)",
        params![id, repo_id, ticket_id, base, Utc::now().to_rfc3339()],
    )
    .unwrap();
    for (column, value) in columns {
        conn.execute(
            &format!("UPDATE queue_items SET {column} = ?1 WHERE id = ?2"),
            params![value, id],
        )
        .unwrap();
    }
    id
}

/// Store `verdict` as the ticket's.
pub fn store_verdict(conn: &Connection, ticket_id: &str, verdict: &StoredVerdict) {
    conn.execute(
        "INSERT INTO ticket_checks \
         (ticket_id, fingerprint, verdict, questions, run_id, checked_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            ticket_id,
            verdict.fingerprint,
            verdict.verdict,
            verdict.questions,
            verdict.run_id,
            verdict.checked_at
        ],
    )
    .unwrap();
}

/// A runner with process `pid` that heartbeated just now.
pub fn set_runner(conn: &Connection, pid: u32) {
    conn.execute(
        "INSERT OR REPLACE INTO queue_runner (id, pid, started_at, heartbeat_at, build) \
         VALUES (1, ?1, ?2, ?2, 'old-build')",
        params![pid, Utc::now().to_rfc3339()],
    )
    .unwrap();
}

/// Pause the queue.
pub fn set_pause(conn: &Connection, pause: &QueuePause) {
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES ('queue_pause', ?1)",
        [serde_json::to_string(pause).unwrap()],
    )
    .unwrap();
}

/// Forget that the queue was copied, as in a database that 0.34 last used: the test databases are
/// new ones, whose empty queue was copied when they were made.
pub fn not_copied_yet(conn: &Connection) {
    conn.execute(
        "DELETE FROM _conductor_meta WHERE key = 'queue_copied_to_runkon'",
        [],
    )
    .unwrap();
}

/// Copy the rows, as the first start of this version does.
pub fn copy(conn: &Connection) -> QueueCopyReport {
    not_copied_yet(conn);
    migrate_queue_to_runkon(conn).unwrap()
}
