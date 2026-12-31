use conductor_core::agent::{create_issue, CreatedIssue, NewIssue};
use conductor_core::error::ConductorError;
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::commands::CONDUCTOR_RUN_ID_ENV;
use crate::mcp::helpers::{core_err, get_arg, get_list_arg, tool_err, tool_ok};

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
    let calling_run = std::env::var(CONDUCTOR_RUN_ID_ENV)
        .ok()
        .filter(|id| !id.is_empty());
    create_gh_issue_with(conductor, args, &source, calling_run.as_deref())
}

/// [`tool_create_gh_issue`] with the repo visibilities from `source`, for the agent run
/// `calling_run`, or a person's session when there is none. The calling run is never the `run_id`
/// argument, which only links the issue to a run (#4735).
fn create_gh_issue_with(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    source: &dyn conductor_core::private_names::VisibilitySource,
    calling_run: Option<&str>,
) -> CallToolResult {
    let repo = require_arg!(args, "repo");
    let title = require_arg!(args, "title");
    let body = require_arg!(args, "body");
    let label_list = list_arg!(args, "labels");
    let labels: Vec<&str> = label_list.iter().map(String::as_str).collect();
    let run_id = get_arg(args, "run_id");
    let milestone = conductor_core::github::normalize_milestone(get_arg(args, "milestone"));

    let conn = &conductor.conn;

    let link = match run_id {
        Some(rid) => match resolve_link_run_id(conn, rid) {
            Ok(v) => Some(v),
            Err(e) => return tool_err(e),
        },
        None => None,
    };

    let issue = NewIssue {
        repo,
        title,
        body,
        labels: &labels,
        milestone,
        link_run: link.as_ref().map(|(agent_run_id, _)| agent_run_id.as_str()),
        calling_run,
    };
    let CreatedIssue {
        number,
        url,
        link_error,
    } = match create_issue(conn, &conductor.config, source, &issue) {
        Ok(created) => created,
        Err(
            e @ (ConductorError::AgentIssuesNotAllowed { .. }
            | ConductorError::RepoNotFound { .. }
            | ConductorError::InvalidInput(_)),
        ) => return core_err(&e),
        Err(e) => return tool_err(format!("Failed to create issue: {e}")),
    };

    let link_line = match (link, link_error) {
        // Non-fatal: the issue was created, but tracking failed
        (Some((agent_run_id, _)), Some(e)) => {
            format!("\nWarning: failed to record issue link for agent run {agent_run_id}: {e}")
        }
        (Some((agent_run_id, Some(wf))), None) => {
            format!("\nLinked to agent run {agent_run_id} (driver of workflow run {wf})")
        }
        _ => String::new(),
    };
    let milestone_line = milestone_line(milestone);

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
    use conductor_core::test_helpers::TestDb;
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

        // The calling run is given, not read: an agent's shell has the variable.
        let result = create_gh_issue_with(
            &conductor,
            &args_with(&[("repo", "gitlab-repo"), ("title", "Test"), ("body", "Body")]),
            &conductor_core::private_names::FixedVisibility::default(),
            None,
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

    fn private_and_public() -> (
        TestDb,
        Conductor,
        conductor_core::private_names::FixedVisibility,
    ) {
        let (f, conductor) = make_test_conductor();
        let source = conductor_core::test_helpers::register_private_and_public(
            &conductor.conn,
            &conductor.config,
        );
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
            None,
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
        use conductor_core::repo::RepoManager;

        // The real `gh issue create` isn't reached in a test: the check itself is asserted.
        let (_f, conductor, source) = private_and_public();
        let repos = RepoManager::new(&conductor.conn, &conductor.config)
            .list()
            .unwrap();
        let outcome = conductor_core::private_names::PrivateNamesGuard::new(
            &repos,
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
