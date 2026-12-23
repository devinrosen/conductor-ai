//! `[queue]` in `.conductor/pipeline.toml` (#3920): the milestone queue's per-repo settings.
//!
//! `[[queue.hold_merge]]` rules name the PRs a person merges, such as user-facing PRs into a
//! release branch that QA merges after testing a build. The queue runner parks a finished item
//! that matches a rule as `held` instead of starting `verify-and-merge` on it.
//!
//! `give_back_slot_after = "2m"` (#4152) lets an agent step give its place in the agent pool
//! back while its agent only waits on tool calls that have run longer than that.

use std::path::Path;
use std::time::Duration;

use runkon_flow::LongToolCalls;

use serde::Deserialize;

use crate::error::Result;

/// `[queue]` in `pipeline.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    /// `[[queue.hold_merge]]`: the PRs the queue must not merge, because a person does.
    #[serde(default)]
    pub hold_merge: Vec<HoldMergeRule>,
    /// `give_back_slot_after = "2m"`: an agent step gives its agent-pool place back while every
    /// open tool call of its agent has run longer than this. Off when unset. At least
    /// [`MIN_GIVE_BACK_SLOT_AFTER`].
    #[serde(default)]
    pub give_back_slot_after: Option<String>,
}

/// The shortest `give_back_slot_after`: a shorter one would give places back between the quick
/// calls of an agent that works.
pub const MIN_GIVE_BACK_SLOT_AFTER: Duration = Duration::from_secs(10);

/// One `[[queue.hold_merge]]` rule. An item matches when its ticket's tracker is `source_type`
/// (any tracker when unset) and its base branch matches the `base` glob.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldMergeRule {
    /// The ticket tracker: `github`, `jira`, … `None` matches any tracker.
    pub source_type: Option<String>,
    /// A glob over the item's base branch: `*` is any run of characters (including `/`), `?`
    /// is one character, anything else is literal.
    pub base: String,
    /// Why the queue doesn't merge it, shown on the held item: "QA merges this PR".
    pub reason: String,
}

impl QueueConfig {
    /// Refuse an empty `base` or `reason`, or a `source_type` that is empty or has whitespace.
    /// The error names the field; the caller adds the file.
    pub(super) fn validate(&self) -> std::result::Result<(), String> {
        for (i, rule) in self.hold_merge.iter().enumerate() {
            let n = i + 1;
            if rule.base.trim().is_empty() {
                return Err(format!(
                    "`[[queue.hold_merge]]` rule {n} has an empty `base` pattern"
                ));
            }
            if rule.reason.trim().is_empty() {
                return Err(format!(
                    "`[[queue.hold_merge]]` rule {n} has an empty `reason`"
                ));
            }
            if let Some(source_type) = &rule.source_type {
                if source_type.is_empty() || source_type.chars().any(char::is_whitespace) {
                    return Err(format!(
                        "`[[queue.hold_merge]]` rule {n}: `source_type` must be a tracker name \
                         with no whitespace, got \"{source_type}\""
                    ));
                }
            }
        }
        if let Some(value) = &self.give_back_slot_after {
            let d = parse_duration(value).ok_or_else(|| {
                format!(
                    "`[queue] give_back_slot_after`: \"{value}\" is not a duration such as \
                     \"90s\", \"2m\" or \"1h\""
                )
            })?;
            if d < MIN_GIVE_BACK_SLOT_AFTER {
                return Err(format!(
                    "`[queue] give_back_slot_after`: \"{value}\" is shorter than the minimum, {}s",
                    MIN_GIVE_BACK_SLOT_AFTER.as_secs()
                ));
            }
        }
        Ok(())
    }

    /// `give_back_slot_after` as a duration: `None` when unset. The file was validated when it
    /// was read, so a value that doesn't parse can't reach here; it counts as unset.
    pub fn give_back_slot_after(&self) -> Option<Duration> {
        self.give_back_slot_after
            .as_deref()
            .and_then(parse_duration)
    }
}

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

/// Whether the agent steps of a run in `working_dir` give their place back during long tool
/// calls: `[queue] give_back_slot_after` of the worktree's `pipeline.toml` when the file
/// exists (it shadows the repo's as a whole, as `[resources]` does), else the repo's. `Hold`
/// when neither sets it. An invalid file is an error.
pub fn long_tool_calls(working_dir: &Path, repo_path: &Path) -> Result<LongToolCalls> {
    let read = |root: &Path| Ok(super::pin::read_pipeline_toml(root)?.map(|p| p.queue));
    let queue = super::resolve::layered_pipeline_setting(working_dir, repo_path, read)?.flatten();
    Ok(
        match queue.as_ref().and_then(QueueConfig::give_back_slot_after) {
            Some(d) => LongToolCalls::GiveBackAfter(d),
            None => LongToolCalls::Hold,
        },
    )
}

impl HoldMergeRule {
    /// Whether an item whose ticket comes from `source_type` and whose PR targets
    /// `base_branch` matches this rule.
    pub fn matches(&self, source_type: &str, base_branch: &str) -> bool {
        self.source_type
            .as_deref()
            .is_none_or(|want| want == source_type)
            && glob_matches(self.base.trim(), base_branch)
    }
}

/// The `[[queue.hold_merge]]` rules of `<repo_root>/.conductor/pipeline.toml`: empty when the
/// file doesn't exist or has no `[queue]` table; an error naming the file when it is malformed.
pub fn read_hold_merge_rules(repo_root: &Path) -> Result<Vec<HoldMergeRule>> {
    Ok(super::pin::read_pipeline_toml(repo_root)?
        .and_then(|p| p.queue)
        .map(|q| q.hold_merge)
        .unwrap_or_default())
}

/// Match `text` against `pattern`: `*` is any run of characters (including `/` and none), `?`
/// is exactly one character, anything else matches itself.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // The last `*` seen and the text position it was tried at, for backtracking.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            // Let the last `*` swallow one more character and try again.
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(source_type: Option<&str>, base: &str) -> HoldMergeRule {
        HoldMergeRule {
            source_type: source_type.map(str::to_string),
            base: base.to_string(),
            reason: "QA merges this PR".to_string(),
        }
    }

    #[test]
    fn glob_matches_stars_questions_and_literals() {
        assert!(glob_matches("release/*", "release/2.9"));
        assert!(glob_matches("release/*", "release/"));
        assert!(glob_matches("release/*", "release/2.9/hotfix"));
        assert!(!glob_matches("release/*", "feat/x"));
        assert!(!glob_matches("release/*", "release"));
        assert!(glob_matches("*", "main"));
        assert!(glob_matches("release/?.?", "release/2.9"));
        assert!(!glob_matches("release/?.?", "release/2.10"));
        assert!(glob_matches("main", "main"));
        assert!(!glob_matches("main", "mainline"));
        assert!(glob_matches("*/2.*", "release/2.9"));
        assert!(glob_matches("a*b*c", "aXbYbZc"));
        assert!(!glob_matches("a*b*c", "aXbYbZ"));
    }

    #[test]
    fn rule_matches_on_base_and_optional_source_type() {
        let jira_release = rule(Some("jira"), "release/*");
        assert!(jira_release.matches("jira", "release/2.9"));
        assert!(!jira_release.matches("jira", "feat/tkt-796"));
        assert!(!jira_release.matches("github", "release/2.9"));
        let any_release = rule(None, "release/*");
        assert!(any_release.matches("github", "release/2.9"));
        assert!(any_release.matches("jira", "release/2.9"));
        assert!(!any_release.matches("jira", "main"));
        let exact = rule(None, "main");
        assert!(exact.matches("github", "main"));
        assert!(!exact.matches("github", "main2"));
    }

    #[test]
    fn validate_refuses_empty_fields() {
        let ok = QueueConfig {
            hold_merge: vec![rule(Some("jira"), "release/*")],
            give_back_slot_after: None,
        };
        assert!(ok.validate().is_ok());
        let mut bad = ok.clone();
        bad.hold_merge[0].base = " ".into();
        assert!(bad.validate().unwrap_err().contains("`base`"));
        let mut bad = ok.clone();
        bad.hold_merge[0].reason = String::new();
        assert!(bad.validate().unwrap_err().contains("`reason`"));
        let mut bad = ok;
        bad.hold_merge[0].source_type = Some(String::new());
        assert!(bad.validate().unwrap_err().contains("`source_type`"));
    }

    fn with_give_back(value: &str) -> QueueConfig {
        QueueConfig {
            give_back_slot_after: Some(value.to_string()),
            ..QueueConfig::default()
        }
    }

    #[test]
    fn give_back_slot_after_parses_seconds_minutes_and_hours() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        for bad in [
            "", "s", "2", "2 m", " 2m", "2M", "1.5m", "-2m", "2d", "abc", "m2", "2é",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
        assert_eq!(
            with_give_back("2m").give_back_slot_after(),
            Some(Duration::from_secs(120))
        );
        assert_eq!(QueueConfig::default().give_back_slot_after(), None);
    }

    #[test]
    fn give_back_slot_after_is_at_least_ten_seconds() {
        assert!(with_give_back("10s").validate().is_ok());
        assert!(with_give_back("2m").validate().is_ok());
        for bad in ["9s", "0s", "0m", "abc", "2", "2 m"] {
            let err = with_give_back(bad).validate().unwrap_err();
            assert!(
                err.contains("`[queue] give_back_slot_after`"),
                "{bad:?}: {err}"
            );
            assert!(err.contains(bad), "{bad:?}: {err}");
        }
    }

    fn write_pipeline_toml(root: &Path, body: &str) {
        std::fs::create_dir_all(root.join(".conductor")).unwrap();
        std::fs::write(root.join(".conductor/pipeline.toml"), body).unwrap();
    }

    #[test]
    fn long_tool_calls_reads_the_worktree_file_else_the_repo_file() {
        let repo = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        // No file anywhere: the place is held.
        assert_eq!(
            long_tool_calls(worktree.path(), repo.path()).unwrap(),
            LongToolCalls::Hold
        );
        // A `[queue]`-only file needs no `base`.
        write_pipeline_toml(repo.path(), "[queue]\ngive_back_slot_after = \"2m\"\n");
        assert_eq!(
            long_tool_calls(worktree.path(), repo.path()).unwrap(),
            LongToolCalls::GiveBackAfter(Duration::from_secs(120))
        );
        // The worktree's file shadows the repo's as a whole, also when it doesn't set it.
        write_pipeline_toml(worktree.path(), "[queue]\ngive_back_slot_after = \"30s\"\n");
        assert_eq!(
            long_tool_calls(worktree.path(), repo.path()).unwrap(),
            LongToolCalls::GiveBackAfter(Duration::from_secs(30))
        );
        write_pipeline_toml(worktree.path(), "[resources]\nverify = \"simulator\"\n");
        assert_eq!(
            long_tool_calls(worktree.path(), repo.path()).unwrap(),
            LongToolCalls::Hold
        );
    }

    #[test]
    fn long_tool_calls_refuses_a_bad_value_naming_the_file() {
        let root = tempfile::tempdir().unwrap();
        write_pipeline_toml(root.path(), "[queue]\ngive_back_slot_after = \"5s\"\n");
        let err = long_tool_calls(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("give_back_slot_after"), "{err}");
        assert!(err.contains("pipeline.toml"), "{err}");
    }
}
