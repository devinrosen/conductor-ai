//! The start of a queued release (#4454) on a thread of its own.
//!
//! Starting a release fetches origin, checks and fast-forwards its worktree and launches the
//! `release` run: git and network work that must not hold the poll, or the passes of every other
//! repo wait for it. One thread per release starts it with its own database connection, and the
//! poll applies the result ([`QueueDriver`](super::passes::QueueDriver)). Not stored: a restart
//! starts over, and a release whose row still says `waiting` is started again.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use super::host::ConductorQueueHost;
use super::launcher::{ReleaseStart, ReleaseStartRequest};
use crate::db;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;

/// A start on its thread.
struct Running {
    rx: mpsc::Receiver<Result<ReleaseStart>>,
    /// Dropped with it, which detaches the thread. Kept so that the tests can wait for the thread
    /// to end before their database goes.
    #[cfg_attr(not(test), allow(dead_code))]
    thread: std::thread::JoinHandle<()>,
}

/// The starts in flight, by the id of the release's row.
#[derive(Default)]
pub(super) struct ReleaseStarts {
    running: HashMap<String, Running>,
}

impl ReleaseStarts {
    /// Whether the start of the row `id` is in flight.
    pub(super) fn is_running(&self, id: &str) -> bool {
        self.running.contains_key(id)
    }

    /// Forget the starts of rows that are gone. Their threads end by themselves.
    pub(super) fn retain_rows(&mut self, keep: impl Fn(&str) -> bool) {
        self.running.retain(|id, _| keep(id));
    }

    /// Start release `version` of `repo` for the row `id`. An error means no thread could start.
    pub(super) fn start(
        &mut self,
        host: &ConductorQueueHost,
        id: &str,
        repo: Repo,
        version: String,
    ) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel();
        let path = host.db.clone();
        let config = host.config.clone();
        let launcher = host.launcher.clone();
        let thread = std::thread::Builder::new()
            .name("queue-release-start".to_string())
            .spawn(move || {
                let result = db::open_database(&path).and_then(|conn| {
                    let request = ReleaseStartRequest {
                        repo: &repo,
                        version: &version,
                    };
                    launcher.start_release(&conn, &config, &request)
                });
                // The runner may have stopped meanwhile.
                let _ = tx.send(result);
            })?;
        self.running.insert(id.to_string(), Running { rx, thread });
        Ok(())
    }

    /// The result of the start of row `id`, waiting for it at most `wait`. `None` while it runs,
    /// or when none does. A thread that ended without a result gives an error.
    pub(super) fn take(&mut self, id: &str, wait: Duration) -> Option<Result<ReleaseStart>> {
        let running = self.running.remove(id)?;
        let received = if wait.is_zero() {
            running
                .rx
                .try_recv()
                .map_err(|e| matches!(e, mpsc::TryRecvError::Disconnected))
        } else {
            running
                .rx
                .recv_timeout(wait)
                .map_err(|e| matches!(e, mpsc::RecvTimeoutError::Disconnected))
        };
        match received {
            Ok(result) => Some(result),
            Err(false) => {
                self.running.insert(id.to_string(), running);
                None
            }
            Err(true) => Some(Err(ConductorError::Workflow(
                "the start of the release ended without a result".to_string(),
            ))),
        }
    }

    /// Wait until the threads of the starts in flight have ended. Takes no result. Panics if one
    /// doesn't end within 30 s, unless the test is panicking already.
    #[cfg(test)]
    pub(super) fn wait_for_running(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for running in self.running.values() {
            while !running.thread.is_finished() {
                if std::time::Instant::now() >= deadline {
                    if std::thread::panicking() {
                        eprintln!("queue: a release start never ended");
                        return;
                    }
                    panic!("a release start never ended");
                }
                std::thread::park_timeout(Duration::from_millis(1));
            }
        }
    }
}
