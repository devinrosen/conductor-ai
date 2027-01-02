//! The start of a queued release (#4454) on a thread of its own.
//!
//! Starting a release fetches origin, checks and fast-forwards its worktree and launches the
//! `release` run: git and network work that must not hold the poll, or the passes of every other
//! repo wait for it. One thread per release starts it with its own database connection, and the
//! poll applies the result ([`QueueDriver`](super::passes::QueueDriver)). Not stored: a restart
//! starts over, and a release whose row still says `waiting` is started again.

use std::collections::HashMap;
use std::time::Duration;

use super::handoff::{Handoff, Polled};
use super::host::ConductorQueueHost;
use super::launcher::{ReleaseStart, ReleaseStartRequest};
use crate::db;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;

/// The starts in flight, by the id of the release's row.
#[derive(Default)]
pub(super) struct ReleaseStarts {
    running: HashMap<String, Handoff<Result<ReleaseStart>>>,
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
        let path = host.db.clone();
        let config = host.config.clone();
        let launcher = host.launcher.clone();
        let handoff = Handoff::spawn("queue-release-start", move || {
            db::open_database(&path).and_then(|conn| {
                let request = ReleaseStartRequest {
                    repo: &repo,
                    version: &version,
                };
                launcher.start_release(&conn, &config, &request)
            })
        })?;
        self.running.insert(id.to_string(), handoff);
        Ok(())
    }

    /// The result of the start of row `id`, waiting for it at most `wait`. `None` while it runs,
    /// or when none does. A thread that ended without a result gives an error.
    pub(super) fn take(&mut self, id: &str, wait: Duration) -> Option<Result<ReleaseStart>> {
        match self.running.get(id)?.poll(wait) {
            Polled::Ready(result) => {
                self.running.remove(id);
                Some(result)
            }
            Polled::Waiting => None,
            Polled::Lost => {
                self.running.remove(id);
                Some(Err(ConductorError::Workflow(
                    "the start of the release ended without a result".to_string(),
                )))
            }
        }
    }

    /// Wait until the threads of the starts in flight have ended. Takes no result.
    #[cfg(test)]
    pub(super) fn wait_for_running(&self) {
        for handoff in self.running.values() {
            handoff.wait_finished("a release start");
        }
    }
}
