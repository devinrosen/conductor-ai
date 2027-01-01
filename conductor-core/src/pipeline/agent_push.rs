//! Whether an agent step may push to GitHub (#4786). By default it can't: the workflow's script
//! steps push, and an agent that pushed by accident can make or delete branches nobody asked for.
//!
//! A refused agent starts with git settings in its environment ([`push_env`]) that send a push to
//! `https://`, `ssh://` or `git@` to an address no git helper serves, so it fails before any
//! network call. Fetches, commits and pushes to a local folder work. With a bot, its `GH_TOKEN`
//! can't write contents either ([`AgentPush::token_access`]).
//!
//! `[agents] can_push` in the registered checkout's `.conductor/pipeline.toml` names the agents
//! that keep both. Like `[agents] isolate`, the worktree's own file isn't read, because a PR
//! branch controls it, and the setting is read live at each agent run.
//!
//! This stops accidents, not an agent that tries to get around it: it could change its own
//! environment. Git prefers some settings over these ones; [`unrefused_remotes`] finds the remotes
//! they leave open, for a warning in the agent's log.

use std::path::Path;

use super::models::agent_keys;
use super::pin::read_agents_config;
use super::resolve::{cached_fallback_roots, layered_pipeline_setting, local_roots, RunPipeline};
use crate::agent_config::{find_missing_agents_layered, AgentSpec};
use crate::error::Result;
use crate::git::git_in;
use crate::github_app::TokenAccess;

/// The address a refused push goes to. Git reads `<helper>::<address>` as a transport helper and
/// stops, since there is no `git-remote-agent-push-refused`.
const REFUSED_ADDRESS: &str = "agent-push-refused::";

/// What the addresses of a push to a server start with.
const SERVER_PREFIXES: [&str; 3] = ["https://", "ssh://", "git@"];

/// The git setting that refuses a push, once for each of [`SERVER_PREFIXES`].
fn refusal_key() -> String {
    format!("url.{REFUSED_ADDRESS}.pushInsteadOf")
}

/// Whether an agent may push to GitHub. What can't be read is `Refused`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentPush {
    #[default]
    Refused,
    /// `[agents] can_push` names the agent.
    Allowed,
}

impl AgentPush {
    /// The rest of the log line `Push to GitHub: …`.
    pub fn describe(self) -> &'static str {
        match self {
            AgentPush::Refused => "refused",
            AgentPush::Allowed => "allowed ([agents] can_push)",
        }
    }

    /// What the agent's GitHub App token may do.
    pub fn token_access(self) -> TokenAccess {
        match self {
            AgentPush::Refused => TokenAccess::ReadContents,
            AgentPush::Allowed => TokenAccess::Full,
        }
    }
}

/// Whether `agent` may push: `Allowed` when `[agents] can_push` in the `pipeline.toml` of the
/// registered checkout `repo_path` names it. Without an agent name, a checkout, a file or the key
/// it is `Refused`. An invalid file is an error; [`resolve_agent_push_or_refuse`] turns that into
/// a refusal with a warning.
pub fn resolve_agent_push(agent: Option<&str>, repo_path: Option<&Path>) -> Result<AgentPush> {
    let (Some(agent), Some(repo_path)) = (agent.filter(|a| !a.is_empty()), repo_path) else {
        return Ok(AgentPush::Refused);
    };
    let can_push = can_push(repo_path)?;
    Ok(if agent_keys(agent).iter().any(|k| can_push.contains(k)) {
        AgentPush::Allowed
    } else {
        AgentPush::Refused
    })
}

/// [`resolve_agent_push`] for a caller that can't fail: a `pipeline.toml` that can't be read
/// refuses, and the second value is the warning to log then. The one place of that rule, for the
/// CLI and the workflow engine alike.
pub fn resolve_agent_push_or_refuse(
    agent: Option<&str>,
    repo_path: Option<&Path>,
) -> (AgentPush, Option<String>) {
    match resolve_agent_push(agent, repo_path) {
        Ok(push) => (push, None),
        Err(e) => (
            AgentPush::Refused,
            Some(format!("{e}; refusing the agent's pushes to GitHub")),
        ),
    }
}

/// The warnings to log for an agent with `push` working in `worktree`: one for each remote a
/// refused agent could still push to, since git's own settings can beat the ones conductor adds.
/// Empty for an allowed agent.
pub fn push_warnings(push: AgentPush, worktree: &Path) -> Vec<String> {
    if push != AgentPush::Refused {
        return Vec::new();
    }
    unrefused_remotes(worktree, &process_push_env(push))
        .into_iter()
        .map(|remote| {
            format!(
                "remote '{remote}' has a push address of its own that points to a server; a push \
                 to it isn't refused"
            )
        })
        .collect()
}

/// The names in `[agents] can_push` of the checkout `repo_path`. The empty worktree path skips
/// the worktree's layer, as for `[agents] isolate`.
fn can_push(repo_path: &Path) -> Result<Vec<String>> {
    Ok(
        layered_pipeline_setting(Path::new(""), repo_path, read_agents_config)?
            .flatten()
            .map(|a| a.can_push)
            .unwrap_or_default(),
    )
}

/// The environment variables to set for a process that may or may not push. `inherited` reads a
/// variable the process would get anyway.
///
/// Git settings that are already in the environment are kept. Ours are dropped from them first, so
/// a conductor that runs below a refused agent doesn't add them twice, and an allowed agent or a
/// script step started there can push. Empty when nothing has to change.
pub fn push_env(
    push: AgentPush,
    inherited: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let key = refusal_key();
    let all = inherited_settings(&inherited);
    let before = all.len();
    let mut settings: Vec<_> = all.into_iter().filter(|(k, _)| *k != key).collect();
    match push {
        AgentPush::Allowed if settings.len() == before => return Vec::new(),
        AgentPush::Allowed => {}
        AgentPush::Refused => {
            settings.extend(SERVER_PREFIXES.map(|prefix| (key.clone(), prefix.to_string())));
        }
    }
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), settings.len().to_string())];
    for (n, (key, value)) in settings.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{n}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{n}"), value));
    }
    env
}

/// [`push_env`] for a process that inherits this process's environment.
pub fn process_push_env(push: AgentPush) -> Vec<(String, String)> {
    push_env(push, |name| std::env::var(name).ok())
}

/// The git settings `GIT_CONFIG_COUNT` and its pairs give. Git refuses to run with a bad count or
/// a missing pair, so there is nothing to keep from there on.
fn inherited_settings(inherited: &impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let count: usize = inherited("GIT_CONFIG_COUNT")
        .and_then(|c| c.trim().parse().ok())
        .unwrap_or(0);
    (0..count)
        .map_while(|n| {
            Some((
                inherited(&format!("GIT_CONFIG_KEY_{n}"))?,
                inherited(&format!("GIT_CONFIG_VALUE_{n}"))?,
            ))
        })
        .collect()
}

/// The names of the remotes of `worktree` that a push would still reach on a server with the
/// refusal environment `env`: one with a push address of its own (`remote.<name>.pushurl`), a
/// longer `pushInsteadOf` of the person's, or an `insteadOf` alias. Only names, since an address
/// can hold a token. Empty when git can't list the remotes.
pub fn unrefused_remotes(worktree: &Path, env: &[(String, String)]) -> Vec<String> {
    let git = |args: &[&str]| -> Vec<String> {
        let out = git_in(worktree)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .args(args)
            .output();
        match out {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    };
    git(&["remote"])
        .into_iter()
        .filter(|name| {
            git(&["remote", "get-url", "--push", "--all", name])
                .iter()
                .any(|address| points_to_server(address))
        })
        .collect()
}

/// Whether a push to `address` leaves the machine: `<scheme>://` other than `file://`, or
/// `<host>:<path>`, which git tells from a folder by a colon before the first slash.
fn points_to_server(address: &str) -> bool {
    if address.starts_with(REFUSED_ADDRESS) {
        return false;
    }
    if let Some((scheme, _)) = address.split_once("://") {
        return scheme != "file";
    }
    address
        .split_once(':')
        .is_some_and(|(host, _)| !host.contains('/'))
}

/// The names in `[agents] can_push` of the checkout `root` that no agent file answers to: not in
/// the repo or its cached base, nor in a workflow's own `agents` folder there. Empty when the repo
/// pins a base that isn't cached, since the agent may be in it.
pub fn unknown_can_push(root: &Path) -> Result<Vec<String>> {
    let names = can_push(root)?;
    if names.is_empty() {
        return Ok(names);
    }
    let fallback = cached_fallback_roots(root, root);
    if fallback.is_empty() && RunPipeline::pinned_version(root, root)?.is_some() {
        return Ok(Vec::new());
    }
    let mut roots = local_roots(root, root);
    roots.extend(fallback.iter().map(Path::to_path_buf));
    let mut workflows: Vec<Option<String>> = vec![None];
    for dir in roots.iter().map(|r| r.join(".conductor/workflows")) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        workflows.extend(
            entries
                .flatten()
                .filter(|e| e.path().join("agents").is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .map(Some),
        );
    }
    let root = root.to_string_lossy();
    let missing = |name: &String| {
        let spec = if name.contains('/') || name.ends_with(".md") {
            AgentSpec::Path(name.clone())
        } else {
            AgentSpec::Name(name.clone())
        };
        workflows.iter().all(|workflow| {
            let specs = std::slice::from_ref(&spec);
            !find_missing_agents_layered(&root, &root, specs, workflow.as_deref(), &[], &fallback)
                .is_empty()
        })
    };
    Ok(names.into_iter().filter(missing).collect())
}

#[cfg(test)]
mod tests;
