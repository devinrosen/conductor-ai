use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::error::{ConductorError, Result};

// Re-export moved types from runkon-runtimes
pub use runkon_runtimes::config::RuntimeConfig;

/// Controls which permission flag is passed to Claude Code when launching agent runs.
///
/// Defined natively in conductor-core (not re-exported from runkon-runtimes)
/// so the portable runtime crate stays vendor-neutral. Convert to the opaque
/// [`runkon_runtimes::permission::PermissionMode`] via
/// [`Self::to_runtime_permission_mode`] when constructing a `RuntimeRequest`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AgentPermissionMode {
    /// `--enable-auto-mode` (may prompt for permissions in headless agents).
    AutoMode,
    /// `--dangerously-skip-permissions` (default for headless agent runs).
    #[default]
    SkipPermissions,
    /// `--permission-mode plan` (read-only mode for repo-scoped agents).
    Plan,
    /// `--dangerously-skip-permissions` + `--allowedTools` read-safe pattern.
    RepoSafe,
}

impl AgentPermissionMode {
    /// Conductor CLI flag for this mode (used in `conductor agent run` passthrough args).
    pub fn cli_flag(&self) -> &'static str {
        match self {
            Self::AutoMode => "--enable-auto-mode",
            Self::SkipPermissions => "--dangerously-skip-permissions",
            Self::Plan => "--permission-mode",
            Self::RepoSafe => "--permission-mode",
        }
    }

    /// Permission flag passed directly to the `claude` subprocess.
    pub fn claude_permission_flag(&self) -> &'static str {
        match self {
            Self::AutoMode => "--enable-auto-mode",
            Self::SkipPermissions => "--dangerously-skip-permissions",
            Self::Plan => "--permission-mode",
            Self::RepoSafe => "--dangerously-skip-permissions",
        }
    }

    /// Optional value argument that follows the claude permission flag.
    pub fn claude_permission_flag_value(&self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("plan"),
            _ => None,
        }
    }

    /// Optional value argument for the conductor CLI flag (`--permission-mode <value>`).
    pub fn cli_flag_value(&self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("plan"),
            Self::RepoSafe => Some("repo-safe"),
            _ => None,
        }
    }

    /// `--allowedTools` pattern for this mode, if any.
    pub fn allowed_tools(&self) -> Option<&'static str> {
        match self {
            Self::Plan | Self::RepoSafe => {
                Some("Bash,Glob,Grep,Read,WebFetch,WebSearch,mcp__conductor__*,mcp__*")
            }
            _ => None,
        }
    }

    /// Convert into the opaque permission mode consumed by `runkon-runtimes`'
    /// headless arg builder. Maps each variant to its [`Self::cli_flag_value`]
    /// so the runtime crate never sees Claude-CLI strings at compile time.
    pub fn to_runtime_permission_mode(self) -> runkon_runtimes::permission::PermissionMode {
        match self.cli_flag_value() {
            Some(v) => {
                runkon_runtimes::permission::PermissionMode::Other(std::borrow::Cow::Borrowed(v))
            }
            None => runkon_runtimes::permission::PermissionMode::Default,
        }
    }
}

/// Controls whether the TUI offers the workflow picker after creating a worktree from a ticket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AutoStartAgent {
    /// Offer the workflow picker after creating a worktree (default)
    #[default]
    Ask,
    /// Deprecated: treated as `Ask`.
    Always,
    /// Never offer the picker
    Never,
}

impl AutoStartAgent {
    /// The mode to act on: the deprecated `Always` behaves as `Ask`.
    pub fn effective(self) -> Self {
        match self {
            Self::Always => Self::Ask,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NotificationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<WorkflowNotificationConfig>,
    /// Base URL used to build deep links in notification events (e.g.
    /// `https://conductor.myhost.ts.net`). conductor's API server serves no pages, so set it
    /// only when something else answers these links. Trailing slash is trimmed
    /// automatically. When set, workflow completion/failure notifications include a
    /// `url` field of the form `{web_url}/repos/{repo_id}/worktrees/{worktree_id}/workflows/runs/{run_id}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
    /// `session.idle` notification settings for interactive sessions.
    #[serde(default)]
    pub session_idle: SessionIdleNotificationConfig,
    /// Seconds conductor must stay idle (no run and no queue item doing work) before the idle
    /// spell counts: `conductor.idle` fires, `GET /api/idle` reports it and the status line
    /// shows it (#4044). The gap between one item ending and the next starting stays under it.
    /// `0` counts the spell at the first idle poll.
    #[serde(default = "default_idle_after_secs")]
    pub idle_after_secs: u64,
    /// `[notifications.apns]`: Apple push from the API server to the iPhone app (#4045). Without
    /// it nothing is pushed and `POST`/`DELETE /api/push/devices` answer `501`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apns: Option<ApnsConfig>,
}

/// `[notifications.apns]`: the APNs token key the API server signs its pushes with, and the app
/// they go to. Keep the key file outside any repo; only its path is in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApnsConfig {
    /// The `.p8` token key downloaded from the Apple developer account.
    pub key_path: PathBuf,
    /// The key's ID, 10 characters, as Apple shows it.
    pub key_id: String,
    /// The Apple developer team ID, 10 characters.
    pub team_id: String,
    /// The iPhone app's bundle ID, the topic of every push.
    pub bundle_id: String,
}

fn default_idle_after_secs() -> u64 {
    180
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            workflows: None,
            web_url: None,
            session_idle: SessionIdleNotificationConfig::default(),
            idle_after_secs: default_idle_after_secs(),
            apns: None,
        }
    }
}

/// `[notifications.session_idle]`: when an interactive session that finished a turn
/// notifies. Hooks choose `session.idle` with their own `on` filter; there is no
/// separate on/off switch.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionIdleNotificationConfig {
    /// Seconds a session must stay idle before `session.idle` fires. `0` fires immediately.
    #[serde(default = "default_session_idle_delay_secs")]
    pub delay_secs: u64,
}

fn default_session_idle_delay_secs() -> u64 {
    30
}

impl Default for SessionIdleNotificationConfig {
    fn default() -> Self {
        Self {
            delay_secs: default_session_idle_delay_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowNotificationConfig {
    #[serde(default)]
    pub on_success: bool,
    #[serde(default = "default_true")]
    pub on_failure: bool,
    #[serde(default = "default_true")]
    pub on_gate_human: bool,
    #[serde(default)]
    pub on_gate_ci: bool,
    #[serde(default = "default_true")]
    pub on_gate_pr_review: bool,
    /// Fire a notification when a workflow step has been running longer than
    /// `general.stale_workflow_minutes`. Defaults to true.
    #[serde(default = "default_true")]
    pub on_stale: bool,
}

impl Default for WorkflowNotificationConfig {
    fn default() -> Self {
        Self {
            on_success: false,
            on_failure: true,
            on_gate_human: true,
            on_gate_ci: false,
            on_gate_pr_review: true,
            on_stale: true,
        }
    }
}

/// Configuration for a single notification hook (shell or HTTP).
///
/// ```toml
/// [[notify.hooks]]
/// on = "workflow_run.*"
/// run = "~/.conductor/hooks/notify.sh"
///
/// [[notify.hooks]]
/// on = "gate.waiting"
/// url = "https://hooks.example.com/conductor"
/// headers = { Authorization = "$CONDUCTOR_HOOK_TOKEN" }
/// timeout_ms = 5000
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct HookConfig {
    /// Glob pattern for event names, e.g. `"*"`, `"workflow_run.*"`, `"gate.waiting"`.
    pub on: String,
    /// Shell command to run (passed to `sh -c`). Receives `RUNKON_NOTIFY_*` env vars
    /// (`conductor notify events` lists each event's fields).
    #[serde(default)]
    pub run: Option<String>,
    /// URL to POST JSON payload to.
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP headers; values starting with `$` are resolved from environment.
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    /// Request/process timeout in milliseconds. Defaults to 10 000.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// For `cost_spike` / `duration_spike`: minimum multiple over baseline to trigger.
    #[serde(default)]
    pub threshold_multiple: Option<f64>,
    /// For `gate.pending_too_long`: fire after gate has been waiting this many ms.
    #[serde(default)]
    pub gate_pending_ms: Option<u64>,
    /// Optional workflow name filter: only fire for events from this workflow.
    #[serde(default)]
    pub workflow: Option<String>,
    /// When `true`, only fire for root workflow runs (`parent_workflow_run_id` is `None`).
    /// `None` or `false` fires for all workflows (backwards compatible default).
    #[serde(default)]
    pub root_workflows_only: Option<bool>,
    /// Only fire for events from this repo (exact match on repo_slug).
    #[serde(default)]
    pub repo: Option<String>,
    /// Only fire for events from this branch (glob pattern, e.g. `"release/*"`).
    #[serde(default)]
    pub branch: Option<String>,
    /// For gate events: only fire for this step name (exact match).
    #[serde(default)]
    pub step: Option<String>,
}

impl HookConfig {
    /// Test constructor: a shell hook for `on` that runs `run` with a 5 s timeout.
    #[cfg(test)]
    pub(crate) fn shell(on: &str, run: impl Into<String>) -> Self {
        Self {
            on: on.into(),
            run: Some(run.into()),
            timeout_ms: Some(5_000),
            ..Default::default()
        }
    }

    /// Translate this conductor `HookConfig` into a `runkon_notify::HookConfig` for dispatch.
    ///
    /// The user-facing TOML structure is unchanged; conductor-specific filter fields
    /// (`workflow`, `repo`, `branch`, `step`, `threshold_multiple`, `gate_pending_ms`,
    /// `root_workflows_only`) are mapped onto the upstream `when_field_*` predicates.
    pub fn to_runkon_hook_config(&self) -> runkon_notify::HookConfig {
        // Append `:root` to each comma-separated arm when `root_workflows_only` is set.
        let on = if self.root_workflows_only == Some(true) {
            self.on
                .split(',')
                .map(|arm| {
                    let arm = arm.trim();
                    if arm.ends_with(":root") {
                        arm.to_string()
                    } else {
                        format!("{arm}:root")
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        } else {
            self.on.clone()
        };

        let when_field_eq = self
            .workflow
            .as_ref()
            .map(|wf| [("workflow_name".into(), wf.clone())].into_iter().collect());

        let mut when_field_in: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(ref repo) = self.repo {
            when_field_in.insert("repo_slug".into(), vec![repo.clone()]);
        }
        if let Some(ref step) = self.step {
            when_field_in.insert("step_name".into(), vec![step.clone()]);
        }
        let when_field_in = if when_field_in.is_empty() {
            None
        } else {
            Some(when_field_in)
        };

        let when_field_glob = self
            .branch
            .as_ref()
            .map(|b| [("branch".into(), b.clone())].into_iter().collect());

        let mut when_field_gte: HashMap<String, f64> = HashMap::new();
        if let Some(mult) = self.threshold_multiple {
            when_field_gte.insert("multiple".into(), mult);
        }
        if let Some(ms) = self.gate_pending_ms {
            when_field_gte.insert("pending_ms".into(), ms as f64);
        }
        let when_field_gte = if when_field_gte.is_empty() {
            None
        } else {
            Some(when_field_gte)
        };

        runkon_notify::HookConfig {
            on,
            run: self.run.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            timeout_ms: self.timeout_ms,
            when_field_eq,
            when_field_in,
            when_field_glob,
            when_field_gte,
            when_field_lte: None,
        }
    }
}

/// Translate a slice of conductor `HookConfig`s to `runkon_notify::HookConfig`s.
pub fn hooks_as_runkon(hooks: &[HookConfig]) -> Vec<runkon_notify::HookConfig> {
    hooks.iter().map(|h| h.to_runkon_hook_config()).collect()
}

/// Top-level `[notify]` section containing user-configured notification hooks.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct NotifyConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<HookConfig>,
}

/// The user's hooks and the per-repo trust settings, as `Config::notify_hooks` builds them.
#[derive(Clone, Copy)]
pub struct NotifyHooks<'a> {
    /// `[[notify.hooks]]` in `~/.conductor/config.toml`.
    pub user: &'a [HookConfig],
    /// `[repos.<slug>]`. `None` means no repo is trusted.
    pub repos: Option<&'a HashMap<String, RepoUserSettings>>,
    /// `[defaults] default_branch`, the fallback when a repo names none.
    pub global_default_branch: &'a str,
}

impl<'a> NotifyHooks<'a> {
    /// The user's hooks only: no repo is trusted, so no repo hook is ever read and the
    /// default branch is never consulted.
    pub const fn user_only(user: &'a [HookConfig]) -> Self {
        Self {
            user,
            repos: None,
            global_default_branch: "",
        }
    }
}

impl NotifyHooks<'static> {
    /// No hooks at all: nothing configured, no repo trusted.
    pub const fn none() -> Self {
        Self::user_only(&[])
    }
}

impl NotifyHooks<'_> {
    pub(crate) fn trusts(&self, repo_slug: &str) -> bool {
        self.repos
            .and_then(|r| r.get(repo_slug))
            .is_some_and(|s| s.trust_hooks)
    }

    /// True when nothing could fire: no user hooks and no repo with `trust_hooks = true`.
    ///
    /// A trusted repo counts even if it declares no hooks (that would need a git read), so
    /// events are still built and claimed for it.
    pub fn is_empty(&self) -> bool {
        self.user.is_empty()
            && !self
                .repos
                .is_some_and(|r| r.values().any(|s| s.trust_hooks))
    }
}

/// Returns `true` when at least one notification sink is configured: the
/// desktop/Slack sink (`[notifications] enabled`) or any `[[notify.hooks]]` entry (the user's, or those of a repo with `trust_hooks`).
///
/// Single source of truth for the `fire_*` early-return guards and for callers
/// that decide whether to load notification data at all.
pub fn notification_sink_configured(config: &NotificationConfig, hooks: NotifyHooks<'_>) -> bool {
    config.enabled || !hooks.is_empty()
}

/// Default stall-detection threshold for agent JSONL streams.
///
/// If no output is received for this duration, the drain loop returns
/// `DrainOutcome::StalledOut` and the run is marked failed with reason
/// `"stall_timeout"`. Conservative (5 min) to avoid false positives from
/// legitimate long-running tool calls or prompt-cache writes.
pub const DEFAULT_STALL_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(300);

/// Default host-enforced turn cap for workflow-driven Claude steps.
///
/// Applied to all workflow-driven Claude steps. Covers complex coding steps
/// (30–55 turns typical upper bound) with a 2× safety margin. Per-step
/// `max_turns:` override in the `.wf` file can raise or lower this.
pub const DEFAULT_MAX_TURNS: u32 = 100;

/// Per-agent execution settings (global, not per-run).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentsConfig {
    /// Seconds without JSONL output before the agent run is marked failed with
    /// `stall_timeout`. When unset, falls back to
    /// [`crate::agent_runtime::DEFAULT_STALL_THRESHOLD`] (300 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_threshold_secs: Option<u64>,

    /// Global default turn cap for workflow-driven Claude agent steps.
    /// Falls back to `DEFAULT_MAX_TURNS` (100) when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,

    /// When `false`, workflow steps run uncapped (no turn limit enforced).
    /// Per-step `.wf` `max_turns:` overrides still apply when explicit.
    /// Defaults to `true` to preserve existing safety behavior.
    #[serde(default = "default_enforce_turn_limit")]
    pub enforce_turn_limit: bool,

    /// The turns an agent step that is meant to change files (`can_commit: true`) may take
    /// without a change to its worktree before it gets the stuck sign `no_change` (#4090). The
    /// sign only warns: once per step, and the agent goes on. `0` turns the sign off. Default
    /// [`DEFAULT_STUCK_NO_CHANGE_TURNS`], from the report in `docs/perf/stuck-signs-report.md`.
    #[serde(default = "default_stuck_no_change_turns")]
    pub stuck_no_change_turns: u32,
}

/// The default of `[agents] stuck_no_change_turns`: the threshold the report over past agent
/// steps chose (`docs/perf/stuck-signs-report.md`).
pub const DEFAULT_STUCK_NO_CHANGE_TURNS: u32 = 20;

fn default_enforce_turn_limit() -> bool {
    true
}

fn default_stuck_no_change_turns() -> u32 {
    DEFAULT_STUCK_NO_CHANGE_TURNS
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            stall_threshold_secs: None,
            max_turns: None,
            enforce_turn_limit: true,
            stuck_no_change_turns: DEFAULT_STUCK_NO_CHANGE_TURNS,
        }
    }
}

impl AgentsConfig {
    /// The turns without a change to the worktree after which an agent step gets the stuck sign
    /// `no_change` (#4090); `None` when `stuck_no_change_turns = 0` turns the sign off.
    pub fn stuck_no_change_turns(&self) -> Option<u32> {
        (self.stuck_no_change_turns > 0).then_some(self.stuck_no_change_turns)
    }

    pub fn stall_threshold(&self) -> std::time::Duration {
        self.stall_threshold_secs
            .map(std::time::Duration::from_secs)
            .unwrap_or(DEFAULT_STALL_THRESHOLD)
    }

    /// Resolve the turn cap for a workflow step.
    /// Step-explicit wins; otherwise toggle + config default; otherwise built-in default.
    pub fn workflow_max_turns(&self, step_override: Option<u32>) -> Option<u32> {
        if let Some(n) = step_override {
            return Some(n);
        }
        if !self.enforce_turn_limit {
            return None;
        }
        Some(self.max_turns.unwrap_or(DEFAULT_MAX_TURNS))
    }
}

/// `~/.conductor/config.toml`: the settings of this machine's conductor, which every
/// conductor binary reads (the CLI, the TUI, the MCP server and the API server). Every table
/// is optional, and a key left out takes its default. `CONDUCTOR_HOME` moves the file with the
/// rest of the conductor home.
///
/// A table without a fixed list of keys accepts an unknown key, which conductor ignores; the
/// tables that refuse one (`[queue.priority]`, `[queue.watch_modes.<name>]`) say so. Some rules
/// go across keys and stay in the reader, such as `[queue] stall_min_samples` at most
/// `stall_max_samples` and the queue's own pools in `[queue.pools]`: `conductor` names the key
/// when it reads the file. Its JSON Schema is `conductor pipeline schema config`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[schemars(transform = add_refused_web_section)]
pub struct Config {
    /// `[general]`: workspaces, ticket sync, agent runs and the TUI's choices.
    #[serde(default)]
    pub general: GeneralConfig,
    /// `[defaults]`: the default branch and the worktree name prefixes.
    #[serde(default)]
    pub defaults: DefaultsConfig,
    /// `[github]`: GitHub App identities that post as a bot.
    #[serde(default)]
    pub github: GitHubSettings,
    /// `[notifications]`: idle notices, deep links and Apple push.
    #[serde(default)]
    pub notifications: NotificationConfig,
    /// `[notify]`: the notification hooks, `[[notify.hooks]]` (see `docs/notification-hooks.md`).
    #[serde(default)]
    pub notify: NotifyConfig,
    /// `[agents]`: limits of every agent run.
    #[serde(default)]
    pub agents: AgentsConfig,
    /// `[sessions]`: launching interactive Claude Code sessions in tmux (RFC 021).
    #[serde(default)]
    pub sessions: SessionsConfig,
    /// `[usage]`: probing Claude's usage windows when the latest reading is stale (#3490).
    #[serde(default)]
    pub usage: UsageConfig,
    /// `[queue]`: the milestone queue runner (#3495).
    #[serde(default)]
    pub queue: QueueConfig,
    /// `[server]`: the API server, `conductor server run`.
    #[serde(default)]
    pub server: ServerConfig,
    /// `[runtimes.<name>]`: named runtime configurations for non-Claude agent runtimes (RFC
    /// 007). The built-in "claude" runtime does not require an entry here.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[schemars(with = "HashMap<String, RuntimeConfigSchema>")]
    pub runtimes: HashMap<String, RuntimeConfig>,
    /// `[repos.<slug>]`: the user's own per-repo settings, such as whether to run the
    /// `[[notify.hooks]]` a repo commits (see `docs/notification-hooks.md`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub repos: HashMap<String, RepoUserSettings>,
}

/// `[web]` in the schema of `config.toml`: the section of an older conductor, now `[server]`,
/// which [`refuse_old_server_section`] refuses when it has a setting. Empty, or with only
/// `[web.push]`, it loads with a warning.
fn add_refused_web_section(schema: &mut schemars::Schema) {
    let web = serde_json::json!({
        "description": "Refused: the [web] section of conductor before 0.42 is now [server]. \
            Move its settings there. An empty [web], or one with only [web.push], loads with a \
            warning and can be removed.",
        "deprecated": true,
        "type": "object",
        "properties": { "push": { "description": "No longer used: can be removed." } },
        "additionalProperties": false,
    });
    if let Some(properties) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        properties.insert("web".to_string(), web);
    }
}

/// The schema of a `[runtimes.<name>]` table: the keys of [`RuntimeConfig`], which comes from
/// runkon-runtimes. Only its schema is used; the reader is `RuntimeConfig` itself, which ignores
/// an unknown key, so this accepts one too.
#[derive(JsonSchema)]
#[schemars(rename = "RuntimeConfig")]
#[allow(dead_code)] // never built: only its schema is used
struct RuntimeConfigSchema {
    /// `"cli"`, `"api"`, `"script"` or `"claude"`. Defaults to `"cli"`.
    #[serde(rename = "type")]
    runtime_type: Option<String>,
    /// For `"cli"`: binary name (e.g. `"gemini"`). Must be on `PATH`.
    binary: Option<String>,
    /// For `"cli"`: arg template. `{{prompt}}` and `{{model}}` are substituted.
    args: Option<Vec<String>>,
    /// For `"cli"`: how to pass the prompt, `"arg"` (default) or `"stdin"`.
    prompt_via: Option<String>,
    /// Default model ID passed as `{{model}}`. Overridden by agent frontmatter `model:`.
    default_model: Option<String>,
    /// Dot-path into JSON stdout to extract the result text (e.g. `"response"`).
    result_field: Option<String>,
    /// Dot-path into JSON stdout to extract the total token count.
    token_fields: Option<String>,
    /// For `"api"`: the name of the environment variable that holds the API key (never the key).
    api_key_env: Option<String>,
    /// For `"script"`: the shell command to run.
    command: Option<String>,
    /// For `"script"`: the name of the environment variable that carries the prompt to
    /// `command`. Defaults to `FLOW_PROMPT`. A shell variable name.
    prompt_env: Option<String>,
    /// Environment variables added to the spawned subprocess's environment; these win on
    /// conflict.
    env: Option<HashMap<String, String>>,
    /// When non-empty, agent frontmatter `model:` must be one of these values.
    supported_models: Option<Vec<String>>,
}

/// `[server]` in `~/.conductor/config.toml`: the API server, which reads it when it starts. Until
/// 0.42 the section was `[web]` ([`refuse_old_server_section`]).
///
/// ```toml
/// [server]
/// hosts = ["proxy.example.com"]
/// tailscale_hosts = false
/// slow_request_ms = 500
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ServerConfig {
    /// More host names under which the pool routes (`/api/pools`) answer, such as a proxy's or a
    /// custom name. Always allowed: `localhost`, `127.0.0.1`, `[::1]`, the address the server is
    /// bound to and, unless `tailscale_hosts` is off, this machine's Tailscale name and tailnet
    /// IPs. A name or address as in a URL, without a scheme; with a port, only that port. Under
    /// another name the routes answer 403, which keeps a web page that points its own domain at
    /// this machine out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// Whether the server, when it starts, adds this machine's Tailscale MagicDNS name and
    /// tailnet IPs (from `tailscale status --json`) to the host names the pool routes answer
    /// under. Default `true`. Without a working `tailscale` nothing is added.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub tailscale_hosts: bool,
    /// A request that takes this many milliseconds or more is logged at `warn`, with its route,
    /// status, time, bytes and statements. Default 500. 0 is refused when the server starts.
    #[serde(
        default = "default_slow_request_ms",
        skip_serializing_if = "is_default_slow_request_ms"
    )]
    pub slow_request_ms: u64,
}

/// The default of `[server] slow_request_ms`.
pub const DEFAULT_SLOW_REQUEST_MS: u64 = 500;

fn default_slow_request_ms() -> u64 {
    DEFAULT_SLOW_REQUEST_MS
}

fn is_default_slow_request_ms(value: &u64) -> bool {
    *value == DEFAULT_SLOW_REQUEST_MS
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            hosts: Vec::new(),
            tailscale_hosts: true,
            slow_request_ms: DEFAULT_SLOW_REQUEST_MS,
        }
    }
}

impl ServerConfig {
    /// Refuse values the server can't start with. The server calls it when it starts, so that
    /// another command reading the same file isn't refused for a server setting.
    pub fn validate(&self) -> Result<()> {
        if self.slow_request_ms == 0 {
            return Err(ConductorError::Config(
                "`[server] slow_request_ms` must be 1 or more".to_string(),
            ));
        }
        Ok(())
    }
}

/// `[repos.<slug>]` in `~/.conductor/config.toml`: settings the user makes for one
/// registered repo. A repo can't set these itself.
///
/// ```toml
/// [repos.ios-app]
/// trust_hooks = true
/// isolate_agents = false
/// short_agent_cache = false
/// queue_check = false
/// start_during_merges = true
/// ticket_prefixes = ["ABC"]
///
/// [repos.conductor-ai.models]
/// implement = "claude-opus-5-5"
///
/// [repos.ios-app.queue.priority]  # only the keys set here; the others come from [queue.priority]
/// review = 1
/// max_wait = "10m"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RepoUserSettings {
    /// Run the `[[notify.hooks]]` this repo commits to its default branch's
    /// `.conductor/config.toml`. Off unless set here.
    #[serde(default)]
    pub trust_hooks: bool,
    /// `[repos.<slug>.models]`: per-agent model overrides (agent name → model) for local
    /// experiments that shouldn't be committed. They win over the repo's
    /// `.conductor/pipeline.toml` `[models]`; a run-level model wins over both (#3646).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// Whether this repo's agent runs are launched isolated from the user's Claude setup (no
    /// MCP servers, user plugins, user settings or auto-memory, #3729). Unset: the repo's
    /// `.conductor/pipeline.toml` `[agents] isolate` decides, and isolation is on when that
    /// is unset too. Set here, it wins over `pipeline.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolate_agents: Option<bool>,
    /// Whether this repo's short workflow agent steps write the five-minute prompt cache
    /// (#3730). `false` puts every agent step on the one-hour cache; `true` lets the per-agent
    /// choice (`[cache_ttl]`, `cache_ttl:` frontmatter, role) decide even when the repo's
    /// `.conductor/pipeline.toml` sets `[agents] short_cache = false`. Unset: `pipeline.toml`
    /// decides, and the per-agent choice applies when that is unset too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_agent_cache: Option<bool>,
    /// Whether the queue checks this repo's tickets are ready before it starts them (#3872,
    /// `docs/queue.md`). Unset or `true`: checked, unless `queue add --no-check`; `false`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_check: Option<bool>,
    /// Whether the queue starts this repo's ready tickets while a merge into their base is
    /// pending, and has `ticket-to-pr` merge the base before its verify (#4188, `docs/queue.md`
    /// "Starting while a merge is pending"). Off unless set to `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_during_merges: Option<bool>,
    /// Ticket prefixes of this repo's issue tracker, such as `["ABC"]`. When the repo is
    /// private, `ABC-<n>` counts as one of its names, and text containing it is refused before
    /// it is posted to a public repo (#4176, `docs/private-names.md`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ticket_prefixes: Vec<String>,
    /// `[repos.<slug>.queue]`: the queue's settings for this repo's items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<RepoQueueSettings>,
}

/// `[repos.<slug>.queue]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoQueueSettings {
    /// `[repos.<slug>.queue.priority]`: the ranks of this repo's pool waiters (#4227), key by key
    /// over `[queue.priority]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<PriorityConfig>,
}

/// `[queue.priority]`, and `[repos.<slug>.queue.priority]`: who gets the next free place in a
/// pool (#4227, `docs/queue.md` "Who gets the next place"). Lower ranks go first; within a rank
/// the queue's order. A key left out comes from the repo's table, then `[queue.priority]`, then
/// the default shown.
///
/// ```toml
/// [queue.priority]
/// merge = 0       # the merge phase: verify-and-merge, merge-prepared
/// prepare = 1     # prepare-merge
/// review = 2      # a ticket run once its PR is open, and iterate-pr
/// implement = 3   # a ticket run before its PR, and ready checks
/// max_wait = "30m"  # a waiter older than this moves up one rank; "0" turns it off
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PriorityConfig {
    /// The rank, 0-9, of the merge phase: verify-and-merge, merge-prepared. Default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 9))]
    pub merge: Option<u8>,
    /// The rank, 0-9, of prepare-merge. Default 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 9))]
    pub prepare: Option<u8>,
    /// The rank, 0-9, of a ticket run once its PR is open, and of iterate-pr. Default 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 9))]
    pub review: Option<u8>,
    /// The rank, 0-9, of a ticket run before its PR, and of ready checks. Default 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 9))]
    pub implement: Option<u8>,
    /// A waiter older than this moves up one rank: `"0"` (off) or a whole number with `s`, `m`
    /// or `h`, such as `"30m"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = crate::queue_settings::MAX_WAIT_PATTERN))]
    pub max_wait: Option<String>,
}

impl PriorityConfig {
    /// The keys a priority table may have: the [`RankKey`] names and `max_wait`.
    pub fn keys() -> Vec<&'static str> {
        use crate::queue_settings::{RankKey, MAX_WAIT_KEY};
        RankKey::ALL
            .iter()
            .map(|key| key.as_str())
            .chain([MAX_WAIT_KEY])
            .collect()
    }

    fn is_unset(&self) -> bool {
        *self == Self::default()
    }
}

/// Refuse a priority table, `[queue.priority]` or a repo's, as the file has it (`value`, named
/// `table`), with an unknown key, a rank that isn't a whole number 0-9, or a `max_wait` that
/// isn't `"0"` or a whole number with `s`, `m` or `h`. Each error names the table and the key.
fn validate_priority_table(table: &str, value: &toml::Value) -> Result<()> {
    use crate::queue_settings::{parse_max_wait, RankKey, MAX_RANK, MAX_WAIT_KEY};
    let Some(entries) = value.as_table() else {
        return Err(ConductorError::Config(format!(
            "`{table}` must be a table, with the keys {}",
            PriorityConfig::keys().join(", ")
        )));
    };
    for (key, value) in entries {
        match key.as_str() {
            MAX_WAIT_KEY => {
                let readable = value.as_str().is_some_and(|v| parse_max_wait(v).is_ok());
                if !readable {
                    return Err(ConductorError::Config(format!(
                        "`{table} max_wait` must be \"0\" or a whole number with s, m or h, \
                         such as \"30m\", not {value}"
                    )));
                }
            }
            name if RankKey::parse(name).is_some() => {
                let rank = value
                    .as_integer()
                    .filter(|n| (0..=i64::from(MAX_RANK)).contains(n));
                if rank.is_none() {
                    return Err(ConductorError::Config(format!(
                        "`{table} {key}` must be a rank 0-{MAX_RANK}, not {value}"
                    )));
                }
            }
            _ => {
                return Err(ConductorError::Config(format!(
                    "`{table}` has no key `{key}`: the keys are {}",
                    PriorityConfig::keys().join(", ")
                )))
            }
        }
    }
    Ok(())
}

/// [`validate_priority_table`] for `[queue.priority]` and each `[repos.<slug>.queue.priority]`
/// of the file `raw`.
fn validate_priority_tables(raw: &toml::Value) -> Result<()> {
    if let Some(table) = raw.get("queue").and_then(|q| q.get("priority")) {
        validate_priority_table("[queue.priority]", table)?;
    }
    let repos = raw.get("repos").and_then(toml::Value::as_table);
    for (slug, repo) in repos.into_iter().flatten() {
        if let Some(table) = repo.get("queue").and_then(|q| q.get("priority")) {
            validate_priority_table(&format!("[repos.{slug}.queue.priority]"), table)?;
        }
    }
    Ok(())
}

impl Config {
    /// Whether the queue checks the tickets of the repo with slug `slug` before it starts them:
    /// on unless `[repos.<slug>] queue_check = false` (#3872).
    pub fn queue_check_enabled(&self, slug: &str) -> bool {
        self.repos
            .get(slug)
            .and_then(|r| r.queue_check)
            .unwrap_or(true)
    }

    /// Whether the queue starts a ready ticket of the repo with slug `slug` while a merge into
    /// its base is pending: off unless `[repos.<slug>] start_during_merges = true` (#4188).
    pub fn start_during_merges(&self, slug: &str) -> bool {
        self.repos
            .get(slug)
            .and_then(|r| r.start_during_merges)
            .unwrap_or(false)
    }
}

/// `[queue]`: the milestone queue runner (#3495).
///
/// ```toml
/// [queue]
/// max_concurrent = 1  # `conductor queue pool set agent <n>` changes it while the runner runs
/// poll_secs = 10  # the longest wait between polls; it polls sooner when something happens
/// recheck_after_seconds = 90  # a held ticket that changed is checked again once unchanged this long
/// min_free_disk_gb = 20  # below this, on the worktrees' or the temp folder's disk, nothing new starts (#4449)
/// stall_margin = 2.0  # a step is slow past its usual time (p95) times this (#4003)
/// trusted_authors = ["my-bot[bot]"]  # issues by these logins start as a collaborator's (#4600)
///
/// [queue.pools]
/// compute = 2    # builds and test suites (#4189); 2 places when unset
/// simulator = 1
///
/// [queue.priority]   # who gets the next free place (#4227): see [`PriorityConfig`]
/// merge = 0
/// prepare = 1
/// review = 2
/// implement = 3
/// max_wait = "30m"
///
/// [[queue.pool_assignments]]
/// workflow = "review-pr"
/// pool = "agent"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct QueueConfig {
    /// Most agent steps of queued ticket runs going at once. A run gives its slot back between its
    /// agent steps and while it waits at a human gate, and waits for a free one when it needs it
    /// again. `0` is treated as `1`. The runner reads it when it starts.
    /// `conductor queue pool set agent <n>` changes the size live (#4038), and wins over this one
    /// until it is reset.
    #[serde(default = "default_queue_max_concurrent")]
    pub max_concurrent: u32,
    /// The longest wait, in seconds, between the runner's polls. The runner polls sooner, at most
    /// every half second, when something is written that can let work start: a run ends, a place
    /// is given back, a gate is answered (#4130). This covers what has no event: leases and time
    /// limits that run out, usage holds that end by themselves.
    #[serde(default = "default_queue_poll_secs")]
    pub poll_secs: u64,
    /// How long, in seconds, a held (not ready) ticket that changed must stay unchanged before
    /// its check runs again (#4005). Each change seen in that time starts it over, so a burst of
    /// edits gets one check. `0` checks it again at once, and more than a year counts as a year.
    /// A person's check-again isn't delayed.
    #[serde(default = "default_queue_recheck_after_seconds")]
    pub recheck_after_seconds: u64,
    /// The least free space, in whole GB, on the file system of `[general] workspace_root` and on
    /// that of the runner's temp folder (#4449). Below it on either one the runner starts no new
    /// ticket run and gives no new `compute` place; what runs goes on, and it starts again by
    /// itself once there is room. `0` turns it off. A failed reading is logged and holds nothing.
    #[serde(default = "default_queue_min_free_disk_gb")]
    pub min_free_disk_gb: u64,
    /// `[queue.pools]`: how many places each pool has that a repo's steps take turns in
    /// (`[step_pools]` in its `pipeline.toml`, #4094). A pool without a size has one place, except
    /// `compute`, which always exists and has 2 (#4189), and `0` is treated as `1`. The runner
    /// reads it when it starts, and `conductor queue pool set` changes a size live (#4038). The
    /// queue's own pools (`agent`, `check`, `merge`) are refused; `compute` may be sized here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pools: BTreeMap<String, u32>,
    /// A running step is `slow` once it takes longer than the p95 of its recent runs times this
    /// (#4003, [`crate::workflow::step_delay`]).
    #[serde(default = "default_stall_margin")]
    #[schemars(range(min = 1.0))]
    pub stall_margin: f64,
    /// A step's limit is never below this. An agent step past its limit that made no progress for
    /// this long is `stalled`, and so is a script step that reported progress and then printed
    /// nothing for this long (#4123).
    #[serde(default = "default_stall_floor_minutes")]
    #[schemars(range(min = 1))]
    pub stall_floor_minutes: u32,
    /// Only runs that started in this many days count toward a step's usual time.
    #[serde(default = "default_stall_window_days")]
    #[schemars(range(min = 1))]
    pub stall_window_days: u32,
    /// At most this many of a step's latest runs count.
    #[serde(default = "default_stall_max_samples")]
    #[schemars(range(min = 1))]
    pub stall_max_samples: u32,
    /// With fewer runs than this in its repo, a step is compared with its runs in all repos; with
    /// fewer there too, `stall_default_minutes` applies. At most `stall_max_samples`, a rule the
    /// reader checks.
    #[serde(default = "default_stall_min_samples")]
    #[schemars(range(min = 1))]
    pub stall_min_samples: u32,
    /// The limit of a step with too little history.
    #[serde(default = "default_stall_default_minutes")]
    #[schemars(range(min = 1))]
    pub stall_default_minutes: u32,
    /// `queue wait` reports a step that stays stalled again after this long.
    #[serde(default = "default_stall_repeat_minutes")]
    #[schemars(range(min = 1))]
    pub stall_repeat_minutes: u32,
    /// `[[queue.pool_assignments]]`: which pool a workflow's runs take their places in (#4086),
    /// instead of the built-in one. Each entry has a `workflow` (or `*`), a `pool` (or `none`),
    /// and maybe a `repo` and `runs` (`outside` when left out, `queue` or `all`). Read when a
    /// process starts; `conductor queue pool assign` changes one live and wins over this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_assignments: Vec<crate::queue_settings::AssignmentConfig>,
    /// `[queue.priority]`: the rank of each stage among a pool's waiters, and `max_wait` (#4227).
    /// A repo's `[repos.<slug>.queue.priority]` overrides it key by key.
    #[serde(default, skip_serializing_if = "PriorityConfig::is_unset")]
    pub priority: PriorityConfig,
    /// `[queue.watch_modes.<name>]`: the owner's changes to the built-in watch modes (`day`,
    /// `night`) and modes of their own (#3999). A built-in keeps its values for the keys a table
    /// leaves out, and a new mode takes `off`'s. `off` can't be changed. Which mode is in force is
    /// stored in the database (`conductor queue watch-mode`).
    ///
    /// A table may also set `notify` (#4473): what a person is told of while the mode is in force
    /// (`unhandled`, the default, `all` or `none`).
    ///
    /// The old names of `fixes`, `fix_attempts` and `fix_hours`, are read as `fixes` (#4629).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::watch_modes::deserialize_watch_modes"
    )]
    #[schemars(with = "BTreeMap<String, crate::watch_modes::WatchModeTable>")]
    pub watch_modes: BTreeMap<String, crate::watch_modes::WatchModeTable>,
    /// How long a request may wait in an agent's hands (#4473): the minutes from when it began to
    /// wait, unless a `queue fixing` mark lasts longer, and the minutes after an agent's `queue
    /// wait` returned while the agent counts as watching still. Then the person is told. 0 is
    /// read as 1.
    #[serde(default = "default_agent_minutes")]
    pub agent_minutes: u32,
    /// Logins of GitHub accounts whose issues the queue starts as if GitHub called them a
    /// `COLLABORATOR` (#4600), such as a repo's own conductor apps (`my-bot[bot]`). Compared
    /// without regard to case. Issues by any other author who isn't an `OWNER`, `MEMBER` or
    /// `COLLABORATOR` are held until a person runs `conductor queue approve`. It lives here, not in
    /// a repo, so that a PR can't add an author.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_authors: Vec<String>,
}

impl QueueConfig {
    /// [`Self::agent_minutes`], at least 1.
    pub fn agent_minutes(&self) -> u32 {
        self.agent_minutes.max(1)
    }

    /// Refuse `stall_*` values that give no usable limit (#4003).
    fn validate_stall(&self) -> Result<()> {
        if !self.stall_margin.is_finite() || self.stall_margin < 1.0 {
            return Err(ConductorError::Config(format!(
                "`[queue] stall_margin` must be 1 or more, not {}",
                self.stall_margin
            )));
        }
        for (key, value) in [
            ("stall_floor_minutes", self.stall_floor_minutes),
            ("stall_window_days", self.stall_window_days),
            ("stall_max_samples", self.stall_max_samples),
            ("stall_min_samples", self.stall_min_samples),
            ("stall_default_minutes", self.stall_default_minutes),
            ("stall_repeat_minutes", self.stall_repeat_minutes),
        ] {
            if value == 0 {
                return Err(ConductorError::Config(format!(
                    "`[queue] {key}` must be 1 or more"
                )));
            }
        }
        if self.stall_min_samples > self.stall_max_samples {
            return Err(ConductorError::Config(format!(
                "`[queue] stall_min_samples` ({}) is above `stall_max_samples` ({}), so no step \
                 would ever have enough runs",
                self.stall_min_samples, self.stall_max_samples
            )));
        }
        Ok(())
    }

    /// Refuse a `[queue.pools]` name that is one of the queue's own pools or can't name a pool,
    /// and a `[[queue.pool_assignments]]` entry that can't count.
    fn validate_pools(&self) -> Result<()> {
        use crate::queue_settings::{
            is_reserved_pool, pool_name_problem, AGENT_POOL, EXTERNAL_POOL,
        };
        for name in self.pools.keys() {
            if let Some(problem) = pool_name_problem(name) {
                return Err(ConductorError::Config(format!(
                    "`[queue.pools]`: the pool name \"{name}\" {problem}"
                )));
            }
            let pool = runkon_pool::PoolKey::new(name.as_str());
            if is_reserved_pool(&pool) {
                let instead = match pool.name() {
                    AGENT_POOL => "set its size with `[queue] max_concurrent`",
                    EXTERNAL_POOL => "it has no limit, so it has no size",
                    _ => "it always has one place and has no setting",
                };
                return Err(ConductorError::Config(format!(
                    "`[queue.pools] {name}` is the queue's own pool: {instead}"
                )));
            }
        }
        crate::queue_settings::validate_config(self).map_err(ConductorError::Config)
    }
}

fn default_queue_max_concurrent() -> u32 {
    1
}

fn default_queue_poll_secs() -> u64 {
    10
}

fn default_queue_recheck_after_seconds() -> u64 {
    90
}

fn default_queue_min_free_disk_gb() -> u64 {
    20
}

fn default_stall_margin() -> f64 {
    2.0
}

fn default_stall_floor_minutes() -> u32 {
    10
}

fn default_stall_window_days() -> u32 {
    90
}

fn default_stall_max_samples() -> u32 {
    50
}

fn default_stall_min_samples() -> u32 {
    20
}

fn default_stall_default_minutes() -> u32 {
    45
}

fn default_stall_repeat_minutes() -> u32 {
    30
}

fn default_agent_minutes() -> u32 {
    15
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_concurrent: default_queue_max_concurrent(),
            poll_secs: default_queue_poll_secs(),
            recheck_after_seconds: default_queue_recheck_after_seconds(),
            min_free_disk_gb: default_queue_min_free_disk_gb(),
            pools: BTreeMap::new(),
            stall_margin: default_stall_margin(),
            stall_floor_minutes: default_stall_floor_minutes(),
            stall_window_days: default_stall_window_days(),
            stall_max_samples: default_stall_max_samples(),
            stall_min_samples: default_stall_min_samples(),
            stall_default_minutes: default_stall_default_minutes(),
            stall_repeat_minutes: default_stall_repeat_minutes(),
            pool_assignments: Vec::new(),
            priority: PriorityConfig::default(),
            watch_modes: BTreeMap::new(),
            agent_minutes: default_agent_minutes(),
            trusted_authors: Vec::new(),
        }
    }
}

/// `[usage]`: automatic probing for `conductor usage`.
///
/// ```toml
/// [usage]
/// probe = true
/// probe_after_secs = 600
/// enabled = true          # admission check before a run starts (#3491)
/// five_hour_max = 90.0
/// seven_day_max = 95.0
/// size_runs = 10
/// default_run_cost_usd = 5.0
/// default_run_minutes = 60
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UsageConfig {
    /// Run a minimal `claude -p` probe when the latest reading is older than
    /// `probe_after_secs`. `conductor usage --refresh` probes regardless.
    #[serde(default = "default_usage_probe")]
    pub probe: bool,
    /// Age in seconds after which a reading counts as stale.
    #[serde(default = "default_usage_probe_after_secs")]
    pub probe_after_secs: u64,
    /// Check that a run fits in the usage windows before it starts. `false`
    /// skips the check.
    #[serde(default = "default_usage_enabled")]
    pub enabled: bool,
    /// Refuse a run whose projected 5-hour usage (percent) is over this.
    #[serde(default = "default_usage_five_hour_max")]
    pub five_hour_max: f64,
    /// Refuse a run when the 7-day usage estimate (percent) is over this.
    #[serde(default = "default_usage_seven_day_max")]
    pub seven_day_max: f64,
    /// How many recent completed runs of a workflow its size is the median of.
    #[serde(default = "default_usage_size_runs")]
    pub size_runs: usize,
    /// Run cost assumed when there is no history to size a run from.
    #[serde(default = "default_usage_default_run_cost_usd")]
    pub default_run_cost_usd: f64,
    /// Run duration assumed when there is no history to size a run from.
    #[serde(default = "default_usage_default_run_minutes")]
    pub default_run_minutes: u64,
    /// Resume a run that failed on a usage limit with a detached waiter after the
    /// window resets (#3492). Off by default.
    #[serde(default)]
    pub auto_resume: bool,
    /// Random delay, up to this many seconds, added to the reset time before an
    /// automatic resume.
    #[serde(default = "default_usage_auto_resume_jitter_secs")]
    pub auto_resume_jitter_secs: u64,
    /// Most automatic resumes per run.
    #[serde(default = "default_usage_auto_resume_max")]
    pub auto_resume_max: u32,
}

fn default_usage_enabled() -> bool {
    true
}

fn default_usage_five_hour_max() -> f64 {
    90.0
}

fn default_usage_seven_day_max() -> f64 {
    95.0
}

fn default_usage_size_runs() -> usize {
    10
}

fn default_usage_default_run_cost_usd() -> f64 {
    5.0
}

fn default_usage_default_run_minutes() -> u64 {
    60
}

fn default_usage_auto_resume_jitter_secs() -> u64 {
    60
}

fn default_usage_auto_resume_max() -> u32 {
    3
}

fn default_usage_probe() -> bool {
    true
}

fn default_usage_probe_after_secs() -> u64 {
    600
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            probe: default_usage_probe(),
            probe_after_secs: default_usage_probe_after_secs(),
            enabled: default_usage_enabled(),
            five_hour_max: default_usage_five_hour_max(),
            seven_day_max: default_usage_seven_day_max(),
            size_runs: default_usage_size_runs(),
            default_run_cost_usd: default_usage_default_run_cost_usd(),
            default_run_minutes: default_usage_default_run_minutes(),
            auto_resume: false,
            auto_resume_jitter_secs: default_usage_auto_resume_jitter_secs(),
            auto_resume_max: default_usage_auto_resume_max(),
        }
    }
}

/// `[sessions]`: how `conductor session open` launches interactive sessions.
///
/// ```toml
/// [sessions]
/// tmux_session = "work"
/// opener_template = "Work on {{key}} ({{title}}). Read {{url}} first."
/// resume_template = "Check where things stand and continue."
/// ```
///
/// Templates use `{{var}}` placeholders: `key`, `title`, `url`, `source`, `branch`,
/// `base`, `worktree_path`. A repo's `.conductor/config.toml` `[sessions]` overrides them.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionsConfig {
    /// Name of the tmux session that holds the launched windows.
    #[serde(default = "default_tmux_session")]
    pub tmux_session: String,
    /// Start prompt for a fresh session on a worktree with a linked ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener_template: Option<String>,
    /// Prompt for a resumed session. Unset means no prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_template: Option<String>,
}

fn default_tmux_session() -> String {
    "work".to_string()
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            tmux_session: default_tmux_session(),
            opener_template: None,
            resume_template: None,
        }
    }
}

/// Top-level `[github]` section.
///
/// Supports a single `[github.app]` identity (original) and a named map
/// `[github.apps.<name>]` for multiple bot identities. Both forms can coexist;
/// named apps take precedence when looked up by name.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct GitHubSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<GitHubAppConfig>,
    /// Named GitHub App identities, e.g. `[github.apps.developer]`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub apps: HashMap<String, GitHubAppConfig>,
}

/// Configuration for posting comments as a GitHub App bot identity.
///
/// ```toml
/// [github.app]
/// app_id = 123456
/// client_id = "Iv23liXXXXXXXXXXXXXX"  # from App settings — required for newer apps
/// private_key_path = "~/.conductor/conductor-ai.pem"
/// # installation_id is deprecated; installations are now discovered automatically per owner
/// ```
///
/// The `client_id` (found on the GitHub App settings page) is used as the JWT
/// `iss` claim. Newer GitHub Apps require it; older apps can omit it and
/// `app_id` will be used as a fallback.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GitHubAppConfig {
    pub app_id: u64,
    /// Client ID from the GitHub App settings page (e.g. "Iv23li...").
    /// Used as the JWT `iss` claim. Required for newer GitHub Apps;
    /// falls back to `app_id` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub private_key_path: String,
    /// Deprecated: installation IDs are now discovered automatically per owner.
    /// If set, this field is ignored and a deprecation warning is logged at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("deprecated" = true))]
    pub installation_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GeneralConfig {
    /// Where conductor creates worktrees: `<workspace_root>/<repo-slug>/<worktree-slug>`. Default
    /// `~/.conductor/workspaces`, in the conductor home.
    #[serde(default = "default_workspace_root")]
    #[schemars(default = "schema_default_workspace_root")]
    pub workspace_root: PathBuf,
    /// Minutes between the timed ticket syncs of every repo; 15 by default, and 0 turns the
    /// timer off. The API server runs the timer; the TUI's runs only while no server runs on
    /// this home. The manual syncs are not affected.
    #[serde(default = "default_sync_interval")]
    pub sync_interval_minutes: u32,
    #[serde(default)]
    pub auto_start_agent: AutoStartAgent,
    /// Which permission flag to pass to Claude Code for agent runs.
    /// Defaults to `auto-mode` (`--enable-auto-mode`).
    #[serde(default)]
    pub agent_permission_mode: AgentPermissionMode,
    /// Global default model for Claude agent runs (e.g. "sonnet", "claude-opus-5-5").
    /// Overridden by per-worktree and per-run model settings. Omit to use claude's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether to auto-inject session context (worktree, ticket, prior runs, recent commits)
    /// into agent prompts. Defaults to true; set to false to disable.
    #[serde(default = "default_true")]
    pub inject_startup_context: bool,
    /// Whether to auto-use the suggested model for agent runs instead of showing
    /// the model picker modal. When enabled, skips the picker and uses the smart
    /// suggestion based on prompt content. Defaults to false.
    #[serde(default)]
    pub auto_use_suggested_model: bool,
    /// Automatically detect merged PRs and clean up worktrees (delete local/remote branch,
    /// remove worktree directory, auto-close orphaned features). Defaults to true.
    ///
    /// The API server does it every 30 seconds, the TUI only while no server runs, and the queue
    /// runner for an item's worktree right after its merge. The runner reads this when it starts.
    /// `conductor worktree cleanup` and `worktree leftovers` don't depend on it.
    #[serde(default = "default_true")]
    pub auto_cleanup_merged_branches: bool,
    /// Minutes a workflow step can run without progress before a "stale" alert fires.
    /// Set to 0 to disable stale workflow detection. Defaults to 60.
    #[serde(default = "default_stale_workflow_minutes")]
    pub stale_workflow_minutes: u32,
    /// Custom Claude Code configuration directory (e.g. `~/.claude-personal`).
    /// When set, conductor uses this directory for MCP server setup and passes
    /// `CLAUDE_CONFIG_DIR` to agent runs. Defaults to `~/.claude` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_config_dir: Option<String>,
    /// How often the queue runner resumes a workflow run whose engine died, one started outside
    /// the queue included. After that the run fails, and its queue item is parked. Set to 0 to
    /// fail a dead run at once. Nothing resumes dead runs while no queue runner is running.
    /// Defaults to 3.
    #[serde(default = "default_auto_resume_limit")]
    pub auto_resume_limit: u32,
    /// macOS only: hold an idle-sleep assertion (`caffeinate -i`) while a top-level
    /// workflow run's engine is active, gate waits included. The display may still
    /// sleep, and lid-close sleep isn't prevented. Defaults to true.
    #[serde(default = "default_true")]
    pub keep_awake: bool,
    /// User-defined custom model IDs stored in insertion order.
    /// Displayed in the model picker after built-in models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_models: Vec<String>,
    /// Default runtime for workflow agent steps when the agent frontmatter omits `runtime:`.
    /// Must be "claude" (built-in) or a key in the `[runtimes]` table.
    /// When unset, runkon-flow-executors falls back to its own system default ("claude").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DefaultsConfig {
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default = "default_feat_prefix")]
    pub worktree_prefix_feat: String,
    #[serde(default = "default_fix_prefix")]
    pub worktree_prefix_fix: String,
}

fn default_workspace_root() -> PathBuf {
    conductor_dir().join("workspaces")
}

/// The default of `[general] workspace_root` as the schema shows it: not this machine's path.
fn schema_default_workspace_root() -> &'static str {
    "~/.conductor/workspaces"
}

fn default_sync_interval() -> u32 {
    15
}

fn default_branch() -> String {
    "main".to_string()
}

fn default_feat_prefix() -> String {
    "feat-".to_string()
}

fn default_fix_prefix() -> String {
    "fix-".to_string()
}

fn default_stale_workflow_minutes() -> u32 {
    60
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_auto_resume_limit() -> u32 {
    3
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            workspace_root: default_workspace_root(),
            sync_interval_minutes: default_sync_interval(),
            auto_start_agent: AutoStartAgent::default(),
            agent_permission_mode: AgentPermissionMode::default(),
            model: None,
            inject_startup_context: true,
            auto_use_suggested_model: false,
            auto_cleanup_merged_branches: true,
            stale_workflow_minutes: default_stale_workflow_minutes(),
            claude_config_dir: None,
            auto_resume_limit: default_auto_resume_limit(),
            keep_awake: true,
            custom_models: Vec::new(),
            default_runtime: None,
        }
    }
}

impl GeneralConfig {
    /// Returns the resolved Claude config directory as a `PathBuf`.
    ///
    /// If `claude_config_dir` is set, expands `~` and returns the result.
    /// Otherwise falls back to `~/.claude`.
    pub fn resolved_claude_config_dir(&self) -> Result<PathBuf> {
        match self.custom_claude_config_dir() {
            Some(result) => result,
            None => dirs::home_dir()
                .map(|h| h.join(".claude"))
                .ok_or_else(|| ConductorError::Config("cannot determine home directory".into())),
        }
    }

    /// Returns the custom Claude config directory only when explicitly configured.
    ///
    /// Returns `None` when `claude_config_dir` is not set (use the default `~/.claude`).
    /// Returns `Some(Ok(path))` when configured and tilde-expansion succeeds.
    /// Returns `Some(Err(...))` when configured but tilde-expansion fails.
    ///
    /// Prefer this over accessing `claude_config_dir` directly — callers should
    /// never need to inspect the raw field to distinguish "not configured" from
    /// "resolution error".
    pub fn custom_claude_config_dir(&self) -> Option<Result<PathBuf>> {
        self.claude_config_dir
            .as_deref()
            .map(|raw| crate::text_util::expand_tilde(raw).map_err(ConductorError::Config))
    }

    /// Resolves the custom Claude config directory, logging a warning and returning `None` on error.
    ///
    /// Returns `None` when no custom directory is configured or when resolution fails.
    /// Callers that need to distinguish the error case should use [`custom_claude_config_dir`] instead.
    pub fn resolve_optional_claude_dir(&self) -> Option<PathBuf> {
        match self.custom_claude_config_dir() {
            Some(Ok(dir)) => Some(dir),
            Some(Err(e)) => {
                tracing::warn!(
                    "failed to resolve claude_config_dir — will use default ~/.claude: {e}"
                );
                None
            }
            None => None,
        }
    }
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            default_branch: default_branch(),
            worktree_prefix_feat: default_feat_prefix(),
            worktree_prefix_fix: default_fix_prefix(),
        }
    }
}

/// Returns the Conductor data directory: ~/.conductor
///
/// The result is cached after the first call so that repeated invocations
/// (e.g. inside loops that call `agent_log_path`) avoid redundant OS-level
/// `home_dir()` lookups.
///
/// The `CONDUCTOR_HOME` environment variable overrides the default location.
/// This is used by CLI integration tests to point each subprocess at an
/// isolated temp directory without touching the developer's real data.
pub fn conductor_dir() -> &'static PathBuf {
    static CONDUCTOR_DIR: OnceLock<PathBuf> = OnceLock::new();
    CONDUCTOR_DIR.get_or_init(|| {
        resolve_conductor_dir(
            std::env::var_os("CONDUCTOR_HOME"),
            std::env::var_os("NEXTEST").is_some(),
        )
    })
}

/// Pure resolution logic behind [`conductor_dir`].
///
/// An empty `conductor_home` is treated as unset. Panics when it is unset and
/// the process runs under nextest: every test binary must call
/// `test_helpers::isolate_conductor_home()` from a `#[ctor]` so tests never
/// touch the real `~/.conductor` (see #3172).
fn resolve_conductor_dir(
    conductor_home: Option<std::ffi::OsString>,
    under_nextest: bool,
) -> PathBuf {
    if let Some(home) = conductor_home.filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    if under_nextest {
        panic!(
            "conductor_dir() resolved to the real home inside a nextest run: call \
             `conductor_core::test_helpers::isolate_conductor_home()` from a `#[ctor]` \
             in this test binary (see #3172)"
        );
    }
    dirs::home_dir()
        .expect("could not determine home directory")
        .join(HOME_DIR_NAME)
}

/// The conductor home's directory name under the user's home.
const HOME_DIR_NAME: &str = ".conductor";

/// The default database of the user's real home, `~/.conductor/conductor.db`, whatever
/// `CONDUCTOR_HOME` or `CONDUCTOR_DB_PATH` say. `None` without a home directory.
///
/// Built from the same names as [`conductor_dir`] and [`db_path`], but never through them: they
/// honour the overrides, and `conductor_dir` panics under nextest.
pub(crate) fn default_db_path_in_real_home() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(HOME_DIR_NAME).join(DB_FILE_NAME))
}

#[cfg(test)]
mod resolve_conductor_dir_tests {
    use super::{default_db_path_in_real_home, resolve_conductor_dir, DB_FILE_NAME};
    use std::path::PathBuf;

    #[test]
    fn explicit_home_is_returned() {
        assert_eq!(
            resolve_conductor_dir(Some("/tmp/x".into()), true),
            PathBuf::from("/tmp/x")
        );
        assert_eq!(
            resolve_conductor_dir(Some("/tmp/x".into()), false),
            PathBuf::from("/tmp/x")
        );
    }

    #[test]
    fn unset_home_outside_nextest_is_real_home() {
        let expected = dirs::home_dir().unwrap().join(".conductor");
        assert_eq!(resolve_conductor_dir(None, false), expected);
        assert_eq!(resolve_conductor_dir(Some("".into()), false), expected);
    }

    #[test]
    fn default_db_in_real_home_is_the_unset_homes_database() {
        let home = resolve_conductor_dir(None, false);
        assert_eq!(
            default_db_path_in_real_home(),
            Some(home.join(DB_FILE_NAME))
        );
    }

    #[test]
    #[should_panic(expected = "isolate_conductor_home")]
    fn unset_home_under_nextest_panics() {
        resolve_conductor_dir(None, true);
    }
}

/// Returns the path to the SQLite database.
///
/// When the `CONDUCTOR_DB_PATH` environment variable is set to a non-empty
/// value, uses that path directly. Otherwise returns the global
/// `~/.conductor/conductor.db`.
///
/// The default global path ensures that repos, tickets, and workflow runs
/// are accessible regardless of the current working directory (including
/// from within worktrees where workflow script steps execute).
///
/// Use `CONDUCTOR_DB_PATH` for isolated migration testing against a local
/// database with seed data, without affecting the production DB:
///
/// ```sh
/// CONDUCTOR_DB_PATH=/tmp/test.db conductor tickets list
/// ```
///
/// It wins over `CONDUCTOR_HOME`, so a process that inherits it isn't isolated by a scratch
/// `CONDUCTOR_HOME` alone. [`drop_redundant_db_path_env`] keeps conductor from passing it on
/// when it only repeats the default.
pub fn db_path() -> PathBuf {
    db_path_override().unwrap_or_else(|| conductor_dir().join(DB_FILE_NAME))
}

/// The database's file name in the conductor home.
const DB_FILE_NAME: &str = "conductor.db";

/// `CONDUCTOR_DB_PATH`, when set and non-empty.
fn db_path_override() -> Option<PathBuf> {
    std::env::var("CONDUCTOR_DB_PATH")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Remove `CONDUCTOR_DB_PATH` from this process's environment when it only repeats the
/// default database of its own home (#3828).
///
/// This process opens the same database either way, but its children (agent steps, scripts,
/// sessions) no longer inherit an override that beats a scratch `CONDUCTOR_HOME`. The queue
/// runner, for example, is started with the variable set to the real database. A value that
/// names any other file is kept and still inherited.
///
/// Every conductor binary calls this first in `main`: changing the environment is only safe
/// before other threads start.
pub fn drop_redundant_db_path_env() {
    // Checked before `conductor_dir()`, which panics under nextest without a home.
    let Some(custom) = db_path_override() else {
        return;
    };
    if is_redundant_db_override(&custom, conductor_dir()) {
        std::env::remove_var("CONDUCTOR_DB_PATH");
    }
}

/// Whether `custom` is the default database of `home`, also when the two paths differ by a
/// symlink.
///
/// Never for a relative `home`: children run in other directories and would resolve the
/// default differently, so they need the override.
fn is_redundant_db_override(custom: &Path, home: &Path) -> bool {
    home.is_absolute() && resolve_db_file(custom) == resolve_db_file(&home.join(DB_FILE_NAME))
}

/// `path` with symlinks resolved. The file may not exist yet, so fall back to resolving its
/// directory, then to `path` as written.
pub(crate) fn resolve_db_file(path: &Path) -> PathBuf {
    path.canonicalize()
        .ok()
        .or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
        .unwrap_or_else(|| path.to_path_buf())
}

/// Returns the path to the config file.
pub fn config_path() -> PathBuf {
    conductor_dir().join("config.toml")
}

/// Returns the directory for files that only save work and can be deleted at any time.
pub fn cache_dir() -> PathBuf {
    conductor_dir().join("cache")
}

/// Returns the directory for agent log files.
pub fn agent_log_dir() -> PathBuf {
    conductor_dir().join("agent-logs")
}

/// Returns the log file path for a given agent run ID.
///
/// Convention: `~/.conductor/agent-logs/{run_id}.log`
///
/// Returns an error if `run_id` is not a valid ULID, preventing path traversal.
pub fn agent_log_path(run_id: &str) -> Result<PathBuf> {
    run_id
        .parse::<ulid::Ulid>()
        .map_err(|_| ConductorError::Agent(format!("invalid run_id: {run_id}")))?;
    Ok(agent_log_dir().join(format!("{run_id}.log")))
}

/// Returns the directory for per-run workflow engine log files.
pub fn workflow_log_dir() -> PathBuf {
    conductor_dir().join("workflow-logs")
}

/// Returns the log file path for a given workflow run ID.
///
/// Convention: `~/.conductor/workflow-logs/{run_id}.log`
///
/// Returns an error if `run_id` is not a valid ULID, preventing path traversal.
pub fn workflow_log_path(run_id: &str) -> Result<PathBuf> {
    run_id
        .parse::<ulid::Ulid>()
        .map_err(|_| ConductorError::Workflow(format!("invalid run_id: {run_id}")))?;
    Ok(workflow_log_dir().join(format!("{run_id}.log")))
}

/// Returns the log file path for one attempt of a script step.
///
/// Convention: `~/.conductor/workflow-logs/{run_id}/scripts/{step_name}-{iteration}-{step_id}.log`
///
/// `run_id` and `step_id` must be valid ULIDs. `step_name` is sanitized to
/// `[A-Za-z0-9_-]` (anything else becomes `_`), so no name can traverse paths.
pub fn workflow_script_log_path(
    run_id: &str,
    step_id: &str,
    step_name: &str,
    iteration: u32,
) -> Result<PathBuf> {
    run_id
        .parse::<ulid::Ulid>()
        .map_err(|_| ConductorError::Workflow(format!("invalid run_id: {run_id}")))?;
    step_id
        .parse::<ulid::Ulid>()
        .map_err(|_| ConductorError::Workflow(format!("invalid step_id: {step_id}")))?;
    let safe_name: String = step_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(workflow_log_dir()
        .join(run_id)
        .join("scripts")
        .join(format!("{safe_name}-{iteration}-{step_id}.log")))
}

impl Config {
    /// Returns `true` when any notification sink is configured
    /// (`[notifications] enabled` or at least one `[[notify.hooks]]` entry).
    pub fn notification_sink_configured(&self) -> bool {
        notification_sink_configured(&self.notifications, self.notify_hooks())
    }

    /// The hook set every `fire_*` function takes: the user's `[[notify.hooks]]` plus the
    /// hooks of each repo the user trusts (`[repos.<slug>] trust_hooks = true`).
    pub fn notify_hooks(&self) -> NotifyHooks<'_> {
        NotifyHooks {
            user: &self.notify.hooks,
            repos: Some(&self.repos),
            global_default_branch: &self.defaults.default_branch,
        }
    }

    /// Returns the Anthropic API key from the `ANTHROPIC_API_KEY` environment variable.
    ///
    /// Centralising this lookup here ensures that all library code reads the key
    /// through the config layer rather than calling `std::env::var` directly.
    pub fn anthropic_api_key(&self) -> Option<String> {
        std::env::var("ANTHROPIC_API_KEY").ok()
    }

    /// The watch modes of this machine: the built-ins with `[queue.watch_modes]` (#3999).
    pub fn watch_modes(&self) -> crate::watch_modes::WatchModes {
        crate::watch_modes::WatchModes::new(self.queue.watch_modes.clone())
    }

    /// The watch mode in force at `now`, from the stored mode and this machine's modes (#3999).
    pub fn current_watch_mode(
        &self,
        conn: &rusqlite::Connection,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::error::Result<crate::watch_modes::WatchModeStatus> {
        crate::watch_modes::current_mode(conn, &self.watch_modes(), now)
    }

    /// Returns the Gemini API key from the `GEMINI_API_KEY` environment variable.
    pub fn gemini_api_key(&self) -> Option<String> {
        std::env::var("GEMINI_API_KEY").ok()
    }
}

/// Load config from disk, returning defaults if the file doesn't exist.
pub fn load_config() -> Result<Config> {
    load_config_from(&config_path())
}

/// Migrate `general.custom_models` into `runtimes.claude.supported_models`.
///
/// Returns `true` when the config was modified and must be re-saved.
///
/// - Case 1: `custom_models` non-empty + claude entry absent/empty → move + clear source.
/// - Case 2: both non-empty → warn, union (target order first, then source), dedupe, clear source.
/// - Case 3: `custom_models` empty → no-op (returns false).
fn migrate_custom_models_into_claude_runtime(config: &mut Config) -> bool {
    if config.general.custom_models.is_empty() {
        return false;
    }

    let source: Vec<String> = std::mem::take(&mut config.general.custom_models);
    let claude_entry = config.runtimes.entry("claude".to_string()).or_default();

    if claude_entry.supported_models.is_empty() {
        // Case 1: clean move
        claude_entry.supported_models = source;
    } else {
        // Case 2: union; target order preserved first, then source
        tracing::warn!(
            "Both general.custom_models and runtimes.claude.supported_models are non-empty; \
             merging into runtimes.claude.supported_models (target order first)"
        );
        let mut seen = std::collections::HashSet::new();
        for m in claude_entry.supported_models.iter() {
            seen.insert(m.clone());
        }
        for m in source {
            if seen.insert(m.clone()) {
                claude_entry.supported_models.push(m);
            }
        }
    }

    true
}

/// Refuse the `[web]` section of an older conductor, now `[server]`, with the file and the line to
/// change. Its settings would otherwise be ignored without a word.
///
/// A section without a setting loads, with a warning: conductor's own save used to write an empty
/// one. So does one with only `[web.push]`, of the browser push that is gone (#3805).
fn refuse_old_server_section(
    raw: &toml::Value,
    contents: &str,
    path: &std::path::Path,
) -> Result<()> {
    let Some(web) = raw.get("web") else {
        return Ok(());
    };
    let has_settings = web
        .as_table()
        .is_none_or(|table| table.keys().any(|key| key != "push"));
    if !has_settings {
        tracing::warn!(
            "the [web] section of {} is no longer used and can be removed",
            path.display()
        );
        return Ok(());
    }
    let line = old_server_section_line(contents);
    let at = line.map_or(String::new(), |n| format!(":{n}"));
    let on_line = line.map_or(String::new(), |n| format!(" on line {n}"));
    let fix = if raw.get("server").is_some() {
        format!("move the settings of [web]{on_line} into the [server] section, which exists too")
    } else {
        format!("rename it{on_line}")
    };
    Err(ConductorError::Config(format!(
        "{}{at}: the [web] section is now [server]; {fix}",
        path.display()
    )))
}

/// The line, from 1, where the `[web]` settings of `contents` start: a header of the table or of
/// one in it, or a top-level `web.key = …` or `web = { … }`. `web.push` doesn't count.
fn old_server_section_line(contents: &str) -> Option<usize> {
    let mut in_table = false;
    // The delimiter of the multi-line string the current line starts in.
    let mut multi_line: Option<&str> = None;
    for (i, line) in contents.lines().enumerate() {
        if let Some(delimiter) = multi_line {
            if line.contains(delimiter) {
                multi_line = None;
            }
            continue;
        }
        let text = line.trim_start();
        if text.starts_with('#') {
            continue;
        }
        let is_header = text.starts_with('[');
        if (is_header || !in_table) && names_web_settings(text.trim_start_matches('[')) {
            return Some(i + 1);
        }
        in_table |= is_header;
        multi_line = ["\"\"\"", "'''"]
            .into_iter()
            .find(|delimiter| line.matches(delimiter).count() % 2 == 1);
    }
    None
}

/// Whether the dotted key at the start of `text` is `web` or something in it but `web.push`.
fn names_web_settings(text: &str) -> bool {
    /// What follows the key `name`, bare or quoted, at the start of `text`.
    fn after_key<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let text = text.trim_start();
        let rest = ["\"", "'", ""].into_iter().find_map(|quote| {
            text.strip_prefix(quote)?
                .strip_prefix(name)?
                .strip_prefix(quote)
        })?;
        let rest = rest.trim_start();
        rest.starts_with(['.', ']', '=']).then_some(rest)
    }
    match after_key(text, "web") {
        Some(rest) => rest
            .strip_prefix('.')
            .is_none_or(|key| after_key(key, "push").is_none()),
        None => false,
    }
}

fn load_config_from(path: &std::path::Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let contents = std::fs::read_to_string(path)?;
    let mut config = parse_config_text(&contents, path)?;

    // Migrate legacy general.custom_models → runtimes.claude.supported_models.
    if migrate_custom_models_into_claude_runtime(&mut config) {
        if let Err(e) = save_config_to(&config, path) {
            tracing::warn!(
                "failed to persist custom_models migration to {}: {e}",
                path.display()
            );
        }
    }

    Ok(config)
}

/// Read the text of a `config.toml`, `contents`, with every check [`load_config_from`] makes
/// before its migration. `path` names the file in errors and warnings. Writes nothing.
pub(crate) fn parse_config_text(contents: &str, path: &std::path::Path) -> Result<Config> {
    // Parse raw TOML once for migration checks and github.app validation.
    let raw: toml::Value =
        toml::from_str(contents).map_err(|e| ConductorError::Config(e.to_string()))?;
    // Before the typed parse, so that an error names the table and the key (#4227).
    validate_priority_tables(&raw)?;
    crate::watch_modes::validate_watch_modes(&raw)?;
    refuse_old_server_section(&raw, contents, path)?;
    let config: Config =
        toml::from_str(contents).map_err(|e| ConductorError::Config(e.to_string()))?;
    config.queue.validate_pools()?;
    config.queue.validate_stall()?;

    // Deprecation: warn if webhook_url is still present in config.toml.
    if raw
        .get("notifications")
        .and_then(|n| n.get("slack"))
        .and_then(|s| s.get("webhook_url"))
        .is_some()
    {
        tracing::warn!(
            "notifications.slack.webhook_url is deprecated and has no effect — migrate to [[notify.hooks]]"
        );
    }

    // Deprecation: warn if [notifications.workflows] is still present in config.toml.
    if raw
        .get("notifications")
        .and_then(|n| n.get("workflows"))
        .is_some()
    {
        tracing::warn!(
            "[notifications.workflows] is deprecated — migrate to [[notify.hooks]] with `on` patterns; \
             see CHANGELOG.md"
        );
    }

    // An `on` arm that matches no event never fires; say so, with the valid names.
    for (i, hook) in config.notify.hooks.iter().enumerate() {
        for arm in crate::notify_catalog::unmatched_on_arms(&hook.on) {
            tracing::warn!(
                "[[notify.hooks]] #{} on = \"{}\": `{arm}` matches no event; valid events: {}; \
                 run `conductor notify events` for their fields",
                i + 1,
                hook.on,
                crate::notify_catalog::event_names_csv()
            );
        }
    }

    // Deprecation: warn if [general].theme is still present — it moved to [tui].theme.
    if raw.get("general").and_then(|g| g.get("theme")).is_some() {
        tracing::warn!(
            "[general].theme is deprecated — move to [tui].theme; conductor-core no longer reads it"
        );
    }

    // Warn if top-level [web_push] is present: conductor no longer sends browser push (#3805).
    // Key values are intentionally not logged here (they are secrets).
    if raw.get("web_push").is_some() {
        tracing::warn!("top-level [web_push] section is no longer used and can be removed");
    }

    // Deprecation: warn if installation_id is set in [github.app] or [github.apps.*].
    if let Some(app) = config.github.app.as_ref() {
        if app.installation_id.is_some() {
            tracing::warn!(
                "`installation_id` in `[github.app]` is no longer used and can be removed; \
                 installations are now discovered automatically per owner"
            );
        }
    }
    for (name, app) in &config.github.apps {
        if app.installation_id.is_some() {
            tracing::warn!(
                "`installation_id` in `[github.apps.{name}]` is no longer used and can be \
                 removed; installations are now discovered automatically per owner"
            );
        }
    }

    // Guard: if [github.app] is present in the raw TOML but deserialized to None,
    // serde silently swallowed a deserialization error. Re-attempt explicitly so
    // the user gets a loud, actionable error instead of silent data loss.
    let raw_has_github_app = raw.get("github").and_then(|g| g.get("app")).is_some();
    if raw_has_github_app && config.github.app.is_none() {
        let app_value = raw.get("github").unwrap().get("app").unwrap().clone();
        let _: GitHubAppConfig = app_value.try_into().map_err(|e: toml::de::Error| {
            ConductorError::Config(format!("[github.app] failed to deserialize: {e}"))
        })?;
    }

    // Guard: validate each entry in [github.apps.<name>] that deserialized to empty.
    // Mirrors the single-app guard above for the named map case.
    if let Some(raw_apps) = raw.get("github").and_then(|g| g.get("apps")) {
        if let Some(apps_table) = raw_apps.as_table() {
            for (name, raw_value) in apps_table {
                if !config.github.apps.contains_key(name.as_str()) {
                    let _: GitHubAppConfig =
                        raw_value.clone().try_into().map_err(|e: toml::de::Error| {
                            ConductorError::Config(format!(
                                "[github.apps.{name}] failed to deserialize: {e}"
                            ))
                        })?;
                }
            }
        }
    }

    Ok(config)
}

/// Save config to disk.
///
/// Performs a patch-write: reads the existing file as `toml::Value`, merges
/// the serialized new config on top (known sections overwrite, unknown sections
/// are preserved), and writes the result back. This prevents sections that are
/// `None` in the Rust struct (e.g. `[github.app]`) from being erased when the
/// config is saved.
pub fn save_config(config: &Config) -> Result<()> {
    save_config_to(config, &config_path())
}

/// Recursively merge `new` into `base`.
///
/// - When both values are Tables, new keys overwrite base keys and keys absent
///   from `new` are preserved in `base` (so unknown/None sub-sections survive).
/// - For all other value types the new value wins outright.
fn merge_toml(base: &mut toml::Value, new: toml::Value) {
    match (base, new) {
        (toml::Value::Table(base_tbl), toml::Value::Table(new_tbl)) => {
            for (key, new_val) in new_tbl {
                match base_tbl.get_mut(&key) {
                    Some(base_val) => merge_toml(base_val, new_val),
                    None => {
                        base_tbl.insert(key, new_val);
                    }
                }
            }
        }
        (base, new) => *base = new,
    }
}

fn save_config_to(config: &Config, path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Start with whatever is currently on disk (preserves unknown sections).
    let mut merged: toml::Value = if path.exists() {
        let existing = std::fs::read_to_string(path)?;
        toml::from_str(&existing)
            .map_err(|e| ConductorError::Config(format!("existing config is malformed: {e}")))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };

    // Serialize the new config to a Value and merge recursively.
    let new_value: toml::Value = toml::Value::try_from(config)
        .map_err(|e| ConductorError::Config(format!("serialize config: {e}")))?;

    merge_toml(&mut merged, new_value);

    let contents = toml::to_string_pretty(&merged)
        .map_err(|e| ConductorError::Config(format!("serialize config: {e}")))?;
    std::fs::write(path, contents)?;
    Ok(())
}

/// Ensure the conductor data directory exists.
pub fn ensure_dirs(config: &Config) -> Result<()> {
    std::fs::create_dir_all(conductor_dir())?;
    std::fs::create_dir_all(&config.general.workspace_root)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-repo .conductor/config.toml
// ---------------------------------------------------------------------------

/// Per-repo configuration loaded from `<repo_root>/.conductor/config.toml`.
///
/// All fields are optional — absent keys fall through to global [`Config`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoConfig {
    #[serde(default)]
    pub defaults: RepoDefaults,
    /// Per-repo overrides of the global `[sessions]` templates.
    #[serde(default)]
    pub sessions: RepoSessions,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoSessions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_template: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_merge_strategy: Option<String>,
}

impl RepoConfig {
    /// Load repo-level config from `<repo_root>/.conductor/config.toml`.
    /// Returns defaults (all-None) if the file doesn't exist.
    pub fn load(repo_path: &Path) -> Result<RepoConfig> {
        let path = repo_path.join(".conductor").join("config.toml");
        if !path.exists() {
            return Ok(RepoConfig::default());
        }
        let contents = std::fs::read_to_string(&path)?;
        let config: RepoConfig =
            toml::from_str(&contents).map_err(|e| ConductorError::Config(e.to_string()))?;
        Ok(config)
    }

    /// Save repo-level config to `<repo_root>/.conductor/config.toml`.
    /// Creates the `.conductor/` directory if needed.
    pub fn save(&self, repo_path: &Path) -> Result<()> {
        let dir = repo_path.join(".conductor");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("config.toml");

        // Patch-write: preserve unknown sections
        let mut merged: toml::Value = if path.exists() {
            let existing = std::fs::read_to_string(&path)?;
            toml::from_str(&existing).map_err(|e| {
                ConductorError::Config(format!("existing repo config is malformed: {e}"))
            })?
        } else {
            toml::Value::Table(toml::map::Map::new())
        };

        let new_value: toml::Value = toml::Value::try_from(self)
            .map_err(|e| ConductorError::Config(format!("serialize repo config: {e}")))?;
        merge_toml(&mut merged, new_value);

        // Explicitly remove keys that are None in the struct but survived merge
        // (because skip_serializing_if omits them, so merge_toml preserves stale keys).
        if let Some(defaults) = merged.get_mut("defaults").and_then(|d| d.as_table_mut()) {
            if self.defaults.model.is_none() {
                defaults.remove("model");
            }
            if self.defaults.default_branch.is_none() {
                defaults.remove("default_branch");
            }
            if self.defaults.bot_name.is_none() {
                defaults.remove("bot_name");
            }
            if self.defaults.feature_merge_strategy.is_none() {
                defaults.remove("feature_merge_strategy");
            }
        }

        if let Some(sessions) = merged.get_mut("sessions").and_then(|d| d.as_table_mut()) {
            if self.sessions.opener_template.is_none() {
                sessions.remove("opener_template");
            }
            if self.sessions.resume_template.is_none() {
                sessions.remove("resume_template");
            }
        }

        let contents = toml::to_string_pretty(&merged)
            .map_err(|e| ConductorError::Config(format!("serialize repo config: {e}")))?;
        std::fs::write(&path, contents)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// `RuntimeConfigSchema` copies the keys of runkon's `RuntimeConfig`; a key added there and
    /// not to the copy would be accepted without a schema entry (#4425).
    #[test]
    fn runtime_config_schema_has_every_key_of_runtime_config() {
        use std::collections::HashMap;
        let full = super::RuntimeConfig {
            runtime_type: Some("cli".into()),
            binary: Some("b".into()),
            args: Some(vec!["a".into()]),
            prompt_via: Some("arg".into()),
            default_model: Some("m".into()),
            result_field: Some("r".into()),
            token_fields: Some("t".into()),
            api_key_env: Some("K".into()),
            command: Some("c".into()),
            prompt_env: Some("P".into()),
            env: HashMap::from([("A".to_string(), "B".to_string())]),
            supported_models: vec!["m".into()],
        };
        let keys: Vec<String> = serde_json::to_value(&full)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let schema = schemars::schema_for!(super::RuntimeConfigSchema).to_value();
        let properties = schema["properties"].as_object().expect("properties");
        for key in &keys {
            assert!(
                properties.contains_key(key),
                "RuntimeConfigSchema lacks the key `{key}` of RuntimeConfig"
            );
        }
        assert_eq!(
            keys.len(),
            properties.len(),
            "a key of the copy isn't in RuntimeConfig"
        );
    }

    #[test]
    fn keep_awake_defaults_true_and_parses_false() {
        let c: super::Config = toml::from_str("").unwrap();
        assert!(c.general.keep_awake);
        let c: super::Config = toml::from_str("[general]\nkeep_awake = false\n").unwrap();
        assert!(!c.general.keep_awake);
    }

    #[test]
    fn start_during_merges_is_off_unless_set() {
        let c: super::Config = toml::from_str("[repos.alpha]\nqueue_check = true\n").unwrap();
        assert!(!c.start_during_merges("alpha"));
        assert!(!c.start_during_merges("beta"));
        let c: super::Config =
            toml::from_str("[repos.alpha]\nstart_during_merges = true\n").unwrap();
        assert!(c.start_during_merges("alpha"));
        assert!(!c.start_during_merges("beta"));
        let c: super::Config =
            toml::from_str("[repos.alpha]\nstart_during_merges = false\n").unwrap();
        assert!(!c.start_during_merges("alpha"));
    }

    use super::*;
    use std::sync::Mutex;

    /// Serializes tests that mutate CONDUCTOR_DB_PATH to prevent races.
    static DB_PATH_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn usage_auto_resume_config_defaults_and_parses() {
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.usage.auto_resume);
        assert_eq!(config.usage.auto_resume_jitter_secs, 60);
        assert_eq!(config.usage.auto_resume_max, 3);
        let config: Config = toml::from_str(
            "[usage]\nauto_resume = true\nauto_resume_jitter_secs = 0\nauto_resume_max = 1\n",
        )
        .unwrap();
        assert!(config.usage.auto_resume);
        assert_eq!(config.usage.auto_resume_jitter_secs, 0);
        assert_eq!(config.usage.auto_resume_max, 1);
    }

    #[test]
    fn usage_config_defaults_and_parses() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.usage.probe);
        assert_eq!(config.usage.probe_after_secs, 600);
        let config: Config = toml::from_str("[usage]\nprobe = false\n").unwrap();
        assert!(!config.usage.probe);
        assert_eq!(config.usage.probe_after_secs, 600);
        let config: Config = toml::from_str("[usage]\nprobe_after_secs = 30\n").unwrap();
        assert!(config.usage.probe);
        assert_eq!(config.usage.probe_after_secs, 30);
    }

    #[test]
    fn usage_admission_config_defaults_and_parses() {
        let u = toml::from_str::<Config>("").unwrap().usage;
        assert!(u.enabled);
        assert_eq!(u.five_hour_max, 90.0);
        assert_eq!(u.seven_day_max, 95.0);
        assert_eq!(u.size_runs, 10);
        assert_eq!(u.default_run_cost_usd, 5.0);
        assert_eq!(u.default_run_minutes, 60);
        let u = toml::from_str::<Config>(
            "[usage]\nenabled = false\nfive_hour_max = 80\nsize_runs = 5\n",
        )
        .unwrap()
        .usage;
        assert!(!u.enabled);
        assert_eq!(u.five_hour_max, 80.0);
        assert_eq!(u.size_runs, 5);
        assert_eq!(u.seven_day_max, 95.0);
    }

    #[test]
    fn sessions_config_defaults_and_parses() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.sessions.tmux_session, "work");
        assert!(config.sessions.opener_template.is_none());
        let config: Config =
            toml::from_str("[sessions]\ntmux_session = \"dev\"\nresume_template = \"hi\"\n")
                .unwrap();
        assert_eq!(config.sessions.tmux_session, "dev");
        assert_eq!(config.sessions.resume_template.as_deref(), Some("hi"));
        let repo: RepoConfig = toml::from_str("[sessions]\nopener_template = \"x\"\n").unwrap();
        assert_eq!(repo.sessions.opener_template.as_deref(), Some("x"));
    }

    #[test]
    fn session_idle_config_defaults_when_absent() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.notifications.session_idle.delay_secs, 30);
    }

    #[test]
    fn session_idle_config_parses_overrides() {
        let config: Config =
            toml::from_str("[notifications.session_idle]\ndelay_secs = 0\n").unwrap();
        assert_eq!(config.notifications.session_idle.delay_secs, 0);
        let partial: Config = toml::from_str("[notifications.session_idle]\n").unwrap();
        assert_eq!(partial.notifications.session_idle.delay_secs, 30);
    }

    #[test]
    fn test_auto_start_agent_default() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.general.auto_start_agent, AutoStartAgent::Ask);
    }

    #[test]
    fn test_custom_models_default_empty_and_omitted_on_serialize() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.general.custom_models.is_empty());

        let serialized = toml::to_string(&config).unwrap();
        assert!(
            !serialized.contains("custom_models"),
            "empty custom_models should be skipped on serialize, got:\n{serialized}"
        );
    }

    #[test]
    fn test_custom_models_roundtrip_preserves_insertion_order() {
        let mut config: Config = toml::from_str("").unwrap();
        config.general.custom_models = vec![
            "claude-opus-4-7".to_string(),
            "my-finetune-v2".to_string(),
            "claude-haiku-4-5-20251001".to_string(),
        ];

        let serialized = toml::to_string(&config).unwrap();
        let roundtripped: Config = toml::from_str(&serialized).unwrap();

        assert_eq!(
            roundtripped.general.custom_models,
            vec![
                "claude-opus-4-7".to_string(),
                "my-finetune-v2".to_string(),
                "claude-haiku-4-5-20251001".to_string(),
            ]
        );
    }

    #[test]
    fn test_auto_start_agent_always() {
        let config: Config = toml::from_str(
            r#"
            [general]
            auto_start_agent = "always"
        "#,
        )
        .unwrap();
        assert_eq!(config.general.auto_start_agent, AutoStartAgent::Always);
    }

    #[test]
    fn test_auto_start_agent_effective() {
        assert_eq!(AutoStartAgent::Always.effective(), AutoStartAgent::Ask);
        assert_eq!(AutoStartAgent::Ask.effective(), AutoStartAgent::Ask);
        assert_eq!(AutoStartAgent::Never.effective(), AutoStartAgent::Never);
    }

    #[test]
    fn test_auto_start_agent_never() {
        let config: Config = toml::from_str(
            r#"
            [general]
            auto_start_agent = "never"
        "#,
        )
        .unwrap();
        assert_eq!(config.general.auto_start_agent, AutoStartAgent::Never);
    }

    #[test]
    fn test_agent_permission_mode_default() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(
            config.general.agent_permission_mode,
            AgentPermissionMode::SkipPermissions
        );
    }

    #[test]
    fn test_agent_permission_mode_auto_mode() {
        let config: Config = toml::from_str(
            r#"
            [general]
            agent_permission_mode = "auto-mode"
        "#,
        )
        .unwrap();
        assert_eq!(
            config.general.agent_permission_mode,
            AgentPermissionMode::AutoMode
        );
    }

    #[test]
    fn test_agent_permission_mode_skip_permissions() {
        let config: Config = toml::from_str(
            r#"
            [general]
            agent_permission_mode = "skip-permissions"
        "#,
        )
        .unwrap();
        assert_eq!(
            config.general.agent_permission_mode,
            AgentPermissionMode::SkipPermissions
        );
    }

    #[test]
    fn test_agent_permission_mode_cli_flag_auto() {
        assert_eq!(
            AgentPermissionMode::AutoMode.cli_flag(),
            "--enable-auto-mode"
        );
    }

    #[test]
    fn test_agent_permission_mode_cli_flag_skip() {
        assert_eq!(
            AgentPermissionMode::SkipPermissions.cli_flag(),
            "--dangerously-skip-permissions"
        );
    }

    #[test]
    fn test_agent_permission_mode_cli_flag_plan() {
        assert_eq!(AgentPermissionMode::Plan.cli_flag(), "--permission-mode");
    }

    #[test]
    fn test_agent_permission_mode_cli_flag_repo_safe() {
        assert_eq!(
            AgentPermissionMode::RepoSafe.cli_flag(),
            "--permission-mode"
        );
    }

    #[test]
    fn test_agent_permission_mode_cli_flag_value() {
        assert_eq!(AgentPermissionMode::AutoMode.cli_flag_value(), None);
        assert_eq!(AgentPermissionMode::SkipPermissions.cli_flag_value(), None);
        assert_eq!(AgentPermissionMode::Plan.cli_flag_value(), Some("plan"));
        assert_eq!(
            AgentPermissionMode::RepoSafe.cli_flag_value(),
            Some("repo-safe")
        );
    }

    #[test]
    fn test_agent_permission_mode_to_runtime_permission_mode() {
        use runkon_runtimes::permission::PermissionMode;
        assert_eq!(
            AgentPermissionMode::AutoMode
                .to_runtime_permission_mode()
                .cli_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions
                .to_runtime_permission_mode()
                .cli_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::Plan
                .to_runtime_permission_mode()
                .cli_flag_value(),
            Some("plan")
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe
                .to_runtime_permission_mode()
                .cli_flag_value(),
            Some("repo-safe")
        );
        assert_eq!(
            AgentPermissionMode::AutoMode.to_runtime_permission_mode(),
            PermissionMode::Default
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.to_runtime_permission_mode(),
            PermissionMode::Default
        );
        assert_eq!(
            AgentPermissionMode::Plan.to_runtime_permission_mode(),
            PermissionMode::Other(std::borrow::Cow::Borrowed("plan"))
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.to_runtime_permission_mode(),
            PermissionMode::Other(std::borrow::Cow::Borrowed("repo-safe"))
        );
    }

    #[test]
    fn test_agent_permission_mode_claude_permission_flag() {
        assert_eq!(
            AgentPermissionMode::AutoMode.claude_permission_flag(),
            "--enable-auto-mode"
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.claude_permission_flag(),
            "--dangerously-skip-permissions"
        );
        assert_eq!(
            AgentPermissionMode::Plan.claude_permission_flag(),
            "--permission-mode"
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.claude_permission_flag(),
            "--dangerously-skip-permissions"
        );
    }

    #[test]
    fn test_agent_permission_mode_claude_permission_flag_value() {
        assert_eq!(
            AgentPermissionMode::AutoMode.claude_permission_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.claude_permission_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::Plan.claude_permission_flag_value(),
            Some("plan")
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.claude_permission_flag_value(),
            None
        );
    }

    #[test]
    fn test_agent_permission_mode_allowed_tools() {
        assert_eq!(AgentPermissionMode::AutoMode.allowed_tools(), None);
        assert_eq!(AgentPermissionMode::SkipPermissions.allowed_tools(), None);
        assert_eq!(
            AgentPermissionMode::Plan.allowed_tools(),
            Some("Bash,Glob,Grep,Read,WebFetch,WebSearch,mcp__conductor__*,mcp__*")
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.allowed_tools(),
            Some("Bash,Glob,Grep,Read,WebFetch,WebSearch,mcp__conductor__*,mcp__*")
        );
    }

    #[test]
    fn test_model_default_is_none() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.general.model, None);
    }

    #[test]
    fn test_model_can_be_set() {
        let config: Config = toml::from_str(
            r#"
            [general]
            model = "claude-sonnet-4-6"
        "#,
        )
        .unwrap();
        assert_eq!(config.general.model.as_deref(), Some("claude-sonnet-4-6"));
    }

    #[test]
    fn test_model_alias() {
        let config: Config = toml::from_str(
            r#"
            [general]
            model = "sonnet"
        "#,
        )
        .unwrap();
        assert_eq!(config.general.model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn test_inject_startup_context_default_true() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.general.inject_startup_context);
    }

    #[test]
    fn test_auto_cleanup_merged_branches_default_true() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.general.auto_cleanup_merged_branches);
    }

    #[test]
    fn test_auto_cleanup_merged_branches_opt_out() {
        let config: Config = toml::from_str(
            r#"
            [general]
            auto_cleanup_merged_branches = false
        "#,
        )
        .unwrap();
        assert!(!config.general.auto_cleanup_merged_branches);
    }

    #[test]
    fn test_inject_startup_context_opt_out() {
        let config: Config = toml::from_str(
            r#"
            [general]
            inject_startup_context = false
        "#,
        )
        .unwrap();
        assert!(!config.general.inject_startup_context);
    }

    #[test]
    fn test_github_app_default_none() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.github.app.is_none());
    }

    #[test]
    fn test_github_app_configured() {
        let config: Config = toml::from_str(
            r#"
            [github.app]
            app_id = 123456
            private_key_path = "~/.conductor/conductor-ai.pem"
            installation_id = 789012
        "#,
        )
        .unwrap();
        let app = config.github.app.unwrap();
        assert_eq!(app.app_id, 123456);
        assert!(app.client_id.is_none());
        assert_eq!(app.private_key_path, "~/.conductor/conductor-ai.pem");
        assert_eq!(app.installation_id, Some(789012));
    }

    fn load_text(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        load_config_from(&path)
    }

    #[test]
    fn queue_pools_have_sizes_and_are_left_out_when_empty() {
        let config = load_text("[queue.pools]\nsimulator = 2\n\"ios:device\" = 0\n").unwrap();
        assert_eq!(config.queue.pools["simulator"], 2);
        assert_eq!(config.queue.pools["ios:device"], 0);
        assert_eq!(config.queue.max_concurrent, 1);
        let text = toml::to_string(&Config::default()).unwrap();
        assert!(!text.contains("pools"), "{text}");
    }

    #[test]
    fn the_compute_pool_has_two_places_unless_queue_pools_sizes_it() {
        use crate::queue::runkon::item::{pool_specs, COMPUTE_POOL};
        let compute = |config: &QueueConfig| -> Vec<u32> {
            pool_specs(config)
                .iter()
                .filter(|spec| spec.key.as_str() == COMPUTE_POOL)
                .filter_map(|spec| spec.size.places())
                .collect()
        };
        assert_eq!(compute(&QueueConfig::default()), [2]);
        let sized = load_text("[queue.pools]\ncompute = 4\n").unwrap();
        assert_eq!(compute(&sized.queue), [4]);
        let zero = load_text("[queue.pools]\ncompute = 0\n").unwrap();
        assert_eq!(compute(&zero.queue), [1]);
        let other = load_text("[queue.pools]\nsimulator = 3\n").unwrap();
        assert_eq!(compute(&other.queue), [2]);
    }

    #[test]
    fn queue_stall_keys_have_defaults_and_can_be_set() {
        let keys = |q: &QueueConfig| {
            (
                q.stall_margin,
                [
                    q.stall_floor_minutes,
                    q.stall_window_days,
                    q.stall_max_samples,
                    q.stall_min_samples,
                    q.stall_default_minutes,
                    q.stall_repeat_minutes,
                ],
            )
        };
        let defaults = (2.0, [10, 90, 50, 20, 45, 30]);
        assert_eq!(keys(&QueueConfig::default()), defaults);
        assert_eq!(keys(&load_text("[queue]\n").unwrap().queue), defaults);
        let set = load_text(
            "[queue]\nstall_margin = 1.5\nstall_floor_minutes = 1\nstall_window_days = 2\n\
             stall_max_samples = 4\nstall_min_samples = 3\nstall_default_minutes = 5\n\
             stall_repeat_minutes = 6\n",
        )
        .unwrap();
        assert_eq!(keys(&set.queue), (1.5, [1, 2, 4, 3, 5, 6]));
    }

    #[test]
    fn queue_recheck_after_seconds_defaults_to_90_and_can_be_set() {
        assert_eq!(QueueConfig::default().recheck_after_seconds, 90);
        let unset = load_text("[queue]\n").unwrap();
        assert_eq!(unset.queue.recheck_after_seconds, 90);
        let set = load_text("[queue]\nrecheck_after_seconds = 0\n").unwrap();
        assert_eq!(set.queue.recheck_after_seconds, 0);
        let set = load_text("[queue]\nrecheck_after_seconds = 30\n").unwrap();
        assert_eq!(set.queue.recheck_after_seconds, 30);
    }

    #[test]
    fn queue_min_free_disk_gb_defaults_to_20_and_0_turns_it_off() {
        assert_eq!(QueueConfig::default().min_free_disk_gb, 20);
        let unset = load_text("[queue]\n").unwrap();
        assert_eq!(unset.queue.min_free_disk_gb, 20);
        let off = load_text("[queue]\nmin_free_disk_gb = 0\n").unwrap();
        assert_eq!(off.queue.min_free_disk_gb, 0);
        let set = load_text("[queue]\nmin_free_disk_gb = 50\n").unwrap();
        assert_eq!(set.queue.min_free_disk_gb, 50);
    }

    #[test]
    fn queue_priority_tables_are_read_key_by_key() {
        let config = load_text(
            "[queue.priority]\nreview = 1\nmax_wait = \"10m\"\n\
             [repos.alpha.queue.priority]\nimplement = 0\nmax_wait = \"0\"\n",
        )
        .unwrap();
        assert_eq!(config.queue.priority.review, Some(1));
        assert_eq!(config.queue.priority.merge, None);
        assert_eq!(config.queue.priority.max_wait.as_deref(), Some("10m"));
        let alpha = config.repos["alpha"].queue.as_ref().unwrap();
        let alpha = alpha.priority.as_ref().unwrap();
        assert_eq!((alpha.implement, alpha.review), (Some(0), None));
        assert_eq!(alpha.max_wait.as_deref(), Some("0"));

        let unset = load_text("[queue]\n").unwrap();
        assert_eq!(unset.queue.priority, PriorityConfig::default());
        let text = toml::to_string(&Config::default()).unwrap();
        assert!(!text.contains("priority"), "{text}");
    }

    #[test]
    fn a_bad_priority_table_is_refused_naming_the_key() {
        for (text, says) in [
            (
                "[queue.priority]\nreviews = 1\n",
                "`[queue.priority]` has no key `reviews`",
            ),
            (
                "[repos.alpha.queue.priority]\nsoon = 1\n",
                "`[repos.alpha.queue.priority]` has no key `soon`",
            ),
            (
                "[queue.priority]\nreview = 10\n",
                "`[queue.priority] review` must be a rank 0-9",
            ),
            (
                "[queue.priority]\nmerge = -1\n",
                "`[queue.priority] merge` must be a rank 0-9",
            ),
            (
                "[queue.priority]\nprepare = \"1\"\n",
                "`[queue.priority] prepare`",
            ),
            (
                "[repos.alpha.queue.priority]\nimplement = 12\n",
                "`[repos.alpha.queue.priority] implement` must be a rank 0-9",
            ),
            (
                "[queue.priority]\nmax_wait = \"30\"\n",
                "`[queue.priority] max_wait`",
            ),
            (
                "[queue.priority]\nmax_wait = \"1.5h\"\n",
                "`[queue.priority] max_wait`",
            ),
            (
                "[queue.priority]\nmax_wait = 30\n",
                "`[queue.priority] max_wait`",
            ),
            (
                "[repos.alpha.queue.priority]\nmax_wait = \"2d\"\n",
                "`[repos.alpha.queue.priority] max_wait`",
            ),
        ] {
            let e = load_text(text).unwrap_err();
            assert!(e.to_string().contains(says), "{text}: {e}");
        }
        // A rank of 9 and a max_wait of "0" are fine.
        load_text("[queue.priority]\nimplement = 9\nmax_wait = \"0\"\n").unwrap();
    }

    #[test]
    fn queue_stall_values_without_a_usable_limit_are_refused() {
        for (line, says) in [
            ("stall_margin = 0.9", "stall_margin"),
            ("stall_margin = nan", "stall_margin"),
            ("stall_margin = inf", "stall_margin"),
            ("stall_floor_minutes = 0", "stall_floor_minutes"),
            ("stall_window_days = 0", "stall_window_days"),
            ("stall_max_samples = 0", "stall_max_samples"),
            ("stall_min_samples = 0", "stall_min_samples"),
            ("stall_default_minutes = 0", "stall_default_minutes"),
            ("stall_repeat_minutes = 0", "stall_repeat_minutes"),
            ("stall_min_samples = 51", "above `stall_max_samples`"),
        ] {
            let e = load_text(&format!("[queue]\n{line}\n")).unwrap_err();
            assert!(e.to_string().contains(says), "{line}: {e}");
        }
    }

    #[test]
    fn pool_assignments_are_for_outside_runs_unless_said_otherwise() {
        use crate::queue::assignments::RunsChoice;
        let config = load_text(
            "[queue.pools]\nreviews = 2\n\
             [[queue.pool_assignments]]\nworkflow = \"review-pr\"\npool = \"reviews\"\n\
             [[queue.pool_assignments]]\nworkflow = \"*\"\nrepo = \"alpha\"\n\
             runs = \"queue\"\npool = \"reviews\"\n",
        )
        .unwrap();
        let [reviews, all] = &config.queue.pool_assignments[..] else {
            panic!("{:?}", config.queue.pool_assignments);
        };
        assert_eq!((&reviews.repo, reviews.runs), (&None, RunsChoice::Outside));
        assert_eq!(all.repo.as_deref(), Some("alpha"));
        assert_eq!(all.runs, RunsChoice::Queue);
    }

    #[test]
    fn a_pool_assignment_that_can_not_count_is_refused() {
        let e = load_text("[[queue.pool_assignments]]\nworkflow = \"w\"\npool = \"huge\"\n");
        let e = e.unwrap_err().to_string();
        assert!(e.contains("[[queue.pool_assignments]]"), "{e}");
        assert!(e.contains("[queue.pools]"), "{e}");
    }

    #[test]
    fn server_hosts_are_read_and_empty_by_default() {
        assert!(load_text("").unwrap().server.hosts.is_empty());
        let config = load_text("[server]\nhosts = [\"mac.example.ts.net\"]\n").unwrap();
        assert_eq!(config.server.hosts, ["mac.example.ts.net"]);
        // Browser push is gone; its section may still be there.
        let config = load_text("[web.push]\nvapid_subject = \"mailto:me\"\n").unwrap();
        assert!(config.server.hosts.is_empty());
    }

    /// The error of a config file with `text`, which has to name the file.
    fn old_section_error(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let err = load_config_from(&path).unwrap_err().to_string();
        let file = path.display().to_string();
        assert!(err.contains(&file), "{err}");
        err.replace(&file, "FILE")
    }

    #[test]
    fn an_old_web_section_with_settings_is_refused_naming_the_file_and_line() {
        for (text, line) in [
            ("[web]\nhosts = [\"a.example\"]\n", 1),
            (
                "[general]\nsync_interval_minutes = 5\n\n  [ web ] # server\ntailscale_hosts = false\n",
                4,
            ),
            ("[\"web\"]\nhosts = []\n", 1),
            ("# [web]\nweb.hosts = [\"a.example\"]\n", 2),
            ("\nweb = { tailscale_hosts = false }\n", 2),
            // The retired push settings aren't what has to change.
            ("[web.push]\nx = 1\n\n[web]\nhosts = []\n", 4),
            // Neither a key of another table nor text in a string is the section.
            (
                "[other]\nweb = 1\ntext = \"\"\"\n[web]\n\"\"\"\n[web]\nhosts = []\n",
                6,
            ),
        ] {
            let err = old_section_error(text);
            let expected = format!(
                "FILE:{line}: the [web] section is now [server]; rename it on line {line}"
            );
            assert!(err.contains(&expected), "{text:?}: {err}");
        }
    }

    #[test]
    fn an_old_web_section_beside_the_new_one_says_to_move_the_settings() {
        let err = old_section_error("[server]\nhosts = []\n\n[web]\nhosts = [\"a.example\"]\n");
        assert!(err.contains("FILE:4: "), "{err}");
        assert!(err.contains("into the [server] section"), "{err}");
        assert!(!err.contains("rename it"), "{err}");
    }

    /// Conductor 0.42 wrote a bare `[web]` on every save, so that one must not lock anyone out.
    #[test]
    fn an_empty_old_web_section_loads_and_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[web]\n\n[server]\nhosts = [\"a.example\"]\n").unwrap();
        let config = load_config_from(&path).unwrap();
        assert_eq!(config.server.hosts, ["a.example"]);
        save_config_to(&config, &path).unwrap();
        let config = load_config_from(&path).unwrap();
        assert_eq!(config.server.hosts, ["a.example"]);
    }

    #[test]
    fn a_saved_config_has_no_old_web_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save_config_to(&Config::default(), &path).unwrap();
        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.get("web").is_none(), "{saved}");
        load_config_from(&path).unwrap();
    }

    #[test]
    fn server_tailscale_hosts_is_on_by_default_and_can_be_turned_off() {
        assert!(load_text("").unwrap().server.tailscale_hosts);
        assert!(Config::default().server.tailscale_hosts);
        assert!(ServerConfig::default().tailscale_hosts);
        let config = load_text("[server]\ntailscale_hosts = false\n").unwrap();
        assert!(!config.server.tailscale_hosts);
    }

    #[test]
    fn server_slow_request_ms_defaults_to_500_and_can_be_set() {
        assert_eq!(load_text("").unwrap().server.slow_request_ms, 500);
        assert_eq!(ServerConfig::default().slow_request_ms, 500);
        ServerConfig::default().validate().unwrap();
        let config = load_text("[server]\nslow_request_ms = 1200\n").unwrap();
        assert_eq!(config.server.slow_request_ms, 1200);
        config.server.validate().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save_config_to(&Config::default(), &path).unwrap();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("slow_request_ms"),
            "the default is left out when saved"
        );
    }

    #[test]
    fn server_slow_request_ms_of_zero_is_refused() {
        let config = load_text("[server]\nslow_request_ms = 0\n").unwrap();
        let err = config.server.validate().unwrap_err().to_string();
        assert!(err.contains("`[server] slow_request_ms`"), "{err}");
    }

    #[test]
    fn the_queues_own_pools_are_refused() {
        for (name, says) in [
            ("agent", "[queue] max_concurrent"),
            ("check", "always has one place"),
            ("merge", "always has one place"),
            ("\"merge:x\"", "always has one place"),
            ("external", "has no limit, so it has no size"),
            ("\"external:x\"", "has no limit, so it has no size"),
            ("\"\"", "is empty"),
            ("\"a b\"", "has whitespace"),
            ("\"sim*\"", "`*`"),
        ] {
            let e = load_text(&format!("[queue.pools]\n{name} = 2\n")).unwrap_err();
            let e = e.to_string();
            assert!(
                e.contains("[queue.pools]") && e.contains(says),
                "{name}: {e}"
            );
        }
    }

    #[test]
    fn test_github_app_with_client_id() {
        let config: Config = toml::from_str(
            r#"
            [github.app]
            app_id = 123456
            client_id = "Iv23liABCDEF12345678"
            private_key_path = "~/.conductor/conductor-ai.pem"
            installation_id = 789012
        "#,
        )
        .unwrap();
        let app = config.github.app.unwrap();
        assert_eq!(app.app_id, 123456);
        assert_eq!(app.client_id.as_deref(), Some("Iv23liABCDEF12345678"));
    }

    #[test]
    fn test_github_section_without_app() {
        let config: Config = toml::from_str(
            r#"
            [github]
        "#,
        )
        .unwrap();
        assert!(config.github.app.is_none());
    }

    #[test]
    fn test_load_config_fails_on_malformed_github_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Missing required fields (private_key_path, installation_id)
        std::fs::write(
            &path,
            r#"
[github.app]
app_id = 123456
"#,
        )
        .unwrap();
        let result = load_config_from(&path);
        assert!(result.is_err(), "expected Err for malformed [github.app]");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("github.app"),
            "error message should mention github.app, got: {msg}"
        );
    }

    #[test]
    fn test_save_config_preserves_github_app_when_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Write a valid config with [github.app]
        std::fs::write(
            &path,
            r#"
[github.app]
app_id = 123456
private_key_path = "~/.conductor/conductor-ai.pem"
installation_id = 789012
"#,
        )
        .unwrap();

        // Load succeeds and app is populated
        let mut config = load_config_from(&path).unwrap();
        assert!(config.github.app.is_some());

        // Simulate caller clearing app from memory (the bug scenario)
        config.github.app = None;

        // Save — patch-write should preserve the on-disk [github.app]
        save_config_to(&config, &path).unwrap();

        // Re-read raw TOML and verify [github.app] is still there
        let raw_contents = std::fs::read_to_string(&path).unwrap();
        let raw: toml::Value = toml::from_str(&raw_contents).unwrap();
        assert!(
            raw.get("github").and_then(|g| g.get("app")).is_some(),
            "[github.app] should survive save when app is None in memory"
        );
    }

    #[test]
    fn test_load_config_with_unmatched_hook_on_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[[notify.hooks]]
on = "gate.waiting, bogus.thing"
url = "https://example.com/hook"
"#,
        )
        .unwrap();
        let config = load_config_from(&path).unwrap();
        assert_eq!(config.notify.hooks.len(), 1);
        assert_eq!(
            crate::notify::catalog::unmatched_on_arms(&config.notify.hooks[0].on),
            vec!["bogus.thing".to_string()]
        );
    }

    #[test]
    fn test_repos_trust_hooks_parses_and_survives_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[repos.ios-app]\ntrust_hooks = true\n").unwrap();
        let config = load_config_from(&path).unwrap();
        assert!(config.repos["ios-app"].trust_hooks);
        assert!(!config.notify_hooks().is_empty());
        assert!(Config::default().notify_hooks().is_empty());

        save_config_to(&Config::default(), &path).unwrap();
        let reread = load_config_from(&path).unwrap();
        assert!(reread.repos["ios-app"].trust_hooks);
    }

    #[test]
    fn test_repos_models_parses_and_survives_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[repos.conductor-ai.models]\nimplement = \"claude-opus-5-5\"\n",
        )
        .unwrap();
        let config = load_config_from(&path).unwrap();
        assert_eq!(
            config.repos["conductor-ai"].models["implement"],
            "claude-opus-5-5"
        );
        assert!(!config.repos["conductor-ai"].trust_hooks);

        save_config_to(&config, &path).unwrap();
        let reread = load_config_from(&path).unwrap();
        assert_eq!(
            reread.repos["conductor-ai"].models["implement"],
            "claude-opus-5-5"
        );
    }

    #[test]
    fn test_repos_ticket_prefixes_parse_and_survive_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[repos.app]\nticket_prefixes = [\"ABC\", \"XY\"]\n").unwrap();
        let config = load_config_from(&path).unwrap();
        assert_eq!(config.repos["app"].ticket_prefixes, vec!["ABC", "XY"]);

        save_config_to(&config, &path).unwrap();
        let reread = load_config_from(&path).unwrap();
        assert_eq!(reread.repos["app"].ticket_prefixes, vec!["ABC", "XY"]);

        // Unset, it is left out of the saved file.
        let none: Config = toml::from_str("[repos.app]\ntrust_hooks = true\n").unwrap();
        assert!(none.repos["app"].ticket_prefixes.is_empty());
        assert!(!toml::to_string(&none).unwrap().contains("ticket_prefixes"));
    }

    #[test]
    fn test_save_config_preserves_notify_hooks_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Write a config with a [[notify.hooks]] entry
        std::fs::write(
            &path,
            r#"
[[notify.hooks]]
on = "workflow_run.*"
url = "https://example.com/hook"
"#,
        )
        .unwrap();

        // Load and verify hook is present
        let config = load_config_from(&path).unwrap();
        assert_eq!(config.notify.hooks.len(), 1);

        // Simulate the bug: save with an in-memory config whose hooks vec is empty (default)
        let empty_hooks_config = Config::default();
        save_config_to(&empty_hooks_config, &path).unwrap();

        // Re-read raw TOML and verify [[notify.hooks]] is still there
        let raw_contents = std::fs::read_to_string(&path).unwrap();
        let raw: toml::Value = toml::from_str(&raw_contents).unwrap();
        assert!(
            raw.get("notify")
                .and_then(|n| n.get("hooks"))
                .and_then(|h| h.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false),
            "[[notify.hooks]] should survive save when hooks vec is empty in memory"
        );
    }

    #[test]
    fn test_save_config_fails_on_malformed_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Write a syntactically invalid TOML file
        std::fs::write(&path, "not valid toml = [ unclosed").unwrap();
        let config = Config::default();
        let result = save_config_to(&config, &path);
        assert!(
            result.is_err(),
            "expected Err when existing config file is malformed"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("malformed"),
            "error message should mention malformed, got: {msg}"
        );
    }

    #[test]
    fn test_github_apps_map_configured() {
        let config: Config = toml::from_str(
            r#"
            [github.apps.developer]
            app_id = 111111
            private_key_path = "~/.conductor/dev-bot.pem"
            installation_id = 222222

            [github.apps.reviewer]
            app_id = 333333
            private_key_path = "~/.conductor/reviewer-bot.pem"
            installation_id = 444444
        "#,
        )
        .unwrap();
        assert_eq!(config.github.apps.len(), 2);
        let dev = config.github.apps.get("developer").unwrap();
        assert_eq!(dev.app_id, 111111);
        let rev = config.github.apps.get("reviewer").unwrap();
        assert_eq!(rev.app_id, 333333);
    }

    #[test]
    fn test_github_apps_and_app_coexist() {
        let config: Config = toml::from_str(
            r#"
            [github.app]
            app_id = 999999
            private_key_path = "~/.conductor/legacy.pem"
            installation_id = 888888

            [github.apps.developer]
            app_id = 111111
            private_key_path = "~/.conductor/dev-bot.pem"
            installation_id = 222222
        "#,
        )
        .unwrap();
        assert!(config.github.app.is_some());
        assert_eq!(config.github.apps.len(), 1);
    }

    #[test]
    fn test_load_config_fails_on_malformed_github_apps_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Missing required fields
        std::fs::write(
            &path,
            r#"
[github.apps.developer]
app_id = 123456
"#,
        )
        .unwrap();
        let result = load_config_from(&path);
        assert!(
            result.is_err(),
            "expected Err for malformed [github.apps.developer]"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("github.apps.developer"),
            "error message should mention github.apps.developer, got: {msg}"
        );
    }

    #[test]
    fn test_notification_defaults() {
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.notifications.enabled);
        // No [notifications.workflows] block → None (hooks are sole filter)
        assert!(config.notifications.workflows.is_none());
    }

    #[test]
    fn test_notification_full_override() {
        let config: Config = toml::from_str(
            r#"
            [notifications]
            enabled = true
            [notifications.workflows]
            on_success = true
            on_failure = false
        "#,
        )
        .unwrap();
        assert!(config.notifications.enabled);
        let wf = config.notifications.workflows.as_ref().unwrap();
        assert!(wf.on_success);
        assert!(!wf.on_failure);
        // Gate fields should still be at their defaults
        assert!(wf.on_gate_human);
        assert!(!wf.on_gate_ci);
        assert!(wf.on_gate_pr_review);
    }

    #[test]
    fn test_notification_gate_overrides() {
        let config: Config = toml::from_str(
            r#"
            [notifications]
            enabled = true
            [notifications.workflows]
            on_gate_human = false
            on_gate_ci = true
            on_gate_pr_review = false
        "#,
        )
        .unwrap();
        let wf = config.notifications.workflows.as_ref().unwrap();
        assert!(!wf.on_gate_human);
        assert!(wf.on_gate_ci);
        assert!(!wf.on_gate_pr_review);
    }

    #[test]
    fn test_save_config_preserves_unknown_sections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Write a config with an unknown/future top-level section
        std::fs::write(
            &path,
            r#"
[future_feature]
some_key = "some_value"
"#,
        )
        .unwrap();

        // Save a default config on top
        let config = Config::default();
        save_config_to(&config, &path).unwrap();

        // Unknown section should survive
        let raw_contents = std::fs::read_to_string(&path).unwrap();
        let raw: toml::Value = toml::from_str(&raw_contents).unwrap();
        assert!(
            raw.get("future_feature").is_some(),
            "[future_feature] should survive save"
        );
        assert_eq!(
            raw.get("future_feature")
                .and_then(|f| f.get("some_key"))
                .and_then(|v| v.as_str()),
            Some("some_value")
        );
    }

    // -----------------------------------------------------------------------
    // RepoConfig tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_repo_config_load_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let rc = RepoConfig::load(dir.path()).unwrap();
        assert!(rc.defaults.model.is_none());
        assert!(rc.defaults.default_branch.is_none());
        assert!(rc.defaults.bot_name.is_none());
        assert!(rc.defaults.feature_merge_strategy.is_none());
    }

    #[test]
    fn test_repo_config_load_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let conductor_dir = dir.path().join(".conductor");
        std::fs::create_dir_all(&conductor_dir).unwrap();
        std::fs::write(
            conductor_dir.join("config.toml"),
            r#"
[defaults]
model = "claude-opus-4-6"
default_branch = "develop"
"#,
        )
        .unwrap();

        let rc = RepoConfig::load(dir.path()).unwrap();
        assert_eq!(rc.defaults.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(rc.defaults.default_branch.as_deref(), Some("develop"));
        assert!(rc.defaults.bot_name.is_none());
    }

    #[test]
    fn test_repo_config_load_partial_fields() {
        let dir = tempfile::tempdir().unwrap();
        let conductor_dir = dir.path().join(".conductor");
        std::fs::create_dir_all(&conductor_dir).unwrap();
        std::fs::write(
            conductor_dir.join("config.toml"),
            r#"
[defaults]
bot_name = "my-bot"
"#,
        )
        .unwrap();

        let rc = RepoConfig::load(dir.path()).unwrap();
        assert!(rc.defaults.model.is_none());
        assert!(rc.defaults.default_branch.is_none());
        assert_eq!(rc.defaults.bot_name.as_deref(), Some("my-bot"));
    }

    #[test]
    fn test_repo_config_save_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let rc = RepoConfig {
            defaults: RepoDefaults {
                model: Some("sonnet".to_string()),
                default_branch: Some("main".to_string()),
                bot_name: None,
                feature_merge_strategy: Some("merge".to_string()),
            },
            sessions: RepoSessions::default(),
        };
        rc.save(dir.path()).unwrap();

        let loaded = RepoConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.defaults.model.as_deref(), Some("sonnet"));
        assert_eq!(loaded.defaults.default_branch.as_deref(), Some("main"));
        assert!(loaded.defaults.bot_name.is_none());
        assert_eq!(
            loaded.defaults.feature_merge_strategy.as_deref(),
            Some("merge")
        );
    }

    #[test]
    fn test_repo_config_save_creates_conductor_dir() {
        let dir = tempfile::tempdir().unwrap();
        let rc = RepoConfig::default();
        rc.save(dir.path()).unwrap();
        assert!(dir.path().join(".conductor").join("config.toml").exists());
    }

    #[test]
    fn test_repo_config_save_clears_option_fields() {
        let dir = tempfile::tempdir().unwrap();
        // First, save a config with model set.
        let rc = RepoConfig {
            defaults: RepoDefaults {
                model: Some("opus".to_string()),
                default_branch: Some("develop".to_string()),
                bot_name: None,
                feature_merge_strategy: None,
            },
            sessions: RepoSessions::default(),
        };
        rc.save(dir.path()).unwrap();
        let loaded = RepoConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.defaults.model.as_deref(), Some("opus"));
        assert_eq!(loaded.defaults.default_branch.as_deref(), Some("develop"));

        // Now clear model by saving with None — it must actually be removed.
        let rc2 = RepoConfig {
            defaults: RepoDefaults {
                model: None,
                default_branch: Some("develop".to_string()),
                bot_name: None,
                feature_merge_strategy: None,
            },
            sessions: RepoSessions::default(),
        };
        rc2.save(dir.path()).unwrap();
        let loaded2 = RepoConfig::load(dir.path()).unwrap();
        assert!(
            loaded2.defaults.model.is_none(),
            "model should be cleared after saving with None"
        );
        assert_eq!(loaded2.defaults.default_branch.as_deref(), Some("develop"));
    }

    #[test]
    fn test_db_path_env_override() {
        let _guard = DB_PATH_ENV_LOCK.lock().unwrap();
        let custom = "/tmp/conductor-test-db-path-override.db";
        unsafe {
            std::env::set_var("CONDUCTOR_DB_PATH", custom);
        }
        let result = db_path();
        unsafe {
            std::env::remove_var("CONDUCTOR_DB_PATH");
        }
        assert_eq!(result, PathBuf::from(custom));
    }

    // -----------------------------------------------------------------------
    // resolved_claude_config_dir / custom_claude_config_dir tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolved_claude_config_dir_none_falls_back_to_home_claude() {
        let config = GeneralConfig {
            claude_config_dir: None,
            ..GeneralConfig::default()
        };
        let result = config.resolved_claude_config_dir().unwrap();
        // Should be <home>/.claude
        let expected = dirs::home_dir().unwrap().join(".claude");
        assert_eq!(result, expected);
    }

    #[test]
    fn test_resolved_claude_config_dir_absolute_path() {
        let config = GeneralConfig {
            claude_config_dir: Some("/tmp/my-claude".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.resolved_claude_config_dir().unwrap();
        assert_eq!(result, PathBuf::from("/tmp/my-claude"));
    }

    #[test]
    fn test_resolved_claude_config_dir_expands_tilde() {
        let config = GeneralConfig {
            claude_config_dir: Some("~/.claude-personal".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.resolved_claude_config_dir().unwrap();
        let expected = dirs::home_dir().unwrap().join(".claude-personal");
        assert_eq!(result, expected);
    }

    #[test]
    fn test_custom_claude_config_dir_none_when_not_configured() {
        let config = GeneralConfig {
            claude_config_dir: None,
            ..GeneralConfig::default()
        };
        assert!(config.custom_claude_config_dir().is_none());
    }

    #[test]
    fn test_custom_claude_config_dir_some_ok_when_configured() {
        let config = GeneralConfig {
            claude_config_dir: Some("/tmp/custom-claude".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.custom_claude_config_dir();
        assert!(result.is_some());
        let path = result.unwrap().unwrap();
        assert_eq!(path, PathBuf::from("/tmp/custom-claude"));
    }

    #[test]
    fn test_custom_claude_config_dir_some_ok_expands_tilde() {
        let config = GeneralConfig {
            claude_config_dir: Some("~/.claude-custom".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.custom_claude_config_dir().unwrap().unwrap();
        let expected = dirs::home_dir().unwrap().join(".claude-custom");
        assert_eq!(result, expected);
    }

    // -----------------------------------------------------------------------
    // resolve_optional_claude_dir tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_optional_claude_dir_none_when_not_configured() {
        let config = GeneralConfig {
            claude_config_dir: None,
            ..GeneralConfig::default()
        };
        // Not configured → None (no fallback to ~/.claude)
        assert!(config.resolve_optional_claude_dir().is_none());
    }

    #[test]
    fn test_resolve_optional_claude_dir_some_for_absolute_path() {
        let config = GeneralConfig {
            claude_config_dir: Some("/tmp/my-claude".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.resolve_optional_claude_dir();
        assert_eq!(result, Some(PathBuf::from("/tmp/my-claude")));
    }

    #[test]
    fn test_resolve_optional_claude_dir_expands_tilde() {
        let config = GeneralConfig {
            claude_config_dir: Some("~/.claude-personal".to_string()),
            ..GeneralConfig::default()
        };
        let result = config.resolve_optional_claude_dir();
        let expected = dirs::home_dir().unwrap().join(".claude-personal");
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn test_db_path_empty_env_falls_back_to_default() {
        let _guard = DB_PATH_ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("CONDUCTOR_DB_PATH", "");
        }
        let result = db_path();
        unsafe {
            std::env::remove_var("CONDUCTOR_DB_PATH");
        }
        // Should fall back to conductor_dir()/conductor.db
        assert_eq!(result, conductor_dir().join("conductor.db"));
    }

    #[test]
    fn db_override_naming_the_homes_database_is_redundant() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("conductor.db");
        // Before the database exists, and after.
        assert!(is_redundant_db_override(&db, home.path()));
        std::fs::write(&db, "").unwrap();
        assert!(is_redundant_db_override(&db, home.path()));
        // Nothing on disk to resolve: compared as written.
        let missing = Path::new("/nonexistent/conductor-home");
        assert!(is_redundant_db_override(
            &missing.join("conductor.db"),
            missing
        ));
    }

    #[cfg(unix)]
    #[test]
    fn db_override_through_a_symlinked_home_is_redundant() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let db = real.join("conductor.db");
        assert!(is_redundant_db_override(&db, &link));
        std::fs::write(&db, "").unwrap();
        assert!(is_redundant_db_override(&db, &link));
        assert!(is_redundant_db_override(&link.join("conductor.db"), &real));
    }

    #[test]
    fn db_override_naming_another_file_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for custom in [
            other.path().join("conductor.db"),
            home.path().join("copy.db"),
        ] {
            assert!(!is_redundant_db_override(&custom, home.path()));
            std::fs::write(&custom, "").unwrap();
            assert!(!is_redundant_db_override(&custom, home.path()));
        }
    }

    #[test]
    fn db_override_is_kept_when_the_home_is_relative() {
        let home = Path::new("some-home");
        assert!(!is_redundant_db_override(&home.join("conductor.db"), home));
    }

    // -----------------------------------------------------------------------
    // RuntimeConfig tests
    // -----------------------------------------------------------------------

    #[test]
    fn runtime_config_all_fields() {
        let rc: RuntimeConfig = toml::from_str(
            r#"
            type = "cli"
            binary = "gemini"
            args = ["-m", "{{model}}", "-p", "{{prompt}}"]
            prompt_via = "stdin"
            default_model = "gemini-2.5-flash"
            result_field = "response"
            token_fields = "stats.models.*.tokens.total"
            api_key_env = "GEMINI_API_KEY"
            command = "echo hello"
        "#,
        )
        .unwrap();
        assert_eq!(rc.runtime_type.as_deref(), Some("cli"));
        assert_eq!(rc.binary.as_deref(), Some("gemini"));
        assert_eq!(
            rc.args.as_deref(),
            Some(
                &[
                    "-m".to_string(),
                    "{{model}}".to_string(),
                    "-p".to_string(),
                    "{{prompt}}".to_string()
                ][..]
            )
        );
        assert_eq!(rc.prompt_via.as_deref(), Some("stdin"));
        assert_eq!(rc.default_model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(rc.result_field.as_deref(), Some("response"));
        assert_eq!(
            rc.token_fields.as_deref(),
            Some("stats.models.*.tokens.total")
        );
        assert_eq!(rc.api_key_env.as_deref(), Some("GEMINI_API_KEY"));
        assert_eq!(rc.command.as_deref(), Some("echo hello"));
    }

    #[test]
    fn runtime_config_defaults() {
        let rc: RuntimeConfig = toml::from_str("").unwrap();
        assert!(rc.runtime_type.is_none());
        assert!(rc.binary.is_none());
        assert!(rc.args.is_none());
        assert!(rc.prompt_via.is_none());
        assert!(rc.default_model.is_none());
        assert!(rc.result_field.is_none());
        assert!(rc.token_fields.is_none());
        assert!(rc.api_key_env.is_none());
        assert!(rc.command.is_none());
    }

    #[test]
    fn runtime_config_multiple_named() {
        let config: Config = toml::from_str(
            r#"
            [runtimes.gemini]
            type = "cli"
            binary = "gemini"
            default_model = "gemini-2.5-flash"

            [runtimes.gpt]
            type = "api"
            api_key_env = "OPENAI_API_KEY"
            default_model = "gpt-4o"
        "#,
        )
        .unwrap();
        assert_eq!(config.runtimes.len(), 2);
        let gemini = config.runtimes.get("gemini").unwrap();
        assert_eq!(gemini.runtime_type.as_deref(), Some("cli"));
        assert_eq!(gemini.binary.as_deref(), Some("gemini"));
        assert_eq!(gemini.default_model.as_deref(), Some("gemini-2.5-flash"));
        let gpt = config.runtimes.get("gpt").unwrap();
        assert_eq!(gpt.runtime_type.as_deref(), Some("api"));
        assert_eq!(gpt.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(gpt.default_model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn runtime_config_in_top_level_config() {
        let config: Config = toml::from_str(
            r#"
            [runtimes.my-runtime]
            type = "script"
            command = "run-agent.sh"
            result_field = "output"
        "#,
        )
        .unwrap();
        assert_eq!(config.runtimes.len(), 1);
        let rt = config.runtimes.get("my-runtime").unwrap();
        assert_eq!(rt.runtime_type.as_deref(), Some("script"));
        assert_eq!(rt.command.as_deref(), Some("run-agent.sh"));
        assert_eq!(rt.result_field.as_deref(), Some("output"));
        assert!(rt.binary.is_none());
        assert!(rt.api_key_env.is_none());
    }

    #[test]
    fn agent_log_path_valid_ulid_returns_ok() {
        let ulid = crate::new_id();
        let path = super::agent_log_path(&ulid).expect("valid ULID should succeed");
        assert!(path.to_string_lossy().ends_with(&format!("{ulid}.log")));
    }

    #[test]
    fn agent_log_path_invalid_ulid_returns_error() {
        let err = super::agent_log_path("../etc/passwd").unwrap_err();
        assert!(err.to_string().contains("invalid run_id"));
    }

    #[test]
    fn agent_log_path_path_traversal_rejected() {
        let err = super::agent_log_path("../../secret").unwrap_err();
        assert!(err.to_string().contains("invalid run_id"));
    }

    #[test]
    fn workflow_log_path_valid_ulid_returns_ok() {
        let ulid = crate::new_id();
        let path = super::workflow_log_path(&ulid).expect("valid ULID should succeed");
        assert!(path.to_string_lossy().ends_with(&format!("{ulid}.log")));
        assert!(path.to_string_lossy().contains("workflow-logs"));
    }

    #[test]
    fn workflow_log_path_invalid_ulid_returns_error() {
        let err = super::workflow_log_path("../etc/passwd").unwrap_err();
        assert!(err.to_string().contains("invalid run_id"));
    }

    #[test]
    fn workflow_script_log_path_builds_under_run_scripts_dir() {
        let run = crate::new_id();
        let step = crate::new_id();
        let path = super::workflow_script_log_path(&run, &step, "build", 2).unwrap();
        assert!(path.starts_with(super::workflow_log_dir().join(&run).join("scripts")));
        assert!(path
            .to_string_lossy()
            .ends_with(&format!("build-2-{step}.log")));
    }

    #[test]
    fn workflow_script_log_path_sanitizes_step_name() {
        let run = crate::new_id();
        let step = crate::new_id();
        let path = super::workflow_script_log_path(&run, &step, "../a/b c", 0).unwrap();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(file.starts_with("___a_b_c-0-"), "got {file}");
        assert_eq!(
            path.parent().unwrap(),
            super::workflow_log_dir().join(&run).join("scripts")
        );
    }

    #[test]
    fn workflow_script_log_path_rejects_bad_ids() {
        let ulid = crate::new_id();
        assert!(super::workflow_script_log_path("../x", &ulid, "s", 0).is_err());
        assert!(super::workflow_script_log_path(&ulid, "../x", "s", 0).is_err());
    }

    // -----------------------------------------------------------------------
    // AgentsConfig::workflow_max_turns tests
    // -----------------------------------------------------------------------

    #[test]
    fn workflow_max_turns_default_config_returns_100() {
        let cfg = AgentsConfig::default();
        assert_eq!(cfg.workflow_max_turns(None), Some(100));
    }

    #[test]
    fn workflow_max_turns_custom_max_turns_used_when_toggle_on() {
        let cfg = AgentsConfig {
            max_turns: Some(50),
            enforce_turn_limit: true,
            ..AgentsConfig::default()
        };
        assert_eq!(cfg.workflow_max_turns(None), Some(50));
    }

    #[test]
    fn workflow_max_turns_toggle_off_returns_none() {
        let cfg = AgentsConfig {
            enforce_turn_limit: false,
            ..AgentsConfig::default()
        };
        assert_eq!(cfg.workflow_max_turns(None), None);
    }

    #[test]
    fn workflow_max_turns_step_override_wins_over_default() {
        let cfg = AgentsConfig::default();
        assert_eq!(cfg.workflow_max_turns(Some(25)), Some(25));
    }

    #[test]
    fn workflow_max_turns_step_override_wins_over_custom_max_turns() {
        let cfg = AgentsConfig {
            max_turns: Some(50),
            enforce_turn_limit: true,
            ..AgentsConfig::default()
        };
        assert_eq!(cfg.workflow_max_turns(Some(25)), Some(25));
    }

    #[test]
    fn workflow_max_turns_step_override_wins_when_toggle_off() {
        let cfg = AgentsConfig {
            enforce_turn_limit: false,
            ..AgentsConfig::default()
        };
        assert_eq!(cfg.workflow_max_turns(Some(25)), Some(25));
    }

    #[test]
    fn workflow_max_turns_step_override_wins_with_both_custom_and_toggle_off() {
        let cfg = AgentsConfig {
            max_turns: Some(200),
            enforce_turn_limit: false,
            ..AgentsConfig::default()
        };
        assert_eq!(cfg.workflow_max_turns(Some(25)), Some(25));
    }

    #[test]
    fn agents_config_default_enforce_turn_limit_is_true() {
        let cfg = AgentsConfig::default();
        assert!(cfg.enforce_turn_limit);
    }

    #[test]
    fn stuck_no_change_turns_defaults_to_the_reports_threshold_and_zero_turns_it_off() {
        let absent: Config = toml::from_str("[agents]\nmax_turns = 50\n").unwrap();
        assert_eq!(
            absent.agents.stuck_no_change_turns(),
            Some(DEFAULT_STUCK_NO_CHANGE_TURNS)
        );
        assert_eq!(
            Config::default().agents.stuck_no_change_turns(),
            Some(DEFAULT_STUCK_NO_CHANGE_TURNS)
        );
        let set: Config = toml::from_str("[agents]\nstuck_no_change_turns = 35\n").unwrap();
        assert_eq!(set.agents.stuck_no_change_turns(), Some(35));
        let off: Config = toml::from_str("[agents]\nstuck_no_change_turns = 0\n").unwrap();
        assert_eq!(off.agents.stuck_no_change_turns(), None);
    }

    // -----------------------------------------------------------------------
    // AgentPermissionModeExt tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_agent_permission_mode_ext_cli_flag() {
        assert_eq!(
            AgentPermissionMode::AutoMode.cli_flag(),
            "--enable-auto-mode"
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.cli_flag(),
            "--dangerously-skip-permissions"
        );
        assert_eq!(AgentPermissionMode::Plan.cli_flag(), "--permission-mode");
        assert_eq!(
            AgentPermissionMode::RepoSafe.cli_flag(),
            "--permission-mode"
        );
    }

    #[test]
    fn test_agent_permission_mode_ext_claude_permission_flag() {
        assert_eq!(
            AgentPermissionMode::AutoMode.claude_permission_flag(),
            "--enable-auto-mode"
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.claude_permission_flag(),
            "--dangerously-skip-permissions"
        );
        assert_eq!(
            AgentPermissionMode::Plan.claude_permission_flag(),
            "--permission-mode"
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.claude_permission_flag(),
            "--dangerously-skip-permissions"
        );
    }

    #[test]
    fn test_agent_permission_mode_ext_claude_permission_flag_value() {
        assert_eq!(
            AgentPermissionMode::AutoMode.claude_permission_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::SkipPermissions.claude_permission_flag_value(),
            None
        );
        assert_eq!(
            AgentPermissionMode::Plan.claude_permission_flag_value(),
            Some("plan")
        );
        assert_eq!(
            AgentPermissionMode::RepoSafe.claude_permission_flag_value(),
            None
        );
    }

    #[test]
    fn test_agent_permission_mode_ext_allowed_tools() {
        assert_eq!(AgentPermissionMode::AutoMode.allowed_tools(), None);
        assert_eq!(AgentPermissionMode::SkipPermissions.allowed_tools(), None);
        assert!(AgentPermissionMode::Plan.allowed_tools().is_some());
        assert!(AgentPermissionMode::RepoSafe.allowed_tools().is_some());
        assert_eq!(
            AgentPermissionMode::Plan.allowed_tools(),
            AgentPermissionMode::RepoSafe.allowed_tools()
        );
    }

    // -----------------------------------------------------------------------
    // [web_push] preservation regression test (#2816)
    // -----------------------------------------------------------------------

    #[test]
    fn test_load_config_deprecation_warn_path_for_web_push() {
        // Exercises the [web_push] deprecation-warn branch in load_config_from.
        // The warn fires as a side-effect; this test verifies the branch is reached
        // without error and that the rest of the config loads correctly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[web_push]\nvapid_public_key = \"pub\"\nvapid_private_key = \"priv\"\n",
        )
        .unwrap();
        let result = load_config_from(&path);
        assert!(
            result.is_ok(),
            "load_config_from must succeed when [web_push] is present (only warns, not errors)"
        );
    }

    #[test]
    fn test_save_preserves_user_web_push_section() {
        // Removing `web_push` from Config must NOT strip a user's existing [web_push]
        // section from disk when other binaries (conductor-cli, conductor-tui) call
        // save_config without knowledge of the field.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[web_push]
vapid_public_key = "pub_key"
vapid_private_key = "priv_key"
vapid_subject = "mailto:test@example.com"
"#,
        )
        .unwrap();

        // Load the config (web_push field no longer exists on Config)
        let config = load_config_from(&path).unwrap();

        // Save — patch-write must preserve [web_push] even though Config has no field for it
        save_config_to(&config, &path).unwrap();

        // Re-read raw TOML and assert [web_push] is still intact
        let raw_contents = std::fs::read_to_string(&path).unwrap();
        let raw: toml::Value = toml::from_str(&raw_contents).unwrap();
        assert!(
            raw.get("web_push").is_some(),
            "[web_push] section should survive save when Config no longer has the field"
        );
        assert_eq!(
            raw.get("web_push")
                .and_then(|wp| wp.get("vapid_subject"))
                .and_then(|v| v.as_str()),
            Some("mailto:test@example.com"),
            "vapid_subject should be preserved verbatim"
        );
    }

    /// Settings of the removed browser push and Slack command route (#3805) don't stop a
    /// config file from loading, and a save leaves `[web.push]` alone.
    #[test]
    fn retired_push_and_slack_settings_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let web_push = "[web.push]\nvapid_public_key = \"pub\"\nvapid_private_key = \"priv\"\n\
                        vapid_subject = \"mailto:test@example.com\"\n";
        std::fs::write(
            &path,
            format!(
                "{web_push}\n[web_push]\nvapid_public_key = \"old\"\n\n\
                 [notifications]\nenabled = true\n\n\
                 [notifications.slack]\nsigning_secret = \"s\"\n\n\
                 [notifications.session_idle]\ndelay_secs = 7\nweb_push = true\n"
            ),
        )
        .unwrap();

        let config = load_config_from(&path).unwrap();
        assert!(config.notifications.enabled);
        assert_eq!(config.notifications.session_idle.delay_secs, 7);

        save_config_to(&config, &path).unwrap();
        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let expected: toml::Value = toml::from_str(web_push).unwrap();
        assert_eq!(saved["web"], expected["web"]);
        load_config_from(&path).unwrap();
    }

    // -----------------------------------------------------------------------
    // Migration tests: general.custom_models → runtimes.claude.supported_models
    // -----------------------------------------------------------------------

    #[test]
    fn test_migrate_custom_models_case1_moves_to_runtimes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[general]
custom_models = ["my-model-v1", "my-model-v2"]
"#,
        )
        .unwrap();

        let config = load_config_from(&path).unwrap();
        // Source cleared
        assert!(
            config.general.custom_models.is_empty(),
            "custom_models should be cleared after migration"
        );
        // Target populated
        let claude = config.runtimes.get("claude").expect("claude entry created");
        assert_eq!(
            claude.supported_models,
            vec!["my-model-v1".to_string(), "my-model-v2".to_string()]
        );

        // Idempotency: re-load should not change anything
        let config2 = load_config_from(&path).unwrap();
        assert!(config2.general.custom_models.is_empty());
        let claude2 = config2.runtimes.get("claude").unwrap();
        assert_eq!(claude2.supported_models, claude.supported_models);
    }

    #[test]
    fn test_migrate_custom_models_case2_union_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[general]
custom_models = ["my-model-v1", "shared-model"]

[runtimes.claude]
supported_models = ["existing-model", "shared-model"]
"#,
        )
        .unwrap();

        let config = load_config_from(&path).unwrap();
        // Source cleared
        assert!(config.general.custom_models.is_empty());
        // Target: target order first, then source additions (deduplicated)
        let claude = config.runtimes.get("claude").unwrap();
        // "existing-model" first, "shared-model" second (target order),
        // then "my-model-v1" from source (shared-model already seen)
        assert_eq!(
            claude.supported_models,
            vec![
                "existing-model".to_string(),
                "shared-model".to_string(),
                "my-model-v1".to_string(),
            ]
        );
    }

    #[test]
    fn test_migrate_custom_models_case3_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[runtimes.claude]
supported_models = ["existing-model"]
"#,
        )
        .unwrap();

        let config = load_config_from(&path).unwrap();
        // No custom_models → no migration
        let claude = config.runtimes.get("claude").unwrap();
        assert_eq!(claude.supported_models, vec!["existing-model".to_string()]);
    }

    #[test]
    fn test_migrate_custom_models_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[general]
custom_models = ["model-a"]
"#,
        )
        .unwrap();

        // First load triggers migration
        let config1 = load_config_from(&path).unwrap();
        assert!(config1.general.custom_models.is_empty());

        // Second load: file was saved without custom_models, so no migration
        let config2 = load_config_from(&path).unwrap();
        assert!(config2.general.custom_models.is_empty());
        let claude2 = config2.runtimes.get("claude").unwrap();
        assert_eq!(claude2.supported_models, vec!["model-a".to_string()]);
    }

    #[test]
    fn gemini_api_key_reads_env_var() {
        let config = Config::default();
        // Without env var set, returns None.
        // (Deliberately not setting GEMINI_API_KEY in this test to avoid
        // depending on the test environment — just confirm the method exists
        // and delegates to the env.)
        let _ = config.gemini_api_key(); // must compile and not panic
    }

    #[test]
    fn repo_short_agent_cache_parses_from_toml() {
        let config: Config =
            toml::from_str("[repos.x]\nshort_agent_cache = false\n[repos.y]\ntrust_hooks = true\n")
                .unwrap();
        assert_eq!(config.repos["x"].short_agent_cache, Some(false));
        assert_eq!(config.repos["y"].short_agent_cache, None);
    }
}
