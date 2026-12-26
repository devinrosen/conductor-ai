use std::path::PathBuf;

use runkon_notify::{DedupStore, NotifyError};

use crate::config::db_path;

/// SQLite-backed dedup store for notification events.
///
/// Opens a fresh connection ([`crate::db::open_writer`]: WAL, the 5 s busy timeout and
/// `synchronous = NORMAL`) per `try_claim` call to avoid threading
/// `Arc<Mutex<Connection>>` through all `fire_*` function signatures.
pub struct SqliteDedupStore {
    path: PathBuf,
}

impl SqliteDedupStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Create a store targeting the default conductor database path (`~/.conductor/conductor.db`).
    pub fn default_db() -> Self {
        Self { path: db_path() }
    }
}

/// Claim `(entity_id, event_type)` in `notification_log` on an existing connection.
///
/// Returns `true` when this call inserted the row (first claim), `false` when it already existed.
pub fn try_claim_notification(
    conn: &rusqlite::Connection,
    entity_id: &str,
    event_type: &str,
) -> crate::error::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let rows = conn.execute(
        "INSERT OR IGNORE INTO notification_log \
         (entity_id, event_type, fired_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![entity_id, event_type, now],
    )?;
    Ok(rows == 1)
}

/// Whether `(entity_id, event_type)` was claimed in `notification_log` already.
pub fn notification_claimed(
    conn: &rusqlite::Connection,
    entity_id: &str,
    event_type: &str,
) -> crate::error::Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM notification_log WHERE entity_id = ?1 AND event_type = ?2)",
        rusqlite::params![entity_id, event_type],
        |r| r.get(0),
    )?)
}

impl DedupStore for SqliteDedupStore {
    fn try_claim(&self, entity_id: &str, event_type: &str) -> runkon_notify::Result<bool> {
        let conn = crate::db::open_writer(&self.path)
            .map_err(|e| NotifyError::Dispatch(format!("dedup DB open: {e}")))?;

        try_claim_notification(&conn, entity_id, event_type).map_err(|e| {
            tracing::warn!(entity_id, event_type, "SqliteDedupStore error: {e}");
            NotifyError::Dispatch(format!("dedup DB error: {e}"))
        })
    }
}
