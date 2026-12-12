use crate::agent::AgentManager;
use crate::db::sql_placeholders;
use crate::workflow::types::{ConductorWorkflowRun, TimeGranularity};
use crate::workflow::GateType;
use crate::workflow::{WorkflowRunStatus, WorkflowStepStatus};

fn setup_db() -> rusqlite::Connection {
    let conn = crate::test_helpers::setup_db();
    // Add a second repo and worktrees for cross-repo filtering tests
    conn.execute(
        "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
         VALUES ('r2', 'other-repo', '/tmp/repo2', 'https://github.com/test/repo2.git', '/tmp/ws2', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w2', 'r1', 'fix-bug', 'fix/bug', '/tmp/ws/fix-bug', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES ('w3', 'r2', 'other-feat', 'feat/other', '/tmp/ws2/other-feat', 'active', '2024-01-01T00:00:00Z')",
        [],
    ).unwrap();
    conn
}

fn make_parent_id(conn: &rusqlite::Connection, wt_id: &str) -> String {
    AgentManager::new(conn)
        .create_run(Some(wt_id), "workflow", None)
        .unwrap()
        .id
}

// Helper to create a run linked to a worktree (worktree_id set, repo_id null — simulates
// the common case where runs are launched from a worktree context).
fn create_worktree_run(conn: &rusqlite::Connection, wt_id: &str) -> ConductorWorkflowRun {
    let parent_id = make_parent_id(conn, wt_id);
    crate::workflow::create_workflow_run(conn, "wf", Some(wt_id), &parent_id, false, "manual", None)
        .unwrap()
}

// Helper to set a step's status without touching optional fields.
fn set_step_status(conn: &rusqlite::Connection, step_id: &str, status: WorkflowStepStatus) {
    crate::workflow::update_step_status(conn, step_id, status, None, None, None, None, None)
        .unwrap();
}

// Helper to create a run linked directly to a repo (repo_id set, worktree_id null).
fn create_repo_run(conn: &rusqlite::Connection, repo_id: &str) -> ConductorWorkflowRun {
    // Need a valid parent agent run; use w1 as the worktree for the agent run.
    let parent_id = make_parent_id(conn, "w1");
    crate::workflow::create_workflow_run_with_targets(
        conn,
        "wf",
        None,
        None,
        Some(repo_id),
        &parent_id,
        false,
        "manual",
        None,
        None,
        None,
    )
    .unwrap()
}

#[test]
fn test_list_workflow_runs_for_repo_includes_worktree_runs() {
    // Runs linked to a worktree (repo_id NULL) should appear when querying by repo.
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run.id);
}

#[test]
fn test_list_workflow_runs_for_repo_includes_repo_targeted_runs() {
    // Runs with repo_id set directly should also appear.
    let conn = setup_db();
    let run = create_repo_run(&conn, "r1");
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run.id);
}

#[test]
fn test_list_workflow_runs_for_repo_distinct_no_duplicates() {
    // A run that matches both paths (repo_id = r1 AND worktree belongs to r1) should
    // appear exactly once thanks to SELECT DISTINCT.
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    crate::workflow::create_workflow_run_with_targets(
        &conn,
        "wf",
        Some("w1"),
        None,
        Some("r1"),
        &parent_id,
        false,
        "manual",
        None,
        None,
        None,
    )
    .unwrap();
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert_eq!(
        runs.len(),
        1,
        "run matching both join paths must appear only once"
    );
}

#[test]
fn test_list_workflow_runs_for_repo_cross_repo_filtering() {
    // Runs belonging to r2 must not appear when querying r1, and vice versa.
    let conn = setup_db();
    create_worktree_run(&conn, "w1"); // r1
    create_worktree_run(&conn, "w3"); // r2 via worktree
    create_repo_run(&conn, "r2"); // r2 directly

    let r1_runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert_eq!(r1_runs.len(), 1);
    let r2_runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r2", 50).unwrap();
    assert_eq!(r2_runs.len(), 2);
}

#[test]
fn test_list_workflow_runs_for_repo_limit() {
    // Only `limit` most recent runs should be returned.
    let conn = setup_db();
    for _ in 0..5 {
        create_worktree_run(&conn, "w1");
    }
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 3).unwrap();
    assert_eq!(runs.len(), 3);
}

#[test]
fn test_list_workflow_runs_for_repo_multiple_worktrees() {
    // Runs from different worktrees of the same repo should all appear.
    let conn = setup_db();
    create_worktree_run(&conn, "w1");
    create_worktree_run(&conn, "w2");
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert_eq!(runs.len(), 2);
}

#[test]
fn test_list_workflow_runs_for_repo_empty() {
    let conn = setup_db();
    let runs = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    assert!(runs.is_empty());
}

// ── list_active_workflow_runs ────────────────────────────────────────────

#[test]
fn test_list_active_workflow_runs_empty_slice_defaults_to_pending_running_waiting() {
    // Empty status slice should default to [pending, running, waiting].
    // A completed run must NOT appear; pending/running runs must appear.
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1"); // created as pending
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let completed_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &completed_run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_active_workflow_runs(&conn, &[]).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&pending_run.id.as_str()),
        "pending run must appear"
    );
    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&completed_run.id.as_str()),
        "completed run must not appear"
    );
}

#[test]
fn test_list_active_workflow_runs_explicit_status_filter() {
    // When an explicit status slice is given, only runs with those statuses appear.
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1");
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    // Ask only for running — pending must not appear.
    let runs =
        crate::workflow::list_active_workflow_runs(&conn, &[WorkflowRunStatus::Running]).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&pending_run.id.as_str()),
        "pending run must not appear when filter is running-only"
    );
}

#[test]
fn test_list_active_workflow_runs_null_worktree_included() {
    // Runs with no worktree_id (ephemeral/repo-targeted runs) must always appear.
    let conn = setup_db();

    let repo_run = create_repo_run(&conn, "r1"); // worktree_id IS NULL

    let runs =
        crate::workflow::list_active_workflow_runs(&conn, &[WorkflowRunStatus::Pending]).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&repo_run.id.as_str()),
        "repo-targeted run with NULL worktree_id must be included"
    );
}

#[test]
fn test_list_active_workflow_runs_inactive_worktree_excluded() {
    // Runs linked to a non-active (e.g. merged) worktree must not appear.
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");

    // Mark w1 as merged so it no longer counts as active.
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
        .unwrap();

    let runs =
        crate::workflow::list_active_workflow_runs(&conn, &[WorkflowRunStatus::Pending]).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        !ids.contains(&run.id.as_str()),
        "run linked to a merged worktree must not appear"
    );
}

// --- list_workflow_runs_page ---

fn page_filter<'a>(
    statuses: &'a [WorkflowRunStatus],
    include_inactive: bool,
    limit: usize,
    offset: usize,
) -> crate::workflow::WorkflowRunListFilter<'a> {
    crate::workflow::WorkflowRunListFilter {
        statuses,
        repo_id: None,
        worktree_id: None,
        include_inactive,
        include_dry_run: false,
        top_level_only: false,
        limit,
        offset,
    }
}

fn set_started_at(conn: &rusqlite::Connection, id: &str, started_at: &str) {
    conn.execute(
        "UPDATE workflow_runs SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![started_at, id],
    )
    .unwrap();
}

#[test]
fn test_list_workflow_runs_page_pages_do_not_overlap() {
    let conn = setup_db();
    for i in 0..5 {
        let run = create_worktree_run(&conn, "w1");
        set_started_at(&conn, &run.id, &format!("2024-01-01T00:00:0{i}Z"));
    }
    let st = [WorkflowRunStatus::Pending];
    let all =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 50, 0)).unwrap();
    let p1 =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 2, 0)).unwrap();
    let p2 =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 2, 2)).unwrap();
    let p3 =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 2, 4)).unwrap();
    assert_eq!((p1.len(), p2.len(), p3.len()), (2, 2, 1));
    let joined: Vec<String> = p1
        .iter()
        .chain(&p2)
        .chain(&p3)
        .map(|r| r.id.clone())
        .collect();
    let full: Vec<String> = all.iter().map(|r| r.id.clone()).collect();
    assert_eq!(joined, full);
    let starts: Vec<&str> = all.iter().map(|r| r.started_at.as_str()).collect();
    let mut sorted = starts.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(starts, sorted, "newest first");
}

#[test]
fn test_list_workflow_runs_page_worktree_filter() {
    let conn = setup_db();
    let a = create_worktree_run(&conn, "w1");
    let _b = create_worktree_run(&conn, "w2");
    let st = [WorkflowRunStatus::Pending];
    let mut f = page_filter(&st, false, 50, 0);
    f.worktree_id = Some("w1");
    let runs = crate::workflow::list_workflow_runs_page(&conn, &f).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, a.id);
}

#[test]
fn test_list_workflow_runs_page_include_inactive() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
        .unwrap();
    let st = [WorkflowRunStatus::Pending];
    let hidden =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 50, 0)).unwrap();
    assert!(hidden.is_empty());
    let shown =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, true, 50, 0)).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].id, run.id);
}

#[test]
fn test_list_workflow_runs_page_repo_filter_direct_repo_id() {
    let conn = setup_db();
    let direct = create_repo_run(&conn, "r1");
    let st = [WorkflowRunStatus::Pending];
    for include_inactive in [false, true] {
        let mut f = page_filter(&st, include_inactive, 50, 0);
        f.repo_id = Some("r1");
        let runs = crate::workflow::list_workflow_runs_page(&conn, &f).unwrap();
        assert_eq!(runs.len(), 1, "include_inactive={include_inactive}");
        assert_eq!(runs[0].id, direct.id);
        f.repo_id = Some("r2");
        let other = crate::workflow::list_workflow_runs_page(&conn, &f).unwrap();
        assert!(other.is_empty(), "include_inactive={include_inactive}");
    }
}

#[test]
fn test_list_workflow_runs_page_ties_break_by_id_desc() {
    let conn = setup_db();
    for _ in 0..5 {
        let run = create_worktree_run(&conn, "w1");
        set_started_at(&conn, &run.id, "2024-01-01T00:00:00Z");
    }
    let st = [WorkflowRunStatus::Pending];
    let mut ids: Vec<String> = Vec::new();
    for offset in [0, 2, 4] {
        let page =
            crate::workflow::list_workflow_runs_page(&conn, &page_filter(&st, false, 2, offset))
                .unwrap();
        ids.extend(page.iter().map(|r| r.id.clone()));
    }
    assert_eq!(ids.len(), 5);
    let mut expected = ids.clone();
    expected.sort_by(|a, b| b.cmp(a));
    expected.dedup();
    assert_eq!(ids, expected, "pages disjoint and ordered by id DESC");
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_ties_break_by_id_desc() {
    let conn = setup_db();
    for _ in 0..5 {
        let run = create_worktree_run(&conn, "w1");
        set_started_at(&conn, &run.id, "2024-01-01T00:00:00Z");
    }
    let mut ids: Vec<String> = Vec::new();
    for offset in [0, 2, 4] {
        let page = crate::workflow::list_all_workflow_runs_filtered_paginated(
            &conn,
            None,
            2,
            offset,
            crate::workflow::RunListFlags::default(),
        )
        .unwrap();
        ids.extend(page.iter().map(|r| r.id.clone()));
    }
    assert_eq!(ids.len(), 5);
    let mut expected = ids.clone();
    expected.sort_by(|a, b| b.cmp(a));
    expected.dedup();
    assert_eq!(ids, expected, "pages disjoint and ordered by id DESC");
}

#[test]
fn test_list_workflow_runs_page_repo_filter_via_worktree() {
    let conn = setup_db();
    let in_r1 = create_worktree_run(&conn, "w1");
    let _in_r2 = create_worktree_run(&conn, "w3");
    let st = [WorkflowRunStatus::Pending];
    let mut f = page_filter(&st, false, 50, 0);
    f.repo_id = Some("r1");
    let runs = crate::workflow::list_workflow_runs_page(&conn, &f).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, in_r1.id);
}

#[test]
fn test_list_workflow_runs_page_empty_statuses_defaults_to_active() {
    let conn = setup_db();
    let pending = create_worktree_run(&conn, "w1");
    let done = create_worktree_run(&conn, "w1");
    conn.execute(
        "UPDATE workflow_runs SET status = 'completed' WHERE id = ?1",
        [&done.id],
    )
    .unwrap();
    let runs =
        crate::workflow::list_workflow_runs_page(&conn, &page_filter(&[], false, 50, 0)).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec![pending.id.as_str()]);
}

// --- list_all_waiting_gate_steps ---

#[test]
fn test_list_all_waiting_gate_steps_empty() {
    let conn = setup_db();
    let steps = crate::workflow::list_all_waiting_gate_steps(&conn).unwrap();
    assert!(steps.is_empty(), "no gate steps should exist yet");
}

#[test]
fn test_list_all_waiting_gate_steps_returns_waiting_gate_steps() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approval-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanApproval,
        Some("Please approve"),
        "1h",
    )
    .unwrap();
    // Mark step as waiting so it appears in the query.
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_all_waiting_gate_steps(&conn).unwrap();
    assert_eq!(steps.len(), 1, "one waiting gate step should be returned");
    let (step, workflow_name, target_label) = &steps[0];
    assert_eq!(step.id, step_id);
    assert_eq!(step.step_name, "approval-gate");
    assert_eq!(workflow_name, "wf");
    assert!(target_label.is_none(), "no target_label set on this run");
}

#[test]
fn test_list_all_waiting_gate_steps_excludes_non_gate_steps() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    // Regular step with no gate_type — must not appear.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "regular-step", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_all_waiting_gate_steps(&conn).unwrap();
    assert!(
        steps.is_empty(),
        "steps without gate_type must not be returned"
    );
}

#[test]
fn test_list_active_workflow_runs_multiple_statuses_dynamic_placeholders() {
    // Passing two explicit statuses exercises the dynamic placeholder builder.
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1");
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let failed_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &failed_run.id,
        WorkflowRunStatus::Failed,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_active_workflow_runs(
        &conn,
        &[WorkflowRunStatus::Pending, WorkflowRunStatus::Running],
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(ids.contains(&pending_run.id.as_str()));
    assert!(ids.contains(&running_run.id.as_str()));
    assert!(!ids.contains(&failed_run.id.as_str()));
}

#[test]
fn test_sql_placeholders() {
    assert_eq!(sql_placeholders(0), "");
    assert_eq!(sql_placeholders(1), "?");
    assert_eq!(sql_placeholders(3), "?, ?, ?");
}

#[test]
fn test_get_active_steps_for_runs_groups_by_run_id() {
    // Seed two runs, each with one running step (and one completed step that
    // should be excluded).  Verify that get_active_steps_for_runs returns
    // only the running steps and groups them under the correct run_id.
    let conn = setup_db();

    let run1 = create_worktree_run(&conn, "w1");
    let run2 = create_worktree_run(&conn, "w2");

    // run1: one running step, one completed step
    let step1_active =
        crate::workflow::insert_step(&conn, &run1.id, "step-a", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step1_active, WorkflowStepStatus::Running);
    let step1_done =
        crate::workflow::insert_step(&conn, &run1.id, "step-b", "actor", false, 1, 0).unwrap();
    set_step_status(&conn, &step1_done, WorkflowStepStatus::Completed);

    // run2: one running step only
    let step2_active =
        crate::workflow::insert_step(&conn, &run2.id, "step-c", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step2_active, WorkflowStepStatus::Running);

    let result =
        crate::workflow::get_active_steps_for_runs(&conn, &[run1.id.as_str(), run2.id.as_str()])
            .unwrap();

    // Each run should be present with exactly its active step.
    assert_eq!(result.len(), 2, "expected entries for both runs");

    let run1_steps = result.get(&run1.id).expect("run1 missing from result");
    assert_eq!(run1_steps.len(), 1, "run1 should have 1 active step");
    assert_eq!(run1_steps[0].id, step1_active);

    let run2_steps = result.get(&run2.id).expect("run2 missing from result");
    assert_eq!(run2_steps.len(), 1, "run2 should have 1 active step");
    assert_eq!(run2_steps[0].id, step2_active);
}

#[test]
fn test_get_active_steps_for_runs_includes_waiting_steps() {
    // Verify that get_active_steps_for_runs returns Waiting steps (not just
    // Running ones), and excludes Pending steps.
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");

    // Insert a step and transition it to Waiting.
    let waiting_step =
        crate::workflow::insert_step(&conn, &run.id, "step-a", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &waiting_step, WorkflowStepStatus::Waiting);

    // Insert a second step and leave it Pending — should be excluded.
    let _pending_step =
        crate::workflow::insert_step(&conn, &run.id, "step-b", "actor", false, 1, 0).unwrap();

    let result = crate::workflow::get_active_steps_for_runs(&conn, &[run.id.as_str()]).unwrap();

    // Only the Waiting step should appear.
    assert_eq!(result.len(), 1, "expected one run entry");
    let steps = result.get(&run.id).expect("run missing from result");
    assert_eq!(steps.len(), 1, "expected exactly one active step");
    assert_eq!(
        steps[0].id, waiting_step,
        "active step should be the Waiting one"
    );
}

#[test]
fn test_get_active_steps_for_runs_empty_slice_returns_empty_map() {
    let conn = setup_db();
    let result = crate::workflow::get_active_steps_for_runs(&conn, &[]).unwrap();
    assert!(result.is_empty(), "empty run_ids must yield an empty map");
}

#[test]
fn test_get_steps_for_runs_empty_slice_returns_empty_map() {
    let conn = setup_db();
    let result = crate::workflow::get_steps_for_runs(&conn, &[]).unwrap();
    assert!(result.is_empty(), "empty run_ids must yield an empty map");
}

#[test]
fn test_get_workflow_run_ids_for_agent_runs_empty_slice_returns_empty_map() {
    let conn = setup_db();
    let result = crate::workflow::get_workflow_run_ids_for_agent_runs(&conn, &[]).unwrap();
    assert!(
        result.is_empty(),
        "empty agent_run_ids must yield an empty map"
    );
}

#[test]
fn test_get_step_summaries_for_runs_empty_slice_returns_empty_map() {
    let conn = setup_db();
    let result = crate::workflow::get_step_summaries_for_runs(&conn, &[]).unwrap();
    assert!(result.is_empty(), "empty run_ids must yield an empty map");
}

#[test]
fn test_get_steps_for_runs_returns_all_steps_regardless_of_status() {
    // Verify that get_steps_for_runs returns ALL steps (pending, running,
    // completed) for multiple runs, grouped by run_id.
    let conn = setup_db();

    let run1 = create_worktree_run(&conn, "w1");
    let run2 = create_worktree_run(&conn, "w2");

    // run1: one running step and one completed step — both should appear
    let step1a =
        crate::workflow::insert_step(&conn, &run1.id, "step-a", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step1a, WorkflowStepStatus::Running);
    let step1b =
        crate::workflow::insert_step(&conn, &run1.id, "step-b", "actor", false, 1, 0).unwrap();
    set_step_status(&conn, &step1b, WorkflowStepStatus::Completed);

    // run2: one pending step
    let step2a =
        crate::workflow::insert_step(&conn, &run2.id, "step-c", "actor", false, 0, 0).unwrap();

    let result =
        crate::workflow::get_steps_for_runs(&conn, &[run1.id.as_str(), run2.id.as_str()]).unwrap();

    assert_eq!(result.len(), 2, "expected entries for both runs");

    let run1_steps = result.get(&run1.id).expect("run1 missing from result");
    assert_eq!(run1_steps.len(), 2, "run1 should have both steps");
    let run1_ids: Vec<&str> = run1_steps.iter().map(|s| s.id.as_str()).collect();
    assert!(run1_ids.contains(&step1a.as_str()));
    assert!(run1_ids.contains(&step1b.as_str()));

    let run2_steps = result.get(&run2.id).expect("run2 missing from result");
    assert_eq!(run2_steps.len(), 1, "run2 should have one step");
    assert_eq!(run2_steps[0].id, step2a);
}

// ── list_workflow_runs_filtered ──────────────────────────────────────────

#[test]
fn test_list_workflow_runs_filtered_with_status() {
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1");
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_workflow_runs_filtered(
        &conn,
        "w1",
        Some(WorkflowRunStatus::Running),
        false,
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&pending_run.id.as_str()),
        "pending run must not appear"
    );
}

#[test]
fn test_list_workflow_runs_filtered_include_dry_run() {
    let conn = setup_db();
    let real = create_worktree_run(&conn, "w1");
    let (root, _child) = create_dry_run_pair(&conn);
    let status = Some(root.status.clone());
    let ids = |s: Option<WorkflowRunStatus>, dry: bool| -> Vec<String> {
        crate::workflow::list_workflow_runs_filtered(&conn, "w1", s, dry)
            .unwrap()
            .into_iter()
            .map(|r| r.id.clone())
            .collect()
    };
    assert!(ids(status.clone(), true).contains(&root.id));
    assert!(!ids(status.clone(), false).contains(&root.id));
    assert!(ids(None, true).contains(&root.id));
    assert!(ids(None, true).contains(&real.id));
    assert!(!ids(None, false).contains(&root.id));
}

#[test]
fn test_list_workflow_runs_filtered_none_returns_all() {
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1");
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_workflow_runs_filtered(&conn, "w1", None, false).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&pending_run.id.as_str()),
        "pending run must appear"
    );
    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
}

// ── list_workflow_runs_by_repo_id_filtered ───────────────────────────────

#[test]
fn test_list_workflow_runs_by_repo_id_filtered_with_status() {
    let conn = setup_db();

    // Use repo-targeted runs so workflow_runs.repo_id is set.
    let pending_run = create_repo_run(&conn, "r1");
    let running_run = create_repo_run(&conn, "r1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_workflow_runs_by_repo_id_filtered(
        &conn,
        "r1",
        50,
        0,
        Some(WorkflowRunStatus::Running),
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&pending_run.id.as_str()),
        "pending run must not appear"
    );
}

#[test]
fn test_list_workflow_runs_by_repo_id_filtered_none_returns_all() {
    let conn = setup_db();

    let pending_run = create_repo_run(&conn, "r1");
    let running_run = create_repo_run(&conn, "r1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_workflow_runs_by_repo_id_filtered(
        &conn,
        "r1",
        50,
        0,
        None,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&pending_run.id.as_str()),
        "pending run must appear"
    );
    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
}

// ── list_workflow_runs_filtered_paginated ────────────────────────────────

#[test]
fn test_list_workflow_runs_filtered_paginated_with_status() {
    let conn = setup_db();

    // Two pending runs plus one running run for the same worktree.
    let _pending1 = create_worktree_run(&conn, "w1");
    let _pending2 = create_worktree_run(&conn, "w1");
    let running = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    // First page: limit=1, offset=0 — exactly one pending run.
    let page1 = crate::workflow::list_workflow_runs_filtered_paginated(
        &conn,
        "w1",
        Some(WorkflowRunStatus::Pending),
        1,
        0,
        crate::workflow::RunListFlags {
            top_level_only: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        page1.len(),
        1,
        "first page must have exactly one pending run"
    );

    // Second page: limit=1, offset=1 — the other pending run.
    let page2 = crate::workflow::list_workflow_runs_filtered_paginated(
        &conn,
        "w1",
        Some(WorkflowRunStatus::Pending),
        1,
        1,
        crate::workflow::RunListFlags {
            top_level_only: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        page2.len(),
        1,
        "second page must have exactly one pending run"
    );

    assert_ne!(page1[0].id, page2[0].id, "pages must return different runs");
    assert!(
        page1[0].id != running.id && page2[0].id != running.id,
        "running run must not appear in pending-filtered results"
    );
}

#[test]
fn test_list_workflow_runs_filtered_paginated_none_delegates() {
    let conn = setup_db();

    for _ in 0..3 {
        create_worktree_run(&conn, "w1");
    }

    // None — no status filter, pagination alone controls results.
    let page1 = crate::workflow::list_workflow_runs_filtered_paginated(
        &conn,
        "w1",
        None,
        2,
        0,
        crate::workflow::RunListFlags {
            top_level_only: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page1.len(), 2, "limit=2 must return exactly 2 runs");

    let page2 = crate::workflow::list_workflow_runs_filtered_paginated(
        &conn,
        "w1",
        None,
        2,
        2,
        crate::workflow::RunListFlags {
            top_level_only: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        page2.len(),
        1,
        "offset=2 with limit=2 must return the remaining run"
    );
}

// ── list_all_workflow_runs_filtered_paginated ────────────────────────────

#[test]
fn test_list_all_workflow_runs_filtered_paginated_with_status() {
    let conn = setup_db();

    let pending_run = create_worktree_run(&conn, "w1");
    let running_run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &running_run.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        Some(WorkflowRunStatus::Running),
        50,
        0,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&running_run.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&pending_run.id.as_str()),
        "pending run must not appear"
    );
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_none() {
    let conn = setup_db();

    let run1 = create_worktree_run(&conn, "w1");
    let run2 = create_worktree_run(&conn, "w2");
    crate::workflow::update_workflow_status(
        &conn,
        &run2.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        None,
        50,
        0,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(ids.contains(&run1.id.as_str()), "run1 must appear");
    assert!(ids.contains(&run2.id.as_str()), "run2 must appear");
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_excludes_inactive_worktrees() {
    let conn = setup_db();

    let active_run = create_worktree_run(&conn, "w1");
    let inactive_run = create_worktree_run(&conn, "w2");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();

    let runs = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        None,
        50,
        0,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&active_run.id.as_str()),
        "active worktree run must appear"
    );
    assert!(
        !ids.contains(&inactive_run.id.as_str()),
        "merged worktree run must not appear"
    );
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_include_inactive() {
    let conn = setup_db();

    let active_run = create_worktree_run(&conn, "w1");
    let merged_run = create_worktree_run(&conn, "w2");
    let abandoned_run = create_worktree_run(&conn, "w3");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();
    conn.execute(
        "UPDATE worktrees SET status = 'abandoned' WHERE id = 'w3'",
        [],
    )
    .unwrap();

    let runs = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        None,
        50,
        0,
        crate::workflow::RunListFlags {
            include_inactive: true,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    for r in [&active_run, &merged_run, &abandoned_run] {
        assert!(ids.contains(&r.id.as_str()), "run {} must appear", r.id);
    }
    assert!(
        runs.windows(2).all(|w| w[0].started_at >= w[1].started_at),
        "must be newest first"
    );

    let pending = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        Some(WorkflowRunStatus::Pending),
        50,
        0,
        crate::workflow::RunListFlags {
            include_inactive: true,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(pending.len(), 3);
}

#[test]
fn test_list_workflow_runs_by_repo_id_filtered_include_inactive() {
    let conn = setup_db();

    let merged_run = create_worktree_run(&conn, "w2");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();
    let repo_id: String = conn
        .query_row("SELECT repo_id FROM worktrees WHERE id = 'w2'", [], |r| {
            r.get(0)
        })
        .unwrap();
    // The filtered query matches on workflow_runs.repo_id, which real runs set
    // but create_worktree_run leaves null.
    conn.execute(
        "UPDATE workflow_runs SET repo_id = ?1 WHERE id = ?2",
        rusqlite::params![repo_id, merged_run.id],
    )
    .unwrap();

    for status in [None, Some(WorkflowRunStatus::Pending)] {
        let hidden = crate::workflow::list_workflow_runs_by_repo_id_filtered(
            &conn,
            &repo_id,
            50,
            0,
            status.clone(),
            crate::workflow::RunListFlags {
                include_inactive: false,
                top_level_only: false,
                include_dry_run: false,
            },
        )
        .unwrap();
        assert!(!hidden.iter().any(|r| r.id == merged_run.id));
        let shown = crate::workflow::list_workflow_runs_by_repo_id_filtered(
            &conn,
            &repo_id,
            50,
            0,
            status,
            crate::workflow::RunListFlags {
                include_inactive: true,
                top_level_only: false,
                include_dry_run: false,
            },
        )
        .unwrap();
        assert!(shown.iter().any(|r| r.id == merged_run.id));
    }
}

// ── list_all_workflow_runs ───────────────────────────────────────────────

#[test]
fn test_list_all_workflow_runs_respects_limit() {
    let conn = setup_db();

    for _ in 0..5 {
        create_worktree_run(&conn, "w1");
    }

    let runs = crate::workflow::list_all_workflow_runs(&conn, 3).unwrap();
    assert_eq!(runs.len(), 3, "limit=3 must return exactly 3 runs");
}

#[test]
fn test_list_all_workflow_runs_excludes_inactive_worktrees() {
    let conn = setup_db();

    let active_run = create_worktree_run(&conn, "w1");
    let inactive_run = create_worktree_run(&conn, "w2");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();

    let runs = crate::workflow::list_all_workflow_runs(&conn, 50).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&active_run.id.as_str()),
        "active worktree run must appear"
    );
    assert!(
        !ids.contains(&inactive_run.id.as_str()),
        "merged worktree run must not appear"
    );
}

#[test]
fn test_list_all_waiting_gate_steps_excludes_approved_gate_steps() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    // Mark as completed (approved) — must not appear in waiting list.
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'completed', gate_approved_at = '2024-01-01T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": step_id },
    ).unwrap();

    let steps = crate::workflow::list_all_waiting_gate_steps(&conn).unwrap();
    assert!(
        steps.is_empty(),
        "approved (completed) gate steps must not be returned"
    );
}

#[test]
fn test_list_all_waiting_gate_steps_includes_target_label() {
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    let run = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "deploy",
        Some("w1"),
        None,
        None,
        &parent_id,
        false,
        "manual",
        None,
        None,
        Some("conductor-ai/feat-123"),
    )
    .unwrap();

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approve-deploy", "gate", false, 0, 0)
            .unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_all_waiting_gate_steps(&conn).unwrap();
    assert_eq!(steps.len(), 1);
    let (step, workflow_name, target_label) = &steps[0];
    assert_eq!(step.id, step_id);
    assert_eq!(workflow_name, "deploy");
    assert_eq!(
        target_label.as_deref(),
        Some("conductor-ai/feat-123"),
        "target_label must be propagated from workflow_runs"
    );
}

// --- list_waiting_gate_steps_for_repo ---

#[test]
fn test_list_waiting_gate_steps_for_repo_empty() {
    let conn = setup_db();
    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(steps.is_empty(), "no gate steps should exist yet");
}

#[test]
fn test_list_waiting_gate_steps_for_repo_via_worktree() {
    // Runs linked through a worktree (worktree_id set, repo_id NULL) must appear.
    let conn = setup_db();
    // w1 belongs to r1 (seeded in setup_db via test_helpers)
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approval-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanApproval,
        Some("Please approve"),
        "1h",
    )
    .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert_eq!(
        steps.len(),
        1,
        "worktree-linked gate step must appear for its repo"
    );
    let row = &steps[0];
    assert_eq!(row.step.id, step_id);
    assert_eq!(row.step.step_name, "approval-gate");
    assert_eq!(row.workflow_name, "wf");
    assert!(row.target_label.is_none());
    assert_eq!(
        row.branch.as_deref(),
        Some("feat/test"),
        "branch must be propagated from the worktree"
    );
    assert!(
        row.ticket_ref.is_none(),
        "no ticket linked to this worktree"
    );
}

#[test]
fn test_list_waiting_gate_steps_for_repo_via_direct_repo_id() {
    // Runs with repo_id set directly (no worktree) must also appear.
    let conn = setup_db();
    let run = create_repo_run(&conn, "r1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "direct-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert_eq!(
        steps.len(),
        1,
        "directly-linked gate step must appear for its repo"
    );
    assert_eq!(steps[0].step.id, step_id);
    assert!(
        steps[0].branch.is_none(),
        "repo-targeted run has no worktree branch"
    );
    assert!(
        steps[0].ticket_ref.is_none(),
        "no ticket linked to this run"
    );
}

#[test]
fn test_list_waiting_gate_steps_for_repo_ticket_ref_populated() {
    // When the workflow run has a linked ticket, ticket_ref must be the ticket's source_id.
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    // Insert a ticket and link it to the workflow run.
    conn.execute(
        "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
         VALUES ('ticket-1', 'r1', 'github', '42', 'Fix bug', '', 'open', '[]', '', '2024-01-01T00:00:00Z', '{}')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET ticket_id = 'ticket-1' WHERE id = ?1",
        [&run.id],
    )
    .unwrap();

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approval-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(
        steps[0].ticket_ref.as_deref(),
        Some("42"),
        "ticket_ref must be the ticket's source_id"
    );
}

#[test]
fn test_list_waiting_gate_steps_for_repo_excludes_other_repo() {
    // Gate steps from r2 must not appear when querying r1, and vice versa.
    let conn = setup_db();
    // w3 belongs to r2 (inserted in setup_db)
    let run = create_worktree_run(&conn, "w3");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate-other", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps_r1 = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(steps_r1.is_empty(), "r1 must not see r2's gate steps");

    let steps_r2 = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r2").unwrap();
    assert_eq!(steps_r2.len(), 1, "r2 should return its own gate step");
    assert_eq!(steps_r2[0].step.id, step_id);
}

#[test]
fn test_list_waiting_gate_steps_for_repo_excludes_non_gate_steps() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    // A regular actor step with waiting status must not be returned.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "regular-step", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(steps.is_empty(), "non-gate steps must not be returned");
}

#[test]
fn test_list_waiting_gate_steps_for_repo_excludes_completed_gate_steps() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'completed', gate_approved_at = '2024-01-01T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": step_id },
    ).unwrap();

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(
        steps.is_empty(),
        "completed gate steps must not be returned"
    );
}

#[test]
fn test_list_waiting_gate_steps_for_repo_excludes_cancelled_run() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET status = 'cancelled' WHERE id = ?1",
        [&run.id],
    )
    .unwrap();

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(
        steps.is_empty(),
        "waiting gate steps from cancelled runs must not be returned"
    );
}

#[test]
fn test_list_waiting_gate_steps_for_repo_excludes_failed_run() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET status = 'failed' WHERE id = ?1",
        [&run.id],
    )
    .unwrap();

    let steps = crate::workflow::list_waiting_gate_steps_for_repo(&conn, "r1").unwrap();
    assert!(
        steps.is_empty(),
        "waiting gate steps from failed runs must not be returned"
    );
}

#[test]
fn test_set_workflow_run_iteration() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    // Default iteration should be 0.
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.iteration, 0);

    // Set iteration to 3.
    crate::workflow::set_workflow_run_iteration(&conn, &run.id, 3).unwrap();
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.iteration, 3);

    // Set iteration to 0 again.
    crate::workflow::set_workflow_run_iteration(&conn, &run.id, 0).unwrap();
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.iteration, 0);
}

// -----------------------------------------------------------------------
// validate_single tests
// -----------------------------------------------------------------------

/// Helper to build a minimal WorkflowDef for validation tests.
fn minimal_workflow(name: &str) -> runkon_flow::dsl::WorkflowDef {
    runkon_flow::dsl::WorkflowDef {
        name: name.to_string(),
        title: None,
        description: "test workflow".to_string(),
        trigger: runkon_flow::dsl::WorkflowTrigger::Manual,
        targets: vec![],
        group: None,
        inputs: vec![],
        body: vec![],
        always: vec![],
        source_path: "test.wf".to_string(),
        schedule: None,
    }
}

/// Create a temp dir with a `.conductor/workflows/<name>.wf` file so the
/// loader used by cycle detection can resolve the workflow by name.
fn write_wf_file(dir: &std::path::Path, name: &str, content: &str) {
    let wf_dir = dir.join(".conductor/workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(wf_dir.join(format!("{name}.wf")), content).unwrap();
}

#[test]
fn test_validate_single_returns_entry_for_valid_workflow() {
    let tmp = tempfile::tempdir().unwrap();
    let wf_src = "workflow good-wf {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n}\n";
    write_wf_file(tmp.path(), "good-wf", wf_src);

    let wf = minimal_workflow("good-wf");
    let known_bots = std::collections::HashSet::new();
    let path = tmp.path().to_str().unwrap();

    let entry = crate::workflow::validate_single(path, path, &wf, &known_bots);

    assert_eq!(entry.name, "good-wf");
    assert!(
        entry.errors.is_empty(),
        "expected no errors: {:?}",
        entry.errors
    );
}

#[test]
fn test_validate_single_surfaces_warnings_for_unknown_bot() {
    use runkon_flow::dsl::{AgentRef, CallNode, WorkflowNode};

    let tmp = tempfile::tempdir().unwrap();
    let wf_src = "workflow bot-wf {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call some-step { as = \"unknown-bot\" }\n}\n";
    write_wf_file(tmp.path(), "bot-wf", wf_src);

    let mut wf = minimal_workflow("bot-wf");
    wf.body.push(WorkflowNode::Call(CallNode {
        agent: AgentRef::Name("some-step".to_string()),
        retries: 0,
        on_fail: None,
        output: None,
        with: vec![],
        as_identity: Some("unknown-bot".to_string()),
        plugin_dirs: vec![],
        timeout: None,
        max_turns: None,
        require_output: None,
        optional: false,
    }));
    // known_bots is empty, so "unknown-bot" should produce a warning
    let known_bots = std::collections::HashSet::new();
    let path = tmp.path().to_str().unwrap();

    let entry = crate::workflow::validate_single(path, path, &wf, &known_bots);

    assert_eq!(entry.name, "bot-wf");
    assert!(
        !entry.warnings.is_empty(),
        "expected warning for unknown bot name, got none"
    );
    assert!(
        entry.warnings[0].message.contains("unknown-bot"),
        "warning should mention the unknown bot name: {}",
        entry.warnings[0].message
    );
}

#[test]
fn test_validate_single_reports_errors_for_missing_agent() {
    use runkon_flow::dsl::{AgentRef, CallNode, WorkflowNode};

    let tmp = tempfile::tempdir().unwrap();
    let wf_src = "workflow bad-wf {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call nonexistent-agent\n}\n";
    write_wf_file(tmp.path(), "bad-wf", wf_src);

    let mut wf = minimal_workflow("bad-wf");
    wf.body.push(WorkflowNode::Call(CallNode {
        agent: AgentRef::Name("nonexistent-agent".to_string()),
        retries: 0,
        on_fail: None,
        output: None,
        with: vec![],
        as_identity: None,
        plugin_dirs: vec![],
        timeout: None,
        max_turns: None,
        require_output: None,
        optional: false,
    }));
    let known_bots = std::collections::HashSet::new();
    let path = tmp.path().to_str().unwrap();

    let entry = crate::workflow::validate_single(path, path, &wf, &known_bots);

    assert_eq!(entry.name, "bad-wf");
    assert!(
        !entry.errors.is_empty(),
        "expected validation errors for missing agent"
    );
}

#[test]
fn test_update_step_preserves_child_run_id_when_none_passed() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "step-with-child", "actor", false, 0, 0)
            .unwrap();

    // Link a child_run_id to the step.
    crate::workflow::update_step_child_run_id(&conn, &step_id, "child-run-123").unwrap();

    // Update to a terminal status passing child_run_id = None.
    crate::workflow::update_step_status_full(
        &conn,
        &step_id,
        crate::workflow::WorkflowStepStatus::Completed,
        None, // child_run_id intentionally None
        Some("done"),
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap();

    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    let step = steps.iter().find(|s| s.id == step_id).unwrap();
    assert_eq!(
        step.child_run_id.as_deref(),
        Some("child-run-123"),
        "child_run_id must be preserved when None is passed in a terminal update"
    );
}

// ── get_step_summaries_for_runs — child-chain traversal ─────────────────

#[test]
fn test_get_step_summaries_for_runs_single_level_running_step() {
    // A root run with a running step (no child chain) should return a summary
    // with an empty workflow_chain.
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "build", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Running);

    let summaries =
        crate::workflow::get_step_summaries_for_runs(&conn, &[run.id.as_str()]).unwrap();
    assert_eq!(summaries.len(), 1);
    let summary = summaries.get(&run.id).expect("root run missing");
    assert_eq!(summary.step_name, "build");
    assert!(
        summary.workflow_chain.is_empty(),
        "single-level run should have empty workflow_chain"
    );
}

#[test]
fn test_get_step_summaries_for_runs_child_chain_traversal() {
    // Root → child (running) with a running step.
    // The summary should reflect the child's step and a workflow_chain containing
    // the root workflow name (but not the child's own name).
    let conn = setup_db();

    // Create root run and set it running.
    let root = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &root.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    // Create a child workflow run parented under the root.
    let parent_agent_id = make_parent_id(&conn, "w1");
    let child = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "child-wf",
        Some("w1"),
        None,
        None,
        &parent_agent_id,
        false,
        "manual",
        None,
        Some(&root.id), // parent_workflow_run_id
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &child.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    // Add a running step on the child.
    let child_step_id =
        crate::workflow::insert_step(&conn, &child.id, "deploy", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &child_step_id, WorkflowStepStatus::Running);

    let summaries =
        crate::workflow::get_step_summaries_for_runs(&conn, &[root.id.as_str()]).unwrap();
    assert_eq!(summaries.len(), 1);
    let summary = summaries.get(&root.id).expect("root run missing");
    assert_eq!(summary.step_name, "deploy");
    assert_eq!(
        summary.workflow_chain,
        vec!["wf"],
        "chain should contain root name only (leaf excluded)"
    );
}

#[test]
fn test_get_step_summaries_for_runs_deep_chain() {
    // Root → child → grandchild (running). Verifies multi-level chain traversal.
    let conn = setup_db();

    let root = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &root.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let agent_id = make_parent_id(&conn, "w1");
    let child = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "mid-wf",
        Some("w1"),
        None,
        None,
        &agent_id,
        false,
        "manual",
        None,
        Some(&root.id),
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &child.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let agent_id2 = make_parent_id(&conn, "w1");
    let grandchild = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "leaf-wf",
        Some("w1"),
        None,
        None,
        &agent_id2,
        false,
        "manual",
        None,
        Some(&child.id),
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &grandchild.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let step_id =
        crate::workflow::insert_step(&conn, &grandchild.id, "test", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Running);

    let summaries =
        crate::workflow::get_step_summaries_for_runs(&conn, &[root.id.as_str()]).unwrap();
    let summary = summaries.get(&root.id).expect("root run missing");
    assert_eq!(summary.step_name, "test");
    assert_eq!(
        summary.workflow_chain,
        vec!["wf", "mid-wf"],
        "chain should contain root + middle names, excluding the leaf"
    );
}

#[test]
fn test_get_step_summaries_for_runs_no_running_step_omitted() {
    // A run with no running step should not appear in the result map.
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();
    // Insert a completed step — not running.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "done", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Completed);

    let summaries =
        crate::workflow::get_step_summaries_for_runs(&conn, &[run.id.as_str()]).unwrap();
    assert!(
        summaries.is_empty(),
        "run with no running step should be absent from summaries"
    );
}

#[test]
fn test_get_step_summaries_for_runs_multiple_roots() {
    // Two independent root runs, each with a running step. Verifies the batch path
    // returns correct summaries for both roots in a single call.
    let conn = setup_db();

    let run1 = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &run1.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let step1_id =
        crate::workflow::insert_step(&conn, &run1.id, "compile", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step1_id, WorkflowStepStatus::Running);

    let run2 = create_worktree_run(&conn, "w2");
    crate::workflow::update_workflow_status(
        &conn,
        &run2.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let step2_id =
        crate::workflow::insert_step(&conn, &run2.id, "lint", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step2_id, WorkflowStepStatus::Running);

    let summaries =
        crate::workflow::get_step_summaries_for_runs(&conn, &[run1.id.as_str(), run2.id.as_str()])
            .unwrap();

    assert_eq!(summaries.len(), 2);
    let s1 = summaries.get(&run1.id).expect("run1 missing");
    assert_eq!(s1.step_name, "compile");
    assert!(s1.workflow_chain.is_empty());

    let s2 = summaries.get(&run2.id).expect("run2 missing");
    assert_eq!(s2.step_name, "lint");
    assert!(s2.workflow_chain.is_empty());
}

#[test]
fn test_get_step_summaries_for_runs_multiple_roots_with_chains() {
    // Two root runs: one with a child chain (leaf has the running step),
    // one flat (root itself has the running step). Verifies workflow_chain is
    // populated correctly per root using the batch path.
    let conn = setup_db();

    // Root A: has an active child with a running step.
    let root_a = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &root_a.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let agent_id_a = make_parent_id(&conn, "w1");
    let child_a = crate::workflow::create_workflow_run_with_targets(
        &conn,
        "child-wf-a",
        Some("w1"),
        None,
        None,
        &agent_id_a,
        false,
        "manual",
        None,
        Some(&root_a.id),
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &child_a.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let step_a_id =
        crate::workflow::insert_step(&conn, &child_a.id, "deploy", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_a_id, WorkflowStepStatus::Running);

    // Root B: no children, running step directly on root.
    let root_b = create_worktree_run(&conn, "w2");
    crate::workflow::update_workflow_status(
        &conn,
        &root_b.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();
    let step_b_id =
        crate::workflow::insert_step(&conn, &root_b.id, "test", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_b_id, WorkflowStepStatus::Running);

    let summaries = crate::workflow::get_step_summaries_for_runs(
        &conn,
        &[root_a.id.as_str(), root_b.id.as_str()],
    )
    .unwrap();

    assert_eq!(summaries.len(), 2);

    let sa = summaries.get(&root_a.id).expect("root_a missing");
    assert_eq!(sa.step_name, "deploy");
    assert_eq!(
        sa.workflow_chain,
        vec!["wf"],
        "root_a chain should contain root name only (child excluded as leaf)"
    );

    let sb = summaries.get(&root_b.id).expect("root_b missing");
    assert_eq!(sb.step_name, "test");
    assert!(
        sb.workflow_chain.is_empty(),
        "root_b has no children so chain should be empty"
    );
}

// ── cancel_run ──────────────────────────────────────────────────────────

#[test]
fn test_cancel_run_marks_run_cancelled() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();

    crate::workflow::cancel_run(&conn, &run.id, "user requested").unwrap();

    let updated = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated.status, WorkflowRunStatus::Cancelled);
    assert_eq!(updated.result_summary.as_deref(), Some("user requested"));
}

#[test]
fn test_cancel_run_fails_on_terminal_state() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let result = crate::workflow::cancel_run(&conn, &run.id, "too late");
    assert!(result.is_err(), "cancelling a completed run should fail");
}

#[test]
fn test_cancel_run_idempotent_when_cancelling() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Cancelling,
        None,
        None,
    )
    .unwrap();

    // Second cancel while already Cancelling must succeed without mutating state.
    let result = crate::workflow::cancel_run(&conn, &run.id, "duplicate cancel");
    assert!(
        result.is_ok(),
        "cancel_run on a Cancelling run should be a no-op Ok(())"
    );

    let updated = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        updated.status,
        WorkflowRunStatus::Cancelling,
        "status should remain Cancelling"
    );
}

#[test]
fn test_cancel_run_marks_active_steps_failed() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();

    // One running step and one completed step.
    let running_step =
        crate::workflow::insert_step(&conn, &run.id, "step-a", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &running_step, WorkflowStepStatus::Running);
    let completed_step =
        crate::workflow::insert_step(&conn, &run.id, "step-b", "actor", false, 1, 0).unwrap();
    set_step_status(&conn, &completed_step, WorkflowStepStatus::Completed);

    crate::workflow::cancel_run(&conn, &run.id, "abort").unwrap();

    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    let running = steps.iter().find(|s| s.id == running_step).unwrap();
    assert_eq!(
        running.status,
        WorkflowStepStatus::Failed,
        "active step should be marked failed"
    );
    let completed = steps.iter().find(|s| s.id == completed_step).unwrap();
    assert_eq!(
        completed.status,
        WorkflowStepStatus::Completed,
        "completed step should remain completed"
    );
}

#[test]
fn test_cancel_run_kills_child_agent_subprocess() {
    // Verify that cancel_run() calls agent_mgr.cancel_run() (not the DB-only
    // update_run_cancelled) so that the subprocess receives SIGTERM/SIGKILL.
    // We use subprocess_pid = i64::MAX to prove the kill path is taken: the
    // process does not exist so the signal fails silently, but the agent_run
    // and workflow run are still marked cancelled/failed in the DB.
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);

    let run = create_worktree_run(&conn, "w1");
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();

    // Create a child agent run with a fake subprocess_pid.
    let child_run = agent_mgr
        .create_run(Some("w1"), "agent prompt", None)
        .unwrap();
    agent_mgr
        .update_run_subprocess_pid(&child_run.id, u32::MAX)
        .unwrap();

    // Create a running step linked to the child agent run.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "step-a", "actor", false, 0, 0).unwrap();
    crate::workflow::update_step_status(
        &conn,
        &step_id,
        WorkflowStepStatus::Running,
        Some(&child_run.id),
        None,
        None,
        None,
        None,
    )
    .unwrap();

    // cancel_run() must succeed even though the fake PID doesn't exist.
    crate::workflow::cancel_run(&conn, &run.id, "Cancelled by user").unwrap();

    // Workflow run should be Cancelled.
    let updated_run = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated_run.status, WorkflowRunStatus::Cancelled);

    // Step should be Failed.
    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    let step = steps.iter().find(|s| s.id == step_id).unwrap();
    assert_eq!(step.status, WorkflowStepStatus::Failed);

    // Child agent run should be cancelled in the DB.
    let updated_agent = agent_mgr.get_run(&child_run.id).unwrap().unwrap();
    assert_eq!(
        updated_agent.status,
        crate::agent::AgentRunStatus::Cancelled
    );
}

// ── workflow def target filter predicate ─────────────────────────────────

fn make_repo_workflow(name: &str) -> crate::workflow::WorkflowDef {
    crate::workflow::WorkflowDef {
        name: name.to_string(),
        title: None,
        description: "repo-scoped workflow".to_string(),
        trigger: crate::workflow::WorkflowTrigger::Manual,
        targets: vec!["repo".to_string()],
        group: None,
        inputs: vec![],
        body: vec![],
        always: vec![],
        source_path: format!(".conductor/workflows/{name}.wf"),
        schedule: None,
    }
}

fn make_worktree_workflow(name: &str) -> crate::workflow::WorkflowDef {
    crate::workflow::WorkflowDef {
        name: name.to_string(),
        title: None,
        description: "worktree-scoped workflow".to_string(),
        trigger: crate::workflow::WorkflowTrigger::Manual,
        targets: vec!["worktree".to_string()],
        group: None,
        inputs: vec![],
        body: vec![],
        always: vec![],
        source_path: format!(".conductor/workflows/{name}.wf"),
        schedule: None,
    }
}

#[test]
fn test_filter_repo_target() {
    // Mixed-target slice: only the repo workflow should survive the "repo" filter.
    let defs = [
        make_repo_workflow("repo-wf"),
        make_worktree_workflow("wt-wf"),
    ];
    let filter = "repo";
    let filtered: Vec<_> = defs
        .iter()
        .filter(|d| d.targets.iter().any(|t| t == filter))
        .collect();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "repo-wf");
}

#[test]
fn test_filter_worktree_target() {
    // Mixed-target slice: only the two worktree workflows should survive the "worktree" filter.
    let defs = [
        make_repo_workflow("repo-wf"),
        make_worktree_workflow("wt-wf-1"),
        make_worktree_workflow("wt-wf-2"),
    ];
    let filter = "worktree";
    let filtered: Vec<_> = defs
        .iter()
        .filter(|d| d.targets.iter().any(|t| t == filter))
        .collect();
    assert_eq!(filtered.len(), 2);
    assert!(filtered.iter().all(|d| d.name.starts_with("wt-wf")));
}

#[test]
fn test_cancel_run_not_found() {
    let conn = setup_db();

    let result = crate::workflow::cancel_run(&conn, "nonexistent-id", "reason");
    assert!(result.is_err(), "cancelling a nonexistent run should fail");
}

/// `fail_workflow_run` marks the workflow run as failed and returns the parent run ID.
/// Callers should handle updating the parent agent run separately.
#[test]
fn test_fail_workflow_run_returns_parent_id() {
    let conn = setup_db();
    let agent_mgr = AgentManager::new(&conn);

    let parent_run = agent_mgr
        .create_run(Some("w1"), "workflow parent", None)
        .unwrap();
    let wf_run = crate::workflow::create_workflow_run(
        &conn,
        "wf",
        Some("w1"),
        &parent_run.id,
        false,
        "manual",
        None,
    )
    .unwrap();

    let returned_parent_id =
        crate::workflow::fail_workflow_run(&conn, &wf_run.id, "engine panic").unwrap();
    assert_eq!(returned_parent_id, parent_run.id);

    // Workflow run should be marked as failed
    let updated_wf = crate::workflow::get_workflow_run(&conn, &wf_run.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated_wf.status, WorkflowRunStatus::Failed);
    assert_eq!(updated_wf.result_summary.as_deref(), Some("engine panic"));

    // Parent agent run update is handled separately by caller
    let updated_parent = agent_mgr.get_run(&parent_run.id).unwrap().unwrap();
    assert_eq!(
        updated_parent.status,
        crate::agent::status::AgentRunStatus::Running
    );

    // Now caller can update parent separately
    agent_mgr
        .update_run_failed(&returned_parent_id, "engine panic")
        .unwrap();
    let final_parent = agent_mgr.get_run(&parent_run.id).unwrap().unwrap();
    assert_eq!(
        final_parent.status,
        crate::agent::status::AgentRunStatus::Failed
    );
}

// ── list_active_workflow_runs_for_repo ───────────────────────────────────

#[test]
fn test_list_active_workflow_runs_for_repo_includes_worktree_runs() {
    // Runs linked to a worktree whose repo_id = r1 must appear.
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1"); // w1 belongs to r1
    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Pending],
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&run.id.as_str()), "worktree run must appear");
}

#[test]
fn test_list_active_workflow_runs_for_repo_includes_repo_targeted_runs() {
    // Runs with repo_id = r1 set directly must appear.
    let conn = setup_db();
    let run = create_repo_run(&conn, "r1");
    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Pending],
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&run.id.as_str()),
        "repo-targeted run must appear"
    );
}

#[test]
fn test_list_active_workflow_runs_for_repo_excludes_other_repo() {
    // Runs belonging to r2 must not appear when querying r1.
    let conn = setup_db();
    let _r2_wt_run = create_worktree_run(&conn, "w3"); // w3 belongs to r2
    let _r2_repo_run = create_repo_run(&conn, "r2");
    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Pending],
    )
    .unwrap();
    assert!(runs.is_empty(), "r1 query must not return r2 runs");
}

#[test]
fn test_list_active_workflow_runs_for_repo_inactive_worktree_excluded() {
    // Runs linked to a merged worktree must not appear.
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
        .unwrap();
    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Pending],
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&run.id.as_str()),
        "run linked to a merged worktree must not appear"
    );
}

#[test]
fn test_list_active_workflow_runs_for_repo_empty_slice_defaults_to_active() {
    // Empty status slice defaults to [pending, running, waiting]; completed must not appear.
    let conn = setup_db();

    let pending = create_repo_run(&conn, "r1");
    let completed = create_repo_run(&conn, "r1");
    crate::workflow::update_workflow_status(
        &conn,
        &completed.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_active_workflow_runs_for_repo(&conn, "r1", &[]).unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&pending.id.as_str()),
        "pending run must appear"
    );
    assert!(
        !ids.contains(&completed.id.as_str()),
        "completed run must not appear"
    );
}

#[test]
fn test_list_active_workflow_runs_for_repo_explicit_status_filter() {
    // Only runs with the requested status should appear.
    let conn = setup_db();

    let pending = create_repo_run(&conn, "r1");
    let running = create_repo_run(&conn, "r1");
    crate::workflow::update_workflow_status(
        &conn,
        &running.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Running],
    )
    .unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();

    assert!(
        ids.contains(&running.id.as_str()),
        "running run must appear"
    );
    assert!(
        !ids.contains(&pending.id.as_str()),
        "pending run must not appear"
    );
}

#[test]
fn test_list_active_workflow_runs_for_repo_distinct_no_duplicates() {
    // A run matching both join paths (repo_id = r1 AND worktree belongs to r1) must appear once.
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    crate::workflow::create_workflow_run_with_targets(
        &conn,
        "wf",
        Some("w1"),
        None,
        Some("r1"),
        &parent_id,
        false,
        "manual",
        None,
        None,
        None,
    )
    .unwrap();
    let runs = crate::workflow::list_active_workflow_runs_for_repo(
        &conn,
        "r1",
        &[WorkflowRunStatus::Pending],
    )
    .unwrap();
    assert_eq!(
        runs.len(),
        1,
        "run matching both join paths must appear exactly once"
    );
}

// ── helpers shared by analytics query tests ──────────────────────────────────

fn create_named_worktree_run(
    conn: &rusqlite::Connection,
    wt_id: &str,
    wf_name: &str,
) -> ConductorWorkflowRun {
    let parent_id = make_parent_id(conn, wt_id);
    crate::workflow::create_workflow_run(
        conn,
        wf_name,
        Some(wt_id),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap()
}

fn create_named_repo_run(
    conn: &rusqlite::Connection,
    repo_id: &str,
    wf_name: &str,
) -> ConductorWorkflowRun {
    let parent_id = make_parent_id(conn, "w1");
    crate::workflow::create_workflow_run_with_targets(
        conn,
        wf_name,
        None,
        None,
        Some(repo_id),
        &parent_id,
        false,
        "manual",
        None,
        None,
        None,
    )
    .unwrap()
}

fn complete_with_metrics(conn: &rusqlite::Connection, run_id: &str, input: i64, output: i64) {
    crate::workflow::update_workflow_status(conn, run_id, WorkflowRunStatus::Completed, None, None)
        .unwrap();
    crate::workflow::persist_workflow_metrics(
        conn, run_id, input, output, 0, 0, 1, 0.0, 1000, None,
    )
    .unwrap();
}

// ── get_workflow_token_aggregates ─────────────────────────────────────────────

#[test]
fn test_token_aggregates_empty_when_no_completed_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_token_aggregates_excludes_non_terminal_runs() {
    let conn = setup_db();

    // pending run — should never appear
    create_named_worktree_run(&conn, "w1", "wf-a");

    // running run — should never appear
    let running = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &running.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();
    // pending and running are not terminal — they are excluded
    assert!(result.is_empty());
}

#[test]
fn test_token_aggregates_includes_completed_without_tokens() {
    let conn = setup_db();

    // completed run with no token data — terminal, so it appears with 0 token averages
    let completed_no_tokens = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &completed_no_tokens.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].workflow_name, "wf-a");
    assert_eq!(result[0].run_count, 1);
    assert!((result[0].avg_input - 0.0).abs() < 0.01);
    assert!((result[0].success_rate - 100.0).abs() < 0.01);
}

#[test]
fn test_token_aggregates_includes_failed_runs() {
    let conn = setup_db();

    // one completed + one failed — both are terminal
    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "wf-a").id,
        100,
        200,
    );
    let failed = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &failed.id,
        WorkflowRunStatus::Failed,
        None,
        None,
    )
    .unwrap();

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].run_count, 2);
    // token averages come from completed runs only
    assert!((result[0].avg_input - 100.0).abs() < 0.01);
    // 1 of 2 completed → 50% success rate
    assert!((result[0].success_rate - 50.0).abs() < 0.01);
}

#[test]
fn test_token_aggregates_groups_and_averages() {
    let conn = setup_db();

    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "wf-a").id,
        100,
        200,
    );
    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "wf-a").id,
        300,
        400,
    );
    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "wf-b").id,
        50,
        50,
    );

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();

    assert_eq!(result.len(), 2);
    // wf-a has higher avg total (200+300=500 avg), wf-b has 100 avg — ordered desc
    assert_eq!(result[0].workflow_name, "wf-a");
    assert_eq!(result[0].run_count, 2);
    assert!((result[0].avg_input - 200.0).abs() < 0.01);
    assert!((result[0].avg_output - 300.0).abs() < 0.01);

    assert_eq!(result[1].workflow_name, "wf-b");
    assert_eq!(result[1].run_count, 1);
    assert!((result[1].avg_input - 50.0).abs() < 0.01);
}

#[test]
fn test_token_aggregates_repo_filter_some() {
    let conn = setup_db();

    // r1 run — use create_named_repo_run so repo_id is set directly (worktree runs have repo_id NULL)
    complete_with_metrics(
        &conn,
        &create_named_repo_run(&conn, "r1", "wf-a").id,
        100,
        200,
    );
    // r2 run
    complete_with_metrics(
        &conn,
        &create_named_repo_run(&conn, "r2", "wf-a").id,
        999,
        999,
    );

    let result = crate::workflow::get_workflow_token_aggregates(&conn, Some("r1")).unwrap();

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].workflow_name, "wf-a");
    assert!((result[0].avg_input - 100.0).abs() < 0.01);
}

#[test]
fn test_token_aggregates_repo_filter_none_includes_all() {
    let conn = setup_db();

    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "wf-a").id,
        100,
        200,
    );
    complete_with_metrics(
        &conn,
        &create_named_repo_run(&conn, "r2", "wf-b").id,
        50,
        50,
    );

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();

    assert_eq!(result.len(), 2);
}

#[test]
fn test_token_aggregates_ordered_by_total_desc() {
    let conn = setup_db();

    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "low-wf").id,
        10,
        10,
    );
    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "high-wf").id,
        500,
        500,
    );
    complete_with_metrics(
        &conn,
        &create_named_worktree_run(&conn, "w1", "mid-wf").id,
        100,
        100,
    );

    let result = crate::workflow::get_workflow_token_aggregates(&conn, None).unwrap();

    assert_eq!(result[0].workflow_name, "high-wf");
    assert_eq!(result[1].workflow_name, "mid-wf");
    assert_eq!(result[2].workflow_name, "low-wf");
}

// ── get_workflow_token_trend ──────────────────────────────────────────────────

#[test]
fn test_token_trend_empty_for_unknown_workflow() {
    let conn = setup_db();
    let result =
        crate::workflow::get_workflow_token_trend(&conn, "no-such-wf", TimeGranularity::Daily)
            .unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_token_trend_excludes_non_completed_and_null_token_runs() {
    let conn = setup_db();

    // pending — excluded
    create_named_worktree_run(&conn, "w1", "trend-wf");

    // completed but no tokens — excluded
    let no_tokens = create_named_worktree_run(&conn, "w1", "trend-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &no_tokens.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_token_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_token_trend_daily_granularity() {
    let conn = setup_db();

    let run1 = create_named_worktree_run(&conn, "w1", "trend-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "trend-wf");
    complete_with_metrics(&conn, &run1.id, 100, 200);
    complete_with_metrics(&conn, &run2.id, 50, 80);

    // Force both runs onto the same specific day
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-15T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-15T18:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_token_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].period, "2024-03-15");
    assert_eq!(result[0].total_input, 150);
    assert_eq!(result[0].total_output, 280);
}

#[test]
fn test_token_trend_daily_multiple_periods_ordered_desc() {
    let conn = setup_db();

    let run1 = create_named_worktree_run(&conn, "w1", "trend-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "trend-wf");
    complete_with_metrics(&conn, &run1.id, 100, 200);
    complete_with_metrics(&conn, &run2.id, 50, 80);

    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-14T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-15T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_token_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();

    assert_eq!(result.len(), 2);
    // ordered DESC — newer period first
    assert_eq!(result[0].period, "2024-03-15");
    assert_eq!(result[1].period, "2024-03-14");
}

#[test]
fn test_token_trend_weekly_granularity() {
    let conn = setup_db();

    let run1 = create_named_worktree_run(&conn, "w1", "trend-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "trend-wf");
    complete_with_metrics(&conn, &run1.id, 100, 200);
    complete_with_metrics(&conn, &run2.id, 50, 80);

    // Both in same ISO week (2024-W11)
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-11T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-13T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_token_trend(&conn, "trend-wf", TimeGranularity::Weekly)
            .unwrap();

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].period, "2024-11");
    assert_eq!(result[0].total_input, 150);
    assert_eq!(result[0].total_output, 280);
}

// ── get_step_token_heatmap ────────────────────────────────────────────────────

#[test]
fn test_step_heatmap_empty_for_unknown_workflow() {
    let conn = setup_db();
    let result = crate::workflow::get_step_token_heatmap(&conn, "no-such-wf", 10).unwrap();
    assert!(result.is_empty());
}

// Insert a stub agent_run with token data and return its id.
fn insert_agent_run_with_tokens(
    conn: &rusqlite::Connection,
    id: &str,
    input: i64,
    output: i64,
    cache_read: i64,
) {
    conn.execute(
        "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, \
         input_tokens, output_tokens, cache_read_input_tokens) \
         VALUES (:id, 'w1', 'test', 'completed', '2024-01-01T00:00:00Z', :input, :output, :cache_read)",
        rusqlite::named_params! { ":id": id, ":input": input, ":output": output, ":cache_read": cache_read },
    )
    .unwrap();
}

// Insert a workflow_run_step linking a workflow run to an agent run.
fn insert_workflow_step(
    conn: &rusqlite::Connection,
    step_id: &str,
    run_id: &str,
    step_name: &str,
    position: i64,
    child_run_id: &str,
) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, child_run_id) \
         VALUES (:step_id, :run_id, :step_name, 'actor', :position, :child_run_id)",
        rusqlite::named_params! { ":step_id": step_id, ":run_id": run_id, ":step_name": step_name, ":position": position, ":child_run_id": child_run_id },
    )
    .unwrap();
}

#[test]
fn test_step_heatmap_basic_per_step_averages() {
    let conn = setup_db();

    // Two completed runs of "heat-wf", each with a step "step-a"
    let run1 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "heat-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run1.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(
        &conn,
        &run2.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    insert_agent_run_with_tokens(&conn, "ar-r1-a", 100, 200, 10);
    insert_agent_run_with_tokens(&conn, "ar-r2-a", 200, 400, 20);

    insert_workflow_step(&conn, "s1", &run1.id, "step-a", 0, "ar-r1-a");
    insert_workflow_step(&conn, "s2", &run2.id, "step-a", 0, "ar-r2-a");

    let result = crate::workflow::get_step_token_heatmap(&conn, "heat-wf", 10).unwrap();

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].step_name, "step-a");
    assert_eq!(result[0].run_count, 2);
    assert!((result[0].avg_input - 150.0).abs() < 0.01);
    assert!((result[0].avg_output - 300.0).abs() < 0.01);
    assert!((result[0].avg_cache_read - 15.0).abs() < 0.01);
}

#[test]
fn test_step_heatmap_limit_runs_respected() {
    let conn = setup_db();

    // Create 3 completed runs; limit_runs=2 should only count the 2 most recent.
    let run1 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run3 = create_named_worktree_run(&conn, "w1", "heat-wf");

    for r in [&run1, &run2, &run3] {
        crate::workflow::update_workflow_status(
            &conn,
            &r.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
    }

    // Force started_at so ordering is deterministic: run1 oldest, run3 newest
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-01T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-02T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-03T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run3.id },
    )
    .unwrap();

    // run1 (oldest, excluded by limit): 999 tokens — should NOT affect avg
    insert_agent_run_with_tokens(&conn, "ar-old", 999, 999, 0);
    insert_workflow_step(&conn, "s-old", &run1.id, "step-a", 0, "ar-old");

    // run2 and run3 (the 2 most recent): 100 and 200 tokens
    insert_agent_run_with_tokens(&conn, "ar-r2", 100, 100, 0);
    insert_agent_run_with_tokens(&conn, "ar-r3", 200, 200, 0);
    insert_workflow_step(&conn, "s-r2", &run2.id, "step-a", 0, "ar-r2");
    insert_workflow_step(&conn, "s-r3", &run3.id, "step-a", 0, "ar-r3");

    let result = crate::workflow::get_step_token_heatmap(&conn, "heat-wf", 2).unwrap();

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].step_name, "step-a");
    assert_eq!(result[0].run_count, 2);
    // avg of 100 and 200 = 150, NOT 433 (which would include run1's 999)
    assert!((result[0].avg_input - 150.0).abs() < 0.01);
}

#[test]
fn test_step_heatmap_ordered_by_avg_total_tokens_desc() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "heat-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    // step-high: 500+500 = 1000 total; step-low: 10+10 = 20 total
    insert_agent_run_with_tokens(&conn, "ar-high", 500, 500, 0);
    insert_agent_run_with_tokens(&conn, "ar-low", 10, 10, 0);
    insert_workflow_step(&conn, "s-high", &run.id, "step-high", 0, "ar-high");
    insert_workflow_step(&conn, "s-low", &run.id, "step-low", 1, "ar-low");

    let result = crate::workflow::get_step_token_heatmap(&conn, "heat-wf", 10).unwrap();

    assert_eq!(result.len(), 2);
    assert_eq!(result[0].step_name, "step-high");
    assert_eq!(result[1].step_name, "step-low");
}

// ── get_run_metrics ────────────────────────────────────────────────────────────

#[test]
fn test_run_metrics_empty_when_no_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_run_metrics(&conn, "no-such-wf", 30).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_run_metrics_excludes_non_completed_runs() {
    let conn = setup_db();

    // pending — should not appear
    create_named_worktree_run(&conn, "w1", "metrics-wf");

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_run_metrics_returns_completed_run_data() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run.id, 100, 200, 0, 0, 1, 0.0, 5000, None)
        .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].input_tokens, Some(100));
    assert_eq!(result[0].output_tokens, Some(200));
    assert_eq!(result[0].duration_ms, Some(5000));
    assert!(!result[0].run_id.is_empty());
    assert!(!result[0].started_at.is_empty());
}

#[test]
fn test_run_metrics_filters_by_workflow_name() {
    let conn = setup_db();

    let run_a = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &run_a.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run_a.id, 100, 200, 0, 0, 1, 0.0, 1000, None)
        .unwrap();

    let run_b = create_named_worktree_run(&conn, "w1", "wf-b");
    crate::workflow::update_workflow_status(
        &conn,
        &run_b.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run_b.id, 999, 999, 0, 0, 1, 0.0, 9999, None)
        .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "wf-a", 30).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].input_tokens, Some(100));
    assert!(!result[0].run_id.is_empty());
    assert!(!result[0].started_at.is_empty());
}

#[test]
fn test_run_metrics_excludes_null_metric_runs() {
    let conn = setup_db();

    // All-null run: completed but no metrics persisted — should be excluded
    let null_run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &null_run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    // Duration-only run: set total_duration_ms but leave tokens null — should be included
    let dur_run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &dur_run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET total_duration_ms = 3000 WHERE id = :id",
        rusqlite::named_params! { ":id": dur_run.id },
    )
    .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert_eq!(result.len(), 1, "all-null run should be excluded");
    assert_eq!(result[0].run_id, dur_run.id);
    assert_eq!(result[0].duration_ms, Some(3000));
    assert_eq!(result[0].input_tokens, None);
    assert_eq!(result[0].output_tokens, None);
}

#[test]
fn test_run_metrics_excludes_zero_metric_runs() {
    let conn = setup_db();

    // All-zero run: completed with metrics all set to 0 — should be excluded
    let zero_run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &zero_run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &zero_run.id, 0, 0, 0, 0, 0, 0.0, 0, None)
        .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert!(result.is_empty(), "all-zero metric run should be excluded");
}

#[test]
fn test_run_metrics_includes_partial_nonzero_run() {
    let conn = setup_db();

    // Zero tokens but nonzero duration — should be included
    let run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run.id, 0, 0, 0, 0, 1, 0.0, 2500, None)
        .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert_eq!(
        result.len(),
        1,
        "run with nonzero duration should be included"
    );
    assert_eq!(result[0].duration_ms, Some(2500));
    assert_eq!(result[0].input_tokens, Some(0));
    assert_eq!(result[0].output_tokens, Some(0));
}

#[test]
fn test_run_metrics_includes_worktree_and_repo_id() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "metrics-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run.id, 100, 200, 0, 0, 1, 0.0, 5000, None)
        .unwrap();

    let result = crate::workflow::get_run_metrics(&conn, "metrics-wf", 30).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].worktree_id.as_deref(), Some("w1"));
    // repo_id is null when created via create_named_worktree_run (worktree context)
    assert_eq!(result[0].repo_id, None);
}

// ── get_workflow_failure_rate_trend ────────────────────────────────────────────

#[test]
fn test_failure_rate_trend_empty_when_no_terminal_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_workflow_failure_rate_trend(
        &conn,
        "no-such-wf",
        TimeGranularity::Daily,
    )
    .unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_failure_rate_trend_excludes_non_terminal_runs() {
    let conn = setup_db();

    // pending run — should not appear
    create_named_worktree_run(&conn, "w1", "trend-wf");

    // running run — should not appear
    let running = create_named_worktree_run(&conn, "w1", "trend-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &running.id,
        WorkflowRunStatus::Running,
        None,
        None,
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_failure_rate_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_failure_rate_trend_completed_only_period() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "trend-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    // Pin started_at to a known date so period is deterministic
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-15T10:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run.id },
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_failure_rate_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].period, "2024-03-15");
    assert_eq!(result[0].total_runs, 1);
    assert_eq!(result[0].failed_runs, 0);
    assert!((result[0].success_rate - 100.0).abs() < 0.01);
}

#[test]
fn test_failure_rate_trend_mixed_completed_and_failed() {
    let conn = setup_db();

    // 2 completed + 1 failed all on the same day → success_rate = 66.67%
    for _ in 0..2 {
        let run = create_named_worktree_run(&conn, "w1", "trend-wf");
        crate::workflow::update_workflow_status(
            &conn,
            &run.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET started_at = '2024-03-15T10:00:00Z' WHERE id = :id",
            rusqlite::named_params! { ":id": run.id },
        )
        .unwrap();
    }
    let failed = create_named_worktree_run(&conn, "w1", "trend-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &failed.id,
        WorkflowRunStatus::Failed,
        None,
        None,
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-03-15T12:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": failed.id },
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_failure_rate_trend(&conn, "trend-wf", TimeGranularity::Daily)
            .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_runs, 3);
    assert_eq!(result[0].failed_runs, 1);
    // 2 completed / 3 total × 100 = 66.67
    assert!((result[0].success_rate - 66.666_666).abs() < 0.01);
}

#[test]
fn test_failure_rate_trend_filters_by_workflow_name() {
    let conn = setup_db();

    let run_a = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &run_a.id,
        WorkflowRunStatus::Failed,
        None,
        None,
    )
    .unwrap();

    let run_b = create_named_worktree_run(&conn, "w1", "wf-b");
    crate::workflow::update_workflow_status(
        &conn,
        &run_b.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    let result =
        crate::workflow::get_workflow_failure_rate_trend(&conn, "wf-a", TimeGranularity::Daily)
            .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].failed_runs, 1);
    assert!((result[0].success_rate - 0.0).abs() < 0.01);
}

#[test]
fn test_failure_rate_trend_weekly_granularity() {
    let conn = setup_db();

    // Two runs on the same ISO week but different days → single period row
    for ts in ["2024-03-11T00:00:00Z", "2024-03-13T00:00:00Z"] {
        let run = create_named_worktree_run(&conn, "w1", "trend-wf");
        crate::workflow::update_workflow_status(
            &conn,
            &run.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET started_at = :ts WHERE id = :id",
            rusqlite::named_params! { ":ts": ts, ":id": run.id },
        )
        .unwrap();
    }

    let result = crate::workflow::get_workflow_failure_rate_trend(
        &conn,
        "trend-wf",
        TimeGranularity::Weekly,
    )
    .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_runs, 2);
}

// ── get_step_failure_heatmap ───────────────────────────────────────────────────

// Helper: insert a workflow_run_step with an explicit status (no child_run_id required).
fn insert_step_with_status(
    conn: &rusqlite::Connection,
    step_id: &str,
    run_id: &str,
    step_name: &str,
    position: i64,
    status: &str,
) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status) \
         VALUES (:step_id, :run_id, :step_name, 'actor', :position, :status)",
        rusqlite::named_params! { ":step_id": step_id, ":run_id": run_id, ":step_name": step_name, ":position": position, ":status": status },
    )
    .unwrap();
}

#[test]
fn test_step_failure_heatmap_empty_when_no_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_step_failure_heatmap(&conn, "no-such-wf", 10).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_step_failure_heatmap_basic_failure_rate() {
    let conn = setup_db();

    // Two terminal runs of "heat-wf"
    let run1 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "heat-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run1.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::update_workflow_status(&conn, &run2.id, WorkflowRunStatus::Failed, None, None)
        .unwrap();

    // step-a completed in run1, failed in run2 → failure_rate = 50%
    insert_step_with_status(&conn, "s1", &run1.id, "step-a", 0, "completed");
    insert_step_with_status(&conn, "s2", &run2.id, "step-a", 0, "failed");

    let result = crate::workflow::get_step_failure_heatmap(&conn, "heat-wf", 10).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].step_name, "step-a");
    assert_eq!(result[0].total_executions, 2);
    assert_eq!(result[0].failed_executions, 1);
    assert!((result[0].failure_rate - 50.0).abs() < 0.01);
}

#[test]
fn test_step_failure_heatmap_excludes_pending_and_skipped_steps() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "heat-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    // pending and skipped steps must not appear in results
    insert_step_with_status(&conn, "s-pending", &run.id, "step-a", 0, "pending");
    insert_step_with_status(&conn, "s-skipped", &run.id, "step-b", 1, "skipped");
    // only this completed step should show up
    insert_step_with_status(&conn, "s-done", &run.id, "step-c", 2, "completed");

    let result = crate::workflow::get_step_failure_heatmap(&conn, "heat-wf", 10).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].step_name, "step-c");
}

#[test]
fn test_step_failure_heatmap_limit_runs_respected() {
    let conn = setup_db();

    // 3 completed runs; oldest should be excluded by limit_runs=2
    let run1 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "heat-wf");
    let run3 = create_named_worktree_run(&conn, "w1", "heat-wf");
    for r in [&run1, &run2, &run3] {
        crate::workflow::update_workflow_status(
            &conn,
            &r.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
    }

    // Force deterministic ordering: run1 oldest, run3 newest
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-01T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-02T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-03T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run3.id },
    )
    .unwrap();

    // run1 (oldest, excluded): step-a failed — should NOT inflate failure rate
    insert_step_with_status(&conn, "s-old", &run1.id, "step-a", 0, "failed");
    // run2 and run3 (the 2 most recent): step-a completed
    insert_step_with_status(&conn, "s-r2", &run2.id, "step-a", 0, "completed");
    insert_step_with_status(&conn, "s-r3", &run3.id, "step-a", 0, "completed");

    let result = crate::workflow::get_step_failure_heatmap(&conn, "heat-wf", 2).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_executions, 2);
    assert_eq!(result[0].failed_executions, 0);
    assert!((result[0].failure_rate - 0.0).abs() < 0.01);
}

#[test]
fn test_step_failure_heatmap_ordered_by_failure_rate_desc() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "heat-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();

    // step-never-fails: completed; step-always-fails: failed → second row first
    insert_step_with_status(&conn, "s-ok", &run.id, "step-never-fails", 0, "completed");
    insert_step_with_status(&conn, "s-bad", &run.id, "step-always-fails", 1, "failed");

    let result = crate::workflow::get_step_failure_heatmap(&conn, "heat-wf", 10).unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].step_name, "step-always-fails");
    assert_eq!(result[1].step_name, "step-never-fails");
}

// ── get_step_retry_analytics ──────────────────────────────────────────────────

// Helper: insert a step with an explicit retry_count in addition to status.
fn insert_step_with_retries(
    conn: &rusqlite::Connection,
    step_id: &str,
    run_id: &str,
    step_name: &str,
    position: i64,
    status: &str,
    retry_count: i64,
) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, retry_count) \
         VALUES (:step_id, :run_id, :step_name, 'actor', :position, :status, :retry_count)",
        rusqlite::named_params! { ":step_id": step_id, ":run_id": run_id, ":step_name": step_name, ":position": position, ":status": status, ":retry_count": retry_count },
    )
    .unwrap();
}

#[test]
fn test_step_retry_analytics_empty_when_no_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_step_retry_analytics(&conn, "no-such-wf", 10).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_step_retry_analytics_no_retries() {
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "retry-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    insert_step_with_retries(&conn, "s1", &run.id, "step-a", 0, "completed", 0);

    let result = crate::workflow::get_step_retry_analytics(&conn, "retry-wf", 10).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].step_name, "step-a");
    assert_eq!(result[0].total_executions, 1);
    assert_eq!(result[0].executions_with_retries, 0);
    assert!((result[0].retry_rate - 0.0).abs() < 0.01);
    assert!((result[0].avg_retry_count - 0.0).abs() < 0.01);
    assert!((result[0].retry_success_rate - 0.0).abs() < 0.01);
}

#[test]
fn test_step_retry_analytics_basic() {
    // One step that was retried (retry_count=2) and completed → 100% retry rate, 100% success
    let conn = setup_db();

    let run = create_named_worktree_run(&conn, "w1", "retry-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    insert_step_with_retries(&conn, "s1", &run.id, "step-a", 0, "completed", 2);

    let result = crate::workflow::get_step_retry_analytics(&conn, "retry-wf", 10).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_executions, 1);
    assert_eq!(result[0].executions_with_retries, 1);
    assert!((result[0].retry_rate - 100.0).abs() < 0.01);
    assert!((result[0].avg_retry_count - 2.0).abs() < 0.01);
    assert!((result[0].retry_success_rate - 100.0).abs() < 0.01);
}

#[test]
fn test_step_retry_analytics_mixed() {
    // 4 executions: 1 no-retry-completed, 1 retry-completed, 1 retry-failed, 1 no-retry-failed
    // retry_rate = 2/4 = 50%; retry_success_rate = 1/2 = 50%; avg_retry_count = avg(1,3)/2 = 2.0
    let conn = setup_db();

    for (idx, (wt, rc, status)) in [
        ("w1", 0_i64, "completed"),
        ("w2", 1_i64, "completed"),
        ("w3", 3_i64, "failed"),
        ("w1", 0_i64, "failed"),
    ]
    .iter()
    .enumerate()
    {
        let run = create_named_worktree_run(&conn, wt, "retry-wf");
        let wf_status = if *status == "completed" {
            WorkflowRunStatus::Completed
        } else {
            WorkflowRunStatus::Failed
        };
        crate::workflow::update_workflow_status(&conn, &run.id, wf_status, None, None).unwrap();
        insert_step_with_retries(&conn, &format!("s{idx}"), &run.id, "step-a", 0, status, *rc);
    }

    let result = crate::workflow::get_step_retry_analytics(&conn, "retry-wf", 10).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_executions, 4);
    assert_eq!(result[0].executions_with_retries, 2);
    assert!((result[0].retry_rate - 50.0).abs() < 0.01);
    assert!((result[0].avg_retry_count - 2.0).abs() < 0.01); // (1+3)/2
    assert!((result[0].retry_success_rate - 50.0).abs() < 0.01); // 1 of 2 retried completed
}

#[test]
fn test_step_retry_analytics_limit_runs() {
    let conn = setup_db();

    // 3 runs; oldest (run1) has a retried step — should be excluded by limit_runs=2
    let run1 = create_named_worktree_run(&conn, "w1", "retry-wf");
    let run2 = create_named_worktree_run(&conn, "w1", "retry-wf");
    let run3 = create_named_worktree_run(&conn, "w1", "retry-wf");
    for r in [&run1, &run2, &run3] {
        crate::workflow::update_workflow_status(
            &conn,
            &r.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
    }

    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-01T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run1.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-02T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run2.id },
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET started_at = '2024-01-03T00:00:00Z' WHERE id = :id",
        rusqlite::named_params! { ":id": run3.id },
    )
    .unwrap();

    // oldest run: retried — must be excluded
    insert_step_with_retries(&conn, "s-old", &run1.id, "step-a", 0, "completed", 3);
    // two recent runs: no retries
    insert_step_with_retries(&conn, "s-r2", &run2.id, "step-a", 0, "completed", 0);
    insert_step_with_retries(&conn, "s-r3", &run3.id, "step-a", 0, "completed", 0);

    let result = crate::workflow::get_step_retry_analytics(&conn, "retry-wf", 2).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].total_executions, 2);
    assert_eq!(result[0].executions_with_retries, 0);
    assert!((result[0].retry_rate - 0.0).abs() < 0.01);
}

#[test]
fn test_get_workflow_percentiles_empty() {
    let conn = setup_db();
    let result = crate::workflow::get_workflow_percentiles(&conn, "nonexistent-wf", 30).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_get_workflow_percentiles_no_duration() {
    // A completed run with no duration_ms should be excluded.
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "pct-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    // persist_workflow_metrics with duration 0 — but do NOT set total_duration_ms directly
    // because persist_workflow_metrics sets it. Instead insert a run with NULL duration_ms
    // by completing without calling persist_workflow_metrics.
    let result = crate::workflow::get_workflow_percentiles(&conn, "pct-wf", 30).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_get_workflow_percentiles_single_run() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "pct-wf");
    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(&conn, &run.id, 100, 200, 0, 0, 1, 0.05, 5000, None)
        .unwrap();

    let result = crate::workflow::get_workflow_percentiles(&conn, "pct-wf", 30).unwrap();
    assert!(result.is_some());
    let p = result.unwrap();
    assert_eq!(p.run_count, 1);
    // With a single run, all percentiles collapse to that run's value.
    assert!(p.p50_duration_ms.is_some());
    assert!((p.p50_duration_ms.unwrap() - 5000.0).abs() < 1.0);
    assert!(p.p95_duration_ms.is_some());
}

#[test]
fn test_get_workflow_percentiles_multi_run() {
    let conn = setup_db();

    // Insert 10 runs with durations 1000, 2000, …, 10000 ms
    for i in 1..=10u64 {
        let run = create_named_worktree_run(&conn, "w1", "pct-wf");
        crate::workflow::update_workflow_status(
            &conn,
            &run.id,
            WorkflowRunStatus::Completed,
            None,
            None,
        )
        .unwrap();
        crate::workflow::persist_workflow_metrics(
            &conn,
            &run.id,
            (i * 100) as i64,
            (i * 50) as i64,
            0,
            0,
            1,
            (i as f64) * 0.01,
            (i * 1000) as i64,
            None,
        )
        .unwrap();
    }

    let result = crate::workflow::get_workflow_percentiles(&conn, "pct-wf", 30).unwrap();
    assert!(result.is_some());
    let p = result.unwrap();
    assert_eq!(p.run_count, 10);
    // P50 should be around the median (5000–6000 ms range)
    assert!(p.p50_duration_ms.is_some());
    let p50 = p.p50_duration_ms.unwrap();
    assert!((4000.0..=7000.0).contains(&p50), "p50={p50}");
    // P99 should be near the top
    assert!(p.p99_duration_ms.is_some());
    let p99 = p.p99_duration_ms.unwrap();
    assert!(p99 >= 8000.0, "p99={p99}");
    // Cost and token percentiles should also be present
    assert!(p.p50_cost_usd.is_some());
    assert!(p.p50_total_tokens.is_some());
}

#[test]
fn test_get_workflow_percentiles_excludes_other_workflows() {
    let conn = setup_db();

    let run_a = create_named_worktree_run(&conn, "w1", "wf-a");
    crate::workflow::update_workflow_status(
        &conn,
        &run_a.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(
        &conn, &run_a.id, 100, 200, 0, 0, 1, 0.10, 5000, None,
    )
    .unwrap();

    let run_b = create_named_worktree_run(&conn, "w1", "wf-b");
    crate::workflow::update_workflow_status(
        &conn,
        &run_b.id,
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    crate::workflow::persist_workflow_metrics(
        &conn, &run_b.id, 999, 999, 0, 0, 1, 9.99, 99000, None,
    )
    .unwrap();

    let result = crate::workflow::get_workflow_percentiles(&conn, "wf-a", 30).unwrap();
    assert!(result.is_some());
    let p = result.unwrap();
    assert_eq!(p.run_count, 1);
    assert!((p.p50_duration_ms.unwrap() - 5000.0).abs() < 1.0);
}

// ─── get_gate_analytics ────────────────────────────────────────────────────

/// Helper: insert a terminal gate step with explicit started_at / ended_at so
/// the julianday wait calculation is deterministic.
#[allow(clippy::too_many_arguments)]
fn insert_terminal_gate_step(
    conn: &rusqlite::Connection,
    step_id: &str,
    run_id: &str,
    step_name: &str,
    status: &str, // "completed" or "failed"
    started_at: &str,
    ended_at: &str,
    feedback: Option<&str>,
) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, gate_type, status, started_at, ended_at, gate_feedback) \
         VALUES (:step_id, :run_id, :step_name, 'gate', 0, 'human_approval', :status, :started_at, :ended_at, :feedback)",
        rusqlite::named_params! { ":step_id": step_id, ":run_id": run_id, ":step_name": step_name, ":status": status, ":started_at": started_at, ":ended_at": ended_at, ":feedback": feedback },
    )
    .unwrap();
}

#[test]
fn test_get_gate_analytics_empty() {
    let conn = setup_db();
    let result = crate::workflow::get_gate_analytics(&conn, "no-such-wf", 30).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_get_gate_analytics_single_approved() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "gate-wf");

    // approved gate: 10 000 ms wait (started 10 s before ended)
    insert_terminal_gate_step(
        &conn,
        "gs1",
        &run.id,
        "approve",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:10Z", // 10 s = 10 000 ms
        Some("lgtm"),
    );

    let rows = crate::workflow::get_gate_analytics(&conn, "gate-wf", 30).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.step_name, "approve");
    assert_eq!(row.total_gate_hits, 1);
    assert_eq!(row.approved_count, 1);
    assert_eq!(row.rejected_count, 0);
    assert!(
        (row.approval_rate - 100.0).abs() < 0.001,
        "approval_rate={}",
        row.approval_rate
    );
    // avg_wait_ms should be ~10 000
    assert!(row.avg_wait_ms.is_some());
    let avg = row.avg_wait_ms.unwrap();
    assert!((avg - 10_000.0).abs() < 1.0, "avg_wait_ms={avg}");
    // p50 and p95 should also resolve to the single row's wait
    assert!(row.p50_wait_ms.is_some());
    assert!(row.p95_wait_ms.is_some());
    // feedback length should reflect "lgtm" (4 chars)
    assert!(row.avg_feedback_length.is_some());
    assert!((row.avg_feedback_length.unwrap() - 4.0).abs() < 0.001);
}

#[test]
fn test_get_gate_analytics_approved_and_rejected() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "mixed-wf");

    // 2 approved + 1 rejected → approval_rate = 2/3 * 100 ≈ 66.67
    insert_terminal_gate_step(
        &conn,
        "g1",
        &run.id,
        "review",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:10Z",
        None,
    );
    insert_terminal_gate_step(
        &conn,
        "g2",
        &run.id,
        "review",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:20Z",
        None,
    );
    insert_terminal_gate_step(
        &conn,
        "g3",
        &run.id,
        "review",
        "failed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:30Z",
        None,
    );

    let rows = crate::workflow::get_gate_analytics(&conn, "mixed-wf", 30).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.total_gate_hits, 3);
    assert_eq!(row.approved_count, 2);
    assert_eq!(row.rejected_count, 1);
    let expected_rate = 2.0 / 3.0 * 100.0;
    assert!(
        (row.approval_rate - expected_rate).abs() < 0.01,
        "approval_rate={} expected≈{expected_rate}",
        row.approval_rate
    );
}

#[test]
fn test_get_gate_analytics_multiple_step_names() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "multi-step-wf");

    insert_terminal_gate_step(
        &conn,
        "g1",
        &run.id,
        "gate-a",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:05Z",
        None,
    );
    insert_terminal_gate_step(
        &conn,
        "g2",
        &run.id,
        "gate-b",
        "failed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:15Z",
        None,
    );

    let rows = crate::workflow::get_gate_analytics(&conn, "multi-step-wf", 30).unwrap();
    assert_eq!(rows.len(), 2);
    let names: Vec<&str> = rows.iter().map(|r| r.step_name.as_str()).collect();
    assert!(names.contains(&"gate-a"), "gate-a missing from {names:?}");
    assert!(names.contains(&"gate-b"), "gate-b missing from {names:?}");
}

#[test]
fn test_get_gate_analytics_excludes_other_workflow() {
    let conn = setup_db();
    let run_a = create_named_worktree_run(&conn, "w1", "wf-a");
    let run_b = create_named_worktree_run(&conn, "w1", "wf-b");

    insert_terminal_gate_step(
        &conn,
        "g1",
        &run_a.id,
        "gate",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:10Z",
        None,
    );
    insert_terminal_gate_step(
        &conn,
        "g2",
        &run_b.id,
        "gate",
        "completed",
        "2026-04-06T10:00:00Z",
        "2026-04-06T10:00:10Z",
        None,
    );

    let rows = crate::workflow::get_gate_analytics(&conn, "wf-a", 30).unwrap();
    assert_eq!(rows.len(), 1, "must only return rows for wf-a");
}

#[test]
fn test_get_gate_analytics_excludes_waiting_steps() {
    // Steps still in 'waiting' status must not be counted (only terminal ones count).
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "wait-wf");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approval", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let rows = crate::workflow::get_gate_analytics(&conn, "wait-wf", 30).unwrap();
    assert!(
        rows.is_empty(),
        "waiting steps must not appear in gate analytics"
    );
}

// ─── get_all_pending_gates ─────────────────────────────────────────────────

#[test]
fn test_get_all_pending_gates_empty() {
    let conn = setup_db();
    let result = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_get_all_pending_gates_returns_waiting_gate() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "pending-wf");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "human-review", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(
        &conn,
        &step_id,
        &GateType::HumanApproval,
        Some("Please review"),
        "1h",
    )
    .unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let rows = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.step_id, step_id);
    assert_eq!(row.step_name, "human-review");
    assert_eq!(row.workflow_name, "pending-wf");
    assert_eq!(row.workflow_run_id, run.id);
    assert_eq!(row.gate_type, "human_approval");
    assert_eq!(row.gate_prompt.as_deref(), Some("Please review"));
    // wait_ms_so_far is computed live; tolerate small negative values from clock skew
    assert!(
        row.wait_ms_so_far > -1000,
        "wait_ms_so_far={}",
        row.wait_ms_so_far
    );
}

#[test]
fn test_get_all_pending_gates_excludes_completed() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "done-wf");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    crate::workflow::approve_gate(&conn, &step_id, "alice", None, None, None).unwrap();

    let rows = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert!(rows.is_empty(), "completed gate must not appear");
}

#[test]
fn test_get_all_pending_gates_excludes_non_gate_steps() {
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "actor-wf");

    // Regular actor step put into waiting — must not appear (gate_type IS NULL).
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "build", "actor", false, 0, 0).unwrap();
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);

    let rows = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert!(rows.is_empty(), "non-gate step must not appear");
}

#[test]
fn test_get_all_pending_gates_cross_workflow() {
    // Pending gates from multiple different workflows should all appear.
    let conn = setup_db();

    let run_a = create_named_worktree_run(&conn, "w1", "wf-alpha");
    let step_a =
        crate::workflow::insert_step(&conn, &run_a.id, "gate-a", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_a, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_a, WorkflowStepStatus::Waiting);

    let run_b = create_named_worktree_run(&conn, "w1", "wf-beta");
    let step_b =
        crate::workflow::insert_step(&conn, &run_b.id, "gate-b", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_b, &GateType::HumanApproval, None, "1h")
        .unwrap();
    set_step_status(&conn, &step_b, WorkflowStepStatus::Waiting);

    let rows = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert_eq!(rows.len(), 2);
    let wf_names: Vec<&str> = rows.iter().map(|r| r.workflow_name.as_str()).collect();
    assert!(wf_names.contains(&"wf-alpha"));
    assert!(wf_names.contains(&"wf-beta"));
}

#[test]
fn test_get_all_pending_gates_null_started_at() {
    // Simulate a legacy row where started_at is NULL (written before the fix).
    // The COALESCE in the query must prevent a rusqlite mapping error.
    let conn = setup_db();
    let run = create_named_worktree_run(&conn, "w1", "legacy-wf");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "legacy-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();
    // Force status to 'waiting' without going through update_step_status_full
    // so that started_at stays NULL (simulating pre-fix rows).
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'waiting' WHERE id = :id",
        rusqlite::named_params! { ":id": step_id },
    )
    .unwrap();

    let rows = crate::workflow::get_all_pending_gates(&conn).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.step_id, step_id);
    // With COALESCE(started_at, now), wait_ms_so_far should be ~0 for a NULL row.
    assert!(
        row.wait_ms_so_far >= 0,
        "wait_ms_so_far={} must be non-negative for NULL started_at",
        row.wait_ms_so_far
    );
}

// ── get_workflow_regression_signals ──────────────────────────────────────────

/// Backdate a run's `started_at` to N days ago (required for time-window filtering).
fn backdate_run(conn: &rusqlite::Connection, run_id: &str, days_ago: i64) {
    conn.execute(
        "UPDATE workflow_runs SET started_at = datetime('now', '-' || :days_ago || ' days') WHERE id = :run_id",
        rusqlite::named_params! { ":days_ago": days_ago, ":run_id": run_id },
    )
    .unwrap();
}

/// Complete a run with specific `duration_ms` and `cost_usd`.
fn complete_with_duration_cost(
    conn: &rusqlite::Connection,
    run_id: &str,
    duration_ms: i64,
    cost_usd: f64,
) {
    crate::workflow::update_workflow_status(conn, run_id, WorkflowRunStatus::Completed, None, None)
        .unwrap();
    crate::workflow::persist_workflow_metrics(
        conn,
        run_id,
        0,
        0,
        0,
        0,
        1,
        cost_usd,
        duration_ms,
        None,
    )
    .unwrap();
}

#[test]
fn test_regression_signals_empty_when_no_runs() {
    let conn = setup_db();
    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_regression_signals_excluded_below_min_recent_runs() {
    let conn = setup_db();

    // 2 recent runs — below min_recent_runs=3, so HAVING clause excludes the workflow.
    for _ in 0..2 {
        let run = create_named_worktree_run(&conn, "w1", "sparse-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, 0.01);
        // stays at "now" — inside the recent window
    }
    // Baseline runs present so INNER JOIN would succeed if HAVING didn't block it.
    for _ in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "sparse-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, 0.01);
        backdate_run(&conn, &run.id, 14);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 3, 7, 30).unwrap();
    assert!(
        result.is_empty(),
        "workflow with only 2 recent runs should be excluded by HAVING min_recent_runs=3"
    );
}

#[test]
fn test_regression_signals_excluded_when_no_baseline() {
    let conn = setup_db();

    // One recent run but zero baseline runs → INNER JOIN produces no match.
    let run = create_named_worktree_run(&conn, "w1", "no-baseline-wf");
    complete_with_duration_cost(&conn, &run.id, 1000, 0.01);

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert!(
        result.is_empty(),
        "workflow with no baseline runs should be excluded by INNER JOIN"
    );
}

#[test]
fn test_regression_signals_no_regression_when_stable() {
    let conn = setup_db();

    // 5 baseline runs: durations [1000..5000] → P75 row 4 (1-indexed) = 4000 ms.
    // (cnt=5: (5*75+99)/100 = 4 in integer division)
    let durations = [1000i64, 2000, 3000, 4000, 5000];
    let costs = [0.01f64, 0.02, 0.03, 0.04, 0.05];

    for (&d, &c) in durations.iter().zip(costs.iter()) {
        let run = create_named_worktree_run(&conn, "w1", "stable-wf");
        complete_with_duration_cost(&conn, &run.id, d, c);
        backdate_run(&conn, &run.id, 14);
    }
    // 5 recent runs with identical metrics → 0% change on all signals.
    for (&d, &c) in durations.iter().zip(costs.iter()) {
        let run = create_named_worktree_run(&conn, "w1", "stable-wf");
        complete_with_duration_cost(&conn, &run.id, d, c);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert_eq!(result.len(), 1);
    let s = &result[0];
    assert_eq!(s.workflow_name, "stable-wf");
    assert!(
        !s.duration_regressed,
        "identical durations should not flag duration regression"
    );
    assert!(
        !s.cost_regressed,
        "identical costs should not flag cost regression"
    );
    assert!(
        !s.failure_rate_regressed,
        "0% failure rate should not flag failure-rate regression"
    );
}

#[test]
fn test_regression_signals_duration_regressed() {
    let conn = setup_db();

    // Baseline P75 duration = 4000 ms: sorted [1000, 2000, 3000, 4000, 5000], row 4 = 4000.
    for &d in &[1000i64, 2000, 3000, 4000, 5000] {
        let run = create_named_worktree_run(&conn, "w1", "slow-wf");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
        backdate_run(&conn, &run.id, 14);
    }
    // Recent P75 duration = 6000 ms: sorted [1000, 2000, 3000, 6000, 7000], row 4 = 6000.
    // pct_change = (6000 - 4000) / 4000 * 100 = 50% > REGRESSION_DURATION_THRESHOLD_PCT (25%).
    for &d in &[1000i64, 2000, 3000, 6000, 7000] {
        let run = create_named_worktree_run(&conn, "w1", "slow-wf");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert_eq!(result.len(), 1);
    let s = &result[0];
    assert!(
        s.duration_regressed,
        "50% P75 duration increase should exceed the 25% threshold"
    );
    assert!(!s.cost_regressed);
    assert!(!s.failure_rate_regressed);
}

#[test]
fn test_regression_signals_cost_regressed() {
    let conn = setup_db();

    // Baseline P75 cost = $0.04: sorted [0.01, 0.02, 0.03, 0.04, 0.05], row 4 = 0.04.
    for &c in &[0.01f64, 0.02, 0.03, 0.04, 0.05] {
        let run = create_named_worktree_run(&conn, "w1", "costly-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, c);
        backdate_run(&conn, &run.id, 14);
    }
    // Recent P75 cost = $0.06: sorted [0.01, 0.02, 0.03, 0.06, 0.07], row 4 = 0.06.
    // pct_change = (0.06 - 0.04) / 0.04 * 100 = 50% > REGRESSION_COST_THRESHOLD_PCT (20%).
    for &c in &[0.01f64, 0.02, 0.03, 0.06, 0.07] {
        let run = create_named_worktree_run(&conn, "w1", "costly-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, c);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert_eq!(result.len(), 1);
    let s = &result[0];
    assert!(!s.duration_regressed);
    assert!(
        s.cost_regressed,
        "50% P75 cost increase should exceed the 20% threshold"
    );
    assert!(!s.failure_rate_regressed);
}

#[test]
fn test_regression_signals_failure_rate_regressed() {
    let conn = setup_db();

    // Baseline: 5 completed runs → failure rate = 0%.
    for _ in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "flaky-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, 0.01);
        backdate_run(&conn, &run.id, 14);
    }
    // Recent: 5 failed runs → failure rate = 100%.
    // change_pp = 100 - 0 = 100 > REGRESSION_FAILURE_RATE_THRESHOLD_PP (5.0).
    for _ in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "flaky-wf");
        crate::workflow::update_workflow_status(
            &conn,
            &run.id,
            WorkflowRunStatus::Failed,
            None,
            None,
        )
        .unwrap();
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert_eq!(result.len(), 1);
    let s = &result[0];
    assert!(!s.duration_regressed);
    assert!(!s.cost_regressed);
    assert!(
        s.failure_rate_regressed,
        "100pp failure-rate increase should exceed the 5pp threshold"
    );
    assert!((s.recent_failure_rate - 100.0).abs() < 0.01);
    assert!((s.baseline_failure_rate - 0.0).abs() < 0.01);
}

#[test]
fn test_regression_signals_excludes_runs_outside_both_windows() {
    let conn = setup_db();

    // Runs backdated 40 days → outside both recent (7 days) and baseline (7–37 days) windows.
    for _ in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "old-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, 0.01);
        backdate_run(&conn, &run.id, 40);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert!(
        result.is_empty(),
        "runs older than both windows (40 days > 7+30=37 days) should be excluded"
    );
}

#[test]
fn test_regression_signals_multiple_workflows_independent() {
    let conn = setup_db();

    // Workflow "wf-alpha": stable — no regression expected.
    for &d in &[1000i64, 2000, 3000, 4000, 5000] {
        let run = create_named_worktree_run(&conn, "w1", "wf-alpha");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
        backdate_run(&conn, &run.id, 14);
    }
    for &d in &[1000i64, 2000, 3000, 4000, 5000] {
        let run = create_named_worktree_run(&conn, "w1", "wf-alpha");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
    }

    // Workflow "wf-beta": duration regressed (baseline P75=4000, recent P75=6000 → +50%).
    for &d in &[1000i64, 2000, 3000, 4000, 5000] {
        let run = create_named_worktree_run(&conn, "w1", "wf-beta");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
        backdate_run(&conn, &run.id, 14);
    }
    for &d in &[1000i64, 2000, 3000, 6000, 7000] {
        let run = create_named_worktree_run(&conn, "w1", "wf-beta");
        complete_with_duration_cost(&conn, &run.id, d, 0.01);
    }

    let result = crate::workflow::get_workflow_regression_signals(&conn, 1, 7, 30).unwrap();
    assert_eq!(result.len(), 2, "both workflows should appear");
    // ORDER BY workflow_name → "wf-alpha" before "wf-beta".
    assert_eq!(result[0].workflow_name, "wf-alpha");
    assert_eq!(result[1].workflow_name, "wf-beta");
    assert!(!result[0].duration_regressed, "wf-alpha should be stable");
    assert!(
        result[1].duration_regressed,
        "wf-beta should have duration regression"
    );
}

// ── get_fan_out_items_checked ownership tests ────────────────────────────────

#[test]
fn test_get_fan_out_items_checked_returns_items_for_correct_run() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();

    let items = crate::workflow::get_fan_out_items_checked(&conn, &run.id, &step_id, None).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].item_id, "t1");
}

#[test]
fn test_get_fan_out_items_checked_rejects_step_from_different_run() {
    let conn = setup_db();

    let run_a = create_worktree_run(&conn, "w1");
    let run_b = create_worktree_run(&conn, "w2");

    // Step belongs to run_a.
    let step_id =
        crate::workflow::insert_step(&conn, &run_a.id, "fan-step", "actor", false, 0, 0).unwrap();

    // Querying with run_b's ID must return WorkflowStepNotInRun.
    let err =
        crate::workflow::get_fan_out_items_checked(&conn, &run_b.id, &step_id, None).unwrap_err();
    assert!(
        matches!(
            err,
            crate::error::ConductorError::WorkflowStepNotInRun { .. }
        ),
        "expected WorkflowStepNotInRun, got: {err:?}"
    );
}

#[test]
fn test_get_fan_out_items_checked_rejects_nonexistent_step() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");

    let err =
        crate::workflow::get_fan_out_items_checked(&conn, &run.id, "nonexistent-step-id", None)
            .unwrap_err();
    assert!(
        matches!(
            err,
            crate::error::ConductorError::WorkflowStepNotFound { .. }
        ),
        "expected WorkflowStepNotFound, got: {err:?}"
    );
}

// ── skip_fan_out_items_by_item_ids tests ─────────────────────────────────────

#[test]
fn test_skip_fan_out_items_by_item_ids_marks_subset_skipped() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();

    // Insert three pending items.
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t2", "TICKET-2").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t3", "TICKET-3").unwrap();

    // Skip only t1 and t3.
    crate::workflow::skip_fan_out_items_by_item_ids(
        &conn,
        &step_id,
        &["t1".to_string(), "t3".to_string()],
    )
    .unwrap();

    let items = crate::workflow::get_fan_out_items(&conn, &step_id, None).unwrap();
    let status_map: std::collections::HashMap<_, _> = items
        .iter()
        .map(|it| (it.item_id.as_str(), it.status.as_str()))
        .collect();

    assert_eq!(status_map["t1"], "skipped");
    assert_eq!(status_map["t2"], "pending");
    assert_eq!(status_map["t3"], "skipped");

    // skipped items must have completed_at set.
    let t1 = items.iter().find(|it| it.item_id == "t1").unwrap();
    assert!(
        t1.completed_at.is_some(),
        "completed_at should be set for skipped item"
    );
}

#[test]
fn test_skip_fan_out_items_by_item_ids_ignores_non_pending() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();

    // Insert one item then mark it running (simulates an in-flight dispatch).
    let fan_item_db_id =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();
    crate::workflow::update_fan_out_item_running(&conn, &fan_item_db_id, "child-run-1").unwrap();

    // Attempting to skip t1 by item_id should not change a running item.
    crate::workflow::skip_fan_out_items_by_item_ids(&conn, &step_id, &["t1".to_string()]).unwrap();

    let items = crate::workflow::get_fan_out_items(&conn, &step_id, None).unwrap();
    assert_eq!(
        items[0].status, "running",
        "running item must not be overwritten by skip"
    );
}

#[test]
fn test_skip_fan_out_items_by_item_ids_empty_list_is_noop() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();

    // Empty slice must be a no-op (not a panic or SQL error).
    crate::workflow::skip_fan_out_items_by_item_ids(&conn, &step_id, &[]).unwrap();

    let items = crate::workflow::get_fan_out_items(&conn, &step_id, None).unwrap();
    assert_eq!(items[0].status, "pending");
}

/// Covers the `Some(status)` branch of [`fan_out::get_fan_out_items`].
/// Most existing call sites pass `None`, so the dynamic-SQL branch that
/// adds `AND status = :status` to the WHERE clause was previously
/// uncovered.
#[test]
fn test_get_fan_out_items_with_status_filter() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();
    let id2 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t2", "TICKET-2").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t3", "TICKET-3").unwrap();
    crate::workflow::update_fan_out_item_running(&conn, &id2, "child-run-2").unwrap();

    // None → all items
    let all = crate::workflow::get_fan_out_items(&conn, &step_id, None).unwrap();
    assert_eq!(all.len(), 3);

    // Some("pending") → only the 2 still-pending items
    let pending = crate::workflow::get_fan_out_items(&conn, &step_id, Some("pending")).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|it| it.status == "pending"));

    // Some("running") → only the 1 dispatched item
    let running = crate::workflow::get_fan_out_items(&conn, &step_id, Some("running")).unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].item_id, "t2");

    // Some("nonexistent-status") → empty result
    let none_match =
        crate::workflow::get_fan_out_items(&conn, &step_id, Some("completed")).unwrap();
    assert!(none_match.is_empty());
}

/// Covers [`fan_out::get_fan_out_items_for_steps`] — empty input shortcut and
/// the multi-step IN-clause / grouping path.
#[test]
fn test_get_fan_out_items_for_steps_groups_by_step_run_id() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_a =
        crate::workflow::insert_step(&conn, &run.id, "fan-a", "actor", false, 0, 0).unwrap();
    let step_b =
        crate::workflow::insert_step(&conn, &run.id, "fan-b", "actor", false, 1, 0).unwrap();
    let step_c =
        crate::workflow::insert_step(&conn, &run.id, "fan-c", "actor", false, 2, 0).unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_a, "ticket", "a1", "TICKET-A1").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_a, "ticket", "a2", "TICKET-A2").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_b, "ticket", "b1", "TICKET-B1").unwrap();

    // Empty input shortcut — no DB query, empty map.
    let empty = crate::workflow::get_fan_out_items_for_steps(&conn, &[]).unwrap();
    assert!(empty.is_empty());

    // Multi-step query: items grouped by step_run_id; step_c (no items) is absent.
    let map =
        crate::workflow::get_fan_out_items_for_steps(&conn, &[&step_a, &step_b, &step_c]).unwrap();
    assert_eq!(map.len(), 2);
    assert_eq!(map[&step_a].len(), 2);
    assert_eq!(map[&step_b].len(), 1);
    assert!(!map.contains_key(&step_c));

    // Items inside each group preserve insert order (ORDER BY step_run_id, id ASC).
    assert_eq!(map[&step_a][0].item_id, "a1");
    assert_eq!(map[&step_a][1].item_id, "a2");
}

// ── get_workflow_spike_baseline ────────────────────────────────────────────

#[test]
fn test_spike_baseline_insufficient_runs_returns_none() {
    // Fewer than 5 completed root runs → None.
    let conn = setup_db();
    for _ in 0..4 {
        let run = create_named_worktree_run(&conn, "w1", "spike-wf");
        complete_with_duration_cost(&conn, &run.id, 1000, 0.10);
    }
    let result = crate::workflow::get_workflow_spike_baseline(&conn, "spike-wf", 30, 5).unwrap();
    assert!(result.is_none(), "should return None with < 5 runs");
}

#[test]
fn test_spike_baseline_returns_correct_values() {
    // 5 runs with known cost and duration — verify avg cost and P75 duration.
    let conn = setup_db();
    // durations: 1000, 2000, 3000, 4000, 5000 ms → P75 = 4000 ms (index ceil(5*75/100) = 4th)
    let durations = [1000i64, 2000, 3000, 4000, 5000];
    let cost_per_run = 0.20f64;
    for &dur in &durations {
        let run = create_named_worktree_run(&conn, "w1", "spike-vals-wf");
        complete_with_duration_cost(&conn, &run.id, dur, cost_per_run);
    }
    let baseline = crate::workflow::get_workflow_spike_baseline(&conn, "spike-vals-wf", 30, 5)
        .unwrap()
        .expect("should return Some with 5 runs");
    assert_eq!(baseline.run_count, 5);
    assert!(
        (baseline.avg_cost_usd - 0.20).abs() < 1e-9,
        "avg_cost_usd should be 0.20, got {}",
        baseline.avg_cost_usd
    );
    // P75 of [1000,2000,3000,4000,5000] = 4000
    assert!(
        (baseline.p75_duration_ms - 4000.0).abs() < 1.0,
        "p75_duration_ms should be ~4000, got {}",
        baseline.p75_duration_ms
    );
}

#[test]
fn test_spike_baseline_excludes_sub_workflow_runs() {
    // Sub-workflow runs (parent_workflow_run_id IS NOT NULL) must not count.
    let conn = setup_db();

    // Create 5 root runs (should count).
    for _ in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "excl-wf");
        complete_with_duration_cost(&conn, &run.id, 2000, 0.10);
    }
    // Create 10 sub-workflow runs (parent_workflow_run_id set — must be excluded).
    let root_run = create_named_worktree_run(&conn, "w1", "excl-wf");
    complete_with_duration_cost(&conn, &root_run.id, 9999, 9.99);
    for _ in 0..10 {
        let parent_agent_id = make_parent_id(&conn, "w1");
        let sub = crate::workflow::create_workflow_run_with_targets(
            &conn,
            "excl-wf",
            Some("w1"),
            None,
            None,
            &parent_agent_id,
            false,
            "manual",
            None,
            Some(&root_run.id),
            None,
        )
        .unwrap();
        complete_with_duration_cost(&conn, &sub.id, 99_000, 99.0);
    }

    // Baseline should only see 6 root runs (5 + root_run).
    let baseline = crate::workflow::get_workflow_spike_baseline(&conn, "excl-wf", 30, 5)
        .unwrap()
        .expect("should return Some for 6 root runs");
    // avg_cost = (5 * 0.10 + 9.99) / 6 ≈ 1.748
    let expected_avg = (5.0 * 0.10 + 9.99) / 6.0;
    assert!(
        (baseline.avg_cost_usd - expected_avg).abs() < 1e-6,
        "avg_cost_usd should exclude sub-workflow runs, got {}",
        baseline.avg_cost_usd
    );
    assert_eq!(
        baseline.run_count, 6,
        "run_count should be 6 root runs only"
    );
}

// ────────────────────────────────────────────────────────────────────────
// Tests for list_defs_with_validation
// ────────────────────────────────────────────────────────────────────────

#[test]
fn test_list_defs_with_validation_parse_failures_are_captured() {
    // Parse failures should be captured in invalid entries, even without validation.
    let tmp = tempfile::TempDir::new().unwrap();
    let wf_dir = tmp.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    // One valid (will fail validation but that's ok - we're testing parse capture)
    std::fs::write(
        wf_dir.join("good.wf"),
        "workflow good { meta { targets = [\"worktree\"] } call build }",
    )
    .unwrap();
    // One parse failure
    std::fs::write(wf_dir.join("bad.wf"), "this is invalid !!!").unwrap();

    let wt_path_str = tmp.path().to_str().unwrap();
    let (_defs, invalid) = crate::workflow::list_defs_with_validation(
        wt_path_str,
        "/nonexistent",
        &std::collections::HashSet::new(),
    )
    .unwrap();

    // The parse failure should appear in invalid entries
    // "good" will also be invalid due to missing agent, so we expect at least 1 invalid (the parse failure)
    assert!(
        !invalid.is_empty(),
        "Expected at least 1 invalid entry for the parse failure, got {}",
        invalid.len()
    );
    // One should be the parse failure with name "bad"
    assert!(
        invalid.iter().any(|e| e.name == "bad"),
        "Expected to find 'bad' in invalid entries: {:?}",
        invalid
    );
}

#[test]
fn test_list_defs_with_validation_filename_stem_extraction() {
    // Parse errors should use the filename stem (.wf removed) as the name.
    let tmp = tempfile::TempDir::new().unwrap();
    let wf_dir = tmp.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    // Just a parse failure with a specific filename
    std::fs::write(wf_dir.join("my-workflow.wf"), "invalid syntax here !!!").unwrap();

    let (defs, invalid) = crate::workflow::list_defs_with_validation(
        tmp.path().to_str().unwrap(),
        "/nonexistent",
        &std::collections::HashSet::new(),
    )
    .unwrap();

    assert!(defs.is_empty());
    assert_eq!(invalid.len(), 1);
    // The invalid entry should use the filename stem, not the full filename
    assert_eq!(invalid[0].name, "my-workflow");
    assert!(!invalid[0].error.is_empty()); // Should have an error message
}

#[test]
fn test_list_defs_with_validation_empty_directory() {
    // Empty directory should return empty results with no errors.
    let tmp = tempfile::TempDir::new().unwrap();
    let wf_dir = tmp.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();

    let (defs, invalid) = crate::workflow::list_defs_with_validation(
        tmp.path().to_str().unwrap(),
        "/nonexistent",
        &std::collections::HashSet::new(),
    )
    .unwrap();

    assert!(defs.is_empty());
    assert!(invalid.is_empty());
}

#[test]
fn test_list_defs_with_validation_happy_path() {
    // A workflow that parses successfully and passes validation should appear
    // in valid_defs and not in invalid_entries.
    let tmp = tempfile::TempDir::new().unwrap();
    let wf_dir = tmp.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();

    // Create a valid workflow with proper syntax.
    // This has all required meta fields and no body, so it passes validation.
    std::fs::write(
        wf_dir.join("valid.wf"),
        "workflow valid {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n}\n",
    )
    .unwrap();

    let (defs, invalid) = crate::workflow::list_defs_with_validation(
        tmp.path().to_str().unwrap(),
        "/nonexistent",
        &std::collections::HashSet::new(),
    )
    .unwrap();

    // The workflow should parse and pass validation (no body means no validation errors).
    assert!(
        defs.iter().any(|d| d.name == "valid"),
        "Expected to find 'valid' workflow in valid_defs: {:?}",
        defs
    );

    // Verify the invalid entry does NOT exist (happy path).
    assert!(
        !invalid.iter().any(|e| e.name == "valid"),
        "Expected 'valid' workflow to NOT be in invalid_entries: {:?}",
        invalid
    );
}

/// Verify that I/O errors from `list_defs()` are propagated as `Err` rather than
/// silently swallowed as `Ok(([], []))`.
///
/// Strategy: create the `.conductor/workflows` directory but strip all permissions
/// so that `fs::read_dir` fails with "Permission denied".  `is_dir()` still returns
/// `true` for a mode-000 directory because `stat(2)` does not require read/execute
/// permission — only `getdents(2)` (called by `read_dir`) does.
///
/// Skipped on non-Unix platforms (permission model differs) and when running as
/// root (root bypasses DAC permission checks).
#[test]
#[cfg(unix)]
fn test_list_defs_with_validation_propagates_io_error() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses file-permission checks — skip to avoid a false-negative.
    // SAFETY: getuid() is always safe to call.
    if unsafe { libc::getuid() } == 0 {
        return;
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let wf_dir = tmp.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();

    // Remove all permissions so fs::read_dir fails.
    std::fs::set_permissions(&wf_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    let result = crate::workflow::list_defs_with_validation(
        tmp.path().to_str().unwrap(),
        "/nonexistent",
        &std::collections::HashSet::new(),
    );

    // Restore permissions so TempDir can clean up regardless of assertion outcome.
    let _ = std::fs::set_permissions(&wf_dir, std::fs::Permissions::from_mode(0o755));

    assert!(
        result.is_err(),
        "Expected Err when workflows directory is unreadable, got Ok"
    );
}

// -----------------------------------------------------------------------
// reset_running_items_without_child_run tests (#2306)
// -----------------------------------------------------------------------

#[test]
fn test_reset_running_items_without_child_run() {
    let conn = setup_db();

    let parent_id = make_parent_id(&conn, "w1");
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "foreach:test", "foreach", false, 0, 0)
            .unwrap();

    // Item A: running, no child_run_id — should be reset to pending.
    let item_a =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "ticket-a", "a").unwrap();
    conn.execute(
        "UPDATE workflow_run_step_fan_out_items SET status = 'running' WHERE id = ?1",
        rusqlite::params![item_a],
    )
    .unwrap();

    // Item B: running, WITH child_run_id — must NOT be reset.
    let item_b =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "ticket-b", "b").unwrap();
    conn.execute(
        "UPDATE workflow_run_step_fan_out_items \
         SET status = 'running', child_run_id = 'some-child-run' WHERE id = ?1",
        rusqlite::params![item_b],
    )
    .unwrap();

    // Item C: pending — must NOT be changed.
    let item_c =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "ticket-c", "c").unwrap();

    // Item D: completed — must NOT be changed.
    let item_d =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "ticket-d", "d").unwrap();
    conn.execute(
        "UPDATE workflow_run_step_fan_out_items SET status = 'completed' WHERE id = ?1",
        rusqlite::params![item_d],
    )
    .unwrap();

    let reset_count =
        crate::workflow::reset_running_items_without_child_run(&conn, &step_id).unwrap();
    assert_eq!(
        reset_count, 1,
        "only item A (running, no child_run_id) should be reset"
    );

    let items = crate::workflow::get_fan_out_items(&conn, &step_id, None).unwrap();
    let status_of = |id: &str| {
        items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.status.as_str())
            .unwrap_or("NOT FOUND")
    };

    assert_eq!(
        status_of(&item_a),
        "pending",
        "item A must be reset to pending"
    );
    assert_eq!(
        status_of(&item_b),
        "running",
        "item B (has child_run_id) must remain running"
    );
    assert_eq!(status_of(&item_c), "pending", "item C must remain pending");
    assert_eq!(
        status_of(&item_d),
        "completed",
        "item D must remain completed"
    );
}

#[test]
fn test_find_step_by_name_and_iteration_returns_non_completed_step() {
    let conn = setup_db();

    let parent_id = make_parent_id(&conn, "w1");
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();

    let step_name = "foreach:my-step";

    // Insert a running step.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, step_name, "foreach", false, 0, 1).unwrap();
    set_step_status(
        &conn,
        &step_id,
        crate::workflow::WorkflowStepStatus::Running,
    );

    // Should find the running step.
    let found =
        crate::workflow::find_step_by_name_and_iteration(&conn, &run.id, step_name, 1).unwrap();
    assert!(found.is_some(), "should find the non-completed step");
    assert_eq!(found.unwrap().id, step_id);

    // Non-matching iteration → None.
    let not_found =
        crate::workflow::find_step_by_name_and_iteration(&conn, &run.id, step_name, 2).unwrap();
    assert!(not_found.is_none(), "different iteration should not match");

    // Non-matching step_name → None.
    let not_found2 =
        crate::workflow::find_step_by_name_and_iteration(&conn, &run.id, "foreach:other", 1)
            .unwrap();
    assert!(not_found2.is_none(), "different step_name should not match");
}

#[test]
fn test_find_step_by_name_and_iteration_ignores_completed_steps() {
    let conn = setup_db();

    let parent_id = make_parent_id(&conn, "w1");
    let run = crate::workflow::create_workflow_run(
        &conn,
        "test",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();

    let step_name = "foreach:done-step";

    // Insert a completed step.
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, step_name, "foreach", false, 0, 0).unwrap();
    set_step_status(
        &conn,
        &step_id,
        crate::workflow::WorkflowStepStatus::Completed,
    );

    // Should NOT return a completed step.
    let found =
        crate::workflow::find_step_by_name_and_iteration(&conn, &run.id, step_name, 0).unwrap();
    assert!(
        found.is_none(),
        "completed step must not be returned — it would be skipped via should_skip"
    );
}

#[test]
fn test_set_dismissed_marks_run_dismissed() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    assert!(!run.dismissed, "new runs start with dismissed = false");

    crate::workflow::set_dismissed(&conn, &run.id, true).unwrap();

    let updated = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    let found = updated.iter().find(|r| r.id == run.id).unwrap();
    assert!(
        found.dismissed,
        "run should be dismissed after set_dismissed(true)"
    );
}

#[test]
fn test_set_dismissed_can_undismiss() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    crate::workflow::set_dismissed(&conn, &run.id, true).unwrap();
    crate::workflow::set_dismissed(&conn, &run.id, false).unwrap();

    let updated = crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap();
    let found = updated.iter().find(|r| r.id == run.id).unwrap();
    assert!(
        !found.dismissed,
        "run should not be dismissed after set_dismissed(false)"
    );
}

#[test]
fn test_set_dismissed_unknown_id_is_noop() {
    let conn = setup_db();
    // Should not error for an unknown run ID.
    assert!(crate::workflow::set_dismissed(&conn, "nonexistent-id", true).is_ok());
}

// ---------------------------------------------------------------------------
// get_gate_approval_state()
// ---------------------------------------------------------------------------

#[test]
fn get_gate_approval_state_returns_pending_for_missing_step() {
    let conn = setup_db();
    let state = crate::workflow::get_gate_approval_state(&conn, "nonexistent-step-id").unwrap();
    assert!(
        matches!(
            state,
            runkon_flow::traits::persistence::GateApprovalState::Pending
        ),
        "unknown step_id should return Pending, got {state:?}"
    );
}

#[test]
fn get_gate_approval_state_returns_approved_after_approval() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "approval-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::approve_gate(&conn, &step_id, "alice", Some("looks good"), None, None)
        .unwrap();
    let state = crate::workflow::get_gate_approval_state(&conn, &step_id).unwrap();
    assert!(
        matches!(
            state,
            runkon_flow::traits::persistence::GateApprovalState::Approved { .. }
        ),
        "should be Approved after approve_gate, got {state:?}"
    );
}

#[test]
fn get_gate_approval_state_returns_rejected_after_rejection() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "review-gate", "gate", false, 0, 0).unwrap();
    crate::workflow::reject_gate(&conn, &step_id, "bob", Some("needs rework")).unwrap();
    let state = crate::workflow::get_gate_approval_state(&conn, &step_id).unwrap();
    assert!(
        matches!(
            state,
            runkon_flow::traits::persistence::GateApprovalState::Rejected { .. }
        ),
        "should be Rejected after reject_gate, got {state:?}"
    );
}

#[test]
fn gate_kind_human_approval_roundtrips_through_db() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate-step", "gate", false, 0, 0).unwrap();
    crate::workflow::set_step_gate_info(&conn, &step_id, &GateType::HumanApproval, None, "1h")
        .unwrap();

    let step = crate::workflow::get_step_by_id(&conn, &step_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        step.gate_type,
        Some(GateType::HumanApproval.to_string()),
        "gate_type 'human_approval' must survive a write/read DB roundtrip"
    );
}

#[test]
fn get_gate_approval_state_handles_unrecognised_status_without_panic() {
    use rusqlite::named_params;
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "gate-step", "gate", false, 0, 0).unwrap();
    // Disable the CHECK constraint temporarily to inject an unrecognised status value,
    // exercising the warn+fallback path in get_gate_approval_state.
    conn.execute_batch("PRAGMA ignore_check_constraints = 1")
        .unwrap();
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'unknown_status' WHERE id = :id",
        named_params![":id": &step_id],
    )
    .unwrap();
    conn.execute_batch("PRAGMA ignore_check_constraints = 0")
        .unwrap();
    // Must not panic; should fall back to Waiting (i.e. return Pending since no approved_at).
    let state = crate::workflow::get_gate_approval_state(&conn, &step_id).unwrap();
    assert!(
        matches!(
            state,
            runkon_flow::traits::persistence::GateApprovalState::Pending
        ),
        "unrecognised status with no approved_at should return Pending, got {state:?}"
    );
}

#[test]
fn test_workflow_title_stored_and_read_from_column() {
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    let snapshot = r#"{"title":"My Workflow","steps":[]}"#;

    let run = crate::workflow::create_workflow_run(
        &conn,
        "wf-title",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        Some(snapshot),
    )
    .unwrap();

    assert_eq!(run.workflow_title.as_deref(), Some("My Workflow"));

    // Read back through the query layer to confirm the column is persisted.
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.workflow_title.as_deref(), Some("My Workflow"));

    // Null out definition_snapshot to prove workflow_title is read from its own column.
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = NULL WHERE id = ?1",
        rusqlite::params![run.id],
    )
    .unwrap();
    let fetched_no_snapshot = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched_no_snapshot.workflow_title.as_deref(),
        Some("My Workflow"),
        "workflow_title must survive definition_snapshot being nulled out"
    );
}

#[test]
fn test_workflow_title_null_snapshot_at_create_time() {
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");

    let run = crate::workflow::create_workflow_run(
        &conn,
        "wf-no-snapshot",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        None,
    )
    .unwrap();

    assert_eq!(
        run.workflow_title, None,
        "NULL snapshot at write time must yield None workflow_title"
    );
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.workflow_title, None);
}

#[test]
fn test_workflow_title_snapshot_without_title_field() {
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    let snapshot = r#"{"steps":[],"description":"no title key here"}"#;

    let run = crate::workflow::create_workflow_run(
        &conn,
        "wf-no-title-key",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        Some(snapshot),
    )
    .unwrap();

    assert_eq!(
        run.workflow_title, None,
        "snapshot without 'title' field must yield None workflow_title"
    );
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.workflow_title, None);
}

#[test]
fn test_workflow_title_malformed_snapshot_json() {
    let conn = setup_db();
    let parent_id = make_parent_id(&conn, "w1");
    let snapshot = r#"{"title": "broken", "steps": [INVALID}"#;

    let run = crate::workflow::create_workflow_run(
        &conn,
        "wf-bad-json",
        Some("w1"),
        &parent_id,
        false,
        "manual",
        Some(snapshot),
    )
    .unwrap();

    assert_eq!(
        run.workflow_title, None,
        "malformed JSON snapshot must yield None workflow_title (not panic)"
    );
    let fetched = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.workflow_title, None);
}

// ── cancel_run step-status preservation ─────────────────────────────────────

#[test]
fn test_cancel_run_does_not_overwrite_completed_step() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");

    // Insert a step that is already completed with a known ended_at.
    let step_id = "test-step-completed-01";
    let original_ended_at = "2024-01-01T13:23:44Z";
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, ended_at) \
         VALUES (:id, :run_id, 'implement', 'actor', 0, 'completed', :ended_at)",
        rusqlite::named_params! {
            ":id": step_id,
            ":run_id": run.id,
            ":ended_at": original_ended_at,
        },
    )
    .unwrap();

    // Cancel the run (run is in pending state, which is cancellable).
    crate::workflow::cancel_run(&conn, &run.id, "workflow cancelled: UserRequested(None)")
        .expect("cancel_run must succeed");

    // The completed step row must be unchanged.
    let (status, ended_at): (String, String) = conn
        .query_row(
            "SELECT status, ended_at FROM workflow_run_steps WHERE id = ?",
            rusqlite::params![step_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("step row must exist after cancel");

    assert_eq!(
        status, "completed",
        "cancel_run must not regress a completed step to failed"
    );
    assert_eq!(
        ended_at, original_ended_at,
        "cancel_run must not overwrite ended_at of a completed step"
    );
}

// ── refresh_fan_out_counters tests ───────────────────────────────────────────

fn read_fan_out_counters(conn: &rusqlite::Connection, step_id: &str) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT fan_out_completed, fan_out_failed, fan_out_skipped \
         FROM workflow_run_steps WHERE id = ?1",
        rusqlite::params![step_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[test]
fn test_refresh_fan_out_counters_mixed_statuses() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();

    // 2 completed, 1 failed, 1 skipped, 1 pending, 1 running
    let id1 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t1", "TICKET-1").unwrap();
    let id2 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t2", "TICKET-2").unwrap();
    let id3 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t3", "TICKET-3").unwrap();
    let id4 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t4", "TICKET-4").unwrap();
    let id5 =
        crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t5", "TICKET-5").unwrap();
    crate::workflow::insert_fan_out_item(&conn, &step_id, "ticket", "t6", "TICKET-6").unwrap();

    crate::workflow::update_fan_out_item_terminal(&conn, &id1, "completed").unwrap();
    crate::workflow::update_fan_out_item_terminal(&conn, &id2, "completed").unwrap();
    crate::workflow::update_fan_out_item_terminal(&conn, &id3, "failed").unwrap();
    crate::workflow::update_fan_out_item_terminal(&conn, &id4, "skipped").unwrap();
    crate::workflow::update_fan_out_item_running(&conn, &id5, "child-run-5").unwrap();
    // t6 stays pending

    crate::workflow::refresh_fan_out_counters(&conn, &step_id).unwrap();

    let (completed, failed, skipped) = read_fan_out_counters(&conn, &step_id);
    assert_eq!(completed, 2);
    assert_eq!(failed, 1);
    assert_eq!(skipped, 1);
}

#[test]
fn test_refresh_fan_out_counters_empty_fan_out_yields_zeros() {
    let conn = setup_db();

    let run = create_worktree_run(&conn, "w1");
    let step_id =
        crate::workflow::insert_step(&conn, &run.id, "fan-step", "actor", false, 0, 0).unwrap();

    // No fan-out items at all — COALESCE must make each SUM return 0.
    crate::workflow::refresh_fan_out_counters(&conn, &step_id).unwrap();

    let (completed, failed, skipped) = read_fan_out_counters(&conn, &step_id);
    assert_eq!(completed, 0);
    assert_eq!(failed, 0);
    assert_eq!(skipped, 0);
}

// ── top_level_only filter ────────────────────────────────────────────────

#[test]
fn test_list_runs_top_level_only_applies_before_pagination() {
    let conn = setup_db();
    let root = create_repo_run(&conn, "r1");
    let mut child_ids = Vec::new();
    for _ in 0..3 {
        let c = create_repo_run(&conn, "r1");
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?1, started_at = '2999-01-01T00:00:00Z' WHERE id = ?2",
            rusqlite::params![root.id, c.id],
        )
        .unwrap();
        child_ids.push(c.id.clone());
    }

    // Children sort first; a page of 2 would be all children without the filter.
    let unfiltered = crate::workflow::list_workflow_runs_by_repo_id_filtered(
        &conn,
        "r1",
        2,
        0,
        None,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: false,
            include_dry_run: false,
        },
    )
    .unwrap();
    assert!(unfiltered.iter().all(|r| child_ids.contains(&r.id)));

    let top = crate::workflow::list_workflow_runs_by_repo_id_filtered(
        &conn,
        "r1",
        2,
        0,
        None,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: true,
            include_dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].id, root.id);

    let all_top = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        None,
        2,
        0,
        crate::workflow::RunListFlags {
            include_inactive: false,
            top_level_only: true,
            include_dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(all_top.len(), 1);
    assert_eq!(all_top[0].id, root.id);
}

// ── dry-run runs are hidden from display lists ───────────────────────────

/// A dry-run repo-level run (a smoke) with a dry-run child, as `validate --dry-run` records them.
fn create_dry_run_pair(
    conn: &rusqlite::Connection,
) -> (ConductorWorkflowRun, ConductorWorkflowRun) {
    let parent_id = make_parent_id(conn, "w1");
    let mk = |parent: Option<&str>| {
        crate::workflow::create_workflow_run_with_targets(
            conn,
            "smoke",
            Some("w1"),
            None,
            Some("r1"),
            &parent_id,
            true,
            "manual",
            None,
            parent,
            None,
        )
        .unwrap()
    };
    let root = mk(None);
    let child = mk(Some(&root.id));
    (root, child)
}

fn ids_of(runs: &[ConductorWorkflowRun]) -> Vec<&str> {
    runs.iter().map(|r| r.id.as_str()).collect()
}

#[test]
fn test_dry_run_runs_hidden_from_display_lists() {
    let conn = setup_db();
    let real = create_worktree_run(&conn, "w1");
    let real_repo = create_repo_run(&conn, "r1");
    let (root, child) = create_dry_run_pair(&conn);
    let dry = [root.id.as_str(), child.id.as_str()];

    let lists: Vec<(&str, Vec<ConductorWorkflowRun>)> = vec![
        (
            "list_workflow_runs",
            crate::workflow::list_workflow_runs(&conn, "w1").unwrap(),
        ),
        (
            "list_workflow_runs_filtered",
            crate::workflow::list_workflow_runs_filtered(
                &conn,
                "w1",
                Some(WorkflowRunStatus::Pending),
                false,
            )
            .unwrap(),
        ),
        (
            "list_all_workflow_runs",
            crate::workflow::list_all_workflow_runs(&conn, 50).unwrap(),
        ),
        (
            "list_workflow_runs_by_repo_id",
            crate::workflow::list_workflow_runs_by_repo_id(&conn, "r1", 50, 0).unwrap(),
        ),
        (
            "list_workflow_runs_for_repo",
            crate::workflow::list_workflow_runs_for_repo(&conn, "r1", 50).unwrap(),
        ),
        (
            "list_workflow_runs_paginated",
            crate::workflow::list_workflow_runs_paginated(&conn, "w1", 50, 0).unwrap(),
        ),
        (
            "list_workflow_runs_for_scope",
            crate::workflow::list_workflow_runs_for_scope(&conn, Some("w1"), 50).unwrap(),
        ),
        (
            "by_repo_id_filtered",
            crate::workflow::list_workflow_runs_by_repo_id_filtered(
                &conn,
                "r1",
                50,
                0,
                None,
                crate::workflow::RunListFlags::default(),
            )
            .unwrap(),
        ),
        (
            "all_filtered_paginated",
            crate::workflow::list_all_workflow_runs_filtered_paginated(
                &conn,
                None,
                50,
                0,
                crate::workflow::RunListFlags::default(),
            )
            .unwrap(),
        ),
        (
            "filtered_paginated",
            crate::workflow::list_workflow_runs_filtered_paginated(
                &conn,
                "w1",
                None,
                50,
                0,
                crate::workflow::RunListFlags::default(),
            )
            .unwrap(),
        ),
        (
            "list_workflow_runs_page",
            crate::workflow::list_workflow_runs_page(&conn, &page_filter(&[], false, 50, 0))
                .unwrap(),
        ),
        (
            "list_root_workflow_runs",
            crate::workflow::list_root_workflow_runs(&conn, 50).unwrap(),
        ),
    ];
    for (name, runs) in &lists {
        let ids = ids_of(runs);
        assert!(
            ids.contains(&real.id.as_str()) || ids.contains(&real_repo.id.as_str()),
            "{name}: real run listed"
        );
        for d in dry {
            assert!(!ids.contains(&d), "{name}: dry run {d} must be hidden");
        }
    }
}

#[test]
fn test_dry_run_runs_shown_with_include_dry_run() {
    let conn = setup_db();
    let real = create_worktree_run(&conn, "w1");
    let real_repo = create_repo_run(&conn, "r1");
    let (root, child) = create_dry_run_pair(&conn);
    let flags = crate::workflow::RunListFlags {
        include_dry_run: true,
        ..Default::default()
    };

    let by_repo =
        crate::workflow::list_workflow_runs_by_repo_id_filtered(&conn, "r1", 50, 0, None, flags)
            .unwrap();
    let all = crate::workflow::list_all_workflow_runs_filtered_paginated(&conn, None, 50, 0, flags)
        .unwrap();
    let wt =
        crate::workflow::list_workflow_runs_filtered_paginated(&conn, "w1", None, 50, 0, flags)
            .unwrap();
    let wt_all = crate::workflow::list_workflow_runs_for_worktree(&conn, "w1", true).unwrap();
    let page = crate::workflow::list_workflow_runs_page(
        &conn,
        &crate::workflow::WorkflowRunListFilter {
            include_dry_run: true,
            ..page_filter(&[], false, 50, 0)
        },
    )
    .unwrap();
    for (name, runs) in [
        ("by_repo", by_repo),
        ("all", all),
        ("wt", wt),
        ("wt_all", wt_all),
        ("page", page),
    ] {
        let ids = ids_of(&runs);
        let real_id = if name == "by_repo" {
            &real_repo.id
        } else {
            &real.id
        };
        for id in [real_id, &root.id, &child.id] {
            assert!(ids.contains(&id.as_str()), "{name}: {id} must be listed");
        }
    }
    // `top_level_only` still drops the dry-run child.
    let top = crate::workflow::list_all_workflow_runs_filtered_paginated(
        &conn,
        None,
        50,
        0,
        crate::workflow::RunListFlags {
            top_level_only: true,
            ..flags
        },
    )
    .unwrap();
    assert!(ids_of(&top).contains(&root.id.as_str()));
    assert!(!ids_of(&top).contains(&child.id.as_str()));
}

#[test]
fn test_list_runs_by_status_skips_dry_runs() {
    let conn = setup_db();
    let real = create_worktree_run(&conn, "w1");
    let (root, child) = create_dry_run_pair(&conn);
    let rows = crate::workflow::list_runs_by_status(&conn, &["pending"], None).unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert!(ids.contains(&real.id.as_str()));
    assert!(!ids.contains(&root.id.as_str()));
    assert!(!ids.contains(&child.id.as_str()));
}

#[test]
fn test_active_runs_for_repo_still_include_dry_runs() {
    let conn = setup_db();
    let (root, _child) = create_dry_run_pair(&conn);
    let runs = crate::workflow::list_active_workflow_runs_for_repo(&conn, "r1", &[]).unwrap();
    assert!(ids_of(&runs).contains(&root.id.as_str()));
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_status_and_inactive() {
    let conn = setup_db();
    let pending = create_worktree_run(&conn, "w1");
    let done = create_worktree_run(&conn, "w1");
    conn.execute(
        "UPDATE workflow_runs SET status = 'completed' WHERE id = ?1",
        [&done.id],
    )
    .unwrap();
    let merged = create_worktree_run(&conn, "w2");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();

    let list = |status, flags| {
        crate::workflow::list_all_workflow_runs_filtered_paginated(&conn, status, 50, 0, flags)
            .unwrap()
    };
    let default = crate::workflow::RunListFlags::default();

    let only_pending = list(Some(WorkflowRunStatus::Pending), default);
    assert_eq!(ids_of(&only_pending), vec![pending.id.as_str()]);

    let only_done = list(Some(WorkflowRunStatus::Completed), default);
    assert_eq!(ids_of(&only_done), vec![done.id.as_str()]);

    let active_wt = list(None, default);
    assert!(!ids_of(&active_wt).contains(&merged.id.as_str()));
    assert_eq!(active_wt.len(), 2);

    let with_inactive = list(
        None,
        crate::workflow::RunListFlags {
            include_inactive: true,
            ..default
        },
    );
    assert!(ids_of(&with_inactive).contains(&merged.id.as_str()));
    assert_eq!(with_inactive.len(), 3);
}

#[test]
fn test_list_all_workflow_runs_filtered_paginated_none_returns_every_status() {
    let conn = setup_db();
    let all_statuses = [
        WorkflowRunStatus::Pending,
        WorkflowRunStatus::Running,
        WorkflowRunStatus::Completed,
        WorkflowRunStatus::Failed,
        WorkflowRunStatus::Cancelled,
        WorkflowRunStatus::Waiting,
        WorkflowRunStatus::NeedsResume,
        WorkflowRunStatus::Cancelling,
    ];
    let mut by_status = Vec::new();
    for status in &all_statuses {
        let run = create_worktree_run(&conn, "w1");
        conn.execute(
            "UPDATE workflow_runs SET status = ?1 WHERE id = ?2",
            rusqlite::params![status.to_string(), run.id],
        )
        .unwrap();
        by_status.push((status.clone(), run.id.clone()));
    }
    let default = crate::workflow::RunListFlags::default();

    let none =
        crate::workflow::list_all_workflow_runs_filtered_paginated(&conn, None, 50, 0, default)
            .unwrap();
    assert_eq!(
        none.len(),
        all_statuses.len(),
        "None applies no status filter"
    );

    for (status, id) in &by_status {
        let only = crate::workflow::list_all_workflow_runs_filtered_paginated(
            &conn,
            Some(status.clone()),
            50,
            0,
            default,
        )
        .unwrap();
        assert_eq!(
            ids_of(&only),
            vec![id.as_str()],
            "Some({status}) returns only that status"
        );
    }
}

#[test]
fn test_list_workflow_runs_page_top_level_only_applies_before_limit() {
    let conn = setup_db();
    let parent = create_worktree_run(&conn, "w1");
    set_started_at(&conn, &parent.id, "2024-01-01T00:00:00Z");
    // Two newer children: without the filter they would fill a limit-2 page.
    for ts in ["2024-01-02T00:00:00Z", "2024-01-03T00:00:00Z"] {
        let child = create_worktree_run(&conn, "w1");
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = ?2",
            [&parent.id, &child.id],
        )
        .unwrap();
        set_started_at(&conn, &child.id, ts);
    }

    let page = |top_level_only| {
        crate::workflow::list_workflow_runs_page(
            &conn,
            &crate::workflow::WorkflowRunListFilter {
                top_level_only,
                ..page_filter(&[], false, 2, 0)
            },
        )
        .unwrap()
    };
    assert!(!ids_of(&page(false)).contains(&parent.id.as_str()));
    assert_eq!(ids_of(&page(true)), vec![parent.id.as_str()]);
}

#[test]
fn test_list_active_workflow_runs_keeps_dry_runs_and_breaks_ties_by_id() {
    let conn = setup_db();
    let (root, child) = create_dry_run_pair(&conn);
    let a = create_worktree_run(&conn, "w1");
    let b = create_worktree_run(&conn, "w1");
    for id in [&root.id, &child.id, &a.id, &b.id] {
        set_started_at(&conn, id, "2024-01-01T00:00:00Z");
    }
    let runs = crate::workflow::list_active_workflow_runs(&conn, &[]).unwrap();
    let ids = ids_of(&runs);
    assert!(
        ids.contains(&root.id.as_str()),
        "dry-run smoke stays listed"
    );
    assert!(ids.contains(&child.id.as_str()));
    let mut expected: Vec<&str> = ids.clone();
    expected.sort_by(|x, y| y.cmp(x));
    assert_eq!(ids, expected, "ties ordered by id DESC");
    assert_eq!(runs.len(), 4);

    // Non-default status set: nothing is running, so nothing returns.
    let running =
        crate::workflow::list_active_workflow_runs(&conn, &[WorkflowRunStatus::Running]).unwrap();
    assert!(running.is_empty());
}

// ── Estimation history ───────────────────────────────────────────────

// Set a run's status and timestamps directly; `ended_at` NULL leaves it unfinished.
fn set_run_times(
    conn: &rusqlite::Connection,
    id: &str,
    status: &str,
    started_at: &str,
    ended_at: Option<&str>,
) {
    conn.execute(
        "UPDATE workflow_runs SET status = ?1, started_at = ?2, ended_at = ?3 WHERE id = ?4",
        rusqlite::params![status, started_at, ended_at, id],
    )
    .unwrap();
}

fn insert_timed_step(
    conn: &rusqlite::Connection,
    run_id: &str,
    name: &str,
    position: i64,
    status: &str,
    started_at: Option<&str>,
    ended_at: Option<&str>,
) {
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, status, position, started_at, ended_at, iteration) \
         VALUES (?1, ?2, ?3, 'actor', ?4, ?5, ?6, ?7, 0)",
        rusqlite::params![
            format!("{run_id}-{position}"),
            run_id,
            name,
            status,
            position,
            started_at,
            ended_at
        ],
    )
    .unwrap();
}

/// Two completed runs (10 and 20 minutes, the second newer), plus a dry run, a running run and a
/// failed run that must not count. Returns the two completed runs' IDs, oldest first.
fn seed_estimation_history(conn: &rusqlite::Connection) -> (String, String) {
    let new_run = || create_named_worktree_run(conn, "w1", "est-wf").id.clone();
    let (older, newer) = (new_run(), new_run());
    let (dry, running, failed) = (new_run(), new_run(), new_run());
    let (t0, t1) = ("2024-01-01T00:00:00Z", "2024-01-01T00:10:00Z");
    set_run_times(conn, &older, "completed", t0, Some(t1));
    set_run_times(
        conn,
        &newer,
        "completed",
        "2024-01-02T00:00:00Z",
        Some("2024-01-02T00:20:00Z"),
    );
    set_run_times(conn, &dry, "completed", t0, Some("2024-01-01T00:00:01Z"));
    conn.execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1", [&dry])
        .unwrap();
    set_run_times(conn, &running, "running", t0, None);
    set_run_times(conn, &failed, "failed", t0, Some(t1));
    for id in [&dry, &running, &failed] {
        insert_timed_step(conn, id, "plan", 0, "completed", Some(t0), Some(t1));
    }
    (older, newer)
}

#[test]
fn test_completed_run_durations_come_from_timestamps() {
    let conn = setup_db();
    seed_estimation_history(&conn);

    let durations = crate::workflow::get_completed_run_durations(&conn, "est-wf", 10).unwrap();
    assert_eq!(durations, vec![1_200_000, 600_000], "newest first");
    let limited = crate::workflow::get_completed_run_durations(&conn, "est-wf", 1).unwrap();
    assert_eq!(limited, vec![1_200_000]);
}

#[test]
fn test_completed_step_durations_exclude_dry_runs() {
    let conn = setup_db();
    seed_estimation_history(&conn);
    let durations = crate::workflow::get_completed_step_durations(&conn, "est-wf", 10).unwrap();
    assert!(durations.is_empty(), "got {durations:?}");
}

#[test]
fn test_completed_run_timelines_offsets_and_order() {
    let conn = setup_db();
    let (older, _newer) = seed_estimation_history(&conn);
    // Inserted out of order, with a skipped and a failed step that don't count.
    insert_timed_step(
        &conn,
        &older,
        "implement",
        3,
        "completed",
        Some("2024-01-01T00:03:00Z"),
        Some("2024-01-01T00:09:00Z"),
    );
    insert_timed_step(&conn, &older, "skipped", 2, "skipped", None, None);
    insert_timed_step(
        &conn,
        &older,
        "broken",
        1,
        "failed",
        Some("2024-01-01T00:02:00Z"),
        Some("2024-01-01T00:03:00Z"),
    );
    insert_timed_step(
        &conn,
        &older,
        "plan",
        0,
        "completed",
        Some("2024-01-01T00:00:01Z"),
        Some("2024-01-01T00:02:00Z"),
    );

    let step = |name: &str, started_ms, ended_ms| crate::workflow::TimelineStep {
        step_name: name.to_string(),
        started_ms,
        ended_ms,
    };
    let timelines = crate::workflow::get_completed_run_timelines(&conn, "est-wf", 10).unwrap();
    assert_eq!(
        timelines,
        vec![
            crate::workflow::CompletedRunTimeline {
                ended_ms: 1_200_000,
                steps: vec![],
            },
            crate::workflow::CompletedRunTimeline {
                ended_ms: 600_000,
                steps: vec![
                    step("plan", 1_000, 120_000),
                    step("implement", 180_000, 540_000),
                ],
            },
        ]
    );
    assert!(
        crate::workflow::get_completed_run_timelines(&conn, "other-wf", 10)
            .unwrap()
            .is_empty()
    );
}
