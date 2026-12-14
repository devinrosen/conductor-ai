use conductor_core::queue::{answer_gate, AfterAnswer, GateAnswer};
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{get_arg, tool_err, tool_ok};

/// The reply to a recorded answer, saying so when the run waits for a queue slot (#3801).
fn answered(verb: &str, run_id: &str, after: AfterAnswer) -> CallToolResult {
    let reply = format!("Gate {verb} for run {run_id}.");
    tool_ok(match after.message() {
        Some(message) => format!("{reply} {message}"),
        None => reply,
    })
}

pub(super) fn tool_approve_gate(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let run_id = require_arg!(args, "run_id");
    // Not `require_arg!`: the refusal of an answer without it names the waiting gate.
    let step_id = get_arg(args, "step_id");
    let feedback = get_arg(args, "feedback");

    // Optional selections: JSON array of strings, e.g. ["finding-1","finding-2"]
    let selections: Option<Vec<String>> =
        args.get("selections")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });

    let conn = &conductor.conn;
    let context_out = selections
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(conductor_core::workflow::helpers::format_gate_selection_context);
    let answer = GateAnswer::Approve {
        feedback,
        selections: selections.as_deref(),
        context_out,
    };
    match answer_gate(conn, &conductor.config, run_id, step_id, "mcp", answer) {
        Ok(gate) => answered("approved", run_id, gate.after),
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_reject_gate(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let run_id = require_arg!(args, "run_id");
    // Not `require_arg!`: the refusal of an answer without it names the waiting gate.
    let step_id = get_arg(args, "step_id");
    let conn = &conductor.conn;
    let feedback = get_arg(args, "feedback");
    let answer = GateAnswer::Reject { feedback };
    match answer_gate(conn, &conductor.config, run_id, step_id, "mcp", answer) {
        Ok(gate) => answered("rejected", run_id, gate.after),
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
    use serde_json::Value;

    fn empty_args() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    fn args_with(key: &str, val: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert(key.to_string(), Value::String(val.to_string()));
        m
    }

    fn answer_args(run_id: &str, step_id: &str) -> serde_json::Map<String, Value> {
        let mut m = args_with("run_id", run_id);
        m.insert("step_id".to_string(), Value::String(step_id.to_string()));
        m
    }

    /// Helper: set up a workflow run with a waiting gate step. Returns (run_id, step_id).
    fn make_waiting_gate(conductor: &Conductor) -> (String, String) {
        use conductor_core::agent::AgentManager;
        use conductor_core::workflow::{GateType, WorkflowStepStatus};

        let conn = &conductor.conn;

        // FK: workflow_runs.parent_run_id references agent_runs.id
        let agent_mgr = AgentManager::new(conn);
        let parent = agent_mgr
            .create_run(None, "workflow", None)
            .expect("create agent run");

        let run = conductor_core::workflow::create_workflow_run(
            conn, "test-wf", None, &parent.id, false, "manual", None,
        )
        .expect("create run");

        let step_id = conductor_core::workflow::insert_step(
            conn,
            &run.id,
            "human_review",
            "reviewer",
            false,
            0,
            0,
        )
        .expect("insert step");

        conductor_core::workflow::set_step_gate_info(
            conn,
            &step_id,
            &GateType::HumanApproval,
            Some("Approve?"),
            "24h",
        )
        .expect("set gate info");

        conductor_core::workflow::update_step_status(
            conn,
            &step_id,
            WorkflowStepStatus::Waiting,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("set waiting status");

        (run.id.clone(), step_id)
    }

    #[test]
    fn test_dispatch_approve_gate_missing_run_id_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_approve_gate(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_reject_gate_missing_run_id_arg() {
        let (_f, conductor) = make_test_conductor();
        let result = tool_reject_gate(&conductor, &empty_args());
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Missing required argument"), "got: {text}");
    }

    #[test]
    fn test_dispatch_approve_gate_no_waiting_gate() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("run_id", "01HXXXXXXXXXXXXXXXXXXXXXXX");
        let result = tool_approve_gate(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_reject_gate_no_waiting_gate() {
        let (_f, conductor) = make_test_conductor();
        let args = args_with("run_id", "01HXXXXXXXXXXXXXXXXXXXXXXX");
        let result = tool_reject_gate(&conductor, &args);
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_dispatch_approve_gate_success() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);

        let args = answer_args(&run_id, &step_id);
        let result = tool_approve_gate(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "approve_gate should succeed; got: {:?}",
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
        assert!(text.contains("approved"), "got: {text}");
    }

    #[test]
    fn test_dispatch_reject_gate_success() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);

        let args = answer_args(&run_id, &step_id);
        let result = tool_reject_gate(&conductor, &args);
        assert_ne!(
            result.is_error,
            Some(true),
            "reject_gate should succeed; got: {:?}",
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
        assert!(text.contains("rejected"), "got: {text}");
    }

    #[test]
    fn test_gate_answer_without_a_waiting_step_id_is_refused() {
        type Tool = fn(&Conductor, &serde_json::Map<String, Value>) -> CallToolResult;
        for tool in [tool_approve_gate as Tool, tool_reject_gate as Tool] {
            let (_f, conductor) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&conductor);
            for args in [args_with("run_id", &run_id), answer_args(&run_id, "nope")] {
                let result = tool(&conductor, &args);
                assert_eq!(result.is_error, Some(true));
                let text = result.content[0].as_text().unwrap().text.clone();
                assert!(text.contains("human_review"), "got: {text}");
                assert!(text.contains(&step_id), "got: {text}");
            }
            let steps =
                conductor_core::workflow::get_workflow_steps(&conductor.conn, &run_id).unwrap();
            assert!(conductor_core::workflow::is_waiting_gate(&steps[0]));
        }
    }

    #[test]
    fn test_gate_replies_say_when_the_run_waits_for_a_queue_slot() {
        type Tool = fn(&Conductor, &serde_json::Map<String, Value>) -> CallToolResult;
        for (tool, verb) in [
            (tool_approve_gate as Tool, "approved"),
            (tool_reject_gate as Tool, "rejected"),
        ] {
            let (_f, conductor) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&conductor);
            conductor_core::test_helpers::insert_test_repo(&conductor.conn, "rq", "queued", "/q");
            conductor_core::test_helpers::seed_full_queue(&conductor.conn, "rq", &run_id);

            let result = tool(&conductor, &answer_args(&run_id, &step_id));
            assert_ne!(result.is_error, Some(true));
            let text = result.content[0].as_text().unwrap().text.clone();
            assert!(text.contains(verb), "got: {text}");
            assert!(
                text.contains("waiting for a free queue slot"),
                "got: {text}"
            );
        }
    }

    #[test]
    fn test_dispatch_approve_gate_with_feedback() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);

        let mut args = answer_args(&run_id, &step_id);
        args.insert("feedback".to_string(), Value::String("LGTM".to_string()));
        let result = tool_approve_gate(&conductor, &args);
        assert_ne!(result.is_error, Some(true));

        // Verify the feedback was persisted
        let steps = conductor_core::workflow::get_workflow_steps(&conductor.conn, &run_id)
            .expect("get steps");
        assert_eq!(steps[0].gate_feedback.as_deref(), Some("LGTM"));
        assert_eq!(steps[0].gate_approved_by.as_deref(), Some("mcp"));
    }

    #[test]
    fn test_dispatch_reject_gate_with_feedback() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);

        let mut args = answer_args(&run_id, &step_id);
        args.insert(
            "feedback".to_string(),
            Value::String("Needs more work".to_string()),
        );
        let result = tool_reject_gate(&conductor, &args);
        assert_ne!(result.is_error, Some(true));

        // Verify the feedback was persisted
        let steps = conductor_core::workflow::get_workflow_steps(&conductor.conn, &run_id)
            .expect("get steps");
        assert_eq!(steps[0].gate_feedback.as_deref(), Some("Needs more work"));
        assert_eq!(steps[0].gate_approved_by.as_deref(), Some("mcp"));
    }
}
