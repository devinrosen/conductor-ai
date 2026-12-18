#![allow(unused_imports)]

use super::*;
use crate::agent::AgentManager;

#[test]
fn test_gate_approve() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "human_review", "reviewer", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanReview,
        Some("Review?"),
        "48h",
    )
    .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    // Find waiting gate
    let waiting = crate::workflow::find_waiting_gate(&conn, &run.id).unwrap();
    assert!(waiting.is_some());
    assert_eq!(waiting.unwrap().id, step_id);

    // Approve
    crate::workflow::approve_gate(&conn, &step_id, "user", Some("Looks good!"), None).unwrap();

    // Verify
    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Completed);
    assert!(steps[0].gate_approved_at.is_some());
    assert_eq!(steps[0].gate_approved_by.as_deref(), Some("user"));
    assert_eq!(steps[0].gate_feedback.as_deref(), Some("Looks good!"));
}

#[test]
fn test_gate_reject() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "human_approval", "reviewer", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanApproval,
        Some("Approve?"),
        "24h",
    )
    .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    crate::workflow::reject_gate(&conn, &step_id, "user", None).unwrap();

    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Failed);
}

// ---------------------------------------------------------------------------
// PrApproval gate type
// ---------------------------------------------------------------------------

#[test]
fn test_gate_pr_approval_approve() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "pr_approval_gate", "gate", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::PrApproval, None, "48h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    crate::workflow::approve_gate(&conn, &step_id, "reviewer-bot", Some("PR approved"), None)
        .unwrap();

    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    assert_eq!(step.gate_type, Some(GateType::PrApproval.to_string()));
    assert_eq!(step.gate_approved_by.as_deref(), Some("reviewer-bot"));
}

#[test]
fn test_gate_pr_approval_reject() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "pr_approval_gate", "gate", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::PrApproval, None, "24h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    crate::workflow::reject_gate(&conn, &step_id, "reviewer", Some("Changes requested")).unwrap();

    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Failed);
    assert_eq!(step.gate_feedback.as_deref(), Some("Changes requested"));
}

// ---------------------------------------------------------------------------
// PrChecks gate type
// ---------------------------------------------------------------------------

#[test]
fn test_gate_pr_checks_approve() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "pr_checks_gate", "gate", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::PrChecks, None, "1h").unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    crate::workflow::approve_gate(&conn, &step_id, "ci-bot", Some("All checks passed"), None)
        .unwrap();

    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    assert_eq!(step.gate_type, Some(GateType::PrChecks.to_string()));
}

// ---------------------------------------------------------------------------
// Multi-select gate options
// ---------------------------------------------------------------------------

#[test]
fn test_gate_multiselect_options_and_approval() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "pick_items", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanReview,
        Some("Select items:"),
        "1h",
    )
    .unwrap();

    // Simulate the executor persisting resolved options
    let options_json = r#"[{"value":"finding-a","label":"finding-a"},{"value":"finding-b","label":"finding-b"},{"value":"finding-c","label":"finding-c"}]"#;
    crate::workflow::set_step_gate_options(&conn, &step_id, options_json).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    // Verify gate_options are stored and step is waiting
    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Waiting);
    assert!(step.gate_options.is_some(), "gate_options should be set");

    // Approve with a subset of selections
    let selections = vec!["finding-a".to_string(), "finding-c".to_string()];
    crate::workflow::approve_gate(&conn, &step_id, "user", None, Some(&selections)).unwrap();

    // Verify post-approval state
    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    assert!(step.gate_approved_at.is_some());
    assert_eq!(step.gate_approved_by.as_deref(), Some("user"));

    // Verify selections were persisted as JSON
    let stored: Vec<String> =
        serde_json::from_str(step.gate_selections.as_deref().unwrap()).unwrap();
    assert_eq!(stored, vec!["finding-a", "finding-c"]);

    // Verify context_out was built from selections
    let ctx = step.context_out.as_deref().unwrap();
    assert!(
        ctx.contains("- finding-a"),
        "context_out missing finding-a: {ctx}"
    );
    assert!(
        ctx.contains("- finding-c"),
        "context_out missing finding-c: {ctx}"
    );
    assert!(
        !ctx.contains("finding-b"),
        "context_out should not include unselected item"
    );
}

#[test]
fn test_gate_approve_empty_selections() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "pick_items", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanReview,
        Some("Select items:"),
        "1h",
    )
    .unwrap();

    let options_json = r#"[{"value":"item-x","label":"item-x"}]"#;
    crate::workflow::set_step_gate_options(&conn, &step_id, options_json).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    // Approve with empty selections (skip all)
    crate::workflow::approve_gate(&conn, &step_id, "user", None, Some(&[])).unwrap();

    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    // Empty selections → no context_out injected
    assert!(
        step.context_out.is_none(),
        "empty selections should not produce context_out"
    );
}

/// Poll `find_waiting_gate` until the run reaches a gate, panicking after 20s.
fn wait_for_gate(db_path: &std::path::Path, run_id: &str) -> WorkflowRunStep {
    let conn = crate::db::open_database(db_path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Some(step) = crate::workflow::find_waiting_gate(&conn, run_id).unwrap() {
            return step;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for a gate on run {run_id}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Start `def` through the real engine on a background thread and wait until
/// its run row exists. Returns the thread handle and the run id.
pub(super) fn spawn_standalone(
    def: runkon_flow::dsl::WorkflowDef,
    ws: &std::path::Path,
    db_path: &std::path::Path,
) -> (
    std::thread::JoinHandle<crate::error::Result<crate::workflow::WorkflowResult>>,
    String,
) {
    let params = crate::workflow::types::WorkflowExecStandalone {
        usage_admission: Default::default(),
        db_path: Some(db_path.to_path_buf()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.to_str().unwrap().to_string(),
            ws.to_str().unwrap().to_string(),
            crate::workflow::WorkflowExecConfig {
                poll_interval: std::time::Duration::from_millis(50),
                ..Default::default()
            },
        )
    };
    let handle = std::thread::spawn(move || crate::workflow::execute_workflow_standalone(&params));

    // The run row is created before any step executes.
    let conn = crate::db::open_database(db_path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let run_id = loop {
        if let Ok(id) = conn.query_row("SELECT id FROM workflow_runs LIMIT 1", [], |r| {
            r.get::<_, String>(0)
        }) {
            break id;
        }
        assert!(std::time::Instant::now() < deadline, "run never created");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    (handle, run_id)
}

/// Regression for #3151: gates started by the real engine must record their
/// type, prompt and timeout so `find_waiting_gate` and `approve_gate` work, both
/// for an unconditional gate and for one nested in an `if` body. runkon-flow
/// writes the metadata in the same insert that creates the step (#3196).
#[test]
fn test_engine_gates_are_findable_and_approvable() {
    use std::os::unix::fs::PermissionsExt;

    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let script = ws.path().join("emit.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
         echo '{\"markers\": [\"needs_review\"], \"context\": \"ok\"}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run_path = script.to_str().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        &format!(
            r#"workflow gate-wf {{
                meta {{ trigger = "manual" targets = ["worktree"] }}
                script a {{ run = "{run_path}" }}
                gate human_approval {{ prompt = "First approval" timeout = "1h" }}
                if a.needs_review {{
                    gate human_review {{ prompt = "Conditional approval" timeout = "2h" }}
                }}
            }}"#
        ),
        "<test>",
    )
    .expect("gate workflow should parse");

    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();

    let first = wait_for_gate(&db_path, &run_id);
    assert_eq!(first.gate_type.as_deref(), Some("human_approval"));
    assert_eq!(first.gate_prompt.as_deref(), Some("First approval"));
    assert_eq!(first.gate_timeout.as_deref(), Some("3600s"));
    crate::workflow::approve_gate(&conn, &first.id, "test", None, None).unwrap();

    let second = loop {
        let s = wait_for_gate(&db_path, &run_id);
        if s.id != first.id {
            break s;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(second.gate_type.as_deref(), Some("human_review"));
    assert_eq!(second.gate_prompt.as_deref(), Some("Conditional approval"));
    assert_eq!(second.gate_timeout.as_deref(), Some("7200s"));
    crate::workflow::approve_gate(&conn, &second.id, "test", None, None).unwrap();

    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(result.all_succeeded, "run should succeed after approvals");
}

/// A manually approved `human_approval` gate keeps its original approver: the
/// polled `HumanApprovalGateResolver` only mirrors the stored decision and the
/// engine never records a `gate_resolver:*` approver over it.
#[test]
fn test_engine_human_gate_manual_approval_keeps_approver() {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        r#"workflow human-gate-wf {
            meta { trigger = "manual" targets = ["worktree"] }
            gate human_approval { prompt = "Approve?" timeout = "1h" }
        }"#,
        "<test>",
    )
    .expect("gate workflow should parse");

    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();

    let gate = wait_for_gate(&db_path, &run_id);
    crate::workflow::approve_gate(&conn, &gate.id, "alice", Some("lgtm"), None).unwrap();

    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(result.all_succeeded, "run should succeed after approval");

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    let step = steps.iter().find(|s| s.id == gate.id).expect("gate step");
    assert_eq!(step.gate_approved_by.as_deref(), Some("alice"));
}

/// Two gates of the same type with different prompts and timeouts each record
/// their own metadata.
#[test]
fn test_engine_same_type_gates_record_their_own_prompts() {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        r#"workflow same-type-gates {
            meta { trigger = "manual" targets = ["worktree"] }
            gate human_approval { prompt = "First approval" timeout = "1h" }
            gate human_approval { prompt = "Second approval" timeout = "2h" }
        }"#,
        "<test>",
    )
    .expect("gate workflow should parse");

    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();

    let first = wait_for_gate(&db_path, &run_id);
    assert_eq!(first.gate_type.as_deref(), Some("human_approval"));
    assert_eq!(first.gate_prompt.as_deref(), Some("First approval"));
    assert_eq!(first.gate_timeout.as_deref(), Some("3600s"));
    crate::workflow::approve_gate(&conn, &first.id, "test", None, None).unwrap();

    let second = loop {
        let s = wait_for_gate(&db_path, &run_id);
        if s.id != first.id {
            break s;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(second.gate_type.as_deref(), Some("human_approval"));
    assert_eq!(second.gate_prompt.as_deref(), Some("Second approval"));
    assert_eq!(second.gate_timeout.as_deref(), Some("7200s"));
    crate::workflow::approve_gate(&conn, &second.id, "test", None, None).unwrap();

    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(result.all_succeeded, "run should succeed after approvals");
}

/// iterate-pr's review-stop gate (#3724): with `on_reject = continue`, a person's rejection
/// through conductor's `reject_gate` completes the gate instead of failing the run, keeps its
/// feedback, sets the `rejected` marker for `if <gate>.rejected`, and is not a stop.
const ON_REJECT_CONTINUE_WF: &str = r#"workflow reject-continues {
    meta { trigger = "manual" targets = ["worktree"] }
    gate human_approval { prompt = "Accept?" timeout = "1h" on_timeout = fail on_reject = continue }
    if human_approval.rejected {
      gate human_review { prompt = "Another round" timeout = "1h" on_timeout = fail }
    }
}"#;

#[test]
fn test_engine_rejected_gate_with_on_reject_continue_runs_the_rejected_branch() {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(ON_REJECT_CONTINUE_WF, "<test>")
        .expect("on_reject workflow should parse");

    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();

    let gate = wait_for_gate(&db_path, &run_id);
    assert_eq!(gate.gate_type.as_deref(), Some("human_approval"));
    crate::workflow::reject_gate(&conn, &gate.id, "alice", Some("fix the DRY finding")).unwrap();

    // The rejected branch's gate is reached, so the run went on past the rejection.
    let next = loop {
        let s = wait_for_gate(&db_path, &run_id);
        if s.id != gate.id {
            break s;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(next.gate_type.as_deref(), Some("human_review"));
    crate::workflow::approve_gate(&conn, &next.id, "alice", None, None).unwrap();

    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(
        result.all_succeeded,
        "a continued rejection must not fail the run"
    );

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    let step = steps.iter().find(|s| s.id == gate.id).expect("gate step");
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    assert_eq!(step.gate_feedback.as_deref(), Some("fix the DRY finding"));
    assert!(
        step.gate_approved_at.is_none(),
        "a rejection is not an approval"
    );
    let run = crate::workflow::get_workflow_run(&conn, &run_id)
        .unwrap()
        .expect("run");
    assert_eq!(run.status, WorkflowRunStatus::Completed);
}

#[test]
fn test_engine_approved_gate_with_on_reject_continue_skips_the_rejected_branch() {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(ON_REJECT_CONTINUE_WF, "<test>")
        .expect("on_reject workflow should parse");

    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();

    let gate = wait_for_gate(&db_path, &run_id);
    crate::workflow::approve_gate(&conn, &gate.id, "alice", Some("ship it"), None).unwrap();

    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(result.all_succeeded);

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert!(
        !steps
            .iter()
            .any(|s| s.gate_type.as_deref() == Some("human_review")),
        "approval must not enter the rejected branch"
    );
}

/// Run `def` to its first gate as the run of a queue item, with no slot free (#3801). Returns
/// the gate and the queue item's id.
fn gate_of_a_queued_run(
    conn: &rusqlite::Connection,
    db_path: &std::path::Path,
    run_id: &str,
) -> (WorkflowRunStep, String) {
    let gate = wait_for_gate(db_path, run_id);
    let (item_id, _) = crate::test_helpers::seed_full_queue(conn, "r1", run_id);
    (gate, item_id)
}

/// An answered gate held for a slot outlives the gate's timeout, and the note reaches the run
/// when it continues: the second gate's prompt renders it.
fn held_past_the_gate_timeout(answer: crate::queue::GateAnswer<'_>, answered_status: &str) {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        r#"workflow held-gate {
            meta { trigger = "manual" targets = ["worktree"] }
            gate human_approval { prompt = "Go?" timeout = "6s" on_timeout = fail on_reject = continue }
            gate human_review { prompt = "Note: {{gate_feedback}}" timeout = "1h" }
        }"#,
        "<test>",
    )
    .expect("gate workflow should parse");
    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();
    let (gate, item_id) = gate_of_a_queued_run(&conn, &db_path, &run_id);

    let config = Config::default();
    let answered =
        crate::queue::answer_gate(&conn, &config, &run_id, Some(&gate.id), "alice", answer)
            .unwrap();
    assert_eq!(answered.step_id, gate.id);
    assert_eq!(answered.after, crate::queue::AfterAnswer::WaitsForSlot);
    std::thread::sleep(std::time::Duration::from_secs(7));
    assert!(!handle.is_finished(), "the gate must not time out");
    let run = crate::workflow::get_workflow_run(&conn, &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, WorkflowRunStatus::Waiting);
    let held = crate::workflow::get_step_by_id(&conn, &gate.id)
        .unwrap()
        .unwrap();
    assert_eq!(held.status.to_string(), answered_status);

    crate::queue::set_state(&conn, &item_id, crate::queue::QueueState::Running, None).unwrap();
    let next = wait_for_gate(&db_path, &run_id);
    assert_ne!(next.id, gate.id);
    assert_eq!(next.gate_prompt.as_deref(), Some("Note: my note"));
    crate::workflow::approve_gate(&conn, &next.id, "alice", None, None).unwrap();
    let result = handle
        .join()
        .expect("workflow thread panicked")
        .expect("workflow should complete");
    assert!(result.all_succeeded);
}

#[test]
fn test_engine_holds_an_approved_gate_past_its_timeout() {
    held_past_the_gate_timeout(
        crate::queue::GateAnswer::Approve {
            feedback: Some("my note"),
            selections: None,
        },
        "completed",
    );
}

#[test]
fn test_engine_holds_a_rejected_gate_past_its_timeout() {
    held_past_the_gate_timeout(
        crate::queue::GateAnswer::Reject {
            feedback: Some("my note"),
        },
        "failed",
    );
}

/// Cancelling a held run ends it, and the gate keeps the person's answer.
#[test]
fn test_engine_cancelled_while_held_keeps_the_answer() {
    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        r#"workflow held-cancel {
            meta { trigger = "manual" targets = ["worktree"] }
            gate human_approval { prompt = "Go?" timeout = "1h" }
            gate human_review { prompt = "Never reached" timeout = "1h" }
        }"#,
        "<test>",
    )
    .expect("gate workflow should parse");
    let (handle, run_id) = spawn_standalone(def, ws.path(), &db_path);
    let conn = crate::db::open_database(&db_path).unwrap();
    let (gate, _) = gate_of_a_queued_run(&conn, &db_path, &run_id);
    let answer = crate::queue::GateAnswer::Approve {
        feedback: Some("go"),
        selections: None,
    };
    let config = Config::default();
    crate::queue::answer_gate(&conn, &config, &run_id, Some(&gate.id), "alice", answer).unwrap();

    crate::workflow::cancel_run(&conn, &run_id, "changed my mind").unwrap();
    let _ = handle.join().expect("workflow thread panicked");
    let run = crate::workflow::get_workflow_run(&conn, &run_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, WorkflowRunStatus::Cancelled);
    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(steps.len(), 1, "no later step may start: {steps:?}");
    assert_eq!(steps[0].gate_approved_by.as_deref(), Some("alice"));
    assert_eq!(steps[0].gate_feedback.as_deref(), Some("go"));
}

// ---------------------------------------------------------------------------
// An answer names its gate, and the first one wins (#3822)
// ---------------------------------------------------------------------------

const APPROVE: crate::queue::GateAnswer<'static> = crate::queue::GateAnswer::Approve {
    feedback: Some("yes"),
    selections: None,
};
const REJECT: crate::queue::GateAnswer<'static> = crate::queue::GateAnswer::Reject {
    feedback: Some("no"),
};

/// A step `<name>-id` of `run_id`, waiting since the start of 2026.
fn insert_open_step(conn: &rusqlite::Connection, run_id: &str, name: &str, role: &str, pos: i64) {
    let id = format!("{name}-id");
    crate::test_helpers::insert_test_wf_step(
        conn,
        &id,
        run_id,
        name,
        role,
        "waiting",
        pos,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    // A gate waits for a person only when it is a person gate type.
    if role == "gate" {
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    }
}

fn answer(
    conn: &rusqlite::Connection,
    step_id: Option<&str>,
    by: &str,
    answer: crate::queue::GateAnswer<'_>,
) -> crate::error::Result<crate::queue::AnsweredGate> {
    crate::queue::answer_gate(conn, &Config::default(), "run1", step_id, by, answer)
}

fn refusal(
    result: crate::error::Result<crate::queue::AnsweredGate>,
) -> crate::workflow::GateRefusal {
    match result {
        Err(crate::error::ConductorError::GateAnswerRefused(refusal)) => *refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every step's answer columns, to see that a refusal changed nothing.
fn answers(conn: &rusqlite::Connection) -> Vec<(String, String, Option<String>, Option<String>)> {
    conn.prepare(
        "SELECT id, status, gate_approved_by, gate_feedback FROM workflow_run_steps ORDER BY id",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn of_two_answers_that_both_saw_the_gate_waiting_the_first_is_kept() {
    for (first, second, status, verb, note) in [
        (APPROVE, REJECT, "completed", "approved", "yes"),
        (REJECT, APPROVE, "failed", "rejected", "no"),
        (APPROVE, APPROVE, "completed", "approved", "yes"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let alice = crate::test_helpers::open_test_db_file(&path);
        crate::test_helpers::insert_test_wf_run(&alice, "run1", "wf", "waiting", None);
        insert_open_step(&alice, "run1", "plan", "gate", 0);
        let bob = crate::db::open_database(&path).unwrap();

        // Both read the gate before either writes.
        for conn in [&alice, &bob] {
            let seen = crate::workflow::find_waiting_gate(conn, "run1").unwrap();
            assert_eq!(seen.unwrap().id, "plan-id");
        }
        let answered = answer(&alice, Some("plan-id"), "alice", first).unwrap();
        assert_eq!(answered.step_name, "plan");
        let late = refusal(answer(&bob, Some("plan-id"), "bob", second));

        assert_eq!(late.code(), "gate_already_answered");
        let message = late.message();
        assert!(
            message.starts_with(&format!("already {verb} by alice at ")),
            "{message}"
        );
        assert!(late.waiting_gates.is_empty());
        assert_eq!(
            answers(&bob),
            [(
                "plan-id".to_string(),
                status.to_string(),
                Some("alice".to_string()),
                Some(note.to_string())
            )]
        );
    }
}

#[test]
fn a_late_answer_leaves_the_next_gate_waiting() {
    let conn = setup_db();
    crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", "waiting", None);
    insert_open_step(&conn, "run1", "plan", "gate", 0);
    answer(&conn, Some("plan-id"), "alice", APPROVE).unwrap();
    insert_open_step(&conn, "run1", "merge", "gate", 1);
    let before = answers(&conn);

    // Invalid selections too: the refusal says that the answer is late, not that they are wrong.
    let selections = ["x".to_string()];
    let with_selections = crate::queue::GateAnswer::Approve {
        feedback: None,
        selections: Some(&selections),
    };
    for late in [APPROVE, REJECT, with_selections] {
        let r = refusal(answer(&conn, Some("plan-id"), "bob", late));
        assert_eq!(r.code(), "gate_already_answered");
        assert_eq!(r.waiting_gates.len(), 1);
        assert_eq!(r.waiting_gates[0].step_id, "merge-id");
        let text = r.to_string();
        assert!(
            text.contains("gate merge (run run1, step ID merge-id)"),
            "{text}"
        );
        assert_eq!(answers(&conn), before);
    }
}

/// `on_reject = continue` turns the rejected step `completed`.
#[test]
fn a_rejection_that_continued_still_reads_as_a_rejection() {
    let conn = setup_db();
    crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", "waiting", None);
    insert_open_step(&conn, "run1", "plan", "gate", 0);
    answer(&conn, Some("plan-id"), "alice", REJECT).unwrap();
    set_step_status(&conn, "plan-id", WorkflowStepStatus::Completed);
    let message = refusal(answer(&conn, Some("plan-id"), "bob", APPROVE)).message();
    assert!(
        message.starts_with("already rejected by alice"),
        "{message}"
    );
}

#[test]
fn an_answer_that_names_no_waiting_gate_of_the_run_changes_nothing() {
    let conn = setup_db();
    for run in ["run1", "run2"] {
        crate::test_helpers::insert_test_wf_run(&conn, run, "wf", "waiting", None);
    }
    insert_open_step(&conn, "run1", "plan", "gate", 2);
    insert_open_step(&conn, "run1", "build", "actor", 0);
    insert_open_step(&conn, "run1", "late", "gate", 1);
    insert_open_step(&conn, "run2", "other", "gate", 0);
    set_step_status(&conn, "build-id", WorkflowStepStatus::Running);
    set_step_status(&conn, "late-id", WorkflowStepStatus::TimedOut);
    let before = answers(&conn);

    for (step_id, code, detail) in [
        (None, "gate_step_id_required", "step ID"),
        (Some("  "), "gate_step_id_required", "step ID"),
        (Some("nope"), "gate_not_waiting", "no such step"),
        (
            Some("other-id"),
            "gate_not_waiting",
            "it belongs to run run2",
        ),
        (Some("build-id"), "gate_not_waiting", "it is not a gate"),
        (Some("late-id"), "gate_not_waiting", "it timed out"),
    ] {
        for wrong in [APPROVE, REJECT] {
            let r = refusal(answer(&conn, step_id, "bob", wrong));
            assert_eq!(r.code(), code, "{step_id:?}");
            let text = r.to_string();
            assert!(text.contains(detail), "{step_id:?}: {text}");
            assert!(
                text.contains("gate plan (run run1, step ID plan-id)"),
                "{text}"
            );
            assert_eq!(answers(&conn), before, "{step_id:?}");
        }
    }

    let unknown_run = crate::queue::answer_gate(
        &conn,
        &Config::default(),
        "nope",
        Some("plan-id"),
        "bob",
        APPROVE,
    );
    assert!(matches!(
        unknown_run,
        Err(crate::error::ConductorError::WorkflowRunNotFound { .. })
    ));
}

#[test]
fn each_of_two_open_gates_is_answered_by_its_id() {
    let conn = setup_db();
    crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", "waiting", None);
    insert_open_step(&conn, "run1", "a", "gate", 0);
    insert_open_step(&conn, "run1", "b", "gate", 1);
    let missing = refusal(answer(&conn, None, "alice", APPROVE));
    assert_eq!(missing.waiting_gates.len(), 2);
    let a = answer(&conn, Some("a-id"), "alice", APPROVE).unwrap();
    let b = answer(&conn, Some("b-id"), "bob", REJECT).unwrap();
    assert_eq!((a.step_name.as_str(), b.step_name.as_str()), ("a", "b"));
    let stored = answers(&conn);
    assert_eq!(stored[0].2.as_deref(), Some("alice"));
    assert_eq!(stored[1].2.as_deref(), Some("bob"));
}

/// `open_gates` falls back to the run's own gate when none counts as waiting.
#[test]
fn a_refusal_names_a_running_gate_and_a_gate_of_an_ended_run() {
    for (run_status, step_status) in [
        ("running", WorkflowStepStatus::Running),
        ("failed", WorkflowStepStatus::Waiting),
    ] {
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", run_status, None);
        insert_open_step(&conn, "run1", "plan", "gate", 0);
        set_step_status(&conn, "plan-id", step_status);
        let before = answers(&conn);

        let r = refusal(answer(&conn, None, "alice", APPROVE));
        assert_eq!(r.code(), "gate_step_id_required");
        assert_eq!(r.waiting_gates.len(), 1, "{run_status}");
        assert_eq!(r.waiting_gates[0].run_id, "run1");
        assert_eq!(r.waiting_gates[0].step_id, "plan-id");
        assert_eq!(r.waiting_gates[0].step_name, "plan");
        assert_eq!(answers(&conn), before, "{run_status}");

        answer(&conn, Some("plan-id"), "alice", APPROVE).unwrap();
        assert_eq!(answers(&conn)[0].2.as_deref(), Some("alice"));
    }
}

/// The gate is in a child run: an answer to the parent is refused and names the child.
#[test]
fn an_answer_to_the_parent_run_is_told_the_childs_gate() {
    let conn = setup_db();
    for run in ["run1", "kid"] {
        crate::test_helpers::insert_test_wf_run(&conn, run, "wf", "waiting", None);
    }
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'run1' WHERE id = 'kid'",
        [],
    )
    .unwrap();
    insert_open_step(&conn, "kid", "plan", "gate", 0);
    for step_id in [None, Some("plan-id")] {
        let r = refusal(answer(&conn, step_id, "alice", APPROVE));
        assert_eq!(r.waiting_gates.len(), 1);
        assert_eq!(r.waiting_gates[0].run_id, "kid");
        assert_eq!(r.waiting_gates[0].step_id, "plan-id");
    }
}

#[test]
fn a_refused_answer_leaves_the_queue_item_gated() {
    let conn = setup_db();
    crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", "waiting", None);
    insert_open_step(&conn, "run1", "plan", "gate", 0);
    let (item_id, busy) = crate::test_helpers::seed_full_queue(&conn, "r1", "run1");
    // A slot is free, so an accepted answer would take it.
    crate::queue::set_state(&conn, &busy, crate::queue::QueueState::Merged, None).unwrap();
    let state = || {
        conn.query_row(
            "SELECT state FROM queue_items WHERE id = ?1",
            [&item_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    refusal(answer(&conn, None, "alice", APPROVE));
    refusal(answer(&conn, Some("nope"), "alice", APPROVE));
    assert_eq!(state(), "gated");
    answer(&conn, Some("plan-id"), "alice", APPROVE).unwrap();
    assert_eq!(state(), "running");
}
