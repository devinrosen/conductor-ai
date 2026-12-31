use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// The JSON Schema pattern of what [`parse_duration`] accepts. Change the two together.
/// A number too large for `u64` fits the pattern but the parser refuses it for overflow, which a
/// pattern can't say.
pub(crate) const DURATION_PATTERN: &str = r"^[0-9]+[smh]$";

/// A duration written as a whole number and a unit: `s`, `m` or `h` (`"90s"`, `"2m"`, `"1h"`).
/// No space, no fraction, no other unit.
pub(crate) fn parse_duration(value: &str) -> Option<Duration> {
    let (digits, unit_secs) = [("s", 1), ("m", 60), ("h", 3600)]
        .into_iter()
        .find_map(|(unit, secs)| value.strip_suffix(unit).map(|digits| (digits, secs)))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = digits.parse().ok()?;
    n.checked_mul(unit_secs).map(Duration::from_secs)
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
}
