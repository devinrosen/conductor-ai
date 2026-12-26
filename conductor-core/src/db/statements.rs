//! A count of the SQLite statements run on behalf of one piece of work, such as an API request.
//!
//! rusqlite's profile callback is a plain `fn` with one slot per connection, so it can't carry
//! state. The count goes through a per-thread *sink* instead: [`with_statement_sink`] sets it for
//! the duration of a closure, and every statement that finishes on that thread, on any connection
//! opened through `db` (they all install [`on_profile`]), adds one to it. A thread without a sink
//! counts nothing. Work handed to another thread carries the sink with
//! [`current_statement_sink`] and sets it there again.
//!
//! The callback then calls the slow-statement trace's, which does nothing when it is off.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

thread_local! {
    static SINK: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
}

/// Puts the previous sink back when the scope ends, also on a panic.
struct Restore(Option<Arc<AtomicU64>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        let _ = SINK.try_with(|s| {
            if let Ok(mut slot) = s.try_borrow_mut() {
                *slot = previous;
            }
        });
    }
}

/// Run `f` with `sink` counting the statements that finish on this thread. Scopes nest: the outer
/// sink is back when `f` returns.
pub fn with_statement_sink<R>(sink: &Arc<AtomicU64>, f: impl FnOnce() -> R) -> R {
    let previous = SINK.with(|s| s.borrow_mut().replace(Arc::clone(sink)));
    let _restore = Restore(previous);
    f()
}

/// The sink counting on this thread, if any, to carry into work on another thread.
pub fn current_statement_sink() -> Option<Arc<AtomicU64>> {
    SINK.try_with(|s| s.try_borrow().ok().and_then(|s| s.clone()))
        .ok()
        .flatten()
}

/// The profile callback of every connection: count, then trace.
pub(super) fn on_profile(sql: &str, dur: Duration) {
    // try_with / try_borrow: never panic inside a SQLite callback.
    let _ = SINK.try_with(|s| {
        if let Ok(slot) = s.try_borrow() {
            if let Some(sink) = slot.as_ref() {
                sink.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    super::trace::on_profile(sql, dur);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers;
    use rusqlite::Connection;

    fn run(conn: &Connection, times: usize) {
        for _ in 0..times {
            let _: i64 = conn
                .query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
                .unwrap();
        }
    }

    #[test]
    fn counts_statements_inside_the_scope_only() {
        let conn = test_helpers::create_test_conn();
        let sink = Arc::new(AtomicU64::new(0));
        run(&conn, 2);
        with_statement_sink(&sink, || run(&conn, 3));
        run(&conn, 2);
        assert_eq!(sink.load(Ordering::Relaxed), 3);
        assert!(current_statement_sink().is_none());
    }

    #[test]
    fn counts_on_a_file_database() {
        let (_db, conn) = test_helpers::create_file_test_db();
        let sink = Arc::new(AtomicU64::new(0));
        with_statement_sink(&sink, || run(&conn, 4));
        assert_eq!(sink.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn counts_on_a_connection_from_open_database() {
        let db = test_helpers::TestDb::new();
        let conn = crate::db::open_database(db.path()).unwrap();
        let sink = Arc::new(AtomicU64::new(0));
        with_statement_sink(&sink, || run(&conn, 2));
        assert_eq!(sink.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn nested_scopes_restore_the_outer_sink() {
        let conn = test_helpers::create_test_conn();
        let outer = Arc::new(AtomicU64::new(0));
        let inner = Arc::new(AtomicU64::new(0));
        with_statement_sink(&outer, || {
            run(&conn, 1);
            with_statement_sink(&inner, || run(&conn, 2));
            run(&conn, 1);
            assert!(Arc::ptr_eq(&current_statement_sink().unwrap(), &outer));
        });
        assert_eq!(outer.load(Ordering::Relaxed), 2);
        assert_eq!(inner.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_panic_restores_the_outer_sink() {
        let outer = Arc::new(AtomicU64::new(0));
        let inner = Arc::new(AtomicU64::new(0));
        with_statement_sink(&outer, || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_statement_sink(&inner, || panic!("boom"))
            }));
            assert!(r.is_err());
            assert!(Arc::ptr_eq(&current_statement_sink().unwrap(), &outer));
        });
    }

    #[test]
    fn another_thread_without_a_sink_counts_nothing() {
        let sink = Arc::new(AtomicU64::new(0));
        with_statement_sink(&sink, || {
            std::thread::spawn(|| {
                let conn = test_helpers::create_test_conn();
                run(&conn, 3);
            })
            .join()
            .unwrap();
        });
        assert_eq!(sink.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_carried_sink_counts_on_another_thread() {
        let sink = Arc::new(AtomicU64::new(0));
        with_statement_sink(&sink, || {
            let carried = current_statement_sink().unwrap();
            std::thread::spawn(move || {
                let conn = test_helpers::create_test_conn();
                with_statement_sink(&carried, || run(&conn, 3));
            })
            .join()
            .unwrap();
        });
        assert_eq!(sink.load(Ordering::Relaxed), 3);
    }
}
