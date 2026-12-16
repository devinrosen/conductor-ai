//! `[queue]` in `.conductor/pipeline.toml` (#3920): the milestone queue's per-repo settings.
//!
//! `[[queue.hold_merge]]` rules name the PRs a person merges, such as user-facing PRs into a
//! release branch that QA merges after testing a build. The queue runner parks a finished item
//! that matches a rule as `held` instead of starting `verify-and-merge` on it.

use std::path::Path;

use serde::Deserialize;

use crate::error::Result;

/// `[queue]` in `pipeline.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    /// `[[queue.hold_merge]]`: the PRs the queue must not merge, because a person does.
    #[serde(default)]
    pub hold_merge: Vec<HoldMergeRule>,
}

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
        Ok(())
    }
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
        assert!(!jira_release.matches("jira", "feat/mob-796"));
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
}
