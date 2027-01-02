use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{core_err, get_arg, tool_err, tool_ok};

pub(super) fn tool_list_repos(conductor: &Conductor) -> CallToolResult {
    use conductor_core::agent::AgentManager;
    use conductor_core::repo::RepoManager;

    let conn = &conductor.conn;
    let config = &conductor.config;
    let repos = match RepoManager::new(conn, config).list() {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };
    if repos.is_empty() {
        return tool_ok("No repos registered. Use `conductor repo register` to register one.");
    }
    let agent_counts = match AgentManager::new(conn).active_run_counts_by_repo() {
        Ok(m) => m,
        Err(e) => return tool_err(e),
    };
    let workflow_counts = match conductor_core::workflow::active_run_counts_by_repo(conn) {
        Ok(m) => m,
        Err(e) => return tool_err(e),
    };
    let mut out = String::new();
    for r in repos {
        out.push_str(&format!(
            "slug: {}\nlocal_path: {}\nremote_url: {}\ndefault_branch: {}\n",
            r.slug, r.local_path, r.remote_url, r.default_branch
        ));
        let running = agent_counts.get(&r.id).map_or(0, |c| c.running)
            + workflow_counts.get(&r.id).map_or(0, |c| c.running);
        let waiting = agent_counts.get(&r.id).map_or(0, |c| c.waiting)
            + workflow_counts.get(&r.id).map_or(0, |c| c.waiting);
        let idle = agent_counts.get(&r.id).map_or(0, |c| c.idle);
        let pending = workflow_counts.get(&r.id).map_or(0, |c| c.pending);
        let mut parts: Vec<String> = Vec::new();
        if running > 0 {
            parts.push(format!("{running} running"));
        }
        if waiting > 0 {
            parts.push(format!("{waiting} waiting"));
        }
        if idle > 0 {
            parts.push(format!("{idle} idle"));
        }
        if pending > 0 {
            parts.push(format!("{pending} pending"));
        }
        if !parts.is_empty() {
            out.push_str(&format!("active_runs: {}\n", parts.join(", ")));
        }
        out.push('\n');
    }
    tool_ok(out)
}

pub(super) fn tool_register_repo(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    register_repo_with(
        conductor,
        args,
        &conductor_core::private_names::GhVisibility::default_cache(),
    )
}

/// `tool_register_repo` with the visibility source injected, so tests never run `gh`.
fn register_repo_with(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    source: &dyn conductor_core::private_names::VisibilitySource,
) -> CallToolResult {
    let remote_url = require_arg!(args, "remote_url");
    let request = conductor_core::repo::AddRepoRequest {
        source: remote_url.to_string(),
        slug: None,
        local_path: get_arg(args, "local_path").map(str::to_string),
        workspace_dir: None,
        rules: conductor_core::repo::AddRules::Local,
    };
    match conductor_core::repo::add_repo(
        &conductor.conn,
        &conductor.config,
        &request,
        source,
        |_, _| {},
    ) {
        Ok(added) => {
            let note = added
                .visibility_note
                .map(|n| format!("{n}\n"))
                .unwrap_or_default();
            let repo = added.repo;
            tool_ok(format!(
                "{note}Registered repo: {slug}\nlocal_path: {local_path}\nremote_url: {remote_url}\ndefault_branch: {default_branch}\n",
                slug = repo.slug,
                local_path = repo.local_path,
                remote_url = repo.remote_url,
                default_branch = repo.default_branch,
            ))
        }
        Err(e) => core_err(&e),
    }
}

pub(super) fn tool_unregister_repo(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let slug = require_arg!(args, "repo");
    match conductor_core::repo::remove_repo(
        &conductor.conn,
        slug,
        &conductor_core::private_names::GhVisibility::default_cache(),
    ) {
        Ok(removed) => tool_ok(format!(
            "Unregistered repo: {slug}\n{}\n",
            removed.deleted_line()
        )),
        Err(e) => core_err(&e),
    }
}

pub(super) fn tool_update_repo(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    use conductor_core::repo::{RepoManager, RepoUpdate};

    let slug = require_arg!(args, "repo");
    let upd = RepoUpdate {
        remote_url: get_arg(args, "remote_url").map(str::to_string),
        slug: get_arg(args, "slug").map(str::to_string),
        local_path: get_arg(args, "local_path").map(str::to_string),
        workspace_dir: get_arg(args, "workspace_dir").map(str::to_string),
    };
    match RepoManager::new(&conductor.conn, &conductor.config).update(slug, &upd) {
        Ok(report) => tool_ok(report.lines().join("\n") + "\n"),
        Err(e) => tool_err(e),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // Shadows the production entry point: unit tests never run `gh`.
    fn tool_register_repo(
        conductor: &Conductor,
        args: &serde_json::Map<String, Value>,
    ) -> CallToolResult {
        register_repo_with(
            conductor,
            args,
            &conductor_core::private_names::FixedVisibility::default(),
        )
    }

    use super::super::test_helpers::make_test_conductor;
    use super::*;
    use conductor_core::test_helpers::TestDb;
    use serde_json::Value;

    fn empty_args() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    fn args_with(key: &str, val: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(val.to_string()));
        m
    }

    // -- tool_list_repos ----------------------------------------------------

    #[test]
    fn test_dispatch_list_repos_empty_db() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_list_repos(&conductor);
        assert_ne!(result.is_error, Some(true), "empty list should succeed");
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("No repos registered"),
            "expected empty message, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_list_repos_populated() {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            RepoManager::new(&conn, &config)
                .register(
                    "my-repo",
                    "/tmp/my-repo",
                    "https://github.com/acme/my-repo",
                    None,
                )
                .expect("register repo");
        }
        let result = tool_list_repos(&conductor);
        assert_ne!(result.is_error, Some(true), "populated list should succeed");
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("my-repo"),
            "expected slug in output, got: {text}"
        );
        assert!(
            text.contains("/tmp/my-repo"),
            "expected local_path in output, got: {text}"
        );
        assert!(
            text.contains("https://github.com/acme/my-repo"),
            "expected remote_url in output, got: {text}"
        );
        // No active runs — active_runs: line must be absent
        assert!(
            !text.contains("active_runs:"),
            "expected no active_runs line when no runs exist, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_list_repos_with_active_runs() {
        use conductor_core::agent::AgentManager;
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = Config::default();
            let repo = RepoManager::new(&conn, &config)
                .register(
                    "active-repo",
                    "/tmp/active-repo",
                    "https://github.com/acme/active-repo",
                    None,
                )
                .expect("register repo");
            // Insert a worktree directly (avoids actual git ops)
            conn.execute(
                "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
                 VALUES ('wt-test-1', ?1, 'feat-x', 'feat/x', '/tmp/active-repo/feat-x', 'active', '2024-01-01T00:00:00Z')",
                rusqlite::params![repo.id],
            ).expect("insert worktree");
            // Create an agent run in running status via AgentManager (default status = running)
            AgentManager::new(&conn)
                .create_run(Some("wt-test-1"), "test prompt", None)
                .expect("create run");
        }
        let result = tool_list_repos(&conductor);
        assert_ne!(result.is_error, Some(true), "should succeed");
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("active_runs: 1 running"),
            "expected active_runs line, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_register_repo_missing_url() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_register_repo(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    /// A conductor whose workspace_root is inside `root`, plus a local bare remote
    /// named `<name>.git` with one commit.
    fn conductor_with_bare_remote(
        root: &std::path::Path,
        name: &str,
    ) -> (TestDb, Conductor, String) {
        let (f, mut conductor) = make_test_conductor();
        conductor.config.general.workspace_root = root.join("ws");
        let bare = conductor_core::test_helpers::bare_remote_with_commit(root, name);
        (f, conductor, bare)
    }

    #[test]
    fn test_dispatch_register_repo_checkout_path() {
        let (_f, conductor) = make_test_conductor();
        let co = tempfile::tempdir().unwrap();
        conductor_core::test_helpers::checkout_with_origin(
            co.path(),
            "https://github.com/acme/qtest.git",
        );
        let args = args_with("remote_url", co.path().to_str().unwrap());
        let result = tool_register_repo(&conductor, &args);
        assert_ne!(result.is_error, Some(true), "got: {:?}", result.content);
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Registered repo: qtest"), "got: {text}");
        assert!(
            text.contains("remote_url: https://github.com/acme/qtest.git"),
            "got: {text}"
        );
        let canon = std::fs::canonicalize(co.path()).unwrap();
        assert!(text.contains(&*canon.to_string_lossy()), "got: {text}");
    }

    #[test]
    fn test_dispatch_register_repo_ok() {
        let root = tempfile::tempdir().unwrap();
        let (_f, conductor, remote) = conductor_with_bare_remote(root.path(), "my-repo");
        let args = args_with("remote_url", &remote);
        let result = tool_register_repo(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {:?}",
            result.content
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("my-repo"),
            "slug missing from output, got: {text}"
        );
        assert!(text.contains(&remote), "remote_url missing, got: {text}");
        assert!(
            root.path().join("ws/my-repo/main/.git").exists(),
            "derived path should have been cloned"
        );
    }

    #[test]
    fn test_dispatch_register_repo_with_local_path() {
        let (_f, conductor) = make_test_conductor();
        let custom = tempfile::tempdir().unwrap();
        let custom_path = custom.path().to_str().unwrap().to_string();
        let mut args = serde_json::Map::new();
        args.insert(
            "remote_url".into(),
            Value::String("https://github.com/acme/other-repo".into()),
        );
        args.insert("local_path".into(), Value::String(custom_path.clone()));
        let result = tool_register_repo(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "should succeed; got: {:?}",
            result.content
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains(&custom_path),
            "explicit local_path missing from output, got: {text}"
        );
    }

    #[test]
    fn test_dispatch_register_repo_duplicate() {
        let root = tempfile::tempdir().unwrap();
        let (_f, conductor, remote) = conductor_with_bare_remote(root.path(), "dup-repo");
        let args = args_with("remote_url", &remote);
        let first = tool_register_repo(&conductor, &args);
        assert_ne!(first.is_error, Some(true), "first register should succeed");
        let second = tool_register_repo(&conductor, &args);
        assert_eq!(
            second.is_error,
            Some(true),
            "duplicate register should fail"
        );
    }

    #[test]
    fn test_dispatch_unregister_repo_missing_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_unregister_repo(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_unregister_repo_not_found() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("repo", "ghost-repo");
        let result = tool_unregister_repo(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_unregister_repo_ok() {
        let root = tempfile::tempdir().unwrap();
        let (_f, conductor, remote) = conductor_with_bare_remote(root.path(), "to-remove");
        // Register first
        let reg_args = args_with("remote_url", &remote);
        let reg = tool_register_repo(&conductor, &reg_args);
        assert_ne!(reg.is_error, Some(true), "register should succeed");
        // Now unregister
        let unreg_args = args_with("repo", "to-remove");
        let result = tool_unregister_repo(&conductor, &unreg_args);
        assert_ne!(
            result.is_error,
            Some(true),
            "unregister should succeed; got: {:?}",
            result.content
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Unregistered repo: to-remove"),
            "expected success message, got: {text}"
        );
        assert!(
            text.contains("Deleted with it: 0 tickets, 0 worktree records, 0 workflow runs, 0 agent runs. The folder on disk stays."),
            "expected what was deleted, got: {text}"
        );
    }

    /// The refusal of a repo in use has the code first, then the words the CLI prints (#4586).
    #[test]
    fn test_dispatch_unregister_repo_in_use_is_refused_with_its_code() {
        let (_f, conductor) = make_test_conductor();
        conductor_core::queue::insert_item(&conductor.conn, "r1", "41");
        let result = tool_unregister_repo(&conductor, &args_with("repo", "repo-r1"));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            text_of(&result),
            "repo_in_use: repo-r1 is in use: queue item repo-r1#41 (pending). Let them finish \
             or cancel them, then remove the repo."
        );
        let still: i64 = conductor
            .conn
            .query_row("SELECT COUNT(*) FROM repos WHERE id = 'r1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(still, 1);
    }
    // -- tool_update_repo ---------------------------------------------------

    fn text_of(result: &CallToolResult) -> String {
        result.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    fn register_two(conductor: &Conductor) {
        use conductor_core::repo::RepoManager;
        let mgr = RepoManager::new(&conductor.conn, &conductor.config);
        mgr.register(
            "old-name",
            "/tmp/old-name",
            "https://github.com/acme/old-name",
            None,
        )
        .expect("register");
        mgr.register("taken", "/tmp/taken", "https://github.com/acme/taken", None)
            .expect("register");
    }

    #[test]
    fn test_dispatch_update_repo_renames_slug() {
        let (_f, conductor) = make_test_conductor();
        register_two(&conductor);
        let mut args = args_with("repo", "old-name");
        args.insert("slug".into(), Value::String("new-name".into()));
        let result = tool_update_repo(&conductor, &args);
        let text = text_of(&result);
        assert_ne!(result.is_error, Some(true), "got: {text}");
        assert!(text.contains("Updated repo new-name: slug"), "got: {text}");

        let list = text_of(&tool_list_repos(&conductor));
        assert!(list.contains("new-name"), "got: {list}");
        let mgr = conductor_core::repo::RepoManager::new(&conductor.conn, &conductor.config);
        assert!(mgr.get_by_slug("old-name").is_err());
    }

    #[test]
    fn test_dispatch_update_repo_taken_slug_refused() {
        let (_f, conductor) = make_test_conductor();
        register_two(&conductor);
        let mut args = args_with("repo", "old-name");
        args.insert("slug".into(), Value::String("taken".into()));
        let result = tool_update_repo(&conductor, &args);
        assert_eq!(result.is_error, Some(true), "got: {}", text_of(&result));
    }

    #[test]
    fn test_dispatch_update_repo_no_fields_is_error() {
        let (_f, conductor) = make_test_conductor();
        register_two(&conductor);
        let result = tool_update_repo(&conductor, &args_with("repo", "old-name"));
        assert_eq!(result.is_error, Some(true));
        assert!(
            text_of(&result).contains("nothing to change"),
            "got: {}",
            text_of(&result)
        );
    }
}
