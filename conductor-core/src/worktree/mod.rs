mod cleanup_lock;
pub(crate) mod derived_data;
mod git_helpers;
mod leftovers;
mod manager;
mod removal;
mod types;

#[cfg(test)]
mod tests;

pub(crate) use cleanup_lock::remove_merged_worktree;
pub use cleanup_lock::MergedWorktreeCleanup;
pub(crate) use git_helpers::{
    clone_repo, fetch_base_branch, lookup_merged, merged_prs_by_remote, sync_checkout_to_origin,
    tracked_changes,
};
pub use git_helpers::{list_remote_branches, remote_branch_exists, MainHealthStatus};
pub use leftovers::{Leftover, LeftoverReason, Leftovers, RepoError, UnpushedCommit};
pub use manager::{
    ensure_safe_worktree_name, get_ticket_id_by_branch, label_to_branch_prefix,
    source_id_for_worktree_name, worktree_name_for_ticket, ActiveRunBaseNotice, KeptWorktree,
    MergedCleanup, SetBaseBranchOptions, SetBaseBranchOutcome, WorktreeAdoptOptions,
    WorktreeCreateOptions, WorktreeManager,
};
pub use removal::{
    delete_worktree, delete_worktree_with, removal, removal_with, DeleteWorktree,
    WorktreeDeleteRefusal, WorktreeDeleteRefusalReason, WorktreeKey, WorktreeRemoval,
};
pub(crate) use types::{map_worktree_with_repo_row, worktree_with_repo_select, WorktreeWithRepo};
pub use types::{Worktree, WorktreeStatus, WorktreeWithStatus};

// Column constants used by both types.rs and manager.rs — live here to avoid circular deps.
const WORKTREE_COLUMNS: &str =
    "id, repo_id, slug, branch, path, ticket_id, status, created_at, completed_at, model, base_branch";

static WORKTREE_COLUMNS_W: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::db::prefix_columns(WORKTREE_COLUMNS, "w."));
