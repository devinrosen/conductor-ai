//! `[queue]` in `.conductor/pipeline.toml` (#3920): the milestone queue's per-repo settings.
//!
//! `[[queue.hold_merge]]` rules name the PRs a person merges, such as user-facing PRs into a
//! release branch that QA merges after testing a build. The queue runner parks a finished item
//! that matches a rule as `held` instead of starting `verify-and-merge` on it.
//!
//! `[[queue.finish_on_approve]]` rules (#4076) name the PRs whose queue work ends with the approved
//! review: a person merges them later, and nothing in the queue waits on them meanwhile but their
//! dependents. An approved item that matches is `handed_off`, after the rule's `workflow` when it
//! has one, and is never prepared or merged. An item that rules of both lists match is refused.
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
    /// `[[queue.finish_on_approve]]`: the PRs whose queue work ends at the approved review, as a
    /// person merges them later (#4076).
    #[serde(default)]
    pub finish_on_approve: Vec<FinishOnApproveRule>,
    /// `give_back_slot_after = "2m"`: an agent step gives its agent-pool place back while every
    /// open tool call of its agent has run longer than this. Off when unset. At least
    /// [`MIN_GIVE_BACK_SLOT_AFTER`].
    #[serde(default)]
    pub give_back_slot_after: Option<String>,
    /// `[queue.agent]`: the most that any watch mode may let an agent do with this repo's queue
    /// items (#3999). Read from the registered checkout ([`read_agent_policy`]). Without it an
    /// agent may do nothing here.
    #[serde(default)]
    pub agent: Option<crate::queue::watch::ModeOverride>,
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

/// One `[[queue.finish_on_approve]]` rule (#4076). It matches as a [`HoldMergeRule`] does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinishOnApproveRule {
    /// The ticket tracker: `github`, `jira`, … `None` matches any tracker.
    pub source_type: Option<String>,
    /// A glob over the item's base branch, as in [`HoldMergeRule::base`].
    pub base: String,
    /// Why the queue doesn't merge it, shown on the handed-off item: "QA merges MOB ticket PRs
    /// after TestFlight testing".
    pub reason: String,
    /// The workflow to run on the item's worktree before it is handed off. None when unset.
    #[serde(default)]
    pub workflow: Option<String>,
}

/// The rules of `[queue]` that decide how an approved item ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueRules {
    pub hold_merge: Vec<HoldMergeRule>,
    pub finish_on_approve: Vec<FinishOnApproveRule>,
}

/// Refuse an empty `base` or `reason`, or a `source_type` that is empty or has whitespace, of the
/// rule `n` of the list `list` (`hold_merge`).
fn validate_rule(
    list: &str,
    n: usize,
    source_type: Option<&str>,
    base: &str,
    reason: &str,
) -> std::result::Result<(), String> {
    if base.trim().is_empty() {
        return Err(format!(
            "`[[queue.{list}]]` rule {n} has an empty `base` pattern"
        ));
    }
    if reason.trim().is_empty() {
        return Err(format!("`[[queue.{list}]]` rule {n} has an empty `reason`"));
    }
    if let Some(source_type) = source_type {
        if source_type.is_empty() || source_type.chars().any(char::is_whitespace) {
            return Err(format!(
                "`[[queue.{list}]]` rule {n}: `source_type` must be a tracker name with no \
                 whitespace, got \"{source_type}\""
            ));
        }
    }
    Ok(())
}

/// Whether an item whose ticket comes from `source_type` and whose PR targets `base_branch`
/// matches a rule with `want` and `base`: the one test both kinds of rule share.
fn rule_matches(want: Option<&str>, base: &str, source_type: &str, base_branch: &str) -> bool {
    want.is_none_or(|want| want == source_type) && glob_matches(base.trim(), base_branch)
}

impl QueueConfig {
    /// Refuse an empty `base` or `reason`, or a `source_type` that is empty or has whitespace, and
    /// a `finish_on_approve` `workflow` that is empty or not a workflow name. The error names the
    /// field; the caller adds the file. Whether the workflow exists is asked where it runs.
    pub(super) fn validate(&self) -> std::result::Result<(), String> {
        for (i, rule) in self.hold_merge.iter().enumerate() {
            validate_rule(
                "hold_merge",
                i + 1,
                rule.source_type.as_deref(),
                &rule.base,
                &rule.reason,
            )?;
        }
        for (i, rule) in self.finish_on_approve.iter().enumerate() {
            let n = i + 1;
            validate_rule(
                "finish_on_approve",
                n,
                rule.source_type.as_deref(),
                &rule.base,
                &rule.reason,
            )?;
            if let Some(workflow) = &rule.workflow {
                if workflow.trim().is_empty() {
                    return Err(format!(
                        "`[[queue.finish_on_approve]]` rule {n} has an empty `workflow`; leave it \
                         out to hand the item off with no workflow"
                    ));
                }
                if let Err(e) = runkon_flow::dsl::validate_workflow_name(workflow) {
                    return Err(format!(
                        "`[[queue.finish_on_approve]]` rule {n}: `workflow` \"{workflow}\" is not \
                         a workflow name: {e}"
                    ));
                }
            }
        }
        if let Some(agent) = &self.agent {
            agent
                .validate()
                .map_err(|e| format!("`[queue.agent]`: {e}"))?;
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
        rule_matches(
            self.source_type.as_deref(),
            &self.base,
            source_type,
            base_branch,
        )
    }
}

impl FinishOnApproveRule {
    /// Whether an item whose ticket comes from `source_type` and whose PR targets
    /// `base_branch` matches this rule, as [`HoldMergeRule::matches`] says.
    pub fn matches(&self, source_type: &str, base_branch: &str) -> bool {
        rule_matches(
            self.source_type.as_deref(),
            &self.base,
            source_type,
            base_branch,
        )
    }
}

/// The `[[queue.hold_merge]]` rules of `<repo_root>/.conductor/pipeline.toml`: empty when the
/// file doesn't exist or has no `[queue]` table; an error naming the file when it is malformed.
pub fn read_hold_merge_rules(repo_root: &Path) -> Result<Vec<HoldMergeRule>> {
    Ok(read_queue_rules(repo_root)?.hold_merge)
}

/// The `[[queue.hold_merge]]` and `[[queue.finish_on_approve]]` rules of
/// `<repo_root>/.conductor/pipeline.toml`, read once: empty when the file doesn't exist or has no
/// `[queue]` table; an error naming the file when it is malformed or a rule is invalid.
pub fn read_queue_rules(repo_root: &Path) -> Result<QueueRules> {
    Ok(super::pin::read_pipeline_toml(repo_root)?
        .and_then(|p| p.queue)
        .map(|q| QueueRules {
            hold_merge: q.hold_merge,
            finish_on_approve: q.finish_on_approve,
        })
        .unwrap_or_default())
}

/// What a repo's policy says, for an agent's action: its `[queue.agent]`, that it has none, or
/// why it can't be read. Never read as allowing more than it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPolicy {
    /// `[queue.agent]`, with the keys it left out as `off`'s.
    Table(crate::queue::watch::ModeOverride),
    /// No `[queue.agent]`, or no `pipeline.toml`: an agent may do nothing.
    Missing,
    /// The file can't be read or is invalid: an agent may do nothing.
    Unreadable(String),
}

/// `[queue.agent]` of `<repo_root>/.conductor/pipeline.toml` (#3999). Always called with the repo's
/// registered checkout, never with an item's worktree, so a PR can't widen its own item's policy.
pub fn read_agent_policy(repo_root: &Path) -> AgentPolicy {
    match super::pin::read_pipeline_toml(repo_root) {
        Ok(file) => match file.and_then(|p| p.queue).and_then(|q| q.agent) {
            Some(table) => AgentPolicy::Table(table),
            None => AgentPolicy::Missing,
        },
        Err(e) => AgentPolicy::Unreadable(e.to_string()),
    }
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
            ..QueueConfig::default()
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

    fn finish(
        source_type: Option<&str>,
        base: &str,
        workflow: Option<&str>,
    ) -> FinishOnApproveRule {
        FinishOnApproveRule {
            source_type: source_type.map(str::to_string),
            base: base.to_string(),
            reason: "QA merges MOB ticket PRs after TestFlight testing".to_string(),
            workflow: workflow.map(str::to_string),
        }
    }

    #[test]
    fn finish_on_approve_rule_matches_as_a_hold_merge_rule() {
        let jira_release = finish(Some("jira"), "release/*", None);
        assert!(jira_release.matches("jira", "release/2.9"));
        assert!(!jira_release.matches("jira", "feat/x"));
        assert!(!jira_release.matches("github", "release/2.9"));
        let any = finish(None, " release/* ", Some("qa-handoff"));
        assert!(any.matches("github", "release/2.9"));
        assert!(!any.matches("github", "main"));
    }

    #[test]
    fn validate_refuses_a_bad_finish_on_approve_rule() {
        let ok = QueueConfig {
            finish_on_approve: vec![finish(Some("jira"), "release/*", Some("qa-handoff"))],
            ..QueueConfig::default()
        };
        assert!(ok.validate().is_ok());
        let without_workflow = QueueConfig {
            finish_on_approve: vec![finish(None, "release/*", None)],
            ..QueueConfig::default()
        };
        assert!(without_workflow.validate().is_ok());
        let refused = |change: fn(&mut FinishOnApproveRule)| {
            let mut bad = ok.clone();
            change(&mut bad.finish_on_approve[0]);
            let err = bad.validate().unwrap_err();
            assert!(
                err.contains("`[[queue.finish_on_approve]]` rule 1"),
                "{err}"
            );
            err
        };
        assert!(refused(|r| r.base = " ".into()).contains("`base`"));
        assert!(refused(|r| r.reason = String::new()).contains("`reason`"));
        assert!(refused(|r| r.source_type = Some("ji ra".into())).contains("`source_type`"));
        assert!(refused(|r| r.workflow = Some(" ".into())).contains("`workflow`"));
        assert!(refused(|r| r.workflow = Some("../qa".into())).contains("`workflow`"));
    }

    #[test]
    fn read_queue_rules_reads_both_lists() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            read_queue_rules(root.path()).unwrap(),
            QueueRules::default()
        );
        write_pipeline_toml(
            root.path(),
            "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"a person merges it\"\n\n\
             [[queue.finish_on_approve]]\nsource_type = \"jira\"\nbase = \"release/*\"\n\
             reason = \"QA merges MOB ticket PRs after TestFlight testing\"\n\
             workflow = \"qa-handoff\"\n",
        );
        let rules = read_queue_rules(root.path()).unwrap();
        assert_eq!(rules.hold_merge.len(), 1);
        assert_eq!(
            rules.finish_on_approve,
            vec![finish(Some("jira"), "release/*", Some("qa-handoff"))]
        );
    }

    #[test]
    fn read_queue_rules_refuses_an_unknown_key_of_a_finish_on_approve_rule() {
        let root = tempfile::tempdir().unwrap();
        write_pipeline_toml(
            root.path(),
            "[[queue.finish_on_approve]]\nbase = \"release/*\"\nreason = \"QA merges it\"\n\
             workflows = \"qa-handoff\"\n",
        );
        let err = read_queue_rules(root.path()).unwrap_err().to_string();
        assert!(err.contains("workflows"), "{err}");
        assert!(err.contains("pipeline.toml"), "{err}");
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

    #[test]
    fn the_agent_policy_is_read_and_a_missing_or_bad_one_allows_nothing() {
        use crate::queue::watch::{GateKind, ModeOverride};
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_agent_policy(root.path()), AgentPolicy::Missing);
        write_pipeline_toml(root.path(), "[queue]\ngive_back_slot_after = \"2m\"\n");
        assert_eq!(read_agent_policy(root.path()), AgentPolicy::Missing);
        write_pipeline_toml(
            root.path(),
            "[queue.agent]\nretry = true\nanswer_gates = [\"plan\"]\ncost_cap_usd = 5\n",
        );
        assert_eq!(
            read_agent_policy(root.path()),
            AgentPolicy::Table(ModeOverride {
                retry: Some(true),
                answer_gates: Some(vec![GateKind::Plan]),
                cost_cap_usd: Some(5.0),
                ..ModeOverride::default()
            })
        );
        for (body, named) in [
            ("[queue.agent]\nretries = true\n", "retries"),
            ("[queue.agent]\nanswer_gates = [\"merge\"]\n", "merge"),
            ("[queue.agent]\ncost_cap_usd = 0\n", "cost_cap_usd"),
            // A machine's mode key, refused in a repo's policy (#4473).
            ("[queue.agent]\nretry = true\nnotify = \"all\"\n", "notify"),
        ] {
            write_pipeline_toml(root.path(), body);
            match read_agent_policy(root.path()) {
                AgentPolicy::Unreadable(e) => {
                    assert!(e.contains(named), "{body}: {e}");
                    assert!(e.contains("pipeline.toml"), "{body}: {e}");
                }
                other => panic!("{body}: {other:?}"),
            }
        }
    }

    #[test]
    fn notify_is_refused_in_a_repos_policy_with_its_own_message() {
        let root = tempfile::tempdir().unwrap();
        write_pipeline_toml(
            root.path(),
            "[queue.agent]\nretry = true\nnotify = \"none\"\n",
        );
        match read_agent_policy(root.path()) {
            AgentPolicy::Unreadable(e) => {
                assert!(e.contains("`notify`"), "{e}");
                assert!(e.contains("[queue.watch_modes]"), "{e}");
                assert!(e.contains("[queue.agent]"), "{e}");
            }
            other => panic!("{other:?}"),
        }
        let err = crate::pipeline::pin::read_pipeline_toml(root.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not of a repo's `[queue.agent]`"), "{err}");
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
