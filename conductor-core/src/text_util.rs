use std::path::{Path, PathBuf};

// Re-export validate_run_id from runkon-runtimes
pub use runkon_runtimes::text_util::validate_run_id;

/// Slugify a string: lowercase, replace non-alphanumeric chars with hyphens,
/// collapse consecutive hyphens, trim leading/trailing hyphens.
pub(crate) fn slugify(s: &str) -> String {
    let mut slug = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    slug.trim_matches('-').to_string()
}

/// Derive a worktree name from a ticket's source_id and title.
/// Format: `feat-{source_id}-{slug}`, capped at 60 chars on a char boundary,
/// trailing hyphens stripped. The source_id goes through
/// [`source_id_for_worktree_name`](crate::worktree::source_id_for_worktree_name).
pub fn worktree_name_for_ticket(source_id: &str, title: &str) -> String {
    let source_id = crate::worktree::source_id_for_worktree_name(source_id);
    let title_slug = slugify(title);
    let raw = format!("feat-{source_id}-{title_slug}");
    let end = raw.char_indices().nth(60).map_or(raw.len(), |(i, _)| i);
    raw[..end].trim_end_matches('-').to_string()
}

/// Expand a leading `~` in a path string to the user's home directory.
///
/// Returns `Err` with a descriptive message if `~` is present but the home
/// directory cannot be determined. Paths that do not start with `~` are
/// returned unchanged as a `PathBuf`.
pub fn expand_tilde(path: &str) -> Result<PathBuf, String> {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = dirs::home_dir()
            .ok_or_else(|| "cannot expand '~': home directory is unavailable".to_string())?;
        Ok(home.join(rest))
    } else if path == "~" {
        let home = dirs::home_dir()
            .ok_or_else(|| "cannot expand '~': home directory is unavailable".to_string())?;
        Ok(home)
    } else {
        Ok(PathBuf::from(path))
    }
}

/// Returns `true` if `file` is contained within `dir` after canonicalizing both paths.
///
/// This is a defense-in-depth check that detects path traversal (`../`) and symlink
/// escapes by resolving to physical paths before comparing.  Returns `false` when
/// either path cannot be canonicalized (e.g. does not exist on disk).
pub fn path_is_within_dir(dir: &Path, file: &Path) -> bool {
    match (dir.canonicalize(), file.canonicalize()) {
        (Ok(canon_dir), Ok(canon_file)) => canon_file.starts_with(&canon_dir),
        _ => false,
    }
}

/// Returns `true` if `filename` contains no path separators or `..` components.
///
/// This is a defense-in-depth check against path traversal. It does NOT resolve
/// symlinks — symlinks with safe filenames are intentionally allowed, since
/// `.conductor/workflows/` files are commonly symlinked to external sources
/// (e.g., fsm-engine).
fn filename_is_safe(filename: &str) -> bool {
    !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains("..")
        && !filename.is_empty()
}

/// Resolve a `.conductor/<subdir>` directory, preferring `worktree_path` over `repo_path`.
///
/// Returns `Some(path)` for the first existing directory found, or `None` if neither exists.
pub fn resolve_conductor_subdir(
    worktree_path: &str,
    repo_path: &str,
    subdir: &str,
) -> Option<PathBuf> {
    crate::pipeline::local_roots(Path::new(worktree_path), Path::new(repo_path))
        .into_iter()
        .map(|root| root.join(".conductor").join(subdir))
        .find(|dir| dir.is_dir())
}

/// Resolve a `.conductor/<subdir>` directory for a specific file, preferring `worktree_path`
/// over `repo_path`, but only committing to a candidate when the specific file exists there.
///
/// Unlike `resolve_conductor_subdir` (which stops at the first *directory* that exists),
/// this function gates on file existence so that a worktree that has the directory but not
/// the specific file falls through to the repo root.
///
/// Returns `Some(dir)` — the directory containing the file — or `None` if the file
/// is absent from both locations.
pub fn resolve_conductor_subdir_for_file(
    worktree_path: &str,
    repo_path: &str,
    subdir: &str,
    filename: &str,
) -> Option<PathBuf> {
    if !filename_is_safe(filename) {
        return None;
    }
    crate::pipeline::local_roots(Path::new(worktree_path), Path::new(repo_path))
        .into_iter()
        .map(|root| root.join(".conductor").join(subdir))
        .find(|dir| dir.join(filename).exists())
}

/// Truncate a string at a char boundary no greater than `max_bytes`.
pub fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // Walk backwards from max_bytes to find a char boundary
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Truncate `s` to at most `max` bytes (on a char boundary) and append `suffix` when truncated.
pub fn cap_with_suffix(s: &str, max: usize, suffix: &str) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let truncated = truncate_str(s, max);
        let mut out = String::with_capacity(truncated.len() + suffix.len());
        out.push_str(truncated);
        out.push_str(suffix);
        out
    }
}

/// Split a file's content into (frontmatter_yaml, body).
///
/// Returns `None` if the content doesn't start with `---` or has no closing `---`.
pub fn parse_frontmatter(content: &str) -> Option<(&str, &str)> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }
    let after_open = &trimmed[3..];
    let after_open = after_open.strip_prefix('\n').unwrap_or(after_open);
    let close_pos = after_open.find("\n---")?;
    let yaml = &after_open[..close_pos];
    let rest = &after_open[close_pos + 4..]; // skip "\n---"
    let body = rest.strip_prefix('\n').unwrap_or(rest);
    Some((yaml, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ── worktree_name_for_ticket ──────────────────────────────────────────────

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

    // ── validate_run_id ───────────────────────────────────────────────────────

    #[test]
    fn validate_run_id_accepts_ulid() {
        assert!(validate_run_id("01KPNW475XS9WRY2XGPCVXKNRM").is_ok());
    }

    #[test]
    fn validate_run_id_accepts_hyphenated() {
        assert!(validate_run_id("run-01KPNW475XS9WRY2XGPCVXKNRM").is_ok());
    }

    #[test]
    fn validate_run_id_accepts_underscore() {
        assert!(validate_run_id("run_01KPNW475XS9WRY2XGPCVXKNRM").is_ok());
    }

    #[test]
    fn validate_run_id_rejects_empty_string() {
        assert!(validate_run_id("").is_err());
    }

    #[test]
    fn validate_run_id_rejects_slash() {
        assert!(validate_run_id("../../etc/cron.d/payload").is_err());
    }

    #[test]
    fn validate_run_id_rejects_forward_slash() {
        assert!(validate_run_id("run/id").is_err());
    }

    #[test]
    fn validate_run_id_rejects_backslash() {
        assert!(validate_run_id("run\\id").is_err());
    }

    #[test]
    fn validate_run_id_rejects_dotdot_embedded() {
        assert!(validate_run_id("run..id").is_err());
    }

    #[test]
    fn validate_run_id_rejects_null_byte() {
        assert!(validate_run_id("run\0id").is_err());
    }

    #[test]
    fn test_resolve_conductor_subdir_empty_worktree_path() {
        let repo_dir = TempDir::new().unwrap();
        let workflows = repo_dir.path().join(".conductor").join("workflows");
        fs::create_dir_all(&workflows).unwrap();

        // Empty worktree_path must not be resolved; repo_path should be used instead.
        let result = resolve_conductor_subdir("", repo_dir.path().to_str().unwrap(), "workflows");
        assert_eq!(result, Some(workflows));
    }

    #[test]
    fn test_resolve_conductor_subdir_nonempty_worktree_path_preferred() {
        let repo_dir = TempDir::new().unwrap();
        let wt_dir = TempDir::new().unwrap();
        let repo_workflows = repo_dir.path().join(".conductor").join("workflows");
        let wt_workflows = wt_dir.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_workflows).unwrap();
        fs::create_dir_all(&wt_workflows).unwrap();

        // When both exist, worktree_path should be preferred.
        let result = resolve_conductor_subdir(
            wt_dir.path().to_str().unwrap(),
            repo_dir.path().to_str().unwrap(),
            "workflows",
        );
        assert_eq!(result, Some(wt_workflows));
    }

    // ── resolve_conductor_subdir_for_file ──────────────────────────────────

    #[test]
    fn test_resolve_for_file_file_in_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wt_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(wt_dir));
    }

    #[test]
    fn test_resolve_for_file_dir_in_worktree_file_only_in_repo() {
        // The worktree has its own .conductor/, so it is the repo layer and the
        // checkout's copy of the file is not searched (#3568).
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        // Create directory in worktree but NOT the file.
        fs::create_dir_all(wt.path().join(".conductor").join("workflows")).unwrap();
        // Create file only in repo.
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(repo_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_for_file_both_have_file_worktree_wins() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wt_dir = wt.path().join(".conductor").join("workflows");
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(wt_dir.join("deploy.wf"), "wt content").unwrap();
        fs::write(repo_dir.join("deploy.wf"), "repo content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(wt_dir));
    }

    #[test]
    fn test_resolve_for_file_absent_from_both_returns_none() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_for_file_empty_worktree_uses_repo() {
        let repo = TempDir::new().unwrap();
        let repo_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(repo_dir.join("deploy.wf"), "content").unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(result, Some(repo_dir));
    }

    #[test]
    fn test_resolve_for_file_rejects_path_traversal_via_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let wf_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a file outside the workflows directory that traversal would reach.
        fs::write(wt.path().join(".conductor").join("secret.txt"), "secret").unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "../secret.txt",
        );
        assert_eq!(
            result, None,
            "path traversal via ../ in worktree branch must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_for_file_allows_symlink_to_external_target_via_worktree() {
        let wt = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wf_dir = wt.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a target file outside the worktree.
        fs::write(outside.path().join("plan.wf"), "content").unwrap();
        // Symlink from inside worktree workflows/ to outside (standard BSG setup).
        std::os::unix::fs::symlink(outside.path().join("plan.wf"), wf_dir.join("plan.wf")).unwrap();

        let result = resolve_conductor_subdir_for_file(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "workflows",
            "plan.wf",
        );
        assert_eq!(
            result,
            Some(wf_dir),
            "symlink with safe filename to external target must be allowed"
        );
    }

    #[test]
    fn test_resolve_for_file_rejects_path_traversal() {
        let repo = TempDir::new().unwrap();
        let wf_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a file outside the workflows directory that traversal would reach.
        fs::write(repo.path().join(".conductor").join("secret.txt"), "secret").unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "../secret.txt",
        );
        assert_eq!(result, None, "path traversal via ../ must be rejected");
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_for_file_allows_symlink_to_external_target() {
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wf_dir = repo.path().join(".conductor").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        // Create a target file outside the repo.
        fs::write(outside.path().join("deploy.wf"), "content").unwrap();
        // Symlink from inside workflows/ to outside (standard BSG setup).
        std::os::unix::fs::symlink(outside.path().join("deploy.wf"), wf_dir.join("deploy.wf"))
            .unwrap();

        let result = resolve_conductor_subdir_for_file(
            "",
            repo.path().to_str().unwrap(),
            "workflows",
            "deploy.wf",
        );
        assert_eq!(
            result,
            Some(wf_dir),
            "symlink with safe filename to external target must be allowed"
        );
    }

    // ── path_is_within_dir ────────────────────────────────────────────────

    #[test]
    fn test_path_is_within_dir_child() {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join("child.txt");
        fs::write(&child, "data").unwrap();
        assert!(path_is_within_dir(dir.path(), &child));
    }

    #[test]
    fn test_path_is_within_dir_nested_child() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("file.txt");
        fs::write(&file, "data").unwrap();
        assert!(path_is_within_dir(dir.path(), &file));
    }

    #[test]
    fn test_path_is_within_dir_same_dir() {
        let dir = TempDir::new().unwrap();
        assert!(path_is_within_dir(dir.path(), dir.path()));
    }

    #[test]
    fn test_path_is_within_dir_outside() {
        let dir1 = TempDir::new().unwrap();
        let dir2 = TempDir::new().unwrap();
        let file = dir2.path().join("outside.txt");
        fs::write(&file, "data").unwrap();
        assert!(!path_is_within_dir(dir1.path(), &file));
    }

    #[test]
    fn test_path_is_within_dir_traversal() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        // File is in parent via traversal
        let file = dir.path().join("secret.txt");
        fs::write(&file, "secret").unwrap();
        let traversal = sub.join("../secret.txt");
        assert!(
            !path_is_within_dir(&sub, &traversal),
            "traversal via ../ must be detected"
        );
    }

    #[test]
    fn test_path_is_within_dir_nonexistent_file() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does_not_exist.txt");
        assert!(
            !path_is_within_dir(dir.path(), &missing),
            "nonexistent file cannot be canonicalized, should return false"
        );
    }

    #[test]
    fn test_path_is_within_dir_nonexistent_dir() {
        let file = TempDir::new().unwrap();
        let f = file.path().join("f.txt");
        fs::write(&f, "x").unwrap();
        let fake_dir = std::path::PathBuf::from("/nonexistent_dir_abc123");
        assert!(
            !path_is_within_dir(&fake_dir, &f),
            "nonexistent dir cannot be canonicalized, should return false"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_path_is_within_dir_symlink_escape() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("evil.txt");
        fs::write(&outside_file, "pwned").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        assert!(
            !path_is_within_dir(dir.path(), &link),
            "symlink escaping the directory must be detected"
        );
    }

    #[test]
    fn test_truncate_str_multibyte() {
        assert_eq!(truncate_str("ééé", 3), "é"); // 3 < 4, backs up to 2
        assert_eq!(truncate_str("ééé", 4), "éé");

        assert_eq!(truncate_str("🦀x", 2), ""); // can't fit the crab
        assert_eq!(truncate_str("🦀x", 4), "🦀");
        assert_eq!(truncate_str("🦀x", 5), "🦀x");

        assert_eq!(truncate_str("hello", 10), "hello");
        assert_eq!(truncate_str("hello", 3), "hel");
    }

    #[test]
    fn test_parse_frontmatter_basic() {
        let content = "---\nname: test\n---\nbody text";
        let (yaml, body) = parse_frontmatter(content).unwrap();
        assert_eq!(yaml, "name: test");
        assert_eq!(body, "body text");
    }

    #[test]
    fn test_parse_frontmatter_no_opening() {
        assert!(parse_frontmatter("no frontmatter here").is_none());
    }

    #[test]
    fn test_parse_frontmatter_no_closing() {
        assert!(parse_frontmatter("---\nyaml without closing").is_none());
    }

    #[test]
    fn worktree_with_its_own_conductor_dir_hides_the_checkouts_files() {
        let checkout = TempDir::new().unwrap();
        let wt = TempDir::new().unwrap();
        fs::create_dir_all(checkout.path().join(".conductor/workflows")).unwrap();
        fs::write(checkout.path().join(".conductor/workflows/foo.md"), "x").unwrap();
        fs::create_dir_all(wt.path().join(".conductor/scripts")).unwrap();
        let (w, c) = (
            wt.path().to_str().unwrap(),
            checkout.path().to_str().unwrap(),
        );
        assert_eq!(
            resolve_conductor_subdir_for_file(w, c, "workflows", "foo.md"),
            None
        );
        assert_eq!(resolve_conductor_subdir(w, c, "workflows"), None);
        // Without a `.conductor/` in the worktree the checkout still answers.
        let bare = TempDir::new().unwrap();
        let b = bare.path().to_str().unwrap();
        assert!(resolve_conductor_subdir_for_file(b, c, "workflows", "foo.md").is_some());
    }
}
