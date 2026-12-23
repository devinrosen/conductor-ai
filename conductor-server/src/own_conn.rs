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

/// One tick of a polling task of its own: take or open the connection, run `work` on it and
/// the task's `state` on a blocking thread, and keep both for the next tick.
///
/// `state` is `None` on the first tick, and after a tick that panicked: `init` then makes it
/// anew, and the connection that tick had is dropped. `None` when the tick was skipped (no
/// connection) or panicked, after a warning naming `who`.
pub async fn tick<S, T, F>(
    slot: &mut Option<Connection>,
    state: &mut Option<S>,
    db_path: &Path,
    who: &str,
    init: impl FnOnce() -> S,
    work: F,
) -> Option<T>
where
    S: Send + 'static,
    T: Send + 'static,
    F: FnOnce(&Connection, &mut S) -> T + Send + 'static,
{
    let conn = take_or_open(slot, db_path, who).await?;
    let mut owned = state.take().unwrap_or_else(init);
    match tokio::task::spawn_blocking(move || {
        let out = work(&conn, &mut owned);
        (conn, owned, out)
    })
    .await
    {
        Ok((conn, owned, out)) => {
            *slot = Some(conn);
            *state = Some(owned);
            Some(out)
        }
        Err(e) => {
            tracing::warn!("{who} panicked: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        conductor_core::db::open_database(&path).unwrap();
        (dir, path)
    }

    #[tokio::test]
    async fn tick_keeps_the_connection_and_state() {
        let (_d, path) = db();
        let (mut slot, mut state) = (None, None);
        for expected in 1..=2u32 {
            let n = tick(
                &mut slot,
                &mut state,
                &path,
                "t",
                || 0u32,
                |_c, s| {
                    *s += 1;
                    *s
                },
            )
            .await;
            assert_eq!(n, Some(expected));
            assert!(slot.is_some());
        }
    }

    #[tokio::test]
    async fn tick_resets_the_state_and_connection_after_a_panic() {
        let (_d, path) = db();
        let (mut slot, mut state) = (None, None);
        tick(&mut slot, &mut state, &path, "t", || 5u32, |_c, s| *s += 1).await;
        let out: Option<()> = tick(
            &mut slot,
            &mut state,
            &path,
            "t",
            || 5u32,
            |_c, _s| panic!("boom"),
        )
        .await;
        assert!(out.is_none());
        assert!(slot.is_none() && state.is_none());
        let n = tick(&mut slot, &mut state, &path, "t", || 5u32, |_c, s| *s).await;
        assert_eq!(n, Some(5));
    }

    #[tokio::test]
    async fn tick_skips_when_the_database_can_not_open() {
        let (mut slot, mut state) = (None, None);
        let bad = std::path::Path::new("/nonexistent-dir/x/t.db");
        let out = tick(&mut slot, &mut state, bad, "t", || 0u32, |_c, _s| ()).await;
        assert!(out.is_none());
    }
}
