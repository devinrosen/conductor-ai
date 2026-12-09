//! Agent isolation (#3729): launch headless agent runs without the user's personal Claude
//! setup, so a pipeline behaves the same whoever runs conductor and doesn't pay for tools no
//! agent uses.
//!
//! An isolated run starts `claude` with [`AGENT_ISOLATION_ARGS`] (no MCP servers; only the
//! project's settings, so user plugins, user settings and the user CLAUDE.md are dropped while
//! the project's settings and CLAUDE.md stay) and the [`AGENT_ISOLATION_ENV`] variable (no
//! auto-memory).
//!
//! Isolation is on by default. Two settings turn it off, highest first:
//!
//! - `[repos.<slug>] isolate_agents` in `~/.conductor/config.toml` (the user's own);
//! - `[agents] isolate` in the registered checkout's `.conductor/pipeline.toml`. The worktree's
//!   own file is not read (a PR branch controls it; see [`pipeline_isolate`]).
//!
//! Like `[models]`, the settings are read live at each agent run, not recorded on the run.

use std::path::Path;

use super::pin::read_agents_config;
use super::resolve::layered_pipeline_setting;
use crate::error::Result;

/// The `claude` arguments an isolated agent run adds: no MCP servers (no `--mcp-config` is
/// given, so the list is empty), and project settings only.
pub const AGENT_ISOLATION_ARGS: &[&str] = &["--strict-mcp-config", "--setting-sources", "project"];

/// The environment variable an isolated agent run sets: it turns off auto-memory, which no
/// command-line flag does.
pub const AGENT_ISOLATION_ENV: (&str, &str) = ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");

/// Which setting decided an agent run's isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationSource {
    /// Neither setting is present: isolated.
    Default,
    /// `[agents] isolate` in `.conductor/pipeline.toml`.
    PipelineToml,
    /// `[repos.<slug>] isolate_agents` in `~/.conductor/config.toml`.
    UserConfig,
}

impl IsolationSource {
    /// The setting's name, for log lines.
    pub fn describe(&self) -> &'static str {
        match self {
            IsolationSource::Default => "default",
            IsolationSource::PipelineToml => "[agents] isolate in .conductor/pipeline.toml",
            IsolationSource::UserConfig => {
                "[repos.<slug>] isolate_agents in ~/.conductor/config.toml"
            }
        }
    }
}

/// Whether an agent run is isolated, and which setting decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentIsolation {
    pub enabled: bool,
    pub source: IsolationSource,
}

impl Default for AgentIsolation {
    /// Isolated: what a run gets with no settings, and when a setting can't be read.
    fn default() -> Self {
        Self {
            enabled: true,
            source: IsolationSource::Default,
        }
    }
}

/// The `[agents] isolate` value in the registered checkout's `pipeline.toml`. `None` when
/// there is no file or it has no `[agents]` table. An invalid file is an error naming it.
///
/// The worktree's own file is deliberately not read: a PR branch controls it, and an opt-out
/// there would let a PR author load the user's MCP servers and plugins into agents that read
/// the PR's untrusted text with permissions skipped. Passing an empty worktree path skips that
/// layer, so the registered checkout's file applies.
fn pipeline_isolate(repo_path: &Path) -> Result<Option<bool>> {
    Ok(
        layered_pipeline_setting(Path::new(""), repo_path, read_agents_config)?
            .flatten()
            .map(|a| a.isolate),
    )
}

/// Resolve whether an agent run is isolated. `user` is the user's
/// `[repos.<slug>] isolate_agents`, if the repo is known and sets it; it wins over
/// `pipeline.toml`. An invalid `pipeline.toml` is an error; the caller should keep isolation
/// on ([`AgentIsolation::default`]) rather than widen what the agent loads.
pub fn resolve_agent_isolation(user: Option<bool>, repo_path: &Path) -> Result<AgentIsolation> {
    if let Some(enabled) = user {
        return Ok(AgentIsolation {
            enabled,
            source: IsolationSource::UserConfig,
        });
    }
    Ok(match pipeline_isolate(repo_path)? {
        Some(enabled) => AgentIsolation {
            enabled,
            source: IsolationSource::PipelineToml,
        },
        None => AgentIsolation::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::pin::pin_path;

    fn dir_with(text: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(text) = text {
            std::fs::write(pin_path(dir.path()), text).unwrap();
        }
        dir
    }

    fn on_by_default() -> AgentIsolation {
        AgentIsolation {
            enabled: true,
            source: IsolationSource::Default,
        }
    }

    #[test]
    fn isolated_by_default_with_no_files() {
        let repo = dir_with(None);
        assert_eq!(
            resolve_agent_isolation(None, repo.path()).unwrap(),
            on_by_default()
        );
        assert_eq!(
            resolve_agent_isolation(None, Path::new("")).unwrap(),
            on_by_default()
        );
        assert_eq!(AgentIsolation::default(), on_by_default());
    }

    #[test]
    fn a_file_without_agents_table_keeps_the_default() {
        let repo = dir_with(Some("base = \"0.27.5\"\n"));
        assert_eq!(
            resolve_agent_isolation(None, repo.path()).unwrap(),
            on_by_default()
        );
    }

    #[test]
    fn pipeline_toml_turns_it_off() {
        let repo = dir_with(Some("[agents]\nisolate = false\n"));
        let got = resolve_agent_isolation(None, repo.path()).unwrap();
        assert!(!got.enabled);
        assert_eq!(got.source, IsolationSource::PipelineToml);
    }

    #[test]
    fn only_the_registered_checkouts_file_counts() {
        // `resolve_agent_isolation` takes no worktree path: a PR branch's own file can't be an
        // input. The registered checkout's file decides.
        let repo_off = dir_with(Some("[agents]\nisolate = false\n"));
        assert!(
            !resolve_agent_isolation(None, repo_off.path())
                .unwrap()
                .enabled
        );
        let repo_on = dir_with(Some("[agents]\nisolate = true\n"));
        assert!(
            resolve_agent_isolation(None, repo_on.path())
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn the_user_setting_beats_pipeline_toml_both_ways() {
        let off = dir_with(Some("[agents]\nisolate = false\n"));
        let got = resolve_agent_isolation(Some(true), off.path()).unwrap();
        assert_eq!(
            got,
            AgentIsolation {
                enabled: true,
                source: IsolationSource::UserConfig
            }
        );
        let on = dir_with(Some("[agents]\nisolate = true\n"));
        let got = resolve_agent_isolation(Some(false), on.path()).unwrap();
        assert_eq!(
            got,
            AgentIsolation {
                enabled: false,
                source: IsolationSource::UserConfig
            }
        );
    }

    #[test]
    fn an_invalid_file_is_an_error() {
        let repo = dir_with(Some("[agents]\nisolate = \"no\"\n"));
        let msg = resolve_agent_isolation(None, repo.path())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("pipeline.toml"), "{msg}");
        // The user setting decides without reading the file.
        assert!(resolve_agent_isolation(Some(true), repo.path()).is_ok());
    }

    #[test]
    fn the_isolation_flags_are_the_tickets() {
        assert_eq!(
            AGENT_ISOLATION_ARGS,
            &["--strict-mcp-config", "--setting-sources", "project"]
        );
        assert_eq!(
            AGENT_ISOLATION_ENV,
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        );
    }
}
