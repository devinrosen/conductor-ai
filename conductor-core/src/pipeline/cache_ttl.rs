//! Prompt-cache lifetime of workflow agent steps (#3730).
//!
//! Claude Code writes its prompt cache with a one-hour lifetime, billed at 2× the input price.
//! With [`SHORT_CACHE_ENV`] in its environment it writes the five-minute cache instead, billed
//! at 1.25×. A step that never sits idle more than a few minutes between turns gains from the
//! short lifetime; a step that can idle longer (a long build or test run, a poll) would have to
//! write its whole context again each time the cache expires, so it keeps one hour.
//!
//! The lifetime of an agent step is decided per step, highest first:
//!
//! 1. `[repos.<slug>] short_agent_cache` in `~/.conductor/config.toml` (the user's own): `false`
//!    puts every step on one hour, `true` lets the layers below decide even when
//!    `pipeline.toml` turns them off;
//! 2. `[agents] short_cache = false` in `.conductor/pipeline.toml`: every step on one hour;
//! 3. `[cache_ttl]` in `pipeline.toml`: agent name → `"5m"` or `"1h"`, matched like `[models]`;
//! 4. `cache_ttl: 5m | 1h` in the brief's frontmatter;
//! 5. the role default: `reviewer` → five minutes, `actor` → one hour.
//!
//! Like `[models]`, `pipeline.toml` is read live at each agent step (the worktree's file, else
//! the repo's). Any read error is the caller's to turn into one hour, today's behaviour.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use serde::Deserialize;

use super::models::agent_keys;
use super::pin::read_cache_ttl_config;
use super::resolve::layered_pipeline_setting;
use crate::agent_config::AgentRole;
use crate::error::{ConductorError, Result};

/// The environment variable that makes Claude Code write the five-minute prompt cache.
pub const SHORT_CACHE_ENV: (&str, &str) = ("FORCE_PROMPT_CACHING_5M", "1");

/// A prompt-cache lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    /// Five minutes (`5m`), written with [`SHORT_CACHE_ENV`].
    #[serde(rename = "5m")]
    FiveMinutes,
    /// One hour (`1h`), Claude Code's default.
    #[serde(rename = "1h")]
    OneHour,
}

impl CacheTtl {
    pub fn as_str(&self) -> &'static str {
        match self {
            CacheTtl::FiveMinutes => "5m",
            CacheTtl::OneHour => "1h",
        }
    }
}

impl FromStr for CacheTtl {
    type Err = ConductorError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "5m" => Ok(CacheTtl::FiveMinutes),
            "1h" => Ok(CacheTtl::OneHour),
            other => Err(ConductorError::InvalidInput(format!(
                "invalid cache_ttl \"{other}\": expected \"5m\" or \"1h\""
            ))),
        }
    }
}

/// Which setting decided a step's prompt-cache lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTtlSource {
    /// `[repos.<slug>] short_agent_cache = false` in `~/.conductor/config.toml`.
    UserSwitch,
    /// `[agents] short_cache = false` in `.conductor/pipeline.toml`.
    PipelineSwitch,
    /// The agent's entry in `[cache_ttl]` in `.conductor/pipeline.toml`.
    PipelineTable,
    /// `cache_ttl:` in the brief's frontmatter.
    Frontmatter,
    /// The agent's role.
    RoleDefault,
}

impl CacheTtlSource {
    /// The setting's name, for log lines.
    pub fn describe(&self) -> &'static str {
        match self {
            CacheTtlSource::UserSwitch => {
                "[repos.<slug>] short_agent_cache in ~/.conductor/config.toml"
            }
            CacheTtlSource::PipelineSwitch => "[agents] short_cache in .conductor/pipeline.toml",
            CacheTtlSource::PipelineTable => "[cache_ttl] in .conductor/pipeline.toml",
            CacheTtlSource::Frontmatter => "cache_ttl in the brief's frontmatter",
            CacheTtlSource::RoleDefault => "role default",
        }
    }
}

/// A step's prompt-cache lifetime and the setting that decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepCacheTtl {
    pub ttl: CacheTtl,
    pub source: CacheTtlSource,
}

/// The role default: reviewers read and don't run long commands, so five minutes; actors may
/// run builds and tests, so one hour.
pub fn role_default_cache_ttl(role: AgentRole) -> CacheTtl {
    match role {
        AgentRole::Reviewer => CacheTtl::FiveMinutes,
        AgentRole::Actor => CacheTtl::OneHour,
    }
}

/// Only the key this module reads; every other frontmatter key is runkon's.
#[derive(Debug, Default, Deserialize)]
struct CacheTtlFrontmatter {
    #[serde(default)]
    cache_ttl: Option<CacheTtl>,
}

/// The YAML frontmatter of a brief, split the way runkon's agent loader splits it. `None`
/// when the file has none.
fn frontmatter(content: &str) -> Option<&str> {
    let trimmed = content.trim_start();
    let after_open = trimmed.strip_prefix("---")?;
    let after_open = after_open.strip_prefix('\n').unwrap_or(after_open);
    let close = after_open.find("\n---")?;
    Some(&after_open[..close])
}

/// The `cache_ttl:` frontmatter value of the brief at `path`. `Ok(None)` when the brief has
/// no frontmatter or doesn't set it; an error naming the file when it can't be read or the
/// value isn't `5m` or `1h`.
pub fn brief_cache_ttl(path: &Path) -> Result<Option<CacheTtl>> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        ConductorError::InvalidInput(format!("failed to read {}: {e}", path.display()))
    })?;
    let Some(yaml) = frontmatter(&content) else {
        return Ok(None);
    };
    let fm: CacheTtlFrontmatter = serde_yml::from_str(yaml).map_err(|e| {
        ConductorError::InvalidInput(format!(
            "invalid frontmatter in {}: {e} (cache_ttl must be 5m or 1h)",
            path.display()
        ))
    })?;
    Ok(fm.cache_ttl)
}

/// Resolve the prompt-cache lifetime of agent step `agent` in `working_dir`. `user_switch` is
/// the user's `[repos.<slug>] short_agent_cache`, if the repo is known and sets it; `brief` is
/// the agent's brief, when found; `role` is its role. An invalid `pipeline.toml` or brief is
/// an error; the caller keeps one hour then.
pub fn resolve_step_cache_ttl(
    user_switch: Option<bool>,
    working_dir: &Path,
    repo_path: &Path,
    agent: &str,
    brief: Option<&Path>,
    role: AgentRole,
) -> Result<StepCacheTtl> {
    let one_hour = |source| StepCacheTtl {
        ttl: CacheTtl::OneHour,
        source,
    };
    if user_switch == Some(false) {
        return Ok(one_hour(CacheTtlSource::UserSwitch));
    }
    let (short_cache, table) =
        layered_pipeline_setting(working_dir, repo_path, read_cache_ttl_config)?
            .unwrap_or((true, BTreeMap::new()));
    if !short_cache && user_switch.is_none() {
        return Ok(one_hour(CacheTtlSource::PipelineSwitch));
    }
    if let Some(ttl) = agent_keys(agent)
        .iter()
        .find_map(|k| table.get(k.as_str()).copied())
    {
        return Ok(StepCacheTtl {
            ttl,
            source: CacheTtlSource::PipelineTable,
        });
    }
    if let Some(ttl) = brief.map(brief_cache_ttl).transpose()?.flatten() {
        return Ok(StepCacheTtl {
            ttl,
            source: CacheTtlSource::Frontmatter,
        });
    }
    Ok(StepCacheTtl {
        ttl: role_default_cache_ttl(role),
        source: CacheTtlSource::RoleDefault,
    })
}

/// The environment an agent step adds for its prompt-cache lifetime: [`SHORT_CACHE_ENV`] for
/// five minutes, nothing for one hour.
pub fn cache_ttl_env(ttl: CacheTtl) -> Vec<(String, String)> {
    match ttl {
        CacheTtl::FiveMinutes => {
            vec![(SHORT_CACHE_ENV.0.to_string(), SHORT_CACHE_ENV.1.to_string())]
        }
        CacheTtl::OneHour => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::pin::pin_path;

    fn dir_with(pipeline: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(text) = pipeline {
            std::fs::write(pin_path(dir.path()), text).unwrap();
        }
        dir
    }

    fn brief(dir: &Path, name: &str, frontmatter: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{name}.md"));
        std::fs::write(&path, format!("---\n{frontmatter}---\n\nBody.\n")).unwrap();
        path
    }

    fn resolve(
        user: Option<bool>,
        repo: &Path,
        agent: &str,
        brief: Option<&Path>,
        role: AgentRole,
    ) -> StepCacheTtl {
        resolve_step_cache_ttl(user, Path::new(""), repo, agent, brief, role).unwrap()
    }

    fn ttl(ttl: CacheTtl, source: CacheTtlSource) -> StepCacheTtl {
        StepCacheTtl { ttl, source }
    }

    #[test]
    fn role_defaults_with_no_settings() {
        let repo = dir_with(None);
        assert_eq!(
            resolve(
                None,
                repo.path(),
                "review-security",
                None,
                AgentRole::Reviewer
            ),
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::RoleDefault)
        );
        assert_eq!(
            resolve(None, repo.path(), "implement", None, AgentRole::Actor),
            ttl(CacheTtl::OneHour, CacheTtlSource::RoleDefault)
        );
    }

    #[test]
    fn frontmatter_beats_the_role_default() {
        let repo = dir_with(None);
        let short = brief(repo.path(), "triage", "role: actor\ncache_ttl: 5m\n");
        assert_eq!(
            resolve(None, repo.path(), "triage", Some(&short), AgentRole::Actor),
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::Frontmatter)
        );
        let long = brief(
            repo.path(),
            "slow-review",
            "role: reviewer\ncache_ttl: 1h\n",
        );
        assert_eq!(
            resolve(
                None,
                repo.path(),
                "slow-review",
                Some(&long),
                AgentRole::Reviewer
            ),
            ttl(CacheTtl::OneHour, CacheTtlSource::Frontmatter)
        );
        // A brief without the key falls through to the role.
        let plain = brief(repo.path(), "plain", "role: actor\nmodel: m\n");
        assert_eq!(
            resolve(None, repo.path(), "plain", Some(&plain), AgentRole::Actor),
            ttl(CacheTtl::OneHour, CacheTtlSource::RoleDefault)
        );
    }

    #[test]
    fn a_brief_without_frontmatter_uses_the_role() {
        let repo = dir_with(None);
        let path = repo.path().join("bare.md");
        std::fs::write(&path, "Just a prompt.\n").unwrap();
        assert_eq!(brief_cache_ttl(&path).unwrap(), None);
    }

    #[test]
    fn the_pipeline_table_beats_frontmatter() {
        let repo = dir_with(Some("[cache_ttl]\ntriage = \"1h\"\n"));
        let short = brief(repo.path(), "triage", "role: actor\ncache_ttl: 5m\n");
        assert_eq!(
            resolve(None, repo.path(), "triage", Some(&short), AgentRole::Actor),
            ttl(CacheTtl::OneHour, CacheTtlSource::PipelineTable)
        );
    }

    #[test]
    fn the_pipeline_table_matches_path_and_workflow_local_keys() {
        let repo = dir_with(Some("[cache_ttl]\nplan = \"5m\"\n"));
        assert_eq!(
            resolve(
                None,
                repo.path(),
                ".conductor/agents/plan.md",
                None,
                AgentRole::Actor
            ),
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::PipelineTable)
        );
        // A workflow-local agent is called by its bare name, like a shared one.
        assert_eq!(
            resolve(None, repo.path(), "plan", None, AgentRole::Actor),
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::PipelineTable)
        );
    }

    #[test]
    fn the_pipeline_switch_puts_every_step_on_one_hour() {
        let repo = dir_with(Some(
            "[agents]\nshort_cache = false\n[cache_ttl]\nplan = \"5m\"\n",
        ));
        let short = brief(repo.path(), "triage", "cache_ttl: 5m\n");
        assert_eq!(
            resolve(
                None,
                repo.path(),
                "triage",
                Some(&short),
                AgentRole::Reviewer
            ),
            ttl(CacheTtl::OneHour, CacheTtlSource::PipelineSwitch)
        );
        assert_eq!(
            resolve(None, repo.path(), "plan", None, AgentRole::Actor),
            ttl(CacheTtl::OneHour, CacheTtlSource::PipelineSwitch)
        );
    }

    #[test]
    fn the_user_switch_beats_pipeline_toml_both_ways() {
        let on = dir_with(Some("[cache_ttl]\nplan = \"5m\"\n"));
        assert_eq!(
            resolve(Some(false), on.path(), "plan", None, AgentRole::Reviewer),
            ttl(CacheTtl::OneHour, CacheTtlSource::UserSwitch)
        );
        let off = dir_with(Some("[agents]\nshort_cache = false\n"));
        assert_eq!(
            resolve(
                Some(true),
                off.path(),
                "review-x",
                None,
                AgentRole::Reviewer
            ),
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::RoleDefault)
        );
    }

    #[test]
    fn the_worktree_file_shadows_the_repos() {
        let repo = dir_with(Some("[agents]\nshort_cache = false\n"));
        let wt = dir_with(Some("[cache_ttl]\nplan = \"5m\"\n"));
        let got =
            resolve_step_cache_ttl(None, wt.path(), repo.path(), "plan", None, AgentRole::Actor)
                .unwrap();
        assert_eq!(
            got,
            ttl(CacheTtl::FiveMinutes, CacheTtlSource::PipelineTable)
        );
    }

    #[test]
    fn errors_name_the_file() {
        let bad_toml = dir_with(Some("[cache_ttl]\nplan = \"10m\"\n"));
        let msg = resolve_step_cache_ttl(
            None,
            Path::new(""),
            bad_toml.path(),
            "plan",
            None,
            AgentRole::Actor,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("pipeline.toml"), "{msg}");
        // The user switch decides without reading the file.
        assert!(resolve_step_cache_ttl(
            Some(false),
            Path::new(""),
            bad_toml.path(),
            "plan",
            None,
            AgentRole::Actor
        )
        .is_ok());

        let repo = dir_with(None);
        let bad = brief(repo.path(), "bad", "role: actor\ncache_ttl: 10m\n");
        let msg = resolve_step_cache_ttl(
            None,
            Path::new(""),
            repo.path(),
            "bad",
            Some(&bad),
            AgentRole::Actor,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("bad.md"), "{msg}");
        assert!(brief_cache_ttl(&repo.path().join("missing.md")).is_err());
    }

    #[test]
    fn parses_from_str() {
        assert_eq!("5m".parse::<CacheTtl>().unwrap(), CacheTtl::FiveMinutes);
        assert_eq!("1h".parse::<CacheTtl>().unwrap(), CacheTtl::OneHour);
        assert!("10m".parse::<CacheTtl>().is_err());
        assert_eq!(CacheTtl::FiveMinutes.as_str(), "5m");
        assert_eq!(CacheTtl::OneHour.as_str(), "1h");
    }

    #[test]
    fn five_minutes_sets_the_verified_variable_and_one_hour_sets_nothing() {
        assert_eq!(SHORT_CACHE_ENV, ("FORCE_PROMPT_CACHING_5M", "1"));
        assert_eq!(
            cache_ttl_env(CacheTtl::FiveMinutes),
            vec![("FORCE_PROMPT_CACHING_5M".to_string(), "1".to_string())]
        );
        assert!(cache_ttl_env(CacheTtl::OneHour).is_empty());
    }
}
