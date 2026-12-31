//! The server ends when its database is gone (#4701).
//!
//! Every 30 seconds a task of its own looks whether the path of the database still leads to the
//! file the server opened first ([`DatabaseFile`]). After two failed looks in a row it prints the
//! line and ends the process at once with [`DATABASE_GONE_EXIT_CODE`], as a SIGTERM ends it: open
//! requests and event streams are cut off, because no request can be answered from a database that
//! is gone. A server that launchd keeps running is started again by it.

use std::time::Duration;

use conductor_core::db::{DatabaseFile, Gone, Look, Watcher, DATABASE_GONE_EXIT_CODE};
use tokio::time::MissedTickBehavior;

/// How often the server looks. No setting changes it: tests call [`watch`] with a short one.
const PERIOD: Duration = Duration::from_secs(30);

/// Start the task that looks at `file` every [`PERIOD`] and ends the server when it is gone.
pub fn spawn(file: DatabaseFile) {
    tokio::spawn(watch(PERIOD, file, end_server));
}

/// Look at `file` every `period`, the first one `period` from now, and call `on_gone` when two
/// looks in a row failed.
async fn watch<F: FnOnce(Gone)>(period: Duration, mut file: DatabaseFile, on_gone: F) {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        match file.look() {
            Look::Same => {}
            Look::Missed(miss) => tracing::warn!("{}", miss.warning(Watcher::Server)),
            Look::Gone(gone) => {
                on_gone(gone);
                return;
            }
        }
    }
}

/// The exit code and the last line of the server `pid` whose database is `gone`.
fn ending(gone: &Gone, pid: u32) -> (i32, String) {
    (DATABASE_GONE_EXIT_CODE, gone.line(Watcher::Server, pid))
}

/// End the server whose database is `gone`: the line in the log and on stderr, then the exit.
fn end_server(gone: Gone) {
    let (code, line) = ending(&gone, std::process::id());
    tracing::error!("{line}");
    eprintln!("{line}");
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::db::GoneWhy;
    use conductor_core::test_helpers::TestDb;
    use std::path::PathBuf;

    const SHORT: Duration = Duration::from_millis(50);

    /// Run [`watch`] on `db` every [`SHORT`], and receive what it would end the server with.
    fn watching(db: &TestDb) -> tokio::sync::oneshot::Receiver<Gone> {
        let file = DatabaseFile::at(db.path()).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(watch(SHORT, file, move |gone| {
            let _ = tx.send(gone);
        }));
        rx
    }

    #[tokio::test(start_paused = true)]
    async fn a_deleted_database_ends_the_server_within_three_looks() {
        let db = TestDb::new();
        let gone = watching(&db);
        std::fs::remove_file(db.path()).unwrap();
        // Two looks fail; the third is the margin. The clock is paused, so the bound is exact.
        let gone = tokio::time::timeout(SHORT * 3 + SHORT / 2, gone)
            .await
            .expect("gone within three looks")
            .unwrap();
        assert_eq!(gone.path, db.path());
        assert_eq!(gone.why, GoneWhy::Missing);
    }

    #[tokio::test(start_paused = true)]
    async fn a_replaced_database_ends_the_server_within_three_looks() {
        let db = TestDb::new();
        let gone = watching(&db);
        let other = db.path().with_extension("other");
        std::fs::write(&other, b"another file").unwrap();
        std::fs::rename(&other, db.path()).unwrap();
        let gone = tokio::time::timeout(SHORT * 3 + SHORT / 2, gone)
            .await
            .expect("gone within three looks")
            .unwrap();
        assert_eq!(gone.why, GoneWhy::Replaced);
        assert_eq!(std::fs::read(db.path()).unwrap(), b"another file");
    }

    #[tokio::test(start_paused = true)]
    async fn one_failed_look_with_the_file_back_at_the_next_changes_nothing() {
        let db = TestDb::new();
        let mut gone = watching(&db);
        let aside = db.path().with_extension("aside");
        // Away for one look only: between the first and the second.
        tokio::time::sleep(SHORT / 2).await;
        std::fs::rename(db.path(), &aside).unwrap();
        tokio::time::sleep(SHORT).await;
        std::fs::rename(&aside, db.path()).unwrap();
        tokio::time::sleep(SHORT * 5).await;
        assert!(gone.try_recv().is_err(), "the server goes on");
    }

    #[test]
    fn the_server_ends_with_exit_code_77_and_its_line() {
        let gone = Gone {
            path: PathBuf::from("/home/me/.conductor/conductor.db"),
            why: GoneWhy::Replaced,
        };
        let (code, line) = ending(&gone, 4712);
        assert_eq!(code, DATABASE_GONE_EXIT_CODE);
        assert_eq!(code, 77);
        assert_eq!(
            line,
            "the database /home/me/.conductor/conductor.db was replaced by another file: server \
             (pid 4712) ends. Start it again with `conductor server run`"
        );
    }
}
