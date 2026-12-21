//! Backwards-compat re-export of the canonical implementation that now lives in
//! `runkon_flow::persistence_sqlite` (Phase 4 step 4.3).
//!
//! Existing call sites import [`SqliteWorkflowPersistence`] from
//! `crate::workflow` — keeping the path stable here lets the move land without
//! ripple changes through the engine, CLI, TUI, and web layers. The integration
//! tests below verify the runkon-flow implementation against conductor's actual
//! schema (migrations + helper tables) rather than re-testing trait semantics.

//!
//! conductor owns the workflow tables and their migrations (runkon#131), so non-test code
//! wraps its connection with the unchecked `from_shared_connection` and never calls
//! `SchemaStore::migrate` or `open_checked`. `open` is used only by tests.

pub use runkon_flow::persistence_sqlite::SqliteWorkflowPersistence;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use runkon_flow::dsl::GateKind;
    use runkon_flow::traits::persistence::prelude::*;
    use runkon_flow::traits::persistence::{
        GateAnswer, GateApprovalState, GateStepInfo, NewRun, NewStep, RunStatusWrite, StepUpdate,
    };

    use crate::workflow::WorkflowStepStatus;

    use crate::agent::AgentManager;
    use crate::workflow::WorkflowRunStatus;

    use super::SqliteWorkflowPersistence;

    fn make_persistence() -> (SqliteWorkflowPersistence, String) {
        let conn = crate::test_helpers::setup_db();
        let agent_mgr = AgentManager::new(&conn);
        let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
        let shared = Arc::new(Mutex::new(conn));
        (
            SqliteWorkflowPersistence::from_shared_connection(shared),
            parent.id,
        )
    }

    fn make_new_run(parent_run_id: String) -> NewRun {
        NewRun {
            workflow_name: "test-wf".to_string(),
            parent_run_id,
            dry_run: false,
            trigger: "manual".to_string(),
            definition_snapshot: None,
            parent_workflow_run_id: None,
        }
    }

    /// A gate step of `run_id` that waits for an answer: runkon 0.16+ answers only a
    /// `waiting` step, and runkon 0.22 only a step with a gate kind.
    fn waiting_gate_step(p: &SqliteWorkflowPersistence, run_id: &str, name: &str) -> String {
        let step_id = p
            .insert_step(
                NewStep {
                    gate: Some(GateStepInfo {
                        gate_type: GateKind::HumanApproval,
                        prompt: None,
                        timeout_secs: None,
                        options: vec![],
                    }),
                    script: None,
                    workflow_run_id: run_id.to_string(),
                    step_name: name.to_string(),
                    role: "gate".to_string(),
                    can_commit: false,
                    position: 0,
                    iteration: 0,
                    retry_count: None,
                    generation: 0,
                },
                Utc::now(),
            )
            .unwrap();
        p.update_step(
            &step_id,
            StepUpdate {
                generation: 0,
                status: WorkflowStepStatus::Waiting,
                child_run_id: None,
                result_text: None,
                context_out: None,
                markers_out: None,
                retry_count: None,
                structured_output: None,
                step_error: None,
                output_file: None,
            },
            Utc::now(),
        )
        .unwrap();
        step_id
    }

    #[test]
    fn get_gate_approval_returns_pending_for_unknown_step() {
        let (p, _) = make_persistence();
        let result = p.get_gate_approval("nonexistent-step");
        assert!(matches!(result, Ok(GateApprovalState::Pending)));
    }

    #[test]
    fn create_run_and_get_run_roundtrip() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        assert_eq!(run.workflow_name, "test-wf");
        let fetched = p.get_run(&run.id).unwrap();
        assert_eq!(fetched.map(|r| r.id), Some(run.id));
    }

    #[test]
    fn approve_gate_then_get_approval_returns_approved() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        let step_id = waiting_gate_step(&p, &run.id, "approval-gate");
        assert_eq!(
            p.approve_gate(
                &run.id,
                &step_id,
                "human",
                Some("looks good"),
                None,
                Utc::now()
            )
            .unwrap(),
            GateAnswer::Recorded
        );
        let state = p.get_gate_approval(&step_id).unwrap();
        assert!(matches!(state, GateApprovalState::Approved { .. }));
    }

    #[test]
    fn reject_gate_then_get_approval_returns_rejected() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        let step_id = waiting_gate_step(&p, &run.id, "review-gate");
        assert_eq!(
            p.reject_gate(&run.id, &step_id, "human", Some("needs work"), Utc::now())
                .unwrap(),
            GateAnswer::Recorded
        );
        let state = p.get_gate_approval(&step_id).unwrap();
        assert!(matches!(state, GateApprovalState::Rejected { .. }));
    }

    #[test]
    fn update_run_status_roundtrip() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        assert_eq!(
            p.update_run_status(&run.id, WorkflowRunStatus::Running, None, None, Utc::now())
                .unwrap(),
            RunStatusWrite::Applied
        );
        let active = p.list_active_runs(&[WorkflowRunStatus::Running]).unwrap();
        assert!(active.iter().any(|r| r.id == run.id));
    }

    #[test]
    fn from_shared_connection_creates_working_persistence() {
        let conn = crate::test_helpers::setup_db();
        let agent_mgr = AgentManager::new(&conn);
        let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

        let shared = Arc::new(Mutex::new(conn));
        let p = SqliteWorkflowPersistence::from_shared_connection(Arc::clone(&shared));

        let run = p.create_run(make_new_run(parent.id), Utc::now()).unwrap();
        assert_eq!(run.workflow_name, "test-wf");

        let fetched = p.get_run(&run.id).unwrap();
        assert!(
            fetched.is_some(),
            "run should be retrievable after creation"
        );
    }

    #[test]
    fn from_shared_connection_shares_state_with_raw_connection() {
        let conn = crate::test_helpers::setup_db();
        let agent_mgr = AgentManager::new(&conn);
        let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

        let shared = Arc::new(Mutex::new(conn));
        let p = SqliteWorkflowPersistence::from_shared_connection(Arc::clone(&shared));

        let run = p.create_run(make_new_run(parent.id), Utc::now()).unwrap();

        // Verify state is visible through the shared connection handle too.
        let guard = shared.lock().unwrap();
        let found = crate::workflow::get_workflow_run(&guard, &run.id).unwrap();
        assert!(
            found.is_some(),
            "run written via persistence should be visible through shared conn"
        );
    }

    #[test]
    fn is_run_cancelled_returns_true_for_cancelled_status() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        assert_eq!(
            p.update_run_status(
                &run.id,
                WorkflowRunStatus::Cancelled,
                None,
                None,
                Utc::now()
            )
            .unwrap(),
            RunStatusWrite::Applied
        );
        assert!(p.is_run_cancelled(&run.id).unwrap());
    }

    #[test]
    fn is_run_cancelled_returns_true_for_cancelling_status() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        assert_eq!(
            p.update_run_status(
                &run.id,
                WorkflowRunStatus::Cancelling,
                None,
                None,
                Utc::now()
            )
            .unwrap(),
            RunStatusWrite::Applied
        );
        assert!(p.is_run_cancelled(&run.id).unwrap());
    }

    #[test]
    fn is_run_cancelled_returns_false_for_running_status() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        assert_eq!(
            p.update_run_status(&run.id, WorkflowRunStatus::Running, None, None, Utc::now())
                .unwrap(),
            RunStatusWrite::Applied
        );
        assert!(!p.is_run_cancelled(&run.id).unwrap());
    }

    #[test]
    fn is_run_cancelled_returns_false_for_nonexistent_run() {
        let (p, _) = make_persistence();
        assert!(!p.is_run_cancelled("nonexistent-run-id").unwrap());
    }

    /// `approve_gate` with non-empty `selections` must write `context_out` to the step row.
    #[test]
    fn approve_gate_with_selections_sets_context_out() {
        let conn = crate::test_helpers::setup_db();
        let agent_mgr = AgentManager::new(&conn);
        let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

        let shared = Arc::new(Mutex::new(conn));
        let p = SqliteWorkflowPersistence::from_shared_connection(Arc::clone(&shared));

        let run = p.create_run(make_new_run(parent.id), Utc::now()).unwrap();
        let step_id = waiting_gate_step(&p, &run.id, "review-gate");

        // Configure gate_options so validation passes for the selections.
        // The validation expects an array of objects with a "value" key.
        {
            let conn = shared.lock().unwrap();
            crate::workflow::set_step_gate_options(
                &conn,
                &step_id,
                r#"[{"value":"item-a"},{"value":"item-b"},{"value":"item-c"}]"#,
            )
            .unwrap();
        }

        let selections = vec!["item-a".to_string(), "item-b".to_string()];
        assert_eq!(
            p.approve_gate(
                &run.id,
                &step_id,
                "human",
                None,
                Some(&selections),
                Utc::now()
            )
            .unwrap(),
            GateAnswer::Recorded
        );

        let steps = p.get_steps(&run.id).unwrap();
        let step = steps.iter().find(|s| s.id == step_id).unwrap();
        let context_out = step
            .context_out
            .as_deref()
            .expect("context_out should be set when selections are provided");
        assert!(
            context_out.contains("item-a"),
            "context_out should contain the first selection; got: {context_out:?}"
        );
        assert!(
            context_out.contains("item-b"),
            "context_out should contain the second selection; got: {context_out:?}"
        );
    }

    /// `approve_gate` with `selections = Some(&[])` (empty slice) must NOT set
    /// `context_out` — the persistence layer filters empty selections out.
    #[test]
    fn approve_gate_with_empty_selections_sets_no_context_out() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        let step_id = waiting_gate_step(&p, &run.id, "review-gate");

        assert_eq!(
            p.approve_gate(&run.id, &step_id, "human", None, Some(&[]), Utc::now())
                .unwrap(),
            GateAnswer::Recorded
        );

        let steps = p.get_steps(&run.id).unwrap();
        let step = steps.iter().find(|s| s.id == step_id).unwrap();
        assert!(
            step.context_out.is_none(),
            "context_out should be None for empty selections; got: {:?}",
            step.context_out
        );
    }

    /// `get_gate_approval` must preserve `feedback` on the `Approved` variant.
    #[test]
    fn get_gate_approval_approved_preserves_feedback() {
        let (p, parent_id) = make_persistence();
        let run = p.create_run(make_new_run(parent_id), Utc::now()).unwrap();
        let step_id = waiting_gate_step(&p, &run.id, "approval-gate");

        assert_eq!(
            p.approve_gate(&run.id, &step_id, "human", Some("lgtm"), None, Utc::now())
                .unwrap(),
            GateAnswer::Recorded
        );

        let state = p.get_gate_approval(&step_id).unwrap();
        match state {
            GateApprovalState::Approved {
                feedback,
                selections,
            } => {
                assert_eq!(
                    feedback,
                    Some("lgtm".to_string()),
                    "feedback must survive the approve_gate/get_gate_approval roundtrip"
                );
                assert!(
                    selections.is_none(),
                    "selections should be None when not provided"
                );
            }
            other => panic!("expected Approved, got {other:?}"),
        }
    }

    #[test]
    fn open_creates_usable_connection_at_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        // Apply conductor migrations so the workflow tables exist.
        crate::db::open_database(&path).expect("migrations should apply");
        // open() must succeed and produce a functional persistence instance.
        let p = SqliteWorkflowPersistence::open(&path).expect("open() should succeed");
        // A get on a nonexistent run returns Ok(None), proving the connection is live.
        assert!(
            p.get_run("nonexistent-run-id").unwrap().is_none(),
            "get_run on a fresh DB should return None for unknown IDs"
        );
    }
}
