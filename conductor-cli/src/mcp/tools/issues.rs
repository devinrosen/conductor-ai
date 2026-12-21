use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_arg, get_list_arg, tool_err, tool_ok};

/// The `\nMilestone: <m>` output suffix, empty when no milestone was requested.
fn milestone_line(milestone: Option<&str>) -> String {
    milestone
        .map(|m| format!("\nMilestone: {m}"))
        .unwrap_or_default()
}

/// Resolve `run_id` to the agent run an issue link is recorded against.
///
/// An agent run ID is used as is. A workflow run ID resolves to its
/// `parent_run_id`, the agent run that drives the workflow. Returns
/// `(agent_run_id, Some(workflow_run_id))` when it resolved through a workflow
/// run. Anything else is an error naming the accepted kinds, so a bad ID fails
/// before the issue is created.
fn resolve_link_run_id(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<(String, Option<String>), String> {
    use conductor_core::agent::AgentManager;

    let agent_mgr = AgentManager::new(conn);
    let lookup_err = |e: &dyn std::fmt::Display| format!("failed to look up run {run_id}: {e}");

    if agent_mgr
        .get_run(run_id)
        .map_err(|e| lookup_err(&e))?
        .is_some()
    {
        return Ok((run_id.to_string(), None));
    }
    if let Some(wf) =
        conductor_core::workflow::get_workflow_run(conn, run_id).map_err(|e| lookup_err(&e))?
    {
        let parent = wf.parent_run_id.clone();
        if parent.is_empty() {
            return Err(format!("workflow run {run_id} has no parent agent run"));
        }
        if agent_mgr
            .get_run(&parent)
            .map_err(|e| format!("failed to look up parent agent run {parent}: {e}"))?
            .is_some()
        {
            return Ok((parent, Some(run_id.to_string())));
        }
        return Err(format!(
            "workflow run {run_id}'s parent agent run {parent} no longer exists"
        ));
    }
    Err(format!(
        "run_id {run_id} is neither an agent run nor a workflow run; pass an agent run ID or a workflow run ID"
    ))
}

pub(super) fn tool_create_gh_issue(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let source = conductor_core::private_names::GhVisibility::default_cache();
    create_gh_issue_with(conductor, args, &source)
}

/// [`tool_create_gh_issue`] with the repo visibilities from `source`: the issue is refused
/// before any `gh` call when it is for a public repo and names a private registered one (#4176).
fn create_gh_issue_with(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    source: &dyn conductor_core::private_names::VisibilitySource,
) -> CallToolResult {
    use conductor_core::agent::AgentManager;
    use conductor_core::github;
    use conductor_core::repo::RepoManager;

    let repo_slug = require_arg!(args, "repo");
    let title = require_arg!(args, "title");
    let body = require_arg!(args, "body");
    let label_list = list_arg!(args, "labels");
    let labels: Vec<&str> = label_list.iter().map(String::as_str).collect();
    let run_id = get_arg(args, "run_id");
    let milestone = github::normalize_milestone(get_arg(args, "milestone"));

    let conn = &conductor.conn;
    let config = &conductor.config;

    let link = match run_id {
        Some(rid) => match resolve_link_run_id(conn, rid) {
            Ok(v) => Some(v),
            Err(e) => return tool_err(e),
        },
        None => None,
    };

    let repo = match RepoManager::new(conn, config).get_by_slug(repo_slug) {
        Ok(r) => r,
        Err(e) => return tool_err(e),
    };

    let (owner, gh_repo) = match github::parse_github_remote(&repo.remote_url) {
        Some(pair) => pair,
        None => {
            return tool_err(format!(
                "Could not parse GitHub owner/repo from remote URL: {}",
                repo.remote_url
            ))
        }
    };

    let guard = conductor_core::private_names::PrivateNamesGuard::new(conn, config, source);
    let (number, url) = match github::create_github_issue(
        &guard, &owner, &gh_repo, title, body, &labels, milestone, None,
    ) {
        Ok(v) => v,
        Err(e) => return tool_err(format!("Failed to create issue: {e}")),
    };
    let milestone_line = milestone_line(milestone);

    // If a run was given, record the created issue for tracking
    let mut link_line = String::new();
    if let Some((agent_run_id, workflow_run_id)) = link {
        if let Err(e) = AgentManager::new(conn).record_created_issue(
            &agent_run_id,
            &repo.id,
            "github",
            &number,
            title,
            &url,
        ) {
            // Non-fatal: issue was created, but tracking failed
            return tool_ok(format!(
                "Created issue #{number}: {title}\nURL: {url}{milestone_line}\nWarning: failed to record issue link for agent run {agent_run_id}: {e}"
            ));
        }
        if let Some(wf) = workflow_run_id {
            link_line =
                format!("\nLinked to agent run {agent_run_id} (driver of workflow run {wf})");
        }
    }

    tool_ok(format!(
        "Created issue #{number}: {title}\nURL: {url}{milestone_line}{link_line}"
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

    fn args_with(pairs: &[(&str, &str)]) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        for (k, v) in pairs {
            m.insert(k.to_string(), Value::String(v.to_string()));
        }
        m
    }

    #[test]
    fn test_create_gh_issue_invalid_labels_rejected_before_repo_lookup() {
        let (_f, conductor) = make_test_conductor();
        for labels in [serde_json::json!(42), serde_json::json!(["bug", 1])] {
            let mut a = args_with(&[("repo", "nope"), ("title", "t"), ("body", "b")]);
            a.insert("labels".into(), labels);
            let result = tool_create_gh_issue(&conductor, &a);
            assert_eq!(result.is_error, Some(true));
            let text = result.content[0]
                .as_text()
                .map(|t| t.text.as_str())
                .unwrap();
            assert!(text.starts_with("labels must be"), "{text}");
            assert!(!text.contains('\n'));
        }
    }

    #[test]
    fn test_resolve_link_run_id() {
        use super::super::test_helpers::create_list_run;
        use conductor_core::agent::AgentManager;
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;

        let agent = AgentManager::new(conn)
            .create_run(None, "x", None)
            .unwrap()
            .id;
        assert_eq!(
            resolve_link_run_id(conn, &agent).unwrap(),
            (agent.clone(), None)
        );

        let wf = create_list_run(conn, "wf", None, None);
        let parent = conductor_core::workflow::get_workflow_run(conn, &wf)
            .unwrap()
            .unwrap()
            .parent_run_id
            .clone();
        assert_eq!(
            resolve_link_run_id(conn, &wf).unwrap(),
            (parent, Some(wf.clone()))
        );

        let err = resolve_link_run_id(conn, "01NOSUCHRUN").unwrap_err();
        assert!(
            err.contains("neither an agent run nor a workflow run"),
            "{err}"
        );
    }

    #[test]
    fn test_resolve_link_run_id_workflow_run_with_missing_parent() {
        use super::super::test_helpers::create_list_run;
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;

        let wf = create_list_run(conn, "wf", None, None);
        // Older schemas enforce a foreign key on parent_run_id; switch it off
        // so the dangling parent can be set up.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "UPDATE workflow_runs SET parent_run_id = ?1 WHERE id = ?2",
            rusqlite::params!["01NOSUCHPARENT", wf],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let err = resolve_link_run_id(conn, &wf).unwrap_err();
        assert!(err.contains(&wf), "{err}");
        assert!(err.contains("01NOSUCHPARENT"), "{err}");
        assert!(err.contains("no longer exists"), "{err}");
    }

    #[test]
    fn test_resolve_link_run_id_workflow_run_with_empty_parent() {
        use super::super::test_helpers::create_list_run;
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;

        let wf = create_list_run(conn, "wf", None, None);
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "UPDATE workflow_runs SET parent_run_id = '' WHERE id = ?1",
            rusqlite::params![wf],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

        let err = resolve_link_run_id(conn, &wf).unwrap_err();
        assert!(err.contains(&wf), "{err}");
        assert!(err.contains("has no parent agent run"), "{err}");
        assert!(!err.contains("no longer exists"), "{err}");
    }

    #[test]
    fn test_resolve_link_run_id_propagates_lookup_error() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;

        conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE agent_runs;")
            .unwrap();

        let err = resolve_link_run_id(conn, "01ANYRUN").unwrap_err();
        assert!(err.contains("failed to look up run 01ANYRUN"), "{err}");
        assert!(!err.contains("neither an agent run"), "{err}");
    }

    #[test]
    fn test_create_gh_issue_unknown_run_id_rejected_before_repo_lookup() {
        let (_f, conductor) = make_test_conductor();
        let a = args_with(&[
            ("repo", "nope"),
            ("title", "t"),
            ("body", "b"),
            ("run_id", "01NOSUCHRUN"),
        ]);
        let result = tool_create_gh_issue(&conductor, &a);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap();
        assert!(
            text.contains("neither an agent run nor a workflow run"),
            "{text}"
        );
    }

    #[test]
    fn test_milestone_line() {
        use conductor_core::github::normalize_milestone;
        assert_eq!(milestone_line(None), "");
        assert_eq!(milestone_line(normalize_milestone(Some(""))), "");
        assert_eq!(milestone_line(normalize_milestone(Some("  "))), "");
        assert_eq!(
            milestone_line(normalize_milestone(Some(" 0.20.0 "))),
            "\nMilestone: 0.20.0"
        );
    }

    #[test]
    fn test_create_gh_issue_missing_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_gh_issue(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Missing required argument"),
            "expected missing arg error, got: {text}"
        );
    }

    #[test]
    fn test_create_gh_issue_missing_title() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_gh_issue(&conductor, &args_with(&[("repo", "test-repo")]));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Missing required argument"),
            "expected missing arg error, got: {text}"
        );
    }

    #[test]
    fn test_create_gh_issue_missing_body() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_gh_issue(
            &conductor,
            &args_with(&[("repo", "test-repo"), ("title", "Test issue")]),
        );
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Missing required argument"),
            "expected missing arg error, got: {text}"
        );
    }

    #[test]
    fn test_create_gh_issue_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_create_gh_issue(
            &conductor,
            &args_with(&[
                ("repo", "ghost-repo"),
                ("title", "Test"),
                ("body", "Test body"),
            ]),
        );
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_create_gh_issue_non_github_remote() {
        use conductor_core::config::Config;
        use conductor_core::repo::RepoManager;

        let (_f, conductor) = make_test_conductor();
        RepoManager::new(&conductor.conn, &Config::default())
            .register("gitlab-repo", "/tmp/gitlab", "https://gitlab.com/x/y", None)
            .expect("register repo");

        let result = tool_create_gh_issue(
            &conductor,
            &args_with(&[("repo", "gitlab-repo"), ("title", "Test"), ("body", "Body")]),
        );
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains("Could not parse GitHub owner/repo"),
            "expected parse error, got: {text}"
        );
    }

    /// Registers a private repo `secret-app` (acme/secret-app) and a public one `open-lib`
    /// (devco/open-lib), with a fake visibility source that says so.
    fn private_and_public() -> (
        tempfile::NamedTempFile,
        Conductor,
        conductor_core::private_names::FixedVisibility,
    ) {
        use conductor_core::private_names::{FixedVisibility, RepoVisibility};
        use conductor_core::repo::RepoManager;
        let (f, conductor) = make_test_conductor();
        let mgr = RepoManager::new(&conductor.conn, &conductor.config);
        mgr.register(
            "secret-app",
            "/tmp/secret-app",
            "git@github.com:acme/secret-app.git",
            None,
        )
        .expect("register private repo");
        mgr.register(
            "open-lib",
            "/tmp/open-lib",
            "https://github.com/devco/open-lib",
            None,
        )
        .expect("register public repo");
        let source = FixedVisibility::default()
            .with("acme/secret-app", RepoVisibility::Private)
            .with("devco/open-lib", RepoVisibility::Public);
        (f, conductor, source)
    }

    #[test]
    fn test_create_gh_issue_to_public_repo_naming_private_repo_is_refused() {
        let (_f, conductor, source) = private_and_public();
        let result = create_gh_issue_with(
            &conductor,
            &args_with(&[
                ("repo", "open-lib"),
                ("title", "Crash on start"),
                (
                    "body",
                    "Seen in secret-app, https://github.com/acme/secret-app/issues/7",
                ),
            ]),
            &source,
        );
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("refused to post to devco/open-lib"), "{text}");
        assert!(text.contains("`secret-app`"), "{text}");
        assert!(text.contains("`github.com/acme/secret-app`"), "{text}");
    }

    #[test]
    fn test_create_gh_issue_same_body_to_private_repo_passes_the_check() {
        // The real `gh issue create` isn't reached in a test: the check itself is asserted.
        let (_f, conductor, source) = private_and_public();
        let outcome = conductor_core::private_names::PrivateNamesGuard::new(
            &conductor.conn,
            &conductor.config,
            &source,
        )
        .check_target(
            "secret-app",
            &[
                "Crash on start",
                "Seen in secret-app, https://github.com/acme/secret-app/issues/7",
            ],
        )
        .expect("a private target is never refused");
        assert_eq!(
            outcome,
            conductor_core::private_names::CheckOutcome::PrivateTarget
        );
    }
}
