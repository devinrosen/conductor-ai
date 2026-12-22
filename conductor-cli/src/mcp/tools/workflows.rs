use std::collections::HashMap;

use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_arg, get_bool_arg, tool_err, tool_ok};
use crate::mcp::resources::format_workflow_def;

/// Resolve the working directory path for a tool call.
///
/// Returns the worktree's path if `worktree_slug` is `Some`, otherwise falls
/// back to the repo's own `local_path`. Returns `Err(CallToolResult)` on
/// lookup failure so callers can propagate with `return`.
fn resolve_wt_path(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
    repo: &conductor_core::repo::Repo,
    worktree_slug: Option<&str>,
) -> Result<String, CallToolResult> {
    if let Some(wt_slug) = worktree_slug {
        use conductor_core::worktree::WorktreeManager;
        let wt_mgr = WorktreeManager::new(conn, config);
        match wt_mgr.get_by_slug_or_branch(&repo.id, wt_slug) {
            Ok(wt) => Ok(wt.path),
            Err(e) => Err(tool_err(e)),
        }
    } else {
        Ok(repo.local_path.clone())
    }
}

/// Load the definition a run will execute: the target's own
/// `.conductor/workflows/<name>.wf`, falling back to the repo's checkout when
/// the target has none. `working_dir` is the resolved worktree path, or the
/// repo path for repo-targeted runs.
fn load_run_workflow_def(
    working_dir: &str,
    repo_path: &str,
    workflow_name: &str,
) -> Result<conductor_core::workflow::WorkflowDef, CallToolResult> {
    conductor_core::workflow::load_def_for_run(working_dir, repo_path, workflow_name)
        .map_err(|e| tool_err(format!("Failed to load workflow '{workflow_name}': {e}")))
}

pub(super) fn tool_list_workflows(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::RepoManager;

    let repo_slug = require_arg!(args, "repo");
    let conn = &conductor.conn;
    let config = &conductor.config;
    let repo_mgr = RepoManager::new(conn, config);
    let repo = match repo_mgr.get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    let wt_path = match resolve_wt_path(conn, config, &repo, get_arg(args, "worktree")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let (defs, warnings) = match conductor_core::workflow::list_defs(&wt_path, &repo.local_path) {
        Ok(v) => v,
        Err(e) => return tool_err(e),
    };
    let mut out = String::new();
    for w in &warnings {
        out.push_str(&format!(
            "warning: Failed to parse {}: {}\n",
            w.file, w.message
        ));
    }
    if defs.is_empty() {
        out.push_str(&format!("No workflow definitions found in {repo_slug}."));
    } else {
        for def in defs {
            out.push_str(&format_workflow_def(&def));
        }
    }
    tool_ok(out)
}

pub(super) fn tool_validate_workflow(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::RepoManager;

    let repo_slug = require_arg!(args, "repo");
    let workflow_name = require_arg!(args, "workflow");

    let conn = &conductor.conn;
    let config = &conductor.config;
    let repo = match RepoManager::new(conn, config).get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };

    let wt_path = match resolve_wt_path(conn, config, &repo, get_arg(args, "worktree")) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let repo_path = repo.local_path.clone();

    let workflow =
        match conductor_core::workflow::load_def_for_run(&wt_path, &repo_path, workflow_name) {
            Ok(w) => w,
            Err(e) => return tool_err(e),
        };

    let known_bots: std::collections::HashSet<String> =
        config.github.apps.keys().cloned().collect();

    let entry =
        conductor_core::workflow::validate_single(&wt_path, &repo_path, &workflow, &known_bots);

    format_validation_result(workflow_name, &entry)
}

/// Draw a workflow as a Mermaid flowchart (or its graph as JSON), as
/// `conductor workflow diagram` does.
pub(super) fn tool_workflow_diagram(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::RepoManager;
    use conductor_core::workflow::{DiagramFormat, DiagramOptions, DiagramSource};

    let file = get_arg(args, "file").filter(|s| !s.is_empty());
    let template_file = get_arg(args, "template_file").filter(|s| !s.is_empty());
    let source = match (get_arg(args, "workflow"), file, template_file) {
        (_, Some(path), _) => DiagramSource::File(path.into()),
        (_, _, Some(path)) => DiagramSource::TemplateFile(path.into()),
        (Some(name), None, None) if !name.is_empty() => DiagramSource::Name(name.to_string()),
        _ => {
            return tool_err(
                "Missing required argument: workflow (or file / template_file)".to_string(),
            )
        }
    };
    let format = match get_arg(args, "format")
        .unwrap_or("mermaid")
        .parse::<DiagramFormat>()
    {
        Ok(f) => f,
        Err(e) => return tool_err(e),
    };
    let depth = match args.get("depth") {
        None | Some(Value::Null) => 0,
        Some(v) => match v
            .as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .and_then(|n| u32::try_from(n).ok())
        {
            Some(n) => n,
            None => return tool_err("depth must be a non-negative integer".to_string()),
        },
    };

    let conn = &conductor.conn;
    let config = &conductor.config;
    let (wt_path, repo_path) = match get_arg(args, "repo").filter(|s| !s.is_empty()) {
        Some(repo_slug) => {
            let repo = match RepoManager::new(conn, config).get_by_slug(repo_slug) {
                Ok(r) => r,
                Err(e) => return tool_err(e),
            };
            let wt_path = match resolve_wt_path(conn, config, &repo, get_arg(args, "worktree")) {
                Ok(p) => p,
                Err(e) => return e,
            };
            (wt_path, repo.local_path.clone())
        }
        // A file with no repo: workflows and scripts are looked up next to the file.
        None => match file.or(template_file) {
            Some(path) => {
                let dir = std::path::Path::new(path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (dir.clone(), dir)
            }
            None => return tool_err("Missing required argument: repo".to_string()),
        },
    };

    // Fetch the pinned pipeline base if it isn't cached, as the validate tool does.
    if let Err(e) = conductor_core::pipeline::RunPipeline::resolve(
        std::path::Path::new(&wt_path),
        std::path::Path::new(&repo_path),
        conductor_core::pipeline::FetchPolicy::FetchIfMissing,
    ) {
        return tool_err(e);
    }

    let options = DiagramOptions {
        depth,
        collapse_do: get_bool_arg(args, "collapse_do"),
        focus: get_arg(args, "focus")
            .filter(|s| !s.is_empty())
            .map(String::from),
        format,
        validate: !get_bool_arg(args, "no_validate"),
    };
    let known_bots: std::collections::HashSet<String> =
        config.github.apps.keys().cloned().collect();
    match conductor_core::workflow::draw_diagram(
        &source,
        &wt_path,
        &repo_path,
        &options,
        &known_bots,
    ) {
        Ok(text) => tool_ok(text),
        Err(e) => tool_err(e),
    }
}

/// Format a [`WorkflowValidationEntry`] into a [`CallToolResult`].
///
/// Extracted so that each branch (pass, warnings-only, errors) is independently
/// testable without needing a full repo + DB setup.
fn format_validation_result(
    workflow_name: &str,
    entry: &conductor_core::workflow::WorkflowValidationEntry,
) -> CallToolResult {
    let mut errors: Vec<String> = Vec::new();
    for err in &entry.errors {
        errors.push(err.to_string());
    }

    let mut warnings: Vec<String> = Vec::new();
    for w in &entry.warnings {
        warnings.push(w.message.to_string());
    }

    let mut warning_section = if warnings.is_empty() {
        String::new()
    } else {
        let warning_list = warnings
            .iter()
            .map(|w| format!("- {w}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n\nWarnings:\n{warning_list}")
    };
    // Non-blocking notes, such as an optional hook no layer fills (#3544).
    if !entry.info.is_empty() {
        let info_list = entry
            .info
            .iter()
            .map(|n| format!("- {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        warning_section.push_str(&format!("\n\nInfo:\n{info_list}"));
    }

    if errors.is_empty() {
        tool_ok(format!(
            "status: PASS\n\nWorkflow '{workflow_name}' is valid.{warning_section}"
        ))
    } else {
        let error_list = errors
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        tool_ok(format!(
            "status: FAIL\n\nErrors:\n{error_list}{warning_section}"
        ))
    }
}

pub(super) fn tool_run_workflow(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::RepoManager;
    use conductor_core::worktree::WorktreeManager;

    let workflow_name = require_arg!(args, "workflow");
    let repo_slug = require_arg!(args, "repo");
    let worktree_slug = get_arg(args, "worktree");
    let pr_arg = get_arg(args, "pr");
    let dry_run = get_bool_arg(args, "dry_run");

    // pr and worktree are mutually exclusive
    if pr_arg.is_some() && worktree_slug.is_some() {
        return tool_err("pr and worktree are mutually exclusive — provide one or the other");
    }

    // Validate and parse pr number early, before any DB access.
    let pr_number: Option<i64> = if let Some(pr_str) = pr_arg {
        match crate::helpers::parse_pr_arg(pr_str) {
            Ok(n) => Some(n),
            Err(e) => return tool_err(e),
        }
    } else {
        None
    };

    // Extract optional inputs object
    let inputs: HashMap<String, String> = match args.get("inputs") {
        None => HashMap::new(),
        Some(Value::Object(map)) => {
            let mut result = HashMap::new();
            for (k, v) in map {
                match v.as_str() {
                    Some(s) => {
                        result.insert(k.clone(), s.to_string());
                    }
                    None => return tool_err(format!("inputs.{k} must be a string value")),
                }
            }
            result
        }
        Some(other) => return tool_err(format!("inputs must be an object, got: {other}")),
    };

    let conn = &conductor.conn;
    let config = &conductor.config;
    let repo_mgr = RepoManager::new(conn, config);
    let repo = match repo_mgr.get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };

    // Resolve ticket_id from inputs if provided, the same way the run itself does
    // (#3711): a ticket ULID, an issue number, `#N` or another source ID of this repo.
    // Failing here gives the tool caller the error before anything is launched.
    // Lenient on a dry run, as the run itself is.
    let resolved_ticket =
        match conductor_core::workflow::resolve_ticket_input(conn, Some(&repo), &inputs, dry_run) {
            Ok(t) => t,
            Err(e) => return tool_err(e),
        };

    // Resolve worktree: either from `worktree` slug or from `pr` number/URL
    let (worktree, working_dir, target_label) = if let Some(pr_number) = pr_number {
        // The PR's head branch (from GitHub), then the local worktree for it.
        let wt = match crate::helpers::resolve_pr_worktree(
            conn,
            config,
            &repo,
            pr_number,
            "conductor_create_worktree",
        ) {
            Ok(wt) => wt,
            Err(e) => return tool_err(e),
        };
        let path = wt.path.clone();
        (Some(wt), path, format!("{}#{}", repo_slug, pr_number))
    } else if let Some(wt_slug) = worktree_slug {
        let wt_mgr = WorktreeManager::new(conn, config);
        match wt_mgr.get_by_slug_or_branch(&repo.id, wt_slug) {
            Ok(wt) => {
                let path = wt.path.clone();
                (Some(wt), path, repo_slug.to_string())
            }
            Err(e) => return tool_err(e),
        }
    } else {
        (None, repo.local_path.clone(), repo_slug.to_string())
    };

    // A worktree linked to a ticket binds the run to it, as on the CLI, and the
    // run fills an absent `ticket_id` input from it (#3971); an input naming
    // another ticket is refused here, before anything is launched (#3953).
    // The run itself checks again. A dry run is exempt, as the run itself is.
    let linked_ticket_id = worktree.as_ref().and_then(|wt| wt.ticket_id.clone());
    if let (Some(tid), false) = (linked_ticket_id.as_deref(), dry_run) {
        let checked = conductor_core::tickets::TicketSyncer::new(conn)
            .get_by_id(tid)
            .and_then(|t| {
                conductor_core::workflow::refuse_mismatched_ticket_input(
                    conn,
                    Some(&repo),
                    &t,
                    worktree.as_ref(),
                    &inputs,
                )
            });
        if let Err(e) = checked {
            return tool_err(e);
        }
    }
    let run_ticket_id = linked_ticket_id.or_else(|| resolved_ticket.map(|t| t.id));
    let worktree_id = worktree.map(|wt| wt.id);

    // Validate the definition here so a bad workflow name fails before spawning.
    let workflow_def = match load_run_workflow_def(&working_dir, &repo.local_path, workflow_name) {
        Ok(def) => def,
        Err(e) => return e,
    };

    // Usage admission (#3491), checked here and passed on: the probe can take
    // longer than the 30 s this call waits for the child to report its run ID.
    // A dry run uses no usage and is never checked.
    let usage_admission = if dry_run {
        None
    } else {
        match conductor_core::usage::admission::admit_workflow(
            conn,
            config,
            &workflow_def,
            Some(&repo.id),
            &repo.local_path,
            &working_dir,
            get_bool_arg(args, "force"),
        ) {
            Ok(d) => Some(d),
            Err(e) => return tool_err(e),
        }
    };

    // The run executes in its own process on the installed binary (#3124); this
    // call waits for that process to report the run ID, or the startup error.
    let repo_id = repo.id.clone();
    let spec = crate::background::LaunchSpec::Run {
        workflow_name: workflow_name.to_string(),
        worktree_id,
        working_dir,
        repo_path: repo.local_path,
        ticket_id: run_ticket_id,
        repo_id: Some(repo.id),
        inputs,
        dry_run,
        target_label: Some(target_label),
        db_path: Some(conductor.conn_db_path()),
        usage_admission,
    };
    let full_pool = if dry_run {
        None
    } else {
        full_pool_note(conductor, workflow_name, &repo_id)
    };
    let launched = match crate::background::launch::launch(&spec) {
        Ok(l) => l,
        Err(e) => return tool_err(format!("Workflow failed to start: {e:#}")),
    };

    let mut started = format_run_started(
        workflow_name,
        &launched.run_id,
        dry_run,
        &launched.build_line(),
    );
    if let Some(note) = full_pool {
        started.push_str(&format!("\n{note}"));
    }
    tool_ok(started)
}

/// That the run waits for a place, as `conductor workflow run` says it. Only a note, so a lookup
/// that fails is no error.
fn full_pool_note(conductor: &Conductor, workflow: &str, repo_id: &str) -> Option<String> {
    conductor_core::queue::pools::full_pool_note(
        &conductor.conn,
        &conductor.config.queue,
        workflow,
        Some(repo_id),
        chrono::Utc::now(),
    )
    .unwrap_or_else(|e| {
        tracing::warn!("looking up the run's pool failed: {e}");
        None
    })
}

fn format_run_started(
    workflow_name: &str,
    run_id: &str,
    dry_run: bool,
    build_line: &str,
) -> String {
    format!(
        "Workflow '{workflow_name}' started.\nrun_id: {run_id}\nstatus: pending\ndry_run: {dry_run}{build_line}\nWait for it with conductor_wait_run (or check progress with conductor_get_run)."
    )
}

pub(super) fn tool_list_templates(
    _conductor: &Conductor,
    _args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::workflow_template::list_embedded_templates;

    let templates = list_embedded_templates();
    if templates.is_empty() {
        return tool_ok("No workflow templates available.");
    }

    let mut out = String::new();
    for t in &templates {
        let targets = if t.metadata.target_types.is_empty() {
            "any".to_string()
        } else {
            t.metadata.target_types.join(", ")
        };
        out.push_str(&format!(
            "name: {}\nversion: {}\ndescription: {}\ntargets: {}\n",
            t.metadata.name, t.metadata.version, t.metadata.description, targets
        ));
        if !t.metadata.hints.is_empty() {
            out.push_str("hints:\n");
            for h in &t.metadata.hints {
                out.push_str(&format!("  - {h}\n"));
            }
        }
        out.push('\n');
    }
    tool_ok(out)
}

pub(super) fn tool_instantiate_template(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::RepoManager;
    use conductor_core::workflow_template::{
        build_instantiation_prompt, collect_existing_workflow_names, get_embedded_template,
    };
    use conductor_core::worktree::WorktreeManager;

    let template_name = require_arg!(args, "template");
    let repo_slug = require_arg!(args, "repo");
    let worktree_slug = get_arg(args, "worktree");

    let tmpl = match get_embedded_template(template_name) {
        Some(t) => t,
        None => {
            return tool_err(format!(
                "Template '{template_name}' not found. Use conductor_list_templates to see available templates."
            ))
        }
    };

    let conn = &conductor.conn;
    let config = &conductor.config;

    let repo = match RepoManager::new(conn, config).get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };

    let working_dir = if let Some(wt_slug) = worktree_slug {
        let wt_mgr = WorktreeManager::new(conn, config);
        match wt_mgr.get_by_slug_or_branch(&repo.id, wt_slug) {
            Ok(wt) => wt.path,
            Err(e) => return tool_err(e),
        }
    } else {
        repo.local_path.clone()
    };

    let existing_names = collect_existing_workflow_names(&working_dir, &repo.local_path);

    let prompt_result = build_instantiation_prompt(&tmpl, &working_dir, &existing_names);

    tool_ok(format!(
        "template: {} v{}\nsuggested_filename: {}\nprompt_length: {}\n\n--- Agent Prompt ---\n\n{}",
        tmpl.metadata.name,
        tmpl.metadata.version,
        prompt_result.suggested_filename,
        prompt_result.prompt.len(),
        prompt_result.prompt,
    ))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::test_helpers::make_test_conductor;
    use super::*;
    use serde_json::Value;

    fn empty_args() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    fn args_with(key: &str, val: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(val.to_string()));
        m
    }

    /// Write a minimal `.conductor/workflows/<name>.wf` file under a temp dir
    /// and return the temp dir (kept alive).
    fn make_wf_dir_with_workflow(name: &str, content: &str) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let wf_dir = dir.path().join(".conductor").join("workflows");
        std::fs::create_dir_all(&wf_dir).expect("create workflow dir");
        std::fs::write(wf_dir.join(format!("{name}.wf")), content).expect("write wf file");
        dir
    }

    #[test]
    fn test_dispatch_list_workflows_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_list_workflows(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_list_workflows_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_list_workflows(&conductor, &args_with("repo", "ghost-repo"));
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_list_workflows_includes_input_schema() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow deploy {
    meta { description = "Deploy to production" trigger = "manual" targets = ["worktree"] }
    inputs {
        env required description = "Target environment"
        dry_run default = "false" description = "Skip actual deploy"
    }
    call deployer
}
"#;
        let wf_dir = make_wf_dir_with_workflow("deploy", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register("my-repo", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = tool_list_workflows(&conductor, &args_with("repo", "my-repo"));
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");

        assert!(text.contains("name: deploy"), "missing name; got: {text}");
        assert!(
            text.contains("description: Deploy to production"),
            "missing description; got: {text}"
        );
        assert!(
            text.contains("inputs:"),
            "missing inputs section; got: {text}"
        );
        assert!(text.contains("name: env"), "missing env input; got: {text}");
        assert!(
            text.contains("required: true"),
            "env should be required; got: {text}"
        );
        assert!(
            text.contains("description: Target environment"),
            "missing input description; got: {text}"
        );
        assert!(
            text.contains("name: dry_run"),
            "missing dry_run input; got: {text}"
        );
        assert!(
            text.contains("required: false"),
            "dry_run should not be required; got: {text}"
        );
        assert!(
            text.contains("default: false"),
            "missing default; got: {text}"
        );
        assert!(
            text.contains("type: string"),
            "inputs should show type: string; got: {text}"
        );
        // Drop wf_dir after assertions so tempdir lives long enough.
        drop(wf_dir);
    }

    #[test]
    fn test_dispatch_list_workflows_boolean_inputs_show_type() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow ticket-to-pr {
    meta { description = "Turn a ticket into a PR" trigger = "manual" targets = ["worktree"] }
    inputs {
        ticket_id required description = "Ticket to process"
        qualify boolean default = "false" description = "Run qualify step"
        auto_merge boolean default = "false" description = "Auto-merge when ready"
    }
    call agent
}
"#;
        let wf_dir = make_wf_dir_with_workflow("ticket-to-pr", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register("my-repo2", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = tool_list_workflows(&conductor, &args_with("repo", "my-repo2"));
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");

        assert!(
            text.contains("type: boolean"),
            "boolean inputs should show type: boolean; got: {text}"
        );
        assert!(
            text.contains("type: string"),
            "string inputs should show type: string; got: {text}"
        );
        drop(wf_dir);
    }

    #[test]
    fn test_dispatch_list_workflows_description_only_input_is_required() {
        // Regression test: an input declared with only a description must remain required.
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow w {
    meta { description = "test" trigger = "manual" targets = ["worktree"] }
    inputs {
        ticket_id description = "The ticket to work on"
    }
    call agent
}
"#;
        let wf_dir = make_wf_dir_with_workflow("w", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register("my-repo", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = tool_list_workflows(&conductor, &args_with("repo", "my-repo"));
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");

        assert!(
            text.contains("required: true"),
            "input with only a description must be required; got: {text}"
        );
        drop(wf_dir);
    }

    #[test]
    fn test_dispatch_list_workflows_includes_targets() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow deploy {
    meta { description = "Deploy" trigger = "manual" targets = ["worktree"] }
    call deployer
}
"#;
        let wf_dir = make_wf_dir_with_workflow("deploy", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register("my-repo-tgt", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = tool_list_workflows(&conductor, &args_with("repo", "my-repo-tgt"));
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");

        assert!(
            text.contains("targets: [worktree]"),
            "missing targets field; got: {text}"
        );
        drop(wf_dir);
    }

    #[test]
    fn test_dispatch_list_workflows_includes_group() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow review {
    meta { description = "Review PR" trigger = "manual" group = "MyGroup" }
    call reviewer
}
"#;
        let wf_dir = make_wf_dir_with_workflow("review", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register("my-repo-grp", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = tool_list_workflows(&conductor, &args_with("repo", "my-repo-grp"));
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");

        assert!(
            text.contains("group: MyGroup"),
            "missing group field; got: {text}"
        );
        drop(wf_dir);
    }

    #[test]
    fn test_dispatch_run_workflow_missing_args() {
        let (_f, conductor) = make_test_conductor();
        // Missing both "workflow" and "repo"
        let result = tool_run_workflow(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_run_workflow_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_run_workflow_inputs_as_object() {
        let (_f, conductor) = make_test_conductor();
        let mut inputs_map = serde_json::Map::new();
        inputs_map.insert("key1".to_string(), Value::String("val1".to_string()));
        inputs_map.insert("key2".to_string(), Value::String("val2".to_string()));
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("inputs".to_string(), Value::Object(inputs_map));
        // Should fail at repo lookup, not at inputs parsing
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let content = format!("{result:?}");
        assert!(
            !content.contains("inputs must be an object"),
            "Should not fail on inputs parsing"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_inputs_as_string_fails() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert(
            "inputs".to_string(),
            Value::String(r#"{"key":"val"}"#.to_string()),
        );
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let content = format!("{result:?}");
        assert!(
            content.contains("inputs must be an object"),
            "Should fail with inputs type error"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_inputs_non_string_value_fails() {
        let (_f, conductor) = make_test_conductor();
        let mut inputs_map = serde_json::Map::new();
        inputs_map.insert("count".to_string(), Value::Number(42.into()));
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("inputs".to_string(), Value::Object(inputs_map));
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let content = format!("{result:?}");
        assert!(
            content.contains("inputs.count must be a string value"),
            "Should fail with per-key type error"
        );
    }

    #[test]
    fn test_run_workflow_response_format_includes_status_pending() {
        // Verify the response format string includes `status: pending`.
        // This guards against accidental removal of the field without needing
        // a full end-to-end workflow execution.
        let workflow_name = "my-wf";
        let run_id = "01HXXXXXXXXXXXXXXXXXXXXXXX";
        let dry_run = false;
        let response = format_run_started(workflow_name, run_id, dry_run, "");
        assert!(
            response.contains("status: pending"),
            "response must include status field: {response}"
        );
        assert!(
            response.contains(&format!("run_id: {run_id}")),
            "response must include run_id: {response}"
        );
    }

    #[test]
    fn test_run_workflow_response_reports_the_runs_build() {
        let response = format_run_started("wf", "r1", false, "\nbuild: conductor 0.19.0 abc1234");
        assert!(
            response.contains("dry_run: false\nbuild: conductor 0.19.0 abc1234\nWait for it"),
            "{response}"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_dry_run_flag_parsed() {
        let (_f, conductor) = make_test_conductor();
        // dry_run: true should be accepted and reach the repo lookup (not fail on arg parsing)
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("dry_run".to_string(), Value::Bool(true));
        let result = tool_run_workflow(&conductor, &args);
        // Should fail at repo lookup (ghost-repo not registered), not at arg parsing
        assert_eq!(result.is_error, Some(true));
        let content = format!("{result:?}");
        assert!(
            !content.contains("dry_run"),
            "Should not fail on dry_run parsing; got: {content}"
        );

        // dry_run as a string "true" should be accepted (not fail on arg parsing)
        let mut args2 = serde_json::Map::new();
        args2.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args2.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args2.insert("dry_run".to_string(), Value::String("true".to_string()));
        let result2 = tool_run_workflow(&conductor, &args2);
        assert_eq!(result2.is_error, Some(true));
        let content2 = format!("{result2:?}");
        assert!(
            !content2.contains("dry_run"),
            "Should not fail on dry_run parsing; got: {content2}"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_pr_and_worktree_mutually_exclusive() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("pr".to_string(), Value::String("123".to_string()));
        args.insert(
            "worktree".to_string(),
            Value::String("feat-something".to_string()),
        );
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("mutually exclusive"),
            "expected 'mutually exclusive' error, got: {text}"
        );
    }

    const RUN_WF: &str = r#"
workflow deploy {
    meta { description = "Deploy" trigger = "manual" targets = ["worktree"] }
    call deployer
}
"#;

    #[test]
    fn test_load_run_workflow_def_prefers_worktree_copy() {
        let repo = make_wf_dir_with_workflow("deploy", RUN_WF);
        let wt = make_wf_dir_with_workflow("deploy", RUN_WF);
        let def = load_run_workflow_def(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "deploy",
        )
        .expect("load");
        assert!(
            def.source_path
                .starts_with(wt.path().canonicalize().unwrap().to_str().unwrap()),
            "expected the worktree's copy, got {}",
            def.source_path
        );
    }

    #[test]
    fn test_load_run_workflow_def_worktree_only() {
        let repo = tempfile::TempDir::new().expect("tempdir");
        let wt = make_wf_dir_with_workflow("deploy", RUN_WF);
        let def = load_run_workflow_def(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "deploy",
        )
        .expect("a workflow that exists only in the worktree must load");
        assert!(def
            .source_path
            .starts_with(wt.path().canonicalize().unwrap().to_str().unwrap()));
    }

    #[test]
    fn test_load_run_workflow_def_falls_back_to_repo() {
        let repo = make_wf_dir_with_workflow("deploy", RUN_WF);
        let wt = tempfile::TempDir::new().expect("tempdir");
        let def = load_run_workflow_def(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "deploy",
        )
        .expect("load");
        assert!(def
            .source_path
            .starts_with(repo.path().canonicalize().unwrap().to_str().unwrap()));
    }

    #[test]
    fn test_load_run_workflow_def_missing_is_tool_error() {
        let repo = tempfile::TempDir::new().expect("tempdir");
        let wt = tempfile::TempDir::new().expect("tempdir");
        let err = load_run_workflow_def(
            wt.path().to_str().unwrap(),
            repo.path().to_str().unwrap(),
            "deploy",
        )
        .expect_err("missing workflow");
        let text = err.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Failed to load workflow 'deploy'"),
            "got: {text}"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_pr_invalid_format() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert(
            "pr".to_string(),
            Value::String("not-a-pr-number-or-url".to_string()),
        );
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Invalid PR value"),
            "expected parse error, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_pr_number_valid_parse() {
        // A valid numeric string should pass parse and reach repo lookup (not parse error).
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("pr".to_string(), Value::String("42".to_string()));
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        // Must fail at repo lookup (ghost-repo not found), not at PR parse.
        assert!(
            !text.contains("Invalid PR value"),
            "should not fail on PR parse; got: {text}"
        );
    }

    #[test]
    fn test_dispatch_run_workflow_pr_url_valid_parse() {
        // A full GitHub PR URL should be parsed and reach repo lookup (not parse error).
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String("my-wf".to_string()));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert(
            "pr".to_string(),
            Value::String("https://github.com/owner/repo/pull/99".to_string()),
        );
        let result = tool_run_workflow(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        // Must fail at repo lookup (ghost-repo not found), not at PR URL parse.
        assert!(
            !text.contains("Invalid PR value"),
            "should not fail on PR URL parse; got: {text}"
        );
    }

    #[test]
    fn test_validate_workflow_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_validate_workflow(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_validate_workflow_missing_workflow_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_validate_workflow(&conductor, &args_with("repo", "my-repo"));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_validate_workflow_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut a = empty_args();
        a.insert("repo".into(), Value::String("ghost-repo".into()));
        a.insert("workflow".into(), Value::String("deploy".into()));
        let result = tool_validate_workflow(&conductor, &a);
        assert_eq!(result.is_error, Some(true));
    }

    // -----------------------------------------------------------------------
    // conductor_workflow_diagram
    // -----------------------------------------------------------------------

    fn result_text(result: &CallToolResult) -> String {
        result.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    /// A registered repo holding `.conductor/workflows/drawn.wf`.
    fn diagram_repo(conductor_db: &std::path::Path) -> tempfile::TempDir {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let repo_dir = make_wf_dir_with_workflow(
            "drawn",
            "workflow drawn {\n  meta { trigger = \"manual\" targets = [\"worktree\"] }\n  script prep { run = \"prep.sh\" }\n  call workflow child\n}\n",
        );
        let conn = open_database(conductor_db).expect("open db");
        RepoManager::new(&conn, &Config::default())
            .register(
                "diagram-repo",
                repo_dir.path().to_str().unwrap(),
                "https://github.com/x/diagram",
                None,
            )
            .expect("register repo");
        repo_dir
    }

    #[test]
    fn test_workflow_diagram_missing_args() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_workflow_diagram(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        assert!(
            result_text(&result).contains("Missing required argument"),
            "got: {}",
            result_text(&result)
        );
        let result = tool_workflow_diagram(&conductor, &args_with("workflow", "drawn"));
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("repo"));
    }

    #[test]
    fn test_workflow_diagram_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut a = empty_args();
        a.insert("repo".into(), Value::String("ghost-repo".into()));
        a.insert("workflow".into(), Value::String("drawn".into()));
        assert_eq!(tool_workflow_diagram(&conductor, &a).is_error, Some(true));
    }

    #[test]
    fn test_workflow_diagram_draws_mermaid_and_json() {
        let (_f, conductor) = make_test_conductor();
        let _repo = diagram_repo(_f.path());
        let mut a = empty_args();
        a.insert("repo".into(), Value::String("diagram-repo".into()));
        a.insert("workflow".into(), Value::String("drawn".into()));
        let result = tool_workflow_diagram(&conductor, &a);
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert!(result_text(&result).starts_with("flowchart TD"));

        a.insert("format".into(), Value::String("json".into()));
        a.insert("depth".into(), Value::from(1));
        a.insert("collapse_do".into(), Value::Bool(true));
        let result = tool_workflow_diagram(&conductor, &a);
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let graph: Value = serde_json::from_str(&result_text(&result)).expect("json");
        assert_eq!(graph["name"], "drawn");
    }

    #[test]
    fn test_workflow_diagram_unknown_focus_is_an_error() {
        let (_f, conductor) = make_test_conductor();
        let _repo = diagram_repo(_f.path());
        let mut a = empty_args();
        a.insert("repo".into(), Value::String("diagram-repo".into()));
        a.insert("workflow".into(), Value::String("drawn".into()));
        a.insert("focus".into(), Value::String("no-such-step".into()));
        let result = tool_workflow_diagram(&conductor, &a);
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("no-such-step"));

        a.insert("focus".into(), Value::String("prep".into()));
        let result = tool_workflow_diagram(&conductor, &a);
        assert_ne!(result.is_error, Some(true), "{result:?}");
    }

    // -----------------------------------------------------------------------
    // Worktree path resolution tests (regression for #1966)
    // -----------------------------------------------------------------------

    /// Helper: insert a worktree row directly, bypassing WorktreeManager so we
    /// can control the path without needing a real git repository.
    fn insert_wt(conn: &rusqlite::Connection, id: &str, repo_id: &str, slug: &str, path: &str) {
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (?1, ?2, ?3, ?3, ?4, 'active', '2024-01-01T00:00:00Z')",
            rusqlite::params![id, repo_id, slug, path],
        )
        .unwrap();
    }

    #[test]
    fn test_list_workflows_unknown_worktree_slug_returns_error() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let repo_dir = tempfile::TempDir::new().expect("tempdir");
        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register(
                    "wt-list-repo",
                    repo_dir.path().to_str().unwrap(),
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
        }

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("wt-list-repo".into()));
        args.insert(
            "worktree".into(),
            Value::String("nonexistent-worktree".into()),
        );
        let result = tool_list_workflows(&conductor, &args);
        assert_eq!(
            result.is_error,
            Some(true),
            "expected error for unknown worktree"
        );
        drop(repo_dir);
    }

    #[test]
    fn test_validate_workflow_unknown_worktree_slug_returns_error() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let repo_dir = tempfile::TempDir::new().expect("tempdir");
        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register(
                    "wt-validate-repo",
                    repo_dir.path().to_str().unwrap(),
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
        }

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("wt-validate-repo".into()));
        args.insert("workflow".into(), Value::String("deploy".into()));
        args.insert(
            "worktree".into(),
            Value::String("nonexistent-worktree".into()),
        );
        let result = tool_validate_workflow(&conductor, &args);
        assert_eq!(
            result.is_error,
            Some(true),
            "expected error for unknown worktree"
        );
        drop(repo_dir);
    }

    #[test]
    fn test_list_workflows_with_worktree_slug_finds_worktree_workflow() {
        // Regression test for #1966: workflows that only exist in a worktree
        // branch (not in the main repo) must be found when a worktree slug is
        // passed.
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        // Repo dir has no workflows.
        let repo_dir = tempfile::TempDir::new().expect("tempdir");
        // Worktree dir has the workflow.
        let wt_dir = make_wf_dir_with_workflow(
            "feature-wf",
            r#"
workflow feature-wf {
    meta { description = "Only in worktree" trigger = "manual" }
    call agent
}
"#,
        );

        let (_f, conductor) = make_test_conductor();
        let repo_id: String;
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            let repo = RepoManager::new(&conn, &config)
                .register(
                    "wt-list-repo2",
                    repo_dir.path().to_str().unwrap(),
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
            repo_id = repo.id.clone();
            insert_wt(
                &conn,
                "wt-list-id",
                &repo_id,
                "feat-123-feature",
                wt_dir.path().to_str().unwrap(),
            );
        }

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("wt-list-repo2".into()));
        args.insert("worktree".into(), Value::String("feat-123-feature".into()));
        let result = tool_list_workflows(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("feature-wf"),
            "workflow from worktree should be listed; got: {text}"
        );
        drop(repo_dir);
        drop(wt_dir);
    }

    #[test]
    fn test_validate_workflow_with_worktree_slug_finds_worktree_workflow() {
        // Regression test for #1966: validate_workflow must succeed when the
        // workflow only exists in the worktree branch, not in the main repo.
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        // Repo dir has no workflows.
        let repo_dir = tempfile::TempDir::new().expect("tempdir");
        // Worktree dir has the workflow.
        let wt_dir = make_wf_dir_with_workflow(
            "wt-only-wf",
            r#"
workflow wt-only-wf {
    meta { description = "Only in worktree" trigger = "manual" }
    call agent
}
"#,
        );

        let (_f, conductor) = make_test_conductor();
        let repo_id: String;
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            let repo = RepoManager::new(&conn, &config)
                .register(
                    "wt-validate-repo2",
                    repo_dir.path().to_str().unwrap(),
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
            repo_id = repo.id.clone();
            insert_wt(
                &conn,
                "wt-validate-id",
                &repo_id,
                "feat-456-wt-only",
                wt_dir.path().to_str().unwrap(),
            );
        }

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("wt-validate-repo2".into()));
        args.insert("workflow".into(), Value::String("wt-only-wf".into()));
        args.insert("worktree".into(), Value::String("feat-456-wt-only".into()));
        let result = tool_validate_workflow(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        // The workflow exists so validate should return PASS or FAIL (not a tool error).
        assert!(
            text.contains("status: PASS") || text.contains("status: FAIL"),
            "expected a validation result, got: {text}"
        );
        drop(repo_dir);
        drop(wt_dir);
    }

    // -----------------------------------------------------------------------
    // format_validation_result tests
    // -----------------------------------------------------------------------

    fn make_entry(
        errors: Vec<conductor_core::workflow::ValidationError>,
        warnings: Vec<conductor_core::workflow::BatchValidationWarning>,
    ) -> conductor_core::workflow::WorkflowValidationEntry {
        conductor_core::workflow::WorkflowValidationEntry {
            name: "test-wf".to_string(),
            errors,
            warnings,
            info: vec![],
        }
    }

    #[test]
    fn test_format_validation_result_pass_no_warnings() {
        let entry = make_entry(vec![], vec![]);
        let result = format_validation_result("test-wf", &entry);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("status: PASS"), "got: {text}");
        assert!(text.contains("is valid"), "got: {text}");
        assert!(!text.contains("Warnings"), "got: {text}");
    }

    #[test]
    fn test_format_validation_result_pass_lists_info() {
        let mut entry = make_entry(vec![], vec![]);
        entry.info = vec![
            "optional workflow 'hook-after-pr' not found; the call will be skipped".to_string(),
        ];
        let result = format_validation_result("test-wf", &entry);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("status: PASS"), "got: {text}");
        assert!(text.contains("Info:"), "got: {text}");
        assert!(text.contains("hook-after-pr"), "got: {text}");
    }

    #[test]
    fn test_format_validation_result_pass_with_warnings() {
        let entry = make_entry(
            vec![],
            vec![conductor_core::workflow::BatchValidationWarning {
                message: "unknown bot name 'foo-bot'".to_string(),
            }],
        );
        let result = format_validation_result("test-wf", &entry);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("status: PASS"), "got: {text}");
        assert!(text.contains("Warnings"), "got: {text}");
        assert!(text.contains("unknown bot name 'foo-bot'"), "got: {text}");
    }

    #[test]
    fn test_format_validation_result_fail_with_errors() {
        let entry = make_entry(
            vec![
                conductor_core::workflow::ValidationError::new("missing agent 'deployer'")
                    .with_hint("add an agent config"),
            ],
            vec![],
        );
        let result = format_validation_result("test-wf", &entry);
        assert_eq!(result.is_error, Some(false)); // tool_ok even for FAIL
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("status: FAIL"), "got: {text}");
        assert!(text.contains("missing agent 'deployer'"), "got: {text}");
        assert!(text.contains("hint: add an agent config"), "got: {text}");
    }

    #[test]
    fn test_format_validation_result_fail_with_errors_and_warnings() {
        let entry = make_entry(
            vec![conductor_core::workflow::ValidationError::new(
                "missing agent 'deployer'",
            )],
            vec![conductor_core::workflow::BatchValidationWarning {
                message: "unknown bot name 'foo-bot'".to_string(),
            }],
        );
        let result = format_validation_result("test-wf", &entry);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("status: FAIL"), "got: {text}");
        assert!(text.contains("Errors"), "got: {text}");
        assert!(text.contains("missing agent 'deployer'"), "got: {text}");
        assert!(text.contains("Warnings"), "got: {text}");
        assert!(text.contains("unknown bot name 'foo-bot'"), "got: {text}");
    }

    // ── Template tool tests ──────────────────────────────────────────

    #[test]
    fn test_tool_list_templates_returns_content() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_list_templates(&conductor, &empty_args());
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {result:?}"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        // Should either list templates or report none available
        assert!(
            text.contains("name:") || text.contains("No workflow templates"),
            "unexpected output: {text}"
        );
    }

    #[test]
    fn test_tool_instantiate_template_unknown_template() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("template", "nonexistent-xyz");
        let mut args = args;
        args.insert("repo".to_string(), Value::String("my-repo".to_string()));
        let result = tool_instantiate_template(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("not found"),
            "expected 'not found'; got: {text}"
        );
    }

    #[test]
    fn test_tool_instantiate_template_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        // Use the first embedded template name if available, else a placeholder
        let template_name = {
            use conductor_core::workflow_template::list_embedded_templates;
            let ts = list_embedded_templates();
            if ts.is_empty() {
                "any-template".to_string()
            } else {
                ts[0].metadata.name.clone()
            }
        };
        let mut args = serde_json::Map::new();
        args.insert("template".to_string(), Value::String(template_name));
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        let result = tool_instantiate_template(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    // -----------------------------------------------------------------------
    // ticket_id resolution tests (#3033)
    // -----------------------------------------------------------------------

    /// Helper: register a repo and seed one ticket, returning the ticket's internal ULID.
    fn setup_repo_with_ticket(
        _f: &tempfile::NamedTempFile,
        repo_slug: &str,
        source_id: &str,
    ) -> String {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;
        use conductor_core::tickets::{TicketInput, TicketSyncer};

        let conn = open_database(_f.path()).expect("open db");
        let config = Config::default();
        let repo = RepoManager::new(&conn, &config)
            .register(repo_slug, "/tmp/test-repo", "https://github.com/x/y", None)
            .expect("register repo");
        let ticket = TicketInput {
            source_id: source_id.to_string(),
            source_type: "github".to_string(),
            title: "Test ticket for resolution".to_string(),
            body: "body".to_string(),
            state: "open".to_string(),
            labels: vec![],
            assignee: None,
            priority: None,
            url: format!("https://github.com/x/y/issues/{source_id}"),
            raw_json: None,
            label_details: vec![],
            blocked_by: vec![],
            children: vec![],
            parent: None,
            github_deps: None,
        };
        let syncer = TicketSyncer::new(&conn);
        syncer.sync_and_close_tickets(&repo.id, "github", &[ticket]);
        let found = syncer
            .get_by_source_id(&repo.id, source_id)
            .expect("ticket should exist after seeding");
        found.id
    }

    /// Helper: invoke `tool_run_workflow` with a ticket_id under `inputs`, and
    /// return the resulting `(is_error, response_text)` for assertion.
    fn run_workflow_with_ticket_id(
        conductor: &Conductor,
        workflow: &str,
        repo: &str,
        ticket_id: &str,
    ) -> (Option<bool>, String) {
        let mut inputs_map = serde_json::Map::new();
        inputs_map.insert(
            "ticket_id".to_string(),
            Value::String(ticket_id.to_string()),
        );
        let mut args = serde_json::Map::new();
        args.insert("workflow".to_string(), Value::String(workflow.to_string()));
        args.insert("repo".to_string(), Value::String(repo.to_string()));
        args.insert("inputs".to_string(), Value::Object(inputs_map));

        let result = tool_run_workflow(conductor, &args);
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.to_string())
            .unwrap_or_default();
        (result.is_error, text)
    }

    #[test]
    fn test_run_workflow_resolves_ticket_id_from_inputs_by_source_id() {
        // When ticket_id is a short source ID (e.g. GitHub issue number), the handler
        // must resolve it before constructing WorkflowExecStandalone. A missing workflow
        // error (not a "ticket_id not found" error) proves resolution succeeded.
        let (_f, conductor) = make_test_conductor();
        let ticket_ulid = setup_repo_with_ticket(&_f, "tid-src-repo", "382");
        assert!(!ticket_ulid.is_empty());

        let (is_error, text) =
            run_workflow_with_ticket_id(&conductor, "nonexistent-wf", "tid-src-repo", "382");
        assert_eq!(is_error, Some(true));
        // Must NOT fail with "ticket_id '382' names no ticket" — resolution succeeded.
        assert!(
            !text.contains("ticket_id '382' names no ticket"),
            "ticket resolution should succeed; got: {text}"
        );
        // Should fail at workflow-load, not at ticket resolution.
        assert!(
            text.contains("nonexistent-wf") || text.contains("workflow") || text.contains("Failed"),
            "expected workflow-load failure; got: {text}"
        );
    }

    #[test]
    fn test_run_workflow_resolves_ticket_id_from_inputs_by_ulid() {
        // When ticket_id is the internal ULID, the handler must accept it directly.
        let (_f, conductor) = make_test_conductor();
        let ticket_ulid = setup_repo_with_ticket(&_f, "tid-ulid-repo", "500");
        assert_eq!(
            ticket_ulid.len(),
            26,
            "seeded ticket should have a 26-char ULID"
        );

        let (is_error, text) = run_workflow_with_ticket_id(
            &conductor,
            "nonexistent-wf",
            "tid-ulid-repo",
            &ticket_ulid,
        );
        assert_eq!(is_error, Some(true));
        // Must NOT fail with a ticket-not-found message.
        assert!(
            !text.contains("names no ticket"),
            "ULID resolution should succeed; got: {text}"
        );
    }

    #[test]
    fn test_run_workflow_unknown_ticket_id_in_inputs_errors() {
        // When ticket_id refers to a non-existent ticket, the handler must return
        // is_error=true with a message naming the offending value.
        let (_f, conductor) = make_test_conductor();
        // Register the repo but seed no tickets.
        {
            use conductor_core::config::Config;
            use conductor_core::db::open_database;
            use conductor_core::repo::RepoManager;
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register(
                    "tid-unknown-repo",
                    "/tmp/test-repo",
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
        }

        let (is_error, text) =
            run_workflow_with_ticket_id(&conductor, "any-wf", "tid-unknown-repo", "99999");
        assert_eq!(is_error, Some(true));
        assert!(
            text.contains("ticket_id '99999' names no ticket"),
            "expected ticket-not-found error; got: {text}"
        );
        assert!(
            text.contains("conductor_sync_tickets"),
            "error should say how to sync tickets; got: {text}"
        );
        assert!(
            text.contains("tid-unknown-repo"),
            "error should name the repo; got: {text}"
        );
    }

    /// A repo with a one-agent-step workflow, and a fresh usage reading of 95%
    /// in the 5-hour window that resets in four hours. Any run's projection is
    /// over the threshold and the window outlasts it, so the run is refused.
    fn admission_fixture() -> (tempfile::TempDir, tempfile::NamedTempFile, Conductor) {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_dir = make_wf_dir_with_workflow(
            "agentic",
            r#"
workflow agentic {
    meta { description = "Runs an agent" trigger = "manual" targets = ["worktree"] }
    call agent
}
"#,
        );
        let (f, mut conductor) = make_test_conductor();
        conductor.config.usage.probe = false;
        {
            let conn = open_database(f.path()).expect("open db");
            RepoManager::new(&conn, &Config::default())
                .register(
                    "adm-repo",
                    wf_dir.path().to_str().unwrap(),
                    "https://github.com/x/y",
                    None,
                )
                .expect("register repo");
            let now = chrono::Utc::now();
            let reading = conductor_core::usage::parse_rate_limit_event(&serde_json::json!({
                "type": "rate_limit_event",
                "rate_limit_info": {"status": "allowed", "unifiedWindows": {
                    "five_hour": {"utilization": 0.95, "resetsAt": now.timestamp() + 4 * 3600},
                    "seven_day": {"utilization": 0.10, "resetsAt": now.timestamp() + 400_000}}}
            }))
            .expect("parse reading");
            conductor_core::usage::record_reading(&conn, None, &reading, now)
                .expect("record reading");
        }
        (wf_dir, f, conductor)
    }

    fn run_agentic(conductor: &Conductor, force: bool) -> (Option<bool>, String) {
        let mut args = args_with("workflow", "agentic");
        args.insert("repo".to_string(), Value::String("adm-repo".to_string()));
        if force {
            args.insert("force".to_string(), Value::Bool(true));
        }
        let result = tool_run_workflow(conductor, &args);
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.to_string())
            .unwrap_or_default();
        (result.is_error, text)
    }

    #[test]
    fn test_run_workflow_refused_by_usage_admission() {
        let (_wf, _f, conductor) = admission_fixture();
        let (is_error, text) = run_agentic(&conductor, false);
        assert_eq!(is_error, Some(true));
        assert!(text.contains("Not starting 'agentic'"), "got: {text}");
        assert!(text.contains("force: true"), "got: {text}");
        assert!(
            !text.contains("failed to start"),
            "a refusal must not reach the launch; got: {text}"
        );
    }

    #[test]
    fn test_run_workflow_force_overrides_usage_admission() {
        let (_wf, _f, conductor) = admission_fixture();
        let (is_error, text) = run_agentic(&conductor, true);
        // Admitted, so it reaches the launch, which fails under test because
        // no conductor binary can be spawned.
        assert_eq!(is_error, Some(true));
        assert!(text.contains("Workflow failed to start"), "got: {text}");
    }

    #[test]
    fn test_run_workflow_dry_run_skips_usage_admission() {
        let (_wf, _f, conductor) = admission_fixture();
        let mut args = args_with("workflow", "agentic");
        args.insert("repo".to_string(), Value::String("adm-repo".to_string()));
        args.insert("dry_run".to_string(), Value::Bool(true));
        let result = tool_run_workflow(&conductor, &args);
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.to_string())
            .unwrap_or_default();
        assert!(text.contains("Workflow failed to start"), "got: {text}");
    }

    #[test]
    fn test_run_workflow_dry_run_does_not_refuse_another_repos_ticket_id() {
        let (_wf, f, conductor) = admission_fixture();
        let foreign = setup_repo_with_ticket(&f, "other-repo", "7");
        let run = |dry_run: bool| {
            let mut args = args_with("workflow", "agentic");
            args.insert("repo".to_string(), Value::String("adm-repo".to_string()));
            args.insert("dry_run".to_string(), Value::Bool(dry_run));
            args.insert(
                "inputs".to_string(),
                serde_json::json!({ "ticket_id": foreign }),
            );
            let result = tool_run_workflow(&conductor, &args);
            result.content[0]
                .as_text()
                .map(|t| t.text.to_string())
                .unwrap_or_default()
        };

        let text = run(false);
        assert!(text.contains("a ticket of other-repo"), "got: {text}");
        // Reaches the launch, which fails under test.
        let text = run(true);
        assert!(text.contains("Workflow failed to start"), "got: {text}");
    }

    #[test]
    fn test_run_workflow_refuses_another_ticket_id_on_a_linked_worktree() {
        use conductor_core::db::open_database;

        let (wf, f, conductor) = admission_fixture();
        {
            let conn = open_database(f.path()).expect("open db");
            let repo_id: String = conn
                .query_row("SELECT id FROM repos WHERE slug = 'adm-repo'", [], |r| {
                    r.get(0)
                })
                .expect("repo");
            for (id, n, title) in [
                ("01TESTTICKET0000000000000A", "42", "Fix the thing"),
                ("01TESTTICKET0000000000000C", "43", "Next thing"),
            ] {
                conn.execute(
                    "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
                     VALUES (?1, ?2, 'github', ?3, ?4, '', 'open', '[]', '', '2024-01-01T00:00:00Z', '{}')",
                    rusqlite::params![id, repo_id, n, title],
                )
                .expect("insert ticket");
            }
            conn.execute(
                "INSERT INTO worktrees (id, repo_id, slug, branch, path, created_at, ticket_id) \
                 VALUES ('wt1', ?1, 'feat-linked', 'feat/linked', ?2, '2024-01-01T00:00:00Z', \
                 '01TESTTICKET0000000000000A')",
                rusqlite::params![repo_id, wf.path().to_str().unwrap()],
            )
            .expect("insert worktree");
        }
        let run = |ticket: &str| {
            let mut args = args_with("workflow", "agentic");
            args.insert("repo".to_string(), Value::String("adm-repo".to_string()));
            args.insert(
                "worktree".to_string(),
                Value::String("feat-linked".to_string()),
            );
            args.insert(
                "inputs".to_string(),
                serde_json::json!({ "ticket_id": ticket }),
            );
            let result = tool_run_workflow(&conductor, &args);
            let text = result.content[0]
                .as_text()
                .map(|t| t.text.to_string())
                .unwrap_or_default();
            (result.is_error, text)
        };

        let (is_error, text) = run("43");
        assert_eq!(is_error, Some(true));
        assert!(
            text.contains("ticket_id '43' names adm-repo#43 (\"Next thing\")"),
            "got: {text}"
        );
        assert!(
            text.contains("this run's ticket is adm-repo#42 (\"Fix the thing\")"),
            "got: {text}"
        );

        // The linked ticket itself passes the check and reaches usage admission.
        let (_, text) = run("42");
        assert!(text.contains("Not starting 'agentic'"), "got: {text}");
    }
}
