#![allow(unused_imports)]

use std::sync::Arc;

use rusqlite::Connection;

use super::*;
use crate::agent::AgentManager;

#[test]
fn test_get_active_run_for_worktree_none_when_empty() {
    let conn = setup_db();
    let active = crate::workflow::get_active_run_for_worktree(&conn, "w1").unwrap();
    assert!(active.is_none());
}

#[test]
fn test_get_active_run_for_worktree_returns_active() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "my-flow",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    // Set status to running
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();

    let active = crate::workflow::get_active_run_for_worktree(&conn, "w1").unwrap();
    assert!(active.is_some());
    assert_eq!(active.unwrap().workflow_name, "my-flow");
}

#[test]
fn test_get_active_run_for_worktree_none_after_completion() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "my-flow",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        Some("done"),
        None,
    )
    .unwrap();

    let active = crate::workflow::get_active_run_for_worktree(&conn, "w1").unwrap();
    assert!(active.is_none());
}

#[test]
fn test_get_active_run_for_worktree_ignores_other_worktree() {
    let conn = setup_db();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r1', 'feat-other', 'feat/other', '/tmp/ws/other', 'active', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w2"), "workflow", None).unwrap();

    let run = crate::workflow::create_workflow_run(
        &conn,
        "other-flow",
        Some("w2"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();

    // w1 should see no active runs
    let active = crate::workflow::get_active_run_for_worktree(&conn, "w1").unwrap();
    assert!(active.is_none());
}

#[test]
fn test_mark_interrupted_steps_failed() {
    let conn = setup_db();
    let run_id = setup_run_with_steps(&conn);

    let count = crate::workflow::mark_interrupted_steps_failed(&conn, &run_id).unwrap();
    // Only the 'running' step changes; the 'failed' one is kept as it was
    assert_eq!(count, 1);

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Completed); // unchanged
    assert_eq!(steps[1].status, WorkflowStepStatus::Failed); // was failed
    assert_eq!(steps[1].result_text.as_deref(), Some("error")); // kept
    assert_eq!(steps[2].status, WorkflowStepStatus::Failed); // was running
    assert_eq!(
        steps[2].step_error.as_deref(),
        Some(crate::workflow::INTERRUPTED_STEP_MSG)
    );
    assert!(steps[2].ended_at.is_some());
}

#[test]
fn test_supersede_all_completed_steps() {
    let conn = setup_db();
    let run_id = setup_run_with_steps(&conn);

    let count = crate::workflow::supersede_steps_from_position(
        &conn,
        &run_id,
        0,
        crate::workflow::SUPERSEDED_ON_RESTART_MSG,
    )
    .unwrap();
    assert_eq!(count, 1);

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Skipped); // was completed
    assert_eq!(
        steps[0].step_error.as_deref(),
        Some(crate::workflow::SUPERSEDED_ON_RESTART_MSG)
    );
    assert_eq!(steps[0].result_text.as_deref(), Some("result-a")); // kept
    assert_eq!(steps[0].context_out.as_deref(), Some("ctx-a")); // kept
}

#[test]
fn test_supersede_steps_from_position() {
    let conn = setup_db();
    let run_id = setup_run_with_steps(&conn);

    // Supersede from position 1 onwards: only completed rows change
    let count =
        crate::workflow::supersede_steps_from_position(&conn, &run_id, 1, "superseded: test")
            .unwrap();
    assert_eq!(count, 0); // positions 1 and 2 are failed/running, not completed

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Completed); // position 0 unchanged
    assert_eq!(steps[1].status, WorkflowStepStatus::Failed);
    assert_eq!(steps[2].status, WorkflowStepStatus::Running);

    // From position 0 the completed row is superseded
    let count =
        crate::workflow::supersede_steps_from_position(&conn, &run_id, 0, "superseded: test")
            .unwrap();
    assert_eq!(count, 1);
}

/// Create a standalone-DB workflow run with the given status and definition snapshot.
/// Returns `(_tmp, db_path, run_id, config)`. Keep `_tmp` in scope to keep the database.
fn setup_standalone_run(
    status: WorkflowRunStatus,
    snapshot: Option<&str>,
) -> (
    TestDb,
    std::path::PathBuf,
    String,
    &'static crate::config::Config,
) {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = make_resume_config();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        snapshot,
    )
    .unwrap();
    crate::workflow::update_workflow_status(&conn, &run.id, status, None, None).unwrap();
    (_tmp, db_path, run.id.clone(), config)
}

/// Build a `WorkflowResumeInput` with all-default optional fields.
fn make_resume_input<'a>(
    config: &'a crate::config::Config,
    run_id: &'a str,
    db_path: &std::path::Path,
    from_step: Option<&'a str>,
    restart: bool,
) -> WorkflowResumeInput<'a> {
    WorkflowResumeInput {
        usage_admission: Default::default(),
        config,
        workflow_run_id: run_id,
        model: None,
        runtime: None,
        from_step,
        restart,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.to_path_buf()),
        shutdown: None,
    }
}

#[test]
fn test_resume_rejects_completed_run() {
    let (_tmp, db_path, run_id, config) =
        setup_standalone_run(WorkflowRunStatus::Completed, Some("{}"));
    let input = make_resume_input(config, &run_id, &db_path, None, false);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string().contains("Cannot resume a completed"),
        "Expected completed-run error, got: {err}"
    );
}

#[test]
fn test_resume_rejects_cancelled_run() {
    let (_tmp, db_path, run_id, config) =
        setup_standalone_run(WorkflowRunStatus::Cancelled, Some("{}"));
    let input = make_resume_input(config, &run_id, &db_path, None, false);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string().contains("Cannot resume a cancelled"),
        "Expected cancelled-run error, got: {err}"
    );
}

#[test]
fn test_resume_rejects_running_run() {
    let err = validate_resume_preconditions(&WorkflowRunStatus::Running, false, None).unwrap_err();
    assert!(
        err.to_string().contains("already running"),
        "Expected running-run error, got: {err}"
    );
    assert!(
        err.to_string().contains("conductor queue run"),
        "a run whose process died is the queue runner's to resume, got: {err}"
    );
}

#[test]
fn test_resume_rejects_restart_and_from_step_together() {
    let (_tmp, db_path, run_id, config) =
        setup_standalone_run(WorkflowRunStatus::Failed, Some("{}"));
    let input = make_resume_input(config, &run_id, &db_path, Some("step-one"), true);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string()
            .contains("--restart and --from-step together"),
        "Expected conflict error, got: {err}"
    );
}

#[test]
fn test_resume_rejects_missing_snapshot() {
    // snapshot = None so the run has no definition_snapshot
    let (_tmp, db_path, run_id, config) = setup_standalone_run(WorkflowRunStatus::Failed, None);
    let input = make_resume_input(config, &run_id, &db_path, None, false);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string().contains("no definition snapshot"),
        "Expected missing-snapshot error, got: {err}"
    );
}

#[test]
fn test_resume_rejects_nonexistent_run() {
    let (_tmp, db_path) = make_standalone_db();
    let config = make_resume_config();
    let input = make_resume_input(config, "nonexistent-id", &db_path, None, false);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string().contains("not found"),
        "Expected not-found error, got: {err}"
    );
}

#[test]
fn test_resume_rejects_nonexistent_from_step() {
    let (_tmp, db_path, run_id, config) =
        setup_standalone_run(WorkflowRunStatus::Failed, Some("{}"));
    let conn = crate::db::open_database(&db_path).unwrap();

    // Add a step so the run has steps to search through
    let s0 = crate::workflow::insert_step(&conn, &run_id, "step-a", "actor", false, 0, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &s0,
        WorkflowStepStatus::Completed,
        None,
        Some("ok"),
        None,
        None,
        Some(0),
    )
    .unwrap();

    let input = make_resume_input(config, &run_id, &db_path, Some("nonexistent-step"), false);
    let err = resume_workflow(&input).unwrap_err();
    assert!(
        err.to_string().contains("not found in workflow run"),
        "Expected step-not-found error, got: {err}"
    );
}

/// Regression test for #816: resume_workflow must fall back to the repo root when
/// the worktree path recorded in the DB no longer exists on disk.
/// setup_db() creates worktree `w1` with path `/tmp/ws/feat-test` — absent on disk.
#[test]
fn test_resume_workflow_falls_back_to_repo_root_when_worktree_path_missing() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = make_resume_config();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

    // Serialize a valid empty WorkflowDef as the snapshot so resume can deserialize it.
    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("prior error"),
        None,
    )
    .unwrap();

    let input = make_resume_input(config, &run.id, &db_path, None, false);
    let result = resume_workflow(&input).expect(
        "resume_workflow must succeed when worktree path is missing (fallback to repo root)",
    );
    assert!(
        result.all_succeeded,
        "empty resumed workflow should complete with all_succeeded=true"
    );
}

/// A run whose engine died stays `running`; `resume_run` lets a person resume it, and the engine
/// has to agree. One with a live engine is still refused.
#[test]
fn test_resume_takes_over_a_running_run_whose_engine_died() {
    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let (_tmp, db_path, run_id, config) =
        setup_standalone_run(WorkflowRunStatus::Running, Some(&snapshot));
    let conn = crate::db::open_database(&db_path).unwrap();
    let hold_until = |lease: &str| {
        conn.execute(
            "UPDATE workflow_runs SET owner_token = 'engine', lease_until = datetime('now', ?2) \
             WHERE id = ?1",
            [run_id.as_str(), lease],
        )
        .unwrap();
    };
    let input = make_resume_input(config, &run_id, &db_path, None, false);

    hold_until("+60 seconds");
    let err = resume_workflow(&input).unwrap_err();
    assert!(err.to_string().contains("already running"), "got: {err}");

    hold_until("-60 seconds");
    assert!(resume_workflow(&input).unwrap().all_succeeded);
}

#[test]
fn test_set_workflow_run_inputs_round_trip() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some("{}"),
    )
    .unwrap();

    // Initially inputs should be empty (no inputs set yet)
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert!(fetched.inputs.is_empty(), "Expected no inputs initially");

    // Write inputs and read back
    let mut inputs = HashMap::new();
    inputs.insert("key1".to_string(), "value1".to_string());
    inputs.insert("key2".to_string(), "value2".to_string());
    crate::workflow::set_workflow_run_inputs(&conn, &run.id, &inputs).unwrap();

    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.inputs.get("key1").map(String::as_str),
        Some("value1")
    );
    assert_eq!(
        fetched.inputs.get("key2").map(String::as_str),
        Some("value2")
    );
    assert_eq!(fetched.inputs.len(), 2);
}

#[test]
fn test_set_workflow_run_default_bot_name_round_trip() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some("{}"),
    )
    .unwrap();

    // Initially default_bot_name should be None
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert!(
        fetched.default_bot_name.is_none(),
        "Expected no default_bot_name initially"
    );

    // Write a bot name and read it back
    crate::workflow::set_workflow_run_default_bot_name(&conn, &run.id, "reviewer-bot").unwrap();

    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.default_bot_name.as_deref(),
        Some("reviewer-bot"),
        "default_bot_name should persist after set"
    );
}

#[test]
fn test_default_bot_name_persists_through_suspend_and_resume() {
    // Verify that default_bot_name written by set_workflow_run_default_bot_name is
    // correctly loaded back when resume_workflow reads the run from the DB — this
    // exercises the full store → retrieve invariant for multi-stage bot identity.
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some("{}"),
    )
    .unwrap();

    // Simulate what execute_workflow does when a default_bot_name is set
    crate::workflow::set_workflow_run_default_bot_name(&conn, &run.id, "deploy-bot").unwrap();

    // Simulate a suspend by marking the run as waiting
    crate::workflow::set_waiting_on(
        &conn,
        &run.id,
        &gate_wait(&run.id, "deploy-gate", GateKind::HumanApproval, None),
    )
    .unwrap();

    // Load the run as resume_workflow would — the bot name must survive the round-trip
    let restored = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        restored.default_bot_name.as_deref(),
        Some("deploy-bot"),
        "default_bot_name must survive a suspend/resume DB round-trip"
    );
    assert_eq!(restored.status, WorkflowRunStatus::Waiting);
}

#[test]
fn test_row_to_workflow_run_malformed_inputs_json_returns_empty() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some("{}"),
    )
    .unwrap();

    // Directly write invalid JSON into the inputs column to simulate corruption
    conn.execute(
        "UPDATE workflow_runs SET inputs = :inputs WHERE id = :id",
        rusqlite::named_params! { ":inputs": "not-valid-json", ":id": &run.id },
    )
    .unwrap();

    // Reading back should return an empty HashMap (not panic), matching the
    // unwrap_or_else + warn fallback in row_to_workflow_run.
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert!(
        fetched.inputs.is_empty(),
        "Expected empty inputs on malformed JSON, got: {:?}",
        fetched.inputs
    );
}

#[test]
fn test_restart_supersedes_all_steps() {
    let conn = setup_db();
    let run_id = setup_run_with_steps(&conn);

    // Verify initial state: 1 completed, 1 failed, 1 running
    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Completed);
    assert_eq!(steps[1].status, WorkflowStepStatus::Failed);
    assert_eq!(steps[2].status, WorkflowStepStatus::Running);

    // Restart supersedes completed steps and fails the interrupted one
    crate::workflow::supersede_steps_from_position(
        &conn,
        &run_id,
        0,
        crate::workflow::SUPERSEDED_ON_RESTART_MSG,
    )
    .unwrap();
    crate::workflow::mark_interrupted_steps_failed(&conn, &run_id).unwrap();

    let steps = crate::workflow::get_workflow_steps(&conn, &run_id).unwrap();
    assert_eq!(
        steps[0].status,
        WorkflowStepStatus::Skipped,
        "completed step should be superseded"
    );
    assert_eq!(steps[0].result_text.as_deref(), Some("result-a"));
    assert_eq!(steps[0].context_out.as_deref(), Some("ctx-a"));
    assert!(steps[0].markers_out.is_some(), "markers should be kept");
    assert_eq!(
        steps[1].status,
        WorkflowStepStatus::Failed,
        "failed step should be kept"
    );
    assert_eq!(
        steps[2].status,
        WorkflowStepStatus::Failed,
        "running step should be marked failed"
    );

    // skip set should be empty after restart
    let keys = crate::workflow::get_completed_step_keys(&conn, &run_id).unwrap();
    assert!(
        keys.is_empty(),
        "no completed steps should remain after restart"
    );
}

/// Exercises the full --from-step DB orchestration path:
/// - skip-set pruning (keys at/after pos removed)
/// - step_map filtered to only surviving skip keys
/// - DB update: completed steps at/after the target step become Skipped (superseded)
/// - steps before the target step remain Completed
#[test]
fn test_from_step_skip_set_and_step_map() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        None,
    )
    .unwrap();

    // Insert 3 completed steps at positions 0, 1, 2
    let s0 = crate::workflow::insert_step(&conn, &run.id, "step-a", "actor", false, 0, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &s0,
        WorkflowStepStatus::Completed,
        None,
        Some("result-a"),
        Some("ctx-a"),
        None,
        Some(0),
    )
    .unwrap();

    let s1 = crate::workflow::insert_step(&conn, &run.id, "step-b", "actor", false, 1, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &s1,
        WorkflowStepStatus::Completed,
        None,
        Some("result-b"),
        Some("ctx-b"),
        None,
        Some(0),
    )
    .unwrap();

    let s2 = crate::workflow::insert_step(&conn, &run.id, "step-c", "actor", false, 2, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &s2,
        WorkflowStepStatus::Completed,
        None,
        Some("result-c"),
        Some("ctx-c"),
        None,
        Some(0),
    )
    .unwrap();

    // Snapshot all_steps before any resets (mirrors resume_workflow: load once upfront)
    let all_steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();

    // Simulate the --from-step "step-b" (position 1) branch of resume_workflow
    let mut keys = completed_keys_from_steps(&all_steps);
    assert_eq!(
        keys.len(),
        3,
        "all three steps should be in completed keys initially"
    );

    let pos = all_steps
        .iter()
        .find(|s| s.step_name == "step-b")
        .unwrap()
        .position;
    assert_eq!(pos, 1);

    // Prune keys at/after the from-step position (mirrors resume_workflow)
    let to_remove: Vec<StepKey> = all_steps
        .iter()
        .filter(|s| s.position >= pos && s.status == WorkflowStepStatus::Completed)
        .map(|s| (s.step_name.clone(), s.iteration as u32))
        .collect();
    for key in to_remove {
        keys.remove(&key);
    }

    // Reset DB state for steps at/after pos, then reset any failed/running steps
    crate::workflow::supersede_steps_from_position(&conn, &run.id, pos, "superseded: test")
        .unwrap();
    crate::workflow::mark_interrupted_steps_failed(&conn, &run.id).unwrap();

    // skip_completed should contain only ("step-a", 0)
    assert_eq!(keys.len(), 1, "only step-a:0 should survive pruning");
    assert!(
        keys.contains(&("step-a".to_string(), 0)),
        "step-a:0 must be in skip set"
    );
    assert!(
        !keys.contains(&("step-b".to_string(), 0)),
        "step-b:0 must be pruned from skip set"
    );
    assert!(
        !keys.contains(&("step-c".to_string(), 0)),
        "step-c:0 must be pruned from skip set"
    );

    // DB state: step-a stays Completed, step-b and step-c are superseded (Skipped)
    let updated = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(
        updated[0].status,
        WorkflowStepStatus::Completed,
        "step-a (pos 0) must remain Completed"
    );
    assert_eq!(
        updated[1].status,
        WorkflowStepStatus::Skipped,
        "step-b (pos 1, the from-step) must be superseded"
    );
    assert_eq!(
        updated[2].status,
        WorkflowStepStatus::Skipped,
        "step-c (pos 2) must be superseded"
    );

    // step_map built from all_steps filtered by surviving skip keys
    // (mirrors resume_workflow)
    let step_map: HashMap<StepKey, WorkflowRunStep> = all_steps
        .into_iter()
        .filter(|s| s.status == WorkflowStepStatus::Completed)
        .map(|s| {
            let key = (s.step_name.clone(), s.iteration as u32);
            (key, s)
        })
        .filter(|(key, _)| keys.contains(key))
        .collect();

    assert!(
        step_map.contains_key(&("step-a".to_string(), 0)),
        "step_map must include step-a:0 (will be skipped on resume)"
    );
    assert!(
        !step_map.contains_key(&("step-b".to_string(), 0)),
        "step_map must not include step-b:0 (will be re-executed)"
    );
    assert!(
        !step_map.contains_key(&("step-c".to_string(), 0)),
        "step_map must not include step-c:0 (will be re-executed)"
    );
}

#[test]
/// A completed run is final in runkon 0.16+: `--restart` is refused like a plain resume, with
/// the message that points to a new run (#3982).
fn test_resume_refuses_restart_on_completed_run() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = make_resume_config();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some("{}"),
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        Some("done"),
        None,
    )
    .unwrap();

    // Without restart, completed run should be rejected
    let input = WorkflowResumeInput {
        usage_admission: Default::default(),
        config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    };
    assert!(resume_workflow(&input).is_err());

    // With restart, the completed run is refused too.
    let input = WorkflowResumeInput {
        usage_admission: Default::default(),
        config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: true,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    };
    let err = resume_workflow(&input).unwrap_err().to_string();
    assert!(err.contains("Cannot resume a completed"), "{err}");
    assert!(err.contains("Start a new run"), "{err}");
}

/// Validates that the min_success calculation in execute_parallel correctly
/// counts skipped-on-resume agents as successes for both the warning logic
/// and the synthetic step status.
///
/// This is a logic-level regression test: execute_parallel uses
/// `effective_successes = successes + skipped_count` and
/// `total_agents = children.len() + skipped_count`, and the synthetic step
/// status must use `effective_successes >= min_required` (not raw `successes`).
#[test]
fn test_parallel_min_success_with_skipped_resume_agents() {
    // Scenario: 3 agents in a parallel block, min_success = 3.
    // On resume, 2 agents were already completed (skipped), 1 new agent succeeds.
    let successes: u32 = 1; // newly succeeded
    let skipped_count: u32 = 2; // completed on previous run
    let children_len: u32 = 1; // only the non-skipped agent was spawned

    let effective_successes = successes + skipped_count; // 3
    let total_agents = children_len + skipped_count; // 3
    let min_required: u32 = 3; // all must succeed

    // The synthetic step should be Completed, not Failed
    let status = if effective_successes >= min_required {
        WorkflowStepStatus::Completed
    } else {
        WorkflowStepStatus::Failed
    };
    assert_eq!(
        status,
        WorkflowStepStatus::Completed,
        "skipped agents must count toward min_success"
    );

    // Verify the all_succeeded flag would NOT be set to false
    let all_succeeded = effective_successes >= min_required;
    assert!(
        all_succeeded,
        "effective_successes ({effective_successes}) should meet min_required ({min_required})"
    );

    // Verify default min_success (None → total_agents) also works
    let default_min = total_agents;
    assert!(
        effective_successes >= default_min,
        "default min_success should be met when all agents (including skipped) succeed"
    );

    // Edge case: one new agent fails, only skipped agents succeeded
    let successes_fail: u32 = 0;
    let effective_fail = successes_fail + skipped_count; // 2
    let status_fail = if effective_fail >= min_required {
        WorkflowStepStatus::Completed
    } else {
        WorkflowStepStatus::Failed
    };
    assert_eq!(
        status_fail,
        WorkflowStepStatus::Failed,
        "should fail when effective successes don't meet min_required"
    );
}

#[test]
fn test_resume_workflow_ephemeral_run_rejected() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = Config::default();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(None, "workflow", None).unwrap();
    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "ephemeral-wf",
        None,
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("step failed"),
        None,
    )
    .unwrap();

    let result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config: &config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    });
    assert!(result.is_err(), "ephemeral run resume should be rejected");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("ephemeral PR run"),
        "error should mention ephemeral PR run, got: {err}"
    );
}

#[test]
fn test_resume_workflow_repo_target() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = Config::default();

    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(None, "workflow", None).unwrap();
    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "test-wf",
        None,
        None,
        Some("r1"),
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
        None,
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("step failed"),
        None,
    )
    .unwrap();

    let resume_result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config: &config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    });
    assert!(
        resume_result.is_ok(),
        "resume of repo-targeted run should succeed: {:?}",
        resume_result.err()
    );
}

#[test]
fn test_resume_workflow_ticket_target() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = Config::default();

    insert_test_ticket(&conn, "tkt-1", "r1");

    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(None, "workflow", None).unwrap();
    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "test-wf",
        None,
        Some("tkt-1"),
        None,
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
        None,
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("step failed"),
        None,
    )
    .unwrap();

    let resume_result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config: &config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    });
    assert!(
        resume_result.is_ok(),
        "resume of ticket-targeted run should succeed: {:?}",
        resume_result.err()
    );
}

/// Regression test for #2186: orphaned `pending` step rows (status = 'pending',
/// started_at IS NULL) must be deleted before the skip set is built on resume.
///
/// These rows are created when `insert_step` succeeds but the executor crashes
/// before `started_at` is written.  They are harmless to execution (the resume
/// path re-inserts and re-runs the step), but they pollute step history.
#[test]
fn test_resume_deletes_orphaned_pending_steps() {
    let (_tmp, db_path) = make_standalone_db();
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = make_resume_config();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
    )
    .unwrap();

    // Insert a completed step — must survive the orphan-deletion pass.
    let s_completed =
        crate::workflow::insert_step(&conn, &run.id, "step-done", "actor", false, 0, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &s_completed,
        WorkflowStepStatus::Completed,
        None,
        Some("ok"),
        None,
        None,
        Some(0),
    )
    .unwrap();

    // Insert an orphaned pending step: status = 'pending', started_at = NULL.
    // `insert_step` inserts with status='pending' and no started_at, so this
    // is the real scenario from #2186.
    let _s_orphan =
        crate::workflow::insert_step(&conn, &run.id, "step-orphan", "actor", false, 1, 0).unwrap();

    // Confirm both rows are present before resume.
    let steps_before = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(
        steps_before.len(),
        2,
        "should have 2 step rows before resume"
    );

    // Mark the run as failed so resume is accepted.
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("crash"),
        None,
    )
    .unwrap();

    // resume_workflow calls delete_orphaned_pending_steps before building the
    // skip set, so the orphaned row must be gone by the time execution starts.
    let result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path.clone()),
        shutdown: None,
    });
    assert!(
        result.is_ok(),
        "resume_workflow must succeed; got: {:?}",
        result.err()
    );

    // Only the completed step should remain — the orphaned pending row is gone.
    let steps_after = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(
        steps_after.len(),
        1,
        "orphaned pending step must be deleted during resume"
    );
    assert_eq!(
        steps_after[0].step_name, "step-done",
        "the surviving step must be the completed one"
    );
    assert_eq!(
        steps_after[0].status,
        WorkflowStepStatus::Completed,
        "surviving step status must be Completed"
    );
}

/// Integration test: `resume_workflow()` must route through `FlowEngine::resume()`
/// which re-queries the DB post-reset to build its skip set. A pre-completed step
/// must survive the resume cycle unchanged (not reset by the FlowEngine path).
#[test]
fn test_resume_workflow_skips_completed_steps_via_flow_engine() {
    let (_tmp, db_path) = make_standalone_db();

    // Use a file-based connection so both the pre-flight phase (resume_workflow's
    // conn) and the FlowEngine execution phase share the same on-disk DB.
    let conn = crate::db::open_database(&db_path).unwrap();
    let config = Config::default();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();

    let snapshot = serde_json::to_string(&make_empty_workflow()).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test-wf",
        Some("w1"),
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
    )
    .unwrap();

    // Pre-insert a completed step to simulate a partial run.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "step-alpha", "actor", false, 0, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &step_id,
        WorkflowStepStatus::Completed,
        None,
        Some("prior result"),
        Some("prior context"),
        Some(r#"["marker"]"#),
        Some(0),
    )
    .unwrap();

    // Mark the run as failed so resume_workflow accepts it.
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("step-b failed"),
        None,
    )
    .unwrap();

    // Pass the temp DB path so FlowEngine opens the same on-disk DB.
    let result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config: &config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path),
        shutdown: None,
    })
    .expect("resume_workflow must succeed for a failed run with a pre-completed step");

    assert!(
        result.all_succeeded,
        "resumed empty workflow should complete with all_succeeded=true"
    );

    // The pre-completed step must still be Completed — FlowEngine::resume() reads
    // DB post-reset and must not disturb already-completed steps.
    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        step.status,
        WorkflowStepStatus::Completed,
        "completed step must not be reset during resume"
    );
}

/// runkon matches resumed steps by occurrence within an iteration, so a resume
/// between two same-named steps must run the second one instead of skipping it.
#[test]
fn test_resume_runs_second_occurrence_of_repeated_step_name() {
    use std::os::unix::fs::PermissionsExt;

    let (_tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let script = ws.path().join("noop.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let conn = crate::db::open_database(&db_path).unwrap();
    crate::test_helpers::insert_test_worktree(
        &conn,
        "w-repeat",
        "r1",
        "feat-repeat",
        ws.path().to_str().unwrap(),
    );
    let config = Config::default();
    let agent_mgr = AgentManager::new(&conn);
    let parent = agent_mgr
        .create_run(Some("w-repeat"), "workflow", None)
        .unwrap();

    let run_path = script.to_str().unwrap();
    let def = runkon_flow::dsl::parse_workflow_str(
        &format!(
            r#"workflow repeat-wf {{
                meta {{ trigger = "manual" targets = ["worktree"] }}
                script a {{ run = "{run_path}" }}
                script b {{ run = "{run_path}" }}
                script a {{ run = "{run_path}" }}
            }}"#
        ),
        "<test>",
    )
    .expect("repeat workflow should parse");
    let snapshot = serde_json::to_string(&def).unwrap();
    let run = crate::workflow::create_workflow_run(
        &conn,
        "repeat-wf",
        Some("w-repeat"),
        &parent.id,
        false,
        "manual",
        Some(&snapshot),
    )
    .unwrap();

    // The run was interrupted after the first `a` and `b`.
    let mut first_a_id = String::new();
    for (position, name) in [(0, "a"), (1, "b")] {
        let step_id =
            crate::workflow::insert_step(&conn, &run.id, name, "script", false, position, 0)
                .unwrap();
        crate::workflow::update_step_status(
            &conn,
            &step_id,
            WorkflowStepStatus::Completed,
            None,
            Some("prior result"),
            None,
            None,
            Some(0),
        )
        .unwrap();
        if position == 0 {
            first_a_id = step_id;
        }
    }
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        Some("interrupted"),
        None,
    )
    .unwrap();

    let result = resume_workflow(&WorkflowResumeInput {
        usage_admission: Default::default(),
        config: &config,
        workflow_run_id: &run.id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: None,
        event_sinks: vec![],
        db_path: Some(db_path),
        shutdown: None,
    })
    .expect("resume_workflow must succeed for a run interrupted between repeated steps");
    assert!(result.all_succeeded, "resumed run should succeed");

    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    let a_steps: Vec<_> = steps.iter().filter(|s| s.step_name == "a").collect();
    assert_eq!(
        a_steps.len(),
        2,
        "second occurrence of `a` must run, got steps: {:?}",
        steps
            .iter()
            .map(|s| (&s.step_name, s.position, &s.status))
            .collect::<Vec<_>>()
    );
    assert_eq!(a_steps[0].id, first_a_id, "first `a` row must be untouched");
    assert_eq!(a_steps[1].position, 2);
    assert_eq!(a_steps[1].status, WorkflowStepStatus::Completed);
}

/// A child run's pause by `by`, as its `blocked_on` holds it and runkon's recompute copies it onto
/// the parent.
fn paused_in(run_id: &str, by: &str) -> String {
    serde_json::to_string(&crate::workflow::WaitingOn::Paused {
        run_id: run_id.into(),
        by: by.into(),
        reason: None,
        step: "fix".into(),
        since: "2026-12-26T12:31:26+00:00".into(),
    })
    .unwrap()
}

/// `(status, blocked_on)` of the run `id`.
fn status_and_wait(conn: &Connection, id: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT status, blocked_on FROM workflow_runs WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// #4501: a parent resumed from the step that calls a child paused by the queue's cost cap. The
/// old child stays `waiting` on the pause, and at the fresh child's first status write runkon's
/// ancestor recompute shows that pause on the parent again, while the fresh child runs. Once
/// [`crate::workflow::end_replaced_children`] ended the old child, the parent shows no pause.
#[test]
fn a_replaced_child_no_longer_shows_its_pause_on_the_parent() {
    use runkon_flow::traits::persistence::prelude::*;
    use std::sync::Mutex;

    const CAP: &str = crate::queue::watch::cost_cap::COST_CAP_BY;
    let conn = crate::test_helpers::create_test_conn_fk_off();
    for (id, name, status) in [
        ("root", "ticket-to-pr", "waiting"),
        ("old", "iterate-pr", "waiting"),
        ("fresh1", "iterate-pr", "pending"),
        ("fresh2", "iterate-pr", "pending"),
    ] {
        crate::test_helpers::insert_test_wf_run(&conn, id, name, status, None);
    }
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'old'",
        [],
    )
    .unwrap();
    let paused = paused_in("old", CAP);
    conn.execute(
        "UPDATE workflow_runs SET blocked_on = ?1 WHERE id IN ('root', 'old')",
        [&paused],
    )
    .unwrap();
    crate::test_helpers::insert_test_wf_step(
        &conn,
        "old-fix",
        "old",
        "fix",
        "actor",
        "waiting",
        0,
        "2026-12-26T12:30:00Z",
        None,
        None,
    );
    let shared = Arc::new(Mutex::new(conn));
    let store =
        crate::workflow::persistence_sqlite::SqliteWorkflowPersistence::from_shared_connection(
            Arc::clone(&shared),
        );
    let now = chrono::Utc::now();
    // As the engine does on the resume: the parent runs, then starts a fresh child.
    let resume_with = |fresh: &str| {
        let _ = store
            .update_run_status("root", WorkflowRunStatus::Running, None, None, now)
            .unwrap();
        shared
            .lock()
            .unwrap()
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = ?1",
                [fresh],
            )
            .unwrap();
        let _ = store
            .update_run_status(fresh, WorkflowRunStatus::Running, None, None, now)
            .unwrap();
    };

    // Without the old child ended, the parent shows its pause again: the bug.
    resume_with("fresh1");
    let (status, shown) = status_and_wait(&shared.lock().unwrap(), "root");
    assert_eq!(status, "waiting");
    let shown = shown.expect("the parent shows a wait");
    assert!(shown.contains(CAP) && shown.contains("\"old\""), "{shown}");

    let reason = crate::workflow::replaced_on_resume_msg(Some("workflow:iterate-pr"));
    let ended = crate::workflow::end_replaced_children(
        &shared.lock().unwrap(),
        "root",
        &|name| name == "iterate-pr",
        &reason,
    )
    .unwrap();
    assert_eq!(ended, 1, "only the waiting child of the replaced workflow");
    resume_with("fresh2");

    let conn = shared.lock().unwrap();
    assert_eq!(
        status_and_wait(&conn, "root"),
        ("running".to_string(), None),
        "the parent shows what it does now"
    );
    assert_eq!(
        status_and_wait(&conn, "old"),
        ("cancelled".to_string(), None)
    );
    let (error, ended_at): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT error, ended_at FROM workflow_runs WHERE id = 'old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(error.as_deref(), Some(reason.as_str()));
    assert!(ended_at.is_some());
    let step: String = conn
        .query_row(
            "SELECT status FROM workflow_run_steps WHERE id = 'old-fix'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(step, "failed");
    // The fresh child that already runs isn't touched.
    assert_eq!(status_and_wait(&conn, "fresh1").0, "running");
}

// ---------------------------------------------------------------------------
// End-to-end: resuming a parent whose `call workflow` child failed (#3211).
// runkon 0.8.2 gives an exhausted loop a fresh budget on resume (runkon#133),
// so the existing child is resumed rather than replaced.
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod child_resume {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const EMIT_ERRORS: &str = "echo '<<<FLOW_OUTPUT>>>'\n\
         echo '{\"markers\": [\"has_errors\"], \"context\": \"broken\"}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n";
    const EMIT_CLEAN: &str = "echo '<<<FLOW_OUTPUT>>>'\n\
         echo '{\"markers\": [], \"context\": \"clean\"}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n";

    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    struct Fixture {
        _tmp: TestDb,
        db_path: std::path::PathBuf,
        ws: tempfile::TempDir,
        parent_def: runkon_flow::dsl::WorkflowDef,
    }

    /// Build a workspace with a `loop-child` workflow and a parent that calls it
    /// and then runs an `after` script. Callers write `check.sh` and the child
    /// `.wf` (see `write_child_wf`); `<ws>/broken` marks the cause still present.
    fn fixture() -> Fixture {
        let (tmp, db_path) = make_standalone_db();
        let ws = tempfile::tempdir().unwrap();
        let ws_str = ws.path().to_str().unwrap().to_string();
        // Make the registered repo and worktree point at the workspace so the
        // run is resumable and the child `.wf` is found on resume.
        let conn = crate::db::open_database(&db_path).unwrap();
        conn.execute("UPDATE repos SET local_path = ?1", [&ws_str])
            .unwrap();
        conn.execute("UPDATE worktrees SET path = ?1", [&ws_str])
            .unwrap();
        drop(conn);

        write_script(
            ws.path(),
            "after.sh",
            &format!("touch {ws_str}/after-ran\n"),
        );
        std::fs::write(ws.path().join("broken"), "").unwrap();

        std::fs::create_dir_all(ws.path().join(".conductor/workflows")).unwrap();

        let parent_def = runkon_flow::dsl::parse_workflow_str(
            &format!(
                r#"workflow parent-wf {{
                    meta {{ trigger = "manual" targets = ["worktree"] }}
                    call workflow loop-child
                    script after {{ run = "{ws_str}/after.sh" }}
                }}"#
            ),
            "<test>",
        )
        .expect("parent workflow should parse");

        Fixture {
            _tmp: tmp,
            db_path,
            ws,
            parent_def,
        }
    }

    /// Write `loop-child.wf` with the given body.
    fn write_child_wf(dir: &std::path::Path, body: &str) {
        std::fs::write(
            dir.join(".conductor/workflows/loop-child.wf"),
            format!(
                "workflow loop-child {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
            ),
        )
        .unwrap();
    }

    fn run_parent(f: &Fixture) -> crate::workflow::WorkflowResult {
        let ws_str = f.ws.path().to_str().unwrap().to_string();
        let params = crate::workflow::types::WorkflowExecStandalone {
            usage_admission: Default::default(),
            worktree_id: Some("w1".to_string()),
            repo_id: Some("r1".to_string()),
            db_path: Some(f.db_path.clone()),
            ..WorkflowExecStandalone::new(
                Config::default(),
                f.parent_def.clone(),
                ws_str.clone(),
                ws_str,
                crate::workflow::WorkflowExecConfig {
                    poll_interval: std::time::Duration::from_millis(50),
                    ..Default::default()
                },
            )
        };
        crate::workflow::execute_workflow_standalone(&params).expect("parent run should start")
    }

    fn parent_run_id(conn: &Connection) -> String {
        conn.query_row(
            "SELECT id FROM workflow_runs WHERE parent_workflow_run_id IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// `(id, status, error)` of every `loop-child` run, oldest first.
    fn child_runs(conn: &Connection) -> Vec<(String, String, Option<String>)> {
        let mut stmt = conn
            .prepare(
                "SELECT id, status, error FROM workflow_runs \
                 WHERE workflow_name = 'loop-child' ORDER BY started_at, id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    const LOOP_CHILD: &str = "  do {\n    max_iterations = 2\n    on_max_iter = fail\n    script check { run = \"CHECK\" }\n  } while check.has_errors";

    fn loop_fixture() -> Fixture {
        // check.sh emits `has_errors` while `broken` exists, nothing afterwards.
        let f = fixture();
        let ws = f.ws.path().to_str().unwrap().to_string();
        write_script(
            f.ws.path(),
            "check.sh",
            &format!("if [ -e {ws}/broken ]; then\n{EMIT_ERRORS}else\n{EMIT_CLEAN}fi\n"),
        );
        write_child_wf(
            f.ws.path(),
            &LOOP_CHILD.replace("CHECK", &format!("{ws}/check.sh")),
        );
        f
    }

    fn step_fail_fixture() -> Fixture {
        let f = fixture();
        let ws = f.ws.path().to_str().unwrap().to_string();
        write_script(
            f.ws.path(),
            "check.sh",
            &format!("if [ -e {ws}/broken ]; then exit 1; fi\n{EMIT_CLEAN}"),
        );
        write_child_wf(
            f.ws.path(),
            &format!("  script check {{ run = \"{ws}/check.sh\" }}"),
        );
        f
    }

    fn fail_then_fix_and_resume(
        f: &Fixture,
        from_step: Option<&str>,
        restart: bool,
    ) -> (Connection, crate::workflow::WorkflowResult) {
        let first = run_parent(f);
        assert!(!first.all_succeeded, "first run must fail");
        let conn = crate::db::open_database(&f.db_path).unwrap();
        assert_eq!(child_runs(&conn).len(), 1);
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();

        let config = make_resume_config();
        let parent_id = parent_run_id(&conn);
        let input = make_resume_input(config, &parent_id, &f.db_path, from_step, restart);
        let result = resume_workflow(&input).expect("resume should run");
        (conn, result)
    }

    #[test]
    fn resume_after_child_loop_exhausted_resumes_child() {
        let f = loop_fixture();
        let (conn, result) = fail_then_fix_and_resume(&f, None, false);

        let children = child_runs(&conn);
        assert!(result.all_succeeded, "resumed parent should succeed");
        assert_eq!(
            children.len(),
            1,
            "the exhausted child run must be resumed, not replaced"
        );
        assert_eq!(children[0].1, "completed");
        assert!(f.ws.path().join("after-ran").exists());
    }

    #[test]
    fn resume_from_workflow_step_starts_fresh_child() {
        let f = step_fail_fixture();
        let (conn, result) = fail_then_fix_and_resume(&f, Some("workflow:loop-child"), false);

        let children = child_runs(&conn);
        assert!(result.all_succeeded, "resumed parent should succeed");
        assert_eq!(children.len(), 2, "from_step must start a new child run");
        assert_eq!(children[0].1, "failed");
        assert_eq!(children[1].1, "completed");
        assert!(f.ws.path().join("after-ran").exists());
    }

    #[test]
    fn resume_after_child_step_failure_reuses_child_run() {
        let f = step_fail_fixture();
        let (conn, result) = fail_then_fix_and_resume(&f, None, false);

        let children = child_runs(&conn);
        assert!(result.all_succeeded, "resumed parent should succeed");
        assert_eq!(children.len(), 1, "the failed child run must be resumed");
        assert_eq!(children[0].1, "completed");
        assert!(f.ws.path().join("after-ran").exists());
    }

    /// The gap is recorded once: conductor reopens the run, and the engine finds it running (#4286).
    #[test]
    fn a_resume_after_a_failure_records_the_gap_and_leaves_it_out_of_the_working_time() {
        let f = step_fail_fixture();
        assert!(!run_parent(&f).all_succeeded, "first run must fail");
        let conn = crate::db::open_database(&f.db_path).unwrap();
        // Both runs failed an hour ago, after a minute. The real clock, because the engine
        // resumes and ends the runs at the real clock, which the test can't set. The working
        // time leaves the gap out, so a step of the clock moves both ends of it alike.
        let ago = |minutes| (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        let ended_at = ago(60);
        conn.execute(
            "UPDATE workflow_runs SET started_at = ?1, ended_at = ?2",
            [&ago(61), &ended_at],
        )
        .unwrap();
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();

        let config = make_resume_config();
        let parent_id = parent_run_id(&conn);
        let input = make_resume_input(config, &parent_id, &f.db_path, None, false);
        assert!(resume_workflow(&input).unwrap().all_succeeded);

        for run_id in [&parent_id, &child_runs(&conn)[0].0] {
            let waits: Vec<(String, String, String, bool)> = crate::db::query_collect(
                &conn,
                "SELECT kind, detail, started_at, ended_at IS NOT NULL \
                 FROM workflow_run_waits WHERE run_id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
            let gap = (
                "stopped".to_string(),
                "failed".to_string(),
                ended_at.clone(),
                true,
            );
            assert_eq!(waits, [gap]);
            let run = crate::workflow::get_workflow_run(&conn, run_id)
                .unwrap()
                .unwrap();
            let active = run.figures.active_duration_ms.expect("the run has ended");
            let minute = 60_000;
            assert!((minute..30 * minute).contains(&active), "{active} ms");
        }
    }

    #[test]
    fn restart_starts_fresh_child() {
        let f = step_fail_fixture();
        let (conn, result) = fail_then_fix_and_resume(&f, None, true);

        let children = child_runs(&conn);
        assert!(result.all_succeeded, "restarted parent should succeed");
        assert_eq!(children.len(), 2, "restart must start a new child run");
        assert_eq!(children[1].1, "completed");
        assert!(f.ws.path().join("after-ran").exists());
    }

    /// After the failed first run, make it a run paused by `by` inside its child, before the
    /// child's step `check`, and fix the cause: the child waits paused, the root shows that wait as
    /// runkon's recompute does, and the root's `workflow:loop-child` step waits on the child.
    /// Returns the root and the child.
    fn paused_in_child(f: &Fixture, by: &str) -> (Connection, String, String) {
        assert!(!run_parent(f).all_succeeded, "first run must fail");
        let conn = crate::db::open_database(&f.db_path).unwrap();
        let root = parent_run_id(&conn);
        let child = child_runs(&conn)[0].0.clone();
        let paused = serde_json::to_string(&crate::workflow::WaitingOn::Paused {
            run_id: child.clone(),
            by: by.into(),
            reason: None,
            step: "check".into(),
            since: chrono::Utc::now().to_rfc3339(),
        })
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'waiting', blocked_on = ?1, ended_at = NULL, \
             error = NULL, result_summary = NULL, owner_token = NULL, lease_until = NULL \
             WHERE id IN (?2, ?3)",
            rusqlite::params![paused, root, child],
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'waiting', step_error = NULL, \
             ended_at = NULL WHERE workflow_run_id = ?1 AND step_name = 'workflow:loop-child'",
            [&root],
        )
        .unwrap();
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        (conn, root, child)
    }

    /// `(status, blocked_on)` of the run `id`.
    fn state_of(conn: &Connection, id: &str) -> (String, Option<String>) {
        conn.query_row(
            "SELECT status, blocked_on FROM workflow_runs WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn resume(f: &Fixture, root: &str, from_step: Option<&str>) -> crate::workflow::WorkflowResult {
        let input = make_resume_input(make_resume_config(), root, &f.db_path, from_step, false);
        resume_workflow(&input).expect("resume should run")
    }

    /// The queue's retry of an item parked at the cost cap (#4501): the root resumes from the
    /// step that calls the paused child. The old child ends, so nothing shows its pause.
    #[test]
    fn a_resume_from_the_child_step_ends_the_child_the_cap_paused() {
        let f = step_fail_fixture();
        let (conn, root, old) = paused_in_child(&f, crate::queue::watch::cost_cap::COST_CAP_BY);

        let result = resume(&f, &root, Some("workflow:loop-child"));
        assert!(result.all_succeeded, "resumed parent should succeed");
        let children = child_runs(&conn);
        assert_eq!(children.len(), 2, "a fresh child run");
        assert_eq!(children[0].0, old);
        assert_eq!(state_of(&conn, &old), ("cancelled".to_string(), None));
        let error = children[0].2.clone().unwrap_or_default();
        assert!(error.contains("replaced"), "{error}");
        assert_eq!(children[1].1, "completed");
        assert_eq!(state_of(&conn, &root), ("completed".to_string(), None));
        assert!(f.ws.path().join("after-ran").exists());
    }

    /// A run a person paused inside its child, resumed as `workflow resume` does: the paused
    /// child is resumed in place, and neither run shows the old pause.
    #[test]
    fn a_plain_resume_after_a_persons_pause_resumes_the_child_and_shows_no_pause() {
        let f = step_fail_fixture();
        let (conn, root, child) = paused_in_child(&f, "devin");

        let result = resume(&f, &root, None);
        assert!(result.all_succeeded, "resumed parent should succeed");
        let children = child_runs(&conn);
        assert_eq!(
            children.len(),
            1,
            "the paused child is resumed, not replaced"
        );
        assert_eq!(state_of(&conn, &child), ("completed".to_string(), None));
        assert_eq!(state_of(&conn, &root), ("completed".to_string(), None));
    }

    /// The same, resumed with `--from-step` on the child's step: the old child ends.
    #[test]
    fn a_from_step_resume_after_a_persons_pause_ends_the_paused_child() {
        let f = step_fail_fixture();
        let (conn, root, old) = paused_in_child(&f, "devin");

        let result = resume(&f, &root, Some("workflow:loop-child"));
        assert!(result.all_succeeded, "resumed parent should succeed");
        let children = child_runs(&conn);
        assert_eq!(children.len(), 2, "a fresh child run");
        assert_eq!(state_of(&conn, &old), ("cancelled".to_string(), None));
        assert_eq!(children[1].1, "completed");
        assert_eq!(state_of(&conn, &root), ("completed".to_string(), None));
    }

    #[test]
    fn resume_from_unknown_step_errors_without_new_child() {
        let f = step_fail_fixture();
        let first = run_parent(&f);
        assert!(!first.all_succeeded);
        let conn = crate::db::open_database(&f.db_path).unwrap();
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        let config = make_resume_config();
        let parent_id = parent_run_id(&conn);
        let input = make_resume_input(config, &parent_id, &f.db_path, Some("nope"), false);
        assert!(resume_workflow(&input).is_err());
        assert_eq!(child_runs(&conn).len(), 1);
    }
}

/// A resumed run that completes leaves no `pending` or `running` step rows, and
/// the failed attempt stays readable beside the re-run (#3360).
#[cfg(unix)]
mod stale_rows {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fx {
        _tmp: TestDb,
        db_path: std::path::PathBuf,
        ws: tempfile::TempDir,
        def: runkon_flow::dsl::WorkflowDef,
    }

    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Workflow `a`, `b`, `c`. `b` fails while `<ws>/broken` exists and `c`
    /// fails while `<ws>/broken-c` exists. `a` appends a line to `<ws>/a-runs`
    /// each time it executes.
    fn fixture() -> Fx {
        let (tmp, db_path) = make_standalone_db();
        let ws = tempfile::tempdir().unwrap();
        let w = ws.path().to_str().unwrap().to_string();
        let conn = crate::db::open_database(&db_path).unwrap();
        conn.execute("UPDATE repos SET local_path = ?1", [&w])
            .unwrap();
        conn.execute("UPDATE worktrees SET path = ?1", [&w])
            .unwrap();
        drop(conn);

        let emit = |ctx: &str| {
            format!(
                "echo '<<<FLOW_OUTPUT>>>'\necho '{{\"markers\": [], \"context\": \"{ctx}\"}}'\necho '<<<END_FLOW_OUTPUT>>>'\n"
            )
        };
        let a = write_script(
            ws.path(),
            "a.sh",
            &format!("echo x >> {w}/a-runs\n{}", emit("ctx-a")),
        );
        let b = write_script(
            ws.path(),
            "b.sh",
            &format!(
                "if [ -e {w}/broken ]; then echo 'b exploded' >&2; exit 1; fi\n{}",
                emit("ctx-b")
            ),
        );
        let c = write_script(
            ws.path(),
            "c.sh",
            &format!(
                "if [ -e {w}/broken-c ]; then echo 'c exploded' >&2; exit 1; fi\n{}",
                emit("ctx-c")
            ),
        );
        std::fs::write(ws.path().join("broken"), "").unwrap();

        let def = runkon_flow::dsl::parse_workflow_str(
            &format!(
                r#"workflow stale-wf {{
                    meta {{ trigger = "manual" targets = ["worktree"] }}
                    inputs {{ x default = "v" }}
                    script a {{ run = "{a}" }}
                    script b {{ run = "{b}" }}
                    script c {{ run = "{c}" }}
                }}"#
            ),
            "<test>",
        )
        .expect("workflow should parse");
        Fx {
            _tmp: tmp,
            db_path,
            ws,
            def,
        }
    }

    fn run_first(f: &Fx) -> (Connection, String) {
        let w = f.ws.path().to_str().unwrap().to_string();
        let params = crate::workflow::types::WorkflowExecStandalone {
            usage_admission: Default::default(),
            worktree_id: Some("w1".to_string()),
            repo_id: Some("r1".to_string()),
            db_path: Some(f.db_path.clone()),
            ..WorkflowExecStandalone::new(
                Config::default(),
                f.def.clone(),
                w.clone(),
                w,
                crate::workflow::WorkflowExecConfig {
                    poll_interval: std::time::Duration::from_millis(50),
                    ..Default::default()
                },
            )
        };
        let first = crate::workflow::execute_workflow_standalone(&params).expect("run starts");
        assert!(!first.all_succeeded, "first run must fail at b");
        let conn = crate::db::open_database(&f.db_path).unwrap();
        let run_id: String = conn
            .query_row("SELECT id FROM workflow_runs", [], |r| r.get(0))
            .unwrap();
        (conn, run_id)
    }

    fn resume(f: &Fx, run_id: &str, from_step: Option<&str>, restart: bool) -> bool {
        let config = make_resume_config();
        let input = make_resume_input(config, run_id, &f.db_path, from_step, restart);
        resume_workflow(&input)
            .expect("resume should run")
            .all_succeeded
    }

    fn rows(conn: &Connection, run_id: &str) -> Vec<WorkflowRunStep> {
        crate::workflow::get_workflow_steps(conn, run_id).unwrap()
    }

    fn named<'a>(rows: &'a [WorkflowRunStep], name: &str) -> Vec<&'a WorkflowRunStep> {
        rows.iter().filter(|s| s.step_name == name).collect()
    }

    fn assert_none_unfinished(rows: &[WorkflowRunStep]) {
        for s in rows {
            assert!(
                !matches!(
                    s.status,
                    WorkflowStepStatus::Pending | WorkflowStepStatus::Running
                ),
                "step '{}' is {:?} on a finished run",
                s.step_name,
                s.status
            );
        }
    }

    fn a_runs(f: &Fx) -> usize {
        std::fs::read_to_string(f.ws.path().join("a-runs"))
            .unwrap()
            .lines()
            .count()
    }

    /// The gate a dead engine waited at must not be shown or answered once the run runs its
    /// earlier steps again (#3855). A plain resume goes on at that gate.
    #[test]
    fn a_restart_closes_the_gate_the_dead_engine_waited_at() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration, gate_type) \
             VALUES ('old-gate', ?1, 'ask', 'gate', 'waiting', 9, '2026-01-01T00:00:00Z', 0, \
             'human_review')",
            [&run_id],
        )
        .unwrap();
        resume(&f, &run_id, None, true);

        assert!(crate::workflow::find_waiting_gate(&conn, &run_id)
            .unwrap()
            .is_none());
        let rows = rows(&conn, &run_id);
        let gate = rows.iter().find(|s| s.id == "old-gate").unwrap();
        assert_eq!(gate.status, WorkflowStepStatus::Skipped);
        assert!(gate.step_error.as_deref().unwrap().contains("superseded"));
    }

    #[test]
    fn start_path_fills_a_defaulted_input_and_stores_it() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        let run = crate::workflow::get_workflow_run(&conn, &run_id)
            .unwrap()
            .unwrap();
        assert_eq!(run.inputs.get("x").map(String::as_str), Some("v"));
    }

    #[test]
    fn resume_restores_a_defaulted_input_missing_from_the_stored_run() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        crate::workflow::set_workflow_run_inputs(&conn, &run_id, &Default::default()).unwrap();
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        assert!(resume(&f, &run_id, None, false));
        let run = crate::workflow::get_workflow_run(&conn, &run_id)
            .unwrap()
            .unwrap();
        assert_eq!(run.inputs.get("x").map(String::as_str), Some("v"));
    }

    #[test]
    fn plain_resume_keeps_failed_attempt() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        assert!(resume(&f, &run_id, None, false));

        let all = rows(&conn, &run_id);
        assert_none_unfinished(&all);
        let a = named(&all, "a");
        assert_eq!(a.len(), 1, "a must not be re-run");
        assert_eq!(a[0].status, WorkflowStepStatus::Completed);
        let b = named(&all, "b");
        assert_eq!(b.len(), 2, "failed attempt + re-run");
        assert_eq!(b[0].status, WorkflowStepStatus::Failed);
        assert!(b[0].step_error.as_deref().is_some_and(|e| !e.is_empty()));
        assert_eq!(b[1].status, WorkflowStepStatus::Completed);
        assert_eq!(named(&all, "c")[0].status, WorkflowStepStatus::Completed);
    }

    #[test]
    fn from_step_resume_supersedes_completed_and_keeps_failure() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        let before = rows(&conn, &run_id);
        let old_a = named(&before, "a")[0].clone();
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        assert!(resume(&f, &run_id, Some("a"), false));

        let all = rows(&conn, &run_id);
        assert_none_unfinished(&all);
        let a = named(&all, "a");
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].status, WorkflowStepStatus::Skipped);
        assert_eq!(
            a[0].step_error.as_deref(),
            Some(crate::workflow::superseded_from_step_msg("a").as_str())
        );
        assert_eq!(a[0].result_text, old_a.result_text);
        assert_eq!(a[0].context_out, old_a.context_out);
        assert_eq!(a[1].status, WorkflowStepStatus::Completed);
        let b = named(&all, "b");
        assert_eq!(b[0].status, WorkflowStepStatus::Failed);
        assert!(b[0].step_error.as_deref().is_some_and(|e| !e.is_empty()));
        assert_eq!(b[1].status, WorkflowStepStatus::Completed);
        assert_eq!(a_runs(&f), 2);
    }

    #[test]
    fn restart_supersedes_every_completed_row() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        assert!(resume(&f, &run_id, None, true));

        let all = rows(&conn, &run_id);
        assert_none_unfinished(&all);
        let a = named(&all, "a");
        assert_eq!(a[0].status, WorkflowStepStatus::Skipped);
        assert_eq!(
            a[0].step_error.as_deref(),
            Some(crate::workflow::SUPERSEDED_ON_RESTART_MSG)
        );
        assert_eq!(a[1].status, WorkflowStepStatus::Completed);
        assert_eq!(named(&all, "b")[0].status, WorkflowStepStatus::Failed);
        assert_eq!(a_runs(&f), 2);
    }

    #[test]
    fn second_resume_does_not_rerun_completed_occurrences() {
        let f = fixture();
        let (conn, run_id) = run_first(&f);
        std::fs::remove_file(f.ws.path().join("broken")).unwrap();
        std::fs::write(f.ws.path().join("broken-c"), "").unwrap();
        assert!(!resume(&f, &run_id, Some("a"), false), "c must fail");
        assert_eq!(a_runs(&f), 2);

        std::fs::remove_file(f.ws.path().join("broken-c")).unwrap();
        assert!(resume(&f, &run_id, None, false));

        let all = rows(&conn, &run_id);
        assert_none_unfinished(&all);
        assert_eq!(a_runs(&f), 2, "a must not run a third time");
        assert_eq!(named(&all, "a").len(), 2);
        assert_eq!(named(&all, "b").len(), 2);
        let c = named(&all, "c");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].status, WorkflowStepStatus::Failed);
        assert_eq!(c[1].status, WorkflowStepStatus::Completed);
    }
}
