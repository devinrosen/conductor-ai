use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{
    core_err, get_arg, get_arg_usize, get_bool_arg, pagination_hint, tool_err, tool_ok,
};

pub(super) fn tool_list_worktrees(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::WorktreeManager;

    let repo_slug = require_arg!(args, "repo");
    let active_only = match get_arg(args, "status") {
        None | Some("active") => true,
        Some("all") => false,
        Some(other) => {
            return tool_err(format!(
                "Unknown status value '{other}'. Valid values: 'active', 'all'."
            ))
        }
    };
    let limit = get_arg_usize(args, "limit").unwrap_or(50);
    let offset = get_arg_usize(args, "offset").unwrap_or(0);
    let conn = &conductor.conn;
    let config = &conductor.config;
    let wt_mgr = WorktreeManager::new(conn, config);
    let worktrees = match wt_mgr.list_paginated(Some(repo_slug), active_only, limit, offset) {
        Ok(w) => w,
        Err(e) => return tool_err(e),
    };
    if worktrees.is_empty() {
        let scope = if active_only { "active " } else { "" };
        return tool_ok(format!("No {scope}worktrees for {repo_slug}."));
    }
    let mut out = String::new();
    for wt in &worktrees {
        out.push_str(&format!(
            "slug: {}\nbranch: {}\nstatus: {}\npath: {}\n\n",
            wt.slug, wt.branch, wt.status, wt.path
        ));
    }
    if worktrees.len() == limit {
        out.push_str(&pagination_hint(offset, worktrees.len(), limit));
    }
    tool_ok(out)
}

pub(super) fn tool_get_worktree(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::agent::AgentManager;
    use conductor_core::github::get_pr_detail;
    use conductor_core::repo::RepoManager;
    use conductor_core::tickets::TicketSyncer;
    use conductor_core::worktree::WorktreeManager;

    let repo_slug = require_arg!(args, "repo");
    let wt_slug = require_arg!(args, "slug");

    let conn = &conductor.conn;
    let config = &conductor.config;

    let repo = match RepoManager::new(conn, config).get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };

    let wt = match WorktreeManager::new(conn, config).get_by_slug_or_branch(&repo.id, wt_slug) {
        Ok(w) => w,
        Err(e) => return tool_err(e),
    };

    let mut out = format!(
        "slug: {}\nbranch: {}\nstatus: {}\npath: {}\nmodel: {}\ncreated_at: {}\n",
        wt.slug,
        wt.branch,
        wt.status,
        wt.path,
        wt.model.as_deref().unwrap_or("default"),
        wt.created_at,
    );

    // Linked ticket
    if let Some(ticket_id) = &wt.ticket_id {
        let syncer = TicketSyncer::new(conn);
        match syncer.get_by_id(ticket_id) {
            Ok(ticket) => {
                out.push_str(&format!(
                    "\nlinked_ticket: #{} — {}\nticket_url: {}\n",
                    ticket.source_id, ticket.title, ticket.url
                ));
            }
            Err(e) => {
                out.push_str(&format!("\nlinked_ticket_error: {e}\n"));
            }
        }
    }

    // PR detail (best-effort, synchronous gh call)
    if let Some(pr) = get_pr_detail(&repo.remote_url, &wt.branch) {
        out.push_str(&format!(
            "\npr_number: {}\npr_title: {}\npr_url: {}\npr_state: {}\npr_ci_status: {}\n",
            pr.number, pr.title, pr.url, pr.state, pr.ci_status
        ));
    }

    // Latest agent run
    let agent_mgr = AgentManager::new(conn);
    match agent_mgr.latest_run_for_worktree(&wt.id) {
        Ok(Some(run)) => {
            out.push_str(&format!(
                "\nlatest_agent_run_id: {}\nlatest_agent_run_status: {}\nlatest_agent_run_started_at: {}\n",
                run.id, run.status, run.started_at,
            ));
            if let Some(ended_at) = &run.ended_at {
                out.push_str(&format!("latest_agent_run_ended_at: {ended_at}\n"));
            }
        }
        Ok(None) => {}
        Err(e) => out.push_str(&format!("\nlatest_agent_run_error: {e}\n")),
    }

    // Latest workflow run
    match conductor_core::workflow::list_workflow_runs(conn, &wt.id) {
        Ok(runs) => {
            if let Some(run) = runs.first() {
                out.push_str(&format!(
                    "\nlatest_workflow_run_id: {}\nlatest_workflow_run_name: {}\nlatest_workflow_run_status: {}\nlatest_workflow_run_started_at: {}\n",
                    run.id, run.workflow_name, run.status, run.started_at,
                ));
            }
        }
        Err(e) => out.push_str(&format!("\nlatest_workflow_run_error: {e}\n")),
    }

    tool_ok(out)
}

pub(super) fn tool_create_worktree(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::{WorktreeCreateOptions, WorktreeManager};

    let repo_slug = require_arg!(args, "repo");
    let name = require_arg!(args, "name");

    let conn = &conductor.conn;
    let config = &conductor.config;

    // Core resolves ticket_id (ULID, issue number or source ID) in the repo before
    // touching git, and rejects an unknown one.
    let ticket_id = get_arg(args, "ticket_id").map(str::to_string);

    let from_branch = get_arg(args, "from_branch").map(str::to_string);
    let force = get_bool_arg(args, "force");

    let wt_mgr = WorktreeManager::new(conn, config);
    match wt_mgr.create(
        repo_slug,
        name,
        WorktreeCreateOptions {
            ticket_id,
            from_branch,
            force_dirty: force,
            ..Default::default()
        },
    ) {
        Ok((wt, warnings)) => {
            let msg = format_create_reply(
                &wt.slug,
                &wt.branch,
                wt.base_branch.as_deref(),
                &wt.path,
                &warnings,
            );
            tool_ok(msg)
        }
        Err(e) => tool_err(e),
    }
}

/// Build the success reply for `conductor_create_worktree`. Names the base branch when known.
fn format_create_reply(
    slug: &str,
    branch: &str,
    base: Option<&str>,
    path: &str,
    warnings: &[String],
) -> String {
    let mut msg = format!("Worktree created.\nslug: {slug}\nbranch: {branch}\n");
    if let Some(base) = base.filter(|b| !b.is_empty()) {
        msg.push_str(&format!("base: {base}\n"));
    }
    msg.push_str(&format!("path: {path}\n"));
    for w in warnings {
        msg.push_str(&format!("warning: {w}\n"));
    }
    msg
}

pub(super) fn tool_delete_worktree(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::{delete_worktree, DeleteWorktree, WorktreeKey};

    let repo_slug = require_arg!(args, "repo");
    let slug = require_arg!(args, "slug");
    let discard_work = get_bool_arg(args, "discard_work");
    let key = WorktreeKey::Slug {
        repo: repo_slug,
        slug,
    };
    match delete_worktree(
        &conductor.conn,
        &conductor.config,
        key,
        DeleteWorktree { discard_work },
    ) {
        Ok(wt) => tool_ok(format!("Deleted worktree {} ({}).", wt.slug, wt.status)),
        Err(e) => core_err(&e),
    }
}

pub(super) fn tool_set_base_branch(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::WorktreeManager;

    let repo_slug = require_arg!(args, "repo");
    let name = require_arg!(args, "name");
    let base_branch = get_arg(args, "base_branch");
    let rebase = get_bool_arg(args, "rebase");

    let conn = &conductor.conn;
    let config = &conductor.config;
    let wt_mgr = WorktreeManager::new(conn, config);
    let opts = conductor_core::worktree::SetBaseBranchOptions { rebase };
    match wt_mgr.set_base_branch(repo_slug, name, base_branch, opts) {
        Ok(outcome) => {
            let label = base_branch.unwrap_or("(repo default)");
            let mut text = format!("Base branch for '{name}' set to {label}.");
            if let Some(warning) = outcome.warning() {
                text.push('\n');
                text.push_str(&warning);
            }
            tool_ok(text)
        }
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_adopt_worktree(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::{WorktreeAdoptOptions, WorktreeManager};

    let repo_slug = require_arg!(args, "repo");
    let path_str = require_arg!(args, "path");
    let branch = get_arg(args, "branch").map(str::to_string);
    let base_branch = get_arg(args, "base_branch").map(str::to_string);
    // Core resolves ticket_id (ULID, issue number or source ID) in the repo.
    let ticket_id = get_arg(args, "ticket_id").map(str::to_string);

    let conn = &conductor.conn;
    let config = &conductor.config;

    let wt_mgr = WorktreeManager::new(conn, config);
    match wt_mgr.adopt(
        repo_slug,
        std::path::Path::new(path_str),
        WorktreeAdoptOptions {
            branch,
            base_branch,
            ticket_id,
        },
    ) {
        Ok(wt) => tool_ok(format!(
            "Worktree adopted.\nslug: {}\nbranch: {}\npath: {}\n",
            wt.slug, wt.branch, wt.path
        )),
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_push_worktree(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::worktree::WorktreeManager;

    let repo_slug = require_arg!(args, "repo");
    let slug = require_arg!(args, "slug");
    let conn = &conductor.conn;
    let config = &conductor.config;
    let wt_mgr = WorktreeManager::new(conn, config);
    match wt_mgr.push(repo_slug, slug) {
        Ok(msg) => tool_ok(msg),
        Err(e) => tool_err(e),
    }
}

/// Open, resume or locate the interactive session of a worktree, or of the repo's main checkout
/// when `slug` is absent. Never switches tmux focus.
pub(super) fn tool_open_session(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::session::launch::{open_session, FocusMode, OpenSessionRequest, RealTmux};

    let repo_slug = require_arg!(args, "repo");
    // A bad `slug` is an error, so it never silently opens the main checkout.
    let worktree_slug = match args.get("slug") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return tool_err("slug must be a string; omit it to open the repo's main checkout")
        }
    };
    let req = OpenSessionRequest {
        repo_slug: repo_slug.to_string(),
        worktree_slug,
        new_session: get_bool_arg(args, "new"),
        prompt: get_arg(args, "prompt").map(str::to_string),
        window: get_arg(args, "window").map(str::to_string),
        focus: FocusMode::Report,
    };
    match open_session(&conductor.conn, &conductor.config, &req, &RealTmux) {
        Ok(outcome) => {
            let json = serde_json::to_string_pretty(&outcome).unwrap_or_default();
            tool_ok(format!("{}\n{json}", outcome.human_text()))
        }
        Err(e) => tool_err(e),
    }
}

/// Take over a finished headless run's session interactively. Never switches tmux focus.
pub(super) fn tool_take_over_session(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::session::launch::{FocusMode, RealTmux};
    use conductor_core::session::takeover::{take_over_run, TakeOverRequest};

    let run_id = require_arg!(args, "run_id");
    let req = TakeOverRequest {
        run_id: run_id.to_string(),
        window: get_arg(args, "window").map(str::to_string),
        focus: FocusMode::Report,
    };
    match take_over_run(&conductor.conn, &conductor.config, &req, &RealTmux) {
        Ok(outcome) => {
            let json = serde_json::to_string_pretty(&outcome).unwrap_or_default();
            tool_ok(format!("{}\n{json}", outcome.human_text()))
        }
        Err(e) => tool_err(e),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::test_helpers::make_test_conductor;
    use super::*;
    use conductor_core::test_helpers::TestDb;
    use serde_json::Value;

    #[test]
    fn test_create_reply_names_default_base() {
        let msg = format_create_reply("feat-x", "feat/x", Some("main"), "/tmp/x", &[]);
        assert!(msg.contains("base: main\n"), "missing base line: {msg}");
        assert!(msg.contains("branch: feat/x\n"));
    }

    #[test]
    fn test_create_reply_omits_empty_base() {
        let msg = format_create_reply("feat-x", "feat/x", Some(""), "/tmp/x", &[]);
        assert!(!msg.contains("base:"), "{msg}");
    }

    fn empty_args() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    fn args_with(key: &str, val: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(val.to_string()));
        m
    }

    fn result_args(m: serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
        m
    }

    #[test]
    fn test_dispatch_list_worktrees_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_list_worktrees(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_list_worktrees_default_status_active_only() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("repo", "nonexistent-repo");
        let result = tool_list_worktrees(&conductor, &args);
        // Unknown repo returns empty list (not an error) — confirms default path works.
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(!text.contains("Unknown status value"), "got: {text}");
        assert!(
            text.contains("active"),
            "default should reference active, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_list_worktrees_explicit_active_status() {
        let (_f, conductor) = make_test_conductor();
        let mut args = args_with("repo", "nonexistent-repo");
        args.insert("status".to_string(), Value::String("active".to_string()));
        let result = tool_list_worktrees(&conductor, &args);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(!text.contains("Unknown status value"), "got: {text}");
        assert!(
            text.contains("active"),
            "explicit active should reference active, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_list_worktrees_status_all() {
        let (_f, conductor) = make_test_conductor();
        let mut args = args_with("repo", "nonexistent-repo");
        args.insert("status".to_string(), Value::String("all".to_string()));
        let result = tool_list_worktrees(&conductor, &args);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(!text.contains("Unknown status value"), "got: {text}");
        // status=all omits "active" scope qualifier in the empty message
        assert!(
            !text.contains("active "),
            "all-status should not say 'active', got: {text}"
        );
    }

    #[test]
    fn test_dispatch_list_worktrees_unknown_status_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = args_with("repo", "any-repo");
        args.insert("status".to_string(), Value::String("merged".to_string()));
        let result = tool_list_worktrees(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Unknown status value"), "got: {text}");
    }

    #[test]
    fn test_create_worktree_unknown_external_ticket_id_returns_error() {
        // Passing a numeric source_id that doesn't exist should return is_error=true
        // with a clear message mentioning the source_id.
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        let conn = open_database(_f.path()).expect("open db");
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register(
                "test-repo",
                "/tmp/test-repo",
                "https://github.com/x/y",
                None,
            )
            .expect("register repo");

        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), Value::String("test-repo".to_string()));
        args.insert("name".to_string(), Value::String("feat-test".to_string()));
        args.insert("ticket_id".to_string(), Value::String("999".to_string()));
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("999"),
            "error should mention the source_id, got: {text}"
        );
    }

    #[test]
    fn test_create_worktree_unknown_ulid_ticket_id_returns_error() {
        // A 26-char ULID with no matching ticket in the repo is rejected before any
        // git step, instead of failing the worktrees foreign key afterwards.
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        let conn = open_database(_f.path()).expect("open db");
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register(
                "test-repo",
                "/tmp/test-repo",
                "https://github.com/x/y",
                None,
            )
            .expect("register repo");

        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), Value::String("test-repo".to_string()));
        args.insert("name".to_string(), Value::String("feat-test".to_string()));
        args.insert(
            "ticket_id".to_string(),
            Value::String("01HXYZABCDEFGHJKMNPQRSTVWX".to_string()),
        );
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("no ticket 01HXYZABCDEFGHJKMNPQRSTVWX in test-repo"),
            "got: {text}"
        );
    }

    #[test]
    fn test_dispatch_create_worktree_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_worktree(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_create_worktree_missing_name_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_worktree(&conductor, &args_with("repo", "my-repo"));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_create_worktree_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("name".to_string(), Value::String("feat-test".to_string()));
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_delete_worktree_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_delete_worktree(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_delete_worktree_missing_slug_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_delete_worktree(&conductor, &args_with("repo", "my-repo"));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_delete_worktree_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("slug".to_string(), Value::String("feat-wt".to_string()));
        let result = tool_delete_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_push_worktree_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_push_worktree(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_push_worktree_missing_slug_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_push_worktree(&conductor, &args_with("repo", "my-repo"));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_open_session_missing_args() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_open_session(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("Missing required argument: repo"));
    }

    /// Registers `my-repo` at a path that doesn't exist, so no call reaches tmux.
    fn register_repo_without_checkout(conductor: &Conductor) {
        conductor
            .conn
            .execute(
                "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
                 VALUES ('r1', 'my-repo', '/nonexistent/my-repo', 'https://example.com/r.git', \
                 '/nonexistent/ws', '2024-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn test_open_session_without_slug_targets_the_main_checkout() {
        let (_f, conductor) = make_test_conductor();
        register_repo_without_checkout(&conductor);
        let mut null_slug = args_with("repo", "my-repo");
        null_slug.insert("slug".to_string(), Value::Null);
        for args in [args_with("repo", "my-repo"), null_slug] {
            let result = tool_open_session(&conductor, &args);
            assert_eq!(result.is_error, Some(true));
            let text = result_text(&result);
            assert!(text.contains("repo my-repo"), "got: {text}");
            assert!(text.contains("/nonexistent/my-repo"), "got: {text}");
        }
    }

    #[test]
    fn test_open_session_bad_slug_never_falls_back_to_the_main_checkout() {
        let (_f, conductor) = make_test_conductor();
        register_repo_without_checkout(&conductor);
        for (slug, expected) in [
            (Value::from(7), Some("slug must be a string")),
            (Value::from(""), None),
            (Value::from("ghost"), None),
        ] {
            let mut args = args_with("repo", "my-repo");
            args.insert("slug".to_string(), slug.clone());
            let result = tool_open_session(&conductor, &args);
            assert_eq!(result.is_error, Some(true), "{slug}");
            let text = result_text(&result);
            assert!(!text.contains("/nonexistent/my-repo"), "{slug}: {text}");
            if let Some(expected) = expected {
                assert!(text.contains(expected), "{slug}: {text}");
            }
        }
    }

    #[test]
    fn test_take_over_session_missing_run_id() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_take_over_session(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("Missing required argument"));
    }

    #[test]
    fn test_take_over_session_unknown_run() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_take_over_session(&conductor, &args_with("run_id", "ghost-run"));
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("not found"));
    }

    #[test]
    fn test_take_over_session_refuses_running_run() {
        let (_f, conductor) = make_test_conductor();
        conductor
            .conn
            .execute(
                "INSERT INTO agent_runs (id, prompt, status, started_at, session_id) \
                 VALUES ('run-1', 'p', 'running', '2024-01-01T00:00:00Z', 'sess-1')",
                [],
            )
            .unwrap();
        let result = tool_take_over_session(&conductor, &args_with("run_id", "run-1"));
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("stop it first"));
    }

    #[test]
    fn test_open_session_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut args = args_with("repo", "ghost-repo");
        args.insert("slug".to_string(), Value::String("wt".to_string()));
        let result = tool_open_session(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_push_worktree_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), Value::String("ghost-repo".to_string()));
        args.insert("slug".to_string(), Value::String("feat-wt".to_string()));
        let result = tool_push_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_get_worktree_missing_repo_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_get_worktree(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_get_worktree_missing_slug_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_get_worktree(&conductor, &args_with("repo", "my-repo"));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_get_worktree_not_found() {
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();

        // Register a repo so the repo lookup succeeds but the worktree is absent.
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = conductor_core::config::Config::default();
            RepoManager::new(&conn, &config)
                .register(
                    "my-repo",
                    "/tmp/my-repo",
                    "https://github.com/org/my-repo.git",
                    None,
                )
                .expect("register repo");
        }

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("my-repo".into()));
        args.insert("slug".into(), Value::String("feat-nonexistent".into()));
        let result = tool_get_worktree(&conductor, &result_args(args));
        assert_eq!(result.is_error, Some(true));
    }

    /// Set up a test DB with one registered repo and 2 inserted worktrees.
    /// Returns the database guard (keep alive) and the conductor.
    fn make_pagination_test_conductor() -> (TestDb, Conductor) {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        let conn = open_database(_f.path()).expect("open db");
        let config = Config::default();

        let repo = RepoManager::new(&conn, &config)
            .register(
                "my-repo",
                "/tmp/my-repo",
                "https://github.com/org/my-repo.git",
                None,
            )
            .expect("register repo");

        // Insert 2 worktrees directly to avoid git subprocess calls.
        for i in 0..2 {
            conn.execute(
                "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
                 VALUES (?1, ?2, ?3, ?4, '/tmp/wt', 'active', datetime('now'))",
                rusqlite::params![
                    format!("01JTEST000000000000000WTP{i}"),
                    repo.id,
                    format!("feat-pg-{i}"),
                    format!("feat/pg-{i}"),
                ],
            )
            .expect("insert worktree");
        }

        (_f, conductor)
    }

    #[test]
    fn test_list_worktrees_pagination_hint_shown_when_full_page() {
        let (_f, conductor) = make_pagination_test_conductor();

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("my-repo".into()));
        // limit == number of rows → full page → hint should appear
        args.insert("limit".into(), Value::Number(2.into()));
        let result = tool_list_worktrees(&conductor, &args);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Pass offset="),
            "expected pagination hint in output, got: {text}"
        );
    }

    #[test]
    fn test_list_worktrees_pagination_hint_not_shown_when_partial_page() {
        let (_f, conductor) = make_pagination_test_conductor();

        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("my-repo".into()));
        // limit > number of rows → partial page → hint should NOT appear
        args.insert("limit".into(), Value::Number(3.into()));
        let result = tool_list_worktrees(&conductor, &args);
        assert_eq!(result.is_error, Some(false));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            !text.contains("Pass offset="),
            "expected no pagination hint in output, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_get_worktree_by_branch() {
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        let conn = open_database(_f.path()).expect("open db");
        let config = conductor_core::config::Config::default();

        let repo = RepoManager::new(&conn, &config)
            .register(
                "my-repo",
                "/tmp/my-repo",
                "https://github.com/org/my-repo.git",
                None,
            )
            .expect("register repo");

        // Insert a worktree directly to avoid git subprocess calls.
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (?1, ?2, ?3, ?4, '/tmp/wt', 'active', datetime('now'))",
            rusqlite::params![
                "01JTEST0000000000000000WTB",
                repo.id,
                "feat-my-feature",
                "feat/my-feature",
            ],
        )
        .expect("insert worktree");

        // Look up by branch name instead of slug.
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("my-repo".into()));
        args.insert("slug".into(), Value::String("feat/my-feature".into()));
        let result = tool_get_worktree(&conductor, &result_args(args));
        assert_ne!(
            result.is_error,
            Some(true),
            "lookup by branch name should succeed; got: {:?}",
            result
                .content
                .first()
                .and_then(|c| c.as_text())
                .map(|t| &t.text)
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("slug: feat-my-feature"),
            "expected slug in output, got: {text}"
        );
    }

    #[test]
    fn test_tool_create_worktree_missing_repo_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("name".into(), Value::String("feat-new".into()));
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_tool_create_worktree_missing_name_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("repo", "my-repo");
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_tool_create_worktree_unknown_repo_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("nonexistent".into()));
        args.insert("name".into(), Value::String("feat-new".into()));
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("nonexistent") || text.contains("not found") || text.contains("No such"),
            "expected descriptive error for unknown repo, got: {text}"
        );
    }

    #[test]
    fn test_tool_create_worktree_with_from_branch_propagates() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("nonexistent-repo".into()));
        args.insert("name".into(), Value::String("feat-based".into()));
        args.insert("from_branch".into(), Value::String("release/v1.0".into()));
        // The call will fail because the repo doesn't exist, but the from_branch arg
        // must not cause a parse error — it should reach the repo lookup phase.
        let result = tool_create_worktree(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        // Error is about the repo, not about an unknown/invalid parameter.
        assert!(
            !text.contains("unknown parameter") && !text.contains("from_branch"),
            "from_branch should be accepted without error, got: {text}"
        );
    }

    /// Register a real git repo (bare remote + clone) whose tracked README is dirty,
    /// with a newer commit on the remote. Returns guards plus a conductor wired to it.
    fn dirty_repo_conductor() -> (tempfile::TempDir, TestDb, Conductor) {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;
        use std::process::Command;

        fn git(args: &[&str], dir: &std::path::Path) {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let remote = tmp.path().join("remote.git");
        let local = tmp.path().join("local");
        std::fs::create_dir_all(&remote).unwrap();
        git(&["init", "--bare", "-b", "main"], &remote);
        git(
            &["clone", remote.to_str().unwrap(), local.to_str().unwrap()],
            tmp.path(),
        );
        git(&["config", "user.email", "t@t.com"], &local);
        git(&["config", "user.name", "T"], &local);
        git(&["checkout", "-b", "main"], &local);
        std::fs::write(local.join("README.md"), "initial").unwrap();
        git(&["add", "README.md"], &local);
        git(&["commit", "-m", "initial"], &local);
        git(&["push", "-u", "origin", "main"], &local);
        std::fs::write(local.join("README.md"), "modified").unwrap();

        let file = TestDb::new();
        let conn = open_database(file.path()).expect("open db");
        let mut config = Config::default();
        config.general.workspace_root = tmp.path().to_path_buf();
        RepoManager::new(&conn, &config)
            .register(
                "my-repo",
                local.to_str().unwrap(),
                remote.to_str().unwrap(),
                Some(tmp.path().join("workspaces/my-repo").to_str().unwrap()),
            )
            .expect("register repo");
        (tmp, file, Conductor { conn, config })
    }

    fn create_args(name: &str, force: Option<Value>) -> serde_json::Map<String, Value> {
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("my-repo".into()));
        args.insert("name".into(), Value::String(name.into()));
        if let Some(f) = force {
            args.insert("force".into(), f);
        }
        args
    }

    fn result_text(result: &CallToolResult) -> String {
        result.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn test_tool_create_worktree_dirty_checkout_without_force_errors() {
        let (_tmp, _f, conductor) = dirty_repo_conductor();
        let result = tool_create_worktree(&conductor, &create_args("feat-dirty", None));
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("uncommitted changes"));
    }

    #[test]
    fn test_tool_create_worktree_force_string_true_succeeds_on_dirty_checkout() {
        let (_tmp, _f, conductor) = dirty_repo_conductor();
        let result = tool_create_worktree(
            &conductor,
            &create_args("feat-forced-str", Some(Value::String("true".into()))),
        );
        assert_ne!(result.is_error, Some(true), "{}", result_text(&result));
        assert!(result_text(&result).contains("not updated"));
    }

    #[test]
    fn test_tool_create_worktree_force_json_bool_succeeds_on_dirty_checkout() {
        let (_tmp, _f, conductor) = dirty_repo_conductor();
        let result = tool_create_worktree(
            &conductor,
            &create_args("feat-forced-bool", Some(Value::Bool(true))),
        );
        assert_ne!(result.is_error, Some(true), "{}", result_text(&result));
    }

    #[test]
    fn test_tool_set_base_branch_missing_repo_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("name", "feat-wt");
        let result = tool_set_base_branch(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_tool_set_base_branch_missing_name_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("repo", "my-repo");
        let result = tool_set_base_branch(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_tool_set_base_branch_unknown_worktree_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("nonexistent".into()));
        args.insert("name".into(), Value::String("feat-wt".into()));
        let result = tool_set_base_branch(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_tool_set_base_branch_dash_name_rejected() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("any-repo".into()));
        args.insert("name".into(), Value::String("feat-wt".into()));
        args.insert("base_branch".into(), Value::String("--malicious".into()));
        let result = tool_set_base_branch(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("must not start with"),
            "expected branch-name validation error, got: {text}"
        );
    }

    /// Seed repo `r1` / worktree `w1` (slug `feat-wt`) with base `old`, and optionally a running run.
    fn seed_worktree_with_run(conductor: &Conductor, with_run: bool) -> Option<String> {
        let conn = &conductor.conn;
        conductor_core::test_helpers::insert_test_repo(conn, "r1", "test-repo", "/tmp/repo");
        conductor_core::test_helpers::insert_test_worktree(conn, "w1", "r1", "feat-wt", "/tmp/ws");
        conn.execute(
            "UPDATE worktrees SET base_branch = 'old' WHERE id = 'w1'",
            [],
        )
        .unwrap();
        with_run.then(|| {
            conductor_core::test_helpers::seed_workflow_run_on_worktree(
                conn,
                "w1",
                "ticket-to-pr",
                conductor_core::workflow::WorkflowRunStatus::Running,
                None,
                Some("main"),
            )
        })
    }

    fn set_base_args() -> serde_json::Map<String, Value> {
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("test-repo".into()));
        args.insert("name".into(), Value::String("feat-wt".into()));
        args
    }

    #[test]
    fn test_tool_set_base_branch_warns_when_run_active() {
        let (_f, conductor) = make_test_conductor();
        let run_id = seed_worktree_with_run(&conductor, true).unwrap();
        let result = tool_set_base_branch(&conductor, &set_base_args());
        assert_ne!(result.is_error, Some(true));
        let text = result.content[0].as_text().map(|t| t.text.clone()).unwrap();
        assert!(text.contains(&run_id), "missing run id: {text}");
        assert!(text.contains("'main'"), "missing run base: {text}");
        assert!(text.contains("next run"), "missing warning: {text}");
    }

    #[test]
    fn test_tool_set_base_branch_no_warning_without_active_run() {
        let (_f, conductor) = make_test_conductor();
        seed_worktree_with_run(&conductor, false);
        let result = tool_set_base_branch(&conductor, &set_base_args());
        assert_ne!(result.is_error, Some(true));
        let text = result.content[0].as_text().map(|t| t.text.clone()).unwrap();
        assert!(!text.contains("Warning"), "unexpected warning: {text}");
    }

    /// Assert the `rebase` parameter value is accepted (no parse error) — the tool will still
    /// return an error because "nonexistent" repo doesn't exist, but it must not be a type error.
    fn assert_rebase_arg_accepted(rebase_value: Value) {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("nonexistent".into()));
        args.insert("name".into(), Value::String("feat-wt".into()));
        args.insert("rebase".into(), rebase_value);
        let result = tool_set_base_branch(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            !text.contains("invalid") && !text.contains("unknown parameter"),
            "rebase arg should be accepted without parse error, got: {text}"
        );
    }

    #[test]
    fn test_create_worktree_schema_has_optional_force_arg() {
        let tools = super::super::conductor_tools();
        let tool = tools
            .iter()
            .find(|t| t.name == "conductor_create_worktree")
            .expect("tool registered");
        let props = tool.input_schema.get("properties").expect("properties");
        assert!(
            props.get("force").is_some(),
            "force arg missing from schema"
        );
        let required = tool.input_schema.get("required").and_then(|r| r.as_array());
        assert!(
            !required.is_some_and(|r| r.iter().any(|v| v == "force")),
            "force must be optional"
        );
    }

    #[test]
    fn test_tool_set_base_branch_rebase_json_bool_accepted() {
        assert_rebase_arg_accepted(Value::Bool(true));
    }

    #[test]
    fn test_tool_set_base_branch_rebase_string_bool_accepted() {
        assert_rebase_arg_accepted(Value::String("true".into()));
    }

    #[test]
    fn test_tool_set_base_branch_rebase_json_bool_false_accepted() {
        assert_rebase_arg_accepted(Value::Bool(false));
    }

    #[test]
    fn test_tool_set_base_branch_rebase_string_false_accepted() {
        assert_rebase_arg_accepted(Value::String("false".into()));
    }

    /// Repo `r1` off GitHub, so `gh` is never asked, with worktree `w1` (`feat-a`) at `path`.
    fn conductor_with_worktree(path: &str) -> (TestDb, conductor_core::Conductor) {
        let (f, conductor) = make_test_conductor();
        conductor_core::test_helpers::insert_test_repo(
            &conductor.conn,
            "r1",
            "app",
            "/nonexistent",
        );
        conductor
            .conn
            .execute(
                "UPDATE repos SET remote_url = '/nonexistent/app.git' WHERE id = 'r1'",
                [],
            )
            .unwrap();
        conductor_core::test_helpers::insert_test_worktree(
            &conductor.conn,
            "w1",
            "r1",
            "feat-a",
            path,
        );
        (f, conductor)
    }

    fn delete_args(discard_work: bool) -> serde_json::Map<String, Value> {
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), Value::String("app".into()));
        args.insert("slug".into(), Value::String("feat-a".into()));
        args.insert("discard_work".into(), Value::Bool(discard_work));
        args
    }

    fn text(result: &CallToolResult) -> String {
        result.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    fn status(conductor: &conductor_core::Conductor) -> String {
        conductor
            .conn
            .query_row("SELECT status FROM worktrees WHERE id = 'w1'", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// A worktree whose work git can't check (its folder is no checkout) is refused with the code
    /// first and the words that say to ask the person (#4827); discard_work deletes it.
    #[test]
    fn test_delete_worktree_with_work_is_refused_with_its_code_and_asks_the_person_first() {
        let folder = tempfile::tempdir().unwrap();
        let (_f, conductor) = conductor_with_worktree(folder.path().to_str().unwrap());
        let result = tool_delete_worktree(&conductor, &delete_args(false));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            text(&result),
            "worktree_has_work: feat-a couldn't be checked for uncommitted files or commits that \
             are on no remote. Push or save them. To delete it anyway, show the person what would \
             be lost, and call again with discard_work once they agreed."
        );
        assert_eq!(status(&conductor), "active");

        let result = tool_delete_worktree(&conductor, &delete_args(true));
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(status(&conductor), "abandoned");
    }

    #[test]
    fn test_delete_worktree_in_use_is_refused_with_its_code_also_with_discard_work() {
        let (_f, conductor) = conductor_with_worktree("/nonexistent/feat-a");
        conductor_core::test_helpers::insert_test_agent_run(&conductor.conn, "a1", "w1");
        let result = tool_delete_worktree(&conductor, &delete_args(true));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            text(&result),
            "worktree_in_use: feat-a is in use: agent run a1 (running). Let it finish or cancel \
             it, then delete the worktree."
        );
        assert_eq!(status(&conductor), "active");
    }

    #[test]
    fn test_delete_worktree_description_says_what_it_refuses_and_to_ask_the_person() {
        let tool = super::super::all_tools()
            .into_iter()
            .find(|t| t.name == "conductor_delete_worktree")
            .unwrap();
        let description = tool.description.as_deref().unwrap_or_default().to_string();
        assert!(
            description.contains("Refuses a worktree in use"),
            "{description}"
        );
        assert!(
            description.contains(
                "show the person what would be lost, and set discard_work only after they agreed"
            ),
            "{description}"
        );
        assert_eq!(
            tool.input_schema["properties"]["discard_work"]["type"],
            "boolean"
        );
    }
}
