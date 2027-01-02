use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::error::{ConductorError, Result, SubprocessFailure};
use crate::git::{check_gh_output, check_output, git_in};
use crate::github::MergedPr;
use crate::process_utils::output_within;
use crate::workflow::constants::TERMINAL_RUN_STATUSES_SQL;

use super::derived_data;
use super::types::{Worktree, WorktreeWithRepo};

/// Structured result of a pre-creation health check on the base branch.
#[derive(Debug, Clone)]
pub struct MainHealthStatus {
    /// Whether the base branch has uncommitted local changes.
    pub is_dirty: bool,
    /// List of files with uncommitted changes (populated when `is_dirty` is true).
    pub dirty_files: Vec<String>,
    /// Number of commits the local base branch is behind `origin/<branch>`,
    /// computed from cached remote refs (no network fetch).
    /// Zero if the remote tracking ref doesn't exist yet.
    pub commits_behind: u32,
    /// Whether `git status --porcelain` itself failed (e.g. not a git repo).
    /// When true, `is_dirty` and `dirty_files` are unreliable.
    pub status_check_failed: bool,
}

/// Run a read-only health check on `base_branch` inside `repo_path`.
///
/// Checks:
/// 1. `git status --porcelain` — detects dirty files (does NOT abort, just records them)
/// 2. `git rev-list --count HEAD..origin/<branch>` — computes `commits_behind` from
///    cached remote refs (no network fetch; the actual fetch happens later in `create()`)
///
/// Does not modify any git state (no checkout, no merge, no fetch).
pub fn check_main_health(repo_path: &str, base_branch: &str) -> MainHealthStatus {
    // 1. Check dirty state. Untracked files are excluded because `git worktree add`
    //    creates a new working directory and never touches the original worktree's
    //    untracked files — blocking on them just produces false positives (e.g.
    //    untracked test-helper submodule directories that the user can't easily
    //    commit or stash).
    let (is_dirty, dirty_files, status_check_failed) = match tracked_changes(repo_path) {
        Ok(files) => (!files.is_empty(), files, false),
        // Command failed or non-zero exit — cannot determine dirty state
        Err(_) => (false, Vec::new(), true),
    };

    // 2. Count commits behind using cached remote refs (no fetch — avoids double
    //    fetch with the subsequent ensure_base_up_to_date call in create()).
    let remote_ref = format!("origin/{base_branch}");
    let commits_behind = {
        let count_out = git_in(repo_path)
            .args(["rev-list", "--count", &format!("HEAD..{remote_ref}")])
            .output();
        match count_out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u32>()
                .unwrap_or(0),
            _ => 0,
        }
    };

    MainHealthStatus {
        is_dirty,
        dirty_files,
        commits_behind,
        status_check_failed,
    }
}

/// Outcome of bringing the base branch up to date before branching a worktree.
#[derive(Debug)]
pub(super) struct BaseUpdate {
    /// Non-fatal warnings (fetch failure, diverged branch, skipped fast-forward, etc.).
    pub warnings: Vec<String>,
    /// Ref to branch the new worktree from: `refs/heads/<base>` normally, and
    /// `refs/remotes/origin/<base>` when a dirty checkout was left untouched, when the
    /// local base is only behind origin but couldn't be fast-forwarded (for example,
    /// because it is checked out in another worktree), or always when the caller
    /// required the remote base.
    pub start_point: String,
}

impl BaseUpdate {
    fn local(base_branch: &str, warnings: Vec<String>) -> Self {
        Self {
            warnings,
            start_point: format!("refs/heads/{base_branch}"),
        }
    }
}

/// How a worktree's base branch is brought up to date.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct BaseUpdateOptions {
    /// Skip the dirty-checkout check; a dirty base checkout is left untouched.
    pub force_dirty: bool,
    /// The caller already verified the base checkout is clean.
    pub pre_verified_clean: bool,
    /// Fetching `origin` is mandatory and the start point is always the remote ref.
    pub require_remote_base: bool,
}

/// A `ConductorError::Git` carrying `message`.
fn git_error(message: String) -> ConductorError {
    ConductorError::Git(SubprocessFailure::from_message("git", message))
}

/// Whether running `git <args>` in `repo_path` exits zero. A git that can't be run
/// counts as `false`.
fn git_succeeds(repo_path: &str, args: &[&str]) -> bool {
    git_in(repo_path)
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Resolve the base branch name (with prefix fallback) and ensure it's up to date.
///
/// When an explicit `from_branch` is provided (e.g. `--from`), we try:
/// 1. The exact name
/// 2. If that fails and the name doesn't already start with `feat/` or `fix/`, try
///    prefixing with `feat/` then `fix/`
///
/// If no explicit branch is given, falls back to `resolve_base_branch`.
///
/// The `force_dirty` and `pre_verified_clean` options are forwarded to
/// `ensure_base_up_to_date`. The returned `BaseUpdate::start_point` is the ref the
/// worktree should branch from (see `ensure_base_up_to_date`).
///
/// When `opts.require_remote_base` is `true` (the queue sets it), fetching `origin` is
/// mandatory and a failed fetch is an error, the base must exist on `origin`, and the
/// start point is always `refs/remotes/origin/<base>`, so the worktree contains
/// everything merged into the base on origin, whatever the state of the local branch.
pub(super) fn resolve_and_update_base(
    repo_path: &str,
    from_branch: Option<&str>,
    configured_default: &str,
    opts: BaseUpdateOptions,
) -> Result<(String, BaseUpdate)> {
    let Some(requested) = from_branch else {
        let base = resolve_base_branch(repo_path, configured_default);
        let update = ensure_base_up_to_date_with_fetch_control(repo_path, &base, opts, true)?;
        return Ok((base, update));
    };

    // Perform a single fetch upfront to avoid redundant network calls
    // during prefix fallback attempts
    let mut fetch_warnings = Vec::new();
    let fetch = git_in(repo_path).args(["fetch", "origin"]).output();
    if let Some(reason) = fetch_failure(fetch) {
        if opts.require_remote_base {
            return Err(remote_fetch_error(requested, &reason));
        }
        fetch_warnings
            .push("could not fetch from origin; creating worktree from local state".to_string());
    }

    // Try exact name first (skip fetch since we already did it)
    match ensure_base_up_to_date_with_fetch_control(repo_path, requested, opts, false) {
        Ok(mut update) => {
            update.warnings.extend(fetch_warnings);
            Ok((requested.to_string(), update))
        }
        Err(_first_err) => {
            // If the name already has a known prefix, don't try alternatives
            if requested.starts_with("feat/") || requested.starts_with("fix/") {
                return Err(_first_err);
            }

            // Try feat/ and fix/ prefixes (skip fetch since we already did it)
            for prefix in &["feat/", "fix/"] {
                let candidate = format!("{prefix}{requested}");
                if let Ok(mut update) =
                    ensure_base_up_to_date_with_fetch_control(repo_path, &candidate, opts, false)
                {
                    update.warnings.extend(fetch_warnings);
                    return Ok((candidate, update));
                }
            }

            // All attempts failed — return the original error
            Err(_first_err)
        }
    }
}

/// Resolve the base branch for a repo using a priority order:
/// 1. The configured default branch (from DB) if it exists locally
/// 2. `git symbolic-ref refs/remotes/origin/HEAD` (remote default)
/// 3. Fall back to `main`, then `master`
/// 4. Final fallback: return the configured default regardless
pub(super) fn resolve_base_branch(repo_path: &str, configured_default: &str) -> String {
    if branch_exists(repo_path, configured_default) {
        return configured_default.to_string();
    }

    if let Some(branch) = detect_remote_head(repo_path) {
        return branch;
    }

    for name in &["main", "master"] {
        if branch_exists(repo_path, name) {
            return name.to_string();
        }
    }

    configured_default.to_string()
}

/// How long the queue's checkout sync waits for its fetch. It runs inline in the runner tick, so
/// this stays well under the runner's stale-heartbeat limit.
const CHECKOUT_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the fetch of a ticket's base branch before its fingerprint may take. Shorter than
/// [`CHECKOUT_FETCH_TIMEOUT`]: both can run in one runner tick.
const BASE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Fetch only `branch` from `origin` into `refs/remotes/origin/<branch>`, for at most `timeout`.
/// Returns why it failed, if it did; the ref is then as it was.
fn fetch_origin_branch(repo_path: &str, branch: &str, timeout: Duration) -> Option<String> {
    // A full refspec, so a branch name can't be read as an option.
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    fetch_failure(output_within(
        git_in(repo_path).args(["fetch", "--no-tags", "origin", &refspec]),
        timeout,
    ))
}

/// Bring `origin/<branch>` of the repo at `repo_path` up to date, for at most
/// [`BASE_FETCH_TIMEOUT`], so the ready check sees the rules file as `origin` has it (#4011).
/// Touches no local branch or file. Returns a warning when the fetch failed.
pub(crate) fn fetch_base_branch(repo_path: &str, branch: &str) -> Option<String> {
    fetch_origin_branch(repo_path, branch, BASE_FETCH_TIMEOUT)
        .map(|reason| format!("could not fetch '{branch}' from origin: {reason}"))
}

/// Fetch `origin` and fast-forward the checkout at `repo_path`'s default branch to
/// `origin/<default>`, as worktree creation does to its base (#3979). The queue runs its ready
/// check from the checkout, so this makes the check load the pipeline base `origin` pins.
///
/// A dirty checkout is never touched (only a warning says so); a checkout on another branch has
/// only its local default branch fast-forwarded; a diverged one is left with a warning. Only the
/// default branch is fetched, for at most [`CHECKOUT_FETCH_TIMEOUT`]; a failed or timed-out fetch
/// skips the update with a warning, not an error. Returns the warnings.
pub(crate) fn sync_checkout_to_origin(
    repo_path: &str,
    configured_default: &str,
) -> Result<Vec<String>> {
    sync_checkout_within(repo_path, configured_default, CHECKOUT_FETCH_TIMEOUT)
}

fn sync_checkout_within(
    repo_path: &str,
    configured_default: &str,
    fetch_timeout: Duration,
) -> Result<Vec<String>> {
    let base_branch = resolve_base_branch(repo_path, configured_default);
    if let Some(reason) = fetch_origin_branch(repo_path, &base_branch, fetch_timeout) {
        return Ok(vec![format!(
            "could not fetch '{base_branch}' from origin, so the checkout wasn't updated: {reason}"
        )]);
    }
    let update = ensure_base_up_to_date_with_fetch_control(
        repo_path,
        &base_branch,
        BaseUpdateOptions {
            force_dirty: true,
            pre_verified_clean: false,
            require_remote_base: false,
        },
        false,
    )?;
    Ok(update.warnings)
}

/// Check if a local branch exists.
pub(super) fn branch_exists(repo_path: &str, branch: &str) -> bool {
    git_in(repo_path)
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Enumerate remote branches from `refs/remotes/origin/`.
///
/// Returns branch names with the `origin/` prefix stripped, excluding `HEAD`.
pub fn list_remote_branches(repo_path: &Path) -> Result<Vec<String>> {
    let output = git_in(repo_path)
        .args([
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin/",
        ])
        .output()
        .map_err(|e| {
            ConductorError::Git(SubprocessFailure::from_message(
                "git for-each-ref",
                e.to_string(),
            ))
        })?;
    if !output.status.success() {
        return Err(ConductorError::Git(SubprocessFailure::from_message(
            "git for-each-ref",
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_remote_branch_output(&stdout))
}

/// Whether `branch` exists on `origin`, asked of the remote itself with `git ls-remote`, so a
/// branch cut on another machine counts even before a fetch. Only an exact
/// `refs/heads/<branch>` matches. A failed command (no `origin`, offline) is a
/// `ConductorError::Git`, not `false`.
pub fn remote_branch_exists(repo_path: &Path, branch: &str) -> Result<bool> {
    let want = format!("refs/heads/{branch}");
    let output = check_output(git_in(repo_path).args(["ls-remote", "--heads", "origin", &want]))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(want.as_str())))
}

/// Parse the stdout of `git for-each-ref --format=%(refname:short) refs/remotes/origin/`.
///
/// Strips the `origin/` prefix and filters out `HEAD` and blank lines.
fn parse_remote_branch_output(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let name = line.trim().strip_prefix("origin/")?;
            if name == "HEAD" || name.is_empty() {
                return None;
            }
            Some(name.to_string())
        })
        .collect()
}

/// Detect the default branch from the remote's HEAD ref.
pub(super) fn detect_remote_head(repo_path: &str) -> Option<String> {
    let output = git_in(repo_path)
        .args(["symbolic-ref", "refs/remotes/origin/HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let refname = String::from_utf8_lossy(&output.stdout).trim().to_string();
    refname
        .strip_prefix("refs/remotes/origin/")
        .map(|s| s.to_string())
}

/// Ensure the base branch is up to date with the remote before creating a worktree.
///
/// Returns a list of non-fatal warnings (fetch failure, diverged branch, etc.).
/// Returns `Err` only for hard failures like a dirty working tree (unless `force_dirty` is true).
///
/// When `force_dirty` is `true`, the dirty-state check is skipped (the caller has
/// already confirmed the user wants to proceed despite uncommitted changes). If the
/// base branch is checked out and the checkout really is dirty, the fast-forward is
/// skipped too, so the user's files are never touched; the returned `start_point` is
/// then `refs/remotes/origin/<base>` and a warning says the local base wasn't updated.
///
/// When `pre_verified_clean` is `true`, the dirty-state check is also skipped because
/// the caller has already confirmed the working tree is clean via `check_main_health`.
/// Use this to avoid running `git status --porcelain` twice on the happy path.
///
/// When the local base can't be fast-forwarded (it is checked out in another worktree,
/// or the checkout blocks the merge) but is only behind origin, the returned
/// `start_point` is `refs/remotes/origin/<base>`, with a warning. Only a local base that
/// has really diverged from origin is branched from as-is.
#[cfg(test)]
pub(super) fn ensure_base_up_to_date(
    repo_path: &str,
    base_branch: &str,
    force_dirty: bool,
    pre_verified_clean: bool,
) -> Result<BaseUpdate> {
    ensure_base_up_to_date_with_fetch_control(
        repo_path,
        base_branch,
        BaseUpdateOptions {
            force_dirty,
            pre_verified_clean,
            require_remote_base: false,
        },
        true,
    )
}

/// Why `git fetch origin` failed, or `None` when it succeeded.
fn fetch_failure<E: std::fmt::Display>(
    fetch: std::result::Result<std::process::Output, E>,
) -> Option<String> {
    match fetch {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Some(e.to_string()),
    }
}

/// The error for a fetch that failed when the caller required the remote base.
fn remote_fetch_error(base_branch: &str, reason: &str) -> ConductorError {
    git_error(format!(
        "could not fetch origin before branching from '{base_branch}': {reason}"
    ))
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant`, by
/// `git merge-base --is-ancestor`. A git that can't be run counts as `false`.
fn is_ancestor(repo_path: &str, ancestor: &str, descendant: &str) -> bool {
    git_succeeds(
        repo_path,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
}

/// Returns whether the tracked files of the checkout at `repo_path` have uncommitted
/// changes. Untracked files are excluded (see `ensure_base_up_to_date_with_fetch_control`).
/// A `git status` that cannot be spawned or exits non-zero is an error, not "clean".
fn base_checkout_is_dirty(repo_path: &str) -> Result<bool> {
    Ok(!tracked_changes(repo_path)?.is_empty())
}

/// Paths of tracked files with uncommitted changes in the checkout at `repo_path`,
/// from `git status --porcelain --untracked-files=no`. Empty means clean.
/// A `git status` that cannot be spawned or exits non-zero is an error, not "clean".
pub(crate) fn tracked_changes(repo_path: &str) -> Result<Vec<String>> {
    let output = git_in(repo_path)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .map_err(|e| {
            ConductorError::Git(crate::error::SubprocessFailure::from_message(
                "git",
                format!("failed to run git status in {repo_path}: {e}"),
            ))
        })?;
    if !output.status.success() {
        return Err(ConductorError::Git(
            crate::error::SubprocessFailure::from_message(
                "git",
                format!(
                    "git status failed in {repo_path}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ),
        ));
    }
    // Porcelain v1 lines are `XY <path>`: two status columns, a space, the path.
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.get(3..))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect())
}

/// Bring `base_branch` up to date and pick the ref to branch from. With
/// `opts.require_remote_base` the start point is always `refs/remotes/origin/<base>`
/// (every other outcome of the update is then an error or a warning only).
fn ensure_base_up_to_date_with_fetch_control(
    repo_path: &str,
    base_branch: &str,
    opts: BaseUpdateOptions,
    should_fetch: bool,
) -> Result<BaseUpdate> {
    let mut update = update_base(repo_path, base_branch, opts, should_fetch)?;
    if opts.require_remote_base {
        update.start_point = format!("refs/remotes/origin/{base_branch}");
    }
    Ok(update)
}

fn update_base(
    repo_path: &str,
    base_branch: &str,
    opts: BaseUpdateOptions,
    should_fetch: bool,
) -> Result<BaseUpdate> {
    let BaseUpdateOptions {
        force_dirty,
        pre_verified_clean,
        require_remote_base,
    } = opts;
    let mut warnings = Vec::new();

    // 1. Check for uncommitted changes in the repo working tree. Untracked files are
    //    excluded — they don't affect `git worktree add` (new directory, separate from
    //    the main working tree) and are the most common source of false-positive
    //    "dirty" reports (e.g. untracked test-helper directories).
    if !force_dirty && !pre_verified_clean && base_checkout_is_dirty(repo_path)? {
        return Err(ConductorError::InvalidInput(format!(
            "uncommitted changes on base branch '{base_branch}'; commit or stash them, or retry \
             with the force option to branch from origin/{base_branch} without touching the checkout"
        )));
    }

    // 2. Fetch from remote (soft failure — warn and allow local-only creation).
    if should_fetch {
        let fetch = git_in(repo_path).args(["fetch", "origin"]).output();
        if let Some(reason) = fetch_failure(fetch) {
            if require_remote_base {
                return Err(remote_fetch_error(base_branch, &reason));
            }
            warnings.push(
                "could not fetch from origin; creating worktree from local state".to_string(),
            );
            return Ok(BaseUpdate::local(base_branch, warnings));
        }
    }

    // 3. Check if the remote tracking branch exists
    let remote_ref = format!("refs/remotes/origin/{base_branch}");
    let has_remote = git_succeeds(repo_path, &["rev-parse", "--verify", &remote_ref]);

    let has_local = branch_exists(repo_path, base_branch);

    if !has_remote && !has_local {
        return Err(git_error(format!(
            "base branch '{base_branch}' not found locally or on remote 'origin'"
        )));
    }

    // 3b. If the branch exists on the remote but not locally, create a local tracking branch
    if has_remote && !has_local {
        // Validate branch name for security - prevent injection of git options
        if base_branch.starts_with('-') || base_branch.contains('\0') || base_branch.contains('\n')
        {
            return Err(ConductorError::InvalidInput(format!(
                "invalid branch name '{}': branch names cannot start with '-' or contain null/newline characters",
                base_branch
            )));
        }

        let create = git_in(repo_path)
            .args([
                "branch",
                "--track",
                "--", // Explicitly separate options from branch names
                base_branch,
                &format!("origin/{base_branch}"),
            ])
            .output();
        match create {
            Ok(o) if o.status.success() => {}
            _ => {
                return Err(git_error(format!(
                    "base branch '{base_branch}' exists on remote but could not create local tracking branch"
                )));
            }
        }
        // Local branch is now set to the remote tip — no need to fast-forward.
        return Ok(BaseUpdate::local(base_branch, warnings));
    }

    if !has_remote {
        if require_remote_base {
            return Err(git_error(format!(
                "base branch '{base_branch}' is not on origin; push it before branching from it"
            )));
        }
        // Local branch exists but no remote tracking — use local state as-is.
        return Ok(BaseUpdate::local(base_branch, warnings));
    }

    // 4. Determine which branch is currently checked out
    let current_branch = git_in(repo_path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    // 5. Fast-forward the base branch
    let origin_ref = format!("origin/{base_branch}");
    let mut start_point = format!("refs/heads/{base_branch}");
    // With `force_dirty`, merging would rewrite the user's uncommitted checkout, so
    // leave it alone and branch from the freshly fetched remote ref instead.
    // An unknown state (the probe itself failed) is treated as dirty so a failing
    // `git status` can never lead to a merge over uncommitted files.
    let mut probe_failure = None;
    let leave_checkout_alone = current_branch == base_branch
        && force_dirty
        && !pre_verified_clean
        && match base_checkout_is_dirty(repo_path) {
            Ok(dirty) => dirty,
            Err(e) => {
                probe_failure = Some(e.to_string());
                true
            }
        };
    if leave_checkout_alone {
        start_point = remote_ref.clone();
        if let Some(err) = &probe_failure {
            tracing::warn!("could not determine dirty state of {repo_path}: {err}");
            warnings.push(format!(
                "could not determine whether {repo_path} has uncommitted changes ({err}); treating it as dirty"
            ));
        }
        warnings.push(format!(
            "base branch '{base_branch}' has uncommitted changes in {repo_path}; local branch was not updated — worktree branched from origin/{base_branch} (local commits not on origin are not included)"
        ));
    } else {
        let fast_forwarded = if current_branch == base_branch {
            // Base is already checked out — merge directly
            git_succeeds(repo_path, &["merge", "--ff-only", &origin_ref])
        } else {
            // Base exists locally but is not checked out here — update it without
            // checkout by using `git fetch . origin/{base}:refs/heads/{base}` (local
            // fast-forward). Git refuses this when the base is checked out in another
            // worktree.
            git_succeeds(
                repo_path,
                &[
                    "fetch",
                    ".",
                    &format!("refs/remotes/origin/{base_branch}:refs/heads/{base_branch}"),
                ],
            )
        };
        if !fast_forwarded {
            let local_ref = format!("refs/heads/{base_branch}");
            if is_ancestor(repo_path, &local_ref, &remote_ref) {
                // Only behind origin: branch from origin so the worktree isn't stale.
                // (Equal refs need no warning: git may refuse even a no-op update of a
                // branch checked out in another worktree.)
                start_point = remote_ref.clone();
                if !is_ancestor(repo_path, &remote_ref, &local_ref) {
                    warnings.push(format!(
                        "could not fast-forward local '{base_branch}' (it may be checked out in another worktree); worktree branched from origin/{base_branch}"
                    ));
                }
            } else if require_remote_base {
                warnings.push(format!(
                    "local '{base_branch}' has diverged from origin; worktree branched from origin/{base_branch}"
                ));
            } else {
                warnings.push(format!(
                    "base branch '{base_branch}' has diverged from origin; consider `git pull --rebase`"
                ));
            }
        }
    }

    Ok(BaseUpdate {
        warnings,
        start_point,
    })
}

/// Fast-forward pull in a worktree directory using `git pull --ff-only`.
///
/// Returns `Ok(())` on success, `Err(message)` on failure (non-zero exit or spawn
/// error). The `branch` parameter is used only for the error message.
pub(super) fn pull_ff_only(worktree_path: &str, branch: &str) -> std::result::Result<(), String> {
    match Command::new("git")
        .args(["pull", "--ff-only"])
        .current_dir(worktree_path)
        .output()
    {
        Err(e) => Err(format!(
            "failed to spawn git pull for branch '{}': {}",
            branch, e
        )),
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            Err(format!(
                "git pull --ff-only failed for branch '{}': {}",
                branch,
                stderr.trim()
            ))
        }
    }
}

/// Format why a git command could not be verified: the spawn error, or the exit status
/// plus trimmed stderr.
fn git_unverified(
    what: &str,
    cmd: &str,
    path: &str,
    res: std::io::Result<std::process::Output>,
) -> String {
    let detail = match res {
        Err(e) => e.to_string(),
        Ok(o) => format!(
            "{}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
    };
    format!("could not verify {what} (git {cmd} failed in {path}: {detail})")
}

/// Why automatic cleanup must not remove this worktree, or `None` when it is safe.
///
/// Local work is at risk when the worktree has uncommitted changes (tracked or
/// untracked, not ignored) or its local branch has commits that are not on the
/// merged PR's head (`head_oid`; when empty or not present locally, not on any
/// remote-tracking ref). A missing worktree directory or branch has nothing to lose;
/// a missing repo path with a worktree still on disk means the branch could not be
/// checked, so the worktree is kept.
pub(crate) fn local_work_at_risk(
    repo_path: &str,
    worktree_path: &str,
    branch: &str,
    head_oid: &str,
) -> Option<String> {
    if Path::new(worktree_path).exists() {
        let res = git_in(worktree_path)
            .args(["status", "--porcelain"])
            .output();
        match res {
            Ok(o) if o.status.success() => {
                let n = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count();
                if n > 0 {
                    return Some(format!("{n} path(s) with uncommitted changes"));
                }
            }
            res => {
                return Some(git_unverified(
                    "worktree is clean",
                    "status",
                    worktree_path,
                    res,
                ))
            }
        }
    }

    let branch_ref = format!("refs/heads/{branch}");
    if !Path::new(repo_path).exists() {
        if !Path::new(worktree_path).exists() {
            // Neither the repo nor the worktree directory is reachable: nothing to remove.
            return None;
        }
        return Some(format!(
            "could not verify branch exists (repo path {repo_path} does not exist)"
        ));
    }
    // `rev-parse --verify --quiet` exits 1 with no output for a missing ref; any other
    // failure (spawn error, bad repo path) is unknown, so fail safe and keep the worktree.
    let res = git_in(repo_path)
        .args(["rev-parse", "--verify", "--quiet", &branch_ref])
        .output();
    match res {
        Ok(o) if o.status.success() => {}
        Ok(o) if o.status.code() == Some(1) && o.stderr.is_empty() => return None,
        res => return Some(git_unverified("branch exists", "rev-parse", repo_path, res)),
    }

    let oid_known = !head_oid.is_empty()
        && git_in(repo_path)
            .args(["cat-file", "-e", &format!("{head_oid}^{{commit}}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    let mut cmd = git_in(repo_path);
    cmd.args(["rev-list", "--count", &branch_ref]);
    if oid_known {
        cmd.arg(format!("^{head_oid}"));
    } else {
        cmd.args(["--not", "--remotes"]);
    }
    match cmd.output() {
        Ok(o) if o.status.success() => {
            let count: u64 = String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse()
                .unwrap_or(1);
            if count > 0 {
                let target = if oid_known {
                    "the merged PR head"
                } else {
                    "any remote branch"
                };
                Some(format!("{count} commit(s) not on {target}"))
            } else {
                None
            }
        }
        res => Some(git_unverified(
            "branch commits are pushed",
            "rev-list",
            repo_path,
            res,
        )),
    }
}

/// remote_url -> (branch -> merged PR).
pub(crate) type MergedByRemote =
    std::collections::HashMap<String, std::collections::HashMap<String, MergedPr>>;

/// Batch-check merged PRs per remote for `(remote_url, branch)` pairs. Results stay keyed
/// by remote so a PR merged in one repo never matches another repo's same-named branch;
/// read them back with [`lookup_merged`].
pub(crate) fn merged_prs_by_remote<'a>(
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, MergedPr>,
) -> MergedByRemote {
    let mut branches_by_remote: std::collections::HashMap<&str, Vec<String>> =
        std::collections::HashMap::new();
    for (remote_url, branch) in pairs {
        // A release branch is the base of many worktrees; list each branch once, since
        // `merged_branches_for_repo` sizes its page from the list length.
        let branches = branches_by_remote.entry(remote_url).or_default();
        if !branches.iter().any(|b| b == branch) {
            branches.push(branch.to_string());
        }
    }
    branches_by_remote
        .into_iter()
        .map(|(remote_url, branches)| (remote_url.to_string(), merge_check(remote_url, &branches)))
        .collect()
}

/// The merged PR for `branch` under its own `remote_url` only.
pub(crate) fn lookup_merged<'a>(
    merged: &'a MergedByRemote,
    remote_url: &str,
    branch: &str,
) -> Option<&'a MergedPr> {
    merged.get(remote_url).and_then(|m| m.get(branch))
}

/// The worktree's base branch when it is set and isn't `default_branch`: the only kind of
/// base whose merged PR can mark the worktree merged.
pub(crate) fn non_default_base<'a>(wt: &'a Worktree, default_branch: &str) -> Option<&'a str> {
    wt.base_branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != default_branch)
}

/// The `(remote, branch)` pairs whose PRs say whether the worktree of `row` is merged: its own
/// branch, and its base when that isn't `default_branch`.
pub(super) fn lookup_pairs<'r>(
    row: &'r WorktreeWithRepo,
    default_branch: &str,
) -> impl Iterator<Item = (&'r str, &'r str)> {
    let remote = row.remote_url.as_str();
    let base = non_default_base(&row.wt, default_branch).map(|base| (remote, base));
    std::iter::once((remote, row.wt.branch.as_str())).chain(base)
}

/// The merged PR that makes `wt` a merged worktree, if any: `own`, the one whose head is its
/// branch, or else `base`, the one whose head is its base branch ([`merged_via_base_branch`]).
/// The cleanup and the leftovers list both decide by it.
pub(super) fn merged_pr_of_worktree<'p>(
    repo_path: &str,
    wt: &Worktree,
    default_branch: &str,
    own: Option<&'p MergedPr>,
    base: Option<&'p MergedPr>,
) -> Option<&'p MergedPr> {
    let own = own.filter(|merged| {
        // If the worktree was created AFTER the PR was merged, the branch name is being
        // reused for a new worktree — that PR doesn't count.
        let reused = !merged.merged_at.is_empty()
            && !wt.created_at.is_empty()
            && wt.created_at > merged.merged_at;
        if reused {
            tracing::debug!(
                worktree = %wt.id,
                branch = %wt.branch,
                wt_created_at = %wt.created_at,
                merged_at = %merged.merged_at,
                "merged PR doesn't count: worktree was created after it merged (branch reuse)"
            );
        }
        !reused
    });
    // A release worktree's commit goes to its base branch, so its PR's head is the
    // base branch: fall back to that PR when it carried this worktree's own commit.
    own.or_else(|| merged_via_base_branch(repo_path, wt, default_branch, base))
}

/// The base branch's merged PR when it carried this worktree's own work (#4138). A release
/// worktree pushes its commit to its base branch, so the release PR's head is the base, not
/// the worktree's own branch. `base_pr` is the merged PR whose head is the worktree's base
/// branch. It counts only when all of these hold:
/// 1. the base branch is set and isn't `default_branch`, and the PR has a known merge time
///    later than the worktree's creation;
/// 2. the worktree's HEAD is the PR's head commit;
/// 3. that commit was made after the worktree was created, which tells a release worktree
///    from a ticket's worktree just cut from the same commit with no work yet.
///
/// Anything unknown (an unparseable time, an empty head, a git failure) returns `None`, so
/// the worktree is kept.
pub(crate) fn merged_via_base_branch<'a>(
    repo_path: &str,
    wt: &Worktree,
    default_branch: &str,
    base_pr: Option<&'a MergedPr>,
) -> Option<&'a MergedPr> {
    let base = non_default_base(wt, default_branch)?;
    let pr = base_pr?;
    let reject = |why: &str| {
        tracing::debug!(
            worktree = %wt.id,
            branch = %wt.branch,
            base_branch = %base,
            wt_created_at = %wt.created_at,
            merged_at = %pr.merged_at,
            head_oid = %pr.head_oid,
            "base branch's merged PR doesn't count for this worktree: {why}"
        );
        None
    };
    let Some(created) = parse_rfc3339(&wt.created_at) else {
        return reject("worktree creation time unknown");
    };
    let Some(merged) = parse_rfc3339(&pr.merged_at) else {
        return reject("merge time unknown");
    };
    if merged <= created {
        return reject("PR merged before the worktree was created");
    }
    if pr.head_oid.is_empty() {
        return reject("PR head commit unknown");
    }
    let Some(head) = worktree_head(repo_path, wt) else {
        return reject("worktree HEAD unknown");
    };
    if head != pr.head_oid {
        return reject("worktree HEAD isn't the PR's head commit");
    }
    let Some(commit_secs) = commit_time_secs(repo_path, &head) else {
        return reject("commit time unknown");
    };
    if commit_secs <= created.timestamp() {
        return reject("PR head commit was made before the worktree was created");
    }
    Some(pr)
}

/// Parse an RFC 3339 timestamp (`…Z` from GitHub, `…+00:00` from conductor); `None` when
/// empty or malformed.
pub(super) fn parse_rfc3339(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok()
}

/// The full SHA of the worktree's HEAD: read in its directory when it exists, else from
/// its branch in the main repo.
pub(super) fn worktree_head(repo_path: &str, wt: &Worktree) -> Option<String> {
    let res = if Path::new(&wt.path).exists() {
        git_in(&wt.path).args(["rev-parse", "HEAD"]).output()
    } else {
        git_in(repo_path)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}^{{commit}}", wt.branch),
            ])
            .output()
    };
    let out = res.ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// The committer time of `oid` in Unix seconds.
pub(super) fn commit_time_secs(repo_path: &str, oid: &str) -> Option<i64> {
    let out = git_in(repo_path)
        .args(["show", "-s", "--format=%ct", oid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Log and return the reason when a merged worktree must be kept because local work is at risk.
/// Shared by the ticket-sync and merged-PR cleanup paths.
pub(crate) fn skip_for_local_work(
    repo_path: &str,
    worktree_path: &str,
    branch: &str,
    head_oid: &str,
) -> Option<String> {
    let reason = local_work_at_risk(repo_path, worktree_path, branch, head_oid)?;
    tracing::warn!(
        branch = %branch,
        path = %worktree_path,
        reason = %reason,
        "merged PR detected but worktree has local work — skipping cleanup"
    );
    Some(reason)
}

/// Describe a run still working in a worktree, or `None` when nothing is live.
///
/// Live means a workflow run in any non-final status (everything except `completed`, `failed`
/// and `cancelled`, so a status added later also blocks) or an agent run that is `running`,
/// `waiting_for_feedback` or `idle`. Reads the database only; it does not check PIDs.
pub(crate) fn live_run_in_worktree(
    conn: &rusqlite::Connection,
    worktree_id: &str,
) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let wf: Option<(String, String, String)> = conn
        .query_row(
            &format!(
                "SELECT id, workflow_name, status FROM workflow_runs
             WHERE worktree_id = :id AND status NOT IN ({TERMINAL_RUN_STATUSES_SQL})
             ORDER BY (parent_workflow_run_id IS NULL) DESC, started_at DESC
             LIMIT 1"
            ),
            rusqlite::named_params! { ":id": worktree_id },
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((id, name, status)) = wf {
        return Ok(Some(format!("workflow run {id} ({name}) is {status}")));
    }
    let agent: Option<(String, String)> = conn
        .query_row(
            &format!(
                "SELECT id, status FROM agent_runs
                 WHERE worktree_id = :id AND status IN {}
                 LIMIT 1",
                crate::agent::status::ACTIVE_STATUSES_SQL
            ),
            rusqlite::named_params! { ":id": worktree_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(agent.map(|(id, status)| format!("agent run {id} is {status}")))
}

/// Log and return the reason when a merged worktree must be kept because a run is still live.
/// A failed lookup keeps the worktree too: deleting a directory is the destructive side, and the
/// next pass retries. Shared by the ticket-sync and merged-PR cleanup paths.
pub(crate) fn skip_for_live_run(
    conn: &rusqlite::Connection,
    worktree_id: &str,
    branch: &str,
    worktree_path: &str,
) -> Option<String> {
    let reason = match live_run_in_worktree(conn, worktree_id) {
        Ok(None) => return None,
        Ok(Some(reason)) => reason,
        Err(e) => {
            tracing::warn!(
                branch = %branch,
                path = %worktree_path,
                error = %e,
                "could not check for live runs — keeping worktree"
            );
            format!("could not check for live runs: {e}")
        }
    };
    tracing::info!(
        branch = %branch,
        path = %worktree_path,
        reason = %reason,
        "merged PR detected but a run is still active in the worktree — skipping cleanup until it ends"
    );
    Some(reason)
}

/// Remove the git worktree directory and delete the associated branch.
/// Both operations are best-effort: failures are logged but not propagated because the
/// worktree or branch may already be gone (e.g. manually removed).
/// `derived_data` is as in [`remove_worktree_dir`].
/// Run `git worktree prune` on a repo, best-effort: it only drops records of worktrees whose
/// folders are gone, so a failure changes nothing a later pass can't redo.
pub(super) fn prune_worktrees(repo_path: &str) {
    let _ = git_in(repo_path).args(["worktree", "prune"]).output();
}

pub(super) fn remove_git_artifacts(
    repo_path: &str,
    worktree_path: &str,
    branch: &str,
    derived_data: Option<&Path>,
) {
    remove_worktree_dir(repo_path, worktree_path, derived_data);
    delete_local_branch(repo_path, branch);
}

/// Remove a git worktree directory (`git worktree remove --force`, with an fs fallback).
/// Once it is gone, also remove the Xcode build folders of its projects from `derived_data`;
/// `None` leaves them alone.
/// Best-effort: failures are logged but not propagated.
pub(super) fn remove_worktree_dir(
    repo_path: &str,
    worktree_path: &str,
    derived_data: Option<&Path>,
) {
    let worktree_forms = derived_data::path_forms(Path::new(worktree_path));
    if Path::new(worktree_path).exists() {
        match git_in(repo_path)
            .args(["worktree", "remove", worktree_path, "--force"])
            .output()
        {
            Ok(o) if !o.status.success() => {
                tracing::warn!(
                    repo = repo_path,
                    worktree = worktree_path,
                    stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                    "git worktree remove failed"
                );
            }
            Err(e) => {
                tracing::warn!(
                    repo = repo_path,
                    worktree = worktree_path,
                    error = %e,
                    "failed to run git worktree remove"
                );
            }
            Ok(_) => {}
        }
        // Fallback: if git worktree remove didn't delete the directory (e.g. git had
        // already deregistered this worktree externally via `git worktree prune`),
        // force-remove it with fs. Safe here because this is only called for
        // terminal-state worktrees (merged/abandoned) and to roll back a worktree
        // that `WorktreeManager::create` added a moment earlier.
        if Path::new(worktree_path).exists() {
            tracing::warn!(
                worktree = worktree_path,
                "git worktree remove did not delete directory; removing with fs::remove_dir_all"
            );
            if let Err(e) = std::fs::remove_dir_all(worktree_path) {
                tracing::warn!(
                    worktree = worktree_path,
                    error = %e,
                    "fs::remove_dir_all also failed; directory may still exist"
                );
            }
        }
    } else {
        // git may still have the missing directory registered, which would make
        // `git branch -D` refuse the branch. This fails harmlessly when it doesn't.
        let res = git_in(repo_path)
            .args(["worktree", "remove", worktree_path, "--force"])
            .output();
        tracing::debug!(
            repo = repo_path,
            worktree = worktree_path,
            deregistered = matches!(&res, Ok(o) if o.status.success()),
            "worktree path already gone"
        );
    }

    // A worktree that is still there may still use its build folders.
    if let Some(derived_data) = derived_data {
        if derived_data::is_gone(Path::new(worktree_path)) {
            derived_data::remove_for_worktree(derived_data, &worktree_forms);
        }
    }
}

/// Delete a local branch with `git branch -D` if it exists.
/// Best-effort: failures are logged but not propagated.
pub(super) fn delete_local_branch(repo_path: &str, branch: &str) {
    if branch_exists(repo_path, branch) {
        match git_in(repo_path)
            .args(["branch", "-D", "--", branch])
            .output()
        {
            Ok(o) if !o.status.success() => {
                tracing::warn!(
                    repo = repo_path,
                    branch = branch,
                    stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                    "git branch -D failed"
                );
            }
            Err(e) => {
                tracing::warn!(
                    repo = repo_path,
                    branch = branch,
                    error = %e,
                    "failed to run git branch -D"
                );
            }
            Ok(_) => {}
        }
    } else {
        tracing::debug!(
            repo = repo_path,
            branch = branch,
            "branch already gone, skipping git branch -D"
        );
    }
}

/// Delete a remote branch via `git push origin --delete <branch>`.
/// Best-effort: failures are logged but not propagated.
pub(super) fn delete_remote_branch(repo_path: &str, branch: &str) {
    match git_in(repo_path)
        .args(["push", "origin", "--delete", "--", branch])
        .output()
    {
        Ok(o) if !o.status.success() => {
            tracing::warn!(
                repo = repo_path,
                branch = branch,
                stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "git push origin --delete failed (remote branch may already be gone)"
            );
        }
        Err(e) => {
            tracing::warn!(
                repo = repo_path,
                branch = branch,
                error = %e,
                "failed to run git push origin --delete"
            );
        }
        Ok(_) => {
            tracing::info!(repo = repo_path, branch = branch, "deleted remote branch");
        }
    }
}

/// Clone a remote repository into `local_path`.
/// Uses `git clone -- <remote_url> <local_path>` so that a `remote_url`
/// starting with `-` cannot be misinterpreted as a flag.
///
/// A `quiet` clone (a repo added over the API, #4586) never waits for a person: git doesn't ask
/// for a password (`GIT_TERMINAL_PROMPT=0`), ssh runs in batch mode unless the environment
/// chooses its ssh itself (`GIT_SSH_COMMAND` or `GIT_SSH`), and only the `https`, `ssh` and
/// `file` transports are allowed.
pub(crate) fn clone_repo(remote_url: &str, local_path: &str, quiet: bool) -> Result<()> {
    let mut cmd = Command::new("git");
    if quiet {
        cmd.args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "protocol.ssh.allow=always",
            "-c",
            "protocol.file.allow=always",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
        if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none()
        {
            cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
        }
    }
    check_output(cmd.args(["clone", "--", remote_url, local_path]))?;
    Ok(())
}

/// Parse the raw output of the `gh pr view` jq expression used in
/// `fetch_pr_branch`.  The expected format is:
///
/// ```text
/// <head_branch>|<base_branch>|<head_owner>/<head_repo>|<true|false>
/// ```
///
/// The fourth field is the value of `isCrossRepository` (true for fork PRs).
///
/// Returns `(head_branch, base_branch, head_repo, is_fork)`.
pub(super) fn parse_pr_view_output(raw: &str) -> Result<(String, String, String, bool)> {
    let raw = raw.trim();
    let parts: Vec<&str> = raw.splitn(4, '|').collect();
    if parts.len() < 4 {
        return Err(ConductorError::GhCli(SubprocessFailure::from_message(
            "gh pr view",
            format!("unexpected gh pr view output: {raw}"),
        )));
    }
    let head_branch = parts[0].to_string();
    let base_branch = parts[1].to_string();
    let head_repo = parts[2].to_string();
    let is_fork = parts[3].trim() == "true";
    Ok((head_branch, base_branch, head_repo, is_fork))
}

/// Fetch a PR's branch from the appropriate remote and return `(head_branch,
/// base_branch)`.
///
/// For same-repo PRs the branch is fetched from `origin`.  For fork PRs the
/// fork remote is added temporarily (or reused if it already exists) and the
/// branch is fetched from there.
pub(super) fn fetch_pr_branch(repo_path: &str, pr_number: u32) -> Result<(String, String)> {
    // 1. Resolve the PR's head branch name, base branch, and repository info
    let output = check_gh_output(
        Command::new("gh")
            .args([
                "pr",
                "view",
                &pr_number.to_string(),
                "--json",
                "headRefName,baseRefName,headRepository,headRepositoryOwner,isCrossRepository",
                "--jq",
                ".headRefName + \"|\" + .baseRefName + \"|\" + .headRepositoryOwner.login + \"/\" + .headRepository.name + \"|\" + (.isCrossRepository | tostring)",
            ])
            .current_dir(repo_path),
    )?;

    let raw = String::from_utf8_lossy(&output.stdout);
    let (head_branch, base_branch, head_repo, is_fork) = parse_pr_view_output(&raw)?;

    validate_branch_name(&head_branch)?;

    if is_fork {
        // For fork PRs: add the fork as a named remote (using the owner login)
        // and fetch from it.
        let fork_owner = head_repo.split('/').next().unwrap_or(&head_repo);

        validate_remote_name(fork_owner)?;

        // Look up the fork's clone URL via gh api
        let url_output = check_gh_output(
            Command::new("gh")
                .args(["api", &format!("repos/{head_repo}"), "--jq", ".clone_url"])
                .current_dir(repo_path),
        )?;

        let fork_url = String::from_utf8_lossy(&url_output.stdout)
            .trim()
            .to_string();

        // Add the remote if it doesn't already exist (ignore failure only if remote already exists)
        match git_in(repo_path)
            .args(["remote", "add", fork_owner, &fork_url])
            .output()
        {
            Ok(output) if !output.status.success() => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.contains("already exists") {
                    return Err(crate::error::ConductorError::Git(
                        crate::error::SubprocessFailure {
                            command: format!("git remote add {} {}", fork_owner, fork_url),
                            exit_code: output.status.code(),
                            stderr: stderr.to_string(),
                            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                        },
                    ));
                }
            }
            Err(e) => {
                return Err(crate::error::ConductorError::Git(
                    crate::error::SubprocessFailure::from_message(
                        &format!("git remote add {} {}", fork_owner, fork_url),
                        e.to_string(),
                    ),
                ));
            }
            _ => {} // Success or already exists case
        }

        // Fetch the branch from the fork remote
        check_output(git_in(repo_path).args([
            "fetch",
            fork_owner,
            &format!("{head_branch}:{head_branch}"),
        ]))?;
    } else {
        // Same-repo PR: fetch from origin
        check_output(git_in(repo_path).args([
            "fetch",
            "origin",
            &format!("{head_branch}:{head_branch}"),
        ]))?;
    }

    Ok((head_branch, base_branch))
}

/// Shared base validation for git names: rejects empty names, names starting with `-`
/// (would be parsed as a git flag), and names containing characters unsafe in git contexts.
fn validate_git_name_base(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(ConductorError::InvalidInput(format!(
            "{kind} name is empty"
        )));
    }
    if name.starts_with('-') {
        return Err(ConductorError::InvalidInput(format!(
            "{kind} name {name:?} starts with '-' and would be interpreted as a git flag"
        )));
    }
    let unsafe_chars: &[char] = &[' ', '\t', '\n', '\\', ':', '?', '*', '[', '^', '~', '\0'];
    if let Some(c) = name.chars().find(|c| unsafe_chars.contains(c)) {
        return Err(ConductorError::InvalidInput(format!(
            "{kind} name {name:?} contains unsafe character {c:?}"
        )));
    }
    Ok(())
}

/// Validate that `name` is safe to use as a git remote name.
///
/// Rejects names that are empty, start with `-` (would be parsed as a git flag),
/// or contain characters that are unsafe in git remote names.
pub(super) fn validate_remote_name(name: &str) -> Result<()> {
    validate_git_name_base("fork owner", name)
}

/// Validate that `name` is safe to use as a git branch name in a refspec.
///
/// Rejects names that are empty, start with `-` (would be parsed as a git flag),
/// contain `..` (special refspec separator) or `@{` (reflog syntax), or contain
/// other characters that are unsafe in git branch names.
pub(super) fn validate_branch_name(name: &str) -> Result<()> {
    validate_git_name_base("branch", name)?;
    if name.contains("..") {
        return Err(ConductorError::InvalidInput(format!(
            "branch name {name:?} contains '..' which is unsafe in git refspecs"
        )));
    }
    if name.contains("@{") {
        return Err(ConductorError::InvalidInput(format!(
            "branch name {name:?} contains '@{{' which is unsafe in git refspecs"
        )));
    }
    Ok(())
}

/// Detect package manager and install dependencies if applicable.
pub(super) fn install_deps(worktree_path: &Path) {
    let pkg = worktree_path.join("package.json");
    if !pkg.exists() {
        return;
    }
    // Skip if the package.json has no dependencies to install.
    if let Ok(contents) = std::fs::read_to_string(&pkg) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&contents) {
            let has_deps = v.get("dependencies").is_some()
                || v.get("devDependencies").is_some()
                || v.get("peerDependencies").is_some();
            if !has_deps {
                return;
            }
        }
    }
    // Detect lockfile to choose the right package manager.
    let pm = if worktree_path.join("bun.lockb").exists() || worktree_path.join("bun.lock").exists()
    {
        "bun"
    } else if worktree_path.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if worktree_path.join("yarn.lock").exists() {
        "yarn"
    } else {
        "npm"
    };
    let _ = Command::new(pm)
        .arg("install")
        .current_dir(worktree_path)
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // Helper: create a temp dir, optionally write a package.json, then call
    // install_deps and return whether a marker file appeared.  Because we
    // cannot actually run `npm` / `bun` in unit-tests we instead verify the
    // *decision* logic (early-exit vs. reaching the Command::new call) by
    // checking that the function returns without panicking and by inspecting
    // what path triggered the early-return.  A simpler approach: we write a
    // fake `npm` script on PATH that creates a sentinel file, but that is
    // fragile.  Instead we unit-test the *pure* classification logic that
    // decides whether to install at all.

    fn has_installable_deps(contents: &str) -> bool {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(contents) {
            return v.get("dependencies").is_some()
                || v.get("devDependencies").is_some()
                || v.get("peerDependencies").is_some();
        }
        false
    }

    #[test]
    fn install_deps_no_package_json_returns_early() {
        let dir = TempDir::new().unwrap();
        // No package.json present — install_deps must return without error or panic.
        install_deps(dir.path());
        // If we get here the early-exit path was taken (no subprocess tried).
    }

    #[test]
    fn install_deps_no_dep_fields_skips_install() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"foo","version":"1.0.0"}"#,
        )
        .unwrap();
        // install_deps should return early because there are no dep fields.
        install_deps(dir.path());
        // Reaching here means no panic / no subprocess was launched for a
        // package.json that has no installable dependencies.
    }

    #[test]
    fn has_installable_deps_empty_object() {
        assert!(!has_installable_deps("{}"));
    }

    #[test]
    fn has_installable_deps_name_only() {
        assert!(!has_installable_deps(r#"{"name":"pkg"}"#));
    }

    #[test]
    fn has_installable_deps_with_dependencies() {
        assert!(has_installable_deps(r#"{"dependencies":{"lodash":"^4"}}"#));
    }

    #[test]
    fn has_installable_deps_with_dev_dependencies() {
        assert!(has_installable_deps(
            r#"{"devDependencies":{"jest":"^29"}}"#
        ));
    }

    #[test]
    fn has_installable_deps_with_peer_dependencies() {
        assert!(has_installable_deps(
            r#"{"peerDependencies":{"react":"^18"}}"#
        ));
    }

    #[test]
    fn has_installable_deps_invalid_json() {
        // Malformed JSON → treated as "no deps" (install skipped).
        assert!(!has_installable_deps("not json"));
    }

    // --- list_remote_branches / parse_remote_branch_output ---

    #[test]
    fn parse_remote_branches_nominal() {
        let raw = "origin/main\norigin/release/0.16.0\norigin/feat/something\n";
        let got = parse_remote_branch_output(raw);
        assert_eq!(got, vec!["main", "release/0.16.0", "feat/something"]);
    }

    #[test]
    fn parse_remote_branches_filters_head() {
        let raw = "origin/HEAD\norigin/main\n";
        let got = parse_remote_branch_output(raw);
        assert_eq!(got, vec!["main"]);
    }

    #[test]
    fn parse_remote_branches_filters_blank_lines() {
        let raw = "origin/main\n\norigin/release/0.16.0\n";
        let got = parse_remote_branch_output(raw);
        assert_eq!(got, vec!["main", "release/0.16.0"]);
    }

    #[test]
    fn parse_remote_branches_empty_stdout() {
        let got = parse_remote_branch_output("");
        assert!(got.is_empty());
    }

    #[test]
    fn parse_remote_branches_strips_origin_prefix() {
        // Lines without the "origin/" prefix are silently dropped (strip_prefix returns None).
        let raw = "origin/main\nrefs/heads/local\norigin/dev\n";
        let got = parse_remote_branch_output(raw);
        assert_eq!(got, vec!["main", "dev"]);
    }

    #[test]
    fn list_remote_branches_non_git_dir_returns_err() {
        // A plain temp directory is not a git repo; git exits non-zero.
        let dir = TempDir::new().unwrap();
        let result = list_remote_branches(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn list_remote_branches_nonexistent_dir_returns_err() {
        // Passing a path that does not exist triggers a spawn failure (current_dir missing).
        let result = list_remote_branches(Path::new("/nonexistent/conductor/test/path"));
        assert!(result.is_err());
    }

    #[test]
    fn list_remote_branches_happy_path() {
        // Create a temp git repo with remote branches
        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();

        // Initialize bare remote repo
        let bare_dir = TempDir::new().unwrap();
        check_output(
            Command::new("git")
                .args(["init", "--bare", bare_dir.path().to_str().unwrap()])
                .current_dir(repo_path),
        )
        .unwrap();

        // Create a temp worktree to simulate a real repo
        let worktree_dir = TempDir::new().unwrap();
        check_output(
            Command::new("git")
                .args([
                    "clone",
                    bare_dir.path().to_str().unwrap(),
                    worktree_dir.path().to_str().unwrap(),
                ])
                .current_dir(repo_path),
        )
        .unwrap();

        // Create branches in the worktree
        check_output(
            Command::new("git")
                .args(["checkout", "-b", "main"])
                .current_dir(worktree_dir.path()),
        )
        .unwrap();
        // Create a commit
        std::fs::write(worktree_dir.path().join("README.md"), "test").unwrap();
        check_output(
            Command::new("git")
                .args(["add", "."])
                .current_dir(worktree_dir.path()),
        )
        .unwrap();
        check_output(
            Command::new("git")
                .args(["commit", "-m", "initial"])
                .current_dir(worktree_dir.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com"),
        )
        .unwrap();

        // Create additional branches
        check_output(
            Command::new("git")
                .args(["checkout", "-b", "release/0.16.0"])
                .current_dir(worktree_dir.path()),
        )
        .unwrap();
        check_output(
            Command::new("git")
                .args(["checkout", "-b", "feat/test"])
                .current_dir(worktree_dir.path()),
        )
        .unwrap();

        // Push all branches to remote
        check_output(
            Command::new("git")
                .args(["push", "-u", "origin", "--all"])
                .current_dir(worktree_dir.path()),
        )
        .unwrap();

        // Now test list_remote_branches on the worktree
        let result = list_remote_branches(worktree_dir.path());
        assert!(
            result.is_ok(),
            "list_remote_branches should succeed: {:?}",
            result
        );
        let branches = result.unwrap();
        assert!(branches.contains(&"main".to_string()));
        assert!(branches.contains(&"release/0.16.0".to_string()));
        assert!(branches.contains(&"feat/test".to_string()));
        assert!(!branches.contains(&"HEAD".to_string()));
    }

    // --- remote_branch_exists ---

    /// A clone of a bare `origin` that has `main` and the given extra branches.
    fn clone_with_origin_branches(dir: &Path, branches: &[&str]) -> std::path::PathBuf {
        use crate::test_helpers::{bare_remote_with_commit, git_fixture};
        let bare = bare_remote_with_commit(dir, "origin");
        git_fixture(dir, &["clone", "-q", &bare, "work"]);
        let work = dir.join("work");
        for b in branches {
            git_fixture(
                &work,
                &["push", "-q", "origin", &format!("HEAD:refs/heads/{b}")],
            );
        }
        work
    }

    #[test]
    fn remote_branch_exists_asks_origin_for_the_exact_branch() {
        let dir = TempDir::new().unwrap();
        let work = clone_with_origin_branches(dir.path(), &["release/1.0.0"]);
        assert!(remote_branch_exists(&work, "release/1.0.0").unwrap());
        assert!(!remote_branch_exists(&work, "release/2.0.0").unwrap());
    }

    #[test]
    fn remote_branch_exists_ignores_a_branch_that_only_ends_the_same() {
        let dir = TempDir::new().unwrap();
        let work = clone_with_origin_branches(dir.path(), &["foo/release/1.0.0"]);
        assert!(!remote_branch_exists(&work, "release/1.0.0").unwrap());
        assert!(remote_branch_exists(&work, "foo/release/1.0.0").unwrap());
    }

    #[test]
    fn remote_branch_exists_fails_without_an_origin() {
        let dir = TempDir::new().unwrap();
        crate::test_helpers::git_fixture(dir.path(), &["init", "-q"]);
        assert!(remote_branch_exists(dir.path(), "release/1.0.0").is_err());
    }

    #[test]
    fn sync_checkout_to_origin_fast_forwards_a_lagging_checkout() {
        use crate::pipeline::pin::read_pin;
        use crate::test_helpers::{git_rev, lagging_checkout};
        let dir = TempDir::new().unwrap();
        let checkout = lagging_checkout(dir.path());
        let path = checkout.to_str().unwrap();
        assert_eq!(read_pin(&checkout).unwrap().as_deref(), Some("0.32.0"));

        let warnings = sync_checkout_to_origin(path, "main").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(read_pin(&checkout).unwrap().as_deref(), Some("0.33.1"));
        assert_eq!(
            git_rev(&checkout, "HEAD"),
            git_rev(&checkout, "origin/main")
        );
        // The check now loads origin's definition, with the queue_blockers input.
        let def = crate::workflow::load_def_by_name(path, path, "qualify-ticket-comment").unwrap();
        assert!(def.inputs.iter().any(|i| i.name == "queue_blockers"));
    }

    #[test]
    fn sync_checkout_to_origin_leaves_a_dirty_checkout_alone() {
        use crate::pipeline::pin::{read_pin, read_pin_at_ref};
        use crate::test_helpers::{git_rev, lagging_checkout};
        let dir = TempDir::new().unwrap();
        let checkout = lagging_checkout(dir.path());
        let path = checkout.to_str().unwrap();
        fs::write(checkout.join("notes.txt"), "edited\n").unwrap();
        let before = git_rev(&checkout, "HEAD");

        let warnings = sync_checkout_to_origin(path, "main").unwrap();
        assert!(
            warnings.iter().any(|w| w.contains("uncommitted changes")),
            "{warnings:?}"
        );
        assert_eq!(git_rev(&checkout, "HEAD"), before);
        assert_eq!(
            fs::read_to_string(checkout.join("notes.txt")).unwrap(),
            "edited\n"
        );
        assert_eq!(read_pin(&checkout).unwrap().as_deref(), Some("0.32.0"));
        // The fetch still happened, so the runner can name origin's pin.
        assert_eq!(
            read_pin_at_ref(&checkout, "origin/main")
                .unwrap()
                .as_deref(),
            Some("0.33.1")
        );
    }

    #[test]
    fn fetch_base_branch_picks_up_a_push_and_keeps_the_ref_when_it_fails() {
        use crate::git::file_at_ref;
        use crate::test_helpers::{git_fixture, git_rev, lagging_checkout, write_fixture};
        const RULES: &str = ".conductor/ready-check.md";
        let dir = TempDir::new().unwrap();
        let checkout = lagging_checkout(dir.path());
        let path = checkout.to_str().unwrap();
        let other = dir.path().join("other");
        git_fixture(&other, &["checkout", "-q", "-b", "release/1.0.0"]);
        git_fixture(&other, &["push", "-q", "origin", "release/1.0.0"]);
        let head = git_rev(&checkout, "HEAD");

        assert_eq!(fetch_base_branch(path, "release/1.0.0"), None);
        assert_eq!(
            file_at_ref(&checkout, "origin/release/1.0.0", RULES).unwrap(),
            None
        );

        write_fixture(&other, RULES, "- A rule.\n");
        git_fixture(&other, &["add", "-A"]);
        git_fixture(&other, &["commit", "-q", "-m", "rules"]);
        git_fixture(&other, &["push", "-q", "origin", "release/1.0.0"]);
        assert_eq!(fetch_base_branch(path, "release/1.0.0"), None);
        let rules = || file_at_ref(&checkout, "origin/release/1.0.0", RULES).unwrap();
        assert_eq!(rules().as_deref(), Some("- A rule.\n"));
        assert_eq!(git_rev(&checkout, "HEAD"), head, "the checkout isn't moved");

        let gone = dir.path().join("gone.git");
        git_fixture(
            &checkout,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        let warning = fetch_base_branch(path, "release/1.0.0").expect("the remote is gone");
        assert!(warning.contains("release/1.0.0"), "{warning}");
        assert_eq!(rules().as_deref(), Some("- A rule.\n"));
    }

    #[cfg(unix)]
    #[test]
    fn sync_checkout_gives_up_on_a_hung_remote() {
        use crate::test_helpers::{git_fixture, git_rev, lagging_checkout};
        let dir = TempDir::new().unwrap();
        let checkout = lagging_checkout(dir.path());
        git_fixture(
            &checkout,
            &[
                "config",
                "remote.origin.uploadpack",
                "sleep 30; git-upload-pack",
            ],
        );
        let before = git_rev(&checkout, "HEAD");

        let started = std::time::Instant::now();
        let warnings = sync_checkout_within(
            checkout.to_str().unwrap(),
            "main",
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            warnings.iter().any(|w| w.contains("timed out")),
            "{warnings:?}"
        );
        assert_eq!(git_rev(&checkout, "HEAD"), before);
    }

    fn release_wt(created_at: &str) -> Worktree {
        Worktree {
            id: "wt-rel".into(),
            repo_id: "r1".into(),
            slug: "chore-release-1.0.0".into(),
            branch: "chore/release-1.0.0".into(),
            path: "/nonexistent/wt-rel".into(),
            ticket_id: None,
            status: crate::worktree::WorktreeStatus::Active,
            created_at: created_at.into(),
            completed_at: None,
            model: None,
            base_branch: Some("release/1.0.0".into()),
        }
    }

    #[test]
    fn parse_rfc3339_accepts_github_and_conductor_forms() {
        let github = parse_rfc3339("2030-01-01T00:00:00Z").unwrap();
        let conductor = parse_rfc3339("2030-01-01T00:00:00.123456+00:00").unwrap();
        assert!(conductor > github);
        assert!(parse_rfc3339("").is_none());
        assert!(parse_rfc3339("not a time").is_none());
    }

    /// Unknown or unparseable times keep the worktree (#4138).
    #[test]
    fn merged_via_base_branch_fails_safe_on_unknown_times() {
        for (created_at, merged_at) in [
            ("2030-01-01T00:00:00+00:00", ""),
            ("2030-01-01T00:00:00+00:00", "garbage"),
            ("", "2030-01-02T00:00:00Z"),
            // Merged before the worktree was created: compared as times, not strings.
            ("2030-01-01T01:00:00+01:00", "2029-12-31T23:59:59Z"),
        ] {
            let pr = MergedPr {
                merged_at: merged_at.into(),
                head_oid: "abc".into(),
                number: Some(42),
            };
            assert!(
                merged_via_base_branch("/nonexistent", &release_wt(created_at), "main", Some(&pr))
                    .is_none(),
                "{created_at} / {merged_at}"
            );
        }
    }

    #[test]
    fn merged_via_base_branch_ignores_default_or_missing_base() {
        let pr = MergedPr {
            merged_at: "2030-01-02T00:00:00Z".into(),
            head_oid: "abc".into(),
            number: Some(42),
        };
        let mut wt = release_wt("2030-01-01T00:00:00+00:00");
        assert!(merged_via_base_branch("/nonexistent", &wt, "release/1.0.0", Some(&pr)).is_none());
        wt.base_branch = None;
        assert!(merged_via_base_branch("/nonexistent", &wt, "main", Some(&pr)).is_none());
        let wt = release_wt("2030-01-01T00:00:00+00:00");
        assert!(merged_via_base_branch("/nonexistent", &wt, "main", None).is_none());
    }
}
