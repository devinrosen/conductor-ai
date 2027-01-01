use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use runkon_flow::traits::run_context::RunContext;
use runkon_flow::traits::script_env_provider::ScriptEnvProvider;

use crate::config::Config;
use crate::github_app::{resolve_named_app_token, TokenResolution};

/// Conductor-specific script env provider.
///
/// Composes:
///
/// 1. A `PATH` that prepends `conductor_bin_dir` and any extra plugin
///    directories in front of the inherited `PATH`, so script steps can
///    invoke the `conductor` binary without it needing to be on the user's
///    `$PATH`.
/// 2. A `GH_TOKEN` env var resolved from the workflow step's `as = "..."`
///    directive (or the workflow-level default bot), so `gh` calls in the
///    script run as that GitHub App identity rather than the conductor
///    user. Falls back to the user's `gh` credentials when no bot is
///    requested or token resolution fails.
/// 3. The pipeline layer roots: `CONDUCTOR_PIPELINE_REPO` (the run's lookup
///    repo root plus its config dir, e.g. `<repo>/.conductor`) and, when the
///    run resolved a pinned base, `CONDUCTOR_PIPELINE_BASE` (the base cache's
///    config dir). Scripts find sibling libraries through them (`lib-path.sh`).
/// 4. `CONDUCTOR_BRANCH_BUILD`, when the queue gave the run a build of its base branch (#4752):
///    `lib-pipeline-conductor.sh` and `verify.sh` ask it first for `conductor pipeline …`.
/// 5. The git settings without those that refuse an agent's push (#4786), when the workflow was
///    started by such an agent and inherited them: script steps push.
pub(crate) struct ConductorScriptEnvProvider {
    conductor_bin_dir: Option<std::path::PathBuf>,
    extra_plugin_dirs: Vec<String>,
    config: Arc<Config>,
    owner: Option<String>,
    branch_build: Option<PathBuf>,
}

impl ConductorScriptEnvProvider {
    pub(crate) fn new(
        conductor_bin_dir: Option<std::path::PathBuf>,
        extra_plugin_dirs: Vec<String>,
        config: Arc<Config>,
        owner: Option<String>,
    ) -> Self {
        Self {
            conductor_bin_dir,
            extra_plugin_dirs,
            config,
            owner,
            branch_build: None,
        }
    }

    /// With `branch_build` exported as `CONDUCTOR_BRANCH_BUILD` on every script step.
    pub(crate) fn with_branch_build(mut self, branch_build: Option<PathBuf>) -> Self {
        self.branch_build = branch_build;
        self
    }

    /// [`ScriptEnvProvider::env`], with `inherited` reading this process's environment.
    fn env_over(
        &self,
        ctx: &dyn RunContext,
        as_identity: Option<&str>,
        inherited: impl Fn(&str) -> Option<String>,
    ) -> HashMap<String, String> {
        let mut env: HashMap<String, String> =
            crate::pipeline::push_env(crate::pipeline::AgentPush::Allowed, inherited)
                .into_iter()
                .collect();
        if let Some(ref bin_dir) = self.conductor_bin_dir {
            let existing = std::env::var("PATH").unwrap_or_default();
            let mut parts = vec![bin_dir.display().to_string()];
            parts.extend(self.extra_plugin_dirs.iter().cloned());
            if !existing.is_empty() {
                parts.push(existing);
            }
            env.insert("PATH".to_string(), parts.join(":"));
        }

        // Layer roots, so a script of one layer can find libraries of another.
        let config_dir = ctx.config_dir();
        let repo_path = ctx.repo_path();
        if !repo_path.as_os_str().is_empty() {
            env.insert(
                "CONDUCTOR_PIPELINE_REPO".to_string(),
                repo_path.join(config_dir).display().to_string(),
            );
        }
        if let Some(base) = ctx.fallback_roots().iter().next() {
            env.insert(
                "CONDUCTOR_PIPELINE_BASE".to_string(),
                base.join(config_dir).display().to_string(),
            );
        }

        if let Some(build) = &self.branch_build {
            env.insert(
                crate::queue::branch_build::ENV.to_string(),
                build.display().to_string(),
            );
        }

        // Resolve a GitHub App installation token for the requested bot
        // identity. NotConfigured / Fallback both leave GH_TOKEN unset so
        // the script falls back to the user's `gh auth` credentials.
        if let Some(name) = as_identity {
            let owner = self.owner.as_deref().unwrap_or("");
            match resolve_named_app_token(&self.config, Some(name), owner, "script") {
                TokenResolution::AppToken(token) => {
                    env.insert("GH_TOKEN".to_string(), token);
                }
                TokenResolution::Fallback { reason } => {
                    tracing::warn!(
                        bot = name,
                        reason = %reason,
                        "GitHub App token resolution failed for `as = \"{}\"`; \
                         script will use the gh CLI user identity",
                        name
                    );
                }
                TokenResolution::NotConfigured => {
                    tracing::warn!(
                        bot = name,
                        "Workflow requested `as = \"{}\"` but no matching \
                         [github.apps.{}] is configured; script will use the \
                         gh CLI user identity",
                        name,
                        name
                    );
                }
            }
        }

        env
    }
}

impl ScriptEnvProvider for ConductorScriptEnvProvider {
    fn env(&self, ctx: &dyn RunContext, as_identity: Option<&str>) -> HashMap<String, String> {
        self.env_over(ctx, as_identity, |name| std::env::var(name).ok())
    }

    fn input_env_prefix(&self) -> &str {
        "CONDUCTOR_"
    }

    /// Keep each script attempt's stderr log under the run's log directory.
    /// `ctx.run_id()` of a `call workflow` child is the child's own run.
    fn script_log_path(
        &self,
        ctx: &dyn RunContext,
        step_id: &str,
        step_name: &str,
        iteration: u32,
    ) -> Option<std::path::PathBuf> {
        match crate::config::workflow_script_log_path(ctx.run_id(), step_id, step_name, iteration) {
            Ok(path) => Some(path),
            Err(e) => {
                tracing::warn!(
                    step = step_name,
                    error = %e,
                    "cannot build a script log path; this step keeps no log"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop_ctx() -> runkon_flow::traits::run_context::NoopRunContext {
        runkon_flow::traits::run_context::NoopRunContext::default()
    }

    #[test]
    fn test_env_empty_when_no_bin_dir_and_no_bot() {
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let ctx = noop_ctx().with_repo_path("");
        let env = provider.env_over(&ctx, None, |_| None);
        assert!(
            env.is_empty(),
            "expected empty env when no bin_dir, no bot and no repo path, got: {env:?}"
        );
    }

    #[test]
    fn a_script_step_loses_the_settings_that_refuse_an_agents_push() {
        let inherited: HashMap<String, String> =
            crate::pipeline::push_env(crate::pipeline::AgentPush::Refused, |_| None)
                .into_iter()
                .collect();
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let ctx = noop_ctx().with_repo_path("");
        let env = provider.env_over(&ctx, None, |name| inherited.get(name).cloned());
        assert_eq!(
            env,
            HashMap::from([("GIT_CONFIG_COUNT".to_string(), "0".to_string())])
        );
    }

    #[test]
    fn test_env_exports_repo_and_base_layer_roots() {
        let base = tempfile::tempdir().unwrap();
        let roots = runkon_flow::lookup::FallbackRoots::new([base.path().to_path_buf()]).unwrap();
        let ctx = noop_ctx()
            .with_repo_path("/work/repo")
            .with_fallback_roots(roots);
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let env = provider.env(&ctx, None);
        assert_eq!(
            env.get("CONDUCTOR_PIPELINE_REPO").map(String::as_str),
            Some("/work/repo/.conductor")
        );
        let expected_base = base.path().canonicalize().unwrap().join(".conductor");
        assert_eq!(
            env.get("CONDUCTOR_PIPELINE_BASE").map(String::as_str),
            Some(expected_base.to_str().unwrap())
        );
    }

    #[test]
    fn test_env_exports_the_branch_build_when_the_queue_gave_one() {
        let ctx = noop_ctx().with_repo_path("");
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        assert!(!provider
            .env(&ctx, None)
            .contains_key("CONDUCTOR_BRANCH_BUILD"));
        let provider = provider.with_branch_build(Some(PathBuf::from("/h/b/r/abc/conductor")));
        assert_eq!(
            provider
                .env(&ctx, None)
                .get("CONDUCTOR_BRANCH_BUILD")
                .map(String::as_str),
            Some("/h/b/r/abc/conductor")
        );
    }

    #[test]
    fn test_env_exports_only_repo_root_without_a_base() {
        let ctx = noop_ctx().with_repo_path("/work/repo");
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let env = provider.env(&ctx, None);
        assert!(env.contains_key("CONDUCTOR_PIPELINE_REPO"));
        assert!(!env.contains_key("CONDUCTOR_PIPELINE_BASE"));
    }

    #[test]
    fn test_env_path_starts_with_bin_dir() {
        let bin_dir = std::path::PathBuf::from("/usr/local/bin/conductor-dir");
        let provider = ConductorScriptEnvProvider::new(
            Some(bin_dir),
            vec![],
            Arc::new(Config::default()),
            None,
        );
        let env = provider.env(&noop_ctx(), None);
        let path = env.get("PATH").expect("PATH should be set");
        assert!(
            path.starts_with("/usr/local/bin/conductor-dir"),
            "PATH should start with conductor_bin_dir, got: {path}"
        );
    }

    #[test]
    fn test_env_path_includes_plugin_dirs() {
        let bin_dir = std::path::PathBuf::from("/bin/conductor");
        let provider = ConductorScriptEnvProvider::new(
            Some(bin_dir),
            vec!["/opt/plugins".to_string(), "/home/user/plugins".to_string()],
            Arc::new(Config::default()),
            None,
        );
        let env = provider.env(&noop_ctx(), None);
        let path = env.get("PATH").expect("PATH should be set");
        let parts: Vec<&str> = path.splitn(4, ':').collect();
        assert_eq!(parts[0], "/bin/conductor");
        assert_eq!(parts[1], "/opt/plugins");
        assert_eq!(parts[2], "/home/user/plugins");
    }

    #[test]
    fn bot_name_with_no_app_configured_omits_gh_token() {
        // No [github.apps.<name>] configured → NotConfigured branch.
        // Caller must NOT see a GH_TOKEN in the env (otherwise scripts
        // would inherit a stale or empty token).
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let env = provider.env(&noop_ctx(), Some("reviewer"));
        assert!(
            !env.contains_key("GH_TOKEN"),
            "GH_TOKEN must not be set when the named bot is not configured"
        );
    }

    #[test]
    fn no_bot_name_omits_gh_token() {
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let env = provider.env(&noop_ctx(), None);
        assert!(!env.contains_key("GH_TOKEN"));
    }

    #[test]
    fn script_log_path_lands_under_run_scripts_dir_and_sanitizes() {
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let run = crate::new_id();
        let step = crate::new_id();
        let ctx = noop_ctx().with_run_id(run.clone());
        let path = provider
            .script_log_path(&ctx, &step, "we ird/name", 1)
            .expect("path");
        assert_eq!(
            path.parent().unwrap(),
            crate::config::workflow_log_dir().join(&run).join("scripts")
        );
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(file.starts_with("we_ird_name-1-"), "got {file}");
    }

    #[test]
    fn script_log_path_none_for_non_ulid_run_id() {
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        let ctx = noop_ctx().with_run_id("not-a-ulid");
        assert!(provider
            .script_log_path(&ctx, &crate::new_id(), "s", 0)
            .is_none());
    }

    #[test]
    fn input_env_prefix_is_conductor() {
        let provider =
            ConductorScriptEnvProvider::new(None, vec![], Arc::new(Config::default()), None);
        assert_eq!(provider.input_env_prefix(), "CONDUCTOR_");
    }
}
