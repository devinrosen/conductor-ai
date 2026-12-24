//! One cleanup at a time: the lock and the claim that make two processes remove a merged worktree
//! only once (#4352).
//!
//! The API server, the queue runner, the TUI, ticket sync and the CLI can all find the same merged
//! worktree at the same moment. [`remove_merged_worktree`] is the only way they remove one.

use std::fs::File;
use std::path::Path;

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::git::git_in;

use super::git_helpers::{remove_git_artifacts, skip_for_live_run, skip_for_local_work};
use super::types::WorktreeWithRepo;
use super::WorktreeStatus;

/// What a cleanup did with one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergedWorktreeCleanup {
    /// Marked merged, and its folder and branch removed, by this call.
    Cleaned,
    /// Not active any more: another process or an earlier pass was first.
    AlreadyGone,
    /// GitHub has no merged PR that counts for it.
    NotMergedYet,
    /// Kept because a run is live in it, with the reason.
    LiveRun(String),
    /// Kept because it has work that isn't in the PR, with the reason.
    LocalWork(String),
    /// Kept because the cleanup lock couldn't be taken, with the reason.
    LockFailed(String),
}

/// An exclusive lock on removing worktrees of one repo, held until it is dropped or the process
/// dies. It is per repo and not per worktree, because two `git worktree remove` or `git branch -D`
/// calls in one repo also collide on git's own lock files.
///
/// It is a `flock` on a file beside the database, which is never deleted: a process could then
/// lock the deleted file while another locks a new one.
pub(crate) struct RepoCleanupLock {
    /// `None` for an in-memory database, which no other process has open.
    _file: Option<File>,
}

impl RepoCleanupLock {
    /// Wait for the lock of `repo_id` and take it.
    pub(crate) fn acquire(conn: &Connection, repo_id: &str) -> std::io::Result<Self> {
        let folder = crate::db::connection_db_path(conn)
            .and_then(|db| db.parent().map(|folder| folder.join("locks")));
        let Some(folder) = folder else {
            return Ok(Self { _file: None });
        };
        std::fs::create_dir_all(&folder)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(folder.join(format!("worktree-cleanup-{repo_id}.lock")))?;
        lock_exclusive(&file)?;
        Ok(Self { _file: Some(file) })
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the fd is valid for the lifetime of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &File) -> std::io::Result<()> {
    Ok(())
}

/// Remove the folder and the branch of `row`, whose PR merged with the head `head_oid`, and record
/// it as merged. Kept when a run is live in it or it has work that isn't in the PR.
///
/// Only one caller gets [`MergedWorktreeCleanup::Cleaned`]. What follows a removal (the remote
/// branch, the hooks, the pull of the base) is that caller's to do: the lock is free again by then,
/// because network calls and hooks can be slow.
pub(crate) fn remove_merged_worktree(
    conn: &Connection,
    row: &WorktreeWithRepo,
    head_oid: &str,
    derived_data: Option<&Path>,
) -> Result<MergedWorktreeCleanup> {
    let WorktreeWithRepo { wt, repo_path, .. } = row;
    let _lock = match RepoCleanupLock::acquire(conn, &wt.repo_id) {
        Ok(lock) => lock,
        Err(e) => {
            tracing::warn!(
                worktree = %wt.id,
                branch = %wt.branch,
                error = %e,
                "could not lock the worktree cleanup, keeping the worktree for a later pass"
            );
            return Ok(MergedWorktreeCleanup::LockFailed(e.to_string()));
        }
    };

    // Read again under the lock, before git looks at the folder: another process may have removed
    // it since `row` was read.
    let status: Option<WorktreeStatus> = conn
        .query_row(
            "SELECT status FROM worktrees WHERE id = :id",
            named_params! { ":id": wt.id },
            |r| r.get(0),
        )
        .optional()?;
    if status != Some(wt.status) {
        tracing::debug!(worktree = %wt.id, branch = %wt.branch, "worktree already cleaned up");
        return Ok(MergedWorktreeCleanup::AlreadyGone);
    }

    // A run may keep working in the directory after the PR merges (squash-merge and close steps);
    // deleting it underneath the run breaks every later command.
    if let Some(reason) = skip_for_live_run(conn, &wt.id, &wt.branch, &wt.path) {
        return Ok(MergedWorktreeCleanup::LiveRun(reason));
    }
    // A merged PR means the pushed branch is done, not that local work is.
    if let Some(reason) = skip_for_local_work(repo_path, &wt.path, &wt.branch, head_oid) {
        return Ok(MergedWorktreeCleanup::LocalWork(reason));
    }

    // The claim. A process without the lock (an older conductor) may have been first.
    let claimed = conn.execute(
        "UPDATE worktrees SET status = 'merged', completed_at = :now
         WHERE id = :id AND status = :status",
        named_params! {
            ":now": Utc::now().to_rfc3339(),
            ":id": wt.id,
            ":status": wt.status.as_str(),
        },
    )?;
    if claimed == 0 {
        return Ok(MergedWorktreeCleanup::AlreadyGone);
    }
    tracing::info!(
        worktree = %wt.id,
        branch = %wt.branch,
        "merged PR detected — cleaning up worktree"
    );
    remove_git_artifacts(repo_path, &wt.path, &wt.branch, derived_data);
    // Under the lock too: it can race with another process's `git worktree remove`.
    let _ = git_in(repo_path).args(["worktree", "prune"]).output();
    Ok(MergedWorktreeCleanup::Cleaned)
}
