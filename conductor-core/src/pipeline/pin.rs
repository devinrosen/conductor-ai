//! `.conductor/pipeline.toml`: the pipeline base version a repo pins.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use runkon_flow::dsl::ScriptExtensions;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::cache_ttl::CacheTtl;
use super::queue_config::{parse_duration, QueueConfig, DURATION_PATTERN};
use super::resources::validate_resources;
use super::review_reviewers::{validate_reviewers, DeclaredReviewer};
use super::script_extensions::parse_script_extensions;
use super::setting_names::{self, SettingsFile};
use crate::error::{ConductorError, Result};

pub use super::setting_names::PIN_FILE;

/// `.conductor/pipeline.toml`: the pipeline base version a repo pins, and the repo's pipeline
/// settings. Every table is optional; `base` is required unless the file has a settings table.
/// Its JSON Schema (`settings_schema`) is made from this type.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PipelineConfig {
    /// The pipeline base version the repo pins, `X.Y.Z` (digits only), such as `"0.48.0"`.
    /// `conductor pipeline bump` moves it. Required unless the file has a settings table.
    #[schemars(regex(pattern = VERSION_PATTERN))]
    base: Option<String>,
    /// Per-agent model overrides: agent name → model (#3646). The keys are agent names, so
    /// any key is allowed inside the table.
    #[serde(default)]
    models: BTreeMap<String, String>,
    /// `[review]`: how the review swarm's verdict reaches the PR (#3626), whether warning
    /// findings block it (#3722) and which paths trigger the repo's own reviewers (#3899).
    review: Option<ReviewConfig>,
    /// `[agents]`: how agent runs are launched (#3729).
    agents: Option<AgentsConfig>,
    /// `[cache_ttl]`: per-agent prompt-cache lifetime, agent name → `"5m"` or `"1h"` (#3730).
    /// The keys are agent names, so any key is allowed inside the table.
    #[serde(default)]
    cache_ttl: BTreeMap<String, CacheTtl>,
    /// `[ci]`: whether the repo's PRs run any CI (#3812).
    ci: Option<CiConfig>,
    /// `[pr_body]`: what the PR description the pipeline writes has.
    pr_body: Option<PrBodyConfig>,
    /// `[release]`: the `release` workflow's settings (#3842).
    release: Option<ReleaseConfig>,
    /// `[queue]`: the milestone queue's settings, such as merges a person makes (#3920).
    queue: Option<QueueConfig>,
    /// `[step_pools]`: the pool a script step takes a place in, step name → pool (#4094). The
    /// keys are step names, so any key is allowed inside the table. `[resources]` is its old
    /// name (#4605).
    #[serde(default, alias = "resources")]
    step_pools: BTreeMap<String, String>,
    /// `[scripts]`: the script endings the repo adds (#4162).
    scripts: Option<ScriptsConfig>,
    /// `[acceptance]`: the acceptance check's settings, such as how long it waits for a check a
    /// criterion depends on (#4521).
    acceptance: Option<AcceptanceConfig>,
}

/// `[scripts]` in `pipeline.toml` (#4162).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScriptsConfig {
    /// `[scripts] extensions`: endings added to runkon's default list, without the dot.
    #[serde(default)]
    extensions: Vec<String>,
}

impl PipelineConfig {
    /// Whether the file has any settings table, which lets it omit `base`. The one list of
    /// those tables: a new `[table]` is added here.
    fn has_settings(&self) -> bool {
        !self.models.is_empty()
            || !self.cache_ttl.is_empty()
            || self.review.is_some()
            || self.agents.is_some()
            || self.ci.is_some()
            || self.pr_body.is_some()
            || self.release.is_some()
            || self.queue.is_some()
            || !self.step_pools.is_empty()
            || self.scripts.is_some()
            || self.acceptance.is_some()
    }
}

/// `[release]` in `pipeline.toml` (#3842): the plain values the pipeline base's `release`
/// workflow reads. The scripts read the table from the release branch
/// (`lib-release-config.sh`); conductor parses it here so that a bad value or an unknown key
/// is refused like any other `pipeline.toml` error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseConfig {
    /// `[release] milestone`: the GitHub milestone title whose issues must all be closed, with
    /// `{version}` replaced by the release's version. Unset means `"{version}"`; `""` skips the
    /// milestone check (a repo that tracks releases elsewhere, such as Jira).
    #[schemars(extend("default" = "{version}"))]
    pub milestone: Option<String>,
    /// `[release] merge_method`: how the base `release-merge` merges the release PR.
    #[serde(default)]
    pub merge_method: ReleaseMergeMethod,
    /// `[release] check_before_merge`: what a person must check before approving, shown at
    /// the gate. Unset: "the notes and the test results".
    pub check_before_merge: Option<String>,
    /// `[release] after_merge`: the steps left to do by hand after the merge, printed by the
    /// last step, with `{version}` replaced.
    #[serde(default)]
    pub after_merge: Vec<String>,
    /// `[release] tag`: the tag a release ships with, with `{version}` replaced. Unset means
    /// `"v{version}"`. The queue reads it from the repo's registered checkout to tell that a
    /// release has shipped (#4476); a repo that tags per crate names one crate's tag, such as
    /// `"runkon-flow-v{version}"`. It must contain `{version}`, a rule the reader checks.
    #[schemars(extend("default" = "v{version}"))]
    pub tag: Option<String>,
    /// `[release] deletes_branch`: whether the release deletes its `release/<version>` branch,
    /// on origin and in the registered checkout, once its PR merged (#4783). Unset means `true`;
    /// `false` keeps both, for a repo that goes on working on its release branches.
    #[schemars(extend("default" = true))]
    pub deletes_branch: Option<bool>,
}

impl ReleaseConfig {
    /// Refuse a `tag` without `{version}`, or with characters a tag name can't safely hold.
    fn validate(&self) -> std::result::Result<(), String> {
        if let Some(tag) = &self.tag {
            validate_release_tag(tag)?;
        }
        Ok(())
    }
}

/// A `[release] tag` template must contain `{version}` and, apart from it, only ASCII
/// alphanumerics, `.`, `-`, `_` and `/`; no `..`, no leading or trailing `/` or `.`, and no
/// `.lock` ending. It goes into `git ls-remote refs/tags/<tag>`.
fn validate_release_tag(tag: &str) -> std::result::Result<(), String> {
    if !tag.contains("{version}") {
        return Err(format!(
            "`[release] tag` must contain `{{version}}`, got \"{tag}\""
        ));
    }
    let rest = tag.replace("{version}", "0");
    let chars_ok = rest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'));
    let shape_ok = !rest.contains("..")
        && !rest.contains("//")
        && !rest.starts_with(['/', '.'])
        && !rest.ends_with(['/', '.'])
        && !rest.ends_with(".lock");
    if !chars_ok || !shape_ok {
        return Err(format!(
            "`[release] tag` must name a git tag: ASCII letters, digits, `.`, `-`, `_` and `/` \
             around `{{version}}`, with no `..`, no leading or trailing `/` or `.` and no \
             `.lock` ending, got \"{tag}\""
        ));
    }
    Ok(())
}

/// `[acceptance]` in `pipeline.toml` (#4521). `wait-criterion-checks.sh` reads it from the PR's
/// base branch; conductor parses it here so that a bad value or an unknown key is refused like
/// any other `pipeline.toml` error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceConfig {
    /// `[acceptance] max_check_wait`: how long, in all, the acceptance check waits for the GitHub
    /// checks its criteria depend on (a criterion `needs_check`), as `"30m"`. Unset means
    /// [`DEFAULT_MAX_CHECK_WAIT`]; `"0s"` doesn't wait, so each such criterion asks a person.
    /// At most `"45m"`, a rule the reader checks.
    #[schemars(extend("default" = "30m"), regex(pattern = DURATION_PATTERN))]
    pub max_check_wait: Option<String>,
}

/// The default of `[acceptance] max_check_wait`.
pub const DEFAULT_MAX_CHECK_WAIT: Duration = Duration::from_secs(30 * 60);

/// The longest `[acceptance] max_check_wait`: the wait step's timeout (3000 s) must fit it.
pub const MAX_CHECK_WAIT_LIMIT: Duration = Duration::from_secs(45 * 60);

impl AcceptanceConfig {
    /// Refuse a `max_check_wait` that isn't a duration, or is longer than
    /// [`MAX_CHECK_WAIT_LIMIT`].
    fn validate(&self) -> std::result::Result<(), String> {
        if let Some(value) = &self.max_check_wait {
            let d = parse_duration(value).ok_or_else(|| {
                format!(
                    "`[acceptance] max_check_wait`: \"{value}\" is not a duration such as \"30m\" \
                     (a whole number and s, m or h)"
                )
            })?;
            if d > MAX_CHECK_WAIT_LIMIT {
                return Err(format!(
                    "`[acceptance] max_check_wait`: \"{value}\" is longer than the maximum, {}m",
                    MAX_CHECK_WAIT_LIMIT.as_secs() / 60
                ));
            }
        }
        Ok(())
    }

    /// `max_check_wait` as a duration, [`DEFAULT_MAX_CHECK_WAIT`] when unset. The file was
    /// validated when it was read, so a value that doesn't parse can't reach here.
    pub fn max_check_wait(&self) -> Duration {
        self.max_check_wait
            .as_deref()
            .and_then(parse_duration)
            .unwrap_or(DEFAULT_MAX_CHECK_WAIT)
    }
}

/// `[release] merge_method`: rebase (the default), squash or merge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseMergeMethod {
    /// Rebase the release branch onto the base: each commit lands as it is.
    #[default]
    Rebase,
    /// One squashed commit.
    Squash,
    /// A merge commit.
    Merge,
}

/// `[ci]` in `pipeline.toml` (#3812).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CiConfig {
    /// `[ci] runs_on_prs`: whether checks run on the repo's PRs. `true`, the default, makes
    /// verify-and-merge wait for them to register; with `false` it doesn't wait when none are
    /// reported. The scripts read it from the PR's base branch (`lib-pr-checks.sh`). A TOML
    /// bool only. `pr_checks` is its old name (#4605).
    #[serde(default = "default_true", alias = "pr_checks")]
    pub runs_on_prs: bool,
}

/// Written by hand: a derived `Default` would set `runs_on_prs` to `false`, and a
/// default-constructed config must never skip the wait for checks.
impl Default for CiConfig {
    fn default() -> Self {
        Self { runs_on_prs: true }
    }
}

/// `[pr_body]` in `pipeline.toml`: the PR description the pipeline writes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrBodyConfig {
    /// `[pr_body] workflow_diagrams`: whether the PR description gets a `## Workflow
    /// diagrams` section for the workflows and templates the PR changes. `true`, the default,
    /// adds it; `false` leaves it out. `workflow-diagrams.sh` reads it from the working tree.
    /// A TOML bool only.
    #[serde(default = "default_true")]
    pub workflow_diagrams: bool,
}

/// Written by hand: a derived `Default` would set `workflow_diagrams` to `false`.
impl Default for PrBodyConfig {
    fn default() -> Self {
        Self {
            workflow_diagrams: true,
        }
    }
}

/// `[agents]` in `pipeline.toml` (#3729).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    /// `[agents] isolate`: launch agent runs without the user's MCP servers, user plugins,
    /// user settings and auto-memory. `true`, the default; `false` is the opt-out for a repo
    /// whose agents need an MCP server or a user plugin. A TOML bool only.
    #[serde(default = "default_true")]
    pub isolate: bool,
    /// `[agents] short_cache`: let short agent steps write the five-minute prompt cache
    /// (#3730). `true`, the default, lets each agent's `[cache_ttl]` entry, `cache_ttl:`
    /// frontmatter or role decide; `false` puts every agent step on the one-hour cache. A TOML
    /// bool only.
    #[serde(default = "default_true")]
    pub short_cache: bool,
    /// `[agents] can_push`: the agents that may push to GitHub (#4786), by the name their `call`
    /// uses. Empty, the default: conductor refuses every agent step's push. Only the registered
    /// checkout's file counts, so a PR can't allow its own agents.
    #[serde(default)]
    pub can_push: Vec<String>,
}

/// Written by hand: a derived `Default` would set `isolate` and `short_cache` to `false`, and
/// a default-constructed config must never turn isolation off.
impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            isolate: true,
            short_cache: true,
            can_push: Vec::new(),
        }
    }
}

/// `[review]` in `pipeline.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    /// `[review] delivery`: how `submit-review.sh` posts the review, `review` (the default) or
    /// `comment`.
    #[serde(default)]
    pub delivery: ReviewDelivery,
    /// `[review] warnings_block`: whether warning findings block approval (#3722). `true`, the
    /// default, keeps them blocking; with `false`, `aggregate-reviews.sh` lists them as not
    /// blocking and only critical findings stop the review from approving. A TOML bool only.
    #[serde(default = "default_true")]
    pub warnings_block: bool,
    /// `[review] rereview_after_conflict`: what the review after an agent resolved a base
    /// conflict covers in `verify-and-merge` (#4211). `resolution`, the default, reviews only
    /// what changed since the last review in the PR's files; `full` reviews the whole PR.
    #[serde(default)]
    pub rereview_after_conflict: RereviewAfterConflict,
    /// `[[review.reviewers]]`: the paths that trigger each reviewer called from the repo's
    /// `hook-reviewers` workflow (#3899).
    #[serde(default)]
    pub reviewers: Vec<DeclaredReviewer>,
    /// `[review] skipped_reviewers`: whether the review body has the "Skipped reviewers" section
    /// and the partial / Incomplete heading (#3665). `true` when unset. `submit-review.sh` reads
    /// it; conductor only accepts it. A TOML bool.
    #[schemars(extend("default" = true))]
    pub skipped_reviewers: Option<bool>,
    /// `[review] since_last_review`: whether the review body says how each blocking finding of the
    /// previous round ended (#3665). `true` when unset. `submit-review.sh` reads it. A TOML bool.
    #[schemars(extend("default" = true))]
    pub since_last_review: Option<bool>,
    /// `[review] coverage`: whether the review body has the `**Scope:**` line (#3665). `true` when
    /// unset. `submit-review.sh` reads it. A TOML bool.
    #[schemars(extend("default" = true))]
    pub coverage: Option<bool>,
}

/// Written by hand: a derived `Default` would set `warnings_block` to `false`, and a
/// default-constructed config must never turn off blocking.
impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            delivery: ReviewDelivery::default(),
            warnings_block: true,
            rereview_after_conflict: RereviewAfterConflict::default(),
            reviewers: Vec::new(),
            skipped_reviewers: None,
            since_last_review: None,
            coverage: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// `[review] delivery`: a formal PR review (the default) or a marked PR issue comment, for a
/// repo whose reviews are posted under the PR author's own identity, where GitHub refuses an
/// approval or a change request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReviewDelivery {
    /// A formal PR review, which approves or requests changes.
    #[default]
    Review,
    /// A marked PR issue comment.
    Comment,
}

/// `[review] rereview_after_conflict`: the scope of the re-review after a base conflict was
/// resolved (#4211), read by `check-pr-ready.sh` through `lib-review-delivery.sh`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RereviewAfterConflict {
    /// The resolution and the PR's files the base changed, since the last review.
    #[default]
    Resolution,
    /// The whole PR.
    Full,
}

/// The parsed content of a `pipeline.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineToml {
    /// The pinned base version. `None` only in a file with settings tables but no `base`
    /// (a repo not on the base may still set its own briefs' models or its review, agent, CI
    /// or release settings).
    pub base: Option<String>,
    /// `[models]`: agent name → model.
    pub models: BTreeMap<String, String>,
    /// `[review]`, when the file has one.
    pub review: Option<ReviewConfig>,
    /// `[agents]`, when the file has one.
    pub agents: Option<AgentsConfig>,
    /// `[cache_ttl]`: agent name → prompt-cache lifetime.
    pub cache_ttl: BTreeMap<String, CacheTtl>,
    /// `[ci]`, when the file has one.
    pub ci: Option<CiConfig>,
    /// `[pr_body]`, when the file has one.
    pub pr_body: Option<PrBodyConfig>,
    /// `[release]`, when the file has one.
    pub release: Option<ReleaseConfig>,
    /// `[queue]`, when the file has one.
    pub queue: Option<QueueConfig>,
    /// `[step_pools]`: step name → pool.
    pub step_pools: BTreeMap<String, String>,
    /// The default script endings plus `[scripts] extensions`.
    pub script_extensions: ScriptExtensions,
    /// `[acceptance]`, when the file has one.
    pub acceptance: Option<AcceptanceConfig>,
}

/// Where a repo's pin file lives.
pub fn pin_path(repo_root: &Path) -> PathBuf {
    repo_root.join(PIN_FILE)
}

/// The JSON Schema pattern of what [`validate_version`] accepts. Change the two together.
pub(crate) const VERSION_PATTERN: &str = r"^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}$";

/// A pipeline base version is `X.Y.Z`, digits only. It becomes a cache path component and
/// part of a download URL, so nothing else is accepted.
pub fn validate_version(version: &str) -> Result<()> {
    let parts: Vec<&str> = version.split('.').collect();
    let ok = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(format!(
            "invalid pipeline base version '{version}': expected X.Y.Z, for example 0.24.0"
        )))
    }
}

/// An io failure that names the action and the path, which a bare `ConductorError::Io`
/// (just the OS message) does not: `failed to <action> <path>: <error>`.
pub(super) fn io_err(action: &str, path: &Path, e: std::io::Error) -> ConductorError {
    ConductorError::InvalidInput(format!("failed to {action} {}: {e}", path.display()))
}

/// Parse the text of a `pipeline.toml`. `origin` names it in errors. `base` is required
/// unless the file has a settings table (see `PipelineConfig::has_settings`).
pub fn parse_pipeline_toml(text: &str, origin: &str) -> Result<PipelineToml> {
    // `notify` is a machine's mode key (#4473): refused here with its own words, not as an
    // unknown key. A file with a setting's old and new name (#4605) is refused here too, naming
    // both, before the typed parse would call it a duplicate field.
    if let Ok(raw) = toml::from_str::<toml::Value>(text) {
        setting_names::check(SettingsFile::Pipeline, &raw)
            .map_err(|e| ConductorError::InvalidInput(format!("invalid {origin}: {e}")))?;
        let notify = raw
            .get("queue")
            .and_then(|q| q.get("agent"))
            .and_then(|a| a.get("notify"));
        if notify.is_some() {
            return Err(ConductorError::InvalidInput(format!(
                "invalid {origin}: {}",
                crate::queue::watch::modes::NOTIFY_IN_POLICY
            )));
        }
    }
    let config: PipelineConfig = toml::from_str(text)
        .map_err(|e| ConductorError::InvalidInput(format!("invalid {origin}: {e}")))?;
    for (agent, model) in &config.models {
        if agent.trim().is_empty() {
            return Err(ConductorError::InvalidInput(format!(
                "{origin}: `[models]` has an empty agent name"
            )));
        }
        if model.is_empty() || model.chars().any(char::is_whitespace) {
            return Err(ConductorError::InvalidInput(format!(
                "{origin}: `[models] {agent}` must be a model name with no whitespace, got \"{model}\""
            )));
        }
    }
    if config.cache_ttl.keys().any(|agent| agent.trim().is_empty()) {
        return Err(ConductorError::InvalidInput(format!(
            "{origin}: `[cache_ttl]` has an empty agent name"
        )));
    }
    if let Some(review) = &config.review {
        validate_reviewers(&review.reviewers)
            .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    }
    if let Some(release) = &config.release {
        release
            .validate()
            .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    }
    if let Some(queue) = &config.queue {
        queue
            .validate()
            .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    }
    if let Some(acceptance) = &config.acceptance {
        acceptance
            .validate()
            .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    }
    validate_resources(&config.step_pools)
        .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    let extras = config.scripts.as_ref().map(|s| s.extensions.as_slice());
    let script_extensions = parse_script_extensions(extras.unwrap_or_default())
        .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?;
    match &config.base {
        Some(base) => validate_version(base)
            .map_err(|e| ConductorError::InvalidInput(format!("{origin}: {e}")))?,
        None if !config.has_settings() => {
            return Err(ConductorError::InvalidInput(format!(
                "{origin} has no `base` version"
            )))
        }
        None => {}
    }
    Ok(PipelineToml {
        base: config.base,
        models: config.models,
        review: config.review,
        agents: config.agents,
        cache_ttl: config.cache_ttl,
        ci: config.ci,
        pr_body: config.pr_body,
        release: config.release,
        queue: config.queue,
        step_pools: config.step_pools,
        script_extensions,
        acceptance: config.acceptance,
    })
}

/// Parse the text of a pin file. `origin` names it in errors. `Ok(None)` for a file that
/// has settings tables but no `base` (see `PipelineConfig::has_settings`).
pub(super) fn parse_pin(text: &str, origin: &str) -> Result<Option<String>> {
    parse_pipeline_toml(text, origin).map(|p| p.base)
}

/// Read `<repo_root>/.conductor/pipeline.toml`. `Ok(None)` when the file doesn't exist; an
/// error naming the file when it is malformed.
pub fn read_pipeline_toml(repo_root: &Path) -> Result<Option<PipelineToml>> {
    let path = pin_path(repo_root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("read", &path, e)),
    };
    parse_pipeline_toml(&text, &path.display().to_string()).map(Some)
}

/// The `[models]` table of `<repo_root>/.conductor/pipeline.toml`: `Ok(None)` when the file
/// doesn't exist, the (possibly empty) table when it does.
pub fn read_model_overrides(repo_root: &Path) -> Result<Option<BTreeMap<String, String>>> {
    Ok(read_pipeline_toml(repo_root)?.map(|p| p.models))
}

/// The `[agents]` table of `<repo_root>/.conductor/pipeline.toml`: `Ok(None)` when the file
/// doesn't exist, `Ok(Some(None))` when it exists without the table.
pub fn read_agents_config(repo_root: &Path) -> Result<Option<Option<AgentsConfig>>> {
    Ok(read_pipeline_toml(repo_root)?.map(|p| p.agents))
}

/// The prompt-cache settings of `<repo_root>/.conductor/pipeline.toml` (#3730): `[agents]
/// short_cache` (`true` when the file has no `[agents]` table or the table doesn't set it) and
/// the `[cache_ttl]` table. `Ok(None)` when the file doesn't exist.
pub fn read_cache_ttl_config(
    repo_root: &Path,
) -> Result<Option<(bool, BTreeMap<String, CacheTtl>)>> {
    Ok(read_pipeline_toml(repo_root)?.map(|p| {
        let short_cache = p.agents.is_none_or(|a| a.short_cache);
        (short_cache, p.cache_ttl)
    }))
}

/// Read the pinned base version from `<repo_root>/.conductor/pipeline.toml`. `Ok(None)` when
/// the file doesn't exist; an error naming the file when it is malformed.
pub fn read_pin(repo_root: &Path) -> Result<Option<String>> {
    Ok(read_pipeline_toml(repo_root)?.and_then(|p| p.base))
}

/// The version pinned at git ref `git_ref` of the repo at `repo_root`. `Ok(None)` when the
/// ref has no pin file; an error when the ref doesn't exist or the file is malformed.
pub fn read_pin_at_ref(repo_root: &Path, git_ref: &str) -> Result<Option<String>> {
    match crate::git::file_at_ref(repo_root, git_ref, PIN_FILE)? {
        Some(text) => parse_pin(&text, &format!("{git_ref}:{PIN_FILE}")),
        None => Ok(None),
    }
}

/// `text` (the current pin file, if any) with its `base` set to `version`. The `base = ...`
/// line of the root table is replaced in place so comments and other lines survive; without
/// one, a line is added at the end of the root table (before the first `[table]` header, so it
/// never lands inside `[models]`).
pub fn rewrite_pin(text: Option<&str>, version: &str) -> String {
    let line = format!("base = \"{version}\"");
    let Some(text) = text else {
        return format!("{line}\n");
    };
    let mut replaced = false;
    let mut in_root = true;
    let mut out = String::with_capacity(text.len() + line.len() + 1);
    for l in text.split_inclusive('\n') {
        let key = l.trim_start();
        if in_root && key.starts_with('[') {
            in_root = false;
            if !replaced {
                // Add the missing `base` at the end of the root table.
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&line);
                out.push('\n');
                replaced = true;
            }
        }
        let is_base = in_root
            && !replaced
            && key.starts_with("base")
            && key["base".len()..].trim_start().starts_with('=');
        if is_base {
            out.push_str(&line);
            if l.ends_with('\n') {
                out.push('\n');
            }
            replaced = true;
        } else {
            out.push_str(l);
        }
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Order two `X.Y.Z` versions numerically (so 0.25.10 > 0.25.9). Inputs that aren't
/// `X.Y.Z` compare as 0.0.0; validate them first.
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(v: &str) -> [u64; 3] {
        let mut out = [0u64; 3];
        for (i, p) in v.split('.').take(3).enumerate() {
            out[i] = p.parse().unwrap_or(0);
        }
        out
    }
    parts(a).cmp(&parts(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `VERSION_PATTERN` (the schema) and `validate_version` (the reader) accept the same strings.
    #[test]
    fn the_version_pattern_matches_what_validate_version_accepts() {
        let pattern = regex_lite::Regex::new(VERSION_PATTERN).unwrap();
        let nine = "1".repeat(9);
        let ten = "1".repeat(10);
        let accepted = [
            "0.24.0".to_string(),
            "1.2.3".to_string(),
            format!("{nine}.{nine}.{nine}"),
        ];
        let refused = [
            String::new(),
            "1.2".into(),
            "1.2.3.4".into(),
            "v1.2.3".into(),
            "1.2.x".into(),
            "1..3".into(),
            "1.2.3-alpha".into(),
            "../x".into(),
            format!("{ten}.1.1"),
        ];
        for s in accepted.iter().chain(refused.iter()) {
            assert_eq!(
                pattern.is_match(s),
                validate_version(s).is_ok(),
                "{s:?}: pattern and parser differ"
            );
        }
        assert!(accepted.iter().all(|s| validate_version(s).is_ok()));
        assert!(refused.iter().all(|s| validate_version(s).is_err()));
    }

    fn repo_with(pin: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(text) = pin {
            std::fs::write(pin_path(dir.path()), text).unwrap();
        }
        dir
    }

    fn err_of(pin: &str) -> String {
        let dir = repo_with(Some(pin));
        read_pin(dir.path()).unwrap_err().to_string()
    }

    #[test]
    fn no_file_means_no_pin() {
        let dir = repo_with(None);
        assert_eq!(read_pin(dir.path()).unwrap(), None);
    }

    #[test]
    fn reads_a_valid_pin() {
        let dir = repo_with(Some("base = \"0.24.0\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap().as_deref(), Some("0.24.0"));
    }

    #[test]
    fn unknown_key_is_refused_and_named() {
        let msg = err_of("base = \"0.24.0\"\nbse = \"1\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("bse"), "{msg}");
    }

    #[test]
    fn missing_base_is_reported() {
        let msg = err_of("");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("no `base` version"), "{msg}");
    }

    #[test]
    fn bad_versions_are_refused() {
        for bad in ["v0.24", "../x", "0.24", "0.24.0.1", "0.24.x", "", "1.2.-3"] {
            let msg = err_of(&format!("base = \"{bad}\"\n"));
            assert!(msg.contains("pipeline.toml"), "{bad}: {msg}");
            assert!(msg.contains("X.Y.Z"), "{bad}: {msg}");
        }
    }

    #[test]
    fn non_string_base_is_refused() {
        assert!(err_of("base = 24\n").contains("pipeline.toml"));
    }

    #[test]
    fn invalid_toml_names_the_file() {
        assert!(err_of("base = = 1").contains("pipeline.toml"));
    }

    #[test]
    fn script_extensions_are_added_to_the_default_list() {
        let parse = |text: &str| parse_pipeline_toml(text, "t").unwrap().script_extensions;
        // A file with only `[scripts]` needs no `base`.
        let exts = parse("[scripts]\nextensions = [\"kts\", \"SH\"]\n");
        assert_eq!(exts.extras(), ["kts"]);
        assert!(exts.contains("sh") && exts.contains("kts"));
        for text in ["base = \"0.24.0\"\n", "[scripts]\n"] {
            assert_eq!(parse(text), ScriptExtensions::default(), "{text}");
        }
    }

    #[test]
    fn a_bad_script_extension_is_refused_and_named() {
        for bad in ["", ".kts", "a/b", "k ts", "*", "k,ts"] {
            let msg = err_of(&format!("[scripts]\nextensions = [\"kts\", \"{bad}\"]\n"));
            assert!(msg.contains("pipeline.toml"), "{bad}: {msg}");
            assert!(msg.contains("`[scripts] extensions`"), "{bad}: {msg}");
            let named = msg.contains(&format!("'{bad}'")) || msg.contains(&format!("\"{bad}\""));
            assert!(named, "{bad}: {msg}");
            assert!(msg.contains("adds"), "{bad}: {msg}");
        }
        let msg = err_of("[scripts]\nextension = [\"kts\"]\n");
        assert!(msg.contains("extension"), "{msg}");
    }

    #[test]
    fn rewrite_keeps_comments_and_other_lines() {
        let text = "# pinned\nbase = \"0.24.0\" # was 0.23\n";
        assert_eq!(
            rewrite_pin(Some(text), "0.25.1"),
            "# pinned\nbase = \"0.25.1\"\n"
        );
        assert_eq!(
            rewrite_pin(Some("# only a comment\n"), "0.25.1"),
            "# only a comment\nbase = \"0.25.1\"\n"
        );
        assert_eq!(rewrite_pin(None, "0.25.1"), "base = \"0.25.1\"\n");
    }

    #[test]
    fn rewrite_keeps_base_in_the_root_table_with_models() {
        // Replace: only the root table's `base` line changes, not a `[models]` key starting
        // with `base`.
        let text = "base = \"0.24.0\"\n\n[models]\nbaseline = \"m\"\nbase = \"x\"\n";
        assert_eq!(
            rewrite_pin(Some(text), "0.25.1"),
            "base = \"0.25.1\"\n\n[models]\nbaseline = \"m\"\nbase = \"x\"\n"
        );
        // Append: a missing `base` goes before the first table header.
        let text = "# models only\n[models]\nimplement = \"claude-opus-5-5\"\n";
        let out = rewrite_pin(Some(text), "0.25.1");
        assert_eq!(
            out,
            "# models only\nbase = \"0.25.1\"\n[models]\nimplement = \"claude-opus-5-5\"\n"
        );
        let parsed = parse_pipeline_toml(&out, "t").unwrap();
        assert_eq!(parsed.base.as_deref(), Some("0.25.1"));
        assert_eq!(parsed.models["implement"], "claude-opus-5-5");
        // `[models]` first, `base` nowhere: same.
        assert_eq!(
            rewrite_pin(Some("[models]\nplan = \"m\""), "0.25.1"),
            "base = \"0.25.1\"\n[models]\nplan = \"m\""
        );
    }

    #[test]
    fn models_table_parses() {
        let dir = repo_with(Some(
            "base = \"0.24.0\"\n\n[models]\nimplement = \"claude-opus-5-5\"\n",
        ));
        assert_eq!(read_pin(dir.path()).unwrap().as_deref(), Some("0.24.0"));
        let models = read_model_overrides(dir.path()).unwrap().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models["implement"], "claude-opus-5-5");
    }

    #[test]
    fn models_only_file_has_no_pin() {
        let dir = repo_with(Some("[models]\nplan = \"m\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        assert_eq!(
            read_model_overrides(dir.path()).unwrap().unwrap()["plan"],
            "m"
        );
        // An empty `[models]` table doesn't excuse a missing `base`.
        let msg = err_of("[models]\n");
        assert!(msg.contains("no `base` version"), "{msg}");
    }

    #[test]
    fn bad_model_entries_are_refused_and_named() {
        let msg = err_of("base = \"0.24.0\"\n[models]\nimplement = \"\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("implement"), "{msg}");
        let msg = err_of("base = \"0.24.0\"\n[models]\nimplement = \"a b\"\n");
        assert!(msg.contains("implement"), "{msg}");
        let msg = err_of("base = \"0.24.0\"\n[models]\n\"\" = \"m\"\n");
        assert!(msg.contains("empty agent name"), "{msg}");
        assert!(err_of("base = \"0.24.0\"\n[models]\nimplement = 1\n").contains("pipeline.toml"));
    }

    #[test]
    fn no_file_means_no_model_overrides() {
        let dir = repo_with(None);
        assert_eq!(read_model_overrides(dir.path()).unwrap(), None);
        let dir = repo_with(Some("base = \"0.24.0\"\n"));
        assert_eq!(
            read_model_overrides(dir.path()).unwrap(),
            Some(BTreeMap::new())
        );
    }

    fn delivery_of(text: &str) -> Option<ReviewDelivery> {
        parse_pipeline_toml(text, "t")
            .unwrap()
            .review
            .map(|r| r.delivery)
    }

    #[test]
    fn review_delivery_parses() {
        assert_eq!(
            delivery_of("base = \"0.27.0\"\n[review]\ndelivery = \"comment\"\n"),
            Some(ReviewDelivery::Comment)
        );
        assert_eq!(
            delivery_of("base = \"0.27.0\"\n[review]\ndelivery = \"review\"\n"),
            Some(ReviewDelivery::Review)
        );
        assert_eq!(delivery_of("base = \"0.27.0\"\n"), None);
    }

    #[test]
    fn bad_review_delivery_is_refused_and_named() {
        let msg = err_of("base = \"0.27.0\"\n[review]\ndelivery = \"comments\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("comments"), "{msg}");
        let msg = err_of("base = \"0.27.0\"\n[review]\ndelivry = \"comment\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("delivry"), "{msg}");
    }

    #[test]
    fn review_only_file_has_no_pin() {
        let dir = repo_with(Some("[review]\ndelivery = \"comment\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let review = read_pipeline_toml(dir.path()).unwrap().unwrap().review;
        assert_eq!(review.map(|r| r.delivery), Some(ReviewDelivery::Comment));
    }

    fn warnings_block_of(text: &str) -> Option<bool> {
        parse_pipeline_toml(text, "t")
            .unwrap()
            .review
            .map(|r| r.warnings_block)
    }

    #[test]
    fn review_warnings_block_parses_and_defaults_to_true() {
        assert_eq!(
            warnings_block_of("base = \"0.27.4\"\n[review]\nwarnings_block = false\n"),
            Some(false)
        );
        assert_eq!(
            warnings_block_of("base = \"0.27.4\"\n[review]\nwarnings_block = true\n"),
            Some(true)
        );
        assert_eq!(
            warnings_block_of("base = \"0.27.4\"\n[review]\ndelivery = \"comment\"\n"),
            Some(true)
        );
        assert!(ReviewConfig::default().warnings_block);
    }

    #[test]
    fn bad_review_warnings_block_is_refused_and_named() {
        let msg = err_of("base = \"0.27.4\"\n[review]\nwarnings_block = \"nope\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("warnings_block"), "{msg}");
    }

    #[test]
    fn review_only_file_with_warnings_block_has_no_pin() {
        let dir = repo_with(Some("[review]\nwarnings_block = false\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let review = read_pipeline_toml(dir.path()).unwrap().unwrap().review;
        assert_eq!(review.map(|r| r.warnings_block), Some(false));
    }

    fn rereview_after_conflict_of(text: &str) -> Option<RereviewAfterConflict> {
        parse_pipeline_toml(text, "t")
            .unwrap()
            .review
            .map(|r| r.rereview_after_conflict)
    }

    #[test]
    fn review_rereview_after_conflict_parses_and_defaults_to_resolution() {
        assert_eq!(
            rereview_after_conflict_of(
                "base = \"0.40.0\"\n[review]\nrereview_after_conflict = \"full\"\n"
            ),
            Some(RereviewAfterConflict::Full)
        );
        assert_eq!(
            rereview_after_conflict_of(
                "base = \"0.40.0\"\n[review]\nrereview_after_conflict = \"resolution\"\n"
            ),
            Some(RereviewAfterConflict::Resolution)
        );
        assert_eq!(
            rereview_after_conflict_of("base = \"0.40.0\"\n[review]\ndelivery = \"comment\"\n"),
            Some(RereviewAfterConflict::Resolution)
        );
        assert_eq!(
            ReviewConfig::default().rereview_after_conflict,
            RereviewAfterConflict::Resolution
        );
    }

    #[test]
    fn bad_review_rereview_after_conflict_is_refused_and_named() {
        let msg = err_of("base = \"0.40.0\"\n[review]\nrereview_after_conflict = \"partial\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("rereview_after_conflict"), "{msg}");
        assert!(msg.contains("partial"), "{msg}");
    }

    fn isolate_of(text: &str) -> Option<bool> {
        parse_pipeline_toml(text, "t")
            .unwrap()
            .agents
            .map(|a| a.isolate)
    }

    #[test]
    fn agents_isolate_parses_and_defaults_to_true() {
        assert_eq!(
            isolate_of("base = \"0.27.5\"\n[agents]\nisolate = false\n"),
            Some(false)
        );
        assert_eq!(
            isolate_of("base = \"0.27.5\"\n[agents]\nisolate = true\n"),
            Some(true)
        );
        assert_eq!(isolate_of("base = \"0.27.5\"\n[agents]\n"), Some(true));
        assert_eq!(isolate_of("base = \"0.27.5\"\n"), None);
        assert!(AgentsConfig::default().isolate);
    }

    #[test]
    fn agents_only_file_has_no_pin() {
        let dir = repo_with(Some("[agents]\nisolate = false\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let agents = read_agents_config(dir.path()).unwrap().unwrap();
        assert_eq!(agents.map(|a| a.isolate), Some(false));
    }

    #[test]
    fn bad_agents_entries_are_refused_and_named() {
        let msg = err_of("base = \"0.27.5\"\n[agents]\nisolate = \"no\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("isolate"), "{msg}");
        let msg = err_of("base = \"0.27.5\"\n[agents]\nisolated = false\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("isolated"), "{msg}");
    }

    #[test]
    fn agents_can_push_parses_and_defaults_to_empty() {
        let can_push_of = |text: &str| {
            parse_pipeline_toml(text, "t")
                .unwrap()
                .agents
                .map(|a| a.can_push)
        };
        assert_eq!(
            can_push_of("[agents]\ncan_push = [\"sync-docs\"]\n"),
            Some(vec!["sync-docs".to_string()])
        );
        assert_eq!(can_push_of("[agents]\nisolate = false\n"), Some(vec![]));
        assert!(AgentsConfig::default().can_push.is_empty());
        let msg = err_of("[agents]\ncan_push = \"sync-docs\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("can_push"), "{msg}");
    }

    #[test]
    fn agents_short_cache_parses_and_defaults_to_true() {
        let short_cache_of = |text: &str| {
            parse_pipeline_toml(text, "t")
                .unwrap()
                .agents
                .map(|a| a.short_cache)
        };
        assert_eq!(
            short_cache_of("base = \"0.27.5\"\n[agents]\nshort_cache = false\n"),
            Some(false)
        );
        assert_eq!(
            short_cache_of("base = \"0.27.5\"\n[agents]\nisolate = false\n"),
            Some(true)
        );
        assert!(AgentsConfig::default().short_cache);
        let msg = err_of("base = \"0.27.5\"\n[agents]\nshort_cache = \"no\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("short_cache"), "{msg}");
    }

    #[test]
    fn ci_pr_checks_parses_and_defaults_to_true() {
        let pr_checks_of = |text: &str| {
            parse_pipeline_toml(text, "t")
                .unwrap()
                .ci
                .map(|c| c.runs_on_prs)
        };
        assert_eq!(
            pr_checks_of("base = \"0.30.0\"\n[ci]\npr_checks = false\n"),
            Some(false)
        );
        assert_eq!(
            pr_checks_of("base = \"0.30.0\"\n[ci]\npr_checks = true\n"),
            Some(true)
        );
        assert_eq!(pr_checks_of("base = \"0.30.0\"\n[ci]\n"), Some(true));
        assert_eq!(pr_checks_of("base = \"0.30.0\"\n"), None);
        assert!(CiConfig::default().runs_on_prs);
    }

    #[test]
    fn pr_body_workflow_diagrams_parses_and_defaults_to_true() {
        let diagrams_of = |text: &str| {
            parse_pipeline_toml(text, "t")
                .unwrap()
                .pr_body
                .map(|c| c.workflow_diagrams)
        };
        assert_eq!(
            diagrams_of("base = \"0.41.0\"\n[pr_body]\nworkflow_diagrams = false\n"),
            Some(false)
        );
        assert_eq!(diagrams_of("base = \"0.41.0\"\n[pr_body]\n"), Some(true));
        assert_eq!(diagrams_of("base = \"0.41.0\"\n"), None);
        assert!(PrBodyConfig::default().workflow_diagrams);
        // A settings table alone lets the file omit `base`.
        assert_eq!(
            diagrams_of("[pr_body]\nworkflow_diagrams = false\n"),
            Some(false)
        );
        let msg = err_of("base = \"0.41.0\"\n[pr_body]\nworkflow_diagram = false\n");
        assert!(msg.contains("unknown field `workflow_diagram`"), "{msg}");
        let msg = err_of("base = \"0.41.0\"\n[pr_body]\nworkflow_diagrams = \"no\"\n");
        assert!(msg.contains("workflow_diagrams"), "{msg}");
    }

    #[test]
    fn acceptance_max_check_wait_parses_and_defaults_to_30m() {
        let acceptance_of = |text: &str| parse_pipeline_toml(text, "t").unwrap().acceptance;
        let wait_of = |value: &str| {
            let text = format!("[acceptance]\nmax_check_wait = \"{value}\"\n");
            acceptance_of(&text).unwrap().max_check_wait()
        };
        assert_eq!(wait_of("30m"), Duration::from_secs(30 * 60));
        assert_eq!(wait_of("0s"), Duration::ZERO);
        assert_eq!(wait_of("45m"), MAX_CHECK_WAIT_LIMIT);
        let a = acceptance_of("base = \"0.49.0\"\n[acceptance]\n").unwrap();
        assert_eq!(a.max_check_wait(), DEFAULT_MAX_CHECK_WAIT);
        assert_eq!(acceptance_of("base = \"0.49.0\"\n"), None);
        assert_eq!(
            AcceptanceConfig::default().max_check_wait(),
            DEFAULT_MAX_CHECK_WAIT
        );
        // A settings table alone lets the file omit `base`.
        let dir = repo_with(Some("[acceptance]\nmax_check_wait = \"10m\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let a = read_pipeline_toml(dir.path()).unwrap().unwrap().acceptance;
        assert_eq!(
            a.map(|a| a.max_check_wait()),
            Some(Duration::from_secs(600))
        );
    }

    #[test]
    fn bad_acceptance_entries_are_refused_and_named() {
        for bad in ["30", "30 m", "1.5m", "", "m"] {
            let msg = err_of(&format!(
                "base = \"0.49.0\"\n[acceptance]\nmax_check_wait = \"{bad}\"\n"
            ));
            assert!(msg.contains("pipeline.toml"), "{bad}: {msg}");
            assert!(msg.contains("max_check_wait"), "{bad}: {msg}");
            assert!(msg.contains("not a duration"), "{bad}: {msg}");
        }
        for long in ["2h", "46m"] {
            let msg = err_of(&format!(
                "base = \"0.49.0\"\n[acceptance]\nmax_check_wait = \"{long}\"\n"
            ));
            assert!(msg.contains("maximum, 45m"), "{long}: {msg}");
        }
        let msg = err_of("base = \"0.49.0\"\n[acceptance]\nmax_check_wait = 30\n");
        assert!(msg.contains("max_check_wait"), "{msg}");
        let msg = err_of("[acceptance]\nmax_checks_wait = \"30m\"\n");
        assert!(msg.contains("unknown field `max_checks_wait`"), "{msg}");
    }

    #[test]
    fn ci_only_file_has_no_pin() {
        let dir = repo_with(Some("[ci]\npr_checks = false\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let ci = read_pipeline_toml(dir.path()).unwrap().unwrap().ci;
        assert_eq!(ci.map(|c| c.runs_on_prs), Some(false));
    }

    #[test]
    fn bad_ci_entries_are_refused_and_named() {
        let msg = err_of("base = \"0.30.0\"\n[ci]\npr_checks = \"false\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("pr_checks"), "{msg}");
        let msg = err_of("base = \"0.30.0\"\n[ci]\npr_check = false\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("unknown field `pr_check`"), "{msg}");
    }

    #[test]
    fn release_table_parses_and_defaults() {
        let release_of = |text: &str| parse_pipeline_toml(text, "t").unwrap().release;
        let r = release_of(
            "base = \"0.32.0\"\n[release]\nmilestone = \"\"\nmerge_method = \"squash\"\n\
             check_before_merge = \"Test the build on a real iPhone\"\n\
             after_merge = [\"Tag v{version}\", \"Close the milestone\"]\n\
             tag = \"runkon-flow-v{version}\"\ndeletes_branch = false\n",
        )
        .unwrap();
        assert_eq!(r.tag.as_deref(), Some("runkon-flow-v{version}"));
        assert_eq!(r.deletes_branch, Some(false));
        assert_eq!(r.milestone.as_deref(), Some(""));
        assert_eq!(r.merge_method, ReleaseMergeMethod::Squash);
        assert_eq!(
            r.check_before_merge.as_deref(),
            Some("Test the build on a real iPhone")
        );
        assert_eq!(r.after_merge, vec!["Tag v{version}", "Close the milestone"]);

        let r = release_of("base = \"0.32.0\"\n[release]\n").unwrap();
        assert_eq!(r, ReleaseConfig::default());
        assert_eq!(r.merge_method, ReleaseMergeMethod::Rebase);
        assert_eq!(r.milestone, None);
        assert!(r.after_merge.is_empty());
        assert_eq!(r.tag, None);
        assert_eq!(r.deletes_branch, None);
        assert_eq!(release_of("base = \"0.32.0\"\n"), None);
    }

    #[test]
    fn release_only_file_has_no_pin() {
        let dir = repo_with(Some("[release]\nmerge_method = \"merge\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let release = read_pipeline_toml(dir.path()).unwrap().unwrap().release;
        assert_eq!(
            release.map(|r| r.merge_method),
            Some(ReleaseMergeMethod::Merge)
        );
    }

    #[test]
    fn bad_release_entries_are_refused_and_named() {
        let msg = err_of("base = \"0.32.0\"\n[release]\nmerge_method = \"fast-forward\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("fast-forward"), "{msg}");
        let msg = err_of("base = \"0.32.0\"\n[release]\nmilestones = \"x\"\n");
        assert!(msg.contains("unknown field `milestones`"), "{msg}");
        let msg = err_of("base = \"0.32.0\"\n[release]\nafter_merge = \"one line\"\n");
        assert!(msg.contains("after_merge"), "{msg}");
        // `deletes_branch` is a boolean: a string, even "true", is refused (#4783).
        for bad in ["\"no\"", "\"true\"", "1"] {
            let msg = err_of(&format!(
                "base = \"0.32.0\"\n[release]\ndeletes_branch = {bad}\n"
            ));
            assert!(msg.contains("pipeline.toml"), "{bad}: {msg}");
            assert!(msg.contains("deletes_branch"), "{bad}: {msg}");
        }
        // A tag without `{version}` would name the same tag for every release (#4476).
        let msg = err_of("base = \"0.32.0\"\n[release]\ntag = \"runkon-flow\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("[release] tag"), "{msg}");
        assert!(msg.contains("{version}"), "{msg}");
        for bad in [
            "v {version}",
            "../v{version}",
            "v{version}.lock",
            "/v{version}",
            "v{version}^",
        ] {
            let msg = err_of(&format!("base = \"0.32.0\"\n[release]\ntag = \"{bad}\"\n"));
            assert!(msg.contains("[release] tag"), "{bad}: {msg}");
        }
        for good in [
            "v{version}",
            "runkon-flow-v{version}",
            "crates/x/{version}",
            "{version}",
        ] {
            let text = format!("base = \"0.32.0\"\n[release]\ntag = \"{good}\"\n");
            assert!(parse_pipeline_toml(&text, "t").is_ok(), "{good}");
        }
    }

    #[test]
    fn cache_ttl_table_parses() {
        let dir = repo_with(Some(
            "base = \"0.27.5\"\n[cache_ttl]\nplan = \"1h\"\nreview-security = \"5m\"\n",
        ));
        let (short_cache, table) = read_cache_ttl_config(dir.path()).unwrap().unwrap();
        assert!(short_cache);
        assert_eq!(table["plan"], CacheTtl::OneHour);
        assert_eq!(table["review-security"], CacheTtl::FiveMinutes);
        let dir = repo_with(Some("base = \"0.27.5\"\n[agents]\nshort_cache = false\n"));
        let (short_cache, table) = read_cache_ttl_config(dir.path()).unwrap().unwrap();
        assert!(!short_cache);
        assert!(table.is_empty());
        assert_eq!(read_cache_ttl_config(repo_with(None).path()).unwrap(), None);
    }

    #[test]
    fn bad_cache_ttl_entries_are_refused_and_named() {
        let msg = err_of("base = \"0.27.5\"\n[cache_ttl]\nplan = \"10m\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("10m"), "{msg}");
        let msg = err_of("base = \"0.27.5\"\n[cache_ttl]\nplan = 5\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        let msg = err_of("base = \"0.27.5\"\n[cache_ttl]\n\"\" = \"5m\"\n");
        assert!(msg.contains("empty agent name"), "{msg}");
        let msg = err_of("base = \"0.27.5\"\n[agents]\nshort_caches = false\n");
        assert!(msg.contains("short_caches"), "{msg}");
    }

    #[test]
    fn cache_ttl_only_file_has_no_pin() {
        let dir = repo_with(Some("[cache_ttl]\nplan = \"1h\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        // An empty `[cache_ttl]` table doesn't excuse a missing `base`.
        let msg = err_of("[cache_ttl]\n");
        assert!(msg.contains("no `base` version"), "{msg}");
    }

    #[test]
    fn queue_hold_merge_table_parses() {
        let dir = repo_with(Some(
            "[[queue.hold_merge]]\nsource_type = \"jira\"\nbase = \"release/*\"\n\
             reason = \"QA merges this PR\"\n\n[[queue.hold_merge]]\nbase = \"hotfix\"\n\
             reason = \"Ops merges hotfixes\"\n",
        ));
        // A `[queue]`-only file needs no `base`.
        assert_eq!(read_pin(dir.path()).unwrap(), None);
        let rules = crate::pipeline::read_hold_merge_rules(dir.path()).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].source_type.as_deref(), Some("jira"));
        assert_eq!(rules[0].base_branch, "release/*");
        assert_eq!(rules[0].reason, "QA merges this PR");
        assert_eq!(rules[1].source_type, None);
        let none = crate::pipeline::read_hold_merge_rules(repo_with(None).path()).unwrap();
        assert!(none.is_empty());
        let empty = parse_pipeline_toml("base = \"0.33.0\"\n[queue]\n", "t").unwrap();
        assert_eq!(empty.queue.map(|q| q.hold_merge.len()), Some(0));
    }

    #[test]
    fn bad_queue_entries_are_refused_and_named() {
        let msg = err_of(
            "[[queue.hold_merge]]\nbase = \"release/*\"\nreason = \"QA\"\nmerge = \"never\"\n",
        );
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("unknown field `merge`"), "{msg}");
        let msg = err_of("[queue]\nhold = []\n");
        assert!(msg.contains("unknown field `hold`"), "{msg}");
        let msg = err_of("[[queue.hold_merge]]\nreason = \"QA\"\n");
        assert!(msg.contains("base"), "{msg}");
        let msg = err_of("[[queue.hold_merge]]\nbase = \" \"\nreason = \"QA\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("`base_branch`"), "{msg}");
        let msg = err_of("[[queue.hold_merge]]\nbase = \"release/*\"\nreason = \"\"\n");
        assert!(msg.contains("`reason`"), "{msg}");
        let msg = err_of(
            "[[queue.hold_merge]]\nsource_type = \"a b\"\nbase = \"release/*\"\nreason = \"QA\"\n",
        );
        assert!(msg.contains("`source_type`"), "{msg}");
    }

    /// A `pipeline.toml` that sets the renamed setting `r` under `key`, its old or its new name.
    /// A new entry of the rename table needs its own text here, or this panics.
    fn text_with(r: &setting_names::Rename, key: &str) -> String {
        match r.new {
            "runs_on_prs" => format!("[ci]\n{key} = false\n"),
            "step_pools" => format!("[{key}]\nverify = \"simulator\"\nmy-deploy = \"external\"\n"),
            "base_branch" => {
                let list = r.table.last().unwrap();
                format!("[[queue.{list}]]\n{key} = \"release/*\"\nreason = \"QA merges it\"\n")
            }
            // Both old names are parts of `fixes`: each text has both.
            "fixes" if key == "fixes" => {
                "[queue.agent]\nfixes = { attempts = 2, longest = \"3h\" }\n".to_string()
            }
            "fixes" => "[queue.agent]\nfix_attempts = 2\nfix_hours = 3\n".to_string(),
            other => panic!("no pipeline.toml text for the renamed setting `{other}`"),
        }
    }

    #[test]
    fn each_old_setting_name_parses_as_its_new_name() {
        let renames = setting_names::RENAMES
            .iter()
            .filter(|r| r.file == SettingsFile::Pipeline);
        let mut n = 0;
        for r in renames {
            n += 1;
            let old = parse_pipeline_toml(&text_with(r, r.old), "t").unwrap();
            let new = parse_pipeline_toml(&text_with(r, r.new), "t").unwrap();
            assert_eq!(old, new, "{} -> {}", r.old, r.new);
            assert_ne!(
                old,
                PipelineToml::default(),
                "{}: the setting was read",
                r.new
            );
        }
        assert_eq!(n, 6);
    }

    #[test]
    fn ci_runs_on_prs_and_pr_checks_give_the_same_value() {
        let of = |text: &str| {
            parse_pipeline_toml(text, "t")
                .unwrap()
                .ci
                .unwrap()
                .runs_on_prs
        };
        for value in [false, true] {
            assert_eq!(
                of(&format!("[ci]\nruns_on_prs = {value}\n")),
                of(&format!("[ci]\npr_checks = {value}\n")),
            );
            assert_eq!(of(&format!("[ci]\nruns_on_prs = {value}\n")), value);
        }
        let msg = err_of("base = \"0.49.0\"\n[ci]\nruns_on_prs = \"false\"\n");
        assert!(msg.contains("runs_on_prs"), "{msg}");
    }

    #[test]
    fn step_pools_and_resources_give_the_same_pools() {
        let of = |table: &str| {
            let dir = repo_with(Some(&format!("[{table}]\nverify = \"simulator\"\n")));
            super::super::resources::step_resources(dir.path(), dir.path()).unwrap()
        };
        assert_eq!(of("step_pools"), of("resources"));
        assert_eq!(of("step_pools")["verify"], "simulator");
        let msg = err_of("[step_pools]\nverify = \"merge\"\n");
        assert!(msg.contains("[step_pools] verify"), "{msg}");
    }

    #[test]
    fn base_branch_and_base_match_the_same_queue_items() {
        let rules_of = |key: &str| {
            let text = format!(
                "[[queue.hold_merge]]\n{key} = \"release/*\"\nreason = \"QA\"\n\n\
                 [[queue.finish_on_approve]]\nsource_type = \"jira\"\n{key} = \"hotfix/?\"\n\
                 reason = \"QA\"\n"
            );
            parse_pipeline_toml(&text, "t").unwrap().queue.unwrap()
        };
        let (old, new) = (rules_of("base"), rules_of("base_branch"));
        assert_eq!(old, new);
        assert!(new.hold_merge[0].matches("github", "release/2.9"));
        assert!(!new.hold_merge[0].matches("github", "main"));
        assert!(new.finish_on_approve[0].matches("jira", "hotfix/1"));
        let msg = err_of("[[queue.hold_merge]]\nbase_branch = \" \"\nreason = \"QA\"\n");
        assert!(msg.contains("`base_branch`"), "{msg}");
    }

    #[test]
    fn an_old_and_a_new_setting_name_together_are_refused_naming_both() {
        for (text, old, new) in [
            (
                "[ci]\npr_checks = false\nruns_on_prs = false\n",
                "`[ci] pr_checks`",
                "`[ci] runs_on_prs`",
            ),
            (
                "[resources]\nverify = \"s\"\n[step_pools]\nverify = \"s\"\n",
                "`[resources]`",
                "`[step_pools]`",
            ),
            (
                "[[queue.hold_merge]]\nbase = \"main\"\nbase_branch = \"main\"\nreason = \"QA\"\n",
                "`base`",
                "`base_branch`",
            ),
            (
                "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"QA\"\n\n[[queue.hold_merge]]\n\
                 base = \"x\"\nbase_branch = \"main\"\nreason = \"QA\"\n",
                "rule 2",
                "`base_branch`",
            ),
            (
                "[[queue.finish_on_approve]]\nbase = \"main\"\nbase_branch = \"main\"\n\
                 reason = \"QA\"\n",
                "`[[queue.finish_on_approve]]`",
                "`base`",
            ),
        ] {
            let msg = err_of(text);
            assert!(msg.contains("pipeline.toml"), "{text}: {msg}");
            assert!(msg.contains(old), "{text}: {msg}");
            assert!(msg.contains(new), "{text}: {msg}");
            assert!(!msg.contains("duplicate"), "{text}: {msg}");
        }
    }

    #[test]
    fn versions_compare_numerically() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("0.25.10", "0.25.9"), Greater);
        assert_eq!(compare_versions("0.25.1", "0.25.1"), Equal);
        assert_eq!(compare_versions("0.9.0", "0.25.0"), Less);
    }

    #[test]
    fn read_pin_at_ref_reports_a_pin_no_pin_file_and_a_missing_ref() {
        use crate::test_helpers::{git_fixture, write_fixture};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_fixture(root, &["init", "-q", "-b", "main"]);
        git_fixture(root, &["config", "user.name", "t"]);
        git_fixture(root, &["config", "user.email", "t@example.com"]);
        git_fixture(root, &["config", "commit.gpgsign", "false"]);
        write_fixture(root, "README.md", "x\n");
        git_fixture(root, &["add", "-A"]);
        git_fixture(root, &["commit", "-q", "-m", "no pin"]);
        git_fixture(root, &["branch", "nopin"]);
        write_fixture(root, ".conductor/pipeline.toml", "base = \"0.25.1\"\n");
        git_fixture(root, &["add", "-A"]);
        git_fixture(root, &["commit", "-q", "-m", "pin"]);

        assert_eq!(
            read_pin_at_ref(root, "HEAD").unwrap().as_deref(),
            Some("0.25.1")
        );
        assert_eq!(read_pin_at_ref(root, "nopin").unwrap(), None);
        assert!(read_pin_at_ref(root, "no-such-ref").is_err());
    }
}
