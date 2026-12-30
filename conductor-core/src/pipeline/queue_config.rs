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
//!
//! `[queue.branch_suites]` (#4491) runs the device suites on a base branch after every
//! `merges_between_runs` merges the queue makes into it, instead of for each ticket. With
//! `runs_only_at_release = true` (#4594) the queue never starts a run by itself: the repo's
//! release runs the suites.

use std::path::Path;
use std::time::Duration;

use runkon_flow::LongToolCalls;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::error::Result;

/// `[queue]` in `pipeline.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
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
    /// [`MIN_GIVE_BACK_SLOT_AFTER`] (`"10s"`), a rule the reader checks.
    #[serde(default)]
    #[schemars(regex(pattern = DURATION_PATTERN))]
    pub give_back_slot_after: Option<String>,
    /// `[queue.agent]`: the most that any watch mode may let an agent do with this repo's queue
    /// items (#3999). Read from the registered checkout ([`read_agent_policy`]). Without it an
    /// agent may do nothing here. The old names of `fixes`, `fix_attempts` and `fix_hours`, are
    /// read as `fixes` (#4629).
    #[serde(
        default,
        deserialize_with = "crate::queue::watch::modes::deserialize_policy"
    )]
    #[schemars(with = "Option<crate::queue::watch::ModeOverride>")]
    pub agent: Option<crate::queue::watch::ModeOverride>,
    /// `[queue.branch_suites]`: run the device suites on the base branch after every so many of
    /// the queue's merges into it (#4491). Off when absent. Read from the registered checkout at
    /// each decision ([`read_branch_suites`]).
    #[serde(default)]
    pub branch_suites: Option<BranchSuitesConfig>,
}

/// `[queue.branch_suites]` (#4491). Validated by [`QueueConfig::validate`], so every value read
/// through [`read_branch_suites`] is good.
///
/// `merges_between_runs` and `runs_only_at_release = true` exclude each other, and one of them
/// and `base_branch` are required: rules the reader checks.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BranchSuitesConfig {
    /// After how many of the queue's merges into the same base the suites run: a whole number,
    /// at least 1. Kept as written until validated, so the error names the key and the value.
    #[serde(default)]
    pub merges_between_runs: Option<WholeNumber>,
    /// `true` (#4594): the queue never starts a run by itself, because the repo's release runs
    /// the suites. Instead of `merges_between_runs`; `false` or absent needs it.
    #[serde(default)]
    pub runs_only_at_release: Option<bool>,
    /// A glob over base branches, as `base` in `[[queue.hold_merge]]`.
    #[serde(default)]
    pub base_branch: Option<String>,
}

/// A TOML value meant to be a whole number of at least 1: `Ok` with the number, or `Err` with
/// the value as written, refused by validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeNumber(pub std::result::Result<u32, String>);

/// A whole number of at least 1, which is what the reader accepts.
impl JsonSchema for WholeNumber {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "WholeNumber".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "integer",
            "minimum": 1,
            "maximum": u32::MAX,
        })
    }
}

impl<'de> Deserialize<'de> for WholeNumber {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let value = toml::Value::deserialize(d)?;
        Ok(WholeNumber(match value {
            toml::Value::Integer(n) if n >= 1 => u32::try_from(n).map_err(|_| n.to_string()),
            other => Err(other.to_string()),
        }))
    }
}

/// When the queue starts a run of a base's suites by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    /// After every so many of its merges into the base (`merges_between_runs`).
    EveryMerges(u32),
    /// Never: the repo's release runs them (`runs_only_at_release = true`).
    AtRelease,
}

impl Cadence {
    /// The two fields the status and the decision print for a cadence:
    /// `(merges_between_runs, runs_only_at_release)`. The one place that splits it.
    pub fn fields(self) -> (Option<u32>, bool) {
        match self {
            Cadence::EveryMerges(n) => (Some(n), false),
            Cadence::AtRelease => (None, true),
        }
    }
}

impl BranchSuitesConfig {
    /// A good table: `merges_between_runs` and `base_branch` given.
    pub fn new(merges_between_runs: u32, base_branch: &str) -> Self {
        BranchSuitesConfig {
            merges_between_runs: Some(WholeNumber(Ok(merges_between_runs))),
            runs_only_at_release: None,
            base_branch: Some(base_branch.to_string()),
        }
    }

    /// A good table whose suites run only at the release (#4594).
    pub fn at_release(base_branch: &str) -> Self {
        BranchSuitesConfig {
            merges_between_runs: None,
            runs_only_at_release: Some(true),
            base_branch: Some(base_branch.to_string()),
        }
    }

    /// Refuse a missing or bad `merges_between_runs` (unless `runs_only_at_release = true`),
    /// both of them together, and a missing or empty `base_branch`, naming the key.
    fn validate(&self) -> std::result::Result<(), String> {
        let at_release = self.runs_only_at_release == Some(true);
        match &self.merges_between_runs {
            Some(_) if at_release => {
                return Err("`[queue.branch_suites] runs_only_at_release = true` and \
                     `merges_between_runs` exclude each other: with the first the queue never \
                     starts a run by itself; keep one"
                    .to_string())
            }
            None if at_release => {}
            Some(WholeNumber(Ok(_))) => {}
            Some(WholeNumber(Err(got))) => {
                return Err(format!(
                    "`[queue.branch_suites] merges_between_runs` must be a whole number, at \
                     least 1, got {got}"
                ))
            }
            None => {
                return Err(
                    "`[queue.branch_suites] merges_between_runs` is required: a whole number, \
                     at least 1 (or `runs_only_at_release = true` when the release runs the \
                     suites)"
                        .to_string(),
                )
            }
        }
        if self
            .base_branch
            .as_deref()
            .is_none_or(|b| b.trim().is_empty())
        {
            return Err(
                "`[queue.branch_suites] base_branch` is required: a glob over base branches, \
                 as `base_branch` in [[queue.hold_merge]]"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// When the queue starts a run by itself: [`Cadence::AtRelease`] with
    /// `runs_only_at_release = true`, else every [`Self::merges_between_runs`] merges.
    pub fn cadence(&self) -> Cadence {
        if self.runs_only_at_release == Some(true) {
            Cadence::AtRelease
        } else {
            Cadence::EveryMerges(self.merges_between_runs())
        }
    }

    /// `merges_between_runs`; 1 for a table that wasn't validated or that runs only at the
    /// release (read [`Self::cadence`] first).
    pub fn merges_between_runs(&self) -> u32 {
        match &self.merges_between_runs {
            Some(WholeNumber(Ok(n))) => *n,
            _ => 1,
        }
    }

    /// `base_branch`, trimmed.
    pub fn base_branch(&self) -> &str {
        self.base_branch.as_deref().unwrap_or_default().trim()
    }

    /// Whether `base` is one of the base branches this table covers.
    pub fn matches(&self, base: &str) -> bool {
        let pattern = self.base_branch();
        !pattern.is_empty() && glob_matches(pattern, base)
    }
}

/// The shortest `give_back_slot_after`: a shorter one would give places back between the quick
/// calls of an agent that works.
pub const MIN_GIVE_BACK_SLOT_AFTER: Duration = Duration::from_secs(10);

/// One `[[queue.hold_merge]]` rule. An item matches when its ticket's tracker is `source_type`
/// (any tracker when unset) and its base branch matches the `base_branch` glob.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldMergeRule {
    /// The ticket tracker: `github`, `jira`, … `None` matches any tracker.
    pub source_type: Option<String>,
    /// `base_branch`: a glob over the item's base branch: `*` is any run of characters
    /// (including `/`), `?` is one character, anything else is literal. `base` is its old name
    /// (#4605), read through [`super::setting_names`].
    #[serde(alias = "base")]
    pub base_branch: String,
    /// Why the queue doesn't merge it, shown on the held item: "QA merges this PR".
    pub reason: String,
}

/// One `[[queue.finish_on_approve]]` rule (#4076). It matches as a [`HoldMergeRule`] does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FinishOnApproveRule {
    /// The ticket tracker: `github`, `jira`, … `None` matches any tracker.
    pub source_type: Option<String>,
    /// `base_branch`: a glob over the item's base branch, as in [`HoldMergeRule::base_branch`].
    /// `base` is its old name (#4605).
    #[serde(alias = "base")]
    pub base_branch: String,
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

/// Refuse an empty `base_branch` or `reason`, or a `source_type` that is empty or has whitespace, of the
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
            "`[[queue.{list}]]` rule {n} has an empty `base_branch` pattern"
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
    /// Refuse an empty `base_branch` or `reason`, or a `source_type` that is empty or has whitespace, and
    /// a `finish_on_approve` `workflow` that is empty or not a workflow name. The error names the
    /// field; the caller adds the file. Whether the workflow exists is asked where it runs.
    pub(super) fn validate(&self) -> std::result::Result<(), String> {
        for (i, rule) in self.hold_merge.iter().enumerate() {
            validate_rule(
                "hold_merge",
                i + 1,
                rule.source_type.as_deref(),
                &rule.base_branch,
                &rule.reason,
            )?;
        }
        for (i, rule) in self.finish_on_approve.iter().enumerate() {
            let n = i + 1;
            validate_rule(
                "finish_on_approve",
                n,
                rule.source_type.as_deref(),
                &rule.base_branch,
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
        if let Some(branch_suites) = &self.branch_suites {
            branch_suites.validate()?;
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

/// Whether the agent steps of a run in `working_dir` give their place back during long tool
/// calls: `[queue] give_back_slot_after` of the worktree's `pipeline.toml` when the file
/// exists (it shadows the repo's as a whole, as `[step_pools]` does), else the repo's. `Hold`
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
            &self.base_branch,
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
            &self.base_branch,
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

/// `[queue.branch_suites]` of `<repo_root>/.conductor/pipeline.toml` (#4491): `None` when the
/// file or the table is absent; an error naming the file and the key when it is invalid. Read
/// from the registered checkout at each decision, so a change applies without a restart.
pub fn read_branch_suites(repo_root: &Path) -> Result<Option<BranchSuitesConfig>> {
    Ok(super::pin::read_pipeline_toml(repo_root)?
        .and_then(|p| p.queue)
        .and_then(|q| q.branch_suites))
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

    #[test]
    fn cadence_fields_never_set_both() {
        assert_eq!(Cadence::EveryMerges(3).fields(), (Some(3), false));
        assert_eq!(Cadence::AtRelease.fields(), (None, true));
    }

    fn rule(source_type: Option<&str>, base: &str) -> HoldMergeRule {
        HoldMergeRule {
            source_type: source_type.map(str::to_string),
            base_branch: base.to_string(),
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
        bad.hold_merge[0].base_branch = " ".into();
        assert!(bad.validate().unwrap_err().contains("`base_branch`"));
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
            base_branch: base.to_string(),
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
        assert!(refused(|r| r.base_branch = " ".into()).contains("`base_branch`"));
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

    /// `DURATION_PATTERN` (the schema) and `parse_duration` (the reader) accept the same strings.
    /// A number too large for u64 is left out: the parser refuses it for overflow.
    #[test]
    fn the_duration_pattern_matches_what_parse_duration_accepts() {
        let pattern = regex_lite::Regex::new(DURATION_PATTERN).unwrap();
        for s in [
            "90s", "2m", "1h", "0s", "", "s", "2", "2 m", " 2m", "2M", "1.5m", "-2m", "2d", "abc",
            "m2", "2é", "2m\n",
        ] {
            assert_eq!(
                pattern.is_match(s),
                parse_duration(s).is_some(),
                "{s:?}: pattern and parser differ"
            );
        }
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
    fn branch_suites_is_read_and_matches_its_base_glob() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_branch_suites(root.path()).unwrap(), None);
        write_pipeline_toml(root.path(), "[queue]\ngive_back_slot_after = \"2m\"\n");
        assert_eq!(read_branch_suites(root.path()).unwrap(), None);
        write_pipeline_toml(
            root.path(),
            "[queue.branch_suites]\nmerges_between_runs = 5\nbase_branch = \"release/*\"\n",
        );
        let table = read_branch_suites(root.path()).unwrap().unwrap();
        assert_eq!(table, BranchSuitesConfig::new(5, "release/*"));
        assert_eq!(table.merges_between_runs(), 5);
        assert!(table.matches("release/2.9"));
        assert!(!table.matches("main"));
    }

    #[test]
    fn branch_suites_may_run_only_at_the_release_instead_of_every_n_merges() {
        let root = tempfile::tempdir().unwrap();
        write_pipeline_toml(
            root.path(),
            "[queue.branch_suites]\nruns_only_at_release = true\nbase_branch = \"release/*\"\n",
        );
        let table = read_branch_suites(root.path()).unwrap().unwrap();
        assert_eq!(table, BranchSuitesConfig::at_release("release/*"));
        assert_eq!(table.cadence(), Cadence::AtRelease);
        assert!(table.matches("release/2.9"));
        // `false` is as if it were absent: `merges_between_runs` decides.
        write_pipeline_toml(
            root.path(),
            "[queue.branch_suites]\nruns_only_at_release = false\nmerges_between_runs = 4\nbase_branch = \"main\"\n",
        );
        let table = read_branch_suites(root.path()).unwrap().unwrap();
        assert_eq!(table.cadence(), Cadence::EveryMerges(4));
        assert_eq!(
            BranchSuitesConfig::new(2, "main").cadence(),
            Cadence::EveryMerges(2)
        );
    }

    #[test]
    fn each_invalid_branch_suites_value_is_refused_naming_the_key() {
        let root = tempfile::tempdir().unwrap();
        for (body, key) in [
            (
                "merges_between_runs = 0\nbase_branch = \"release/*\"\n",
                "merges_between_runs",
            ),
            (
                "merges_between_runs = -2\nbase_branch = \"release/*\"\n",
                "merges_between_runs",
            ),
            (
                "merges_between_runs = 2.5\nbase_branch = \"release/*\"\n",
                "merges_between_runs",
            ),
            (
                "merges_between_runs = \"5\"\nbase_branch = \"release/*\"\n",
                "merges_between_runs",
            ),
            ("base_branch = \"release/*\"\n", "merges_between_runs"),
            ("merges_between_runs = 5\n", "base_branch"),
            (
                "merges_between_runs = 5\nbase_branch = \" \"\n",
                "base_branch",
            ),
            (
                "merges_between_runs = 5\nbase_branch = \"main\"\nbase = \"x\"\n",
                "base",
            ),
            // #4594: the two cadences exclude each other, and `false` needs the number.
            (
                "runs_only_at_release = true\nmerges_between_runs = 5\nbase_branch = \"main\"\n",
                "runs_only_at_release = true` and `merges_between_runs` exclude each other",
            ),
            (
                "runs_only_at_release = false\nbase_branch = \"main\"\n",
                "merges_between_runs",
            ),
            ("runs_only_at_release = true\n", "base_branch"),
        ] {
            write_pipeline_toml(root.path(), &format!("[queue.branch_suites]\n{body}"));
            let err = read_branch_suites(root.path()).unwrap_err().to_string();
            assert!(err.contains(key), "{body}: {err}");
            assert!(err.contains("pipeline.toml"), "{body}: {err}");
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

    /// The `[queue.agent]` of a pipeline.toml's text, or why it is refused.
    fn policy_of(text: &str) -> std::result::Result<crate::queue::watch::ModeOverride, String> {
        crate::pipeline::pin::parse_pipeline_toml(text, "pipeline.toml")
            .map(|p| p.queue.and_then(|q| q.agent).expect("a [queue.agent]"))
            .map_err(|e| e.to_string())
    }

    fn fixes(attempts: u32, secs: u64) -> crate::queue::watch::Fixes {
        crate::queue::watch::Fixes::new(attempts, Duration::from_secs(secs)).unwrap()
    }

    #[test]
    fn fixes_is_read_as_a_value_and_as_none_in_pipeline_toml() {
        let policy =
            policy_of("[queue.agent]\nfixes = { attempts = 2, longest = \"30m\" }\n").unwrap();
        assert_eq!(policy.fixes, Some(Some(fixes(2, 1800))));
        assert_eq!(policy.over_off().fixes, Some(fixes(2, 1800)));
        let policy = policy_of("[queue.agent]\nretry = true\nfixes = \"none\"\n").unwrap();
        assert_eq!(policy.fixes, Some(None));
        assert_eq!(policy.over_off().fixes, None);
        // Left out, it is `off`'s: none.
        let policy = policy_of("[queue.agent]\nretry = true\n").unwrap();
        assert_eq!((policy.fixes, policy.over_off().fixes), (None, None));
    }

    #[test]
    fn a_bad_fixes_is_refused_in_pipeline_toml_naming_the_part() {
        for (value, named) in [
            ("{ attempts = 1 }", "`longest` is missing"),
            ("{ longest = \"1h\" }", "`attempts` is missing"),
            (
                "{ attempts = 0, longest = \"1h\" }",
                "`attempts` must be 1 or more",
            ),
            (
                "{ attempts = 1, longest = \"0m\" }",
                "`longest` must be a minute or more, not \"0m\"",
            ),
            (
                "{ attempts = 1, longest = 1 }",
                "`longest` must be a duration",
            ),
            ("\"never\"", "`fixes` must be \"none\" or a table"),
        ] {
            let err = policy_of(&format!("[queue.agent]\nfixes = {value}\n")).unwrap_err();
            assert!(err.contains(named), "{value}: {err}");
            assert!(err.contains("pipeline.toml"), "{value}: {err}");
        }
    }

    #[test]
    fn the_old_names_give_the_policy_they_gave_before_in_pipeline_toml() {
        // Before #4629 the two numbers were laid over `off`'s, 0 and 0, and an agent could fix
        // only when both were above 0.
        for (old, new) in [
            ("fix_attempts = 2\nfix_hours = 3", Some(fixes(2, 3 * 3600))),
            ("fix_attempts = 1\nfix_hours = 1", Some(fixes(1, 3600))),
            ("fix_attempts = 2", None),
            ("fix_hours = 3", None),
            ("fix_attempts = 0\nfix_hours = 3", None),
            ("fix_attempts = 2\nfix_hours = 0", None),
        ] {
            let policy = policy_of(&format!("[queue.agent]\nretry = true\n{old}\n")).unwrap();
            assert_eq!(policy.over_off().fixes, new, "{old}");
            assert_eq!(policy.fixes, Some(new), "{old}: read as `fixes`");
        }
        for old in ["fix_attempts = 1", "fix_hours = 1"] {
            let err = policy_of(&format!(
                "[queue.agent]\n{old}\nfixes = {{ attempts = 1, longest = \"1h\" }}\n"
            ))
            .unwrap_err();
            let key = old.split(' ').next().unwrap();
            assert!(err.contains(&format!("`[queue.agent] {key}`")), "{err}");
            assert!(err.contains("keep only `[queue.agent] fixes`"), "{err}");
        }
        let err = policy_of("[queue.agent]\nfix_hours = \"1h\"\n").unwrap_err();
        assert!(err.contains("`fix_hours` must be a whole number"), "{err}");
    }

    /// conductor-ai's own `[queue.agent]` (#4629) holds the old names of `fixes` under a marker
    /// that bump.sh turns into `fixes` in the 0.51.0 release commit. As it is, and with the
    /// marker applied as bump.sh applies it, it gives the same policy: `night`'s, so that an agent
    /// may do here what it could before in every mode.
    #[test]
    fn conductor_ais_policy_is_nights_under_the_old_and_the_new_names() {
        use crate::queue::watch::{modes::built_in, Limits};
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        let text = std::fs::read_to_string(root.join(".conductor/pipeline.toml")).unwrap();
        // The marker and the setting lines under it, up to a blank line, a comment, a table
        // header or the end of the file, become the setting.
        let mut renamed = Vec::new();
        let mut skipping = false;
        for line in text.lines() {
            let t = line.trim_start();
            if skipping && !(t.is_empty() || t.starts_with('#') || t.starts_with('[')) {
                continue;
            }
            skipping = false;
            let marker = line
                .strip_prefix("# Rename it with the ")
                .and_then(|rest| rest.split_once(" release: "));
            match marker {
                Some((_, setting)) => {
                    renamed.push(setting);
                    skipping = true;
                }
                None => renamed.push(line),
            }
        }
        let renamed = renamed.join("\n");
        assert!(renamed.contains("\nfixes = {"), "{renamed}");
        assert!(!renamed.contains("fix_attempts"), "{renamed}");
        let old = policy_of(&text).unwrap();
        let new = policy_of(&renamed).unwrap();
        assert_eq!(old, new);
        assert_eq!(old.over_off(), Limits::night());
        assert_eq!(Limits::night().fixes, Some(fixes(1, 3600)));
        // In each built-in mode, the limits in force are the mode's (with the policy's cap).
        for mode in ["off", "day", "night"] {
            let mode_limits = built_in(mode).unwrap();
            assert_eq!(
                mode_limits.stricter(&new.over_off()),
                Limits {
                    cost_cap_usd: Some(20.0),
                    ..mode_limits
                },
                "{mode}"
            );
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
