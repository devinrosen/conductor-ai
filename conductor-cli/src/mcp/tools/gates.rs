use conductor_core::queue::{answer_held_gate, Caller, GateAnswer, GateHolder};
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{core_err, get_arg, tool_ok};

/// Answer the gate that `args` name: `step_id`, in the run `run_id` or in one of the runs of the
/// queued `ticket`. The reply says so when the run waits for a queue slot (#3801) or another
/// merge (#3855). An MCP tool's answer is an agent's (#4004), which the watch mode and the policy
/// of the run's repo limit (#3999).
fn answer_named_gate(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    answer: GateAnswer<'_>,
    verb: &str,
) -> CallToolResult {
    let conn = &conductor.conn;
    // Not `require_arg!`: the refusal of an answer without it names the waiting gate.
    let step_id = get_arg(args, "step_id");
    let answered =
        GateHolder::new(get_arg(args, "run_id"), get_arg(args, "ticket")).and_then(|holder| {
            let caller = Caller::agent(&conductor.config);
            answer_held_gate(conn, holder, step_id, "mcp", answer, caller)
        });
    let gate = match answered {
        Ok(gate) => gate,
        Err(e) => return core_err(&e),
    };
    let reply = format!("Gate {verb} for run {}.", gate.run_id);
    tool_ok(match gate.after.message() {
        Some(message) => format!("{reply} {message}"),
        None => reply,
    })
}

pub(super) fn tool_approve_gate(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    // Optional selections: JSON array of strings, e.g. ["finding-1","finding-2"]
    let selections: Option<Vec<String>> =
        args.get("selections")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });
    let answer = GateAnswer::Approve {
        feedback: get_arg(args, "feedback"),
        selections: selections.as_deref(),
    };
    answer_named_gate(conductor, args, answer, "approved")
}

pub(super) fn tool_reject_gate(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let answer = GateAnswer::Reject {
        feedback: get_arg(args, "feedback"),
    };
    answer_named_gate(conductor, args, answer, "rejected")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::test_helpers::make_test_conductor;
    use super::*;
    use conductor_core::test_helpers::{self as th, GateIn, TestDb};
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

        // An iterate-pr review stop, in a repo whose policy and the mode let an agent answer it
        // (#3999).
        th::insert_test_repo(conn, "ra", "agents", "/tmp/mcp-gates-agents");
        conn.execute(
            "UPDATE workflow_runs SET workflow_name = 'iterate-pr', repo_id = 'ra' WHERE id = ?1",
            [&run.id],
        )
        .unwrap();
        th::let_agents_act(conn, "ra", &checkout_of(conductor));

        (run.id.clone(), step_id)
    }

    /// A folder that lives as long as the test's database: the registered checkout of its repos.
    fn checkout_of(c: &Conductor) -> std::path::PathBuf {
        let db = conductor_core::db::connection_db_path(&c.conn).unwrap();
        db.parent().unwrap().to_path_buf()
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
        assert!(
            text.contains("exactly one of run_id and ticket"),
            "got: {text}"
        );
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
        assert!(
            text.contains("exactly one of run_id and ticket"),
            "got: {text}"
        );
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
    fn a_gate_answered_through_mcp_is_recorded_as_an_agents() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);
        let mut args = answer_args(&run_id, &step_id);
        args.insert("feedback".into(), Value::String("ship it".into()));
        let result = tool_approve_gate(&conductor, &args);
        assert_ne!(result.is_error, Some(true), "{:?}", result.content);
        let recorded: (String, String, String, String, Option<String>) = conductor
            .conn
            .query_row(
                "SELECT actor, kind, run_id, step_id, note FROM queue_actions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            recorded,
            (
                "agent".to_string(),
                "gate_approve".to_string(),
                run_id,
                step_id,
                Some("ship it".to_string())
            )
        );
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

    /// The MCP tool's answer is stored as `mcp`, without feedback too, never as
    /// `agent for <user>`, which only the CLI's agent answers are (#4512).
    #[test]
    fn test_dispatch_approve_gate_stores_mcp() {
        let (_f, conductor) = make_test_conductor();
        let (run_id, step_id) = make_waiting_gate(&conductor);

        let result = tool_approve_gate(&conductor, &answer_args(&run_id, &step_id));
        assert_ne!(result.is_error, Some(true));

        let steps = conductor_core::workflow::get_workflow_steps(&conductor.conn, &run_id)
            .expect("get steps");
        assert_eq!(steps[0].gate_approved_by.as_deref(), Some("mcp"));
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(!text.contains("agent for"), "got: {text}");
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

    type Tool = fn(&Conductor, &serde_json::Map<String, Value>) -> CallToolResult;
    const TOOLS: [(Tool, &str); 2] = [
        (tool_approve_gate as Tool, "completed"),
        (tool_reject_gate as Tool, "failed"),
    ];

    /// A conductor with the repo `alpha`, whose ticket 1 waits at the gate `gate-1` in `place`.
    /// Returns the run that holds the gate too.
    /// The repo's policy and the mode let an agent answer the gate (#3999): the merge run's gate
    /// follows a merge-gate that asked for a sign-off, a `pipeline` gate.
    fn item_at_gate(place: GateIn) -> (TestDb, Conductor, String) {
        let (f, c) = make_test_conductor();
        th::insert_test_repo(&c.conn, "r1", "alpha", "/tmp/mcp-gates-alpha");
        let run_id = th::seed_item_at_gate(&c.conn, "r1", "1", place);
        let asked = r#"{"asked_sign_off": "true", "shown_criteria": "[]"}"#;
        let at = "2026-01-01T00:00:00Z";
        let (id, run, name) = ("mg-1", "merge-1", "merge-gate");
        th::insert_test_step_output(&c.conn, id, run, name, "script", 0, at, "[]", asked);
        th::let_agents_act(&c.conn, "r1", &checkout_of(&c));
        (f, c, run_id)
    }

    fn ticket_args(ticket: &str, step_id: Option<&str>) -> serde_json::Map<String, Value> {
        let mut m = args_with("ticket", ticket);
        if let Some(step_id) = step_id {
            m.insert("step_id".to_string(), Value::String(step_id.to_string()));
        }
        m
    }

    fn step_status(c: &Conductor, step_id: &str) -> String {
        c.conn
            .query_row(
                "SELECT status FROM workflow_run_steps WHERE id = ?1",
                [step_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The text of a reply, which is an error or not as `is_error` says.
    fn reply(result: &CallToolResult, is_error: bool) -> String {
        let text = result.content[0].as_text().unwrap().text.clone();
        assert_eq!(result.is_error == Some(true), is_error, "{text}");
        text
    }

    #[test]
    fn a_second_answer_and_one_for_another_runs_step_change_nothing() {
        for (tool, status) in TOOLS {
            let (_f, c) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&c);
            th::insert_test_wf_run(&c.conn, "other", "wf", "waiting", None);
            let text = reply(&tool(&c, &answer_args("other", &step_id)), true);
            let owner = format!("it belongs to run {run_id}");
            assert!(text.contains(&owner), "{text}");
            assert_eq!(step_status(&c, &step_id), "waiting");

            reply(&tool(&c, &answer_args(&run_id, &step_id)), false);
            for (second, _) in TOOLS {
                let text = reply(&second(&c, &answer_args(&run_id, &step_id)), true);
                assert!(text.contains("by mcp"), "{text}");
                assert_eq!(step_status(&c, &step_id), status);
            }
        }
    }

    #[test]
    fn a_ticket_stands_in_for_the_run_id() {
        for place in GateIn::ALL {
            for (tool, status) in TOOLS {
                let (_f, c, run_id) = item_at_gate(place);
                let text = reply(&tool(&c, &ticket_args("alpha#1", Some("gate-1"))), false);
                assert!(text.contains(&format!("for run {run_id}.")), "{text}");
                assert_eq!(step_status(&c, "gate-1"), status, "{place:?}");
            }
        }
    }

    #[test]
    fn a_refused_answer_by_ticket_changes_nothing_and_lists_the_waiting_gates() {
        for (tool, _) in TOOLS {
            let (_f, c, run_id) = item_at_gate(GateIn::MergeRun);
            // Ticket 1's child run waits at a gate too, and its ticket run had one answered.
            // Pushback gates, like the one `seed_item_at_gate` makes: an agent may answer those.
            let gate = |id: &str, run: &str| {
                let at = "2026-01-01T00:01:00Z";
                th::insert_test_pushback_gate(&c.conn, id, run, 2, at, "waiting", None, None, None);
            };
            gate("second", "child-1");
            gate("answered", "run-1");
            conductor_core::workflow::approve_gate(&c.conn, "answered", "alice", None, None)
                .unwrap();
            for (step_id, says) in [
                (None, "must name its gate"),
                (Some("nope"), "there is no such step"),
                (Some("answered"), "already approved by alice"),
            ] {
                let text = reply(&tool(&c, &ticket_args("alpha#1", step_id)), true);
                assert!(text.contains(says), "{text}");
                for (run, step) in [(run_id.as_str(), "gate-1"), ("child-1", "second")] {
                    let listed = format!("(run {run}, step ID {step})");
                    assert!(text.contains(&listed), "{text}");
                    assert_eq!(step_status(&c, step), "waiting");
                }
            }

            // The gate named is answered, and the other one still waits.
            reply(&tool(&c, &ticket_args("alpha#1", Some("second"))), false);
            assert_ne!(step_status(&c, "second"), "waiting");
            assert_eq!(step_status(&c, "gate-1"), "waiting");
        }
    }

    #[test]
    fn a_ticket_with_no_gate_waiting_or_not_queued_is_an_error() {
        for (tool, _) in TOOLS {
            let (_f, c, _) = item_at_gate(GateIn::TicketRun);
            conductor_core::queue::insert_item(&c.conn, "r1", "2");
            for step_id in [None, Some("gate-1")] {
                let text = reply(&tool(&c, &ticket_args("alpha#2", step_id)), true);
                assert!(
                    text.contains("alpha#2 has no gate waiting: it is pending"),
                    "{text}"
                );
                let text = reply(&tool(&c, &ticket_args("alpha#9", step_id)), true);
                assert!(text.contains("no queue item matches 'alpha#9'"), "{text}");
            }
            assert_eq!(step_status(&c, "gate-1"), "waiting");
        }
    }

    #[test]
    fn a_ticket_and_a_run_id_together_or_neither_is_an_error() {
        for (tool, _) in TOOLS {
            let (_f, c, run_id) = item_at_gate(GateIn::TicketRun);
            let mut both = ticket_args("alpha#1", Some("gate-1"));
            both.insert("run_id".to_string(), Value::String(run_id));
            let text = reply(&tool(&c, &both), true);
            assert!(text.contains("exactly one of run_id and ticket"), "{text}");
            for neither in [args_with("step_id", "gate-1"), ticket_args(" ", None)] {
                let text = reply(&tool(&c, &neither), true);
                assert!(text.contains("exactly one of run_id and ticket"), "{text}");
            }
            assert_eq!(step_status(&c, "gate-1"), "waiting");
        }
    }

    /// The error text of a refusal, which must carry the MCP error code.
    fn refusal(result: &CallToolResult) -> String {
        let text = reply(result, true);
        assert!(text.starts_with("agent_not_allowed: "), "{text}");
        text
    }

    #[test]
    fn an_agents_answer_needs_the_gates_kind_in_the_mode_and_the_policy() {
        for (tool, status) in TOOLS {
            // Allowed: night, and night's policy, let an agent answer a review stop.
            let (_f, c) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&c);
            reply(&tool(&c, &answer_args(&run_id, &step_id)), false);
            assert_eq!(step_status(&c, &step_id), status);

            // Refused by the mode: `day` answers no gate.
            let (_f, c) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&c);
            th::set_watch_mode(&c.conn, "day");
            let text = refusal(&tool(&c, &answer_args(&run_id, &step_id)));
            assert!(text.contains("watch mode `day`"), "{text}");
            assert!(text.contains("`answer_gates`"), "{text}");
            assert!(text.contains("the mode refuses it"), "{text}");
            assert_eq!(step_status(&c, &step_id), "waiting");

            // Refused by the policy: it lists only `plan`.
            let (_f, c) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&c);
            let only_plan = "[queue.agent]\nanswer_gates = [\"plan\"]\n";
            th::write_pipeline_toml(&checkout_of(&c), only_plan);
            let text = refusal(&tool(&c, &answer_args(&run_id, &step_id)));
            assert!(text.contains("`[queue.agent]` of agents"), "{text}");
            assert!(text.contains("review_stop"), "{text}");
            assert!(text.contains("the repo's policy refuses it"), "{text}");
            assert_eq!(step_status(&c, &step_id), "waiting");

            // Without `[queue.agent]` nothing is allowed.
            let (_f, c) = make_test_conductor();
            let (run_id, step_id) = make_waiting_gate(&c);
            th::write_pipeline_toml(&checkout_of(&c), "[queue]\n");
            let text = refusal(&tool(&c, &answer_args(&run_id, &step_id)));
            assert!(text.contains("has no `[queue.agent]`"), "{text}");
            assert_eq!(step_status(&c, &step_id), "waiting");
        }
    }

    #[test]
    fn a_gate_of_no_listed_kind_or_a_releases_gate_is_a_persons() {
        for workflow in ["release", "label-ticket"] {
            for (tool, _) in TOOLS {
                let (_f, c) = make_test_conductor();
                let (run_id, step_id) = make_waiting_gate(&c);
                c.conn
                    .execute(
                        "UPDATE workflow_runs SET workflow_name = ?2 WHERE id = ?1",
                        rusqlite::params![run_id, workflow],
                    )
                    .unwrap();
                let text = refusal(&tool(&c, &answer_args(&run_id, &step_id)));
                assert!(text.contains("this gate is a person's"), "{text}");
                assert!(text.contains("night"), "{text}");
                assert_eq!(step_status(&c, &step_id), "waiting");
            }
        }
    }

    #[test]
    fn a_merge_gate_with_a_criterion_only_a_person_checks_is_a_persons() {
        for (tool, _) in TOOLS {
            let (_f, c, _) = item_at_gate(GateIn::MergeRun);
            let criterion = r#"{"asked_sign_off": "false", "shown_criteria": "[\"works\"]"}"#;
            c.conn
                .execute(
                    "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'mg-1'",
                    [criterion],
                )
                .unwrap();
            let text = refusal(&tool(&c, &ticket_args("alpha#1", Some("gate-1"))));
            assert!(text.contains("this gate is a person's"), "{text}");
            assert_eq!(step_status(&c, "gate-1"), "waiting");
        }
    }
}
