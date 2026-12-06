//! File-based agent configuration for workflow steps.
//!
//! Reads `.conductor/agents/<name>.md` from the repo root (or worktree).
//! Each agent file uses YAML frontmatter + markdown body (the full prompt).
//!
//! Resolution order for short names (first match wins):
//! 1. `.conductor/workflows/<workflow-name>/agents/<name>.md` — workflow-local override
//! 2. `.conductor/agents/<name>.md` — shared conductor agents
//! 3. `.claude/agents/<name>.md` — Claude Code agents (fallback)
//!
//! Explicit paths (`AgentSpec::Path`) are resolved directly relative to the
//! repository root and bypass the search order.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use runkon_flow::lookup::{FallbackRoots, PipelineLayers};
use serde::Deserialize;

use crate::config::RuntimeConfig;
use crate::error::{ConductorError, Result};
use crate::text_util::parse_frontmatter;

// Re-export moved types from runkon-runtimes
pub use runkon_runtimes::{AgentDef, AgentRole};

/// How to locate an agent — either a short name resolved via search order, or
/// an explicit path relative to the repository root.
///
/// This type belongs to `agent_config` and is independent of the workflow DSL.
/// Callers in the workflow layer convert `AgentRef` (DSL type) to `AgentSpec`
/// before calling [`load_agent`].
#[derive(Debug, Clone)]
pub enum AgentSpec {
    /// Short name (e.g. `plan`) resolved via the search order.
    Name(String),
    /// Explicit path relative to the repository root (e.g. `.claude/agents/plan.md`).
    Path(String),
}

impl AgentSpec {
    /// Human-readable label (the inner string value).
    pub fn label(&self) -> &str {
        match self {
            Self::Name(s) | Self::Path(s) => s.as_str(),
        }
    }
}

/// YAML frontmatter for an agent `.md` file.
#[derive(Debug, Clone, Deserialize)]
struct AgentFrontmatter {
    #[serde(default = "default_role")]
    role: String,
    #[serde(default)]
    can_commit: bool,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    runtime: Option<String>,
}

pub fn default_role() -> String {
    "reviewer".to_string()
}

/// Parse an agent `.md` file into an `AgentDef`.
///
/// `default_runtime` is applied when the frontmatter omits `runtime:`.
/// Falls back to `"cli"` when both are absent (conductor-core system default).
fn parse_agent_file(path: &Path, default_runtime: Option<&str>) -> Result<AgentDef> {
    let content = fs::read_to_string(path).map_err(|e| {
        ConductorError::AgentConfig(format!("Failed to read agent file {}: {e}", path.display()))
    })?;

    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let (frontmatter, body) = match parse_frontmatter(&content) {
        Some(pair) => pair,
        None => {
            // No frontmatter — treat entire content as prompt with defaults.
            return Ok(AgentDef {
                name: file_stem,
                role: AgentRole::Reviewer,
                can_commit: false,
                model: None,
                runtime: default_runtime.unwrap_or("cli").to_string(),
                prompt: content.trim().to_string(),
            });
        }
    };

    let fm: AgentFrontmatter = serde_yml::from_str(frontmatter).map_err(|e| {
        ConductorError::AgentConfig(format!(
            "Invalid YAML frontmatter in {}: {e}",
            path.display()
        ))
    })?;

    let role: AgentRole = fm
        .role
        .parse()
        .map_err(|e: String| ConductorError::AgentConfig(format!("In {}: {e}", path.display())))?;

    if fm.can_commit && role != AgentRole::Actor {
        return Err(ConductorError::AgentConfig(format!(
            "In {}: can_commit requires role: actor",
            path.display()
        )));
    }

    let runtime = fm
        .runtime
        .as_deref()
        .or(default_runtime)
        .unwrap_or("cli")
        .to_string();

    Ok(AgentDef {
        name: file_stem,
        role,
        can_commit: fm.can_commit,
        model: fm.model,
        runtime,
        prompt: body.trim().to_string(),
    })
}

/// Validate that `def.runtime` is compatible with the provided `runtimes` config.
///
/// - Built-in `"claude"` is always valid.
/// - Any other name must be a key in `runtimes`.
/// - When the matching runtime has `supported_models`, `request_model` (or the
///   agent's own `model:`) must be listed; if neither is set the check is skipped
///   (the subprocess will use the host default).
pub fn validate_agent_runtime(
    def: &AgentDef,
    runtimes: &HashMap<String, RuntimeConfig>,
    request_model: Option<&str>,
) -> Result<()> {
    if def.runtime == "claude" || def.runtime == "gemini" {
        return Ok(());
    }
    let rt_config = runtimes.get(&def.runtime).ok_or_else(|| {
        ConductorError::AgentConfig(format!(
            "agent '{}' specifies runtime '{}' which is not defined in config; \
             add a `[runtimes.{}]` section to your config",
            def.name, def.runtime, def.runtime
        ))
    })?;
    if rt_config.supported_models.is_empty() {
        return Ok(());
    }
    let effective_model = request_model.or(def.model.as_deref());
    if let Some(m) = effective_model {
        if !rt_config.supported_models.iter().any(|s| s == m) {
            return Err(ConductorError::AgentConfig(format!(
                "runtime '{}' only accepts models {:?}; \
                 agent '{}' resolved model is '{m}'",
                def.runtime, rt_config.supported_models, def.name
            )));
        }
    }
    Ok(())
}

/// Load an agent definition from an `AgentSpec`.
///
/// - `AgentSpec::Name` — resolved via the search order (workflow-local override,
///   shared conductor agents, Claude Code agents).
/// - `AgentSpec::Path` — resolved as an explicit path relative to the repository
///   root; bypasses the search order entirely.
pub fn load_agent(
    worktree_path: &str,
    repo_path: &str,
    agent_spec: &AgentSpec,
    workflow_name: Option<&str>,
    extra_plugin_dirs: &[String],
) -> Result<AgentDef> {
    load_agent_layered(
        worktree_path,
        repo_path,
        agent_spec,
        workflow_name,
        extra_plugin_dirs,
        &crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path)),
    )
}

/// [`load_agent`] with explicit fallback roots (the pinned pipeline base): each search tier
/// is tried in the worktree, then the repo, then each fallback root, before the next tier.
pub fn load_agent_layered(
    worktree_path: &str,
    repo_path: &str,
    agent_spec: &AgentSpec,
    workflow_name: Option<&str>,
    extra_plugin_dirs: &[String],
    fallback: &FallbackRoots,
) -> Result<AgentDef> {
    match agent_spec {
        AgentSpec::Name(name) => load_agent_by_name(
            worktree_path,
            repo_path,
            name,
            workflow_name,
            extra_plugin_dirs,
            fallback,
        ),
        AgentSpec::Path(rel_path) => load_agent_by_path(
            crate::pipeline::lookup_repo_root_str(worktree_path, repo_path),
            rel_path,
        ),
    }
}

/// First hit of one search tier: the worktree, then the repo, then each fallback root. Each
/// hit must stay inside its root, symlinks included.
fn find_in_tier(
    worktree_path: &str,
    repo_path: &str,
    fallback: &FallbackRoots,
    subdir: &Path,
    filename: &str,
) -> Result<Option<PathBuf>> {
    let repo = crate::pipeline::lookup_repo_root_str(worktree_path, repo_path);
    PipelineLayers::new(Path::new(worktree_path), Path::new(repo), fallback)
        .find_first(&[subdir.to_path_buf()], filename, "Agent")
        .map(|hit| hit.map(|h| h.canonical))
        .map_err(ConductorError::AgentConfig)
}

/// Verify that `path` (canonicalized) is contained within `base` (canonicalized).
/// Returns the canonicalized path on success.
fn validate_path_within_base(path: &Path, base: &str) -> Result<PathBuf> {
    let canonical = path.canonicalize().map_err(|_| {
        ConductorError::AgentConfig(format!("Agent file not found: '{}'", path.display()))
    })?;
    let canonical_base = PathBuf::from(base).canonicalize().map_err(|e| {
        ConductorError::AgentConfig(format!("Failed to canonicalize base '{base}': {e}"))
    })?;
    if !canonical.starts_with(&canonical_base) {
        return Err(ConductorError::AgentConfig(format!(
            "Agent path '{}' escapes the base directory — path traversal is not allowed",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Resolve an agent by short name using the search order.
fn load_agent_by_name(
    worktree_path: &str,
    repo_path: &str,
    name: &str,
    workflow_name: Option<&str>,
    extra_plugin_dirs: &[String],
    fallback: &FallbackRoots,
) -> Result<AgentDef> {
    let filename = format!("{name}.md");

    // 1. Workflow-local override (worktree, repo, then the pinned base)
    if let Some(wf_name) = workflow_name {
        let subdir = Path::new(".conductor")
            .join("workflows")
            .join(wf_name)
            .join("agents");
        if let Some(path) = find_in_tier(worktree_path, repo_path, fallback, &subdir, &filename)? {
            return parse_agent_file(&path, None);
        }
    }

    // 2. Shared conductor agents (worktree, repo, then the pinned base)
    if let Some(path) = find_in_tier(
        worktree_path,
        repo_path,
        fallback,
        Path::new(".conductor/agents"),
        &filename,
    )? {
        return parse_agent_file(&path, None);
    }

    // 3. Claude Code agents fallback (worktree, repo, then the pinned base)
    if let Some(path) = find_in_tier(
        worktree_path,
        repo_path,
        fallback,
        Path::new(".claude/agents"),
        &filename,
    )? {
        return parse_agent_file(&path, None);
    }

    // 4. Extra plugin directories (lowest priority)
    for dir in extra_plugin_dirs {
        let path = Path::new(dir).join("agents").join(&filename);
        if path.is_file() {
            validate_path_within_base(&path, dir)?;
            return parse_agent_file(&path, None);
        }
    }

    let mut searched = String::new();
    if let Some(wf) = workflow_name {
        searched.push_str(&format!("  .conductor/workflows/{wf}/agents/{filename}\n"));
    }
    searched.push_str(&format!("  .conductor/agents/{filename}\n"));
    searched.push_str(&format!("  .claude/agents/{filename}"));
    for dir in extra_plugin_dirs {
        searched.push_str(&format!("\n  {dir}/agents/{filename}"));
    }

    Err(ConductorError::AgentConfig(format!(
        "Agent '{name}' not found. Searched:\n{searched}"
    )))
}

/// Resolve an agent from an explicit path relative to the repository root.
///
/// The path must remain within the repository root (no escaping via `../`).
fn load_agent_by_path(repo_path: &str, rel_path: &str) -> Result<AgentDef> {
    if Path::new(rel_path).is_absolute() {
        return Err(ConductorError::AgentConfig(format!(
            "Explicit agent path '{rel_path}' must be relative, not absolute"
        )));
    }

    let joined = PathBuf::from(repo_path).join(rel_path);
    let canonical = validate_path_within_base(&joined, repo_path)?;

    if !canonical.is_file() {
        return Err(ConductorError::AgentConfig(format!(
            "Agent file not found: '{rel_path}' (resolved to '{}')",
            canonical.display()
        )));
    }

    parse_agent_file(&canonical, None)
}

/// Validate that all agents in `specs` can be resolved, returning the labels of
/// any that are missing.
///
/// This is used by both the CLI `workflow validate` command and the workflow
/// executor to check agent availability before starting a run.
///
/// `extra_plugin_dirs` are additional directories (from `.wf` `plugin_dirs` and
/// CLI `--plugin-dir`) to search for agent definitions. Each directory is probed
/// as `{dir}/agents/{name}.md`.
pub fn find_missing_agents(
    worktree_path: &str,
    repo_path: &str,
    specs: &[AgentSpec],
    workflow_name: Option<&str>,
    extra_plugin_dirs: &[String],
) -> Vec<String> {
    find_missing_agents_layered(
        worktree_path,
        repo_path,
        specs,
        workflow_name,
        extra_plugin_dirs,
        &crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path)),
    )
}

/// [`find_missing_agents`] with explicit fallback roots.
pub fn find_missing_agents_layered(
    worktree_path: &str,
    repo_path: &str,
    specs: &[AgentSpec],
    workflow_name: Option<&str>,
    extra_plugin_dirs: &[String],
    fallback: &FallbackRoots,
) -> Vec<String> {
    specs
        .iter()
        .filter(|spec| {
            load_agent_layered(
                worktree_path,
                repo_path,
                spec,
                workflow_name,
                extra_plugin_dirs,
                fallback,
            )
            .is_err()
        })
        .map(|spec| spec.label().to_string())
        .collect()
}

/// Collect sorted `.md` entries from a directory, returning an empty vec if the
/// directory does not exist.
fn collect_md_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| ConductorError::AgentConfig(format!("Failed to read {}: {e}", dir.display())))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "md"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

/// Load all agent definitions, scanning in priority order (first definition of a
/// name wins, consistent with [`load_agent`] resolution):
///
/// 1. `.conductor/agents/` in the worktree
/// 2. `.conductor/agents/` in the repo root
/// 3. `.claude/agents/` in the worktree
/// 4. `.claude/agents/` in the repo root
pub fn load_all_agents(worktree_path: &str, repo_path: &str) -> Result<Vec<AgentDef>> {
    let lookup_repo = crate::pipeline::lookup_repo_root_str(worktree_path, repo_path);
    let mut search_dirs: Vec<PathBuf> = vec![
        PathBuf::from(worktree_path)
            .join(".conductor")
            .join("agents"),
        PathBuf::from(lookup_repo).join(".conductor").join("agents"),
        PathBuf::from(worktree_path).join(".claude").join("agents"),
        PathBuf::from(lookup_repo).join(".claude").join("agents"),
    ];
    search_dirs.dedup();
    // The pinned pipeline base's agents come last: any repo copy of the same name wins.
    let fallback =
        crate::pipeline::cached_fallback_roots(Path::new(worktree_path), Path::new(repo_path));
    search_dirs.extend(fallback.iter().map(|r| r.join(".conductor").join("agents")));

    let mut seen_names = std::collections::HashSet::new();
    let mut defs = Vec::new();

    for dir in &search_dirs {
        for entry in collect_md_entries(dir)? {
            let def = parse_agent_file(&entry.path(), None)?;
            if seen_names.insert(def.name.clone()) {
                defs.push(def);
            }
        }
    }

    Ok(defs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const TEST_AGENT: &str = "\
---
role: actor
can_commit: true
model: claude-opus-4-6
---

You are a software engineer. The ticket is: {{ticket_id}}

Prior step context: {{prior_context}}

Implement the plan written in PLAN.md.
";

    #[test]
    fn test_parse_agent_file_full() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("implement.md");
        fs::write(&file, TEST_AGENT).unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.name, "implement");
        assert_eq!(def.role, AgentRole::Actor);
        assert!(def.can_commit);
        assert_eq!(def.model.as_deref(), Some("claude-opus-4-6"));
        assert!(def.prompt.contains("{{ticket_id}}"));
        assert!(def.prompt.contains("PLAN.md"));
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_parse_agent_file_defaults() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("review.md");
        fs::write(&file, "---\nrole: reviewer\n---\nYou are a code reviewer.").unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.name, "review");
        assert_eq!(def.role, AgentRole::Reviewer);
        assert!(!def.can_commit);
        assert!(def.model.is_none());
        assert_eq!(def.prompt, "You are a code reviewer.");
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_parse_agent_file_no_frontmatter() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("simple.md");
        fs::write(&file, "Just a plain prompt with no frontmatter.").unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.name, "simple");
        assert_eq!(def.role, AgentRole::Reviewer);
        assert_eq!(def.prompt, "Just a plain prompt with no frontmatter.");
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_runtime_explicit_claude() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(
            &file,
            "---\nrole: actor\nruntime: claude\n---\nPrompt body.",
        )
        .unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "claude");
    }

    #[test]
    fn test_runtime_explicit_cli() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(&file, "---\nrole: actor\nruntime: cli\n---\nPrompt body.").unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_runtime_explicit_gemini() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(
            &file,
            "---\nrole: actor\nruntime: gemini\n---\nPrompt body.",
        )
        .unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "gemini");
    }

    #[test]
    fn test_runtime_default_when_omitted() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(&file, "---\nrole: reviewer\n---\nPrompt body.").unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_runtime_default_no_frontmatter() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(&file, "Prompt body with no frontmatter at all.").unwrap();

        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "cli");
    }

    #[test]
    fn test_runtime_unknown_stored_as_is() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("agent.md");
        fs::write(
            &file,
            "---\nrole: reviewer\nruntime: custom-plugin\n---\nPrompt body.",
        )
        .unwrap();

        // Unknown runtime names are stored as-is; validation is deferred to resolve_runtime
        let def = parse_agent_file(&file, None).unwrap();
        assert_eq!(def.runtime, "custom-plugin");
    }

    #[test]
    fn test_can_commit_requires_actor() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("bad.md");
        fs::write(&file, "---\nrole: reviewer\ncan_commit: true\n---\nPrompt.").unwrap();

        let result = parse_agent_file(&file, None);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("can_commit requires role: actor"));
    }

    #[test]
    fn test_load_agent_resolution_order() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Put agent in repo shared dir
        let repo_agents = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&repo_agents).unwrap();
        fs::write(
            repo_agents.join("plan.md"),
            "---\nrole: actor\n---\nRepo-level plan agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("plan".to_string()),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Repo-level plan agent.");

        // Now add worktree-level override
        let wt_agents = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&wt_agents).unwrap();
        fs::write(
            wt_agents.join("plan.md"),
            "---\nrole: actor\n---\nWorktree-level plan agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("plan".to_string()),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Worktree-level plan agent.");
    }

    #[test]
    fn test_load_agent_workflow_local() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Shared agent
        let agents = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(
            agents.join("plan.md"),
            "---\nrole: actor\n---\nShared plan agent.",
        )
        .unwrap();

        // Workflow-local override
        let wf_agents = worktree
            .path()
            .join(".conductor")
            .join("workflows")
            .join("ticket-to-pr")
            .join("agents");
        fs::create_dir_all(&wf_agents).unwrap();
        fs::write(
            wf_agents.join("plan.md"),
            "---\nrole: actor\n---\nWorkflow-local plan agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("plan".to_string()),
            Some("ticket-to-pr"),
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Workflow-local plan agent.");
    }

    #[test]
    fn test_load_agent_not_found() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let result = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("nonexistent".to_string()),
            None,
            &[],
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("not found"));
    }

    #[test]
    fn test_load_agent_claude_fallback() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Put agent only in .claude/agents/
        let claude_agents = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&claude_agents).unwrap();
        fs::write(
            claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nClaude Code review agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("review".to_string()),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Claude Code review agent.");
    }

    #[test]
    fn test_load_agent_claude_fallback_worktree() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Put agent only in worktree's .claude/agents/
        let claude_agents = worktree.path().join(".claude").join("agents");
        fs::create_dir_all(&claude_agents).unwrap();
        fs::write(
            claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nWorktree Claude Code review agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("review".to_string()),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Worktree Claude Code review agent.");
    }

    #[test]
    fn test_load_agent_claude_worktree_takes_precedence_over_repo() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Both worktree and repo have .claude/agents/ with the same agent
        let wt_claude_agents = worktree.path().join(".claude").join("agents");
        fs::create_dir_all(&wt_claude_agents).unwrap();
        fs::write(
            wt_claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nWorktree Claude agent.",
        )
        .unwrap();

        let repo_claude_agents = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&repo_claude_agents).unwrap();
        fs::write(
            repo_claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nRepo Claude agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("review".to_string()),
            None,
            &[],
        )
        .unwrap();
        // Worktree .claude/agents should win over repo .claude/agents
        assert_eq!(def.prompt, "Worktree Claude agent.");
    }

    #[test]
    fn test_load_agent_conductor_takes_precedence_over_claude() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Both .conductor/agents/ and .claude/agents/ have the agent
        let conductor_agents = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&conductor_agents).unwrap();
        fs::write(
            conductor_agents.join("review.md"),
            "---\nrole: reviewer\n---\nConductor review agent.",
        )
        .unwrap();

        let claude_agents = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&claude_agents).unwrap();
        fs::write(
            claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nClaude Code review agent.",
        )
        .unwrap();

        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("review".to_string()),
            None,
            &[],
        )
        .unwrap();
        // Conductor shared agent should win over .claude/agents/
        assert_eq!(def.prompt, "Conductor review agent.");
    }

    #[test]
    fn test_load_agent_explicit_path() {
        let repo = TempDir::new().unwrap();

        // Create agent at an explicit path
        let agents_dir = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(
            agents_dir.join("code-review.md"),
            "---\nrole: reviewer\n---\nExplicit path review agent.",
        )
        .unwrap();

        let def = load_agent(
            repo.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Path(".claude/agents/code-review.md".to_string()),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(def.prompt, "Explicit path review agent.");
    }

    #[test]
    fn test_load_agent_explicit_path_not_found() {
        let repo = TempDir::new().unwrap();

        let result = load_agent(
            repo.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Path(".claude/agents/nonexistent.md".to_string()),
            None,
            &[],
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("not found") || err.contains("nonexistent"));
    }

    #[test]
    fn test_load_agent_explicit_path_absolute_rejected() {
        let repo = TempDir::new().unwrap();

        let result = load_agent(
            repo.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Path("/etc/passwd".to_string()),
            None,
            &[],
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("absolute"));
    }

    #[test]
    fn test_load_agent_explicit_path_traversal_rejected() {
        let repo = TempDir::new().unwrap();
        // Create a file outside the repo root in a sibling directory
        let sibling = TempDir::new().unwrap();
        fs::write(
            sibling.path().join("evil.md"),
            "---\nrole: reviewer\n---\nEvil agent.",
        )
        .unwrap();

        // Try to escape repo root with ../
        let evil_path = "../evil.md".to_string();
        let result = load_agent(
            repo.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Path(evil_path),
            None,
            &[],
        );
        // Either not found (file doesn't exist at that traversal path) or traversal rejected
        assert!(result.is_err());
    }

    #[test]
    fn test_load_all_agents() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let agents = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("plan.md"), "---\nrole: actor\n---\nPlan.").unwrap();
        fs::write(
            agents.join("review.md"),
            "---\nrole: reviewer\n---\nReview.",
        )
        .unwrap();

        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].name, "plan");
        assert_eq!(defs[1].name, "review");
    }

    #[test]
    fn test_load_all_agents_no_directory() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        assert!(defs.is_empty());
    }

    #[test]
    fn test_load_all_agents_includes_claude_agents() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Only .claude/agents/ — no .conductor/agents/
        let claude_agents = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&claude_agents).unwrap();
        fs::write(
            claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nClaude review agent.",
        )
        .unwrap();

        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "review");
        assert_eq!(defs[0].prompt, "Claude review agent.");
    }

    #[test]
    fn test_load_all_agents_deduplicates_by_name() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // .conductor/agents/ has "plan" — higher priority
        let conductor_agents = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&conductor_agents).unwrap();
        fs::write(
            conductor_agents.join("plan.md"),
            "---\nrole: actor\n---\nConductor plan.",
        )
        .unwrap();

        // .claude/agents/ also has "plan" and adds "review"
        let claude_agents = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&claude_agents).unwrap();
        fs::write(
            claude_agents.join("plan.md"),
            "---\nrole: actor\n---\nClaude plan.",
        )
        .unwrap();
        fs::write(
            claude_agents.join("review.md"),
            "---\nrole: reviewer\n---\nClaude review.",
        )
        .unwrap();

        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();

        // "plan" from .conductor wins; "review" from .claude is added
        assert_eq!(defs.len(), 2);
        let plan = defs.iter().find(|d| d.name == "plan").unwrap();
        assert_eq!(plan.prompt, "Conductor plan.");
        let review = defs.iter().find(|d| d.name == "review").unwrap();
        assert_eq!(review.prompt, "Claude review.");
    }

    #[test]
    fn test_load_all_agents_worktree_takes_precedence() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // Both worktree and repo have .conductor/agents/ with the same name
        let wt_agents = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&wt_agents).unwrap();
        fs::write(
            wt_agents.join("plan.md"),
            "---\nrole: actor\n---\nWorktree conductor plan.",
        )
        .unwrap();

        let repo_agents = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&repo_agents).unwrap();
        fs::write(
            repo_agents.join("plan.md"),
            "---\nrole: actor\n---\nRepo conductor plan.",
        )
        .unwrap();

        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();

        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].prompt, "Worktree conductor plan.");
    }

    #[test]
    fn test_load_all_agents_merges_all_sources() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        // worktree .conductor/agents/: plan
        let wt_conductor = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&wt_conductor).unwrap();
        fs::write(
            wt_conductor.join("plan.md"),
            "---\nrole: actor\n---\nWorktree plan.",
        )
        .unwrap();

        // repo .conductor/agents/: implement
        let repo_conductor = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&repo_conductor).unwrap();
        fs::write(
            repo_conductor.join("implement.md"),
            "---\nrole: actor\n---\nRepo implement.",
        )
        .unwrap();

        // worktree .claude/agents/: lint
        let wt_claude = worktree.path().join(".claude").join("agents");
        fs::create_dir_all(&wt_claude).unwrap();
        fs::write(
            wt_claude.join("lint.md"),
            "---\nrole: reviewer\n---\nWorktree lint.",
        )
        .unwrap();

        // repo .claude/agents/: review
        let repo_claude = repo.path().join(".claude").join("agents");
        fs::create_dir_all(&repo_claude).unwrap();
        fs::write(
            repo_claude.join("review.md"),
            "---\nrole: reviewer\n---\nRepo review.",
        )
        .unwrap();

        let defs = load_all_agents(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
        )
        .unwrap();

        // The worktree has its own .conductor/ and .claude/, so it is the repo
        // layer and the checkout's copies (implement, review) are not searched.
        assert_eq!(defs.len(), 2);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"plan"));
        assert!(names.contains(&"lint"));
        assert!(!names.contains(&"implement"));
        assert!(!names.contains(&"review"));
    }

    #[test]
    fn test_load_agent_via_extra_plugin_dirs() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let plugin = TempDir::new().unwrap();

        // Agent only exists in the plugin directory
        let plugin_agents = plugin.path().join("agents");
        fs::create_dir_all(&plugin_agents).unwrap();
        fs::write(
            plugin_agents.join("executor.md"),
            "---\nrole: actor\n---\nPlugin executor agent.",
        )
        .unwrap();

        let plugin_dirs = vec![plugin.path().to_str().unwrap().to_string()];
        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("executor".to_string()),
            None,
            &plugin_dirs,
        )
        .unwrap();
        assert_eq!(def.prompt, "Plugin executor agent.");
    }

    #[test]
    fn test_load_agent_local_takes_precedence_over_plugin_dirs() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let plugin = TempDir::new().unwrap();

        // Agent exists in both .conductor/agents/ and plugin dir
        let conductor_agents = repo.path().join(".conductor").join("agents");
        fs::create_dir_all(&conductor_agents).unwrap();
        fs::write(
            conductor_agents.join("executor.md"),
            "---\nrole: actor\n---\nLocal conductor executor.",
        )
        .unwrap();

        let plugin_agents = plugin.path().join("agents");
        fs::create_dir_all(&plugin_agents).unwrap();
        fs::write(
            plugin_agents.join("executor.md"),
            "---\nrole: actor\n---\nPlugin executor agent.",
        )
        .unwrap();

        let plugin_dirs = vec![plugin.path().to_str().unwrap().to_string()];
        let def = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("executor".to_string()),
            None,
            &plugin_dirs,
        )
        .unwrap();
        // Local .conductor/agents/ should win over plugin dirs
        assert_eq!(def.prompt, "Local conductor executor.");
    }

    #[test]
    fn test_load_agent_not_found_error_includes_plugin_dirs() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();

        let plugin_dirs = vec!["/some/plugin/dir".to_string()];
        let result = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name("nonexistent".to_string()),
            None,
            &plugin_dirs,
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("not found"));
        assert!(err.contains("/some/plugin/dir/agents/nonexistent.md"));
    }

    #[test]
    fn test_agent_role_display_and_parse() {
        assert_eq!(AgentRole::Actor.to_string(), "actor");
        assert_eq!(AgentRole::Reviewer.to_string(), "reviewer");
        assert_eq!("actor".parse::<AgentRole>().unwrap(), AgentRole::Actor);
        assert_eq!(
            "reviewer".parse::<AgentRole>().unwrap(),
            AgentRole::Reviewer
        );
        assert!("invalid".parse::<AgentRole>().is_err());
    }

    #[test]
    fn test_load_agent_name_absolute_rejected() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        // Agent file exists completely outside the search bases.
        fs::write(
            outside.path().join("secret.md"),
            "---\nrole: reviewer\n---\nSecret.",
        )
        .unwrap();

        // When name begins with '/', filename becomes absolute and PathBuf::join
        // discards the base/subdir, making the resolved path escape the search bases.
        let name = format!("{}/secret", outside.path().display());

        let result = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name(name),
            None,
            &[],
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("path traversal") || err.contains("escapes"),
            "Expected path traversal error, got: {err}"
        );
    }

    #[test]
    fn test_load_agent_name_traversal_rejected() {
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let evil_dir = TempDir::new().unwrap();

        // Agent file exists in a sibling temp dir outside the search bases.
        fs::write(
            evil_dir.path().join("evil.md"),
            "---\nrole: reviewer\n---\nEvil.",
        )
        .unwrap();

        // The OS resolves `..` components only when intermediate directories exist.
        // Create the agents dir so the traversal path resolves to the actual file.
        let agents_dir = worktree.path().join(".conductor").join("agents");
        fs::create_dir_all(&agents_dir).unwrap();

        // Both TempDirs should share the same parent (e.g. /tmp or /var/.../T/).
        // From worktree/.conductor/agents/ (3 levels deep), going up 3 times
        // reaches the common parent, then we descend into evil_dir.
        let wt_parent = worktree.path().parent().unwrap();
        let evil_parent = evil_dir.path().parent().unwrap();
        if wt_parent != evil_parent {
            // Platforms where temp dirs have different parents — skip.
            return;
        }
        let evil_dir_name = evil_dir.path().file_name().unwrap().to_str().unwrap();
        let name = format!("../../../{evil_dir_name}/evil");

        let result = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name(name),
            None,
            &[],
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("path traversal") || err.contains("escapes"),
            "Expected path traversal error, got: {err}"
        );
    }

    #[test]
    fn test_load_agent_plugin_dir_traversal_rejected() {
        let plugin = TempDir::new().unwrap();
        let worktree = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        // Agent file exists completely outside the plugin dir.
        fs::write(
            outside.path().join("stolen.md"),
            "---\nrole: reviewer\n---\nStolen.",
        )
        .unwrap();

        // Absolute name causes PathBuf::join to discard the plugin dir prefix.
        let name = format!("{}/stolen", outside.path().display());

        let plugin_dirs = vec![plugin.path().to_str().unwrap().to_string()];
        let result = load_agent(
            worktree.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            &AgentSpec::Name(name),
            None,
            &plugin_dirs,
        );
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("path traversal") || err.contains("escapes"),
            "Expected path traversal error, got: {err}"
        );
    }

    // ── validate_agent_runtime ───────────────────────────────────────────────

    fn make_def(runtime: &str, model: Option<&str>) -> AgentDef {
        AgentDef {
            name: "test-agent".to_string(),
            role: AgentRole::Reviewer,
            can_commit: false,
            model: model.map(String::from),
            runtime: runtime.to_string(),
            prompt: String::new(),
        }
    }

    #[test]
    fn validate_agent_runtime_builtin_claude_always_ok() {
        let runtimes = HashMap::new();
        let def = make_def("claude", None);
        assert!(validate_agent_runtime(&def, &runtimes, None).is_ok());
    }

    #[test]
    fn validate_agent_runtime_builtin_gemini_always_ok() {
        let runtimes = HashMap::new();
        let def = make_def("gemini", None);
        assert!(
            validate_agent_runtime(&def, &runtimes, None).is_ok(),
            "gemini is a built-in runtime and must not require a config entry"
        );
    }

    #[test]
    fn validate_agent_runtime_claude_ignores_supported_models() {
        // Regression: when `runtimes.claude.supported_models` is populated (e.g. from
        // a custom_models migration or user-configured custom Claude models), the
        // built-in claude runtime must NOT enforce that list as a strict allowlist —
        // those entries are additive picker rows, not a replacement for KNOWN_MODELS.
        let mut runtimes = HashMap::new();
        runtimes.insert(
            "claude".to_string(),
            RuntimeConfig {
                supported_models: vec!["claude-opus-4-7".to_string()],
                ..RuntimeConfig::default()
            },
        );
        let def = make_def("claude", None);
        assert!(
            validate_agent_runtime(&def, &runtimes, Some("claude-sonnet-4-6")).is_ok(),
            "claude runtime must accept built-in models even when supported_models is set"
        );
    }

    #[test]
    fn validate_agent_runtime_missing_named_runtime_is_error() {
        let runtimes = HashMap::new();
        let def = make_def("my-local", None);
        let err = validate_agent_runtime(&def, &runtimes, None).unwrap_err();
        assert!(
            err.to_string().contains("my-local"),
            "error must mention runtime name, got: {err}"
        );
    }

    #[test]
    fn validate_agent_runtime_empty_supported_models_ok_for_any_model() {
        let mut runtimes = HashMap::new();
        runtimes.insert("my-rt".to_string(), RuntimeConfig::default());
        let def = make_def("my-rt", Some("any-model"));
        assert!(validate_agent_runtime(&def, &runtimes, None).is_ok());
    }

    #[test]
    fn validate_agent_runtime_model_in_list_ok() {
        let mut runtimes = HashMap::new();
        let rt = RuntimeConfig {
            supported_models: vec!["allowed-model".to_string()],
            ..RuntimeConfig::default()
        };
        runtimes.insert("my-rt".to_string(), rt);
        let def = make_def("my-rt", None);
        assert!(validate_agent_runtime(&def, &runtimes, Some("allowed-model")).is_ok());
    }

    #[test]
    fn validate_agent_runtime_model_not_in_list_is_error() {
        let mut runtimes = HashMap::new();
        let rt = RuntimeConfig {
            supported_models: vec!["allowed-model".to_string()],
            ..RuntimeConfig::default()
        };
        runtimes.insert("my-rt".to_string(), rt);
        let def = make_def("my-rt", None);
        let err = validate_agent_runtime(&def, &runtimes, Some("disallowed-model")).unwrap_err();
        assert!(
            err.to_string().contains("allowed-model"),
            "error must list accepted models, got: {err}"
        );
        assert!(
            err.to_string().contains("disallowed-model"),
            "error must name the rejected model, got: {err}"
        );
    }

    #[test]
    fn validate_agent_runtime_no_model_set_skips_check() {
        let mut runtimes = HashMap::new();
        let rt = RuntimeConfig {
            supported_models: vec!["allowed-model".to_string()],
            ..RuntimeConfig::default()
        };
        runtimes.insert("my-rt".to_string(), rt);
        // No model on def, no request_model → subprocess picks host default; check is skipped.
        let def = make_def("my-rt", None);
        assert!(validate_agent_runtime(&def, &runtimes, None).is_ok());
    }
}

#[cfg(test)]
mod worktree_layer_tests {
    use super::*;

    fn tree(agent_body: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".conductor/agents");
        std::fs::create_dir_all(&agents).unwrap();
        if let Some(b) = agent_body {
            std::fs::write(
                agents.join("a.md"),
                format!("---\nrole: actor\n---\n\n{b}\n"),
            )
            .unwrap();
        }
        dir
    }

    fn load(wt: &Path, checkout: &Path, base: &Path) -> Result<AgentDef> {
        let fallback = FallbackRoots::new([base]).unwrap();
        load_agent_layered(
            wt.to_str().unwrap(),
            checkout.to_str().unwrap(),
            &AgentSpec::Name("a".into()),
            None,
            &[],
            &fallback,
        )
    }

    #[test]
    fn the_base_copy_wins_over_a_stale_checkout_copy() {
        let (checkout, wt, base) = (tree(Some("stale")), tree(None), tree(Some("base")));
        let def = load(wt.path(), checkout.path(), base.path()).unwrap();
        assert!(def.prompt.contains("base"), "got {:?}", def.prompt);
    }

    #[test]
    fn a_worktree_without_a_conductor_dir_still_finds_the_checkouts_copy() {
        let checkout = tree(Some("stale"));
        let wt = tempfile::tempdir().unwrap();
        let base = tree(Some("base"));
        let def = load(wt.path(), checkout.path(), base.path()).unwrap();
        assert!(def.prompt.contains("stale"), "got {:?}", def.prompt);
    }
}
