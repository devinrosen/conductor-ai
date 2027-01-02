use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::git::{check_gh_output, check_output, git_in};
use crate::github::MergedPr;
use crate::repo::{slug_by_id, RepoManager};
use crate::tickets::TicketSyncer;

use super::cleanup_lock::{remove_merged_worktree, MergedWorktreeCleanup, RepoCleanupLock};
use super::derived_data;
use super::git_helpers::*;
use super::types::{
    map_worktree_row, map_worktree_with_repo_row, worktree_with_repo_select, Worktree,
    WorktreeStatus, WorktreeWithRepo, WorktreeWithStatus,
};
use super::{WORKTREE_COLUMNS, WORKTREE_COLUMNS_W};

/// Map a ticket label to the conventional-commit branch prefix it implies.
///
/// Matching is case-insensitive and exact (no substring matching).
/// First matching label wins. Returns `"feat"` when no label matches.
pub fn label_to_branch_prefix(labels: &[&str]) -> &'static str {
    for label in labels {
        match label.to_lowercase().as_str() {
            "bug" | "fix" | "security" => return "fix",
            "chore" | "maintenance" => return "chore",
            "documentation" | "docs" => return "docs",
            "refactor" => return "refactor",
            "test" | "testing" => return "test",
            "ci" | "build" => return "ci",
            "perf" | "performance" => return "perf",
            _ => {}
        }
    }
    "feat"
}

/// Turn a ticket's source_id into the form used inside a worktree name. A `/` becomes `-`,
/// because a worktree name can't contain one (see [`ensure_safe_worktree_name`]).
pub fn source_id_for_worktree_name(source_id: &str) -> String {
    source_id.replace('/', "-")
}

/// Derive a worktree name from a ticket's source_id and title.
/// Format: `feat-{source_id}-{slug}`, capped at 60 chars on a char boundary,
/// trailing hyphens stripped. The source_id goes through
/// [`source_id_for_worktree_name`].
pub fn worktree_name_for_ticket(source_id: &str, title: &str) -> String {
    let source_id = source_id_for_worktree_name(source_id);
    let title_slug = crate::text_util::slugify(title);
    let raw = format!("feat-{source_id}-{title_slug}");
    let end = raw.char_indices().nth(60).map_or(raw.len(), |(i, _)| i);
    raw[..end].trim_end_matches('-').to_string()
}

/// Refuse a new worktree name with a character outside letters, digits and `- _ . + @`, or one
/// that is only `.` or `..`. The name becomes a directory and a branch, which reach tmux and
/// shells (#3773). A `/` is refused because a worktree is one folder: `x/../../../y` would land
/// outside the workspace (#3793). Letters and digits are Unicode, because `text_util::slugify`
/// keeps them in names built from ticket titles.
///
/// [`WorktreeManager::create`] always runs this. It is public so a caller can refuse a name
/// before it prompts the user.
pub fn ensure_safe_worktree_name(name: &str) -> Result<()> {
    if matches!(name, "." | "..") {
        return Err(ConductorError::InvalidInput(format!(
            "worktree name {name:?} is a relative path, not a name"
        )));
    }
    let Some(c) = name.chars().find(|&c| !allowed_in_worktree_name(c)) else {
        return Ok(());
    };
    let message = match suggest_worktree_name(name) {
        Some(suggestion) => format!(
            "worktree name {name:?} contains '/'; a worktree is one folder and its name's \
             prefix sets the branch: use {suggestion:?}"
        ),
        None => format!(
            "worktree name {name:?} contains {c:?}; \
             use only letters, digits, '-', '_', '.', '+' and '@'"
        ),
    };
    Err(ConductorError::InvalidInput(message))
}

fn allowed_in_worktree_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '@')
}

/// The name to use instead of one containing `/`: its parts joined with `-`, without empty, `.`
/// and `..` parts. `None` when `name` has no `/` or the result would be refused too.
fn suggest_worktree_name(name: &str) -> Option<String> {
    if !name.contains('/') {
        return None;
    }
    let suggestion = name
        .split('/')
        .filter(|part| !matches!(*part, "" | "." | ".."))
        .collect::<Vec<_>>()
        .join("-");
    (!suggestion.is_empty() && suggestion.chars().all(allowed_in_worktree_name))
        .then_some(suggestion)
}

fn worktree_not_found(slug: impl Into<String>) -> impl FnOnce(rusqlite::Error) -> ConductorError {
    let slug = slug.into();
    move |e| match e {
        rusqlite::Error::QueryReturnedNoRows => ConductorError::WorktreeNotFound { slug },
        _ => ConductorError::Database(e),
    }
}

/// SQL fragment that LEFT JOINs the latest agent run per worktree.
///
/// Adds one extra column: `latest.status AS agent_status`.
/// Must be used together with `map_enriched_row`.
const AGENT_LATEST_JOIN: &str = "LEFT JOIN (\
        SELECT a.worktree_id, a.status \
        FROM agent_runs a \
        INNER JOIN (\
            SELECT worktree_id, MAX(started_at) AS max_started \
            FROM agent_runs \
            WHERE worktree_id IS NOT NULL \
            GROUP BY worktree_id\
        ) top ON a.worktree_id = top.worktree_id AND a.started_at = top.max_started \
        GROUP BY a.worktree_id\
    ) latest ON latest.worktree_id = w.id";

/// Returns the base SELECT+FROM+JOIN fragment for enriched worktree queries.
/// This includes all worktree columns plus ticket info and latest agent status.
/// To be used with `map_enriched_row`.
fn enriched_worktree_base() -> String {
    format!(
        "SELECT {cols}, latest.status AS agent_status, \
         t.title AS ticket_title, t.source_id AS ticket_number, t.url AS ticket_url \
         FROM worktrees w \
         {agent_join} \
         LEFT JOIN tickets t ON t.id = w.ticket_id",
        cols = *WORKTREE_COLUMNS_W,
        agent_join = AGENT_LATEST_JOIN,
    )
}

/// Map a row that contains the standard worktree columns followed by
/// `agent_status`, `ticket_title`, `ticket_number`, and `ticket_url`.
fn map_enriched_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorktreeWithStatus> {
    let worktree = map_worktree_row(row)?;
    let agent_status: Option<crate::agent::AgentRunStatus> = row.get("agent_status")?;
    let ticket_title: Option<String> = row.get("ticket_title")?;
    let ticket_number: Option<String> = row.get("ticket_number")?;
    let ticket_url: Option<String> = row.get("ticket_url")?;
    Ok(WorktreeWithStatus {
        worktree,
        agent_status,
        ticket_title,
        ticket_number,
        ticket_url,
    })
}

/// Options for [`WorktreeManager::set_base_branch`].
#[derive(Debug, Default)]
pub struct SetBaseBranchOptions {
    /// When `true`, rebase the worktree branch onto the new base before recording it.
    /// When `false` (default), reject with an error if the new base is not an ancestor of HEAD.
    pub rebase: bool,
}

/// Result of [`WorktreeManager::set_base_branch`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SetBaseBranchOutcome {
    /// Set when the worktree had an active workflow run at the time of the change.
    pub active_run: Option<ActiveRunBaseNotice>,
    /// Set when looking up the active run failed after the base was changed, so the caller
    /// can't tell whether a run is active.
    pub lookup_error: Option<String>,
}

impl SetBaseBranchOutcome {
    /// The user-facing warning for this outcome, if any. Shared by the MCP, CLI and TUI callers.
    pub fn warning(&self) -> Option<String> {
        if let Some(notice) = &self.active_run {
            Some(notice.warning())
        } else {
            self.lookup_error.as_ref().map(|e| {
                format!(
                    "Warning: could not check for an active workflow run: {e}. If one is active, it keeps its original base; the new base applies to the next run."
                )
            })
        }
    }
}

/// An active workflow run that keeps the base it started with after the worktree's base changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunBaseNotice {
    /// ID of the top-level active run.
    pub run_id: String,
    pub workflow_name: String,
    /// The run's `feature_base_branch` input, when it recorded one.
    pub run_base: Option<String>,
}

impl ActiveRunBaseNotice {
    /// One user-facing sentence shared by the MCP, CLI and TUI callers.
    pub fn warning(&self) -> String {
        let base = match &self.run_base {
            Some(b) => format!("base '{b}'"),
            None => "its original base".to_string(),
        };
        format!(
            "Warning: workflow run {} ({}) is active on this worktree and keeps using {}; the new base applies to the next run.",
            self.run_id, self.workflow_name, base
        )
    }
}

/// Options for creating a new worktree.
///
/// Passed to [`WorktreeManager::create`] to avoid a long positional argument list.
/// All fields are optional and default to `None` / `false`.
#[derive(Debug, Default)]
pub struct WorktreeCreateOptions {
    /// When `Some(n)`, the worktree is backed by the branch of PR #n instead
    /// of a newly-created branch. `from_branch` is ignored in that case.
    pub from_pr: Option<u32>,
    /// Start the worktree from an existing branch name instead of creating a
    /// new one.  Ignored when `from_pr` is set.
    pub from_branch: Option<String>,
    /// Associate the new worktree with this ticket: a ticket ULID, issue number
    /// (`42` / `#42`) or source ID (Jira key) of a ticket in this repo. Resolved
    /// before any git change; an unknown ticket fails without creating anything.
    pub ticket_id: Option<String>,
    /// When `true`, skip the dirty-state check. Use only after the caller has
    /// explicitly confirmed the user wants to proceed with uncommitted changes.
    /// A dirty checkout of the base branch is left untouched (not fast-forwarded) and
    /// the worktree branches from `origin/<base>`, with a warning.
    pub force_dirty: bool,
    /// Pre-computed health status from a prior `check_main_health()` call.
    /// When `Some` and the working tree is clean, the redundant `git status`
    /// inside `ensure_base_up_to_date()` is skipped.
    pub pre_health: Option<super::git_helpers::MainHealthStatus>,
    /// When `true`, cut the worktree from the freshly fetched `origin/<base>`: the
    /// fetch of `origin` is mandatory (a failure is an error), the base must exist on
    /// `origin`, and the local base branch's state never changes the start point. The
    /// queue sets this so a dependent always contains its blockers' merges. Ignored
    /// when `from_pr` is set.
    pub from_remote_base: bool,
}

/// Options for adopting an existing on-disk git worktree into conductor's DB.
#[derive(Default)]
pub struct WorktreeAdoptOptions {
    /// Override the branch name (defaults to `git branch --show-current`).
    pub branch: Option<String>,
    /// Override the base branch (defaults to repo default branch).
    pub base_branch: Option<String>,
    /// Associate the adopted worktree with this ticket: a ticket ULID, issue number
    /// (`42` / `#42`) or source ID (Jira key) of a ticket in this repo.
    pub ticket_id: Option<String>,
}

/// Write `branch.<branch>.remote = origin` and `branch.<branch>.merge = refs/heads/<branch>`
/// into the git config at `path`. This is the non-network equivalent of `git push -u origin <branch>`,
/// ensuring bare `git push` inside the worktree always targets the correct remote branch.
pub(crate) fn set_upstream_tracking(path: &Path, branch: &str) -> Result<()> {
    check_output(git_in(path).args(["config", &format!("branch.{branch}.remote"), "origin"]))?;
    check_output(git_in(path).args([
        "config",
        &format!("branch.{branch}.merge"),
        &format!("refs/heads/{branch}"),
    ]))?;
    Ok(())
}

/// Look up the `ticket_id` linked to the worktree on `branch` in `repo_id`.
///
/// Returns `Ok(Some(ticket_id))` when found, `Ok(None)` when the worktree has
/// no linked ticket, and `Err(WorktreeNotFound)` when no worktree exists for
/// that branch.
pub fn get_ticket_id_by_branch(
    conn: &Connection,
    repo_id: &str,
    branch: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT ticket_id FROM worktrees WHERE repo_id = :repo_id AND branch = :branch",
        named_params![":repo_id": repo_id, ":branch": branch],
        |row| row.get("ticket_id"),
    )
    .map_err(worktree_not_found(branch))
}

/// A merged worktree that cleanup kept because a run is still live in it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KeptWorktree {
    pub branch: String,
    pub reason: String,
}

/// Outcome of a merged-worktree cleanup pass.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MergedCleanup {
    /// Worktrees marked merged and removed.
    pub cleaned: usize,
    /// Worktrees kept (still `active`) because a workflow or agent run is live in them.
    pub kept_for_active_run: Vec<KeptWorktree>,
}

pub struct WorktreeManager<'a> {
    pub(super) conn: &'a Connection,
    pub(super) config: &'a Config,
    /// Where Xcode's build folders are, which go with their worktree. `None`: leave them alone.
    derived_data: Option<PathBuf>,
}

impl<'a> WorktreeManager<'a> {
    pub fn new(conn: &'a Connection, config: &'a Config) -> Self {
        Self {
            conn,
            config,
            derived_data: derived_data::default_dir(),
        }
    }

    /// Use `dir` as Xcode's DerivedData folder.
    #[cfg(test)]
    pub(crate) fn with_derived_data(mut self, dir: &Path) -> Self {
        self.derived_data = Some(dir.to_path_buf());
        self
    }

    #[cfg(test)]
    pub(crate) fn derived_data(&self) -> Option<&Path> {
        self.derived_data.as_deref()
    }

    /// Run a read-only health check on the base branch of `repo_slug`.
    ///
    /// Resolves the base branch in the same priority order as `create()`.
    /// Returns a `MainHealthStatus` describing dirty state and staleness.
    pub fn check_main_health(
        &self,
        repo_slug: &str,
        base_branch: Option<&str>,
    ) -> Result<super::git_helpers::MainHealthStatus> {
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let base = base_branch
            .map(|b| b.to_string())
            .unwrap_or_else(|| resolve_base_branch(&repo.local_path, &repo.default_branch));
        Ok(check_main_health(&repo.local_path, &base))
    }

    fn check_or_purge_existing_worktree(&self, repo_id: &str, slug: &str) -> Result<()> {
        let existing_status: Option<WorktreeStatus> = self
            .conn
            .query_row(
                "SELECT status FROM worktrees WHERE repo_id = :repo_id AND slug = :slug",
                named_params![":repo_id": repo_id, ":slug": slug],
                |row| row.get("status"),
            )
            .optional()?;

        match existing_status {
            Some(WorktreeStatus::Active) => Err(ConductorError::WorktreeAlreadyExists {
                slug: slug.to_string(),
            }),
            Some(_) => {
                self.conn.execute(
                    "DELETE FROM worktrees WHERE repo_id = :repo_id AND slug = :slug",
                    named_params![":repo_id": repo_id, ":slug": slug],
                )?;
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Resolve an optional user-supplied ticket spec (ticket ULID, issue number `42` /
    /// `#42`, or source ID such as a Jira key) to the ULID of a ticket in `repo`.
    fn resolve_ticket_spec(
        &self,
        repo: &crate::repo::Repo,
        spec: Option<String>,
    ) -> Result<Option<String>> {
        spec.map(|s| {
            TicketSyncer::new(self.conn)
                .resolve_in_repo(repo, &s)
                .map(|t| t.id)
        })
        .transpose()
    }

    /// Create a new worktree, ensuring the base branch is up to date first.
    ///
    /// Returns the created worktree and a list of non-fatal warnings
    /// (e.g., fetch failures, diverged base branch).
    ///
    /// When `from_pr` is `Some(n)`, the worktree is backed by the branch of PR #n
    /// instead of a newly-created branch.  `from_branch` is ignored in that case.
    ///
    /// When `force_dirty` is `true`, the dirty-state check inside
    /// `ensure_base_up_to_date()` is skipped and a dirty base checkout is not
    /// fast-forwarded (the worktree branches from `origin/<base>`). Use this only after the caller has
    /// explicitly confirmed the user wants to proceed with uncommitted changes.
    ///
    /// When `opts.pre_health` is `Some` and the health status shows a clean working tree,
    /// the redundant `git status --porcelain` call inside `ensure_base_up_to_date()` is
    /// skipped. Callers that already ran `check_main_health()` should pass the result here.
    ///
    /// The worktree is cut from the local base branch after fast-forwarding it, or from
    /// `origin/<base>` when the local branch is only behind but couldn't be
    /// fast-forwarded (for example, because it is checked out in another worktree).
    /// When `opts.from_remote_base` is `true`, it is always cut from the fetched
    /// `origin/<base>`, and a failed fetch or a base missing on origin is an error.
    ///
    /// A `name` with characters other than letters, digits and `- _ . + @`, or that is only `.`
    /// or `..`, is refused with `InvalidInput` before anything changes, also with `from_pr`.
    /// The PR's branch may contain `/`; only the worktree's name may not.
    pub fn create(
        &self,
        repo_slug: &str,
        name: &str,
        opts: WorktreeCreateOptions,
    ) -> Result<(Worktree, Vec<String>)> {
        let WorktreeCreateOptions {
            from_pr,
            from_branch,
            ticket_id,
            force_dirty,
            pre_health,
            from_remote_base,
        } = opts;
        ensure_safe_worktree_name(name)?;
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        // Resolve the ticket (ULID, issue number or source ID) before any git or
        // filesystem change, so an unknown ticket leaves nothing behind.
        let ticket_id = self.resolve_ticket_spec(&repo, ticket_id)?;

        // Determine branch name and worktree slug.
        // "bug-" slugs are preserved as-is but map to "fix/" in git.
        const SLUG_PREFIXES: &[(&str, &str)] = &[
            ("fix-", "fix"),
            ("bug-", "fix"),
            ("feat-", "feat"),
            ("release-", "release"),
            ("chore-", "chore"),
            ("docs-", "docs"),
            ("refactor-", "refactor"),
            ("test-", "test"),
            ("ci-", "ci"),
            ("perf-", "perf"),
        ];
        let (wt_slug, branch) =
            if let Some(&(dash, slash)) = SLUG_PREFIXES.iter().find(|(d, _)| name.starts_with(d)) {
                let clean = name.strip_prefix(dash).unwrap();
                (format!("{dash}{clean}"), format!("{slash}/{clean}"))
            } else {
                (format!("feat-{name}"), format!("feat/{name}"))
            };

        self.check_or_purge_existing_worktree(&repo.id, &wt_slug)?;

        // Auto-clone if the local path doesn't exist on disk yet
        if !Path::new(&repo.local_path).exists() {
            clone_repo(&repo.remote_url, &repo.local_path, false)?;
        }

        let wt_path = Path::new(&repo.workspace_dir).join(&wt_slug);

        // Ensure the per-repo workspace directory exists
        std::fs::create_dir_all(&repo.workspace_dir)?;

        // (branch_name, base_branch_for_db, warnings, created_branch)
        //
        // `created_branch` is true only when this call ran `git branch`, so a rollback
        // deletes a branch it made and never a PR branch that may predate the call.
        let (branch, base_for_db, warnings, created_branch) = if let Some(pr_number) = from_pr {
            // --from-pr path: fetch the PR branch and record the PR's base branch
            // so that create_pr can target the correct base.
            let (pr_branch, pr_base) = fetch_pr_branch(&repo.local_path, pr_number)?;
            (pr_branch, Some(pr_base), Vec::new(), false)
        } else {
            // Normal path: resolve base, ensure it's up to date, create a new branch.
            //
            // `resolve_and_update_base` handles:
            //   - explicit from_branch with prefix fallback (feat/, fix/)
            //   - auto-creating a local tracking branch from remote
            //   - non-checkout fast-forward updates
            let pre_verified_clean = pre_health
                .map(|h| !h.is_dirty && !h.status_check_failed)
                .unwrap_or(false);
            let (base, update) = resolve_and_update_base(
                &repo.local_path,
                from_branch.as_deref(),
                &repo.default_branch,
                BaseUpdateOptions {
                    force_dirty,
                    pre_verified_clean,
                    require_remote_base: from_remote_base,
                },
            )?;
            check_output(git_in(&repo.local_path).args([
                "branch",
                "--",
                &branch,
                &update.start_point,
            ]))?;
            (branch, Some(base), update.warnings, true)
        };

        // Create git worktree
        if let Err(e) = check_output(git_in(&repo.local_path).args([
            "worktree",
            "add",
            &wt_path.to_string_lossy(),
            &branch,
        ])) {
            if created_branch {
                delete_local_branch(&repo.local_path, &branch);
            }
            return Err(e);
        }

        // From here on, any failure removes the worktree (and the branch this call
        // created) before returning, so a retry starts clean.
        let wt_path_str = wt_path.to_string_lossy().to_string();
        let rollback = |branch: &str, e: &ConductorError| {
            tracing::warn!(
                worktree = %wt_path_str,
                branch = %branch,
                error = %e,
                "worktree create failed after git worktree add; rolling back"
            );
            remove_worktree_dir(&repo.local_path, &wt_path_str, self.derived_data.as_deref());
            if created_branch {
                delete_local_branch(&repo.local_path, branch);
            }
        };

        // Set upstream tracking config so bare `git push` targets the correct remote branch.
        // This is the non-network equivalent of `git push -u origin <branch>`.
        if let Err(e) = set_upstream_tracking(&wt_path, &branch) {
            rollback(&branch, &e);
            return Err(e);
        }

        // Detect and install deps
        install_deps(&wt_path);

        let id = crate::new_id();
        let now = Utc::now().to_rfc3339();

        let worktree = Worktree {
            id: id.clone(),
            repo_id: repo.id.clone(),
            slug: wt_slug,
            branch,
            path: wt_path_str.clone(),
            ticket_id,
            status: WorktreeStatus::Active,
            created_at: now,
            completed_at: None,
            model: None,
            base_branch: base_for_db.clone(),
        };

        let inserted = self.conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, ticket_id, status, created_at, base_branch)
             VALUES (:id, :repo_id, :slug, :branch, :path, :ticket_id, :status, :created_at, :base_branch)",
            named_params![
                ":id": worktree.id,
                ":repo_id": worktree.repo_id,
                ":slug": worktree.slug,
                ":branch": worktree.branch,
                ":path": worktree.path,
                ":ticket_id": worktree.ticket_id,
                ":status": worktree.status,
                ":created_at": worktree.created_at,
                ":base_branch": worktree.base_branch,
            ],
        );
        if let Err(e) = inserted {
            let e = ConductorError::from(e);
            rollback(&worktree.branch, &e);
            return Err(e);
        }

        crate::notify::fire_worktree_created(
            self.conn,
            self.config.notify_hooks(),
            &crate::notify::WorktreeEventArgs::from_worktree(
                &repo.slug,
                &worktree,
                from_pr.map(u64::from),
            ),
        );

        Ok((worktree, warnings))
    }

    /// Fire `worktree.removed` for `wt` (once per worktree ID). Hook failures are only logged.
    fn fire_removed(
        &self,
        repo_slug: &str,
        wt: &Worktree,
        reason: crate::notify::WorktreeRemovedReason,
        pr_number: Option<u64>,
    ) {
        crate::notify::fire_worktree_removed(
            self.conn,
            self.config.notify_hooks(),
            &crate::notify::WorktreeEventArgs::from_worktree(repo_slug, wt, pr_number),
            reason,
        );
    }

    /// Register an existing on-disk git worktree into conductor's DB without
    /// creating new git branches or running `git worktree add`.
    ///
    /// Validates that `path` is a real git worktree of the repo (via
    /// `git worktree list --porcelain`), derives `branch` and `slug` from
    /// on-disk state, and inserts the `worktrees` row with `status = 'active'`.
    ///
    /// Refuses if an Active row already exists for `(repo_id, slug)`.
    /// A completed (merged/abandoned) row is purged to allow re-adoption.
    pub fn adopt(
        &self,
        repo_slug: &str,
        path: &Path,
        opts: WorktreeAdoptOptions,
    ) -> Result<Worktree> {
        let WorktreeAdoptOptions {
            branch: opt_branch,
            base_branch: opt_base_branch,
            ticket_id,
        } = opts;

        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        // Resolve the ticket (ULID, issue number or source ID) before touching git.
        let ticket_id = self.resolve_ticket_spec(&repo, ticket_id)?;

        // Canonicalize the path (resolve symlinks, must exist on disk).
        let canonical_path = std::fs::canonicalize(path).map_err(|e| {
            ConductorError::InvalidInput(format!("cannot resolve path '{}': {e}", path.display()))
        })?;

        // Validate path appears in `git worktree list --porcelain` for this repo.
        let output =
            check_output(git_in(&repo.local_path).args(["worktree", "list", "--porcelain"]))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let is_registered_worktree = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|wt_path| {
                std::fs::canonicalize(wt_path).ok().as_deref() == Some(canonical_path.as_path())
            });

        if !is_registered_worktree {
            return Err(ConductorError::InvalidInput(format!(
                "path '{}' is not a git worktree of repo '{repo_slug}'",
                canonical_path.display()
            )));
        }

        // Derive slug from the basename of the path (matches create() convention).
        let slug = canonical_path
            .file_name()
            .ok_or_else(|| {
                ConductorError::InvalidInput(format!(
                    "cannot derive slug from path '{}'",
                    canonical_path.display()
                ))
            })?
            .to_string_lossy()
            .to_string();

        // Derive branch from on-disk state if not explicitly provided.
        let branch = match opt_branch {
            Some(b) => b,
            None => {
                let out = check_output(git_in(&canonical_path).args(["branch", "--show-current"]))?;
                let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if b.is_empty() {
                    return Err(ConductorError::InvalidInput(
                        "worktree is in detached HEAD state; supply --branch to adopt it".into(),
                    ));
                }
                b
            }
        };

        // Derive base_branch using the same logic as create().
        let base_branch = Some(
            opt_base_branch
                .unwrap_or_else(|| resolve_base_branch(&repo.local_path, &repo.default_branch)),
        );

        self.check_or_purge_existing_worktree(&repo.id, &slug)?;

        let id = crate::new_id();
        let now = Utc::now().to_rfc3339();

        let worktree = Worktree {
            id: id.clone(),
            repo_id: repo.id.clone(),
            slug,
            branch,
            path: canonical_path.to_string_lossy().to_string(),
            ticket_id,
            status: WorktreeStatus::Active,
            created_at: now,
            completed_at: None,
            model: None,
            base_branch,
        };

        self.conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, ticket_id, status, created_at, base_branch)
             VALUES (:id, :repo_id, :slug, :branch, :path, :ticket_id, :status, :created_at, :base_branch)",
            named_params![
                ":id": worktree.id,
                ":repo_id": worktree.repo_id,
                ":slug": worktree.slug,
                ":branch": worktree.branch,
                ":path": worktree.path,
                ":ticket_id": worktree.ticket_id,
                ":status": worktree.status,
                ":created_at": worktree.created_at,
                ":base_branch": worktree.base_branch,
            ],
        )?;

        Ok(worktree)
    }

    /// Create a set of worktrees from a ticket dependency graph.
    ///
    /// Tickets are topologically sorted by their `blocks` relationships so each
    /// worktree is branched from its blocker's branch rather than `root_branch`.
    /// Fails fast if a cycle is detected or a ticket ID cannot be resolved.
    pub fn create_from_dep_graph(
        &self,
        repo_slug: &str,
        root_branch: &str,
        ticket_ids: &[String],
    ) -> Result<Vec<(Worktree, Vec<String>)>> {
        if ticket_ids.is_empty() {
            return Ok(vec![]);
        }

        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        // Resolve all caller-supplied IDs in 2 DB queries (batch ULID + batch source_id).
        // A leading `#` on an issue number (`#42`) is accepted.
        let syncer = TicketSyncer::new(self.conn);
        let tickets = syncer.resolve_specs_in_repo(&repo, ticket_ids)?;

        // Build the set of internal ULIDs for intra-set edge filtering.
        let ulid_set: Vec<String> = tickets.iter().map(|t| t.id.clone()).collect();

        // Delegate to TicketSyncer which owns the ticket_dependencies table.
        // Returns (from_ticket_id, to_ticket_id) pairs where both endpoints are
        // in the set and dep_type = 'blocks'.
        let edges = syncer.get_blocks_edges_within_set(&ulid_set)?;

        // Cycle detection — fail early with a clear message.
        if let Some(cycle) = crate::graph::detect_cycles(&ulid_set, &edges) {
            // Map ULIDs back to source_ids for a human-readable error.
            let id_map: HashMap<&str, &str> = tickets
                .iter()
                .map(|t| (t.id.as_str(), t.source_id.as_str()))
                .collect();
            let cycle_display: Vec<&str> = cycle
                .iter()
                .map(|id| id_map.get(id.as_str()).copied().unwrap_or(id.as_str()))
                .collect();
            return Err(ConductorError::InvalidInput(format!(
                "ticket dependency cycle detected: {}",
                cycle_display.join(" → ")
            )));
        }

        // Topological sort — dependencies first.
        let sorted_ids = crate::graph::topological_sort(&ulid_set, &edges);

        // Build a lookup map: ticket ULID → Ticket.
        let ticket_map: HashMap<&str, &crate::tickets::Ticket> =
            tickets.iter().map(|t| (t.id.as_str(), t)).collect();

        // Build blocker map: ticket ULID → Vec<blocker ULIDs in set>
        // edge = (blocker, dependent), so for each edge (from, to): to's blocker is from.
        let mut blockers_map: HashMap<&str, Vec<&str>> = HashMap::new();
        for id in &ulid_set {
            blockers_map.entry(id.as_str()).or_default();
        }
        for (from, to) in &edges {
            blockers_map
                .entry(to.as_str())
                .or_default()
                .push(from.as_str());
        }

        // Pre-validate: fail before any git I/O if any ticket has multiple in-set blockers.
        for (ticket_ulid, blockers) in &blockers_map {
            if blockers.len() > 1 {
                let ticket_src = ticket_map
                    .get(*ticket_ulid)
                    .map(|t| t.source_id.as_str())
                    .unwrap_or(*ticket_ulid);
                let blocker_src: Vec<&str> = blockers
                    .iter()
                    .filter_map(|id| ticket_map.get(*id).map(|t| t.source_id.as_str()))
                    .collect();
                return Err(ConductorError::InvalidInput(format!(
                    "ticket {} has multiple in-set blockers ({}); ambiguous branch stacking",
                    ticket_src,
                    blocker_src.join(", ")
                )));
            }
        }

        // Create worktrees in topo order, tracking created branches by ticket ULID.
        let mut created_branches: HashMap<String, String> = HashMap::new();
        let mut results: Vec<(Worktree, Vec<String>)> = Vec::with_capacity(sorted_ids.len());

        for ticket_ulid in &sorted_ids {
            let ticket = match ticket_map.get(ticket_ulid.as_str()) {
                Some(t) => t,
                None => {
                    return Err(ConductorError::TicketNotFound {
                        id: ticket_ulid.clone(),
                    });
                }
            };

            let wt_name = worktree_name_for_ticket(&ticket.source_id, &ticket.title);

            // Determine from_branch: single in-set blocker → its branch; no blocker → root_branch.
            let in_set_blockers = blockers_map
                .get(ticket_ulid.as_str())
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let from_branch = match in_set_blockers {
                [] => root_branch.to_string(),
                [blocker_id] => match created_branches.get(*blocker_id) {
                    Some(branch) => branch.clone(),
                    None => {
                        return Err(ConductorError::InvalidInput(format!(
                            "ticket {}: blocker {} has no created worktree (topo sort error)",
                            ticket.source_id, blocker_id
                        )));
                    }
                },
                _ => unreachable!("pre-validation above ensures at most one in-set blocker"),
            };

            let opts = WorktreeCreateOptions {
                from_branch: Some(from_branch),
                ticket_id: Some(ticket.id.clone()),
                ..Default::default()
            };
            let (wt, warnings) = self.create(repo_slug, &wt_name, opts)?;
            created_branches.insert(ticket_ulid.clone(), wt.branch.clone());
            results.push((wt, warnings));
        }

        Ok(results)
    }

    pub fn get_by_id(&self, id: &str) -> Result<Worktree> {
        self.conn
            .query_row(
                &format!("SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE id = :id"),
                named_params![":id": id],
                map_worktree_row,
            )
            .map_err(worktree_not_found(id))
    }

    /// Fetch a worktree by ID, returning `WorktreeNotFound` if it does not exist
    /// or does not belong to `repo_id`.
    pub fn get_by_id_for_repo(&self, id: &str, repo_id: &str) -> Result<Worktree> {
        self.conn
            .query_row(
                &format!("SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE id = :id AND repo_id = :repo_id"),
                named_params![":id": id, ":repo_id": repo_id],
                map_worktree_row,
            )
            .map_err(worktree_not_found(id))
    }

    /// Fetch multiple worktrees by their IDs in a single query.
    /// Returns an empty Vec when `ids` is empty (avoids a syntax-error `IN ()` clause).
    pub fn get_by_ids(&self, ids: &[&str]) -> Result<Vec<Worktree>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = crate::db::sql_placeholders(ids.len());
        let sql = format!("SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE id IN ({placeholders})");
        query_collect(
            self.conn,
            &sql,
            rusqlite::params_from_iter(ids.iter()),
            map_worktree_row,
        )
    }

    pub fn get_by_slug(&self, repo_id: &str, slug: &str) -> Result<Worktree> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id AND slug = :slug"
                ),
                named_params![":repo_id": repo_id, ":slug": slug],
                map_worktree_row,
            )
            .map_err(worktree_not_found(slug))
    }

    pub fn get_by_branch(&self, repo_id: &str, branch: &str) -> Result<Worktree> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id AND branch = :branch"
                ),
                named_params![":repo_id": repo_id, ":branch": branch],
                map_worktree_row,
            )
            .map_err(worktree_not_found(branch))
    }

    /// Try to resolve a worktree by slug, then branch name, then registered path
    /// (trailing slash ignored; canonicalized when the path exists).
    /// If none match, returns an error naming the repo, the expected form and
    /// the closest slugs.
    pub fn get_by_slug_or_branch(&self, repo_id: &str, slug_or_branch: &str) -> Result<Worktree> {
        match self.get_by_slug(repo_id, slug_or_branch) {
            Ok(wt) => return Ok(wt),
            Err(ConductorError::WorktreeNotFound { .. }) => {}
            Err(e) => return Err(e),
        }

        match self.get_by_branch(repo_id, slug_or_branch) {
            Ok(wt) => return Ok(wt),
            Err(ConductorError::WorktreeNotFound { .. }) => {}
            Err(e) => return Err(e),
        }

        let looks_like_path = slug_or_branch.contains('/')
            || slug_or_branch.starts_with('~')
            || slug_or_branch.starts_with('.');
        if looks_like_path {
            if let Some(wt) = self.get_by_path(repo_id, slug_or_branch)? {
                return Ok(wt);
            }
            if let Some((other_slug, repo_slug)) =
                self.find_path_in_other_repo(repo_id, slug_or_branch)
            {
                return Err(ConductorError::WorktreeNotFound {
                    slug: format!(
                        "\"{slug_or_branch}\" is worktree {other_slug} of repo {repo_slug}, not this repo"
                    ),
                });
            }
        }

        let repo_slug = slug_by_id(self.conn, repo_id).unwrap_or_else(|_| repo_id.to_string());
        let available = self.list_by_repo_id(repo_id, false).unwrap_or_default();
        let slugs: Vec<&str> = available.iter().map(|w| w.slug.as_str()).collect();
        let needle = slug_or_branch
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(slug_or_branch);
        let closest = closest_slugs(needle, &slugs, 3);
        let example = if closest.is_empty() {
            String::new()
        } else {
            format!(", e.g. {}", closest.join(", "))
        };
        Err(ConductorError::WorktreeNotFound {
            slug: format!(
                "no worktree named \"{slug_or_branch}\" in {repo_slug}; pass a worktree slug, branch or path (conductor worktree list {repo_slug}){example}"
            ),
        })
    }

    /// Normalize a user-supplied path: expand `~`, make absolute, trim trailing `/`.
    fn normalize_path_arg(arg: &str) -> String {
        let mut p = arg.to_string();
        if p == "~" || p.starts_with("~/") {
            if let Ok(home) = std::env::var("HOME") {
                p = format!("{}{}", home.trim_end_matches('/'), &p[1..]);
            }
        }
        if !p.starts_with('/') {
            if let Ok(cwd) = std::env::current_dir() {
                p = cwd.join(&p).to_string_lossy().into_owned();
            }
        }
        while p.len() > 1 && p.ends_with('/') {
            p.pop();
        }
        p
    }

    /// Resolve a worktree of `repo_id` by its registered path.
    fn get_by_path(&self, repo_id: &str, arg: &str) -> Result<Option<Worktree>> {
        let path = Self::normalize_path_arg(arg);
        let exact = self
            .conn
            .query_row(
                &format!(
                    "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id AND path = :path"
                ),
                named_params![":repo_id": repo_id, ":path": path],
                map_worktree_row,
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let Ok(canon) = std::fs::canonicalize(&path) else {
            return Ok(None);
        };
        Ok(self
            .list_by_repo_id(repo_id, false)?
            .into_iter()
            .find(|w| std::fs::canonicalize(&w.path).ok().as_deref() == Some(canon.as_path())))
    }

    /// If `arg` is the path of a worktree in a different repo, return
    /// `(worktree slug, repo slug)`.
    fn find_path_in_other_repo(&self, repo_id: &str, arg: &str) -> Option<(String, String)> {
        let path = Self::normalize_path_arg(arg);
        self.conn
            .query_row(
                "SELECT w.slug, r.slug FROM worktrees w JOIN repos r ON r.id = w.repo_id \
                 WHERE w.path = :path AND w.repo_id != :repo_id LIMIT 1",
                named_params![":path": path, ":repo_id": repo_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn list_by_repo_id(&self, repo_id: &str, active_only: bool) -> Result<Vec<Worktree>> {
        let status_filter = if active_only {
            " AND status = 'active'"
        } else {
            ""
        };
        let query = format!(
            "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id{} ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, created_at",
            status_filter
        );
        query_collect(
            self.conn,
            &query,
            named_params![":repo_id": repo_id],
            map_worktree_row,
        )
    }

    pub fn list_by_repo_id_and_base_branch(
        &self,
        repo_id: &str,
        base_branch: &str,
    ) -> Result<Vec<Worktree>> {
        let query = format!(
            "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id AND base_branch = :base_branch AND status = 'active' ORDER BY created_at"
        );
        query_collect(
            self.conn,
            &query,
            named_params![":repo_id": repo_id, ":base_branch": base_branch],
            map_worktree_row,
        )
    }

    /// Shared query builder for [`list`] and [`list_paginated`].
    ///
    /// `pagination` is `Some((limit, offset))` to add `LIMIT ?N OFFSET ?M`; `None` for unbounded.
    fn list_inner(
        &self,
        repo_slug: Option<&str>,
        active_only: bool,
        pagination: Option<(usize, usize)>,
    ) -> Result<Vec<Worktree>> {
        let status_filter = if active_only {
            " AND status = 'active'"
        } else {
            ""
        };

        let base_query = match repo_slug {
            Some(_) => format!(
                "SELECT {} FROM worktrees w JOIN repos r ON r.id = w.repo_id WHERE r.slug = :slug{} ORDER BY CASE WHEN w.status = 'active' THEN 0 ELSE 1 END, w.created_at",
                *WORKTREE_COLUMNS_W,
                status_filter,
            ),
            None => format!(
                "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE 1=1{} ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, created_at",
                status_filter,
            ),
        };

        match (repo_slug, pagination) {
            (Some(slug), Some((limit, offset))) => {
                let query = format!("{base_query} LIMIT :limit OFFSET :offset");
                query_collect(
                    self.conn,
                    &query,
                    named_params![":slug": slug, ":limit": limit as i64, ":offset": offset as i64],
                    map_worktree_row,
                )
            }
            (Some(slug), None) => query_collect(
                self.conn,
                &base_query,
                named_params![":slug": slug],
                map_worktree_row,
            ),
            (None, Some((limit, offset))) => {
                let query = format!("{base_query} LIMIT :limit OFFSET :offset");
                query_collect(
                    self.conn,
                    &query,
                    named_params![":limit": limit as i64, ":offset": offset as i64],
                    map_worktree_row,
                )
            }
            (None, None) => query_collect(self.conn, &base_query, [], map_worktree_row),
        }
    }

    pub fn list(&self, repo_slug: Option<&str>, active_only: bool) -> Result<Vec<Worktree>> {
        self.list_inner(repo_slug, active_only, None)
    }

    pub fn list_paginated(
        &self,
        repo_slug: Option<&str>,
        active_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Worktree>> {
        self.list_inner(repo_slug, active_only, Some((limit, offset)))
    }

    /// Fetch a worktree by ID, returning a `WorktreeWithStatus` with ticket info populated.
    pub fn get_by_id_enriched(&self, id: &str) -> Result<WorktreeWithStatus> {
        self.conn
            .query_row(
                &format!("{base} WHERE w.id = :id", base = enriched_worktree_base()),
                named_params![":id": id],
                map_enriched_row,
            )
            .map_err(worktree_not_found(id))
    }

    /// List worktrees for a repo with ticket info populated.
    /// Does not modify `list_by_repo_id` to avoid breaking internal callers.
    pub fn list_by_repo_id_enriched(
        &self,
        repo_id: &str,
        active_only: bool,
    ) -> Result<Vec<WorktreeWithStatus>> {
        let status_filter = if active_only {
            " AND w.status = 'active'"
        } else {
            ""
        };
        let sql = format!(
            "{base} \
             WHERE w.repo_id = :repo_id{status_filter} \
             ORDER BY CASE WHEN w.status = 'active' THEN 0 ELSE 1 END, w.created_at",
            base = enriched_worktree_base(),
            status_filter = status_filter,
        );
        query_collect(
            self.conn,
            &sql,
            named_params![":repo_id": repo_id],
            map_enriched_row,
        )
    }

    /// Walk up from `cwd` and return the worktree whose `path` is a prefix of (or equals) `cwd`.
    ///
    /// When multiple worktrees match (nested paths), the one with the longest path wins,
    /// ensuring the most-specific worktree is returned.
    ///
    /// Returns `None` when no registered worktree matches.
    pub fn find_by_cwd(&self, cwd: &Path) -> Result<Option<Worktree>> {
        let worktrees = self.list(None, false)?;
        let found = worktrees
            .into_iter()
            .filter(|wt| crate::repo::dir_contains(&wt.path, cwd))
            .max_by_key(|wt| wt.path.len());
        Ok(found)
    }

    /// Delete without asking whether the worktree is in use or has work, for core's tests. An
    /// interface calls [`super::delete_worktree`] (#4827).
    #[cfg(test)]
    pub(crate) fn delete(&self, repo_slug: &str, name: &str) -> Result<Worktree> {
        self.delete_with_merge_check(repo_slug, name, crate::github::merged_pr_for_branch)
    }

    /// [`Self::delete`] with an injectable merged-PR lookup
    /// (`(remote_url, branch) -> Option<MergedPr>`), so tests stay off the network.
    #[cfg(test)]
    pub(crate) fn delete_with_merge_check(
        &self,
        repo_slug: &str,
        name: &str,
        merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
    ) -> Result<Worktree> {
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        let worktree = self
            .conn
            .query_row(
                &format!(
                    "SELECT {WORKTREE_COLUMNS} FROM worktrees WHERE repo_id = :repo_id AND slug = :slug"
                ),
                named_params![":repo_id": repo.id, ":slug": name],
                map_worktree_row,
            )
            .map_err(worktree_not_found(name))?;

        self.delete_internal(&repo, worktree, None, merged_pr)
    }

    /// Delete without asking whether the worktree is in use or has work: the smoke runs remove
    /// the worktrees they made by it. An interface calls [`super::delete_worktree`] (#4827).
    pub(crate) fn delete_by_id(&self, worktree_id: &str) -> Result<Worktree> {
        let worktree = self.get_by_id(worktree_id)?;
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_id(&worktree.repo_id)?;
        self.delete_internal(&repo, worktree, None, crate::github::merged_pr_for_branch)
    }

    /// `ticket_closed_hint`: when `Some(true)` the caller already knows the
    /// linked ticket is closed; the per-ticket DB query is skipped.
    pub(super) fn delete_internal(
        &self,
        repo: &crate::repo::Repo,
        worktree: Worktree,
        ticket_closed_hint: Option<bool>,
        merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
    ) -> Result<Worktree> {
        // Merged or abandoned: a closed ticket, then a merged PR for the branch, then one for
        // a release worktree's base branch, then `git branch --merged` against the base branch
        // (see `is_worktree_merged`).
        let ticket_closed = ticket_closed_hint.unwrap_or_else(|| {
            worktree
                .ticket_id
                .as_ref()
                .map(|tid| {
                    self.conn
                        .query_row(
                            "SELECT state = 'closed' FROM tickets WHERE id = :id",
                            named_params![":id": tid],
                            |row| row.get::<_, bool>(0),
                        )
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        });
        let default_branch = crate::repo::resolve_default_branch(
            &repo.slug,
            &repo.local_path,
            &self.config.defaults.default_branch,
        );
        let (is_merged, pr_number) =
            Self::is_worktree_merged(repo, &worktree, &default_branch, ticket_closed, merged_pr);
        let new_status = if is_merged {
            WorktreeStatus::Merged
        } else {
            WorktreeStatus::Abandoned
        };
        let now = Utc::now().to_rfc3339();

        // A person asked for this delete, so it goes on without the lock when there is none.
        let lock = RepoCleanupLock::acquire(self.conn, &repo.id)
            .inspect_err(|e| {
                tracing::warn!(worktree = %worktree.id, "deleting without the cleanup lock: {e}");
            })
            .ok();
        remove_git_artifacts(
            &repo.local_path,
            &worktree.path,
            &worktree.branch,
            self.derived_data.as_deref(),
        );
        drop(lock);

        // Soft-delete: update status + completed_at instead of deleting the row
        self.conn.execute(
            "UPDATE worktrees SET status = :status, completed_at = :completed_at WHERE id = :id",
            named_params![":status": new_status.as_str(), ":completed_at": now, ":id": worktree.id],
        )?;

        let deleted_wt = Worktree {
            status: new_status,
            completed_at: Some(now),
            ..worktree
        };

        self.fire_removed(
            &repo.slug,
            &deleted_wt,
            crate::notify::WorktreeRemovedReason::from(&deleted_wt.status),
            pr_number,
        );

        Ok(deleted_wt)
    }

    /// Decide whether a worktree being deleted counts as merged, and the merged PR's
    /// number when a PR decided it. The checks, in order:
    /// 1. The linked ticket is closed (no network call).
    /// 2. A merged PR for the branch exists on the GitHub remote. This covers squash and
    ///    rebase merges and release-branch bases. A PR merged before the worktree was
    ///    created belongs to an earlier use of the branch name and is ignored.
    /// 3. A merged PR whose head is the worktree's base branch, when that base isn't the
    ///    repo's default branch and the PR carried the worktree's own commit: a release
    ///    worktree pushes its commit to `release/X.Y.Z`, the release PR's head (see
    ///    [`merged_via_base_branch`]).
    /// 4. `git branch --merged` against the worktree's base branch, then against the
    ///    repo's default branch (repos without GitHub, or when `gh` fails).
    fn is_worktree_merged(
        repo: &crate::repo::Repo,
        worktree: &Worktree,
        default_branch: &str,
        ticket_closed: bool,
        merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
    ) -> (bool, Option<u64>) {
        if ticket_closed {
            return (true, None);
        }

        if let Some(pr) = merged_pr(&repo.remote_url, &worktree.branch) {
            let reused = !pr.merged_at.is_empty()
                && !worktree.created_at.is_empty()
                && worktree.created_at.as_str() > pr.merged_at.as_str();
            if !reused {
                return (true, pr.number);
            }
            tracing::debug!(
                worktree = %worktree.id,
                branch = %worktree.branch,
                wt_created_at = %worktree.created_at,
                merged_at = %pr.merged_at,
                "ignoring merged PR: worktree was created after it merged (branch reuse)"
            );
        }

        let release_base = non_default_base(worktree, default_branch);
        if let Some(base) = release_base {
            let base_pr = merged_pr(&repo.remote_url, base);
            if let Some(pr) =
                merged_via_base_branch(&repo.local_path, worktree, default_branch, base_pr.as_ref())
            {
                return (true, pr.number);
            }
        }

        let merged_into = |target: &str| {
            crate::git::is_branch_merged_local(&repo.local_path, &worktree.branch, target)
        };
        let is_merged = release_base.is_some_and(merged_into) || merged_into(default_branch);
        (is_merged, None)
    }

    pub fn update_status(&self, worktree_id: &str, status: WorktreeStatus) -> Result<()> {
        let completed_at = if status != WorktreeStatus::Active {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };
        self.conn.execute(
            "UPDATE worktrees SET status = :status, completed_at = :completed_at WHERE id = :id",
            named_params![":status": status.as_str(), ":completed_at": completed_at, ":id": worktree_id],
        )?;
        Ok(())
    }

    /// Set (or clear) the per-worktree default model.
    /// Pass `None` to clear the override and fall back to the global config.
    pub fn set_model(&self, repo_slug: &str, name: &str, model: Option<&str>) -> Result<()> {
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let updated = self.conn.execute(
            "UPDATE worktrees SET model = :model WHERE repo_id = :repo_id AND slug = :slug",
            named_params![":model": model, ":repo_id": repo.id, ":slug": name],
        )?;
        if updated == 0 {
            return Err(ConductorError::WorktreeNotFound {
                slug: name.to_string(),
            });
        }
        Ok(())
    }

    /// Set (or clear) the worktree's base branch.
    /// Pass `None` to reset to the repo default branch (skips git validation).
    /// When `opts.rebase` is false and the new base is not an ancestor of HEAD, returns an error.
    /// When `opts.rebase` is true, rebases the worktree branch onto the new base (blocked if dirty).
    pub fn set_base_branch(
        &self,
        repo_slug: &str,
        name: &str,
        base_branch: Option<&str>,
        opts: SetBaseBranchOptions,
    ) -> Result<SetBaseBranchOutcome> {
        if let Some(new_base) = base_branch {
            if new_base.starts_with('-') {
                return Err(ConductorError::InvalidInput(format!(
                    "Invalid branch name '{new_base}': branch names must not start with '-'"
                )));
            }
        }

        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        if let Some(new_base) = base_branch {
            let worktree = self.get_by_slug(&repo.id, name)?;
            let wt_path = std::path::Path::new(&worktree.path);

            // Fetch the remote ref so the ancestor check is current.
            let fetch_result = Command::new("git")
                .args(["fetch", "origin", new_base])
                .current_dir(wt_path)
                .output();
            match fetch_result {
                Ok(out) if !out.status.success() => {
                    tracing::warn!(
                        branch = new_base,
                        stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                        "git fetch origin failed; ancestor check may be stale"
                    );
                }
                Err(e) => {
                    tracing::warn!(branch = new_base, error = %e, "failed to spawn git fetch origin");
                }
                Ok(_) => {}
            }

            let base_ref = format!("origin/{new_base}");
            if !Self::is_ancestor(wt_path, &base_ref)? {
                if !opts.rebase {
                    return Err(ConductorError::InvalidInput(format!(
                        "'{new_base}' is not an ancestor of the worktree HEAD. \
                         The branch was forked from a different base. \
                         Rebase the worktree onto the new base before updating the recorded base branch."
                    )));
                }

                // Dirty check before rebase.
                if !crate::git::is_clean(wt_path)? {
                    return Err(ConductorError::InvalidInput(
                        "Worktree has uncommitted changes. Stash or commit them before rebasing."
                            .into(),
                    ));
                }

                check_output(
                    Command::new("git")
                        .args(["rebase", &base_ref])
                        .current_dir(wt_path),
                )?;
            }
        }

        let updated = self.conn.execute(
            "UPDATE worktrees SET base_branch = :base_branch WHERE repo_id = :repo_id AND slug = :slug",
            named_params![":base_branch": base_branch, ":repo_id": repo.id, ":slug": name],
        )?;
        if updated == 0 {
            return Err(ConductorError::WorktreeNotFound {
                slug: name.to_string(),
            });
        }

        // The run keeps its `feature_base_branch` snapshot; report it so the caller can warn.
        let (active_run, lookup_error) = match self
            .get_by_slug(&repo.id, name)
            .and_then(|wt| self.active_run_notice(&wt.id))
        {
            Ok(notice) => (notice, None),
            Err(e) => {
                tracing::warn!(
                    worktree = name,
                    repo = repo_slug,
                    error = %e,
                    "failed to look up active run for worktree {name} in {repo_slug} after base change: {e}"
                );
                (None, Some(e.to_string()))
            }
        };
        Ok(SetBaseBranchOutcome {
            active_run,
            lookup_error,
        })
    }

    /// Find the active workflow run on a worktree, resolved to its root run.
    fn active_run_notice(&self, worktree_id: &str) -> Result<Option<ActiveRunBaseNotice>> {
        let Some(active) = crate::workflow::get_active_run_for_worktree(self.conn, worktree_id)?
        else {
            return Ok(None);
        };
        let mut root = active.clone();
        for _ in 0..16 {
            let Some(parent_id) = root.parent_workflow_run_id.clone() else {
                break;
            };
            match crate::workflow::get_workflow_run(self.conn, &parent_id)? {
                Some(parent) => root = parent,
                None => break,
            }
        }
        let run_base = root
            .inputs
            .get("feature_base_branch")
            .or_else(|| active.inputs.get("feature_base_branch"))
            .filter(|b| !b.is_empty())
            .cloned();
        Ok(Some(ActiveRunBaseNotice {
            run_id: root.id.clone(),
            workflow_name: root.workflow_name.clone(),
            run_base,
        }))
    }

    /// Returns true if `base_ref` is an ancestor of HEAD in the given worktree directory.
    fn is_ancestor(wt_path: &std::path::Path, base_ref: &str) -> Result<bool> {
        let status = Command::new("git")
            .args(["merge-base", "--is-ancestor", base_ref, "HEAD"])
            .current_dir(wt_path)
            .status()
            .map_err(|e| {
                ConductorError::Git(crate::error::SubprocessFailure::from_message(
                    "git merge-base",
                    format!("failed to spawn: {e}"),
                ))
            })?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            Some(code) => Err(ConductorError::Git(crate::error::SubprocessFailure {
                command: "git merge-base --is-ancestor".into(),
                exit_code: Some(code),
                stderr: format!("unexpected exit code {code} for ref '{base_ref}'"),
                stdout: String::new(),
            })),
            None => Err(ConductorError::Git(
                crate::error::SubprocessFailure::from_message(
                    "git merge-base --is-ancestor",
                    "terminated by signal".into(),
                ),
            )),
        }
    }

    /// Push the worktree branch to origin.
    pub fn push(&self, repo_slug: &str, name: &str) -> Result<String> {
        let (_repo, worktree) = self.get_active_worktree(repo_slug, name)?;

        check_output(git_in(&worktree.path).args(["push", "-u", "origin", &worktree.branch]))?;

        Ok(format!(
            "Pushed {} to origin/{}",
            worktree.slug, worktree.branch
        ))
    }

    /// Create a pull request for the worktree branch using `gh`.
    pub fn create_pr(&self, repo_slug: &str, name: &str, draft: bool) -> Result<String> {
        let (repo, worktree) = self.get_active_worktree(repo_slug, name)?;

        let base = worktree.effective_base(&repo.default_branch);
        let mut args = vec![
            "pr",
            "create",
            "--fill",
            "--head",
            &worktree.branch,
            "--base",
            base,
        ];
        if draft {
            args.push("--draft");
        }

        let output = check_gh_output(Command::new("gh").args(&args).current_dir(&worktree.path))?;

        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(url)
    }

    /// Look up a repo and its active worktree by slugs.
    fn get_active_worktree(
        &self,
        repo_slug: &str,
        wt_slug: &str,
    ) -> Result<(crate::repo::Repo, Worktree)> {
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        let worktree = self.get_by_slug(&repo.id, wt_slug)?;

        if !worktree.is_active() {
            return Err(ConductorError::InvalidInput(format!(
                "worktree '{}' is not active (status: {})",
                wt_slug, worktree.status
            )));
        }

        Ok((repo, worktree))
    }

    /// Reap stale worktrees whose status is `merged` or `abandoned` but whose
    /// filesystem artifacts still exist. For each stale worktree:
    /// 1. Remove git worktree directory and branch (best-effort)
    /// 2. Run `git worktree prune` on the parent repo
    /// 3. Backfill `completed_at` if NULL
    ///
    /// Then remove the Xcode build folders left by worktrees of the workspaces folder that were
    /// removed earlier. The first pass can delete many gigabytes, so never call this on the TUI's
    /// main thread.
    ///
    /// Returns the number of worktrees cleaned up, without the build folders.
    pub fn reap_stale_worktrees(&self) -> Result<usize> {
        let stale: Vec<WorktreeWithRepo> = query_collect(
            self.conn,
            concat!(
                worktree_with_repo_select!(),
                " WHERE w.status IN ('merged', 'abandoned')"
            ),
            [],
            map_worktree_with_repo_row,
        )?;

        let mut reaped = 0;
        let mut pruned_repos = std::collections::HashSet::new();

        for WorktreeWithRepo {
            wt,
            repo_path,
            repo_slug,
            ..
        } in &stale
        {
            let wt_id = &wt.id;
            if !Path::new(&wt.path).exists() {
                // Backfill completed_at if missing even when path is already gone
                if wt.completed_at.is_none() {
                    self.backfill_completed_at(wt_id)?;
                    reaped += 1;
                }
                continue;
            }

            // The process that marked the row may still be deleting its folder.
            let lock = match RepoCleanupLock::acquire(self.conn, &wt.repo_id) {
                Ok(lock) => lock,
                Err(e) => {
                    tracing::warn!(
                        worktree = %wt_id,
                        "could not lock the worktree cleanup, leaving it for a later pass: {e}"
                    );
                    continue;
                }
            };
            if !Path::new(&wt.path).exists() {
                continue;
            }
            remove_git_artifacts(
                repo_path,
                &wt.path,
                &wt.branch,
                self.derived_data.as_deref(),
            );
            pruned_repos.insert(repo_path.as_str());
            drop(lock);
            // Deduped per worktree: a no-op when the removal was already announced.
            self.fire_removed(
                repo_slug,
                wt,
                crate::notify::WorktreeRemovedReason::from(&wt.status),
                None,
            );

            // Backfill completed_at if NULL
            if wt.completed_at.is_none() {
                self.backfill_completed_at(wt_id)?;
            }

            reaped += 1;
        }

        for repo_path in pruned_repos {
            prune_worktrees(repo_path);
        }

        if let Some(dir) = &self.derived_data {
            derived_data::remove_leftovers(dir, &self.config.general.workspace_root);
        }

        Ok(reaped)
    }

    fn backfill_completed_at(&self, wt_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE worktrees SET completed_at = :now WHERE id = :id AND completed_at IS NULL",
            named_params! { ":now": now, ":id": wt_id },
        )?;
        Ok(())
    }

    /// Permanently delete completed (merged/abandoned) worktree records from the database.
    pub fn purge(&self, repo_slug: &str, name: Option<&str>) -> Result<usize> {
        let repo_mgr = RepoManager::new(self.conn, self.config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;

        // Announce each removal before the rows go. Rows whose removal was already announced
        // are skipped by the per-worktree dedup; older rows get `reason = deleted`.
        // One predicate for the announced rows and the deleted rows.
        const PURGE_WHERE: &str =
            "repo_id = :repo_id AND (:slug IS NULL OR slug = :slug) AND status != 'active'";

        if !self.config.notify_hooks().is_empty() {
            let doomed: Vec<Worktree> = query_collect(
                self.conn,
                &format!("SELECT * FROM worktrees WHERE {PURGE_WHERE}"),
                named_params! { ":repo_id": repo.id, ":slug": name },
                map_worktree_row,
            )?;
            for wt in &doomed {
                self.fire_removed(
                    &repo.slug,
                    wt,
                    crate::notify::WorktreeRemovedReason::Deleted,
                    None,
                );
            }
        }

        let count = self.conn.execute(
            &format!("DELETE FROM worktrees WHERE {PURGE_WHERE}"),
            named_params! { ":repo_id": repo.id, ":slug": name },
        )?;

        Ok(count)
    }

    /// Scan all active worktrees for merged PRs and clean them up.
    ///
    /// For each active worktree whose PR has been merged:
    /// 1. Mark status as `merged` with `completed_at`
    /// 2. Remove local git artifacts (worktree dir + local branch)
    /// 3. Delete the remote branch (best-effort)
    /// 4. Auto-close orphaned features
    ///
    /// Merged PRs are matched per repo (by remote URL). A worktree with uncommitted
    /// changes, or with commits not on the merged PR's head, is skipped with a warning
    /// and stays active.
    ///
    /// Two processes that clean up at once remove each worktree once: see
    /// [`remove_merged_worktree`]. Only the one that removed it counts it.
    ///
    /// A worktree with a live workflow run (any non-final status) or a running, waiting or idle
    /// agent run is kept, logged and reported in `kept_for_active_run`; it stays active and a
    /// later pass removes it once the run ends.
    ///
    /// A release worktree (cut from `release/X.Y.Z`, its commit pushed to that branch) has no
    /// PR of its own: the release PR's head is its base branch. When the worktree's own branch
    /// has no merged PR that counts, the merged PR whose head is its base branch counts instead,
    /// if the base isn't the repo's default branch, the PR merged after the worktree was
    /// created, and the worktree's HEAD is the PR's head commit, made after the worktree was
    /// created. Only the worktree's own branch is deleted, never the base branch.
    ///
    /// When `repo_slug` is `Some`, only worktrees for that repo are checked.
    /// Returns the number of worktrees cleaned up and the ones kept.
    pub fn cleanup_merged_worktrees(&self, repo_slug: Option<&str>) -> Result<MergedCleanup> {
        self.cleanup_merged_worktrees_with_merge_check(
            repo_slug,
            crate::github::merged_branches_for_repo,
            pull_ff_only,
        )
    }

    /// [`Self::cleanup_merged_worktrees`] for every repo with its `gh` and `git pull` calls
    /// stubbed, for the tests of other crates.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn cleanup_merged_worktrees_stubbed(
        &self,
        merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
        pull_fn: impl Fn(&str, &str) -> std::result::Result<(), String>,
    ) -> Result<MergedCleanup> {
        self.cleanup_merged_worktrees_with_merge_check(None, merge_check, pull_fn)
    }

    pub(crate) fn cleanup_merged_worktrees_with_merge_check(
        &self,
        repo_slug: Option<&str>,
        // Returns branch → MergedPr for one remote. An empty `merged_at` means "unknown time,
        // always clean up"; an empty `head_oid` means the PR head is unknown.
        merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
        pull_fn: impl Fn(&str, &str) -> std::result::Result<(), String>,
    ) -> Result<MergedCleanup> {
        let rows = self.active_rows(repo_slug)?;
        let mut outcome = MergedCleanup::default();
        for (row, done) in rows
            .iter()
            .zip(self.clean_rows(&rows, merge_check, pull_fn)?)
        {
            match done {
                MergedWorktreeCleanup::Cleaned => outcome.cleaned += 1,
                MergedWorktreeCleanup::LiveRun(reason) => {
                    outcome.kept_for_active_run.push(KeptWorktree {
                        branch: row.wt.branch.clone(),
                        reason,
                    });
                }
                MergedWorktreeCleanup::AlreadyGone
                | MergedWorktreeCleanup::NotMergedYet
                | MergedWorktreeCleanup::LocalWork(_)
                | MergedWorktreeCleanup::LockFailed(_) => {}
            }
        }
        Ok(outcome)
    }

    /// [`Self::cleanup_merged_worktrees`] for one worktree, by the same rules. The queue calls it
    /// once an item merged. The PRs are looked up by branch, so an old one can't fall off the page
    /// of a list.
    pub fn cleanup_merged_worktree(&self, worktree_id: &str) -> Result<MergedWorktreeCleanup> {
        self.cleanup_merged_worktree_with_merge_check(
            worktree_id,
            |remote_url, branches| {
                branches
                    .iter()
                    .filter_map(|branch| {
                        let pr = crate::github::merged_pr_for_branch(remote_url, branch)?;
                        Some((branch.clone(), pr))
                    })
                    .collect()
            },
            pull_ff_only,
        )
    }

    /// [`Self::cleanup_merged_worktree`] with its `gh` calls stubbed, and without the pull of the
    /// base branch.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn cleanup_merged_worktree_stubbed(
        &self,
        worktree_id: &str,
        merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
    ) -> Result<MergedWorktreeCleanup> {
        self.cleanup_merged_worktree_with_merge_check(worktree_id, merge_check, |_, _| Ok(()))
    }

    fn cleanup_merged_worktree_with_merge_check(
        &self,
        worktree_id: &str,
        merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
        pull_fn: impl Fn(&str, &str) -> std::result::Result<(), String>,
    ) -> Result<MergedWorktreeCleanup> {
        let rows: Vec<WorktreeWithRepo> = query_collect(
            self.conn,
            concat!(
                worktree_with_repo_select!(),
                " WHERE w.id = :id AND w.status = 'active'"
            ),
            named_params! { ":id": worktree_id },
            map_worktree_with_repo_row,
        )?;
        let done = self.clean_rows(&rows, merge_check, pull_fn)?;
        Ok(done
            .into_iter()
            .next()
            .unwrap_or(MergedWorktreeCleanup::AlreadyGone))
    }

    /// The active worktrees, of `repo_slug` only when it is given.
    pub(super) fn active_rows(&self, repo_slug: Option<&str>) -> Result<Vec<WorktreeWithRepo>> {
        let base_query = concat!(worktree_with_repo_select!(), " WHERE w.status = 'active'");
        match repo_slug {
            Some(slug) => query_collect(
                self.conn,
                &format!("{base_query} AND r.slug = :slug"),
                named_params! { ":slug": slug },
                map_worktree_with_repo_row,
            ),
            None => query_collect(self.conn, base_query, [], map_worktree_with_repo_row),
        }
    }

    /// The default branch of each repo in `rows`, by slug, resolved once per repo: a release
    /// worktree's base branch is looked up only when it isn't the default.
    pub(super) fn default_branches<'r>(
        &self,
        rows: &'r [WorktreeWithRepo],
    ) -> HashMap<&'r str, String> {
        let mut default_branches: HashMap<&str, String> = HashMap::new();
        for row in rows {
            default_branches
                .entry(row.repo_slug.as_str())
                .or_insert_with(|| {
                    crate::repo::resolve_default_branch(
                        &row.repo_slug,
                        &row.repo_path,
                        &self.config.defaults.default_branch,
                    )
                });
        }
        default_branches
    }

    /// Clean up each of `rows` whose PR merged. One outcome per row, in their order.
    fn clean_rows(
        &self,
        rows: &[WorktreeWithRepo],
        merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
        pull_fn: impl Fn(&str, &str) -> std::result::Result<(), String>,
    ) -> Result<Vec<MergedWorktreeCleanup>> {
        let default_branches = self.default_branches(rows);
        // One lookup per remote holds the worktrees' own branches and their non-default base
        // branches (a release worktree's PR has the base branch as its head).
        let merged_by_remote = merged_prs_by_remote(
            rows.iter()
                .flat_map(|row| lookup_pairs(row, &default_branches[row.repo_slug.as_str()])),
            merge_check,
        );

        let mut outcomes = Vec::with_capacity(rows.len());
        // Track (repo_id, base_branch) pairs already pulled to avoid redundant subprocesses
        let mut pulled_bases: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();

        for row in rows {
            let WorktreeWithRepo {
                wt,
                repo_path,
                remote_url,
                repo_slug,
            } = row;
            let base_branch = wt.base_branch.as_deref().unwrap_or_default();
            let Some(merged) = merged_pr_of_worktree(
                repo_path,
                wt,
                &default_branches[repo_slug.as_str()],
                lookup_merged(&merged_by_remote, remote_url, &wt.branch),
                lookup_merged(&merged_by_remote, remote_url, base_branch),
            ) else {
                outcomes.push(MergedWorktreeCleanup::NotMergedYet);
                continue;
            };

            let done = remove_merged_worktree(
                self.conn,
                row,
                &merged.head_oid,
                self.derived_data.as_deref(),
            )?;
            let cleaned = done == MergedWorktreeCleanup::Cleaned;
            outcomes.push(done);
            if !cleaned {
                continue;
            }

            // Delete remote branch (best-effort)
            delete_remote_branch(repo_path, &wt.branch);

            self.fire_removed(
                repo_slug,
                wt,
                crate::notify::WorktreeRemovedReason::Merged,
                merged.number,
            );

            // Auto-pull base branch worktree if tracked and active
            let pull_key = (wt.repo_id.clone(), base_branch.to_string());
            if !base_branch.is_empty() && !pulled_bases.contains(&pull_key) {
                match self.get_by_branch(&wt.repo_id, base_branch) {
                    Ok(base_wt) if base_wt.status == WorktreeStatus::Active => {
                        if !base_wt.path.is_empty() {
                            if let Err(e) = pull_fn(&base_wt.path, base_branch) {
                                tracing::warn!(
                                    base_branch = %base_branch,
                                    error = %e,
                                    "auto-pull of base branch failed after sub-PR merge"
                                );
                            }
                        }
                        pulled_bases.insert(pull_key);
                    }
                    Ok(_) => {
                        // base worktree exists but is not active — skip, but record to avoid
                        // repeated DB lookups if other sub-PRs target the same base
                        pulled_bases.insert(pull_key);
                    }
                    Err(ConductorError::WorktreeNotFound { .. }) => {} // not tracked — skip
                    Err(e) => {
                        tracing::warn!(error = %e, base_branch = %base_branch, "failed to look up base branch worktree");
                    }
                }
            }
        }
        Ok(outcomes)
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Rank `slugs` by closeness to `needle` (exact case-insensitive match, then
/// substring either way, then edit distance) and return up to `n`.
/// Ties keep the input order.
pub(super) fn closest_slugs<'a>(needle: &str, slugs: &[&'a str], n: usize) -> Vec<&'a str> {
    let needle = needle.to_lowercase();
    let mut ranked: Vec<(usize, usize, &'a str)> = slugs
        .iter()
        .map(|s| {
            let l = s.to_lowercase();
            let tier = if l == needle {
                0
            } else if !needle.is_empty() && (l.contains(&needle) || needle.contains(&l)) {
                1
            } else {
                2
            };
            (tier, levenshtein(&needle, &l), *s)
        })
        .collect();
    ranked.sort_by_key(|(t, d, _)| (*t, *d));
    ranked.into_iter().take(n).map(|(_, _, s)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::create_test_conn;

    fn insert_repo(conn: &Connection) {
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r1','test-repo','/tmp/repo','https://github.com/x/y.git','/tmp/ws','2024-01-01T00:00:00Z')",
            [],
        ).unwrap();
    }

    fn insert_wt(conn: &Connection, id: &str, slug: &str, created_at: &str) {
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (:id, 'r1', :slug, 'feat/test', '/tmp/ws', 'active', :created_at)",
            rusqlite::named_params! { ":id": id, ":slug": slug, ":created_at": created_at },
        )
        .unwrap();
    }

    #[test]
    fn list_pagination_limit_truncates_results() {
        let conn = crate::test_helpers::create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "slug-a", "2024-01-01T00:00:00Z");
        insert_wt(&conn, "wt2", "slug-b", "2024-01-02T00:00:00Z");
        insert_wt(&conn, "wt3", "slug-c", "2024-01-03T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        let results = mgr.list_paginated(Some("test-repo"), false, 2, 0).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn list_pagination_offset_skips_results() {
        let conn = crate::test_helpers::create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "slug-a", "2024-01-01T00:00:00Z");
        insert_wt(&conn, "wt2", "slug-b", "2024-01-02T00:00:00Z");
        insert_wt(&conn, "wt3", "slug-c", "2024-01-03T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        // Offset 2 should return only the last row (ordered by active-first, then created_at)
        let results = mgr.list_paginated(Some("test-repo"), false, 10, 2).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn list_pagination_limit_offset_second_page() {
        let conn = crate::test_helpers::create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "slug-a", "2024-01-01T00:00:00Z");
        insert_wt(&conn, "wt2", "slug-b", "2024-01-02T00:00:00Z");
        insert_wt(&conn, "wt3", "slug-c", "2024-01-03T00:00:00Z");
        insert_wt(&conn, "wt4", "slug-d", "2024-01-04T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        let page1 = mgr.list_paginated(Some("test-repo"), false, 2, 0).unwrap();
        let page2 = mgr.list_paginated(Some("test-repo"), false, 2, 2).unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page2.len(), 2);
        // Pages must not overlap
        let ids1: Vec<_> = page1.iter().map(|w| w.id.clone()).collect();
        let ids2: Vec<_> = page2.iter().map(|w| w.id.clone()).collect();
        assert!(ids1.iter().all(|id| !ids2.contains(id)));
    }

    #[test]
    fn list_no_pagination_returns_all() {
        let conn = crate::test_helpers::create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "slug-a", "2024-01-01T00:00:00Z");
        insert_wt(&conn, "wt2", "slug-b", "2024-01-02T00:00:00Z");
        insert_wt(&conn, "wt3", "slug-c", "2024-01-03T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        let results = mgr.list(Some("test-repo"), false).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn list_pagination_no_repo_slug_uses_all_repos() {
        let conn = crate::test_helpers::create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "slug-a", "2024-01-01T00:00:00Z");
        insert_wt(&conn, "wt2", "slug-b", "2024-01-02T00:00:00Z");
        insert_wt(&conn, "wt3", "slug-c", "2024-01-03T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        let results = mgr.list_paginated(None, false, 2, 0).unwrap();
        assert_eq!(results.len(), 2);
    }

    // ── cleanup_merged_worktrees pull_fn tests ──────────────────────────────

    /// Returns a merge_check closure that marks only "feat/sub-task" as merged.
    fn merged_sub_task_check(
    ) -> impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr> {
        |_remote_url: &str, _branches: &[String]| {
            let mut map = std::collections::HashMap::new();
            map.insert("feat/sub-task".to_string(), MergedPr::default());
            map
        }
    }

    fn insert_worktree_with_base(
        conn: &Connection,
        id: &str,
        branch: &str,
        path: &str,
        status: &str,
        base_branch: &str,
    ) {
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, base_branch, created_at) \
             VALUES (:id, 'r1', :id, :branch, :path, :status, :base_branch, '2024-01-01T00:00:00Z')",
            rusqlite::named_params! { ":id": id, ":branch": branch, ":path": path, ":status": status, ":base_branch": base_branch },
        ).unwrap();
    }

    #[test]
    fn test_cleanup_pulls_base_branch_worktree() {
        use std::sync::{Arc, Mutex};

        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);

        // Sub-PR worktree (will be detected as merged)
        insert_worktree_with_base(
            &conn,
            "wt-sub",
            "feat/sub-task",
            "/tmp/sub",
            "active",
            "feat/epic",
        );

        // Base worktree (active, should be pulled)
        insert_worktree_with_base(&conn, "wt-base", "feat/epic", "/tmp/epic", "active", "");

        let pulled: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let pulled_clone = pulled.clone();

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.cleanup_merged_worktrees_with_merge_check(
            Some("test-repo"),
            merged_sub_task_check(),
            move |path, branch| {
                pulled_clone
                    .lock()
                    .unwrap()
                    .push((path.to_string(), branch.to_string()));
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap().cleaned, 1);

        let calls = pulled.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "/tmp/epic");
        assert_eq!(calls[0].1, "feat/epic");
    }

    /// The cleanup holds no write transaction while `gh` or `git` runs (#4305).
    #[test]
    fn cleanup_lets_other_connections_write_during_its_subprocesses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cleanup.db");
        let conn = crate::test_helpers::open_test_db_file(&path);
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_worktree_with_base(
            &conn,
            "wt-sub",
            "feat/sub-task",
            "/tmp/sub",
            "active",
            "feat/epic",
        );
        insert_worktree_with_base(&conn, "wt-base", "feat/epic", "/tmp/epic", "active", "");

        let other = Connection::open(&path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let writes = std::cell::RefCell::new(Vec::new());
        let write = |during: &'static str| {
            other
                .execute("UPDATE repos SET workspace_dir = ?1", [during])
                .unwrap_or_else(|e| panic!("a write during the {during} failed: {e}"));
            writes.borrow_mut().push(during);
        };
        let merged = merged_sub_task_check();

        let result = WorktreeManager::new(&conn, &config)
            .cleanup_merged_worktrees_stubbed(
                |remote, branches| {
                    write("merge check");
                    merged(remote, branches)
                },
                |_, _| {
                    write("pull");
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(result.cleaned, 1);
        assert_eq!(*writes.borrow(), ["merge check", "pull"]);
    }

    #[test]
    fn test_cleanup_skips_pull_when_base_not_tracked() {
        use std::sync::{Arc, Mutex};

        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);

        // Sub-PR worktree with a base_branch that has no worktree entry in DB
        insert_worktree_with_base(
            &conn,
            "wt-sub",
            "feat/sub-task",
            "/tmp/sub",
            "active",
            "feat/untracked-epic",
        );

        let pulled: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let pulled_clone = pulled.clone();

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.cleanup_merged_worktrees_with_merge_check(
            Some("test-repo"),
            merged_sub_task_check(),
            move |path, branch| {
                pulled_clone
                    .lock()
                    .unwrap()
                    .push((path.to_string(), branch.to_string()));
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap().cleaned, 1);

        // pull_fn must never have been called
        assert!(pulled.lock().unwrap().is_empty());
    }

    #[test]
    fn test_cleanup_pull_failure_does_not_block() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);

        // Sub-PR worktree
        insert_worktree_with_base(
            &conn,
            "wt-sub",
            "feat/sub-task",
            "/tmp/sub",
            "active",
            "feat/epic",
        );

        // Base worktree (active)
        insert_worktree_with_base(&conn, "wt-base", "feat/epic", "/tmp/epic", "active", "");

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.cleanup_merged_worktrees_with_merge_check(
            Some("test-repo"),
            merged_sub_task_check(),
            |_path, _branch| Err("simulated pull failure".to_string()),
        );

        // Cleanup must still succeed and report 1 worktree cleaned
        assert!(result.is_ok());
        assert_eq!(result.unwrap().cleaned, 1);

        // Sub worktree must be marked merged
        let status: String = conn
            .query_row(
                "SELECT status FROM worktrees WHERE id = 'wt-sub'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "merged");
    }

    #[test]
    fn test_cleanup_skips_pull_when_base_worktree_not_active() {
        // Verifies the Ok(_) arm: base worktree is in DB but not active → pull_fn must not fire.
        use std::sync::{Arc, Mutex};

        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);

        // Sub-PR worktree targeting a base that exists but is already merged
        insert_worktree_with_base(
            &conn,
            "wt-sub",
            "feat/sub-task",
            "/tmp/sub",
            "active",
            "feat/epic",
        );

        // Base worktree present in DB but status = merged (not active)
        insert_worktree_with_base(&conn, "wt-base", "feat/epic", "/tmp/epic", "merged", "");

        let pulled: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let pulled_clone = pulled.clone();

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.cleanup_merged_worktrees_with_merge_check(
            Some("test-repo"),
            merged_sub_task_check(),
            move |path, branch| {
                pulled_clone
                    .lock()
                    .unwrap()
                    .push((path.to_string(), branch.to_string()));
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap().cleaned, 1);

        // pull_fn must never have been called — base worktree is not active
        assert!(pulled.lock().unwrap().is_empty());
    }

    // ── create_from_dep_graph unit tests ───────────────────────────────────

    fn insert_ticket_full(
        conn: &Connection,
        id: &str,
        repo_id: &str,
        source_id: &str,
        title: &str,
    ) {
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
             VALUES (:id, :repo_id, 'github', :source_id, :title, '', 'open', '[]', '', '2024-01-01T00:00:00Z', '{}')",
            rusqlite::named_params! { ":id": id, ":repo_id": repo_id, ":source_id": source_id, ":title": title },
        ).unwrap();
    }

    fn insert_dep(conn: &Connection, from_id: &str, to_id: &str) {
        conn.execute(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) VALUES (:from_id, :to_id, 'blocks')",
            rusqlite::named_params! { ":from_id": from_id, ":to_id": to_id },
        ).unwrap();
    }

    #[test]
    fn test_create_from_dep_graph_ticket_not_found() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        let mgr = WorktreeManager::new(&conn, &config);

        let result =
            mgr.create_from_dep_graph("test-repo", "main", &["nonexistent-ticket-id".to_string()]);
        assert!(
            matches!(
                result,
                Err(ConductorError::InvalidInput(ref msg))
                    if msg.contains("no ticket nonexistent-ticket-id in test-repo")
                        && msg.contains("conductor tickets sync test-repo")
            ),
            "expected a no-ticket error with a sync hint, got: {result:?}"
        );
    }

    #[test]
    fn test_create_from_dep_graph_cycle_detected() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_ticket_full(&conn, "t1", "r1", "101", "feat: ticket 101");
        insert_ticket_full(&conn, "t2", "r1", "102", "feat: ticket 102");
        insert_dep(&conn, "t1", "t2"); // t1 blocks t2
        insert_dep(&conn, "t2", "t1"); // t2 blocks t1 → cycle
        let mgr = WorktreeManager::new(&conn, &config);

        let result =
            mgr.create_from_dep_graph("test-repo", "main", &["t1".to_string(), "t2".to_string()]);
        assert!(
            matches!(result, Err(ConductorError::InvalidInput(ref msg)) if msg.contains("cycle")),
            "expected cycle error, got: {result:?}"
        );
    }

    #[test]
    fn test_create_from_dep_graph_ambiguous_parent() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        // t3 is blocked by both t1 and t2 → ambiguous stacking
        insert_ticket_full(&conn, "t1", "r1", "101", "feat: ticket 101");
        insert_ticket_full(&conn, "t2", "r1", "102", "feat: ticket 102");
        insert_ticket_full(&conn, "t3", "r1", "103", "feat: ticket 103");
        insert_dep(&conn, "t1", "t3");
        insert_dep(&conn, "t2", "t3");
        let mgr = WorktreeManager::new(&conn, &config);

        let result = mgr.create_from_dep_graph(
            "test-repo",
            "main",
            &["t1".to_string(), "t2".to_string(), "t3".to_string()],
        );
        assert!(
            matches!(result, Err(ConductorError::InvalidInput(ref msg)) if msg.contains("ambiguous")),
            "expected ambiguous error, got: {result:?}"
        );
    }

    #[test]
    fn test_create_from_dep_graph_empty_ticket_ids() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        let mgr = WorktreeManager::new(&conn, &config);

        let result = mgr.create_from_dep_graph("test-repo", "main", &[]);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_create_from_dep_graph_source_id_fallback() {
        // Passing a source_id ("101") instead of ULID should resolve correctly.
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        // The create clones a repo whose folder is missing. `insert_repo`'s remote and folder would
        // make that a real clone from GitHub into the shared `/tmp/repo`, which fails the tests
        // that expect no folder there. A remote that doesn't exist fails at once.
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        conn.execute(
            "UPDATE repos SET local_path = :local, remote_url = :remote, workspace_dir = :ws \
             WHERE id = 'r1'",
            rusqlite::named_params! {
                ":local": path("repo"), ":remote": path("no-remote.git"), ":ws": path("ws"),
            },
        )
        .unwrap();
        insert_ticket_full(&conn, "t1", "r1", "101", "feat: ticket 101");
        let mgr = WorktreeManager::new(&conn, &config);

        // Will fail at git execution, but the ticket lookup must succeed first.
        let result = mgr.create_from_dep_graph("test-repo", "main", &["101".to_string()]);
        // Expect a git error (not a no-ticket error), confirming lookup succeeded.
        assert!(
            !matches!(result, Err(ConductorError::InvalidInput(ref m)) if m.contains("no ticket")),
            "source_id fallback should resolve ticket 101"
        );
    }

    /// Happy-path integration test: verifies that `create_from_dep_graph` creates
    /// worktrees with the correct branch hierarchy when dependencies are present.
    ///
    /// t1 has no deps → branches from root_branch ("main")
    /// t2 depends on (is blocked by) t1 → branches from t1's worktree branch
    #[test]
    fn test_create_from_dep_graph_happy_path() {
        use std::process::Command;
        use tempfile::TempDir;

        // Set up a real git repo so git branch / worktree commands succeed.
        let repo_dir = TempDir::new().unwrap();
        let ws_dir = TempDir::new().unwrap();
        let repo_path = repo_dir.path().to_str().unwrap().to_string();
        let ws_path = ws_dir.path().to_str().unwrap().to_string();

        // Init repo with an initial commit so "main" branch exists.
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .expect("git init");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .expect("initial commit");

        let conn = create_test_conn();
        let config = crate::config::Config::default();

        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('repo-hp','hp-repo',:repo_path,'', :ws_path,'2024-01-01T00:00:00Z')",
            rusqlite::named_params! { ":repo_path": repo_path, ":ws_path": ws_path },
        )
        .unwrap();

        insert_ticket_full(&conn, "tp1", "repo-hp", "201", "feat: first ticket");
        insert_ticket_full(&conn, "tp2", "repo-hp", "202", "feat: second ticket");
        insert_dep(&conn, "tp1", "tp2"); // t1 blocks t2

        let mgr = WorktreeManager::new(&conn, &config);
        let results = mgr
            .create_from_dep_graph("hp-repo", "main", &["tp1".to_string(), "tp2".to_string()])
            .expect("create_from_dep_graph should succeed");

        assert_eq!(results.len(), 2, "should create two worktrees");

        let (wt1, _) = results
            .iter()
            .find(|(w, _)| w.branch.contains("201"))
            .unwrap();
        let (wt2, _) = results
            .iter()
            .find(|(w, _)| w.branch.contains("202"))
            .unwrap();

        // t1 has no in-set blockers → base_branch must be root_branch "main"
        assert_eq!(
            wt1.base_branch.as_deref(),
            Some("main"),
            "ticket with no deps should base off root_branch"
        );

        // t2 is blocked by t1 → base_branch must be t1's branch
        assert_eq!(
            wt2.base_branch.as_deref(),
            Some(wt1.branch.as_str()),
            "dependent ticket should base off its blocker's branch"
        );
    }

    /// Verify set_upstream_tracking writes branch.<branch>.remote and branch.<branch>.merge
    /// into the git config, which prevents bare `git push` from landing commits on the wrong branch.
    #[test]
    fn test_set_upstream_tracking_writes_config() {
        use std::process::Command;
        use tempfile::TempDir;

        let repo_dir = TempDir::new().unwrap();
        let repo_path = repo_dir.path();

        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(repo_path)
            .output()
            .expect("git init");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "init"])
            .current_dir(repo_path)
            .output()
            .expect("initial commit");

        set_upstream_tracking(repo_path, "feat/my-branch").unwrap();

        let remote_val = Command::new("git")
            .args(["config", "--get", "branch.feat/my-branch.remote"])
            .current_dir(repo_path)
            .output()
            .expect("git config --get remote");
        assert_eq!(
            String::from_utf8_lossy(&remote_val.stdout).trim(),
            "origin",
            "branch.feat/my-branch.remote should be 'origin'"
        );

        let merge_val = Command::new("git")
            .args(["config", "--get", "branch.feat/my-branch.merge"])
            .current_dir(repo_path)
            .output()
            .expect("git config --get merge");
        assert_eq!(
            String::from_utf8_lossy(&merge_val.stdout).trim(),
            "refs/heads/feat/my-branch",
            "branch.feat/my-branch.merge should be 'refs/heads/feat/my-branch'"
        );
    }

    // ── set_base_branch unit tests ─────────────────────────────────────────

    fn setup_git_repo_with_worktree() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        String,
        String,
        rusqlite::Connection,
    ) {
        use std::process::Command;
        use tempfile::TempDir;

        let repo_dir = TempDir::new().unwrap();
        let ws_dir = TempDir::new().unwrap();
        let repo_path = repo_dir.path().to_str().unwrap().to_string();
        let ws_path = ws_dir.path().to_str().unwrap().to_string();

        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "init"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        // Create a feature branch from main (branch only, don't check it out — stay on main so worktree add works)
        Command::new("git")
            .args(["branch", "feat/test"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        // Add a commit on feat/test via the worktree (created below), but first create the worktree
        let wt_path = format!("{ws_path}/feat-test");
        let out = Command::new("git")
            .args(["worktree", "add", &wt_path, "feat/test"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Make a commit in the worktree so feat/test has a commit ahead of main
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "feat"])
            .current_dir(&wt_path)
            .output()
            .unwrap();

        let conn = create_test_conn();
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r1','test-repo',:local_path,'https://github.com/x/y.git',:ws,'2024-01-01T00:00:00Z')",
            rusqlite::params![repo_path, ws_path],
        ).unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('wt1','r1','feat-test','feat/test',:path,'active','2024-01-01T00:00:00Z')",
            rusqlite::params![wt_path],
        )
        .unwrap();

        (repo_dir, ws_dir, repo_path, wt_path, conn)
    }

    /// Creates `branch_name` from current HEAD in `repo_path` and exposes it as
    /// `refs/remotes/origin/<branch_name>` so ancestry checks work without a real remote.
    fn setup_remote_branch(repo_path: &str, branch_name: &str) {
        use std::process::Command;
        Command::new("git")
            .args(["checkout", "-b", branch_name])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", branch_name])
            .current_dir(repo_path)
            .output()
            .unwrap();
        Command::new("git")
            .args([
                "update-ref",
                &format!("refs/remotes/origin/{branch_name}"),
                branch_name,
            ])
            .current_dir(repo_path)
            .output()
            .unwrap();
    }

    #[test]
    fn test_set_base_branch_skips_validation_on_clear() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        // Clearing to None should succeed without touching git
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            None,
            SetBaseBranchOptions::default(),
        );
        assert!(
            result.is_ok(),
            "clearing base_branch should always succeed: {result:?}"
        );
    }

    /// Seed a workflow run on worktree `wt1` with the given status, optional parent and base input.
    fn seed_run(
        conn: &Connection,
        name: &str,
        status: crate::workflow::WorkflowRunStatus,
        parent_workflow_run_id: Option<&str>,
        base: Option<&str>,
    ) -> String {
        crate::test_helpers::seed_workflow_run_on_worktree(
            conn,
            "wt1",
            name,
            status,
            parent_workflow_run_id,
            base,
        )
    }

    fn set_base_none(conn: &Connection) -> SetBaseBranchOutcome {
        let config = crate::config::Config::default();
        WorktreeManager::new(conn, &config)
            .set_base_branch(
                "test-repo",
                "feat-test",
                None,
                SetBaseBranchOptions::default(),
            )
            .unwrap()
    }

    #[test]
    fn test_set_base_branch_reports_active_run() {
        let conn = create_test_conn();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");
        conn.execute(
            "UPDATE worktrees SET base_branch = 'old' WHERE id = 'wt1'",
            [],
        )
        .unwrap();
        let run_id = seed_run(
            &conn,
            "ticket-to-pr",
            crate::workflow::WorkflowRunStatus::Running,
            None,
            Some("main"),
        );

        let outcome = set_base_none(&conn);
        let notice = outcome.active_run.expect("active run reported");
        assert_eq!(notice.run_id, run_id);
        assert_eq!(notice.workflow_name, "ticket-to-pr");
        assert_eq!(notice.run_base.as_deref(), Some("main"));

        let base: Option<String> = conn
            .query_row(
                "SELECT base_branch FROM worktrees WHERE id = 'wt1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(base, None, "base is still changed");
    }

    #[test]
    fn test_set_base_branch_reports_root_of_child_run() {
        let conn = create_test_conn();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");
        let parent_id = seed_run(
            &conn,
            "parent-flow",
            crate::workflow::WorkflowRunStatus::Running,
            None,
            Some("release/1.0"),
        );
        seed_run(
            &conn,
            "child-flow",
            crate::workflow::WorkflowRunStatus::Running,
            Some(&parent_id),
            None,
        );

        let notice = set_base_none(&conn)
            .active_run
            .expect("active run reported");
        assert_eq!(notice.run_id, parent_id);
        assert_eq!(notice.workflow_name, "parent-flow");
        assert_eq!(notice.run_base.as_deref(), Some("release/1.0"));
    }

    #[test]
    fn test_set_base_branch_child_only_active_names_parent() {
        let conn = create_test_conn();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");
        let parent_id = seed_run(
            &conn,
            "parent-flow",
            crate::workflow::WorkflowRunStatus::Completed,
            None,
            Some("main"),
        );
        seed_run(
            &conn,
            "child-flow",
            crate::workflow::WorkflowRunStatus::Running,
            Some(&parent_id),
            None,
        );

        let notice = set_base_none(&conn)
            .active_run
            .expect("active run reported");
        assert_eq!(notice.run_id, parent_id);
        assert_eq!(notice.run_base.as_deref(), Some("main"));
    }

    #[test]
    fn test_set_base_branch_no_notice_for_finished_runs() {
        let conn = create_test_conn();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");
        seed_run(
            &conn,
            "done",
            crate::workflow::WorkflowRunStatus::Completed,
            None,
            Some("main"),
        );
        seed_run(
            &conn,
            "bad",
            crate::workflow::WorkflowRunStatus::Failed,
            None,
            Some("main"),
        );
        assert_eq!(set_base_none(&conn), SetBaseBranchOutcome::default());
    }

    #[test]
    fn test_outcome_warning_reports_lookup_failure() {
        let outcome = SetBaseBranchOutcome {
            active_run: None,
            lookup_error: Some("db locked".into()),
        };
        let w = outcome
            .warning()
            .expect("lookup failure surfaces a warning");
        assert!(w.contains("could not check for an active workflow run"));
        assert!(w.contains("db locked"));
        assert_eq!(SetBaseBranchOutcome::default().warning(), None);
    }

    #[test]
    fn test_active_run_notice_warning_wording() {
        let known = ActiveRunBaseNotice {
            run_id: "R1".into(),
            workflow_name: "wf".into(),
            run_base: Some("main".into()),
        };
        let w = known.warning();
        assert!(w.contains("R1") && w.contains("'main'") && w.contains("next run"));

        let unknown = ActiveRunBaseNotice {
            run_base: None,
            ..known
        };
        let w = unknown.warning();
        assert!(w.contains("its original base") && w.contains("next run"));
    }

    fn git_out(dir: &str, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn merged_with_head(
        head_oid: String,
    ) -> impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr> {
        move |_, branches| {
            branches
                .iter()
                .map(|b| {
                    (
                        b.clone(),
                        MergedPr {
                            merged_at: String::new(),
                            head_oid: head_oid.clone(),
                            number: None,
                        },
                    )
                })
                .collect()
        }
    }

    fn wt_status(conn: &rusqlite::Connection) -> String {
        conn.query_row("SELECT status FROM worktrees WHERE id = 'wt1'", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[test]
    fn test_cleanup_skips_worktree_with_uncommitted_tracked_changes() {
        let (_r, _w, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        std::fs::write(format!("{wt_path}/f.txt"), "one").unwrap();
        git_out(&wt_path, &["add", "f.txt"]);
        git_out(&wt_path, &["commit", "-m", "add f"]);
        let head = git_out(&repo_path, &["rev-parse", "feat/test"]);
        std::fs::write(format!("{wt_path}/f.txt"), "two").unwrap();

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(None, merged_with_head(head), |_, _| Ok(()))
            .unwrap()
            .cleaned;
        assert_eq!(n, 0);
        assert_eq!(wt_status(&conn), "active");
        assert!(std::path::Path::new(&wt_path).exists());
        git_out(
            &repo_path,
            &["rev-parse", "--verify", "refs/heads/feat/test"],
        );
    }

    #[test]
    fn test_cleanup_skips_worktree_with_untracked_files() {
        let (_r, _w, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let head = git_out(&repo_path, &["rev-parse", "feat/test"]);
        std::fs::write(format!("{wt_path}/new.txt"), "x").unwrap();

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(None, merged_with_head(head), |_, _| Ok(()))
            .unwrap()
            .cleaned;
        assert_eq!(n, 0);
        assert_eq!(wt_status(&conn), "active");
        assert!(std::path::Path::new(&wt_path).join("new.txt").exists());
    }

    #[test]
    fn test_cleanup_skips_worktree_with_commits_beyond_pr_head() {
        let (_r, _w, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let head = git_out(&repo_path, &["rev-parse", "feat/test"]);
        git_out(&wt_path, &["commit", "--allow-empty", "-m", "unpushed"]);

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(None, merged_with_head(head), |_, _| Ok(()))
            .unwrap()
            .cleaned;
        assert_eq!(n, 0);
        assert_eq!(wt_status(&conn), "active");
        assert!(std::path::Path::new(&wt_path).exists());
    }

    #[test]
    fn test_cleanup_empty_head_oid_skips_commits_not_on_any_remote() {
        let (_r, _w, _repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        git_out(&wt_path, &["commit", "--allow-empty", "-m", "unpushed"]);

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(
                None,
                merged_with_head(String::new()),
                |_, _| Ok(()),
            )
            .unwrap()
            .cleaned;
        assert_eq!(n, 0);
        assert_eq!(wt_status(&conn), "active");
        assert!(std::path::Path::new(&wt_path).exists());
    }

    #[test]
    fn test_cleanup_unknown_head_oid_skips_commits_not_on_any_remote() {
        let (_r, _w, _repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        git_out(&wt_path, &["commit", "--allow-empty", "-m", "unpushed"]);

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(
                None,
                merged_with_head("0123456789abcdef0123456789abcdef01234567".into()),
                |_, _| Ok(()),
            )
            .unwrap()
            .cleaned;
        assert_eq!(n, 0);
        assert_eq!(wt_status(&conn), "active");
    }

    #[test]
    fn test_cleanup_empty_head_oid_removes_worktree_whose_tip_is_on_a_remote_ref() {
        let (_r, _w, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let tip = git_out(&repo_path, &["rev-parse", "feat/test"]);
        git_out(
            &repo_path,
            &["update-ref", "refs/remotes/origin/feat/test", &tip],
        );

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(
                None,
                merged_with_head(String::new()),
                |_, _| Ok(()),
            )
            .unwrap()
            .cleaned;
        assert_eq!(n, 1);
        assert_eq!(wt_status(&conn), "merged");
        assert!(!std::path::Path::new(&wt_path).exists());
    }

    #[test]
    fn test_cleanup_removes_clean_worktree_at_pr_head() {
        let (_r, _w, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let head = git_out(&repo_path, &["rev-parse", "feat/test"]);

        let config = crate::config::Config::default();
        let mgr = WorktreeManager::new(&conn, &config);
        let n = mgr
            .cleanup_merged_worktrees_with_merge_check(None, merged_with_head(head), |_, _| Ok(()))
            .unwrap()
            .cleaned;
        assert_eq!(n, 1);
        assert_eq!(wt_status(&conn), "merged");
        assert!(!std::path::Path::new(&wt_path).exists());
    }

    #[test]
    fn test_local_work_at_risk_missing_repo_path_fails_safe() {
        let (_r, _w, _repo_path, wt_path, _conn) = setup_git_repo_with_worktree();
        let wt_path = wt_path.as_str();
        let reason = local_work_at_risk("/nonexistent/repo", wt_path, "feat/x", "")
            .expect("missing repo path with a worktree on disk must keep the worktree");
        assert!(reason.contains("/nonexistent/repo"), "{reason}");
        assert!(skip_for_local_work("/nonexistent/repo", wt_path, "feat/x", "").is_some());
        // Nothing on disk at all: nothing to lose.
        assert_eq!(
            local_work_at_risk("/nonexistent/repo", "/nonexistent/wt", "feat/x", ""),
            None
        );
    }

    #[test]
    fn test_local_work_at_risk_missing_branch_has_nothing_to_lose() {
        let (_r, _w, repo_path, wt_path, _conn) = setup_git_repo_with_worktree();
        assert_eq!(
            local_work_at_risk(&repo_path, &wt_path, "feat/does-not-exist", ""),
            None
        );
    }

    #[test]
    fn test_local_work_at_risk_non_repo_worktree_path_fails_safe() {
        let (_r, _w, repo_path, _wt_path, _conn) = setup_git_repo_with_worktree();
        let not_repo = tempfile::TempDir::new().unwrap();
        let p = not_repo.path().to_str().unwrap();
        let reason = local_work_at_risk(&repo_path, p, "feat/test", "")
            .expect("git status failure must keep the worktree");
        assert!(reason.contains(p), "{reason}");
    }

    #[test]
    fn test_local_work_at_risk_non_repo_repo_path_fails_safe() {
        let not_repo = tempfile::TempDir::new().unwrap();
        let p = not_repo.path().to_str().unwrap();
        let reason = local_work_at_risk(p, "/nonexistent/wt", "feat/test", "")
            .expect("git rev-parse failure must keep the worktree");
        assert!(reason.contains(p), "{reason}");
    }

    #[test]
    fn test_skip_for_local_work_true_when_dirty_false_when_clean() {
        let (_r, _w, repo_path, wt_path, _conn) = setup_git_repo_with_worktree();
        let tip = git_out(&repo_path, &["rev-parse", "feat/test"]);
        assert!(skip_for_local_work(&repo_path, &wt_path, "feat/test", &tip).is_none());
        std::fs::write(std::path::Path::new(&wt_path).join("scratch.txt"), "wip").unwrap();
        assert!(skip_for_local_work(&repo_path, &wt_path, "feat/test", &tip).is_some());
    }

    #[test]
    fn test_merged_prs_by_remote_scopes_lookup_to_own_remote() {
        let merged = merged_prs_by_remote(
            [("remote-a", "fix/same"), ("remote-b", "fix/same")],
            |remote, branches| {
                if remote == "remote-a" {
                    branches
                        .iter()
                        .map(|b| (b.clone(), MergedPr::default()))
                        .collect()
                } else {
                    std::collections::HashMap::new()
                }
            },
        );
        assert!(lookup_merged(&merged, "remote-a", "fix/same").is_some());
        assert!(lookup_merged(&merged, "remote-b", "fix/same").is_none());
        assert!(lookup_merged(&merged, "remote-c", "fix/same").is_none());
    }

    #[test]
    fn test_set_base_branch_rejects_non_ancestor() {
        let (_repo_dir, _ws_dir, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let config = crate::config::Config::default();

        // Create a divergent branch (not an ancestor of feat/test) and expose it as origin/other
        setup_remote_branch(&repo_path, "other");

        let _ = wt_path; // path is registered in DB

        let mgr = WorktreeManager::new(&conn, &config);
        // origin/other exists but is a divergent commit — not an ancestor of feat/test HEAD.
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("other"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            matches!(result, Err(ConductorError::InvalidInput(_))),
            "expected InvalidInput for non-ancestor base, got: {result:?}"
        );
    }

    #[test]
    fn test_set_base_branch_accepts_ancestor() {
        let (_repo_dir, _ws_dir, repo_path, _wt_path, conn) = setup_git_repo_with_worktree();
        let config = crate::config::Config::default();

        // Make main an "origin/main" local ref by cloning logic:
        // Since there's no real remote, we simulate it by creating origin/main ref.
        std::process::Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", "main"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        // Also set this in the worktree (which is a linked worktree sharing the git dir)
        // The worktree shares the same .git directory, so the ref should be visible.

        let mgr = WorktreeManager::new(&conn, &config);
        // "main" IS an ancestor of feat/test (feat/test was branched off main)
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("main"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            result.is_ok(),
            "main is an ancestor of feat/test: {result:?}"
        );

        // Verify DB was updated
        let base: Option<String> = conn
            .query_row(
                "SELECT base_branch FROM worktrees WHERE slug = 'feat-test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(base.as_deref(), Some("main"));
    }

    #[test]
    fn test_set_base_branch_rebase_onto_non_ancestor() {
        let (_repo_dir, _ws_dir, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let config = crate::config::Config::default();

        // Create a new branch "newbase" from main with a distinct commit and expose as origin/newbase.
        setup_remote_branch(&repo_path, "newbase");
        // Set upstream tracking in worktree so rebase can run.
        std::process::Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&wt_path)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&wt_path)
            .output()
            .unwrap();

        let mgr = WorktreeManager::new(&conn, &config);
        // "newbase" is NOT an ancestor of feat/test; with rebase=true the worktree should be rebased.
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("newbase"),
            SetBaseBranchOptions { rebase: true },
        );
        assert!(
            result.is_ok(),
            "rebase onto non-ancestor should succeed: {result:?}"
        );

        // Verify DB was updated.
        let base: Option<String> = conn
            .query_row(
                "SELECT base_branch FROM worktrees WHERE slug = 'feat-test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(base.as_deref(), Some("newbase"));
    }

    #[test]
    fn test_set_base_branch_rejects_dash_branch_name() {
        let conn = create_test_conn();
        let config = crate::config::Config::default();
        insert_repo(&conn);
        insert_wt(&conn, "wt1", "feat-test", "2024-01-01T00:00:00Z");

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("--upload-pack=cmd"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            matches!(result, Err(ConductorError::InvalidInput(ref msg)) if msg.contains("must not start with")),
            "expected InvalidInput for dash-prefixed branch name, got: {result:?}"
        );
    }

    #[test]
    fn test_set_base_branch_rebase_dirty_rejected() {
        let (_repo_dir, _ws_dir, repo_path, wt_path, conn) = setup_git_repo_with_worktree();
        let config = crate::config::Config::default();

        // Create a divergent branch and expose it as origin/newbase-dirty.
        setup_remote_branch(&repo_path, "newbase-dirty");

        // Create an uncommitted change in the worktree so dirty check fires.
        let dirty_file = format!("{wt_path}/dirty.txt");
        std::fs::write(&dirty_file, "dirty").unwrap();
        std::process::Command::new("git")
            .args(["add", "dirty.txt"])
            .current_dir(&wt_path)
            .output()
            .unwrap();

        let mgr = WorktreeManager::new(&conn, &config);
        // origin/newbase-dirty is NOT an ancestor of feat/test; rebase=true → dirty check fires.
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("newbase-dirty"),
            SetBaseBranchOptions { rebase: true },
        );
        assert!(
            matches!(result, Err(ConductorError::InvalidInput(ref msg)) if msg.contains("uncommitted")),
            "expected uncommitted-changes error for dirty rebase, got: {result:?}"
        );
    }

    #[test]
    fn test_set_base_branch_fetch_non_zero_continues() {
        use std::process::Command;
        // git fetch will fail with non-zero (no origin remote configured), but
        // set_base_branch must continue and succeed when the ref already exists locally.
        let (_repo_dir, _ws_dir, repo_path, _wt_path, conn) = setup_git_repo_with_worktree();
        let config = crate::config::Config::default();

        // Expose main as origin/main without a real remote so the ancestor check works.
        Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", "main"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        let mgr = WorktreeManager::new(&conn, &config);
        // "main" IS an ancestor of feat/test; fetch will fail (no remote) but that is non-fatal.
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("main"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            result.is_ok(),
            "fetch non-zero exit should be a warning, not a hard error: {result:?}"
        );
    }

    #[test]
    fn test_set_base_branch_fetch_spawn_error_continues() {
        // Use a worktree path that does not exist on disk so that Command::output()
        // returns Err (spawn failure).  set_base_branch must log the warning and not
        // panic; it will subsequently fail at is_ancestor (also a spawn error), so we
        // assert a ConductorError::Git rather than any panic or InvalidInput.
        let conn = create_test_conn();
        let config = crate::config::Config::default();

        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r1','test-repo','/nonexistent/repo','https://github.com/x/y.git','/nonexistent/ws','2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('wt1','r1','feat-test','feat/test','/nonexistent/ws/feat-test','active','2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

        let mgr = WorktreeManager::new(&conn, &config);
        let result = mgr.set_base_branch(
            "test-repo",
            "feat-test",
            Some("main"),
            SetBaseBranchOptions::default(),
        );
        assert!(
            matches!(result, Err(ConductorError::Git(_))),
            "expected Git error from is_ancestor after fetch spawn failure, got: {result:?}"
        );
    }
}
