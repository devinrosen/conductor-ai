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
//! - `[agents] isolate` in `.conductor/pipeline.toml` (committed): the worktree's file if it
//!   exists, else the repo's, the same rule as `[models]` ([`super::models::model_overrides`]).
//!
//! Like `[models]`, the settings are read live at each agent run, not recorded on the run.

use std::path::Path;

use super::pin::read_agents_config;
use super::resolve::repo_layer_is_worktree;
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

/// The `[agents] isolate` value that applies in `working_dir`: the worktree's `pipeline.toml`
/// when the file exists (it shadows the repo's file as a whole, even without an `[agents]`
/// table), else the repo's. `None` when no file applies or it has no `[agents]` table. An
/// invalid file is an error naming it.
fn pipeline_isolate(working_dir: &Path, repo_path: &Path) -> Result<Option<bool>> {
    // An empty path means "none" here, not the current directory.
    if !working_dir.as_os_str().is_empty() {
        if let Some(agents) = read_agents_config(working_dir)? {
            return Ok(agents.map(|a| a.isolate));
        }
    }
    if repo_path != working_dir
        && !repo_path.as_os_str().is_empty()
        && !repo_layer_is_worktree(working_dir, repo_path)
    {
        return Ok(read_agents_config(repo_path)?.flatten().map(|a| a.isolate));
    }
    Ok(None)
}

/// Resolve whether an agent run in `working_dir` is isolated. `user` is the user's
/// `[repos.<slug>] isolate_agents`, if the repo is known and sets it; it wins over
/// `pipeline.toml`. An invalid `pipeline.toml` is an error; the caller should keep isolation
/// on ([`AgentIsolation::default`]) rather than widen what the agent loads.
pub fn resolve_agent_isolation(
    user: Option<bool>,
    working_dir: &Path,
    repo_path: &Path,
) -> Result<AgentIsolation> {
    if let Some(enabled) = user {
        return Ok(AgentIsolation {
            enabled,
            source: IsolationSource::UserConfig,
        });
    }
    Ok(match pipeline_isolate(working_dir, repo_path)? {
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
        let wt = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_agent_isolation(None, wt.path(), repo.path()).unwrap(),
            on_by_default()
        );
        assert_eq!(
            resolve_agent_isolation(None, Path::new(""), Path::new("")).unwrap(),
            on_by_default()
        );
        assert_eq!(AgentIsolation::default(), on_by_default());
    }

    #[test]
    fn a_file_without_agents_table_keeps_the_default() {
        let repo = dir_with(Some("base = \"0.27.5\"\n"));
        assert_eq!(
            resolve_agent_isolation(None, repo.path(), repo.path()).unwrap(),
            on_by_default()
        );
    }

    #[test]
    fn pipeline_toml_turns_it_off() {
        let repo = dir_with(Some("[agents]\nisolate = false\n"));
        let wt = tempfile::tempdir().unwrap();
        let got = resolve_agent_isolation(None, wt.path(), repo.path()).unwrap();
        assert!(!got.enabled);
        assert_eq!(got.source, IsolationSource::PipelineToml);
    }

    #[test]
    fn the_worktree_file_shadows_the_repos() {
        let repo = dir_with(Some("[agents]\nisolate = false\n"));
        // The worktree's file has no `[agents]` table: it still shadows the repo's file.
        let wt = dir_with(Some("base = \"0.27.5\"\n"));
        assert_eq!(
            resolve_agent_isolation(None, wt.path(), repo.path()).unwrap(),
            on_by_default()
        );
        // A worktree with its own `.conductor/` but no file: the repo layer is the worktree,
        // so the registered checkout's file doesn't apply.
        let wt_no_file = dir_with(None);
        assert_eq!(
            resolve_agent_isolation(None, wt_no_file.path(), repo.path()).unwrap(),
            on_by_default()
        );
        let wt_off = dir_with(Some("[agents]\nisolate = false\n"));
        let repo_on = dir_with(Some("[agents]\nisolate = true\n"));
        let got = resolve_agent_isolation(None, wt_off.path(), repo_on.path()).unwrap();
        assert!(!got.enabled);
        assert_eq!(got.source, IsolationSource::PipelineToml);
    }

    #[test]
    fn the_user_setting_beats_pipeline_toml_both_ways() {
        let off = dir_with(Some("[agents]\nisolate = false\n"));
        let got = resolve_agent_isolation(Some(true), off.path(), off.path()).unwrap();
        assert_eq!(
            got,
            AgentIsolation {
                enabled: true,
                source: IsolationSource::UserConfig
            }
        );
        let on = dir_with(Some("[agents]\nisolate = true\n"));
        let got = resolve_agent_isolation(Some(false), on.path(), on.path()).unwrap();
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
        let msg = resolve_agent_isolation(None, repo.path(), repo.path())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("pipeline.toml"), "{msg}");
        // The user setting decides without reading the file.
        assert!(resolve_agent_isolation(Some(true), repo.path(), repo.path()).is_ok());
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
