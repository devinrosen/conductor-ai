use super::*;
use rusqlite::{named_params, Connection};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

use super::derived_data::tests::build_folder;
use crate::config::Config;
use crate::error::ConductorError;

/// Helper: run a git command in a directory, panicking on failure.
fn git(args: &[&str], dir: &std::path::Path) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Create a bare "remote" repo and a local clone that tracks it.
/// Returns (tmp_dir, remote_path, local_path). TempDir must be kept alive.
fn setup_repo_with_remote() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = TempDir::new().unwrap();
    let remote_path = tmp.path().join("remote.git");
    let local_path = tmp.path().join("local");

    // Create bare remote with explicit main branch
    fs::create_dir_all(&remote_path).unwrap();
    git(&["init", "--bare", "-b", "main"], &remote_path);

    // Clone it
    git(
        &[
            "clone",
            &remote_path.to_string_lossy(),
            &local_path.to_string_lossy(),
        ],
        tmp.path(),
    );

    // Configure user for commits
    git(&["config", "user.email", "test@test.com"], &local_path);
    git(&["config", "user.name", "Test"], &local_path);

    // Ensure we're on the main branch (CI may not have init.defaultBranch=main)
    git(&["checkout", "-b", "main"], &local_path);

    // Create initial commit on main
    let file = local_path.join("README.md");
    fs::write(&file, "initial").unwrap();
    git(&["add", "README.md"], &local_path);
    git(&["commit", "-m", "initial"], &local_path);
    git(&["push", "-u", "origin", "main"], &local_path);

    (tmp, remote_path, local_path)
}

/// Create a second clone of the remote for simulating remote changes.
/// Returns (tmp_dir, clone_path). TempDir must be kept alive.
fn setup_second_clone(remote_path: &std::path::Path) -> (TempDir, std::path::PathBuf) {
    let tmp2 = TempDir::new().unwrap();
    let other = tmp2.path().join("other");
    git(
        &[
            "clone",
            &remote_path.to_string_lossy(),
            &other.to_string_lossy(),
        ],
        tmp2.path(),
    );
    git(&["config", "user.email", "test@test.com"], &other);
    git(&["config", "user.name", "Test"], &other);
    (tmp2, other)
}

#[test]
fn test_branch_exists() {
    let (_tmp, _, local) = setup_repo_with_remote();
    assert!(git_helpers::branch_exists(local.to_str().unwrap(), "main"));
    assert!(!git_helpers::branch_exists(
        local.to_str().unwrap(),
        "nonexistent"
    ));
}

#[test]
fn test_detect_remote_head() {
    let (_tmp, _, local) = setup_repo_with_remote();
    // Local clones don't auto-set origin/HEAD; set it explicitly (as GitHub does)
    git(&["remote", "set-head", "origin", "main"], &local);
    let detected = git_helpers::detect_remote_head(local.to_str().unwrap());
    assert_eq!(detected, Some("main".to_string()));
}

#[test]
fn test_detect_remote_head_not_set() {
    let (_tmp, _, local) = setup_repo_with_remote();
    // Without setting origin/HEAD, detection returns None
    let detected = git_helpers::detect_remote_head(local.to_str().unwrap());
    assert_eq!(detected, None);
}

#[test]
fn test_resolve_base_branch_uses_configured() {
    let (_tmp, _, local) = setup_repo_with_remote();
    let result = git_helpers::resolve_base_branch(local.to_str().unwrap(), "main");
    assert_eq!(result, "main");
}

#[test]
fn test_resolve_base_branch_falls_back_to_detection() {
    let (_tmp, _, local) = setup_repo_with_remote();
    // Pass a non-existent configured default; should detect "main" via remote HEAD
    let result = git_helpers::resolve_base_branch(local.to_str().unwrap(), "nonexistent");
    assert_eq!(result, "main");
}

#[test]
fn test_ensure_base_up_to_date_clean_fast_forward() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Simulate a new commit on remote by cloning elsewhere and pushing
    let (_tmp2, other) = setup_second_clone(&remote);
    let file = other.join("new_file.txt");
    fs::write(&file, "new content").unwrap();
    git(&["add", "new_file.txt"], &other);
    git(&["commit", "-m", "remote commit"], &other);
    git(&["push", "origin", "main"], &other);

    // Local is now behind origin/main
    let warnings =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false)
            .unwrap()
            .warnings;
    assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);

    // Verify local main now has the new file
    assert!(local.join("new_file.txt").exists());
}

#[test]
fn test_ensure_base_up_to_date_dirty_working_tree() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Make the working tree dirty by modifying a tracked file (untracked files are
    // intentionally ignored — see `check_main_health`).
    fs::write(local.join("README.md"), "modified").unwrap();

    let result = git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false);
    assert!(result.is_err());
    let err = result.expect_err("expected an error").to_string();
    assert!(
        err.contains("uncommitted changes"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_ensure_base_up_to_date_allows_untracked_files() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Untracked files don't affect `git worktree add` and must not block creation.
    fs::write(local.join("untracked.txt"), "untracked").unwrap();
    fs::create_dir_all(local.join("untracked_dir")).unwrap();
    fs::write(local.join("untracked_dir").join("file"), "x").unwrap();

    let result = git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false);
    assert!(
        result.is_ok(),
        "untracked files should not block worktree creation; got: {:?}",
        result.err()
    );
}

#[test]
fn test_ensure_base_up_to_date_diverged_branch() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Push a commit from another clone
    let (_tmp2, other) = setup_second_clone(&remote);
    fs::write(other.join("remote.txt"), "from remote").unwrap();
    git(&["add", "remote.txt"], &other);
    git(&["commit", "-m", "remote diverge"], &other);
    git(&["push", "origin", "main"], &other);

    // Make a LOCAL commit on main that diverges
    fs::write(local.join("local.txt"), "from local").unwrap();
    git(&["add", "local.txt"], &local);
    git(&["commit", "-m", "local diverge"], &local);

    // Now ensure_base_up_to_date should warn about divergence
    let update =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false).unwrap();
    let warnings = update.warnings;
    assert!(
        warnings.iter().any(|w| w.contains("diverged")),
        "expected divergence warning, got: {:?}",
        warnings
    );
    // A local base with commits not on origin is still branched from as-is.
    assert_eq!(update.start_point, "refs/heads/main");
}

#[test]
fn test_check_main_health_clean_repo() {
    let (_tmp, _, local) = setup_repo_with_remote();
    let health = git_helpers::check_main_health(local.to_str().unwrap(), "main");
    assert!(!health.is_dirty, "clean repo should not be dirty");
    assert!(health.dirty_files.is_empty());
    assert_eq!(
        health.commits_behind, 0,
        "clean repo should be 0 commits behind"
    );
}

#[test]
fn test_check_main_health_dirty_repo() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Modify a tracked file — that's real uncommitted work.
    fs::write(local.join("README.md"), "modified").unwrap();

    let health = git_helpers::check_main_health(local.to_str().unwrap(), "main");
    assert!(
        health.is_dirty,
        "repo with modified tracked file should be dirty"
    );
    // An unstaged change is ` M README.md`; only the path is reported.
    assert_eq!(health.dirty_files, vec!["README.md".to_string()]);
}

#[test]
fn test_check_main_health_untracked_files_not_dirty() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Untracked files and directories don't affect `git worktree add`. Flagging them
    // as dirty produces false positives that block ticket starts (e.g. test-helper
    // submodule directories that exist locally but aren't committed).
    fs::write(local.join("untracked.txt"), "untracked").unwrap();
    fs::create_dir_all(local.join("untracked_dir")).unwrap();
    fs::write(local.join("untracked_dir").join("file"), "x").unwrap();

    let health = git_helpers::check_main_health(local.to_str().unwrap(), "main");
    assert!(
        !health.is_dirty,
        "untracked files must not be reported as dirty; got dirty_files: {:?}",
        health.dirty_files
    );
}

#[test]
fn test_check_main_health_no_remote_ref_commits_behind_zero() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Remove the remote so origin/<branch> ref doesn't exist — commits_behind must be 0.
    git(&["remote", "remove", "origin"], &local);

    let health = git_helpers::check_main_health(local.to_str().unwrap(), "main");
    assert_eq!(
        health.commits_behind, 0,
        "commits_behind should be 0 when remote tracking ref is absent"
    );
}

#[test]
fn test_check_main_health_commits_behind_positive() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Clone the remote to a second directory, commit a new file, and push
    let (_tmp2, other) = setup_second_clone(&remote);
    fs::write(other.join("behind.txt"), "behind").unwrap();
    git(&["add", "behind.txt"], &other);
    git(&["commit", "-m", "remote-only commit"], &other);
    git(&["push", "origin", "main"], &other);

    // Fetch in local so origin/main tracking ref is updated, but do NOT merge
    git(&["fetch", "origin"], &local);

    let health = git_helpers::check_main_health(local.to_str().unwrap(), "main");
    assert_eq!(
        health.commits_behind, 1,
        "local should be 1 commit behind origin/main after remote push + fetch"
    );
}

#[test]
fn test_ensure_base_up_to_date_force_dirty_skips_check() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Make the working tree dirty via a tracked-file modification.
    fs::write(local.join("README.md"), "modified").unwrap();

    // With force_dirty=true, the dirty check is skipped — should succeed
    let result = git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", true, false);
    assert!(
        result.is_ok(),
        "force_dirty=true should skip dirty check; got: {:?}",
        result.err()
    );
}

fn head_sha(dir: &std::path::Path) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn test_ensure_base_up_to_date_force_dirty_leaves_checkout_untouched() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let (_tmp2, other) = setup_second_clone(&remote);
    fs::write(other.join("new_file.txt"), "new content").unwrap();
    git(&["add", "new_file.txt"], &other);
    git(&["commit", "-m", "remote commit"], &other);
    git(&["push", "origin", "main"], &other);

    fs::write(local.join("README.md"), "modified").unwrap();
    let head_before = head_sha(&local);

    let update =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", true, false).unwrap();

    assert_eq!(update.start_point, "refs/remotes/origin/main");
    assert!(
        update.warnings.iter().any(|w| w.contains("not updated")),
        "expected not-updated warning, got: {:?}",
        update.warnings
    );
    assert_eq!(head_sha(&local), head_before);
    assert_eq!(
        fs::read_to_string(local.join("README.md")).unwrap(),
        "modified"
    );
    assert!(!local.join("new_file.txt").exists());
}

#[test]
fn test_ensure_base_up_to_date_force_clean_still_fast_forwards() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let (_tmp2, other) = setup_second_clone(&remote);
    fs::write(other.join("new_file.txt"), "new content").unwrap();
    git(&["add", "new_file.txt"], &other);
    git(&["commit", "-m", "remote commit"], &other);
    git(&["push", "origin", "main"], &other);

    let update =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", true, false).unwrap();

    assert_eq!(update.start_point, "refs/heads/main");
    assert!(update.warnings.is_empty(), "{:?}", update.warnings);
    assert!(local.join("new_file.txt").exists());
}

#[test]
fn test_ensure_base_up_to_date_skips_status_when_pre_verified_clean() {
    let (_tmp, _, local) = setup_repo_with_remote();

    // Make the working tree dirty via a tracked-file modification — would normally
    // cause an error.
    fs::write(local.join("README.md"), "modified").unwrap();

    // With pre_verified_clean=true, the git status check is skipped
    // (the fetch may fail too since there's no network, but that's a soft warning)
    let result = git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, true);
    assert!(
        result.is_ok(),
        "pre_verified_clean=true should skip dirty check; got: {:?}",
        result.err()
    );
}

#[test]
fn test_ensure_base_up_to_date_detached_head() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Push a second commit from another clone so there's something to ff
    let tmp2 = TempDir::new().unwrap();
    let other = tmp2.path().join("other");
    git(
        &["clone", &remote.to_string_lossy(), &other.to_string_lossy()],
        tmp2.path(),
    );
    git(&["config", "user.email", "test@test.com"], &other);
    git(&["config", "user.name", "Test"], &other);
    fs::write(other.join("extra.txt"), "extra").unwrap();
    git(&["add", "extra.txt"], &other);
    git(&["commit", "-m", "extra commit"], &other);
    git(&["push", "origin", "main"], &other);

    // Detach HEAD in local
    git(&["checkout", "--detach", "HEAD"], &local);

    let warnings =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false)
            .unwrap()
            .warnings;
    // Should succeed (fast-forward refs/heads/main) with no warnings
    assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);

    // Verify refs/heads/main was updated to include the remote commit
    // (the working tree stays on detached HEAD — we only update the ref)
    let log = std::process::Command::new("git")
        .current_dir(&local)
        .args(["log", "--oneline", "refs/heads/main"])
        .output()
        .unwrap();
    let log_str = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_str.contains("extra commit"),
        "refs/heads/main should contain the fast-forwarded commit"
    );
}

#[test]
fn test_worktree_status_is_done() {
    assert!(!WorktreeStatus::Active.is_done());
    assert!(WorktreeStatus::Merged.is_done());
    assert!(WorktreeStatus::Abandoned.is_done());
}

#[test]
fn test_worktree_status_as_str() {
    assert_eq!(WorktreeStatus::Active.as_str(), "active");
    assert_eq!(WorktreeStatus::Merged.as_str(), "merged");
    assert_eq!(WorktreeStatus::Abandoned.as_str(), "abandoned");
}

#[test]
fn test_worktree_status_display() {
    assert_eq!(WorktreeStatus::Active.to_string(), "active");
    assert_eq!(WorktreeStatus::Merged.to_string(), "merged");
    assert_eq!(WorktreeStatus::Abandoned.to_string(), "abandoned");
}

#[test]
fn test_worktree_status_from_str_valid() {
    assert_eq!(
        "active".parse::<WorktreeStatus>().unwrap(),
        WorktreeStatus::Active
    );
    assert_eq!(
        "merged".parse::<WorktreeStatus>().unwrap(),
        WorktreeStatus::Merged
    );
    assert_eq!(
        "abandoned".parse::<WorktreeStatus>().unwrap(),
        WorktreeStatus::Abandoned
    );
}

#[test]
fn test_worktree_status_from_str_invalid() {
    let err = "unknown_value".parse::<WorktreeStatus>().unwrap_err();
    assert_eq!(err, "unknown WorktreeStatus: unknown_value");
}

#[test]
fn test_update_status_to_merged_sets_completed_at() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    mgr.update_status("wt1", WorktreeStatus::Merged).unwrap();

    let wt = mgr.get_by_id("wt1").unwrap();
    assert_eq!(wt.status, WorktreeStatus::Merged);
    assert!(wt.completed_at.is_some());
}

#[test]
fn test_update_status_to_abandoned_sets_completed_at() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    mgr.update_status("wt1", WorktreeStatus::Abandoned).unwrap();

    let wt = mgr.get_by_id("wt1").unwrap();
    assert_eq!(wt.status, WorktreeStatus::Abandoned);
    assert!(wt.completed_at.is_some());
}

// ---- get_by_slug_or_branch tests ----

fn insert_test_worktree(conn: &Connection, id: &str, repo_id: &str, slug: &str, branch: &str) {
    insert_worktree_row(conn, id, repo_id, slug, branch, "/tmp/ws");
}

fn insert_worktree_row(
    conn: &Connection,
    id: &str,
    repo_id: &str,
    slug: &str,
    branch: &str,
    path: &str,
) {
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES (:id, :repo_id, :slug, :branch, :path, 'active', '2024-01-01T00:00:00Z')",
        named_params! { ":id": id, ":repo_id": repo_id, ":slug": slug, ":branch": branch, ":path": path },
    )
    .unwrap();
}

#[test]
fn test_get_by_slug_or_branch_slug_match() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_test_worktree(
        &conn,
        "wt1",
        "r1",
        "feat-123-my-feature",
        "feat/123-my-feature",
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let wt = mgr
        .get_by_slug_or_branch("r1", "feat-123-my-feature")
        .unwrap();
    assert_eq!(wt.id, "wt1");
}

#[test]
fn test_get_by_slug_or_branch_branch_match() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_test_worktree(
        &conn,
        "wt1",
        "r1",
        "feat-123-my-feature",
        "feat/123-my-feature",
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let wt = mgr
        .get_by_slug_or_branch("r1", "feat/123-my-feature")
        .unwrap();
    assert_eq!(wt.id, "wt1");
}

fn insert_wt_at(conn: &Connection, id: &str, repo_id: &str, slug: &str, path: &str) {
    insert_worktree_row(conn, id, repo_id, slug, &format!("b/{slug}"), path);
}

#[test]
fn test_get_by_slug_or_branch_unknown_name() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_test_worktree(
        &conn,
        "wt1",
        "r1",
        "feat-123-my-feature",
        "feat/123-my-feature",
    );
    insert_test_worktree(&conn, "wt2", "r1", "fix-456-other", "fix/456-other");
    insert_test_worktree(&conn, "wt3", "r1", "chore-zzz", "chore/zzz");

    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr
        .get_by_slug_or_branch("r1", "feat-123-my-featur")
        .unwrap_err()
        .to_string();
    assert!(err.contains("feat-123-my-featur"), "error: {err}");
    assert!(err.contains("test-repo"), "error: {err}");
    assert!(err.contains("pass a worktree slug"), "error: {err}");
    assert!(err.contains("conductor worktree list"), "error: {err}");
    assert!(err.contains("e.g. feat-123-my-feature"), "error: {err}");
}

#[test]
fn test_get_by_slug_or_branch_path_and_trailing_slash() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let dir = TempDir::new().unwrap();
    let wt_path = dir.path().join("feat-a");
    fs::create_dir_all(&wt_path).unwrap();
    let path = wt_path.to_string_lossy().into_owned();
    insert_wt_at(&conn, "wt1", "r1", "feat-a", &path);

    let mgr = WorktreeManager::new(&conn, &config);
    assert_eq!(mgr.get_by_slug_or_branch("r1", &path).unwrap().id, "wt1");
    assert_eq!(
        mgr.get_by_slug_or_branch("r1", &format!("{path}/"))
            .unwrap()
            .id,
        "wt1"
    );
    assert_eq!(mgr.get_by_slug_or_branch("r1", "feat-a").unwrap().id, "wt1");
}

#[test]
fn test_get_by_slug_or_branch_canonicalized_path() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let dir = TempDir::new().unwrap();
    let real = dir.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    insert_wt_at(&conn, "wt1", "r1", "feat-a", &real.to_string_lossy());

    let mgr = WorktreeManager::new(&conn, &config);
    let wt = mgr
        .get_by_slug_or_branch("r1", &link.to_string_lossy())
        .unwrap();
    assert_eq!(wt.id, "wt1");
}

#[test]
fn test_get_by_slug_or_branch_unknown_path_suggests_last_component() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_wt_at(&conn, "wt1", "r1", "feat-123-my-feature", "/x/ws/r1/a");
    insert_wt_at(&conn, "wt2", "r1", "fix-456-other", "/x/ws/r1/b");

    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr
        .get_by_slug_or_branch("r1", "/x/ws/r1/feat-123-my-featur/")
        .unwrap_err()
        .to_string();
    assert!(err.contains("e.g. feat-123-my-feature"), "error: {err}");
}

#[test]
fn test_get_by_slug_or_branch_path_in_other_repo() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    crate::test_helpers::insert_test_repo(&conn, "r2", "other-repo", "/tmp/other");
    insert_wt_at(&conn, "wt9", "r2", "feat-z", "/x/ws/other-repo/feat-z");

    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr
        .get_by_slug_or_branch("r1", "/x/ws/other-repo/feat-z")
        .unwrap_err()
        .to_string();
    assert!(err.contains("other-repo"), "error: {err}");
    assert!(err.contains("feat-z"), "error: {err}");
}

#[test]
fn test_closest_slugs_order_and_cap() {
    use super::manager::closest_slugs;
    let slugs = ["zzz", "feat-abc", "feat-abd-long", "feat-abx", "other"];
    let got = closest_slugs("feat-abc", &slugs, 3);
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], "feat-abc");
    assert!(closest_slugs("x", &[], 3).is_empty());
}

#[test]
fn test_closest_slugs_ranking_tiers_ties_and_edges() {
    use super::manager::closest_slugs;
    // Substring (tier 1) outranks a closer-by-edit-distance non-substring.
    let got = closest_slugs("feat-login", &["feat-logan", "feat-login-page"], 2);
    assert_eq!(got, vec!["feat-login-page", "feat-logan"]);
    // A slug contained in the needle is also a substring match.
    let got = closest_slugs(
        "feat-login-page-x",
        &["zzzzzzzzzzzzzzzzzz", "feat-login"],
        2,
    );
    assert_eq!(got[0], "feat-login");
    // Ties keep input order.
    assert_eq!(
        closest_slugs("abc", &["abd", "abe", "abf"], 3),
        vec!["abd", "abe", "abf"]
    );
    // Fewer candidates than n.
    assert_eq!(closest_slugs("a", &["only"], 3), vec!["only"]);
    // An empty needle is never a substring match: pure edit distance.
    assert_eq!(
        closest_slugs("", &["long-slug", "ab"], 2),
        vec!["ab", "long-slug"]
    );
    // Exact match is case-insensitive.
    assert_eq!(
        closest_slugs("FEAT-A", &["zzz", "feat-a"], 1),
        vec!["feat-a"]
    );
}

#[test]
fn test_get_by_slug_or_branch_relative_and_tilde_paths() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let dir = TempDir::new().unwrap();
    let wt_path = dir.path().join("feat-a");
    fs::create_dir_all(&wt_path).unwrap();
    insert_wt_at(&conn, "wt1", "r1", "feat-a", &wt_path.to_string_lossy());
    let mgr = WorktreeManager::new(&conn, &config);

    // `~/...` expands against HOME; `./x` resolves against the cwd.
    // Both mutate process state, so they are exercised in one test.
    let old_home = std::env::var_os("HOME");
    let old_cwd = std::env::current_dir().unwrap();
    std::env::set_var("HOME", dir.path());
    let tilde = mgr.get_by_slug_or_branch("r1", "~/feat-a").map(|w| w.id);
    std::env::set_current_dir(dir.path()).unwrap();
    let relative = mgr.get_by_slug_or_branch("r1", "./feat-a").map(|w| w.id);
    std::env::set_current_dir(old_cwd).unwrap();
    match old_home {
        Some(h) => std::env::set_var("HOME", h),
        None => std::env::remove_var("HOME"),
    }
    assert_eq!(tilde.unwrap(), "wt1");
    assert_eq!(relative.unwrap(), "wt1");
}

#[test]
fn test_get_by_slug_or_branch_unmatched_path_falls_through_to_not_found() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_wt_at(&conn, "wt1", "r1", "feat-a", "/x/ws/r1/a");
    let mgr = WorktreeManager::new(&conn, &config);

    // A name containing `/` is tried as a path, then reports not-found.
    let err = mgr
        .get_by_slug_or_branch("r1", "no/such-thing")
        .unwrap_err()
        .to_string();
    assert!(err.contains("no/such-thing"), "error: {err}");
    assert!(err.contains("pass a worktree slug"), "error: {err}");
    let err = mgr
        .get_by_slug_or_branch("r1", "./missing")
        .unwrap_err()
        .to_string();
    assert!(err.contains("./missing"), "error: {err}");
}

#[test]
fn test_get_by_slug_or_branch_empty_repo() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // Use a repo ID that has no worktrees seeded in the test DB.
    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr
        .get_by_slug_or_branch("repo-with-no-worktrees", "anything")
        .unwrap_err()
        .to_string();
    assert!(err.contains("anything"), "error: {err}");
    // No example slugs when repo has no worktrees
    assert!(!err.contains("e.g."), "error: {err}");
}

#[test]
fn test_update_status_to_active_clears_completed_at() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at, completed_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'merged', '2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    mgr.update_status("wt1", WorktreeStatus::Active).unwrap();

    let wt = mgr.get_by_id("wt1").unwrap();
    assert_eq!(wt.status, WorktreeStatus::Active);
    assert!(wt.completed_at.is_none());
}

#[test]
fn test_remove_git_artifacts_success() {
    let (_tmp, _, local) = setup_repo_with_remote();
    let local_str = local.to_str().unwrap();

    // Create a branch and a worktree for it
    let wt_path = local.parent().unwrap().join("feat-test-wt");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "-b",
            "feat/test-wt",
        ],
        &local,
    );

    assert!(wt_path.exists());
    assert!(git_helpers::branch_exists(local_str, "feat/test-wt"));

    // remove_git_artifacts should cleanly remove both
    git_helpers::remove_git_artifacts(local_str, wt_path.to_str().unwrap(), "feat/test-wt", None);

    assert!(!wt_path.exists());
    assert!(!git_helpers::branch_exists(local_str, "feat/test-wt"));
}

#[test]
fn test_remove_git_artifacts_nonexistent_does_not_panic() {
    let (_tmp, _, local) = setup_repo_with_remote();
    let local_str = local.to_str().unwrap();

    // Both the worktree path and branch are nonexistent; must not panic
    git_helpers::remove_git_artifacts(
        local_str,
        "/nonexistent/path/wt",
        "feat/no-such-branch",
        None,
    );
}

#[test]
#[tracing_test::traced_test]
fn test_remove_git_artifacts_no_warn_when_already_gone() {
    let (_tmp, _, local) = setup_repo_with_remote();
    let local_str = local.to_str().unwrap();

    // Both path and branch are nonexistent — should be silently skipped, no WARN
    git_helpers::remove_git_artifacts(
        local_str,
        "/nonexistent/path/wt",
        "feat/no-such-branch",
        None,
    );

    assert!(!logs_contain("git worktree remove failed"));
    assert!(!logs_contain("git branch -D failed"));
}

#[test]
fn test_reap_stale_worktrees_backfills_completed_at() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // Insert a merged worktree with no completed_at and a nonexistent path
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt-stale', 'r1', 'feat-stale', 'feat/stale', '/nonexistent/stale-wt', 'merged', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let reaped = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(reaped, 1);

    // completed_at should now be set
    let completed_at: Option<String> = conn
        .query_row(
            "SELECT completed_at FROM worktrees WHERE id = 'wt-stale'",
            [],
            |row| row.get("completed_at"),
        )
        .unwrap();
    assert!(completed_at.is_some());
}

#[test]
fn test_reap_stale_worktrees_skips_active() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // w1 from setup_db is active — should not be reaped
    let mgr = WorktreeManager::new(&conn, &config);
    let reaped = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(reaped, 0);
}

#[test]
fn test_reap_stale_worktrees_skips_already_completed() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // Insert a merged worktree that already has completed_at and nonexistent path
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at, completed_at) \
         VALUES ('wt-done', 'r1', 'feat-done', 'feat/done', '/nonexistent/done-wt', 'merged', '2024-01-01T00:00:00Z', '2024-02-01T00:00:00Z')",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let reaped = mgr.reap_stale_worktrees().unwrap();
    // Path doesn't exist and completed_at is already set → not reaped
    assert_eq!(reaped, 0);
}

#[test]
fn test_reap_stale_worktrees_removes_existing_path() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (_tmp, _, local) = setup_repo_with_remote();
    let local_str = local.to_str().unwrap();

    // Update repo to use real local path
    conn.execute(
        "UPDATE repos SET local_path = :local_path WHERE id = 'r1'",
        named_params! { ":local_path": local_str },
    )
    .unwrap();

    // Create a real worktree
    let wt_path = local.parent().unwrap().join("stale-wt");
    git(&["branch", "feat/stale-wt"], &local);
    git(
        &[
            "worktree",
            "add",
            &wt_path.to_string_lossy(),
            "feat/stale-wt",
        ],
        &local,
    );
    assert!(wt_path.exists());

    // Insert as merged with no completed_at
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt-real', 'r1', 'feat-stale-wt', 'feat/stale-wt', :wt_path, 'merged', '2024-01-01T00:00:00Z')",
        named_params! { ":wt_path": wt_path.to_str().unwrap() },
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let reaped = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(reaped, 1);

    // Worktree directory should be removed
    assert!(!wt_path.exists());

    // completed_at should be backfilled
    let completed_at: Option<String> = conn
        .query_row(
            "SELECT completed_at FROM worktrees WHERE id = 'wt-real'",
            [],
            |row| row.get("completed_at"),
        )
        .unwrap();
    assert!(completed_at.is_some());
}

#[test]
fn test_create_auto_clones_missing_local_path() {
    let (tmp, remote, _local) = setup_repo_with_remote();

    // Point local_path to a directory that does not yet exist
    let missing_local = tmp.path().join("not-yet-cloned");

    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();

    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    let _repo = repo_mgr
        .register(
            "myrepo",
            missing_local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.create("myrepo", "feat-auto-clone", Default::default());
    assert!(
        result.is_ok(),
        "expected Ok, got: {:?}",
        result.unwrap_err()
    );

    // The local repo should now exist on disk (cloned)
    assert!(missing_local.exists(), "local_path should have been cloned");

    // The worktree directory should also exist
    let (wt, _) = result.unwrap();
    assert!(
        Path::new(&wt.path).exists(),
        "worktree path should exist: {}",
        wt.path
    );
}

#[test]
fn test_create_clone_fails_with_bad_remote() {
    let tmp = TempDir::new().unwrap();
    let missing_local = tmp.path().join("not-yet-cloned");

    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();

    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "badrepo",
            missing_local.to_str().unwrap(),
            "file:///this/does/not/exist/at/all",
            Some(tmp.path().join("workspaces/badrepo").to_str().unwrap()),
        )
        .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.create("badrepo", "feat-should-fail", Default::default());
    assert!(result.is_err(), "expected Err for bad remote");
    match result.unwrap_err() {
        ConductorError::Git(_) => {}
        other => panic!("expected ConductorError::Git, got: {other:?}"),
    }
}

#[test]
fn test_reap_stale_worktrees_handles_abandoned() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt-aband', 'r1', 'feat-aband', 'feat/aband', '/nonexistent/aband-wt', 'abandoned', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let reaped = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(reaped, 1);

    let completed_at: Option<String> = conn
        .query_row(
            "SELECT completed_at FROM worktrees WHERE id = 'wt-aband'",
            [],
            |row| row.get("completed_at"),
        )
        .unwrap();
    assert!(completed_at.is_some());
}

#[test]
fn test_reap_stale_worktrees_removes_deregistered_path() {
    // Simulate a git-deregistered worktree: the directory exists on disk but
    // git no longer tracks it (git worktree prune was run externally).
    // reap_stale_worktrees() must delete the directory and not loop forever.
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    let tmp = TempDir::new().unwrap();
    let deregistered_path = tmp.path().join("deregistered-wt");
    fs::create_dir_all(&deregistered_path).unwrap();
    assert!(deregistered_path.exists());

    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt-dereg', 'r1', 'feat-dereg', 'feat/dereg', :wt_path, 'merged', '2024-01-01T00:00:00Z')",
        named_params! { ":wt_path": deregistered_path.to_str().unwrap() },
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);

    // First call: directory should be removed and completed_at backfilled
    let reaped = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(reaped, 1);
    assert!(
        !deregistered_path.exists(),
        "directory should have been removed by fs fallback"
    );

    let completed_at: Option<String> = conn
        .query_row(
            "SELECT completed_at FROM worktrees WHERE id = 'wt-dereg'",
            [],
            |row| row.get("completed_at"),
        )
        .unwrap();
    assert!(completed_at.is_some());

    // Second call: nothing left to reap — confirms the loop is broken
    let reaped2 = mgr.reap_stale_worktrees().unwrap();
    assert_eq!(
        reaped2, 0,
        "should not loop: nothing to reap on second call"
    );
}

// ── Xcode build folders (#4333) ─────────────────────────────────────────────

/// A repo with the worktree `<tmp>/workspaces/app/feat-1`, a scratch DerivedData folder, and in
/// it the build folder of the worktree's project.
struct XcodeWorktree {
    _tmp: TempDir,
    local: std::path::PathBuf,
    workspaces: std::path::PathBuf,
    wt_path: std::path::PathBuf,
    derived_data: std::path::PathBuf,
    build: std::path::PathBuf,
}

fn setup_xcode_worktree() -> XcodeWorktree {
    let (tmp, _, local) = setup_repo_with_remote();
    let workspaces = tmp.path().join("workspaces");
    let wt_path = workspaces.join("app/feat-1");
    fs::create_dir_all(workspaces.join("app")).unwrap();
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "-b",
            "feat/one",
        ],
        &local,
    );
    let derived_data = tmp.path().join("DerivedData");
    let build = build_folder(&derived_data, "App-aaa", &wt_path.join("App.xcodeproj"));
    XcodeWorktree {
        _tmp: tmp,
        local,
        workspaces,
        wt_path,
        derived_data,
        build,
    }
}

#[test]
fn test_remove_worktree_dir_removes_its_xcode_build_folders() {
    let x = setup_xcode_worktree();
    let sibling = build_folder(
        &x.derived_data,
        "App-bbb",
        &x.workspaces.join("app/feat-10/App.xcodeproj"),
    );

    git_helpers::remove_worktree_dir(
        x.local.to_str().unwrap(),
        x.wt_path.to_str().unwrap(),
        Some(&x.derived_data),
    );

    assert!(!x.wt_path.exists());
    assert!(!x.build.exists());
    assert!(sibling.exists());
}

#[cfg(unix)]
#[test]
fn test_remove_worktree_dir_keeps_build_folders_while_the_worktree_is_there() {
    use std::os::unix::fs::PermissionsExt;

    let x = setup_xcode_worktree();
    // Without write permission on its parent, the worktree's folder can't be removed.
    let parent = x.wt_path.parent().unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();

    git_helpers::remove_worktree_dir(
        x.local.to_str().unwrap(),
        x.wt_path.to_str().unwrap(),
        Some(&x.derived_data),
    );

    // Before any assertion, so that the temp folder can always be cleaned up.
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(x.wt_path.exists(), "the removal should have failed");
    assert!(x.build.exists());
}

#[test]
fn test_reap_stale_worktrees_removes_leftover_xcode_build_folders() {
    let conn = crate::test_helpers::setup_db();
    let tmp = TempDir::new().unwrap();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().join("workspaces");
    fs::create_dir_all(&config.general.workspace_root).unwrap();
    let derived_data = tmp.path().join("DerivedData");
    let leftover = build_folder(
        &derived_data,
        "App-aaa",
        &config
            .general
            .workspace_root
            .join("app/feat-old/App.xcodeproj"),
    );
    // Its project is gone too, but it was never conductor's.
    let outside = build_folder(
        &derived_data,
        "App-bbb",
        &tmp.path().join("code/app/App.xcodeproj"),
    );

    let reaped = WorktreeManager::new(&conn, &config)
        .with_derived_data(&derived_data)
        .reap_stale_worktrees()
        .unwrap();

    assert_eq!(reaped, 0, "build folders don't count as worktrees");
    assert!(!leftover.exists());
    assert!(outside.exists());
}

#[test]
fn test_worktree_manager_has_no_derived_data_folder_in_tests() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    assert_eq!(WorktreeManager::new(&conn, &config).derived_data(), None);
}

// ── parse_pr_view_output tests ────────────────────────────────────────────

#[test]
fn test_parse_pr_view_output_same_repo() {
    let raw = "feat/my-feature|main|owner/repo|false";
    let (head, base, head_repo, is_fork) = git_helpers::parse_pr_view_output(raw).unwrap();
    assert_eq!(head, "feat/my-feature");
    assert_eq!(base, "main");
    assert_eq!(head_repo, "owner/repo");
    assert!(!is_fork);
}

#[test]
fn test_parse_pr_view_output_fork() {
    let raw = "feat/my-feature|main|fork-user/repo|true";
    let (head, base, head_repo, is_fork) = git_helpers::parse_pr_view_output(raw).unwrap();
    assert_eq!(head, "feat/my-feature");
    assert_eq!(base, "main");
    assert_eq!(head_repo, "fork-user/repo");
    assert!(is_fork);
}

#[test]
fn test_parse_pr_view_output_non_default_base() {
    // PR targeting a release branch rather than the repo default
    let raw = "feat/my-feature|release/v2|owner/repo|false";
    let (head, base, _head_repo, is_fork) = git_helpers::parse_pr_view_output(raw).unwrap();
    assert_eq!(head, "feat/my-feature");
    assert_eq!(base, "release/v2");
    assert!(!is_fork);
}

#[test]
fn test_parse_pr_view_output_fork_headrepository_owner_null() {
    // Regression test for #1597: when headRepository.owner is null (some fork
    // PRs), the old jq expression `.headRepository.owner.login + "/" + .headRepository.name`
    // produced "/repo" (empty owner before the slash).  The fix uses
    // `.headRepositoryOwner.login` which is always populated for fork PRs.
    //
    // This test confirms that the broken output "/repo" (what the old jq would
    // emit) yields an empty fork_owner string, which validate_remote_name then
    // rejects with "fork owner name is empty".  A regression back to
    // .headRepository.owner.login would produce this broken output in production
    // and the downstream path would surface this specific error rather than
    // silently building a remote URL with an empty owner.
    let broken_output = "feat/my-feature|main|/repo|true";
    let (_head, _base, head_repo, is_fork) =
        git_helpers::parse_pr_view_output(broken_output).unwrap();
    assert_eq!(head_repo, "/repo");
    assert!(is_fork);

    // Replicate what fetch_pr_branch does to extract the fork owner.
    let fork_owner = head_repo.split('/').next().unwrap_or(&head_repo);
    assert_eq!(
        fork_owner, "",
        "broken jq output yields an empty fork owner"
    );

    let err = git_helpers::validate_remote_name(fork_owner).unwrap_err();
    assert!(
        err.to_string().contains("fork owner name is empty"),
        "expected 'fork owner name is empty', got: {err}"
    );
}

#[test]
fn test_parse_pr_view_output_bad_format() {
    let raw = "incomplete|data";
    let result = git_helpers::parse_pr_view_output(raw);
    let err = result.unwrap_err();
    assert!(
        matches!(&err, crate::error::ConductorError::GhCli(_)),
        "expected GhCli variant, got: {err:?}"
    );
    assert!(err.to_string().contains("unexpected gh pr view output"));
}

#[test]
fn test_parse_pr_view_output_empty() {
    let result = git_helpers::parse_pr_view_output("");
    assert!(result.is_err());
}

#[test]
fn test_fetch_pr_branch_fails_without_github_remote() {
    // A local-only repo has no GitHub remote, so gh pr view will fail.
    // This exercises the error path of fetch_pr_branch.
    let (_tmp, _, local) = setup_repo_with_remote();
    let result = git_helpers::fetch_pr_branch(local.to_str().unwrap(), 999);
    let err = result.unwrap_err();
    assert!(
        matches!(err, ConductorError::GhCli(_)),
        "expected GhCli error, got: {err:?}"
    );
}

#[test]
fn test_create_from_pr_propagates_fetch_error() {
    // Verify that create() with from_pr = Some(n) takes the from_pr branch,
    // calls fetch_pr_branch, and propagates the error when gh is unavailable.
    let (_tmp, _, local) = setup_repo_with_remote();
    let local_str = local.to_str().unwrap().to_string();

    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // Point the test repo at the real local path so clone check passes
    conn.execute(
        "UPDATE repos SET local_path = :local_path, workspace_dir = :workspace_dir WHERE id = 'r1'",
        named_params! { ":local_path": local_str, ":workspace_dir": local.parent().unwrap().join("ws").to_str().unwrap() },
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.create(
        "test-repo",
        "from-pr-test",
        WorktreeCreateOptions {
            from_pr: Some(42),
            ..Default::default()
        },
    );
    // fetch_pr_branch will fail because the local repo has no GitHub remote
    let err = result.unwrap_err();
    assert!(
        matches!(err, ConductorError::GhCli(_)),
        "expected GhCli error, got: {err:?}"
    );
}

#[test]
fn test_find_by_cwd_no_match() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.find_by_cwd(Path::new("/tmp/other/path")).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_find_by_cwd_exact_match() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.find_by_cwd(Path::new("/tmp/ws/feat-a")).unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().id, "wt1");
}

#[test]
fn test_find_by_cwd_subdirectory_match() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr
        .find_by_cwd(Path::new("/tmp/ws/feat-a/src/lib"))
        .unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().id, "wt1");
}

#[cfg(unix)]
#[test]
fn test_find_by_cwd_matches_through_a_symlink() {
    let real = tempfile::tempdir().unwrap();
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().join("link");
    std::os::unix::fs::symlink(real.path(), &link).unwrap();
    std::fs::create_dir_all(real.path().join("src")).unwrap();

    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // Registered under the symlink path; cwd is given as the real (canonical) path.
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', ?1, 'active', '2024-01-01T00:00:00Z')",
        [link.to_str().unwrap()],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.find_by_cwd(&real.path().join("src")).unwrap();
    assert_eq!(result.map(|w| w.id).as_deref(), Some("wt1"));
}

#[test]
fn test_find_by_cwd_longest_prefix_wins() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // wt1 is a prefix of wt2's path — wt2 should win when cwd is inside wt2
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt2', 'r1', 'feat-b', 'feat/b', '/tmp/ws/feat-a/nested', 'active', '2024-01-02T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    // cwd is inside the nested worktree — should return wt2, not wt1
    let result = mgr
        .find_by_cwd(Path::new("/tmp/ws/feat-a/nested/src"))
        .unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().id, "wt2");
}

#[test]
fn test_worktree_columns_w_derivation() {
    // Every column in WORKTREE_COLUMNS must appear in WORKTREE_COLUMNS_W
    // with the "w." prefix, in the same order, with no extra whitespace.
    let expected: String = WORKTREE_COLUMNS
        .split(',')
        .map(|col| format!("w.{}", col.trim()))
        .collect::<Vec<_>>()
        .join(", ");

    assert_eq!(*WORKTREE_COLUMNS_W, expected);
}

#[test]
fn test_get_by_ids_empty_returns_empty_vec() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);
    // Empty slice must not produce an `IN ()` SQL syntax error
    let result = mgr.get_by_ids(&[]).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_get_by_ids_returns_matching_worktrees() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-a', 'feat/a', '/tmp/ws/feat-a', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt2', 'r1', 'feat-b', 'feat/b', '/tmp/ws/feat-b', 'active', '2024-01-02T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt3', 'r1', 'feat-c', 'feat/c', '/tmp/ws/feat-c', 'active', '2024-01-03T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);

    // Fetch two of the three; the third must not appear
    let mut result = mgr.get_by_ids(&["wt1", "wt2"]).unwrap();
    result.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].id, "wt1");
    assert_eq!(result[1].id, "wt2");

    // Nonexistent ID returns nothing extra
    let result = mgr.get_by_ids(&["nonexistent"]).unwrap();
    assert!(result.is_empty());
}

// -----------------------------------------------------------------------
// Worktree::belongs_to_feature() tests
// -----------------------------------------------------------------------

fn make_worktree_with_base(repo_id: &str, base_branch: Option<&str>) -> Worktree {
    Worktree {
        id: "wt-test".into(),
        repo_id: repo_id.into(),
        slug: "test-wt".into(),
        branch: "feat/child".into(),
        path: "/tmp/test".into(),
        ticket_id: None,
        status: WorktreeStatus::Active,
        created_at: "2026-01-01T00:00:00Z".into(),
        completed_at: None,
        model: None,
        base_branch: base_branch.map(String::from),
    }
}

#[test]
fn belongs_to_feature_matching_repo_and_branch() {
    let wt = make_worktree_with_base("repo1", Some("feat/parent"));
    assert!(wt.belongs_to_feature("repo1", "feat/parent"));
}

#[test]
fn belongs_to_feature_mismatched_repo() {
    let wt = make_worktree_with_base("repo1", Some("feat/parent"));
    assert!(!wt.belongs_to_feature("repo2", "feat/parent"));
}

#[test]
fn belongs_to_feature_mismatched_branch() {
    let wt = make_worktree_with_base("repo1", Some("feat/parent"));
    assert!(!wt.belongs_to_feature("repo1", "feat/other"));
}

#[test]
fn belongs_to_feature_none_base_branch() {
    let wt = make_worktree_with_base("repo1", None);
    assert!(!wt.belongs_to_feature("repo1", "feat/parent"));
}

#[test]
fn test_set_base_branch() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    // Initially base_branch should be NULL
    let wt: Option<String> = conn
        .query_row(
            "SELECT base_branch FROM worktrees WHERE slug = 'feat-test'",
            [],
            |row| row.get("base_branch"),
        )
        .unwrap();
    assert!(wt.is_none(), "expected NULL base_branch initially");

    // Directly set base_branch in DB (bypassing git validation for this test which has no real git repo)
    conn.execute(
        "UPDATE worktrees SET base_branch = 'develop' WHERE slug = 'feat-test'",
        [],
    )
    .unwrap();
    let wt: Option<String> = conn
        .query_row(
            "SELECT base_branch FROM worktrees WHERE slug = 'feat-test'",
            [],
            |row| row.get("base_branch"),
        )
        .unwrap();
    assert_eq!(wt.as_deref(), Some("develop"));

    // Clear base branch (reset to repo default) — None skips git validation
    mgr.set_base_branch(
        "test-repo",
        "feat-test",
        None,
        SetBaseBranchOptions::default(),
    )
    .unwrap();
    let wt: Option<String> = conn
        .query_row(
            "SELECT base_branch FROM worktrees WHERE slug = 'feat-test'",
            [],
            |row| row.get("base_branch"),
        )
        .unwrap();
    assert!(wt.is_none(), "expected NULL after clearing base_branch");
}

#[test]
fn test_set_base_branch_not_found() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    let result = mgr.set_base_branch(
        "test-repo",
        "nonexistent",
        Some("develop"),
        SetBaseBranchOptions::default(),
    );
    assert!(result.is_err());
    match result.unwrap_err() {
        ConductorError::WorktreeNotFound { slug } => {
            assert_eq!(slug, "nonexistent");
        }
        other => panic!("expected WorktreeNotFound, got: {other}"),
    }
}

// -----------------------------------------------------------------------
// cleanup_merged_worktrees tests
// -----------------------------------------------------------------------

#[test]
fn test_cleanup_merged_worktrees_marks_merged() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // w1 from setup_db is active with branch "feat/test"
    let mgr = WorktreeManager::new(&conn, &config);
    // Simulate merged PR: merge_check returns all branches as merged
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, branches| {
                branches
                    .iter()
                    .map(|b| (b.clone(), crate::github::MergedPr::default()))
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 1);

    let status: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(status, "merged");

    let completed_at: Option<String> = conn
        .query_row(
            "SELECT completed_at FROM worktrees WHERE id = 'w1'",
            [],
            |row| row.get("completed_at"),
        )
        .unwrap();
    assert!(completed_at.is_some(), "completed_at should be set");
}

#[test]
fn test_cleanup_merged_worktrees_skips_unmerged() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    let mgr = WorktreeManager::new(&conn, &config);
    // merge_check returns empty — no cleanup
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, _| std::collections::HashMap::new(),
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 0);

    let status: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(status, "active");
}

#[test]
fn test_cleanup_merged_worktrees_skips_already_merged() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // Mark w1 as already merged
    conn.execute(
        "UPDATE worktrees SET status = 'merged', completed_at = '2024-06-01T00:00:00Z' WHERE id = 'w1'",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    // merge_check returns all branches, but w1 is already merged so should be skipped
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, branches| {
                branches
                    .iter()
                    .map(|b| (b.clone(), crate::github::MergedPr::default()))
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 0);
}

#[test]
fn test_cleanup_merged_worktrees_multiple_repos() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // Add a second repo with an active worktree
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r2', 'other-repo', '/tmp/repo2', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/feat-other', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    // Both worktrees have merged PRs
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, branches| {
                branches
                    .iter()
                    .map(|b| (b.clone(), crate::github::MergedPr::default()))
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 2);

    // Both should be merged
    let s1: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    let s2: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w2'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(s1, "merged");
    assert_eq!(s2, "merged");
}

/// A new worktree whose branch name matches an OLD merged PR (branch reuse)
/// must NOT be cleaned up — the merge happened before the worktree was created.
#[test]
fn test_cleanup_merged_worktrees_skips_branch_reuse_after_old_merge() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // w1 from setup_db has created_at = '2024-01-01T00:00:00Z'.
    // Simulate a merge_check that returns mergedAt BEFORE the worktree was created.
    let count = WorktreeManager::new(&conn, &config)
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, branches| {
                // mergedAt is 2023 — before the worktree's 2024 created_at
                branches
                    .iter()
                    .map(|b| {
                        (
                            b.clone(),
                            crate::github::MergedPr {
                                merged_at: "2023-12-31T23:59:59Z".to_string(),
                                ..Default::default()
                            },
                        )
                    })
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap();

    assert_eq!(
        count.cleaned, 0,
        "worktree created after old merge should not be cleaned up"
    );

    let status: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(status, "active");
}

/// A worktree whose branch was merged AFTER the worktree was created (the normal
/// merge path) must still be cleaned up.
#[test]
fn test_cleanup_merged_worktrees_cleans_up_genuine_merge() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // w1 created_at = '2024-01-01T00:00:00Z'. mergedAt = 2024-06 (after creation).
    let count = WorktreeManager::new(&conn, &config)
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |_, branches| {
                branches
                    .iter()
                    .map(|b| {
                        (
                            b.clone(),
                            crate::github::MergedPr {
                                merged_at: "2024-06-01T00:00:00Z".to_string(),
                                ..Default::default()
                            },
                        )
                    })
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;

    assert_eq!(count, 1);

    let status: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(status, "merged");
}

// -----------------------------------------------------------------------
// label_to_branch_prefix tests
// -----------------------------------------------------------------------

#[test]
fn test_label_prefix_bug_maps_to_fix() {
    assert_eq!(manager::label_to_branch_prefix(&["bug"]), "fix");
}

#[test]
fn test_label_prefix_fix_maps_to_fix() {
    assert_eq!(manager::label_to_branch_prefix(&["fix"]), "fix");
}

#[test]
fn test_label_prefix_security_maps_to_fix() {
    assert_eq!(manager::label_to_branch_prefix(&["security"]), "fix");
}

#[test]
fn test_label_prefix_enhancement_maps_to_feat() {
    assert_eq!(manager::label_to_branch_prefix(&["enhancement"]), "feat");
}

#[test]
fn test_label_prefix_feature_maps_to_feat() {
    assert_eq!(manager::label_to_branch_prefix(&["feature"]), "feat");
}

#[test]
fn test_label_prefix_chore_maps_to_chore() {
    assert_eq!(manager::label_to_branch_prefix(&["chore"]), "chore");
}

#[test]
fn test_label_prefix_maintenance_maps_to_chore() {
    assert_eq!(manager::label_to_branch_prefix(&["maintenance"]), "chore");
}

#[test]
fn test_label_prefix_documentation_maps_to_docs() {
    assert_eq!(manager::label_to_branch_prefix(&["documentation"]), "docs");
}

#[test]
fn test_label_prefix_docs_maps_to_docs() {
    assert_eq!(manager::label_to_branch_prefix(&["docs"]), "docs");
}

#[test]
fn test_label_prefix_refactor_maps_to_refactor() {
    assert_eq!(manager::label_to_branch_prefix(&["refactor"]), "refactor");
}

#[test]
fn test_label_prefix_test_maps_to_test() {
    assert_eq!(manager::label_to_branch_prefix(&["test"]), "test");
}

#[test]
fn test_label_prefix_testing_maps_to_test() {
    assert_eq!(manager::label_to_branch_prefix(&["testing"]), "test");
}

#[test]
fn test_label_prefix_ci_maps_to_ci() {
    assert_eq!(manager::label_to_branch_prefix(&["ci"]), "ci");
}

#[test]
fn test_label_prefix_build_maps_to_ci() {
    assert_eq!(manager::label_to_branch_prefix(&["build"]), "ci");
}

#[test]
fn test_label_prefix_perf_maps_to_perf() {
    assert_eq!(manager::label_to_branch_prefix(&["perf"]), "perf");
}

#[test]
fn test_label_prefix_performance_maps_to_perf() {
    assert_eq!(manager::label_to_branch_prefix(&["performance"]), "perf");
}

#[test]
fn test_label_prefix_case_insensitive() {
    assert_eq!(manager::label_to_branch_prefix(&["Bug"]), "fix");
    assert_eq!(manager::label_to_branch_prefix(&["BUG"]), "fix");
    assert_eq!(manager::label_to_branch_prefix(&["CHORE"]), "chore");
    assert_eq!(manager::label_to_branch_prefix(&["Docs"]), "docs");
}

#[test]
fn test_label_prefix_empty_slice_falls_back_to_feat() {
    assert_eq!(manager::label_to_branch_prefix(&[]), "feat");
}

#[test]
fn test_label_prefix_unknown_label_falls_back_to_feat() {
    assert_eq!(manager::label_to_branch_prefix(&["foobar"]), "feat");
    assert_eq!(manager::label_to_branch_prefix(&["wontfix"]), "feat");
}

#[test]
fn test_label_prefix_first_match_wins() {
    // "bug" should win over "enhancement"
    assert_eq!(
        manager::label_to_branch_prefix(&["bug", "enhancement"]),
        "fix"
    );
}

#[test]
fn worktree_name_for_ticket_replaces_slashes_in_the_source_id() {
    assert_eq!(
        worktree_name_for_ticket("team/proj/7", "Fix it"),
        "feat-team-proj-7-fix-it"
    );
    assert_eq!(
        worktree_name_for_ticket("PROJ-7", "Fix it"),
        "feat-PROJ-7-fix-it"
    );
}

#[test]
fn test_source_id_for_worktree_name_replaces_slashes() {
    assert_eq!(
        manager::source_id_for_worktree_name("team/proj/7"),
        "team-proj-7"
    );
    assert_eq!(manager::source_id_for_worktree_name("PROJ-7"), "PROJ-7");
}

// -----------------------------------------------------------------------
// WorktreeManager::create prefix normalization tests
// -----------------------------------------------------------------------

#[test]
fn test_create_chore_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "chore-123-cleanup", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "chore-123-cleanup");
    assert_eq!(wt.branch, "chore/123-cleanup");
}

#[test]
fn test_create_docs_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "docs-456-readme", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "docs-456-readme");
    assert_eq!(wt.branch, "docs/456-readme");
}

#[test]
fn test_create_bug_prefix_maps_to_fix_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "bug-789-null-crash", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "bug-789-null-crash");
    assert_eq!(wt.branch, "fix/789-null-crash");
}

#[test]
fn test_create_refactor_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "refactor-10-extract-fn", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "refactor-10-extract-fn");
    assert_eq!(wt.branch, "refactor/10-extract-fn");
}

#[test]
fn test_create_test_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "test-11-add-coverage", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "test-11-add-coverage");
    assert_eq!(wt.branch, "test/11-add-coverage");
}

#[test]
fn test_create_ci_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "ci-12-update-actions", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "ci-12-update-actions");
    assert_eq!(wt.branch, "ci/12-update-actions");
}

#[test]
fn test_create_perf_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "perf-13-cache-results", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "perf-13-cache-results");
    assert_eq!(wt.branch, "perf/13-cache-results");
}

#[test]
fn test_create_release_prefix_produces_correct_branch() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    let repo_mgr = crate::repo::RepoManager::new(&conn, &config);
    repo_mgr
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "release-0.4.2", Default::default())
        .expect("create should succeed");
    assert_eq!(wt.slug, "release-0.4.2");
    assert_eq!(wt.branch, "release/0.4.2");
}

#[test]
fn test_cleanup_merged_worktrees_filters_by_repo() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();

    // Add a second repo with an active worktree
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r2', 'other-repo', '/tmp/repo2', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r2', 'feat-other', 'feat/other', '/tmp/ws2/feat-other', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    // Only clean up "other-repo"
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            Some("other-repo"),
            |_, branches| {
                branches
                    .iter()
                    .map(|b| (b.clone(), crate::github::MergedPr::default()))
                    .collect()
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 1);

    // w1 should still be active, w2 should be merged
    let s1: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
            row.get("status")
        })
        .unwrap();
    let s2: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w2'", [], |row| {
            row.get("status")
        })
        .unwrap();
    assert_eq!(s1, "active");
    assert_eq!(s2, "merged");
}

#[test]
fn test_cleanup_merged_pr_in_other_repo_does_not_clean_same_branch() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // r1 (setup_db) has remote https://github.com/test/repo.git; add repo B.
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r2', 'repo-b', '/tmp/repo-b', 'https://github.com/test/other.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    // w1 (r1) already uses branch feat/test; give r2 the same branch.
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r2', 'feat-test', 'feat/test', '/tmp/ws2/feat-test', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let count = mgr
        .cleanup_merged_worktrees_with_merge_check(
            None,
            |remote_url, branches| {
                if remote_url == "https://github.com/test/repo.git" {
                    branches
                        .iter()
                        .map(|b| (b.clone(), crate::github::MergedPr::default()))
                        .collect()
                } else {
                    std::collections::HashMap::new()
                }
            },
            |_, _| Ok(()),
        )
        .unwrap()
        .cleaned;
    assert_eq!(count, 1);

    let status = |id: &str| -> String {
        conn.query_row("SELECT status FROM worktrees WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(status("w1"), "merged");
    assert_eq!(status("w2"), "active");
}

#[test]
fn test_delete_remote_branch_best_effort() {
    // delete_remote_branch on a nonexistent repo/branch should not panic
    git_helpers::delete_remote_branch("/nonexistent/repo/path", "feat/no-such-branch");
}

#[test]
fn test_validate_remote_name_valid() {
    assert!(git_helpers::validate_remote_name("alice").is_ok());
    assert!(git_helpers::validate_remote_name("bob-dev").is_ok());
    assert!(git_helpers::validate_remote_name("user123").is_ok());
    assert!(git_helpers::validate_remote_name("org.name").is_ok());
}

#[test]
fn test_validate_remote_name_empty() {
    let err = git_helpers::validate_remote_name("").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("empty"));
}

#[test]
fn test_validate_remote_name_starts_with_dash() {
    let err = git_helpers::validate_remote_name("-evil").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("'-'"));
}

#[test]
fn test_validate_remote_name_space() {
    let err = git_helpers::validate_remote_name("name with space").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("unsafe character"));
}

#[test]
fn test_validate_remote_name_path_chars() {
    // '..' is fine char-by-char, but backslash and colon are rejected
    let err = git_helpers::validate_remote_name("a\\b").unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
    let err2 = git_helpers::validate_remote_name("a:b").unwrap_err();
    assert!(matches!(err2, ConductorError::InvalidInput(_)));
}

#[test]
fn test_validate_remote_name_null_byte() {
    let err = git_helpers::validate_remote_name("a\0b").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("unsafe character"));
}

#[test]
fn test_validate_branch_name_valid() {
    assert!(git_helpers::validate_branch_name("main").is_ok());
    assert!(git_helpers::validate_branch_name("feat/foo").is_ok());
    assert!(git_helpers::validate_branch_name("fix-123").is_ok());
    assert!(git_helpers::validate_branch_name("v1.2").is_ok());
}

#[test]
fn test_validate_branch_name_empty() {
    let err = git_helpers::validate_branch_name("").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("empty"));
}

#[test]
fn test_validate_branch_name_starts_with_dash() {
    let err = git_helpers::validate_branch_name("-q").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("'-'"));
    let err2 = git_helpers::validate_branch_name("--upload-pack=evil").unwrap_err();
    assert!(matches!(err2, ConductorError::InvalidInput(_)));
}

#[test]
fn test_validate_branch_name_double_dot() {
    let err = git_helpers::validate_branch_name("foo..bar").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("'..'"));
}

#[test]
fn test_validate_branch_name_at_brace() {
    let err = git_helpers::validate_branch_name("foo@{1}").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("'@{'"));
}

#[test]
fn test_validate_branch_name_space() {
    let err = git_helpers::validate_branch_name("my branch").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("unsafe character"));
}

#[test]
fn test_validate_branch_name_null_byte() {
    let err = git_helpers::validate_branch_name("a\0b").unwrap_err();
    assert!(
        matches!(err, ConductorError::InvalidInput(_)),
        "expected InvalidInput error, got: {err:?}"
    );
    assert!(err.to_string().contains("unsafe character"));
}

#[test]
fn test_validate_branch_name_caret() {
    let err = git_helpers::validate_branch_name("a^b").unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
}

#[test]
fn test_validate_branch_name_colon() {
    let err = git_helpers::validate_branch_name("a:b").unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
}

// -----------------------------------------------------------------------
// list_by_repo_id_enriched() agent status and filter tests
// -----------------------------------------------------------------------

fn insert_agent_run(
    conn: &Connection,
    id: &str,
    worktree_id: &str,
    status: &str,
    started_at: &str,
) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, status, started_at, prompt) \
         VALUES (:id, :worktree_id, :status, :started_at, 'test prompt')",
        rusqlite::named_params! { ":id": id, ":worktree_id": worktree_id, ":status": status, ":started_at": started_at },
    )
    .unwrap();
}

#[test]
fn test_list_by_repo_id_enriched_no_agent_runs() {
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].worktree.id, "w1");
    assert!(
        results[0].agent_status.is_none(),
        "worktree with no agent runs should have None agent_status"
    );
}

#[test]
fn test_list_by_repo_id_enriched_running() {
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();

    insert_agent_run(&conn, "ar1", "w1", "running", "2024-01-01T10:00:00Z");

    let mgr = WorktreeManager::new(&conn, &config);
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].agent_status,
        Some(crate::agent::AgentRunStatus::Running)
    );
}

#[test]
fn test_list_by_repo_id_enriched_waiting_for_feedback() {
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();

    insert_agent_run(
        &conn,
        "ar1",
        "w1",
        "waiting_for_feedback",
        "2024-01-01T10:00:00Z",
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].agent_status,
        Some(crate::agent::AgentRunStatus::WaitingForFeedback)
    );
}

#[test]
fn test_list_by_repo_id_enriched_latest_run_wins() {
    // Two runs for the same worktree — only the most recent started_at should appear.
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();

    insert_agent_run(&conn, "ar1", "w1", "completed", "2024-01-01T08:00:00Z");
    insert_agent_run(&conn, "ar2", "w1", "running", "2024-01-01T10:00:00Z");

    let mgr = WorktreeManager::new(&conn, &config);
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].agent_status,
        Some(crate::agent::AgentRunStatus::Running),
        "latest run (running) should win over older completed run"
    );
}

#[test]
fn test_list_by_repo_id_enriched_active_only_filter() {
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();

    // Insert a completed worktree
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r1', 'feat-done', 'feat/done', '/tmp/ws/feat-done', 'merged', '2024-01-02T00:00:00Z')",
        [],
    )
    .unwrap();

    let mgr = WorktreeManager::new(&conn, &config);

    // active_only=true should exclude 'merged' worktree
    let active = mgr.list_by_repo_id_enriched("r1", true).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].worktree.id, "w1");

    // active_only=false should include both
    let all = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(all.len(), 2);
}

#[test]
fn test_list_by_repo_id_enriched_duplicate_timestamp_deduplication() {
    // Two runs with identical started_at — the query must return exactly one row per worktree.
    let conn = crate::test_helpers::setup_db();
    let config = crate::config::Config::default();

    let ts = "2024-01-01T10:00:00Z";
    insert_agent_run(&conn, "ar1", "w1", "completed", ts);
    insert_agent_run(&conn, "ar2", "w1", "failed", ts);

    let mgr = WorktreeManager::new(&conn, &config);
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    // Should get exactly one WorktreeWithStatus row, not two
    assert_eq!(
        results.len(),
        1,
        "duplicate started_at should not produce duplicate rows"
    );
}

#[test]
fn test_get_by_id_for_repo_happy_path() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // setup_db seeds repo r1 and worktree w1 belonging to r1
    let mgr = WorktreeManager::new(&conn, &config);
    let wt = mgr.get_by_id_for_repo("w1", "r1").unwrap();
    assert_eq!(wt.id, "w1");
    assert_eq!(wt.repo_id, "r1");
}

#[test]
fn test_get_by_id_for_repo_not_found() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr.get_by_id_for_repo("nonexistent", "r1").unwrap_err();
    assert!(
        matches!(err, ConductorError::WorktreeNotFound { .. }),
        "expected WorktreeNotFound, got: {err:?}"
    );
}

#[test]
fn test_get_by_id_for_repo_cross_repo_isolation() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    // Insert a second repo
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r2', 'other-repo', '/tmp/repo2', 'https://github.com/test/repo2.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    // w1 belongs to r1 — querying it against r2 must return WorktreeNotFound
    let err = mgr.get_by_id_for_repo("w1", "r2").unwrap_err();
    assert!(
        matches!(err, ConductorError::WorktreeNotFound { .. }),
        "expected WorktreeNotFound for cross-repo access, got: {err:?}"
    );
}

// -----------------------------------------------------------------------
// get_by_id_enriched / list_by_repo_id_enriched tests
// -----------------------------------------------------------------------

fn insert_ticket(
    conn: &Connection,
    id: &str,
    repo_id: &str,
    title: &str,
    source_id: &str,
    url: &str,
) {
    conn.execute(
        "INSERT INTO tickets \
         (id, repo_id, source_type, source_id, title, url, synced_at) \
         VALUES (:id, :repo_id, 'github', :source_id, :title, :url, '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":repo_id": repo_id, ":source_id": source_id, ":title": title, ":url": url },
    )
    .unwrap();
}

fn link_ticket(conn: &Connection, worktree_id: &str, ticket_id: &str) {
    conn.execute(
        "UPDATE worktrees SET ticket_id = :ticket_id WHERE id = :worktree_id",
        rusqlite::named_params! { ":ticket_id": ticket_id, ":worktree_id": worktree_id },
    )
    .unwrap();
}

#[test]
fn test_get_by_id_enriched_no_ticket_no_agent() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    let result = mgr.get_by_id_enriched("w1").unwrap();
    assert_eq!(result.worktree.id, "w1");
    assert!(result.agent_status.is_none());
    assert!(result.ticket_title.is_none());
    assert!(result.ticket_number.is_none());
}

#[test]
fn test_get_by_id_enriched_with_ticket() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_ticket(&conn, "t1", "r1", "Fix the bug", "42", "");
    link_ticket(&conn, "w1", "t1");

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.get_by_id_enriched("w1").unwrap();
    assert_eq!(result.ticket_title.as_deref(), Some("Fix the bug"));
    assert_eq!(result.ticket_number.as_deref(), Some("42"));
}

#[test]
fn test_get_by_id_enriched_with_agent_run() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_agent_run(&conn, "ar1", "w1", "running", "2024-01-01T10:00:00Z");

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.get_by_id_enriched("w1").unwrap();
    assert_eq!(
        result.agent_status,
        Some(crate::agent::AgentRunStatus::Running)
    );
}

#[test]
fn test_get_by_id_enriched_not_found() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);
    let err = mgr.get_by_id_enriched("nonexistent").unwrap_err();
    assert!(
        matches!(err, ConductorError::WorktreeNotFound { .. }),
        "expected WorktreeNotFound, got: {err:?}"
    );
}

#[test]
fn test_list_by_repo_id_enriched_no_ticket_no_agent() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].worktree.id, "w1");
    assert!(results[0].agent_status.is_none());
    assert!(results[0].ticket_title.is_none());
}

#[test]
fn test_list_by_repo_id_enriched_with_ticket_and_agent() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_ticket(&conn, "t1", "r1", "Do the thing", "7", "");
    link_ticket(&conn, "w1", "t1");
    insert_agent_run(&conn, "ar1", "w1", "running", "2024-01-01T10:00:00Z");

    let mgr = WorktreeManager::new(&conn, &config);
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].ticket_title.as_deref(), Some("Do the thing"));
    assert_eq!(results[0].ticket_number.as_deref(), Some("7"));
    assert_eq!(
        results[0].agent_status,
        Some(crate::agent::AgentRunStatus::Running)
    );
}

#[test]
fn test_ticket_url_populated_in_enriched_response() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    insert_ticket(
        &conn,
        "t1",
        "r1",
        "Fix the bug",
        "42",
        "https://github.com/owner/repo/issues/42",
    );
    link_ticket(&conn, "w1", "t1");

    let mgr = WorktreeManager::new(&conn, &config);

    // get_by_id_enriched
    let result = mgr.get_by_id_enriched("w1").unwrap();
    assert_eq!(
        result.ticket_url.as_deref(),
        Some("https://github.com/owner/repo/issues/42")
    );

    // list_by_repo_id_enriched
    let results = mgr.list_by_repo_id_enriched("r1", false).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].ticket_url.as_deref(),
        Some("https://github.com/owner/repo/issues/42")
    );
}

#[test]
fn test_resolve_and_update_base_prefix_fallback() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Create a branch with the feat/ prefix on the remote
    let (_tmp2, other) = setup_second_clone(&remote);
    git(&["checkout", "-b", "feat/user-auth"], &other);
    let file = other.join("feature.txt");
    fs::write(&file, "new feature").unwrap();
    git(&["add", "feature.txt"], &other);
    git(&["commit", "-m", "Add user auth feature"], &other);
    git(&["push", "-u", "origin", "feat/user-auth"], &other);

    // Fetch the new branch in local so it's available for tracking
    git(&["fetch", "origin"], &local);

    // Try to resolve "user-auth" (without prefix) - should find "feat/user-auth"
    let result = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("user-auth"),
        "main",
        git_helpers::BaseUpdateOptions::default(),
    );
    assert!(
        result.is_ok(),
        "resolve_and_update_base should succeed: {:?}",
        result.err()
    );
    let (resolved_branch, _warnings) = result.unwrap();
    assert_eq!(
        resolved_branch, "feat/user-auth",
        "should resolve to feat/ prefixed branch"
    );
}

#[test]
fn test_resolve_and_update_base_no_prefix_fallback_when_already_prefixed() {
    let (_tmp, _remote, local) = setup_repo_with_remote();

    // Request a branch that already has a prefix but doesn't exist
    // Should NOT try alternatives and should fail
    let result = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("feat/nonexistent"),
        "main",
        git_helpers::BaseUpdateOptions::default(),
    );
    assert!(
        result.is_err(),
        "should fail when prefixed branch doesn't exist"
    );
}

#[test]
fn test_ensure_base_up_to_date_creates_local_tracking_branch_from_remote_only() {
    let (_tmp, remote, local) = setup_repo_with_remote();

    // Create a new branch on the remote only
    let (_tmp2, other) = setup_second_clone(&remote);
    git(&["checkout", "-b", "new-feature"], &other);
    let file = other.join("remote_only.txt");
    fs::write(&file, "remote only content").unwrap();
    git(&["add", "remote_only.txt"], &other);
    git(&["commit", "-m", "remote only feature"], &other);
    git(&["push", "-u", "origin", "new-feature"], &other);

    // Verify the branch doesn't exist locally yet
    assert!(!git_helpers::branch_exists(
        local.to_str().unwrap(),
        "new-feature"
    ));

    // Call ensure_base_up_to_date on the remote-only branch
    // This should create a local tracking branch
    let result =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "new-feature", false, false);
    assert!(
        result.is_ok(),
        "ensure_base_up_to_date should succeed: {:?}",
        result.err()
    );

    // Verify the local tracking branch was created
    assert!(git_helpers::branch_exists(
        local.to_str().unwrap(),
        "new-feature"
    ));

    // Verify the branch tracks the remote by checking git branch -vv output
    let track_output = std::process::Command::new("git")
        .args(["branch", "-vv"])
        .current_dir(&local)
        .output()
        .unwrap();
    let track_info = String::from_utf8_lossy(&track_output.stdout);
    assert!(
        track_info.contains("new-feature"),
        "branch should exist in branch list"
    );
    assert!(
        track_info.contains("origin/new-feature"),
        "branch should track origin/new-feature"
    );
}

// ---- adopt() tests ----

/// Register a real repo in the DB and return (TempDir, remote, local) so the
/// caller can create worktrees and call `adopt()`.
fn setup_repo_and_register(
    conn: &Connection,
    config: &Config,
    slug: &str,
) -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
    let (tmp, remote, local) = setup_repo_with_remote();
    let workspace = tmp.path().join("workspaces").join(slug);
    fs::create_dir_all(&workspace).unwrap();
    crate::repo::RepoManager::new(conn, config)
        .register(
            slug,
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(workspace.to_str().unwrap()),
        )
        .unwrap();
    (tmp, remote, local)
}

#[test]
fn test_adopt_succeeds_for_real_worktree() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-repo");

    // Create a branch and a git worktree manually.
    git(&["branch", "feat/my-feature"], &local);
    let workspace = tmp.path().join("workspaces/test-adopt-repo");
    let wt_path = workspace.join("feat-my-feature");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "feat/my-feature",
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt("test-adopt-repo", &wt_path, WorktreeAdoptOptions::default());
    assert!(result.is_ok(), "adopt should succeed: {:?}", result.err());
    let wt = result.unwrap();
    assert_eq!(wt.slug, "feat-my-feature");
    assert_eq!(wt.branch, "feat/my-feature");
    assert_eq!(wt.status, WorktreeStatus::Active);
    assert!(
        std::path::Path::new(&wt.path).exists(),
        "path should exist: {}",
        wt.path
    );
    // Verify row is in the DB by listing active worktrees for the repo.
    let worktrees = WorktreeManager::new(&conn, &config)
        .list(Some("test-adopt-repo"), true)
        .unwrap();
    assert!(
        worktrees.iter().any(|w| w.slug == "feat-my-feature"),
        "adopted worktree should appear in list"
    );
}

#[test]
fn test_adopt_rejects_nonexistent_path() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (_tmp, _remote, _local) = setup_repo_and_register(&conn, &config, "test-adopt-noexist");

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt(
        "test-adopt-noexist",
        std::path::Path::new("/this/path/does/not/exist"),
        WorktreeAdoptOptions::default(),
    );
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("cannot resolve path"),
        "error should mention path resolution: {msg}"
    );
}

#[test]
fn test_adopt_rejects_path_not_a_worktree() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, _local) = setup_repo_and_register(&conn, &config, "test-adopt-notwt");

    // Create a directory that exists but is not a git worktree.
    let not_a_wt = tmp.path().join("just-a-dir");
    fs::create_dir_all(&not_a_wt).unwrap();

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt(
        "test-adopt-notwt",
        &not_a_wt,
        WorktreeAdoptOptions::default(),
    );
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("not a git worktree"),
        "error should mention worktree validation: {msg}"
    );
}

#[test]
fn test_adopt_rejects_slug_collision_active() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-collision");

    // Create a branch and a git worktree manually.
    git(&["branch", "feat/collision-branch"], &local);
    let workspace = tmp.path().join("workspaces/test-adopt-collision");
    let wt_path = workspace.join("feat-collision-branch");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "feat/collision-branch",
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    // First adopt should succeed.
    mgr.adopt(
        "test-adopt-collision",
        &wt_path,
        WorktreeAdoptOptions::default(),
    )
    .unwrap();

    // Second adopt with same slug should fail.
    let result = mgr.adopt(
        "test-adopt-collision",
        &wt_path,
        WorktreeAdoptOptions::default(),
    );
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, ConductorError::WorktreeAlreadyExists { .. }),
        "expected WorktreeAlreadyExists, got: {err:?}"
    );
}

#[test]
fn test_adopt_replaces_completed_row() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-replace");

    // Create a branch and a git worktree manually.
    git(&["branch", "feat/replace-branch"], &local);
    let workspace = tmp.path().join("workspaces/test-adopt-replace");
    let wt_path = workspace.join("feat-replace-branch");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "feat/replace-branch",
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    // First adopt + mark as merged (completed).
    let wt = mgr
        .adopt(
            "test-adopt-replace",
            &wt_path,
            WorktreeAdoptOptions::default(),
        )
        .unwrap();
    mgr.update_status(&wt.id, WorktreeStatus::Merged).unwrap();

    // Second adopt should succeed (purges the completed row first).
    let result = mgr.adopt(
        "test-adopt-replace",
        &wt_path,
        WorktreeAdoptOptions::default(),
    );
    assert!(
        result.is_ok(),
        "re-adopt after merge should succeed: {:?}",
        result.err()
    );
    let wt2 = result.unwrap();
    assert_eq!(wt2.status, WorktreeStatus::Active);
}

#[test]
fn test_adopt_uses_explicit_branch_override() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-branch");

    git(&["branch", "feat/override-branch"], &local);
    let workspace = tmp.path().join("workspaces/test-adopt-branch");
    let wt_path = workspace.join("feat-override-branch");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "feat/override-branch",
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt(
        "test-adopt-branch",
        &wt_path,
        WorktreeAdoptOptions {
            branch: Some("feat/custom-override".into()),
            ..Default::default()
        },
    );
    assert!(result.is_ok(), "adopt should succeed: {:?}", result.err());
    let wt = result.unwrap();
    assert_eq!(wt.branch, "feat/custom-override");
}

#[test]
fn test_adopt_uses_explicit_base_branch() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-base");

    git(&["branch", "feat/base-override"], &local);
    let workspace = tmp.path().join("workspaces/test-adopt-base");
    let wt_path = workspace.join("feat-base-override");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "feat/base-override",
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt(
        "test-adopt-base",
        &wt_path,
        WorktreeAdoptOptions {
            base_branch: Some("release/1.0".into()),
            ..Default::default()
        },
    );
    assert!(result.is_ok(), "adopt should succeed: {:?}", result.err());
    let wt = result.unwrap();
    assert_eq!(wt.base_branch.as_deref(), Some("release/1.0"));
}

#[test]
fn test_adopt_rejects_detached_head() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "test-adopt-detached");

    // Get the HEAD commit hash to create a detached-HEAD worktree.
    let head_out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&local)
        .output()
        .unwrap();
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    let workspace = tmp.path().join("workspaces/test-adopt-detached");
    let wt_path = workspace.join("detached-wt");
    git(
        &[
            "worktree",
            "add",
            "--detach",
            wt_path.to_str().unwrap(),
            &head_sha,
        ],
        &local,
    );

    let mgr = WorktreeManager::new(&conn, &config);
    let result = mgr.adopt(
        "test-adopt-detached",
        &wt_path,
        WorktreeAdoptOptions::default(),
    );
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("detached HEAD") || msg.contains("--branch"),
        "error should mention detached HEAD: {msg}"
    );
}

// ---- force_dirty / start_point coverage ----

fn push_remote_commit(remote: &Path) -> TempDir {
    let (tmp2, other) = setup_second_clone(remote);
    fs::write(other.join("new_file.txt"), "new content").unwrap();
    git(&["add", "new_file.txt"], &other);
    git(&["commit", "-m", "remote commit"], &other);
    git(&["push", "origin", "main"], &other);
    tmp2
}

#[test]
fn test_ensure_base_up_to_date_dirty_error_is_frontend_neutral() {
    let (_tmp, _, local) = setup_repo_with_remote();
    fs::write(local.join("README.md"), "modified").unwrap();

    let err = git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", false, false)
        .expect_err("expected an error")
        .to_string();

    assert!(err.contains("force option"), "unexpected error: {err}");
    assert!(!err.contains("force_dirty"), "unexpected error: {err}");
    assert!(
        !err.contains("CLI") && !err.contains("MCP"),
        "core error must not name frontends: {err}"
    );
}

#[test]
fn test_ensure_base_up_to_date_force_dirty_with_pre_verified_clean_fast_forwards() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let _other = push_remote_commit(&remote);
    fs::write(local.join("README.md"), "modified").unwrap();

    let update =
        git_helpers::ensure_base_up_to_date(local.to_str().unwrap(), "main", true, true).unwrap();

    // pre_verified_clean says the caller already probed, so no second probe runs and
    // the normal fast-forward path is taken.
    assert_eq!(update.start_point, "refs/heads/main");
}

#[test]
fn test_ensure_base_up_to_date_dirty_probe_failure_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let not_a_repo = tmp.path().to_str().unwrap();

    // The probe fails outside a git repo; it must not be read as "clean".
    assert!(git_helpers::ensure_base_up_to_date(not_a_repo, "main", false, false).is_err());
}

#[test]
fn test_resolve_and_update_base_force_dirty_explicit_branch_uses_remote_ref() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let _other = push_remote_commit(&remote);
    fs::write(local.join("README.md"), "modified").unwrap();

    let (base, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("main"),
        "main",
        git_helpers::BaseUpdateOptions {
            force_dirty: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(base, "main");
    assert_eq!(update.start_point, "refs/remotes/origin/main");
}

#[test]
fn test_resolve_and_update_base_force_dirty_prefix_fallback_uses_remote_ref() {
    let (_tmp, _remote, local) = setup_repo_with_remote();
    git(&["checkout", "-b", "feat/base"], &local);
    git(&["push", "-u", "origin", "feat/base"], &local);
    fs::write(local.join("README.md"), "modified").unwrap();

    let (base, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("base"),
        "main",
        git_helpers::BaseUpdateOptions {
            force_dirty: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(base, "feat/base");
    assert_eq!(update.start_point, "refs/remotes/origin/feat/base");
}

#[test]
fn test_resolve_and_update_base_force_dirty_default_branch_uses_remote_ref() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let _other = push_remote_commit(&remote);
    fs::write(local.join("README.md"), "modified").unwrap();

    let (_, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        None,
        "main",
        git_helpers::BaseUpdateOptions {
            force_dirty: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(update.start_point, "refs/remotes/origin/main");
}

#[test]
fn test_create_force_dirty_branches_from_origin_and_leaves_checkout_alone() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let _other = push_remote_commit(&remote);
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    crate::repo::RepoManager::new(&conn, &config)
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    fs::write(local.join("README.md"), "modified").unwrap();
    let local_head = head_sha(&local);

    let mgr = WorktreeManager::new(&conn, &config);

    // Without force the dirty checkout is refused.
    let err = mgr
        .create("myrepo", "feat-nope", Default::default())
        .expect_err("dirty checkout must be refused")
        .to_string();
    assert!(err.contains("uncommitted changes"), "{err}");

    let (wt, warnings) = mgr
        .create(
            "myrepo",
            "feat-forced",
            WorktreeCreateOptions {
                force_dirty: true,
                ..Default::default()
            },
        )
        .expect("force_dirty create should succeed");

    let origin_main = Command::new("git")
        .args(["rev-parse", "refs/remotes/origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();
    let origin_main = String::from_utf8_lossy(&origin_main.stdout)
        .trim()
        .to_string();
    assert_ne!(origin_main, local_head);
    assert_eq!(head_sha(Path::new(&wt.path)), origin_main);
    assert!(warnings.iter().any(|w| w.contains("not updated")));
    assert_eq!(head_sha(&local), local_head);
    assert_eq!(
        fs::read_to_string(local.join("README.md")).unwrap(),
        "modified"
    );
}

// ---- #3886: branching from the fetched remote base ----

fn rev_parse(dir: &Path, rev: &str) -> String {
    let out = Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "rev-parse {rev} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Push `feat/base`, check it out in a separate worktree (so `git fetch .` can't
/// update it from the main checkout), then move `origin/feat/base` ahead from a
/// second clone. Returns the second clone's TempDir, which must be kept alive.
fn setup_base_checked_out_elsewhere_and_origin_moved(local: &Path, remote: &Path) -> TempDir {
    git(&["checkout", "-b", "feat/base"], local);
    git(&["push", "-u", "origin", "feat/base"], local);
    git(&["checkout", "main"], local);
    let basewt = local.parent().unwrap().join("basewt");
    git(
        &["worktree", "add", basewt.to_str().unwrap(), "feat/base"],
        local,
    );

    let (tmp2, other) = setup_second_clone(remote);
    git(&["checkout", "feat/base"], &other);
    fs::write(other.join("blocker.txt"), "merged blocker").unwrap();
    git(&["add", "blocker.txt"], &other);
    git(&["commit", "-m", "blocker merge"], &other);
    git(&["push", "origin", "feat/base"], &other);
    tmp2
}

#[test]
fn test_resolve_and_update_base_base_checked_out_elsewhere_uses_origin() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let _other = setup_base_checked_out_elsewhere_and_origin_moved(&local, &remote);

    let (base, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("feat/base"),
        "main",
        git_helpers::BaseUpdateOptions::default(),
    )
    .unwrap();

    assert_eq!(base, "feat/base");
    assert_eq!(update.start_point, "refs/remotes/origin/feat/base");
    assert!(
        !update.warnings.iter().any(|w| w.contains("diverged")),
        "a base that is only behind must not be reported as diverged: {:?}",
        update.warnings
    );
}

#[test]
fn test_resolve_and_update_base_from_remote_ignores_diverged_local_base() {
    let (_tmp, remote, local) = setup_repo_with_remote();
    let _other = push_remote_commit(&remote);
    fs::write(local.join("local.txt"), "from local").unwrap();
    git(&["add", "local.txt"], &local);
    git(&["commit", "-m", "local diverge"], &local);

    let (_, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("main"),
        "main",
        git_helpers::BaseUpdateOptions {
            require_remote_base: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(update.start_point, "refs/remotes/origin/main");
}

#[test]
fn test_resolve_and_update_base_fetch_failure_is_an_error_only_from_remote() {
    let (tmp, _remote, local) = setup_repo_with_remote();
    let missing = tmp.path().join("no-such-remote.git");
    git(
        &["remote", "set-url", "origin", missing.to_str().unwrap()],
        &local,
    );

    let result = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("main"),
        "main",
        git_helpers::BaseUpdateOptions {
            require_remote_base: true,
            ..Default::default()
        },
    );
    let err = result
        .expect_err("a failed fetch must be an error")
        .to_string();
    assert!(err.contains("could not fetch origin"), "{err}");

    let (_, update) = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("main"),
        "main",
        git_helpers::BaseUpdateOptions::default(),
    )
    .unwrap();
    assert!(
        update
            .warnings
            .iter()
            .any(|w| w.contains("could not fetch")),
        "expected a fetch warning: {:?}",
        update.warnings
    );
}

#[test]
fn test_resolve_and_update_base_from_remote_local_only_base_is_an_error() {
    let (_tmp, _remote, local) = setup_repo_with_remote();
    git(&["branch", "feat/local-only"], &local);

    let err = git_helpers::resolve_and_update_base(
        local.to_str().unwrap(),
        Some("feat/local-only"),
        "main",
        git_helpers::BaseUpdateOptions {
            require_remote_base: true,
            ..Default::default()
        },
    )
    .expect_err("a base missing on origin must be an error")
    .to_string();
    assert!(err.contains("not on origin"), "{err}");
}

#[test]
fn test_create_from_remote_base_uses_origin_tip_when_base_checked_out_elsewhere() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let _other = setup_base_checked_out_elsewhere_and_origin_moved(&local, &remote);
    let conn = crate::test_helpers::setup_db();
    let mut config = Config::default();
    config.general.workspace_root = tmp.path().to_path_buf();
    crate::repo::RepoManager::new(&conn, &config)
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let stale_local = rev_parse(&local, "refs/heads/feat/base");

    let (wt, _warnings) = WorktreeManager::new(&conn, &config)
        .create(
            "myrepo",
            "feat-dependent",
            WorktreeCreateOptions {
                from_branch: Some("feat/base".to_string()),
                from_remote_base: true,
                ..Default::default()
            },
        )
        .expect("create from the remote base should succeed");

    let origin_tip = rev_parse(&local, "refs/remotes/origin/feat/base");
    assert_ne!(origin_tip, stale_local);
    assert_eq!(head_sha(Path::new(&wt.path)), origin_tip);
    assert!(Path::new(&wt.path).join("blocker.txt").exists());
}

// ---------------------------------------------------------------------------
// cleanup_merged_worktrees keeps worktrees with a live run (#3413)
// ---------------------------------------------------------------------------

fn all_merged_check(
    _: &str,
    branches: &[String],
) -> std::collections::HashMap<String, crate::github::MergedPr> {
    branches
        .iter()
        .map(|b| (b.clone(), crate::github::MergedPr::default()))
        .collect()
}

fn cleanup_all_merged(conn: &Connection) -> super::MergedCleanup {
    let config = Config::default();
    WorktreeManager::new(conn, &config)
        .cleanup_merged_worktrees_with_merge_check(None, all_merged_check, |_, _| Ok(()))
        .unwrap()
}

/// `setup_db` with its repo and worktree under a private directory that stays empty. Cleanup
/// reads both paths from disk, so anything at the shared `/tmp` defaults keeps the worktree.
fn setup_cleanup_db() -> (TempDir, Connection) {
    let tmp = TempDir::new().unwrap();
    let conn = crate::test_helpers::setup_db();
    conn.execute(
        "UPDATE repos SET local_path = :path WHERE id = 'r1'",
        named_params! { ":path": tmp.path().join("repo").to_str().unwrap() },
    )
    .unwrap();
    conn.execute(
        "UPDATE worktrees SET path = :path WHERE id = 'w1'",
        named_params! { ":path": tmp.path().join("feat-test").to_str().unwrap() },
    )
    .unwrap();
    (tmp, conn)
}

fn w1_status(conn: &Connection) -> String {
    conn.query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |row| {
        row.get("status")
    })
    .unwrap()
}

fn insert_workflow_run_on_w1(conn: &Connection, id: &str, status: &str) {
    insert_agent_run(
        conn,
        &format!("ar-{id}"),
        "w1",
        "completed",
        "2024-01-01T00:00:00Z",
    );
    conn.execute(
        "INSERT INTO workflow_runs (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
         VALUES (:id, 'verify-and-merge', 'w1', :ar, :status, '2024-01-01T00:00:00Z')",
        rusqlite::named_params! { ":id": id, ":ar": format!("ar-{id}"), ":status": status },
    )
    .unwrap();
}

#[test]
fn test_cleanup_keeps_worktree_with_live_workflow_run_then_cleans_after_it_ends() {
    for live in [
        "running",
        "waiting",
        "pending",
        "needs_resume",
        "cancelling",
    ] {
        let (_tmp, conn) = setup_cleanup_db();
        insert_workflow_run_on_w1(&conn, "wf1", live);

        let out = cleanup_all_merged(&conn);
        assert_eq!(out.cleaned, 0, "{live}");
        assert_eq!(out.kept_for_active_run.len(), 1, "{live}");
        assert!(out.kept_for_active_run[0].reason.contains(live), "{live}");
        assert_eq!(w1_status(&conn), "active", "{live}");

        conn.execute(
            "UPDATE workflow_runs SET status = 'completed' WHERE id = 'wf1'",
            [],
        )
        .unwrap();
        let out = cleanup_all_merged(&conn);
        assert_eq!(out.cleaned, 1, "{live}");
        assert!(out.kept_for_active_run.is_empty(), "{live}");
        assert_eq!(w1_status(&conn), "merged", "{live}");
    }
}

#[test]
fn test_cleanup_not_blocked_by_final_workflow_runs() {
    for done in ["completed", "failed", "cancelled"] {
        let conn = crate::test_helpers::setup_db();
        insert_workflow_run_on_w1(&conn, "wf1", done);
        let out = cleanup_all_merged(&conn);
        assert_eq!(out.cleaned, 1, "{done}");
        assert_eq!(w1_status(&conn), "merged", "{done}");
    }
}

#[test]
fn test_cleanup_keeps_worktree_with_live_agent_run() {
    for live in ["running", "waiting_for_feedback", "idle"] {
        let (_tmp, conn) = setup_cleanup_db();
        insert_agent_run(&conn, "ar1", "w1", live, "2024-01-01T00:00:00Z");
        let out = cleanup_all_merged(&conn);
        assert_eq!(out.cleaned, 0, "{live}");
        assert_eq!(out.kept_for_active_run.len(), 1, "{live}");
        assert_eq!(w1_status(&conn), "active", "{live}");

        conn.execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = 'ar1'",
            [],
        )
        .unwrap();
        assert_eq!(cleanup_all_merged(&conn).cleaned, 1, "{live}");
    }
}

#[test]
fn test_cleanup_keeps_worktree_when_live_run_lookup_fails() {
    let conn = crate::test_helpers::setup_db();
    conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE workflow_runs;")
        .unwrap();
    let out = cleanup_all_merged(&conn);
    assert_eq!(out.cleaned, 0);
    assert_eq!(out.kept_for_active_run.len(), 1);
    assert!(out.kept_for_active_run[0]
        .reason
        .contains("could not check for live runs"));
    assert_eq!(w1_status(&conn), "active");
}

#[test]
fn test_cleanup_keeps_worktree_with_only_a_live_child_workflow_run() {
    let conn = crate::test_helpers::setup_db();
    insert_workflow_run_on_w1(&conn, "parent", "completed");
    insert_workflow_run_on_w1(&conn, "child", "running");
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'parent' WHERE id = 'child'",
        [],
    )
    .unwrap();
    let out = cleanup_all_merged(&conn);
    assert_eq!(out.cleaned, 0);
    assert_eq!(out.kept_for_active_run.len(), 1);
    assert!(out.kept_for_active_run[0].reason.contains("child"));
    assert_eq!(w1_status(&conn), "active");
}

// -----------------------------------------------------------------------
// worktree.created / worktree.removed hook events
// -----------------------------------------------------------------------

fn hook_config(on: &str, run: String) -> Config {
    let mut config = Config::default();
    config
        .notify
        .hooks
        .push(crate::config::HookConfig::shell(on, run));
    config
}

/// A hook that appends `KEY=value` lines for every `RUNKON_NOTIFY_FIELD_*` plus a `--` separator.
fn recording_hook(on: &str, out: &Path) -> Config {
    hook_config(
        on,
        format!(
            "env | grep RUNKON_NOTIFY_FIELD_ >> {0}; echo -- >> {0}",
            out.display()
        ),
    )
}

fn merged_pr_7(
    _: &str,
    branches: &[String],
) -> std::collections::HashMap<String, crate::github::MergedPr> {
    branches
        .iter()
        .map(|b| {
            (
                b.clone(),
                crate::github::MergedPr {
                    number: Some(7),
                    ..Default::default()
                },
            )
        })
        .collect()
}

#[test]
fn test_cleanup_fires_worktree_removed_once_with_fields() {
    let (_tmp, conn) = setup_cleanup_db();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out.txt");
    let config = recording_hook("worktree.removed", &out);
    let mgr = WorktreeManager::new(&conn, &config);

    let cleaned = mgr
        .cleanup_merged_worktrees_with_merge_check(None, merged_pr_7, |_, _| Ok(()))
        .unwrap()
        .cleaned;
    assert_eq!(cleaned, 1);

    let text = fs::read_to_string(&out).unwrap();
    assert_eq!(text.matches("--\n").count(), 1, "fired once: {text}");
    for key in [
        "RUNKON_NOTIFY_FIELD_REPO_SLUG=test-repo",
        "RUNKON_NOTIFY_FIELD_BRANCH=feat/test",
        "RUNKON_NOTIFY_FIELD_PR_NUMBER=7",
        "RUNKON_NOTIFY_FIELD_REASON=merged",
        "RUNKON_NOTIFY_FIELD_PATH=",
        "RUNKON_NOTIFY_FIELD_WORKTREE_SLUG=",
        "RUNKON_NOTIFY_FIELD_BASE_BRANCH=",
    ] {
        assert!(text.contains(key), "missing {key} in {text}");
    }

    // A later purge of the same record doesn't announce it again.
    mgr.purge("test-repo", None).unwrap();
    assert_eq!(fs::read_to_string(&out).unwrap().matches("--\n").count(), 1);
}

#[test]
fn test_cleanup_continues_when_worktree_hook_fails() {
    let conn = crate::test_helpers::setup_db();
    let config = hook_config("worktree.removed", "exit 1".into());
    let mgr = WorktreeManager::new(&conn, &config);

    let cleaned = mgr
        .cleanup_merged_worktrees_with_merge_check(None, merged_pr_7, |_, _| Ok(()))
        .unwrap()
        .cleaned;
    assert_eq!(cleaned, 1);
    let status: String = conn
        .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |r| {
            r.get("status")
        })
        .unwrap();
    assert_eq!(status, "merged");
}

#[test]
fn test_purge_backfills_removed_event_with_reason_deleted() {
    let conn = crate::test_helpers::setup_db();
    conn.execute(
        "UPDATE worktrees SET status = 'abandoned', completed_at = '2024-06-01T00:00:00Z' WHERE id = 'w1'",
        [],
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out.txt");
    let config = recording_hook("worktree.removed", &out);
    let mgr = WorktreeManager::new(&conn, &config);

    assert_eq!(mgr.purge("test-repo", None).unwrap(), 1);
    let text = fs::read_to_string(&out).unwrap();
    assert_eq!(text.matches("--\n").count(), 1);
    assert!(text.contains("RUNKON_NOTIFY_FIELD_REASON=deleted"));
}

#[test]
fn test_create_fires_worktree_created() {
    let (tmp, remote, local) = setup_repo_with_remote();
    let conn = crate::test_helpers::setup_db();
    let out = tmp.path().join("created.txt");
    let mut config = recording_hook("worktree.created", &out);
    config.general.workspace_root = tmp.path().to_path_buf();
    crate::repo::RepoManager::new(&conn, &config)
        .register(
            "myrepo",
            local.to_str().unwrap(),
            remote.to_str().unwrap(),
            Some(tmp.path().join("workspaces/myrepo").to_str().unwrap()),
        )
        .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);
    let (wt, _) = mgr
        .create("myrepo", "feat-9-thing", Default::default())
        .unwrap();

    let text = fs::read_to_string(&out).unwrap();
    assert!(
        text.contains("RUNKON_NOTIFY_FIELD_REPO_SLUG=myrepo"),
        "{text}"
    );
    assert!(text.contains("RUNKON_NOTIFY_FIELD_WORKTREE_SLUG=feat-9-thing"));
    assert!(text.contains(&format!("RUNKON_NOTIFY_FIELD_PATH={}", wt.path)));
    assert!(text.contains("RUNKON_NOTIFY_FIELD_BRANCH=feat/9-thing"));
}

#[test]
fn test_delete_unmerged_worktree_fires_removed_with_reason_abandoned() {
    let conn = crate::test_helpers::setup_db();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out.txt");
    let config = recording_hook("worktree.removed", &out);
    let mgr = WorktreeManager::new(&conn, &config);

    let wt = mgr
        .delete_with_merge_check("test-repo", "feat-test", |_, _| None)
        .unwrap();
    assert_eq!(wt.status, WorktreeStatus::Abandoned);

    let text = fs::read_to_string(&out).unwrap();
    assert_eq!(text.matches("--\n").count(), 1, "fired once: {text}");
    assert!(
        text.contains("RUNKON_NOTIFY_FIELD_REASON=abandoned"),
        "{text}"
    );
    assert!(
        text.contains("RUNKON_NOTIFY_FIELD_REPO_SLUG=test-repo"),
        "{text}"
    );
}

/// A ticketless worktree whose branch has a merged PR (a squash merge git can't see)
/// is marked merged, and the event carries the PR number (#3917).
#[test]
fn test_delete_ticketless_worktree_with_merged_pr_is_merged() {
    let conn = crate::test_helpers::setup_db();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out.txt");
    let config = recording_hook("worktree.removed", &out);
    let mgr = WorktreeManager::new(&conn, &config);

    let wt = mgr
        .delete_with_merge_check("test-repo", "feat-test", |remote_url, branch| {
            assert_eq!(remote_url, "https://github.com/test/repo.git");
            assert_eq!(branch, "feat/test");
            Some(crate::github::MergedPr {
                merged_at: "2024-06-01T00:00:00Z".into(),
                number: Some(7),
                ..Default::default()
            })
        })
        .unwrap();
    assert_eq!(wt.status, WorktreeStatus::Merged);

    let text = fs::read_to_string(&out).unwrap();
    assert_eq!(text.matches("--\n").count(), 1, "fired once: {text}");
    assert!(text.contains("RUNKON_NOTIFY_FIELD_REASON=merged"), "{text}");
    assert!(text.contains("RUNKON_NOTIFY_FIELD_PR_NUMBER=7"), "{text}");
}

/// A PR merged before the worktree was created belongs to an earlier use of the
/// branch name, so it doesn't make this worktree merged (#3917).
#[test]
fn test_delete_ignores_pr_merged_before_worktree_was_created() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let mgr = WorktreeManager::new(&conn, &config);

    let wt = mgr
        .delete_with_merge_check("test-repo", "feat-test", |_, _| {
            Some(crate::github::MergedPr {
                merged_at: "2023-06-01T00:00:00Z".into(),
                number: Some(7),
                ..Default::default()
            })
        })
        .unwrap();
    assert_eq!(wt.status, WorktreeStatus::Abandoned);
}

/// Without a merged PR, a branch merged into the worktree's base branch (a release
/// branch, not the default branch) still counts as merged (#3917).
#[test]
fn test_delete_branch_merged_into_base_branch_is_merged() {
    assert_eq!(
        delete_release_based_worktree_merged_into("release/1.0"),
        WorktreeStatus::Merged
    );
}

/// The default branch still counts when the worktree has a base branch the work
/// never reached (#3917).
#[test]
fn test_delete_branch_merged_into_default_branch_only_is_merged() {
    assert_eq!(
        delete_release_based_worktree_merged_into("main"),
        WorktreeStatus::Merged
    );
}

/// Delete a worktree whose base branch is `release/1.0` and whose work was merged
/// into `target` only, with no merged PR, and return the recorded status.
fn delete_release_based_worktree_merged_into(target: &str) -> WorktreeStatus {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "base-merged");
    let repo = crate::repo::RepoManager::new(&conn, &config)
        .get_by_slug("base-merged")
        .unwrap();

    git(&["branch", "release/1.0", "main"], &local);
    let branch = "feat/rel-fix";
    let wt_path = tmp.path().join("workspaces/base-merged/feat-rel-fix");
    let wt_str = wt_path.to_str().unwrap();
    git(
        &["worktree", "add", wt_str, "-b", branch, "release/1.0"],
        &local,
    );
    git(&["config", "user.email", "test@test.com"], &wt_path);
    git(&["config", "user.name", "Test"], &wt_path);
    fs::write(wt_path.join("fix.txt"), "fix").unwrap();
    git(&["add", "fix.txt"], &wt_path);
    git(&["commit", "-m", "fix"], &wt_path);

    // Merge into `target` only; the other branch never sees the commit.
    git(&["checkout", target], &local);
    git(&["merge", "--no-ff", "-m", "merge fix", branch], &local);
    git(&["checkout", "main"], &local);

    insert_worktree_row(&conn, "wt-rel", &repo.id, "feat-rel-fix", branch, wt_str);
    conn.execute(
        "UPDATE worktrees SET base_branch = 'release/1.0' WHERE id = 'wt-rel'",
        [],
    )
    .unwrap();
    let mgr = WorktreeManager::new(&conn, &config);

    mgr.delete_with_merge_check("base-merged", "feat-rel-fix", |_, _| None)
        .unwrap()
        .status
}

// ---- ticket resolution and rollback in create() / adopt() (#3712) ----

/// Register a repo with a real git remote and give it ticket #42.
/// Returns (TempDir, local clone path, repo_id, ticket ULID).
fn setup_repo_with_ticket(
    conn: &Connection,
    config: &Config,
    slug: &str,
) -> (TempDir, std::path::PathBuf, String, String) {
    let (tmp, _remote, local) = setup_repo_and_register(conn, config, slug);
    let repo = crate::repo::RepoManager::new(conn, config)
        .get_by_slug(slug)
        .unwrap();
    let syncer = crate::tickets::TicketSyncer::new(conn);
    syncer
        .upsert_tickets(
            &repo.id,
            &[crate::test_helpers::make_ticket("42", "Issue 42")],
        )
        .unwrap();
    let ticket_ulid = syncer.get_by_source_id(&repo.id, "42").unwrap().id;
    (tmp, local, repo.id, ticket_ulid)
}

fn worktree_list(local: &Path) -> String {
    let out = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(local)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn create_with_ticket(
    mgr: &WorktreeManager,
    slug: &str,
    name: &str,
    ticket: &str,
) -> crate::error::Result<(Worktree, Vec<String>)> {
    mgr.create(
        slug,
        name,
        WorktreeCreateOptions {
            ticket_id: Some(ticket.to_string()),
            ..Default::default()
        },
    )
}

#[test]
fn test_create_links_ticket_by_issue_number_hash_or_ulid() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (_tmp, _local, _repo_id, ulid) = setup_repo_with_ticket(&conn, &config, "tkt-link");
    let mgr = WorktreeManager::new(&conn, &config);

    for (name, spec) in [
        ("fix-42-by-number", "42".to_string()),
        ("fix-42-by-hash", "#42".to_string()),
        ("fix-42-by-ulid", ulid.clone()),
    ] {
        let (wt, _) = create_with_ticket(&mgr, "tkt-link", name, &spec)
            .unwrap_or_else(|e| panic!("create with ticket {spec} failed: {e}"));
        assert_eq!(wt.ticket_id.as_deref(), Some(ulid.as_str()), "spec {spec}");
        let stored: Option<String> = conn
            .query_row(
                "SELECT ticket_id FROM worktrees WHERE id = ?1",
                [&wt.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some(ulid.as_str()), "spec {spec}");
    }
}

#[test]
fn test_create_unknown_ticket_changes_nothing() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, local, _repo_id, _ulid) = setup_repo_with_ticket(&conn, &config, "tkt-unknown");
    let mgr = WorktreeManager::new(&conn, &config);
    let before = worktree_list(&local);

    let err = create_with_ticket(&mgr, "tkt-unknown", "fix-999-nope", "999")
        .unwrap_err()
        .to_string();
    assert!(err.contains("no ticket 999 in tkt-unknown"), "{err}");
    assert!(err.contains("conductor tickets sync tkt-unknown"), "{err}");

    assert!(!git_helpers::branch_exists(
        local.to_str().unwrap(),
        "fix/999-nope"
    ));
    assert!(!tmp
        .path()
        .join("workspaces/tkt-unknown/fix-999-nope")
        .exists());
    assert_eq!(worktree_list(&local), before);
}

#[test]
fn test_create_refuses_unsafe_names_and_changes_nothing() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "unsafe-name");
    let mgr = WorktreeManager::new(&conn, &config);
    let worktrees_before = worktree_list(&local);
    let branches = || {
        let out = Command::new("git")
            .args(["branch", "--list"])
            .current_dir(&local)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let branches_before = branches();

    for (name, rejected) in [
        ("fix-x#(id)", "'#'"),
        ("fix-a;b", "';'"),
        ("fix-$(id)", "'$'"),
        ("fix-a b", "' '"),
        ("fix/ed-418-foo", "'/'"),
        ("feat-a/b", "'/'"),
        ("x/../../../y", "'/'"),
        ("a//b", "'/'"),
        ("/", "'/'"),
        (".", "relative path"),
        ("..", "relative path"),
    ] {
        for from_pr in [None, Some(7)] {
            let opts = WorktreeCreateOptions {
                from_pr,
                ..Default::default()
            };
            let err = mgr.create("unsafe-name", name, opts).unwrap_err();
            assert!(
                matches!(err, ConductorError::InvalidInput(_)),
                "{name} {from_pr:?}: {err:?}"
            );
            assert!(
                err.to_string().contains(rejected),
                "{name} {from_pr:?}: {err}"
            );
        }
    }

    assert_eq!(worktree_list(&local), worktrees_before);
    assert_eq!(branches(), branches_before);
    let dirs = fs::read_dir(tmp.path().join("workspaces/unsafe-name"))
        .unwrap()
        .count();
    assert_eq!(dirs, 0);
    // Only the fixture's own row, in another repo.
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktrees", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn test_safe_worktree_names_are_accepted() {
    use super::manager::ensure_safe_worktree_name;
    let from_ticket =
        worktree_name_for_ticket("12", "Crash: `#(id)` & $HOME; \"quoted\" (über) 100%!");
    for name in [
        "fix-1-thing",
        "release-0.4.2",
        "feat-a_b+c@2",
        "feat-12-é",
        from_ticket.as_str(),
    ] {
        assert!(ensure_safe_worktree_name(name).is_ok(), "{name}");
    }
}

#[test]
fn test_name_with_a_slash_suggests_the_name_to_use() {
    use super::manager::ensure_safe_worktree_name;
    for (name, suggestion) in [
        ("fix/ed-418-foo", "fix-ed-418-foo"),
        ("x/../../../y", "x-y"),
        ("a//b/", "a-b"),
    ] {
        let err = ensure_safe_worktree_name(name).unwrap_err().to_string();
        assert!(err.contains(&format!("use {suggestion:?}")), "{err}");
    }
    // Nothing usable is left, or the result would be refused too.
    for name in ["/", "../..", "fix/a b"] {
        let err = ensure_safe_worktree_name(name).unwrap_err().to_string();
        assert!(err.contains("use only letters"), "{err}");
    }
}

/// Worktrees made before `/` was refused keep working (#3793).
#[test]
fn test_existing_worktree_with_a_slash_is_listed_and_deleted() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, _remote, local) = setup_repo_and_register(&conn, &config, "slash-name");
    let repo = crate::repo::RepoManager::new(&conn, &config)
        .get_by_slug("slash-name")
        .unwrap();
    let slug = "feat-fix/ed-418-x";
    let branch = "feat/fix/ed-418-x";
    let wt_path = tmp.path().join("workspaces/slash-name").join(slug);
    let wt_str = wt_path.to_str().unwrap();
    git(&["worktree", "add", wt_str, "-b", branch], &local);
    insert_worktree_row(&conn, "wt-slash", &repo.id, slug, branch, wt_str);
    let mgr = WorktreeManager::new(&conn, &config);

    let listed = mgr.list(Some("slash-name"), true).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].slug, slug);
    assert_eq!(
        mgr.get_by_slug_or_branch(&repo.id, slug).unwrap().id,
        "wt-slash"
    );

    let deleted = mgr.delete("slash-name", slug).unwrap();
    assert!(deleted.status.is_done());
    assert!(!wt_path.exists());
    assert!(mgr.list(Some("slash-name"), true).unwrap().is_empty());
}

#[test]
fn test_create_rejects_ticket_ulid_of_another_repo() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (_tmp_a, _local_a, _repo_a, other_ulid) =
        setup_repo_with_ticket(&conn, &config, "tkt-repo-a");
    let (tmp_b, local_b, _repo_b, _ulid_b) = setup_repo_with_ticket(&conn, &config, "tkt-repo-b");
    let mgr = WorktreeManager::new(&conn, &config);

    let err = create_with_ticket(&mgr, "tkt-repo-b", "fix-42-wrong-repo", &other_ulid)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no ticket"), "{err}");
    assert!(!git_helpers::branch_exists(
        local_b.to_str().unwrap(),
        "fix/42-wrong-repo"
    ));
    assert!(!tmp_b
        .path()
        .join("workspaces/tkt-repo-b/fix-42-wrong-repo")
        .exists());
}

#[test]
fn test_create_rolls_back_git_state_when_insert_fails() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, local, _repo_id, ulid) = setup_repo_with_ticket(&conn, &config, "tkt-rollback");
    let mgr = WorktreeManager::new(&conn, &config);
    let wt_dir = tmp.path().join("workspaces/tkt-rollback/fix-42-rollback");

    // Simulate a failure after the git steps: the worktrees INSERT aborts.
    conn.execute_batch(
        "CREATE TRIGGER fail_wt BEFORE INSERT ON worktrees \
         BEGIN SELECT RAISE(ABORT, 'simulated insert failure'); END;",
    )
    .unwrap();

    let err = create_with_ticket(&mgr, "tkt-rollback", "fix-42-rollback", "42")
        .unwrap_err()
        .to_string();
    assert!(err.contains("simulated insert failure"), "{err}");

    assert!(
        !git_helpers::branch_exists(local.to_str().unwrap(), "fix/42-rollback"),
        "branch should be deleted on rollback"
    );
    assert!(!wt_dir.exists(), "worktree directory should be removed");
    assert!(
        !worktree_list(&local).contains("fix-42-rollback"),
        "git should no longer list the worktree"
    );

    // A retry starts clean.
    conn.execute_batch("DROP TRIGGER fail_wt;").unwrap();
    let (wt, _) = create_with_ticket(&mgr, "tkt-rollback", "fix-42-rollback", "42")
        .expect("retry after rollback should succeed");
    assert_eq!(wt.ticket_id.as_deref(), Some(ulid.as_str()));
    assert!(wt_dir.exists());
}

#[test]
fn test_adopt_links_ticket_by_issue_number() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let (tmp, local, _repo_id, ulid) = setup_repo_with_ticket(&conn, &config, "tkt-adopt");
    let wt_path = tmp.path().join("workspaces/tkt-adopt/fix-42-adopt");
    git(
        &[
            "worktree",
            "add",
            wt_path.to_str().unwrap(),
            "-b",
            "fix/42-adopt",
        ],
        &local,
    );
    let mgr = WorktreeManager::new(&conn, &config);

    let err = mgr
        .adopt(
            "tkt-adopt",
            &wt_path,
            WorktreeAdoptOptions {
                ticket_id: Some("999".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("no ticket 999 in tkt-adopt"), "{err}");
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM worktrees WHERE slug = 'fix-42-adopt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "a failed adopt must not insert a row");

    let wt = mgr
        .adopt(
            "tkt-adopt",
            &wt_path,
            WorktreeAdoptOptions {
                ticket_id: Some("42".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(wt.ticket_id.as_deref(), Some(ulid.as_str()));
}

// ---- release worktrees cleaned up after their release PR merges (#4138) ----

/// The release worktree's creation time (conductor's `to_rfc3339` form), and times on either
/// side of it. The initial commit from `setup_repo_with_remote` is made now, before 2030.
const REL_CREATED: &str = "2030-01-01T00:00:00+00:00";
const REL_COMMITTED: &str = "2030-01-02T00:00:00Z";
const REL_MERGED: &str = "2030-01-03T00:00:00Z";
const REL_BASE: &str = "release/1.0.0";
const REL_BRANCH: &str = "chore/release-1.0.0";
const REL_SLUG: &str = "chore-release-1.0.0";

/// Run git with the author and committer dates set to `date`.
fn git_dated(args: &[&str], dir: &Path, date: &str) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn has_branch(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .status()
        .unwrap()
        .success()
}

struct ReleaseWorktree {
    tmp: TempDir,
    local: std::path::PathBuf,
    wt_path: std::path::PathBuf,
    repo_id: String,
}

/// Register repo `rel` (default branch `main`), cut `release/1.0.0` from `main` and a worktree
/// on `chore/release-1.0.0` from it, recorded as created at [`REL_CREATED`]. With `commit`, the
/// worktree makes the version commit at [`REL_COMMITTED`].
fn setup_release_worktree(conn: &Connection, config: &Config, commit: bool) -> ReleaseWorktree {
    let (tmp, _remote, local) = setup_repo_and_register(conn, config, "rel");
    let repo_id = crate::repo::RepoManager::new(conn, config)
        .get_by_slug("rel")
        .unwrap()
        .id;
    git(&["branch", REL_BASE, "main"], &local);
    let wt_path = tmp.path().join("workspaces/rel").join(REL_SLUG);
    let wt_str = wt_path.to_str().unwrap().to_string();
    git(
        &["worktree", "add", &wt_str, "-b", REL_BRANCH, REL_BASE],
        &local,
    );
    git(&["config", "user.email", "test@test.com"], &wt_path);
    git(&["config", "user.name", "Test"], &wt_path);
    if commit {
        fs::write(wt_path.join("VERSION"), "1.0.0").unwrap();
        git(&["add", "VERSION"], &wt_path);
        git_dated(&["commit", "-m", "release: 1.0.0"], &wt_path, REL_COMMITTED);
    }
    insert_worktree_row(conn, "wt-rel", &repo_id, REL_SLUG, REL_BRANCH, &wt_str);
    conn.execute(
        "UPDATE worktrees SET base_branch = :base, created_at = :created WHERE id = 'wt-rel'",
        named_params! { ":base": REL_BASE, ":created": REL_CREATED },
    )
    .unwrap();
    ReleaseWorktree {
        tmp,
        local,
        wt_path,
        repo_id,
    }
}

fn wt_rel_status(conn: &Connection) -> String {
    conn.query_row(
        "SELECT status FROM worktrees WHERE id = 'wt-rel'",
        [],
        |row| row.get("status"),
    )
    .unwrap()
}

/// A merged PR 42 with head `branch` at `head_oid`, merged at `merged_at`.
fn release_pr(
    branch: &'static str,
    head_oid: String,
    merged_at: &'static str,
) -> impl Fn(&str, &[String]) -> std::collections::HashMap<String, crate::github::MergedPr> {
    move |_, branches| {
        branches
            .iter()
            .filter(|b| b.as_str() == branch)
            .map(|b| {
                (
                    b.clone(),
                    crate::github::MergedPr {
                        merged_at: merged_at.into(),
                        head_oid: head_oid.clone(),
                        number: Some(42),
                    },
                )
            })
            .collect()
    }
}

fn no_merged_prs(
    _: &str,
    _: &[String],
) -> std::collections::HashMap<String, crate::github::MergedPr> {
    std::collections::HashMap::new()
}

fn cleanup_rel(
    conn: &Connection,
    config: &Config,
    merge_check: impl Fn(&str, &[String]) -> std::collections::HashMap<String, crate::github::MergedPr>,
) -> super::MergedCleanup {
    WorktreeManager::new(conn, config)
        .cleanup_merged_worktrees_with_merge_check(Some("rel"), merge_check, |_, _| Ok(()))
        .unwrap()
}

/// A release worktree whose commit is the release PR's head is removed and recorded as
/// merged with the PR's number, however `main` got the commit; only its own branch goes.
#[test]
fn test_cleanup_removes_release_worktree_after_release_pr_merges() {
    for mode in ["rebase", "merge", "squash"] {
        let conn = crate::test_helpers::setup_db();
        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join("out.txt");
        let config = recording_hook("worktree.removed", &out);
        let rel = setup_release_worktree(&conn, &config, true);
        let head = rev_parse(&rel.wt_path, "HEAD");

        // The release commit lands on `main` with a different SHA, or under a merge commit.
        match mode {
            "rebase" => git(&["cherry-pick", &head], &rel.local),
            "merge" => git(
                &["merge", "--no-ff", "-m", "merge release", &head],
                &rel.local,
            ),
            _ => {
                git(&["merge", "--squash", &head], &rel.local);
                git(&["commit", "-m", "release: 1.0.0 (#42)"], &rel.local);
            }
        }

        let result = cleanup_rel(&conn, &config, release_pr(REL_BASE, head, REL_MERGED));
        assert_eq!(result.cleaned, 1, "{mode}");
        assert_eq!(wt_rel_status(&conn), "merged", "{mode}");
        assert!(!rel.wt_path.exists(), "{mode}");
        assert!(!has_branch(&rel.local, REL_BRANCH), "{mode}");
        assert!(has_branch(&rel.local, REL_BASE), "{mode}: base branch kept");

        let text = fs::read_to_string(&out).unwrap();
        assert_eq!(text.matches("--\n").count(), 1, "{mode}: {text}");
        assert!(
            text.contains("RUNKON_NOTIFY_FIELD_PR_NUMBER=42"),
            "{mode}: {text}"
        );
        assert!(
            text.contains("RUNKON_NOTIFY_FIELD_REASON=merged"),
            "{mode}: {text}"
        );
    }
}

/// What the `release` workflow's `delete-release-branch` step leaves (#4783): the worktree's
/// HEAD was pushed to `release/1.0.0`, and the branch is then gone from the remote and from
/// the registered checkout.
fn push_then_delete_release_branch(rel: &ReleaseWorktree) {
    git(
        &[
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/{REL_BASE}"),
        ],
        &rel.wt_path,
    );
    git(&["push", "-q", "origin", "--delete", REL_BASE], &rel.local);
    git(&["fetch", "-q", "--prune", "origin"], &rel.local);
    git(&["branch", "-D", REL_BASE], &rel.local);
    assert!(!has_branch(&rel.local, REL_BASE));
}

/// With the release branch deleted on the remote and locally after a rebase merge, the
/// release commits are on no branch anywhere: the cleanup still removes the release
/// worktree, matched by the release PR's head commit (#4783).
#[test]
fn test_cleanup_removes_release_worktree_whose_release_branch_is_gone() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    let head = rev_parse(&rel.wt_path, "HEAD");
    git(&["cherry-pick", &head], &rel.local);
    push_then_delete_release_branch(&rel);

    let result = cleanup_rel(&conn, &config, release_pr(REL_BASE, head, REL_MERGED));
    assert_eq!(result.cleaned, 1);
    assert_eq!(wt_rel_status(&conn), "merged");
    assert!(!rel.wt_path.exists());
    assert!(!has_branch(&rel.local, REL_BRANCH));
}

/// With the release branch gone too, a release worktree with a commit beyond the merged
/// PR's head is still kept (#4783).
#[test]
fn test_cleanup_keeps_release_worktree_with_extra_commit_when_its_branch_is_gone() {
    assert_release_worktree_kept(
        "extra commit, release branch gone",
        true,
        |_, rel| {
            let pr_head = rev_parse(&rel.wt_path, "HEAD");
            git(&["cherry-pick", &pr_head], &rel.local);
            push_then_delete_release_branch(rel);
            fs::write(rel.wt_path.join("extra.txt"), "extra").unwrap();
            git(&["add", "extra.txt"], &rel.wt_path);
            git(&["commit", "-m", "extra"], &rel.wt_path);
            pr_head
        },
        REL_MERGED,
    );
}

/// Run one pass over a release-based worktree that must stay active and on disk.
fn assert_release_worktree_kept(
    case: &str,
    commit: bool,
    prepare: impl Fn(&Connection, &ReleaseWorktree) -> String,
    merged_at: &'static str,
) {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, commit);
    let pr_head = prepare(&conn, &rel);
    let result = cleanup_rel(&conn, &config, release_pr(REL_BASE, pr_head, merged_at));
    assert_eq!(result.cleaned, 0, "{case}");
    assert_eq!(wt_rel_status(&conn), "active", "{case}");
    assert!(rel.wt_path.exists(), "{case}");
    assert!(has_branch(&rel.local, REL_BRANCH), "{case}");
}

#[test]
fn test_cleanup_keeps_ticket_worktree_cut_from_merged_release_branch() {
    // No commit of its own: HEAD is the release branch tip, made before the worktree.
    assert_release_worktree_kept(
        "no own commit",
        false,
        |_, rel| rev_parse(&rel.wt_path, "HEAD"),
        REL_MERGED,
    );
    // A commit beyond the PR's head.
    assert_release_worktree_kept(
        "extra commit",
        true,
        |_, rel| {
            let pr_head = rev_parse(&rel.wt_path, "HEAD");
            fs::write(rel.wt_path.join("extra.txt"), "extra").unwrap();
            git(&["add", "extra.txt"], &rel.wt_path);
            git(&["commit", "-m", "extra"], &rel.wt_path);
            pr_head
        },
        REL_MERGED,
    );
    // Uncommitted changes.
    assert_release_worktree_kept(
        "uncommitted changes",
        true,
        |_, rel| {
            fs::write(rel.wt_path.join("VERSION"), "1.0.1").unwrap();
            rev_parse(&rel.wt_path, "HEAD")
        },
        REL_MERGED,
    );
    // The PR merged before the worktree was created.
    assert_release_worktree_kept(
        "merged before creation",
        true,
        |_, rel| rev_parse(&rel.wt_path, "HEAD"),
        "2029-12-31T00:00:00Z",
    );
}

/// A main-based worktree whose base is the default branch isn't matched by a merged PR
/// whose head is `main`.
#[test]
fn test_cleanup_ignores_merged_pr_on_default_branch_base() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    conn.execute(
        "UPDATE worktrees SET base_branch = 'main' WHERE id = 'wt-rel'",
        [],
    )
    .unwrap();
    let head = rev_parse(&rel.wt_path, "HEAD");
    let result = cleanup_rel(&conn, &config, release_pr("main", head, REL_MERGED));
    assert_eq!(result.cleaned, 0);
    assert_eq!(wt_rel_status(&conn), "active");
}

/// A release PR that is open, or closed without a merge, isn't in the merged list.
#[test]
fn test_cleanup_keeps_release_worktree_while_release_pr_is_unmerged() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    let result = cleanup_rel(&conn, &config, no_merged_prs);
    assert_eq!(result.cleaned, 0);
    assert_eq!(wt_rel_status(&conn), "active");
    assert!(rel.wt_path.exists());
}

/// The release run is still live when its PR merges: the worktree stays until a later pass
/// after the run ends.
#[test]
fn test_cleanup_keeps_release_worktree_with_live_run_then_removes_it() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    let head = rev_parse(&rel.wt_path, "HEAD");
    insert_agent_run(
        &conn,
        "ar-rel",
        "wt-rel",
        "completed",
        "2030-01-01T00:00:00Z",
    );
    conn.execute(
        "INSERT INTO workflow_runs (id, workflow_name, worktree_id, parent_run_id, status, started_at) \
         VALUES ('wf-rel', 'release', 'wt-rel', 'ar-rel', 'running', '2030-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let result = cleanup_rel(
        &conn,
        &config,
        release_pr(REL_BASE, head.clone(), REL_MERGED),
    );
    assert_eq!(result.cleaned, 0);
    assert_eq!(result.kept_for_active_run.len(), 1);
    assert_eq!(result.kept_for_active_run[0].branch, REL_BRANCH);
    assert_eq!(wt_rel_status(&conn), "active");
    assert!(rel.wt_path.exists());

    conn.execute(
        "UPDATE workflow_runs SET status = 'completed' WHERE id = 'wf-rel'",
        [],
    )
    .unwrap();
    let result = cleanup_rel(&conn, &config, release_pr(REL_BASE, head, REL_MERGED));
    assert_eq!(result.cleaned, 1);
    assert_eq!(wt_rel_status(&conn), "merged");
    assert!(!rel.wt_path.exists());
}

/// The base branches join the one lookup per remote, each listed once.
#[test]
fn test_cleanup_looks_up_base_branches_in_the_one_call_per_remote() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    // A second worktree on the same release branch.
    insert_worktree_row(
        &conn,
        "wt-other",
        &rel.repo_id,
        "feat-other",
        "feat/other",
        rel.tmp
            .path()
            .join("workspaces/rel/feat-other")
            .to_str()
            .unwrap(),
    );
    conn.execute(
        "UPDATE worktrees SET base_branch = :base WHERE id = 'wt-other'",
        named_params! { ":base": REL_BASE },
    )
    .unwrap();
    let head = rev_parse(&rel.wt_path, "HEAD");
    let stub = release_pr(REL_BASE, head, REL_MERGED);
    let calls: std::cell::RefCell<Vec<(String, Vec<String>)>> = Default::default();

    let result = cleanup_rel(&conn, &config, |remote: &str, branches: &[String]| {
        calls
            .borrow_mut()
            .push((remote.to_string(), branches.to_vec()));
        stub(remote, branches)
    });

    let calls = calls.into_inner();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let mut branches = calls[0].1.clone();
    branches.sort();
    assert_eq!(
        branches,
        ["chore/release-1.0.0", "feat/other", "release/1.0.0"]
    );
    assert_eq!(result.cleaned, 1);
}

/// A delete by hand of a release worktree whose PR merged records `merged` with the PR's
/// number, though the rebased commits on `main` have other SHAs.
#[test]
fn test_delete_release_worktree_after_release_pr_merges_is_merged() {
    let conn = crate::test_helpers::setup_db();
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("out.txt");
    let config = recording_hook("worktree.removed", &out);
    let rel = setup_release_worktree(&conn, &config, true);
    let head = rev_parse(&rel.wt_path, "HEAD");
    git(&["cherry-pick", &head], &rel.local);

    let wt = WorktreeManager::new(&conn, &config)
        .delete_with_merge_check("rel", REL_SLUG, |_, branch| {
            (branch == REL_BASE).then(|| crate::github::MergedPr {
                merged_at: REL_MERGED.into(),
                head_oid: head.clone(),
                number: Some(42),
            })
        })
        .unwrap();
    assert_eq!(wt.status, WorktreeStatus::Merged);
    assert!(has_branch(&rel.local, REL_BASE));

    let text = fs::read_to_string(&out).unwrap();
    assert!(text.contains("RUNKON_NOTIFY_FIELD_REASON=merged"), "{text}");
    assert!(text.contains("RUNKON_NOTIFY_FIELD_PR_NUMBER=42"), "{text}");
}

/// With its directory already gone, a release worktree's HEAD is read from its branch in the
/// main repo, so it is still recorded as merged and only its own branch is deleted.
#[test]
fn test_cleanup_removes_release_worktree_with_missing_directory() {
    let conn = crate::test_helpers::setup_db();
    let config = Config::default();
    let rel = setup_release_worktree(&conn, &config, true);
    let head = rev_parse(&rel.wt_path, "HEAD");
    fs::remove_dir_all(&rel.wt_path).unwrap();

    let result = cleanup_rel(&conn, &config, release_pr(REL_BASE, head, REL_MERGED));
    assert_eq!(result.cleaned, 1);
    assert_eq!(wt_rel_status(&conn), "merged");
    assert!(!has_branch(&rel.local, REL_BRANCH));
    assert!(has_branch(&rel.local, REL_BASE));
}

// ── One cleanup at a time (#4352) ────────────────────────────────────────────

/// A database file with the repo `r1`, whose clean worktree `wt1` on the pushed branch
/// `feat/done` is at the head of its merged PR.
fn setup_merged_worktree() -> (crate::test_helpers::TestDb, TempDir, Connection, String) {
    let (db, conn) = crate::test_helpers::TestDb::open();
    let (tmp, _, local) = setup_repo_with_remote();
    let folder = tmp.path().join("wt1");
    let folder = folder.to_str().unwrap();
    git(&["worktree", "add", "-b", "feat/done", folder], &local);
    git(&["push", "origin", "feat/done"], &local);
    crate::test_helpers::insert_test_repo(&conn, "r1", "app", local.to_str().unwrap());
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('wt1', 'r1', 'feat-done', 'feat/done', ?1, 'active', '2024-01-01T00:00:00Z')",
        [folder],
    )
    .unwrap();
    let folder = folder.to_string();
    (db, tmp, conn, folder)
}

/// The merged PR of `feat/done`, whose head is the HEAD of `folder`.
fn done_pr(folder: &str) -> std::collections::HashMap<String, crate::github::MergedPr> {
    let pr = crate::github::MergedPr {
        head_oid: crate::test_helpers::git_rev(Path::new(folder), "HEAD"),
        ..Default::default()
    };
    [("feat/done".to_string(), pr)].into()
}

/// Fails on a log line with a warning or an error.
fn no_warnings(lines: &[&str]) -> std::result::Result<(), String> {
    match lines
        .iter()
        .find(|line| line.contains(" WARN ") || line.contains(" ERROR "))
    {
        Some(line) => Err(format!("logged: {line}")),
        None => Ok(()),
    }
}

fn status_of(conn: &Connection, id: &str) -> String {
    conn.query_row("SELECT status FROM worktrees WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
#[tracing_test::traced_test]
fn two_cleanups_at_once_remove_a_worktree_once_and_log_no_error() {
    let (db, tmp, conn, folder) = setup_merged_worktree();
    let prs = done_pr(&folder);
    // Both have read the worktree as active when either goes on.
    let both_looked = std::sync::Barrier::new(2);
    let test_span = tracing::Span::current();

    let cleaned: Vec<usize> = std::thread::scope(|scope| {
        let cleanup = || {
            // The log check sees only what is logged inside the test's span.
            let _in_test = test_span.enter();
            let conn = crate::db::open_database(db.path()).unwrap();
            WorktreeManager::new(&conn, &Config::default())
                .cleanup_merged_worktrees_stubbed(
                    |_, _| {
                        both_looked.wait();
                        prs.clone()
                    },
                    |_, _| Ok(()),
                )
                .unwrap()
                .cleaned
        };
        let threads = [scope.spawn(cleanup), scope.spawn(cleanup)];
        threads.map(|t| t.join().unwrap()).to_vec()
    });

    assert_eq!(cleaned.iter().sum::<usize>(), 1, "{cleaned:?}");
    assert_eq!(status_of(&conn, "wt1"), "merged");
    assert!(!Path::new(&folder).exists());
    let local = tmp.path().join("local");
    assert!(!git_helpers::branch_exists(
        local.to_str().unwrap(),
        "feat/done"
    ));
    assert!(logs_contain("cleaning up worktree"), "the log is read");
    logs_assert(no_warnings);
}

#[test]
#[tracing_test::traced_test]
fn the_reaper_waits_for_a_removal_that_goes_on() {
    let (db, tmp, conn, folder) = setup_merged_worktree();
    let local = tmp.path().join("local");
    // Another process has marked the row and still deletes the folder.
    let lock = cleanup_lock::RepoCleanupLock::acquire(&conn, "r1").unwrap();
    conn.execute(
        "UPDATE worktrees SET status = 'merged', completed_at = '2024-01-02T00:00:00Z'",
        [],
    )
    .unwrap();
    let test_span = tracing::Span::current();

    let reaped = std::thread::scope(|scope| {
        let reaper = scope.spawn(|| {
            let _in_test = test_span.enter();
            let conn = crate::db::open_database(db.path()).unwrap();
            WorktreeManager::new(&conn, &Config::default())
                .reap_stale_worktrees()
                .unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!reaper.is_finished(), "it went on without the lock");
        assert!(Path::new(&folder).exists());
        git_helpers::remove_git_artifacts(local.to_str().unwrap(), &folder, "feat/done", None);
        drop(lock);
        reaper.join().unwrap()
    });

    assert_eq!(reaped, 0);
    logs_assert(no_warnings);
}

#[test]
fn a_cleanup_after_another_finds_the_worktree_gone() {
    let (_db, _tmp, conn, folder) = setup_merged_worktree();
    let prs = done_pr(&folder);
    let config = Config::default();
    let manager = WorktreeManager::new(&conn, &config);
    let clean = || manager.cleanup_merged_worktree_stubbed("wt1", |_, _| prs.clone());

    assert_eq!(clean().unwrap(), MergedWorktreeCleanup::Cleaned);
    assert_eq!(clean().unwrap(), MergedWorktreeCleanup::AlreadyGone);
}

#[test]
fn a_worktree_is_kept_while_the_cleanup_lock_cant_be_taken() {
    let (db, _tmp, conn, folder) = setup_merged_worktree();
    let prs = done_pr(&folder);
    // A file where the lock's folder goes.
    fs::write(db.path().with_file_name("locks"), "").unwrap();

    let done = WorktreeManager::new(&conn, &Config::default())
        .cleanup_merged_worktree_stubbed("wt1", |_, _| prs.clone())
        .unwrap();

    assert!(
        matches!(done, MergedWorktreeCleanup::LockFailed(_)),
        "{done:?}"
    );
    assert_eq!(status_of(&conn, "wt1"), "active");
    assert!(Path::new(&folder).exists());
}
