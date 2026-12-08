//! Per-agent model overrides (#3646): change the model one agent runs on without overriding
//! its brief.
//!
//! Two tables set them:
//!
//! - `[models]` in `.conductor/pipeline.toml` (committed): the worktree's file if it exists,
//!   else the repo's, the same rule as the pin ([`RunPipeline::pinned_version`]).
//! - `[repos.<slug>.models]` in `~/.conductor/config.toml` (the user's own, for local
//!   experiments that shouldn't be committed).
//!
//! The model an agent step runs on is, highest first: the run-level model (`--model` on run
//! or resume, the TUI model picker, MCP `model`); the user's `config.toml` table; the repo's
//! `pipeline.toml` table; the brief's `model:` frontmatter; the runtime's default. The brief
//! itself still resolves worktree, then repo, then base. Unlike the pin, the tables are read
//! live at each agent step, not recorded at the run's start.
//!
//! [`RunPipeline::pinned_version`]: super::RunPipeline::pinned_version

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::pin::{read_model_overrides, PIN_FILE};
use super::resolve::repo_layer_is_worktree;
use crate::config::Config;
use crate::error::Result;
use crate::repo::RepoManager;

/// Which table an override comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverrideSource {
    /// `[models]` in `.conductor/pipeline.toml`.
    #[serde(rename = "pipeline.toml")]
    PipelineToml,
    /// `[repos.<slug>.models]` in `~/.conductor/config.toml`.
    #[serde(rename = "config.toml")]
    UserConfig,
}

impl OverrideSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            OverrideSource::PipelineToml => "pipeline.toml",
            OverrideSource::UserConfig => "config.toml",
        }
    }
}

/// An active model override, as `conductor pipeline drift` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverride {
    pub agent: String,
    pub model: String,
    pub source: OverrideSource,
    /// The `pipeline.toml` model a `config.toml` entry shadows, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadows: Option<String>,
}

/// The `[models]` table that applies in `working_dir`: the worktree's `pipeline.toml` when the
/// file exists (it shadows the repo's file as a whole, even without a `[models]` table), else
/// the repo's. Empty when neither file exists. An invalid file is an error naming it.
pub fn model_overrides(working_dir: &Path, repo_path: &Path) -> Result<BTreeMap<String, String>> {
    // An empty path means "none" here, not the current directory.
    if !working_dir.as_os_str().is_empty() {
        if let Some(models) = read_model_overrides(working_dir)? {
            return Ok(models);
        }
    }
    if repo_path != working_dir
        && !repo_path.as_os_str().is_empty()
        && !repo_layer_is_worktree(working_dir, repo_path)
    {
        return Ok(read_model_overrides(repo_path)?.unwrap_or_default());
    }
    Ok(BTreeMap::new())
}

/// The names an agent reference answers to in a `[models]` table: its label (`implement`, or
/// the path as written) and, for a path reference (`.conductor/agents/plan.md`), its file stem
/// (`plan`), the same short name runkon gives it.
pub fn agent_keys(agent: &str) -> Vec<String> {
    let mut keys = vec![agent.to_string()];
    if agent.contains('/') || agent.ends_with(".md") {
        if let Some(stem) = Path::new(agent).file_stem().and_then(|s| s.to_str()) {
            if stem != agent {
                keys.push(stem.to_string());
            }
        }
    }
    keys
}

/// The override for `agent`: the user's table wins over the repo's. `None` when neither
/// names it.
pub fn agent_model_override<'a>(
    agent: &str,
    user: Option<&'a BTreeMap<String, String>>,
    repo: &'a BTreeMap<String, String>,
) -> Option<(&'a str, OverrideSource)> {
    let keys = agent_keys(agent);
    let find = |table: &'a BTreeMap<String, String>| {
        keys.iter()
            .find_map(|k| table.get(k.as_str()).map(String::as_str))
    };
    if let Some(model) = user.and_then(find) {
        return Some((model, OverrideSource::UserConfig));
    }
    find(repo).map(|m| (m, OverrideSource::PipelineToml))
}

/// The model an agent step runs on and, when an override decided it, where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepModel {
    /// `None`: the brief's frontmatter decides.
    pub model: Option<String>,
    /// Set when a `[models]` override (not the run-level model) chose `model`.
    pub source: Option<OverrideSource>,
}

/// Resolve the model of agent step `agent` in `working_dir` from the tables. `user` is the
/// user's `[repos.<slug>.models]` table, if the repo is known. The run-level model (which
/// beats both tables) is the caller's to apply before calling this; an invalid `pipeline.toml`
/// is an error.
pub fn resolve_step_model(
    user: Option<&BTreeMap<String, String>>,
    working_dir: &Path,
    repo_path: &Path,
    agent: &str,
) -> Result<StepModel> {
    let repo = model_overrides(working_dir, repo_path)?;
    let over = agent_model_override(agent, user, &repo);
    Ok(StepModel {
        model: over.map(|(m, _)| m.to_string()),
        source: over.map(|(_, s)| s),
    })
}

/// The slug of the registered repo whose checkout contains `path`, for the user's
/// `[repos.<slug>.models]` lookup. `None` when no registered repo matches.
pub fn repo_slug_for_path(
    conn: &Connection,
    config: &Config,
    path: &Path,
) -> Result<Option<String>> {
    Ok(RepoManager::new(conn, config)
        .find_by_path(path)?
        .map(|r| r.slug))
}

/// The slug of repo `repo_id`, looked up only when the user has per-repo settings at all.
pub fn repo_slug_for_id(
    conn: &Connection,
    config: &Config,
    repo_id: &str,
) -> Result<Option<String>> {
    if repo_id.is_empty() || config.repos.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        RepoManager::new(conn, config).get_by_id(repo_id)?.slug,
    ))
}

/// The user's `[repos.<slug>.models]` table, when it has entries.
pub fn user_model_overrides<'a>(
    config: &'a Config,
    repo_slug: Option<&str>,
) -> Option<&'a BTreeMap<String, String>> {
    repo_slug
        .and_then(|slug| config.repos.get(slug))
        .map(|r| &r.models)
        .filter(|m| !m.is_empty())
}

/// The active overrides for a repo, one per agent with the winning source: a `pipeline.toml`
/// entry the user's table shadows is listed once, as `config.toml`, with `shadows` set.
pub fn active_model_overrides(
    repo: &BTreeMap<String, String>,
    user: Option<&BTreeMap<String, String>>,
) -> Vec<ModelOverride> {
    let mut out: BTreeMap<&str, ModelOverride> = BTreeMap::new();
    for (agent, model) in repo {
        out.insert(
            agent.as_str(),
            ModelOverride {
                agent: agent.clone(),
                model: model.clone(),
                source: OverrideSource::PipelineToml,
                shadows: None,
            },
        );
    }
    for (agent, model) in user.into_iter().flatten() {
        let shadows = repo.get(agent).cloned();
        out.insert(
            agent.as_str(),
            ModelOverride {
                agent: agent.clone(),
                model: model.clone(),
                source: OverrideSource::UserConfig,
                shadows,
            },
        );
    }
    out.into_values().collect()
}

/// Warnings for override keys that name no agent the repo's workflows call (required or
/// optional, in `body` or `always`, by label or path stem). Workflows are listed from every
/// layer (worktree, repo, pinned base), so validating one workflow doesn't flag an agent only
/// another calls. Never an error for an unknown key; an invalid `pipeline.toml` is.
pub fn model_override_warnings(
    conn: Option<&Connection>,
    config: &Config,
    wt_path: &str,
    repo_path: &str,
) -> Result<Vec<String>> {
    // The user's table is checked when the database finds the repo.
    let slug = conn.and_then(|conn| {
        repo_slug_for_path(conn, config, Path::new(repo_path))
            .ok()
            .flatten()
    });
    let user = slug
        .as_deref()
        .and_then(|slug| user_model_overrides(config, Some(slug)).map(|m| (slug, m)));
    warnings_for(wt_path, repo_path, user)
}

fn warnings_for(
    wt_path: &str,
    repo_path: &str,
    user: Option<(&str, &BTreeMap<String, String>)>,
) -> Result<Vec<String>> {
    let repo = model_overrides(Path::new(wt_path), Path::new(repo_path))?;
    if repo.is_empty() && user.is_none_or(|(_, m)| m.is_empty()) {
        return Ok(Vec::new());
    }
    let (defs, _) = crate::workflow::list_defs(wt_path, repo_path)?;
    let mut called: BTreeSet<String> = BTreeSet::new();
    for def in &defs {
        for nodes in [&def.body, &def.always] {
            let refs = runkon_flow::dsl::collect_agent_names(nodes)
                .into_iter()
                .chain(runkon_flow::dsl::collect_optional_agent_names(nodes));
            for r in refs {
                called.insert(r.label().to_string());
                called.insert(r.step_key());
            }
        }
    }
    let mut warnings = Vec::new();
    for key in repo.keys().filter(|k| !called.contains(k.as_str())) {
        warnings.push(format!(
            "`[models] {key}` in {PIN_FILE} names no agent this repo's workflows call"
        ));
    }
    if let Some((slug, models)) = user {
        for key in models.keys().filter(|k| !called.contains(k.as_str())) {
            warnings.push(format!(
                "`[repos.{slug}.models] {key}` in ~/.conductor/config.toml names no agent this \
                 repo's workflows call"
            ));
        }
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::write_fixture;

    fn table(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn config_toml_beats_pipeline_toml() {
        let repo = table(&[("implement", "repo-model")]);
        let user = table(&[("implement", "user-model")]);
        assert_eq!(
            agent_model_override("implement", Some(&user), &repo),
            Some(("user-model", OverrideSource::UserConfig))
        );
        // A user table without the agent leaves the repo's entry.
        let other = table(&[("plan", "user-model")]);
        assert_eq!(
            agent_model_override("implement", Some(&other), &repo),
            Some(("repo-model", OverrideSource::PipelineToml))
        );
    }

    #[test]
    fn no_override_leaves_the_frontmatter_to_decide() {
        let empty = BTreeMap::new();
        let repo = table(&[("plan", "m")]);
        assert_eq!(agent_model_override("implement", None, &repo), None);
        assert_eq!(agent_model_override("implement", None, &empty), None);
    }

    #[test]
    fn path_refs_match_by_file_stem() {
        let repo = table(&[("plan", "m")]);
        assert_eq!(
            agent_model_override(".conductor/agents/plan.md", None, &repo),
            Some(("m", OverrideSource::PipelineToml))
        );
        assert_eq!(agent_keys("implement"), ["implement"]);
    }

    #[test]
    fn worktree_file_shadows_the_repos() {
        let repo = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "[models]\nimplement = \"repo-model\"\n",
        );
        // No worktree file (and no .conductor/ in the worktree): the repo's applies.
        assert_eq!(
            model_overrides(wt.path(), repo.path()).unwrap()["implement"],
            "repo-model"
        );
        // A worktree file without `[models]` shadows the repo's file as a whole.
        write_fixture(wt.path(), ".conductor/pipeline.toml", "base = \"0.24.0\"\n");
        assert!(model_overrides(wt.path(), repo.path()).unwrap().is_empty());
        write_fixture(
            wt.path(),
            ".conductor/pipeline.toml",
            "base = \"0.24.0\"\n[models]\nimplement = \"wt-model\"\n",
        );
        assert_eq!(
            model_overrides(wt.path(), repo.path()).unwrap()["implement"],
            "wt-model"
        );
    }

    #[test]
    fn no_tables_resolve_to_no_model() {
        let repo = tempfile::tempdir().unwrap();
        let step = resolve_step_model(None, repo.path(), repo.path(), "implement").unwrap();
        assert_eq!(
            step,
            StepModel {
                model: None,
                source: None
            }
        );
    }

    #[test]
    fn active_overrides_list_the_winner_once() {
        let repo = table(&[("implement", "repo-model"), ("plan", "p")]);
        let user = table(&[("implement", "user-model")]);
        let list = active_model_overrides(&repo, Some(&user));
        assert_eq!(
            list,
            [
                ModelOverride {
                    agent: "implement".into(),
                    model: "user-model".into(),
                    source: OverrideSource::UserConfig,
                    shadows: Some("repo-model".into()),
                },
                ModelOverride {
                    agent: "plan".into(),
                    model: "p".into(),
                    source: OverrideSource::PipelineToml,
                    shadows: None,
                },
            ]
        );
    }

    #[test]
    fn warns_on_a_key_no_workflow_calls() {
        let repo = tempfile::tempdir().unwrap();
        write_fixture(
            repo.path(),
            ".conductor/workflows/t.wf",
            "workflow t {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n call implement\n}\n",
        );
        write_fixture(
            repo.path(),
            ".conductor/pipeline.toml",
            "[models]\nimplement = \"m\"\nnosuch = \"m\"\n",
        );
        let path = repo.path().to_str().unwrap();
        let warnings = warnings_for(path, path, None).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("nosuch"), "{warnings:?}");
        assert!(warnings[0].contains("pipeline.toml"), "{warnings:?}");

        let user = table(&[("implemnt", "m")]);
        let warnings = warnings_for(path, path, Some(("r", &user))).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("[repos.r.models] implemnt"),
            "{warnings:?}"
        );
    }
}
