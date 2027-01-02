//! The cleanup of an item's worktree after its merge (#4352), with neither the API server nor the
//! TUI running.
//!
//! It runs on a thread of its own, one worktree at a time, so that git, `gh` and hooks never hold
//! up a poll. What goes wrong is logged and tried again, and in the end left to the server's timer.
//! Nothing here changes an item, and nothing is reported as the runner's last error.

use chrono::{DateTime, Duration, Utc};
use runkon_queue::ItemId;

use super::handoff::{Handoff, Polled};
use super::host::ConductorQueueHost;
use crate::db;
use crate::queue::QueueItem;
use crate::worktree::MergedWorktreeCleanup;

/// How long after a cleanup that couldn't be done it is tried again, in seconds.
pub(super) const RETRY_AFTER_SECS: i64 = 30;
/// How often a cleanup is tried.
pub(super) const MAX_CLEANUPS: u32 = 10;

/// A worktree to clean up.
#[derive(Debug)]
struct Pending {
    item: ItemId,
    worktree_id: String,
    label: String,
    /// How often it was tried.
    attempts: u32,
    due: DateTime<Utc>,
}

/// The cleanup on the thread.
struct Running {
    of: Pending,
    handoff: Handoff<Result<MergedWorktreeCleanup, String>>,
}

/// The worktrees of merged items that wait for their cleanup. Not stored: what a stopped runner
/// leaves is the server's to clean.
#[derive(Default)]
pub(super) struct MergedCleanups {
    pending: Vec<Pending>,
    running: Option<Running>,
}

impl MergedCleanups {
    /// Clean up the worktree of the merged `item`, if it has one, at the next [`Self::step`].
    pub(super) fn add(&mut self, item: &QueueItem) {
        let (Some(worktree_id), Ok(id)) = (item.worktree_id.clone(), item.id.parse::<ItemId>())
        else {
            return;
        };
        let running = self.running.as_ref().map(|r| &r.of);
        if self.pending.iter().chain(running).any(|p| p.item == id) {
            return;
        }
        self.pending.push(Pending {
            item: id,
            worktree_id,
            label: item.label(),
            attempts: 0,
            due: DateTime::<Utc>::MIN_UTC,
        });
    }

    /// Take the result of the cleanup on the thread, if it is there, and start the next one that
    /// is due. Never waits.
    pub(super) fn step(&mut self, host: &ConductorQueueHost, now: DateTime<Utc>) {
        if let Some(running) = self.running.take() {
            match running.handoff.poll(std::time::Duration::ZERO) {
                Polled::Waiting => {
                    self.running = Some(running);
                    return;
                }
                Polled::Ready(Ok(outcome)) => self.ended(running.of, outcome, now),
                Polled::Ready(Err(e)) => self.try_again(running.of, &e, now),
                Polled::Lost => self.try_again(running.of, "it ended without a result", now),
            }
        }
        let next = self
            .pending
            .iter()
            .position(|p| p.due <= now && is_stored_as_merged(host, p));
        if let Some(next) = next {
            let pending = self.pending.remove(next);
            self.start(host, pending, now);
        }
    }

    fn start(&mut self, host: &ConductorQueueHost, of: Pending, now: DateTime<Utc>) {
        let path = host.db.clone();
        let config = host.config.clone();
        let launcher = host.launcher.clone();
        let worktree_id = of.worktree_id.clone();
        let spawned = Handoff::spawn("queue-merged-cleanup", move || {
            db::open_database(&path)
                .and_then(|conn| launcher.clean_merged(&conn, &config, &worktree_id))
                .map_err(|e| e.to_string())
        });
        match spawned {
            Ok(handoff) => self.running = Some(Running { of, handoff }),
            Err(e) => self.try_again(of, &e.to_string(), now),
        }
    }

    /// Wait until the thread of the running cleanup, if there is one, has ended, and with it its
    /// database connection. Takes no result and starts nothing.
    #[cfg(test)]
    pub(super) fn wait_for_running(&self) {
        if let Some(running) = &self.running {
            running.handoff.wait_finished("a merged cleanup");
        }
    }

    /// Whether the thread of the running cleanup has ended, or `None` when none runs.
    #[cfg(test)]
    pub(super) fn is_running_thread_finished(&self) -> Option<bool> {
        self.running.as_ref().map(|r| r.handoff.is_finished())
    }

    fn ended(&mut self, of: Pending, outcome: MergedWorktreeCleanup, now: DateTime<Utc>) {
        let label = &of.label;
        match outcome {
            MergedWorktreeCleanup::Cleaned => {
                tracing::info!("queue: {label}: cleaned up its merged worktree");
            }
            MergedWorktreeCleanup::AlreadyGone => {
                tracing::debug!("queue: {label}: its merged worktree was already cleaned up");
            }
            MergedWorktreeCleanup::LocalWork(reason) => tracing::warn!(
                "queue: {label}: kept its merged worktree, which has {reason}; \
                 `conductor worktree leftovers` lists it"
            ),
            // GitHub can lag behind the merge.
            MergedWorktreeCleanup::NotMergedYet => {
                self.try_again(of, "GitHub shows no merged PR for it yet", now);
            }
            MergedWorktreeCleanup::LiveRun(reason) | MergedWorktreeCleanup::LockFailed(reason) => {
                self.try_again(of, &reason, now);
            }
        }
    }

    fn try_again(&mut self, mut of: Pending, why: &str, now: DateTime<Utc>) {
        of.attempts += 1;
        let label = &of.label;
        if of.attempts >= MAX_CLEANUPS {
            tracing::warn!(
                "queue: {label}: couldn't clean up its merged worktree after {} attempts, leaving \
                 it to the API server: {why}",
                of.attempts
            );
            return;
        }
        tracing::warn!("queue: {label}: its merged worktree isn't cleaned up yet: {why}");
        of.due = now + Duration::seconds(RETRY_AFTER_SECS);
        self.pending.push(of);
    }
}

/// Whether the item is stored as merged, or has left the queue. The host hears of a merge just
/// before that is stored, and a store that fails leaves the item in its merge.
fn is_stored_as_merged(host: &ConductorQueueHost, pending: &Pending) -> bool {
    match host.get(&pending.item) {
        Ok(item) => item.is_none_or(|item| item.is_done()),
        Err(e) => {
            tracing::warn!(
                "queue: {}: reading it before its worktree's cleanup: {e}",
                pending.label
            );
            false
        }
    }
}
