use conductor_core::needs_you::needs_you;
use conductor_core::{server_remotes, Conductor};
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{core_err, get_arg, tool_err, tool_ok};

/// `conductor_needs_you`: every open person request, oldest first. The same JSON as
/// `conductor needs-you --json` and `GET /api/needs-you`; with `server`, that server's.
pub(super) fn tool_needs_you(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    if let Some(server) = get_arg(args, "server") {
        let dir = conductor_core::config::conductor_dir();
        return match server_remotes::read_needs_you(dir, server) {
            Ok(answer) => match serde_json::to_string_pretty(&answer.json) {
                Ok(json) => tool_ok(json),
                Err(e) => tool_err(e),
            },
            Err(e) => core_err(&e),
        };
    }
    let report = needs_you(&conductor.conn, &conductor.config)
        .map_err(|e| e.to_string())
        .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()));
    match report {
        Ok(t) => tool_ok(t),
        Err(e) => tool_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tools::test_helpers::make_test_conductor;
    use conductor_core::agent::AgentManager;
    use serde_json::json;

    fn tool_json(conductor: &Conductor) -> Value {
        let r = tool_needs_you(conductor, &serde_json::Map::new());
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap()
    }

    #[test]
    fn empty_database_lists_no_requests() {
        let (_f, conductor) = make_test_conductor();
        assert_eq!(tool_json(&conductor), json!({ "requests": [] }));
    }

    #[test]
    fn returns_the_same_json_as_needs_you() {
        let (_f, conductor) = make_test_conductor();
        let mgr = AgentManager::new(&conductor.conn);
        let run = mgr.create_run(None, "do something", None).unwrap();
        conductor_core::test_helpers::insert_pending_request(
            &conductor.conn,
            &run.id,
            "Allow Bash?",
            "2027-01-01T18:02:11Z",
        );

        let got = tool_json(&conductor);
        let want =
            serde_json::to_value(needs_you(&conductor.conn, &conductor.config).unwrap()).unwrap();
        assert_eq!(got, want);
        assert_eq!(got["requests"].as_array().unwrap().len(), 1);
        assert_eq!(got["requests"][0]["request"]["kind"], "permission");
    }

    #[test]
    fn a_session_permission_request_is_a_permission_with_no_actions() {
        use conductor_core::test_helpers::{
            insert_test_repo, insert_test_worktree, make_session_permission_request,
        };
        let (_f, conductor) = make_test_conductor();
        insert_test_repo(&conductor.conn, "r1", "test-repo", "/tmp/repo");
        insert_test_worktree(
            &conductor.conn,
            "w1",
            "r1",
            "feat-test",
            "/tmp/ws/feat-test",
        );
        let (run_id, _) = make_session_permission_request(
            &conductor.conn,
            "s1",
            "/tmp/ws/feat-test",
            "2027-01-01T18:02:11Z",
        );
        let got = tool_json(&conductor);
        assert_eq!(
            got["requests"][0]["request"],
            json!({
                "kind": "permission",
                "asks": "This is a Claude session's permission request: answer it where the session runs.",
                "who": "person",
                "subject": { "type": "agent_run", "id": run_id },
                "asker": { "type": "agent_run", "id": run_id },
                "since": "2027-01-01T18:02:11Z",
                "actions": [],
                "claim": null,
                "gate": null,
            })
        );
    }
}
