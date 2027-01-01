use crate::agent::AgentManager;
use crate::db::sql_placeholders;
use crate::workflow::types::ConductorWorkflowRun;
use crate::workflow::GateType;
use crate::workflow::{WorkflowRunStatus, WorkflowRunStep, WorkflowStepStatus};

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

/// [`create_worktree_run`], started at `now`.
fn create_worktree_run_at(
    conn: &rusqlite::Connection,
    wt_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> ConductorWorkflowRun {
    let parent_id = make_parent_id(conn, wt_id);
    crate::workflow::create_workflow_run_at(
        conn,
        "wf",
        Some(wt_id),
        &parent_id,
        false,
        "manual",
        None,
        now,
    )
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

/// Runs of `r1` and `r2` in every status, several of them started at the same time, inserted in an
/// order that isn't that of their ids. A run belongs to `r1` only through its worktree, only by
/// its `repo_id`, or both ways. `w2` is merged, and `dry` is a dry run.
fn seed_runs_of_two_repos(conn: &rusqlite::Connection) {
    let parent = make_parent_id(conn, "w1");
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();
    for (id, worktree_id, repo_id, status, started_at) in [
        ("k-worktree", Some("w1"), None, "completed", "2026-01-03"),
        ("j-both", Some("w1"), Some("r1"), "failed", "2026-01-03"),
        ("i-repo", None, Some("r1"), "running", "2026-01-03"),
        ("h-merged", Some("w2"), None, "cancelled", "2026-01-04"),
        ("g-both", Some("w1"), Some("r1"), "waiting", "2026-01-01"),
        ("f-other", Some("w3"), None, "completed", "2026-01-03"),
        ("e-other", None, Some("r2"), "pending", "2026-01-05"),
        ("d-repo", None, Some("r1"), "stopped", "2026-01-02"),
        ("c-worktree", Some("w1"), None, "needs_resume", "2026-01-02"),
        (
            "b-crossed",
            Some("w3"),
            Some("r1"),
            "cancelling",
            "2026-01-03",
        ),
        ("dry", Some("w1"), Some("r1"), "completed", "2026-01-06"),
        ("a-none", None, None, "pending", "2026-01-03"),
    ] {
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, repo_id, parent_run_id, status, dry_run, started_at) \
             VALUES (?1, 'wf', ?2, ?3, ?4, ?5, ?1 = 'dry', ?6)",
            rusqlite::params![id, worktree_id, repo_id, parent, status, started_at],
        )
        .unwrap();
    }
}

/// The ids that `sql`, a statement from before #4348, gives. Drop the
/// index of migration 112 first: without a tie-break, it changes the order of equal times.
fn ids_before_4348(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[(&str, &dyn rusqlite::ToSql)],
) -> Vec<String> {
    crate::db::query_collect(conn, sql, params, |r| r.get("id")).unwrap()
}

const RUN_LIST_LIMITS: [usize; 5] = [0, 1, 3, 5, 50];

#[test]
fn list_workflow_runs_for_repo_gives_what_it_gave_before() {
    let conn = setup_db();
    seed_runs_of_two_repos(&conn);
    let list = |repo: &str, limit: usize| {
        ids_of(&crate::workflow::list_workflow_runs_for_repo(&conn, repo, limit).unwrap())
            .into_iter()
            .map(String::from)
            .collect::<Vec<String>>()
    };
    assert_eq!(
        list("r1", 50),
        [
            "h-merged",
            "k-worktree",
            "j-both",
            "i-repo",
            "b-crossed",
            "d-repo",
            "c-worktree",
            "g-both"
        ]
    );
    let cases: Vec<(&str, usize)> = ["r1", "r2", "none"]
        .into_iter()
        .flat_map(|repo| RUN_LIST_LIMITS.map(|limit| (repo, limit)))
        .collect();
    let now: Vec<_> = cases.iter().map(|(r, l)| list(r, *l)).collect();
    conn.execute_batch("DROP INDEX idx_workflow_runs_started;")
        .unwrap();
    for ((repo, limit), now) in cases.into_iter().zip(now) {
        let before = ids_before_4348(
            &conn,
            "SELECT DISTINCT workflow_runs.* \
             FROM workflow_runs \
             LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
             WHERE (workflow_runs.repo_id = :repo_id OR worktrees.repo_id = :repo_id) \
               AND workflow_runs.dry_run = 0 \
             ORDER BY workflow_runs.started_at DESC LIMIT :limit",
            rusqlite::named_params! { ":repo_id": repo, ":limit": limit as i64 },
        );
        assert_eq!(now, before, "{repo}, limit {limit}");
    }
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
        ticket: None,
        min_percentile: None,
        include_inactive,
        include_dry_run: false,
        top_level_only: false,
        limit,
        offset,
        exclude_dismissed: false,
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
fn test_list_workflow_runs_page_outliers_without_statuses_lists_ranked_runs() {
    let conn = setup_db();
    let statuses = ["completed", "failed", "stopped", "cancelled", "running"];
    for status in statuses {
        let run = create_worktree_run(&conn, "w1");
        conn.execute(
            "UPDATE workflow_runs SET status = ?1, ended_at = '2025-01-01T01:00:00Z', \
             figures_ended_at = '2025-01-01T01:00:00Z', cost_percentile = 95 WHERE id = ?2",
            rusqlite::params![status, run.id],
        )
        .unwrap();
    }
    let filter = crate::workflow::WorkflowRunListFilter {
        min_percentile: Some(90.0),
        ..page_filter(&[], false, 50, 0)
    };
    let mut listed: Vec<String> = crate::workflow::list_workflow_runs_page(&conn, &filter)
        .unwrap()
        .iter()
        .map(|r| r.status.to_string())
        .collect();
    listed.sort();
    assert_eq!(listed, ["completed", "failed", "stopped"]);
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

// Insert a ticket in `repo_id` and return its ID.
fn add_ticket(conn: &rusqlite::Connection, repo_id: &str, source_id: &str, title: &str) -> String {
    let syncer = crate::tickets::TicketSyncer::new(conn);
    syncer
        .upsert_tickets(
            repo_id,
            &[crate::test_helpers::make_ticket(source_id, title)],
        )
        .unwrap();
    syncer.get_by_source_id(repo_id, source_id).unwrap().id
}

fn set_run_ticket(conn: &rusqlite::Connection, run_id: &str, ticket_id: &str) {
    conn.execute(
        "UPDATE workflow_runs SET ticket_id = ?1 WHERE id = ?2",
        [ticket_id, run_id],
    )
    .unwrap();
}

fn set_worktree_ticket(conn: &rusqlite::Connection, wt_id: &str, ticket_id: &str) {
    conn.execute(
        "UPDATE worktrees SET ticket_id = ?1 WHERE id = ?2",
        [ticket_id, wt_id],
    )
    .unwrap();
}

// A run with no worktree, linked directly to a new ticket. Returns the run ID.
fn run_with_ticket(conn: &rusqlite::Connection, source_id: &str, title: &str) -> String {
    let ticket = add_ticket(conn, "r1", source_id, title);
    let run = create_repo_run(conn, "r1");
    set_run_ticket(conn, &run.id, &ticket);
    run.id.clone()
}

// Sorted IDs of the active runs a ticket search finds.
fn search_ticket(conn: &rusqlite::Connection, text: &str) -> Vec<String> {
    let f = crate::workflow::WorkflowRunListFilter {
        ticket: Some(text),
        ..page_filter(&[], false, 50, 0)
    };
    let mut ids: Vec<String> = crate::workflow::list_workflow_runs_page(conn, &f)
        .unwrap()
        .into_iter()
        .map(|r| r.id.clone())
        .collect();
    ids.sort();
    ids
}

fn sorted(ids: &[&String]) -> Vec<String> {
    let mut ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    ids.sort();
    ids
}

#[test]
fn test_list_workflow_runs_page_ticket_number_matches_whole_numbers() {
    let conn = setup_db();
    let by_number = run_with_ticket(&conn, "41", "Add a thing");
    let in_title = run_with_ticket(&conn, "7", "Follow-up to #41: more");
    let title_end = run_with_ticket(&conn, "8", "Revert 41");
    let jira = run_with_ticket(&conn, "TKT-41", "Jira one");
    run_with_ticket(&conn, "410", "Longer number");
    run_with_ticket(&conn, "141", "Other longer number");
    run_with_ticket(&conn, "TKT-141", "Longer Jira number");
    run_with_ticket(&conn, "9", "Follow-up to #410 and 141");

    let want = sorted(&[&by_number, &in_title, &title_end, &jira]);
    for text in ["41", "#41", " 41 "] {
        assert_eq!(search_ticket(&conn, text), want, "{text:?}");
    }
    assert!(search_ticket(&conn, "4").is_empty());
}

#[test]
fn test_list_workflow_runs_page_ticket_text_ignores_case() {
    let conn = setup_db();
    let jira = run_with_ticket(&conn, "TKT-327", "Expired deselect");
    let github = run_with_ticket(&conn, "12", "Web API: filter runs");
    for text in ["tkt-327", "TKT-32", "expired DES"] {
        assert_eq!(search_ticket(&conn, text), vec![jira.clone()], "{text}");
    }
    assert_eq!(search_ticket(&conn, "web api"), vec![github]);
    assert!(search_ticket(&conn, "no such ticket").is_empty());
}

#[test]
fn test_list_workflow_runs_page_ticket_wildcards_are_literal() {
    let conn = setup_db();
    let underscore = run_with_ticket(&conn, "1", "Pass top_level on");
    let percent = run_with_ticket(&conn, "2", "Reach 100% sooner");
    let backslash = run_with_ticket(&conn, "3", r"Split on a\b");
    run_with_ticket(&conn, "4", "Pass topXlevel on");
    assert_eq!(search_ticket(&conn, "top_level"), vec![underscore]);
    assert_eq!(search_ticket(&conn, "%"), vec![percent]);
    assert_eq!(search_ticket(&conn, r"a\b"), vec![backslash]);
}

#[test]
fn test_list_workflow_runs_page_blank_ticket_does_not_filter() {
    let conn = setup_db();
    let linked = run_with_ticket(&conn, "41", "Add a thing");
    let unlinked = create_worktree_run(&conn, "w1").id.clone();
    for text in ["", "  "] {
        assert_eq!(search_ticket(&conn, text), sorted(&[&linked, &unlinked]));
    }
}

#[test]
fn test_list_workflow_runs_page_ticket_via_worktree() {
    let conn = setup_db();
    set_worktree_ticket(&conn, "w1", &add_ticket(&conn, "r1", "41", "Add a thing"));
    let via_worktree = create_worktree_run(&conn, "w1").id.clone();
    create_worktree_run(&conn, "w2");
    // Its own ticket and its worktree's ticket both match: still one row.
    let both = create_worktree_run(&conn, "w1").id.clone();
    set_run_ticket(
        &conn,
        &both,
        &add_ticket(&conn, "r1", "42", "Follow-up to #41"),
    );
    assert_eq!(search_ticket(&conn, "41"), sorted(&[&via_worktree, &both]));
    assert_eq!(search_ticket(&conn, "42"), vec![both]);
}

#[test]
fn test_list_workflow_runs_page_ticket_on_inactive_worktrees() {
    let conn = setup_db();
    let ticket = add_ticket(&conn, "r1", "41", "Add a thing");
    let mut want = Vec::new();
    for (wt, status) in [("w1", "merged"), ("w2", "abandoned")] {
        set_worktree_ticket(&conn, wt, &ticket);
        want.push(create_worktree_run(&conn, wt).id.clone());
        conn.execute(
            "UPDATE worktrees SET status = ?1 WHERE id = ?2",
            [status, wt],
        )
        .unwrap();
    }
    assert!(search_ticket(&conn, "41").is_empty());
    let f = crate::workflow::WorkflowRunListFilter {
        ticket: Some("41"),
        ..page_filter(&[], true, 50, 0)
    };
    let shown = crate::workflow::list_workflow_runs_page(&conn, &f).unwrap();
    assert_eq!(shown.len(), 2);
    assert!(want.iter().all(|id| shown.iter().any(|r| &r.id == id)));
}

#[test]
fn test_list_workflow_runs_page_ticket_combines_with_other_filters() {
    let conn = setup_db();
    set_worktree_ticket(&conn, "w1", &add_ticket(&conn, "r1", "41", "Add a thing"));
    set_worktree_ticket(&conn, "w3", &add_ticket(&conn, "r2", "41", "Other repo"));
    let parent = create_worktree_run(&conn, "w1").id.clone();
    let child = create_worktree_run(&conn, "w1").id.clone();
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = ?2",
        [&parent, &child],
    )
    .unwrap();
    let done = create_worktree_run(&conn, "w1").id.clone();
    conn.execute(
        "UPDATE workflow_runs SET status = 'completed' WHERE id = ?1",
        [&done],
    )
    .unwrap();
    let other_repo = create_worktree_run(&conn, "w3").id.clone();

    let completed = [WorkflowRunStatus::Completed];
    let base = || crate::workflow::WorkflowRunListFilter {
        ticket: Some("41"),
        ..page_filter(&[], false, 50, 0)
    };
    let cases = [
        (
            "repo",
            crate::workflow::WorkflowRunListFilter {
                repo_id: Some("r2"),
                ..base()
            },
            vec![&other_repo],
        ),
        (
            "worktree",
            crate::workflow::WorkflowRunListFilter {
                worktree_id: Some("w1"),
                ..base()
            },
            vec![&parent, &child],
        ),
        (
            "status",
            crate::workflow::WorkflowRunListFilter {
                statuses: &completed,
                ..base()
            },
            vec![&done],
        ),
        (
            "repo, worktree and top level",
            crate::workflow::WorkflowRunListFilter {
                repo_id: Some("r1"),
                worktree_id: Some("w1"),
                top_level_only: true,
                ..base()
            },
            vec![&parent],
        ),
    ];
    for (name, f, want) in cases {
        let mut got: Vec<String> = crate::workflow::list_workflow_runs_page(&conn, &f)
            .unwrap()
            .into_iter()
            .map(|r| r.id.clone())
            .collect();
        got.sort();
        assert_eq!(got, sorted(&want), "{name}");
    }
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
                exclude_dismissed: false,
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
                exclude_dismissed: false,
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
fn list_all_workflow_runs_gives_what_it_gave_before() {
    let conn = setup_db();
    seed_runs_of_two_repos(&conn);
    let list = |limit: usize| {
        ids_of(&crate::workflow::list_all_workflow_runs(&conn, limit).unwrap())
            .into_iter()
            .map(String::from)
            .collect::<Vec<String>>()
    };
    assert_eq!(
        list(50),
        [
            "e-other",
            "k-worktree",
            "j-both",
            "i-repo",
            "f-other",
            "b-crossed",
            "a-none",
            "d-repo",
            "c-worktree",
            "g-both"
        ]
    );
    let now = RUN_LIST_LIMITS.map(list);
    conn.execute_batch("DROP INDEX idx_workflow_runs_started;")
        .unwrap();
    for (limit, now) in RUN_LIST_LIMITS.into_iter().zip(now) {
        let before = ids_before_4348(
            &conn,
            "SELECT workflow_runs.* \
             FROM workflow_runs \
             LEFT JOIN worktrees ON worktrees.id = workflow_runs.worktree_id \
             WHERE (workflow_runs.worktree_id IS NULL OR worktrees.status = 'active') \
               AND workflow_runs.dry_run = 0 \
             ORDER BY workflow_runs.started_at DESC LIMIT :limit",
            rusqlite::named_params! { ":limit": limit as i64 },
        );
        assert_eq!(now, before, "limit {limit}");
    }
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
        resource: None,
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
        resource: None,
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

    // No engine holds the run, so nothing else would ever end it.
    crate::workflow::cancel_run(&conn, &run.id, "duplicate cancel").unwrap();

    let updated = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated.status, WorkflowRunStatus::Cancelled);
}

#[test]
fn test_cancel_run_leaves_a_cancelling_run_to_its_live_engine() {
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    crate::workflow::insert_step(&conn, &run.id, "build", "actor", false, 0, 0).unwrap();
    conn.execute(
        "UPDATE workflow_runs SET status = 'cancelling', owner_token = 'engine', \
             lease_until = datetime('now', '+60 seconds') WHERE id = ?1",
        [&run.id],
    )
    .unwrap();

    crate::workflow::cancel_run(&conn, &run.id, "duplicate cancel").unwrap();

    let updated = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(updated.status, WorkflowRunStatus::Cancelling);
    let steps = crate::workflow::get_workflow_steps(&conn, &run.id).unwrap();
    assert_eq!(steps[0].status, WorkflowStepStatus::Pending);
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

    let write = crate::workflow::fail_workflow_run(&conn, &wf_run.id, "engine panic").unwrap();
    assert_eq!(write.status, WorkflowRunStatus::Failed);
    assert!(write.written);
    let returned_parent_id = write.parent_run_id;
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

// ── helpers for the spike baseline tests ─────────────────────────────────────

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
    // Create 10 sub-workflow runs (parent_workflow_run_id set — must be excluded). The root run
    // ends after them: a child that ends records its ended parent's totals again (#4057).
    let root_run = create_named_worktree_run(&conn, "w1", "excl-wf");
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
    complete_with_duration_cost(&conn, &root_run.id, 9999, 9.99);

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

// ── total_cost_usd / total_duration_ms recorded when a run ends (#4057) ───────

/// A step agent run of `run` that cost `cost_usd`.
fn add_agent_cost(conn: &rusqlite::Connection, run: &ConductorWorkflowRun, cost_usd: f64) {
    conn.execute(
        "INSERT INTO agent_runs (id, prompt, status, started_at, parent_run_id, cost_usd) \
         VALUES (?1, 'p', 'completed', ?2, ?3, ?4)",
        rusqlite::params![
            crate::new_id(),
            crate::test_helpers::T0,
            run.parent_run_id,
            cost_usd
        ],
    )
    .unwrap();
}

/// End `run_id` `completed` at `t0()` through the real end path.
fn complete_now(conn: &rusqlite::Connection, run_id: &str) {
    crate::workflow::update_workflow_status_at(
        conn,
        run_id,
        WorkflowRunStatus::Completed,
        None,
        None,
        crate::test_helpers::t0(),
    )
    .unwrap();
}

/// Move the start of `run_id` `ms` milliseconds before `t0()`.
fn started_ms_ago(conn: &rusqlite::Connection, run_id: &str, ms: i64) {
    started_ms_before(conn, run_id, ms, crate::test_helpers::t0());
}

/// Move the start of `run_id` `ms` milliseconds before `now`.
fn started_ms_before(
    conn: &rusqlite::Connection,
    run_id: &str,
    ms: i64,
    now: chrono::DateTime<chrono::Utc>,
) {
    let started = (now - chrono::Duration::milliseconds(ms)).to_rfc3339();
    conn.execute(
        "UPDATE workflow_runs SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![started, run_id],
    )
    .unwrap();
}

/// The stored `(total_cost_usd, total_duration_ms)` of `run_id`.
fn totals(conn: &rusqlite::Connection, run_id: &str) -> (Option<f64>, Option<i64>) {
    conn.query_row(
        "SELECT total_cost_usd, total_duration_ms FROM workflow_runs WHERE id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// The run ended at `t0()`, `ms` milliseconds after its start.
fn assert_totals(conn: &rusqlite::Connection, run_id: &str, cost: Option<f64>, ms: i64) {
    let got_ms = assert_cost(conn, run_id, cost);
    assert_eq!(got_ms, ms, "{run_id}: duration");
}

/// Check the stored cost of `run_id`, and return its duration.
fn assert_cost(conn: &rusqlite::Connection, run_id: &str, cost: Option<f64>) -> i64 {
    let (got_cost, got_ms) = totals(conn, run_id);
    match (got_cost, cost) {
        (Some(got), Some(want)) => assert!((got - want).abs() < 1e-9, "{run_id}: cost {got}"),
        (got, want) => assert_eq!(got, want, "{run_id}: cost"),
    }
    got_ms.unwrap_or_else(|| panic!("{run_id}: no total_duration_ms"))
}

#[test]
fn a_completed_run_records_its_tree_cost_and_wall_time() {
    let conn = setup_db();
    let root = create_worktree_run_at(&conn, "w1", crate::test_helpers::t0());
    let child_agent = make_parent_id(&conn, "w1");
    let child = crate::workflow::create_workflow_run_with_targets_at(
        &conn,
        "child-wf",
        Some("w1"),
        None,
        None,
        &child_agent,
        false,
        "manual",
        None,
        Some(&root.id),
        None,
        crate::test_helpers::t0(),
    )
    .unwrap();
    add_agent_cost(&conn, &root, 1.5);
    add_agent_cost(&conn, &child, 0.25);
    complete_now(&conn, &child.id);
    started_ms_ago(&conn, &root.id, 120_000);
    complete_now(&conn, &root.id);

    assert_totals(&conn, &child.id, Some(0.25), 0);
    // The child's cost is in its parent's, as in `tree_cost_usd`.
    assert_totals(&conn, &root.id, Some(1.75), 120_000);
    let run = crate::workflow::get_workflow_run(&conn, &root.id)
        .unwrap()
        .unwrap();
    assert!(run.total_duration_ms.is_some());
    assert_eq!(run.figures.total_cost_usd, Some(1.75));
    let metrics = run
        .extensions
        .get::<crate::workflow::LlmRunMetrics>()
        .expect("a run with a cost has metrics");
    assert_eq!(metrics.total_cost_usd, Some(1.75));
}

#[test]
fn a_failed_run_records_its_totals() {
    let conn = setup_db();
    let run = create_worktree_run_at(&conn, "w1", crate::test_helpers::t0());
    add_agent_cost(&conn, &run, 0.5);
    started_ms_ago(&conn, &run.id, 30_000);
    crate::workflow::fail_workflow_run_at(&conn, &run.id, "boom", crate::test_helpers::t0())
        .unwrap();
    assert_totals(&conn, &run.id, Some(0.5), 30_000);
}

#[test]
fn a_cancelled_run_records_its_totals() {
    let conn = setup_db();
    let run = create_worktree_run_at(&conn, "w1", crate::test_helpers::t0());
    add_agent_cost(&conn, &run, 0.75);
    // `cancel_run` ends the run at the real time (runkon-ops' cancel reads the clock itself), so
    // the start is moved back from one reading of it. The window is as wide as before (a minute),
    // and the run's three hours keep it clear of a start in the future.
    let hours = 3 * 3_600_000;
    started_ms_before(&conn, &run.id, hours, chrono::Utc::now());
    crate::workflow::cancel_run(&conn, &run.id, "user requested").unwrap();
    let status = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap()
        .status
        .clone();
    assert_eq!(status, WorkflowRunStatus::Cancelled);
    let got_ms = assert_cost(&conn, &run.id, Some(0.75));
    assert!(
        (hours - 30_000..hours + 30_000).contains(&got_ms),
        "duration {got_ms}"
    );
}

#[test]
fn a_run_with_no_recorded_cost_has_a_duration_and_no_cost() {
    let conn = setup_db();
    let run = create_worktree_run_at(&conn, "w1", crate::test_helpers::t0());
    started_ms_ago(&conn, &run.id, 10_000);
    complete_now(&conn, &run.id);
    assert_totals(&conn, &run.id, None, 10_000);
}

#[test]
fn resuming_a_run_clears_its_totals_until_it_ends_again() {
    let conn = setup_db();
    let run = create_worktree_run_at(&conn, "w1", crate::test_helpers::t0());
    add_agent_cost(&conn, &run, 2.0);
    let now = crate::test_helpers::t0();
    crate::workflow::fail_workflow_run_at(&conn, &run.id, "boom", now).unwrap();
    assert_eq!(totals(&conn, &run.id).0, Some(2.0));

    crate::workflow::manager::lifecycle::mark_run_resuming_at(&conn, &run.id, now).unwrap();
    assert_eq!(totals(&conn, &run.id), (None, None));
    let resumed = crate::workflow::get_workflow_run(&conn, &run.id)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.total_duration_ms, None);

    add_agent_cost(&conn, &run, 1.0);
    complete_now(&conn, &run.id);
    assert_eq!(totals(&conn, &run.id).0, Some(3.0));
    assert_eq!(totals(&conn, &run.id).1, Some(0));
}

/// The terminal transition the TUI and web pollers report for `run`.
fn transition_of(run: &ConductorWorkflowRun) -> crate::notify::WorkflowTerminalTransition {
    crate::notify::WorkflowTerminalTransition {
        run_id: run.id.clone(),
        workflow_name: run.display_name().to_string(),
        target_label: run.target_label.clone(),
        succeeded: run.status == WorkflowRunStatus::Completed,
        parent_workflow_run_id: run.parent_workflow_run_id.clone(),
        repo_slug: "repo".into(),
        branch: "main".into(),
        duration_ms: run.total_duration_ms.map(|ms| ms as u64),
        error: None,
        repo_id: run.repo_id.clone(),
        worktree_id: run.worktree_id.clone(),
    }
}

#[test]
fn recorded_costs_give_a_spike_baseline_and_a_cost_spike() {
    let conn = setup_db();
    // Five ordinary runs that cost $1 each and took 60 to 100 seconds, ended through the
    // real end path.
    for i in 0..5 {
        let run = create_named_worktree_run(&conn, "w1", "spiky-wf");
        add_agent_cost(&conn, &run, 1.0);
        started_ms_ago(&conn, &run.id, 60_000 + i * 10_000);
        complete_now(&conn, &run.id);
    }
    // A dry run is left out of the baseline.
    let dry_agent = make_parent_id(&conn, "w1");
    let dry = crate::workflow::create_workflow_run(
        &conn,
        "spiky-wf",
        Some("w1"),
        &dry_agent,
        true,
        "manual",
        None,
    )
    .unwrap();
    add_agent_cost(&conn, &dry, 100.0);
    complete_now(&conn, &dry.id);

    let baseline = crate::workflow::get_workflow_spike_baseline_at(
        &conn,
        "spiky-wf",
        30,
        5,
        crate::test_helpers::t0(),
    )
    .unwrap()
    .expect("five recorded runs give a baseline");
    assert_eq!(baseline.run_count, 5);
    assert!((baseline.avg_cost_usd - 1.0).abs() < 1e-9, "{baseline:?}");
    // p75 of five runs is the fourth shortest: 90 seconds.
    assert!(
        (90_000.0..100_000.0).contains(&baseline.p75_duration_ms),
        "{baseline:?}"
    );

    // An expensive run: the baseline it is compared with includes it, as when the pollers see
    // it end.
    let expensive = create_named_worktree_run(&conn, "w1", "spiky-wf");
    add_agent_cost(&conn, &expensive, 5.0);
    started_ms_ago(&conn, &expensive.id, 30_000);
    complete_now(&conn, &expensive.id);
    let baseline = crate::workflow::get_workflow_spike_baseline_at(
        &conn,
        "spiky-wf",
        30,
        5,
        crate::test_helpers::t0(),
    )
    .unwrap()
    .unwrap();
    assert!(
        (baseline.avg_cost_usd - 10.0 / 6.0).abs() < 1e-9,
        "{baseline:?}"
    );

    let run = crate::workflow::get_workflow_run(&conn, &expensive.id)
        .unwrap()
        .unwrap();
    let events =
        crate::notify::anomalies::spike_events(None, &baseline, &transition_of(&run), &run.run);
    let cost_spike = events
        .iter()
        .find(|e| e.kind == "workflow_run.cost_spike")
        .expect("a cost-spike event");
    let multiple: f64 = cost_spike.fields["multiple"].parse().unwrap();
    assert!((multiple - 3.0).abs() < 1e-9, "multiple {multiple}");
    let cost: f64 = cost_spike.fields["cost_usd"].parse().unwrap();
    assert!((cost - 5.0).abs() < 1e-9, "cost {cost}");
    assert!(
        events
            .iter()
            .any(|e| e.kind == "workflow_run.duration_spike"),
        "the run has a duration, so a duration-spike event is built too"
    );

    // Firing runs the user's cost-spike hook, once however often the run is seen.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dedup.db");
    crate::test_helpers::open_test_db_file(&db);
    let dedup: std::sync::Arc<dyn runkon_notify::DedupStore> =
        std::sync::Arc::new(crate::notify::SqliteDedupStore::new(db));
    let out = dir.path().join("out.txt");
    let hooks = vec![crate::config::HookConfig::shell(
        "workflow_run.cost_spike",
        format!("echo $RUNKON_NOTIFY_FIELD_RUN_ID >> {}", out.display()),
    )];
    let fire = |t: &crate::notify::WorkflowTerminalTransition, run: &ConductorWorkflowRun| {
        crate::notify::fire_spike_notifications_at(
            &conn,
            &crate::config::NotificationConfig::default(),
            crate::notify::NotifyHooks::user_only(&hooks),
            dedup.clone(),
            t,
            &run.run,
            crate::test_helpers::t0(),
        );
    };
    // Runs that aren't compared fire nothing. Each has its own run ID, so dedup can't hide
    // a firing.
    let dry = crate::workflow::get_workflow_run(&conn, &dry.id)
        .unwrap()
        .unwrap();
    fire(&transition_of(&dry), &dry);
    let mut sub_workflow = transition_of(&run);
    sub_workflow.run_id = "sub-workflow-run".into();
    sub_workflow.parent_workflow_run_id = Some("parent-run".into());
    fire(&sub_workflow, &run);
    let mut failed = transition_of(&run);
    failed.run_id = "failed-run".into();
    failed.succeeded = false;
    fire(&failed, &run);

    for _ in 0..2 {
        fire(&transition_of(&run), &run);
    }
    // Hooks run on detached threads: wait for the line, then give a second firing time to show.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&out).is_ok_and(|s| s.ends_with('\n'))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        format!("{}\n", run.id)
    );
}

// ────────────────────────────────────────────────────────────────────────
// Tests for list_defs
// ────────────────────────────────────────────────────────────────────────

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
fn test_list_defs_propagates_io_error() {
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

    let result = crate::workflow::list_defs(tmp.path().to_str().unwrap(), "/nonexistent");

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
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);
    crate::workflow::approve_gate(&conn, &step_id, "alice", Some("looks good"), None).unwrap();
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
    set_step_status(&conn, &step_id, WorkflowStepStatus::Waiting);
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
            exclude_dismissed: false,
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
fn test_load_workflow_history_counts_only_completed_runs() {
    let conn = setup_db();
    seed_estimation_history(&conn);

    let history = crate::workflow::load_workflow_history(&conn, None, "est-wf").unwrap();
    let est = history.estimate_run(&[], None, "2024-01-03T00:00:00Z", &[]);
    // The median of the 10- and 20-minute runs is the lower one.
    assert_eq!(est.whole_run.unwrap().point_ms, 600_000);
    assert!(
        history.step_estimates().is_empty(),
        "got {:?}",
        history.step_estimates()
    );
}

/// A completed run of `workflow` that started at midnight, with `(name, start, end)` steps in
/// minutes since then. It ends with its last step.
fn seed_past_run(
    conn: &rusqlite::Connection,
    workflow: &str,
    steps: &[(&str, i64, i64)],
) -> String {
    let id = create_named_worktree_run(conn, "w1", workflow).id.clone();
    let end = steps.last().unwrap().2;
    set_run_times(conn, &id, "completed", &minute(0), Some(&minute(end)));
    for (position, (name, from, to)) in steps.iter().enumerate() {
        insert_timed_step(
            conn,
            &id,
            name,
            position as i64,
            "completed",
            Some(&minute(*from)),
            Some(&minute(*to)),
        );
    }
    id
}

/// `min` minutes after midnight.
fn minute(min: i64) -> String {
    format!("2024-01-01T{:02}:{:02}:00Z", min / 60, min % 60)
}

/// The time left, in minutes, in a run of `workflow` that has just finished `plan`.
fn minutes_left_after_plan(conn: &rusqlite::Connection, workflow: &str) -> i64 {
    let plan = WorkflowRunStep {
        step_name: "plan".into(),
        status: WorkflowStepStatus::Completed,
        started_at: Some(minute(0)),
        ..Default::default()
    };
    let history = crate::workflow::load_workflow_history(conn, None, workflow).unwrap();
    let est = history.estimate_run(&[plan], None, &minute(0), &[]);
    est.remaining.unwrap().remaining_ms / 60_000
}

#[test]
fn an_external_wait_is_left_out_of_the_usual_times_and_the_time_left() {
    let conn = setup_db();
    let run = seed_past_run(&conn, "ext-wf", &[("plan", 0, 5), ("verify", 5, 45)]);
    // The wait has no `step_id`, so it is no step's own: it stays out of `verify`'s usual time.
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, kind, detail, started_at, ended_at) \
         VALUES ('w', ?1, 'external', 'ci', ?2, ?3)",
        rusqlite::params![run, minute(10), minute(40)],
    )
    .unwrap();

    let history = crate::workflow::load_workflow_history(&conn, None, "ext-wf").unwrap();
    assert_eq!(history.step_estimates()["verify"].point_ms, 10 * 60_000);
    assert_eq!(history.step_estimates()["plan"].point_ms, 5 * 60_000);
    let est = history.estimate_run(&[], None, &minute(0), &[]);
    assert_eq!(est.whole_run.unwrap().point_ms, 15 * 60_000);
    assert_eq!(minutes_left_after_plan(&conn, "ext-wf"), 10);
}

#[test]
fn an_hour_at_a_person_gate_does_not_change_the_time_left() {
    let conn = setup_db();
    seed_past_run(&conn, "plain-wf", &[("plan", 0, 5), ("implement", 5, 15)]);
    let gated = seed_past_run(
        &conn,
        "gated-wf",
        &[("plan", 0, 5), ("approve", 5, 65), ("implement", 65, 75)],
    );
    conn.execute(
        "UPDATE workflow_run_steps SET role = 'gate', gate_type = 'human_approval' \
         WHERE workflow_run_id = ?1 AND step_name = 'approve'",
        [&gated],
    )
    .unwrap();

    assert_eq!(minutes_left_after_plan(&conn, "plain-wf"), 10);
    assert_eq!(minutes_left_after_plan(&conn, "gated-wf"), 10);
    let history = crate::workflow::load_workflow_history(&conn, None, "gated-wf").unwrap();
    let mut names: Vec<&String> = history.step_estimates().keys().collect();
    names.sort();
    assert_eq!(names, ["implement", "plan"], "a gate has no working time");
}

/// A row of `workflow_run_waits` of `kind` in `run` from minute `from` to `to`, recorded against
/// the step `step_id`, as runkon's store writes one.
fn step_wait(
    conn: &rusqlite::Connection,
    run: &str,
    step_id: Option<&str>,
    kind: &str,
    from: i64,
    to: i64,
) {
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, step_id, kind, detail, started_at, ended_at) \
         VALUES (?1, ?2, ?3, ?4, 'wait', ?5, ?6)",
        rusqlite::params![
            crate::new_id(),
            run,
            step_id,
            kind,
            minute(from),
            minute(to)
        ],
    )
    .unwrap();
}

/// The row id of the step at `position` of a run from [`seed_past_run`].
fn step_id_of(run: &str, position: i64) -> String {
    format!("{run}-{position}")
}

/// Three past runs of `ci-wf` whose `wait-for-checks` spent all its 10 minutes (600 s) waiting
/// for CI in the `external` pool.
fn seed_runs_that_waited_for_ci(conn: &rusqlite::Connection) {
    for _ in 0..3 {
        let run = seed_past_run(
            conn,
            "ci-wf",
            &[
                ("plan", 0, 5),
                ("wait-for-checks", 5, 15),
                ("merge", 15, 17),
            ],
        );
        step_wait(conn, &run, Some(&step_id_of(&run, 1)), "external", 5, 15);
    }
}

#[test]
fn a_steps_own_external_wait_counts_in_its_usual_time() {
    let conn = setup_db();
    seed_runs_that_waited_for_ci(&conn);

    let history = crate::workflow::load_workflow_history(&conn, None, "ci-wf").unwrap();
    assert_eq!(
        history.step_estimates()["wait-for-checks"].point_ms,
        600_000,
        "the step's 600 s of waiting for CI"
    );
    assert_eq!(history.step_estimates()["plan"].point_ms, 5 * 60_000);
    assert_eq!(history.step_estimates()["merge"].point_ms, 2 * 60_000);
}

#[test]
fn the_time_left_and_the_whole_run_leave_a_steps_external_wait_out() {
    let conn = setup_db();
    seed_runs_that_waited_for_ci(&conn);

    let history = crate::workflow::load_workflow_history(&conn, None, "ci-wf").unwrap();
    let est = history.estimate_run(&[], None, &minute(0), &[]);
    assert_eq!(
        est.whole_run.unwrap().point_ms,
        7 * 60_000,
        "17 minutes less the 10 of waiting"
    );
    assert_eq!(
        minutes_left_after_plan(&conn, "ci-wf"),
        2,
        "only `merge` works"
    );
}

#[test]
fn waits_for_a_pool_place_or_a_person_stay_out_of_a_steps_usual_time() {
    let conn = setup_db();
    // `implement` waits 10 of its 20 minutes for a pool place that runkon records against it.
    let pooled = seed_past_run(&conn, "pool-wf", &[("plan", 0, 5), ("implement", 5, 25)]);
    step_wait(&conn, &pooled, Some(&step_id_of(&pooled, 1)), "pool", 5, 15);
    // `review` runs beside a gate at which a person answers after 50 of its 60 minutes.
    let gated = seed_past_run(
        &conn,
        "person-wf",
        &[("plan", 0, 5), ("approve", 10, 60), ("review", 5, 65)],
    );
    conn.execute(
        "UPDATE workflow_run_steps SET role = 'gate', gate_type = 'human_approval' \
         WHERE workflow_run_id = ?1 AND step_name = 'approve'",
        [&gated],
    )
    .unwrap();

    let pool = crate::workflow::load_workflow_history(&conn, None, "pool-wf").unwrap();
    assert_eq!(pool.step_estimates()["implement"].point_ms, 10 * 60_000);
    let person = crate::workflow::load_workflow_history(&conn, None, "person-wf").unwrap();
    assert_eq!(person.step_estimates()["review"].point_ms, 10 * 60_000);
    assert!(!person.step_estimates().contains_key("approve"));
}

/// A completed run of `release` in `repo` whose one step `wait-for-checks` took `secs` seconds.
fn seed_release_run(conn: &rusqlite::Connection, repo: &str, secs: i64) {
    let id = create_named_worktree_run(conn, "w1", "release").id.clone();
    conn.execute(
        "UPDATE workflow_runs SET repo_id = ?2 WHERE id = ?1",
        rusqlite::params![id, repo],
    )
    .unwrap();
    let end = format!("2024-01-01T00:{:02}:{:02}Z", secs / 60, secs % 60);
    set_run_times(conn, &id, "completed", &minute(0), Some(&end));
    let start = minute(0);
    insert_timed_step(
        conn,
        &id,
        "wait-for-checks",
        0,
        "completed",
        Some(&start),
        Some(&end),
    );
}

#[test]
fn each_repo_has_its_own_history_of_a_workflow() {
    let conn = setup_db();
    crate::test_helpers::insert_test_repo(&conn, "r2", "ci-repo", "/tmp/ci-repo");
    crate::test_helpers::insert_test_repo(&conn, "r3", "new-repo", "/tmp/new-repo");
    for _ in 0..3 {
        seed_release_run(&conn, "r1", 3);
        seed_release_run(&conn, "r2", 600);
    }

    let keys = [
        (Some("r1"), "release"),
        (Some("r2"), "release"),
        (Some("r3"), "release"),
    ];
    let loaded = crate::workflow::load_workflow_histories(&conn, &keys, &[]).unwrap();
    let of = |repo: &str| &loaded.histories[&(Some(repo.to_string()), "release".to_string())];
    let usual = |repo: &str| of(repo).step_estimates()["wait-for-checks"].point_ms;
    assert_eq!(usual("r1"), 3_000);
    assert_eq!(usual("r2"), 600_000);
    assert!(of("r3").step_estimates().is_empty());
    assert!(of("r3").timelines().is_empty());
    let whole = |repo: &str| {
        of(repo)
            .estimate_run(&[], None, &minute(0), &[])
            .whole_run
            .map(|e| e.point_ms)
    };
    assert_eq!(whole("r1"), Some(3_000));
    assert_eq!(whole("r2"), Some(600_000));
    assert_eq!(whole("r3"), None, "no other repo's times");

    let one = crate::workflow::load_workflow_history(&conn, Some("r2"), "release").unwrap();
    assert_eq!(one.timelines(), of("r2").timelines());
    assert!(
        crate::workflow::load_workflow_history(&conn, None, "release")
            .unwrap()
            .timelines()
            .is_empty(),
        "runs without a repo have their own history"
    );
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
        duration_ms: ended_ms - started_ms,
    };
    let timelines =
        crate::workflow::get_completed_run_timelines(&conn, None, "est-wf", 10).unwrap();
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
        crate::workflow::get_completed_run_timelines(&conn, None, "other-wf", 10)
            .unwrap()
            .is_empty()
    );
}

/// The histories of several workflows, read together (#4495), are those each workflow's own
/// lookup gives: one with a dry run and runs that didn't complete, one with more runs than a
/// history keeps, and one without any. The waits of the runs asked for come with them.
#[test]
fn load_workflow_histories_match_each_workflows_own_history() {
    let conn = setup_db();
    let (older, _) = seed_estimation_history(&conn);
    insert_timed_step(
        &conn,
        &older,
        "plan",
        0,
        "completed",
        Some("2024-01-01T00:00:01Z"),
        Some("2024-01-01T00:02:00Z"),
    );
    let limit = crate::workflow::estimation::HISTORY_RUN_LIMIT;
    for i in 0..limit + 3 {
        let id = create_named_worktree_run(&conn, "w1", "many-wf").id.clone();
        let start = format!("2024-02-{:02}T00:00:00Z", i + 1);
        let end = format!("2024-02-{:02}T00:{:02}:00Z", i + 1, i + 1);
        set_run_times(&conn, &id, "completed", &start, Some(&end));
        insert_timed_step(&conn, &id, "plan", 0, "completed", Some(&start), Some(&end));
    }
    let live = create_named_worktree_run(&conn, "w1", "many-wf").id.clone();
    set_run_times(&conn, &live, "running", "2024-03-01T00:00:00Z", None);
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, kind, detail, started_at, ended_at) \
         VALUES ('w', ?1, 'external', 'ci', '2024-03-01T00:01:00Z', '2024-03-01T00:02:00Z')",
        [&live],
    )
    .unwrap();

    let names = ["est-wf", "many-wf", "no-wf"];
    let keys: [(Option<&str>, &str); 3] = names.map(|name| (None, name));
    let loaded = crate::workflow::load_workflow_histories(&conn, &keys, &[live.as_str()]).unwrap();
    assert_eq!(loaded.histories.len(), names.len());
    let of = |name: &str| &loaded.histories[&(None, name.to_string())];
    for name in names {
        let one = crate::workflow::load_workflow_history(&conn, None, name).unwrap();
        assert_eq!(of(name).timelines(), one.timelines(), "{name}");
    }
    assert_eq!(of("many-wf").timelines().len(), limit);
    assert!(of("no-wf").timelines().is_empty());
    let waits =
        crate::workflow::load_run_waits(&conn, &[live.as_str()], chrono::Utc::now()).unwrap();
    assert_eq!(loaded.waits, waits);
    assert_eq!(loaded.waits[&live].len(), 1);
}

/// The ancestry of runs that share an ancestor (#4495): each chain runs from the run to the
/// root, the shared ancestor has one row, and a seed that isn't a run has no chain.
#[test]
fn run_ancestry_gives_each_chain_and_one_row_per_run() {
    use crate::test_helpers::insert_test_wf_run;
    let conn = setup_db();
    insert_test_wf_run(&conn, "root", "ticket-to-pr", "running", None);
    for (id, parent) in [("mid", "root"), ("a", "mid"), ("b", "mid")] {
        insert_test_wf_run(&conn, id, "iterate-pr", "running", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?2 WHERE id = ?1",
            [id, parent],
        )
        .unwrap();
    }
    let seeds: Vec<String> = ["a", "b", "root", "nope"].map(String::from).to_vec();
    let ancestry = crate::workflow::RunAncestry::read(&conn, &seeds).unwrap();
    assert_eq!(ancestry.chains["a"], ["a", "mid", "root"]);
    assert_eq!(ancestry.chains["b"], ["b", "mid", "root"]);
    assert_eq!(ancestry.chains["root"], ["root"]);
    assert!(!ancestry.chains.contains_key("nope"));
    assert_eq!(ancestry.rows.len(), 4);
    assert_eq!(ancestry.root_of("a"), "root");
    assert_eq!(ancestry.root_of("nope"), "nope");
}

// ---------------------------------------------------------------------------
// The wake counter (#4130): a run's end wakes the queue runner
// ---------------------------------------------------------------------------

#[test]
fn a_run_status_written_to_an_end_raises_the_wake_counter() {
    use crate::test_helpers::wake_count;
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let before = wake_count(&conn);

    // A status that isn't an end wakes no one.
    crate::workflow::update_workflow_status(&conn, &run.id, WorkflowRunStatus::Running, None, None)
        .unwrap();
    assert_eq!(wake_count(&conn), before);

    crate::workflow::update_workflow_status(
        &conn,
        &run.id,
        WorkflowRunStatus::Completed,
        Some("done"),
        None,
    )
    .unwrap();
    assert_eq!(wake_count(&conn), before + 1);

    // A guarded write to a run that already ended keeps its status and wakes no one.
    let kept = crate::workflow::update_workflow_status_guarded(
        &conn,
        &run.id,
        WorkflowRunStatus::Failed,
        None,
        Some("late"),
    )
    .unwrap();
    assert!(matches!(
        kept,
        runkon_flow::traits::persistence::RunStatusWrite::Kept { .. }
    ));
    assert_eq!(wake_count(&conn), before + 1);

    // No such run: nothing changed.
    crate::workflow::update_workflow_status(
        &conn,
        "no-such-run",
        WorkflowRunStatus::Completed,
        None,
        None,
    )
    .unwrap();
    assert_eq!(wake_count(&conn), before + 1);
}

#[test]
fn cancelling_a_run_raises_the_wake_counter() {
    use crate::test_helpers::wake_count;
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    let before = wake_count(&conn);
    crate::workflow::cancel_run(&conn, &run.id, "user requested").unwrap();
    assert!(wake_count(&conn) > before);
}

#[test]
fn cancelling_a_usage_limit_resume_raises_the_wake_counter() {
    use crate::test_helpers::wake_count;
    let conn = setup_db();
    let run = create_worktree_run(&conn, "w1");
    conn.execute(
        "UPDATE workflow_runs SET status = 'failed', resume_after = '2099-01-01T00:00:00Z', \
         resume_waiter_pid = NULL WHERE id = ?1",
        [&run.id],
    )
    .unwrap();
    let before = wake_count(&conn);
    crate::workflow::cancel_run(&conn, &run.id, "no wait").unwrap();
    assert_eq!(wake_count(&conn), before + 1);
    let status: String = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1",
            [&run.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "cancelled");
}

// ── dismiss_run and the exclude_dismissed filter (#4078) ──────────────────

fn set_run_status(conn: &rusqlite::Connection, run_id: &str, status: &str) {
    conn.execute(
        "UPDATE workflow_runs SET status = ?1 WHERE id = ?2",
        rusqlite::params![status, run_id],
    )
    .unwrap();
}

#[test]
fn dismiss_run_accepts_every_ended_status_and_undoes() {
    let conn = setup_db();
    for status in [
        "completed",
        "failed",
        "stopped",
        "needs_resume",
        "cancelled",
    ] {
        let run = create_worktree_run(&conn, "w1");
        set_run_status(&conn, &run.id, status);
        let dismissed = crate::workflow::dismiss_run(&conn, &run.id, true).unwrap();
        assert!(dismissed.dismissed, "{status} run must be dismissable");
        assert_eq!(dismissed.status.to_string(), status, "status is kept");
        let undone = crate::workflow::dismiss_run(&conn, &run.id, false).unwrap();
        assert!(!undone.dismissed, "{status} run must be undismissable");
        assert_eq!(undone.status.to_string(), status);
    }
}

#[test]
fn dismiss_run_refuses_a_live_run() {
    let conn = setup_db();
    for status in ["pending", "running", "waiting", "cancelling"] {
        let run = create_worktree_run(&conn, "w1");
        set_run_status(&conn, &run.id, status);
        let err = crate::workflow::dismiss_run(&conn, &run.id, true).unwrap_err();
        assert!(
            matches!(err, crate::error::ConductorError::RunNotDismissable(_)),
            "{status}: {err}"
        );
        assert!(err.to_string().contains(status), "{status}: {err}");
        let run = crate::workflow::get_workflow_run(&conn, &run.id)
            .unwrap()
            .unwrap();
        assert!(!run.dismissed, "{status} run must stay undismissed");
    }
}

#[test]
fn dismiss_run_unknown_id_is_not_found() {
    let conn = setup_db();
    let err = crate::workflow::dismiss_run(&conn, "no-such-run", true).unwrap_err();
    assert!(matches!(
        err,
        crate::error::ConductorError::WorkflowRunNotFound { .. }
    ));
}

#[test]
fn is_ended_for_dismissal_covers_needs_resume() {
    use crate::workflow::is_ended_for_dismissal;
    assert!(is_ended_for_dismissal(&WorkflowRunStatus::NeedsResume));
    assert!(is_ended_for_dismissal(&WorkflowRunStatus::Completed));
    assert!(!is_ended_for_dismissal(&WorkflowRunStatus::Running));
    assert!(!is_ended_for_dismissal(&WorkflowRunStatus::Cancelling));
}

#[test]
fn list_workflow_runs_page_exclude_dismissed_drops_only_the_dismissed_run() {
    let conn = setup_db();
    let kept = create_worktree_run(&conn, "w1");
    let gone = create_worktree_run(&conn, "w1");
    set_run_status(&conn, &kept.id, "failed");
    set_run_status(&conn, &gone.id, "failed");
    crate::workflow::dismiss_run(&conn, &gone.id, true).unwrap();
    let statuses = [WorkflowRunStatus::Failed];
    let ids = |exclude_dismissed: bool| -> Vec<String> {
        let f = crate::workflow::WorkflowRunListFilter {
            exclude_dismissed,
            ..page_filter(&statuses, false, 50, 0)
        };
        crate::workflow::list_workflow_runs_page(&conn, &f)
            .unwrap()
            .into_iter()
            .map(|r| r.id.clone())
            .collect()
    };
    let filtered = ids(true);
    assert!(filtered.contains(&kept.id));
    assert!(!filtered.contains(&gone.id));
    let all = ids(false);
    assert!(all.contains(&kept.id));
    assert!(all.contains(&gone.id), "the default keeps dismissed runs");
}

#[test]
fn scoped_run_lists_exclude_dismissed_only_when_asked() {
    let conn = setup_db();
    let kept = create_repo_run(&conn, "r1");
    let gone = create_repo_run(&conn, "r1");
    let wt_kept = create_worktree_run(&conn, "w1");
    let wt_gone = create_worktree_run(&conn, "w1");
    for id in [&kept.id, &gone.id, &wt_kept.id, &wt_gone.id] {
        set_run_status(&conn, id, "stopped");
    }
    crate::workflow::dismiss_run(&conn, &gone.id, true).unwrap();
    crate::workflow::dismiss_run(&conn, &wt_gone.id, true).unwrap();
    let flags = |exclude_dismissed| crate::workflow::RunListFlags {
        exclude_dismissed,
        ..Default::default()
    };
    let ids = |runs: Vec<ConductorWorkflowRun>| -> Vec<String> {
        runs.into_iter().map(|r| r.id.clone()).collect()
    };

    let repo = |x| {
        ids(crate::workflow::list_workflow_runs_by_repo_id_filtered(
            &conn,
            "r1",
            50,
            0,
            None,
            flags(x),
        )
        .unwrap())
    };
    assert!(repo(true).contains(&kept.id));
    assert!(!repo(true).contains(&gone.id));
    assert!(repo(false).contains(&gone.id));

    let wt = |x| {
        ids(crate::workflow::list_workflow_runs_filtered_paginated(
            &conn,
            "w1",
            None,
            50,
            0,
            flags(x),
        )
        .unwrap())
    };
    assert!(wt(true).contains(&wt_kept.id));
    assert!(!wt(true).contains(&wt_gone.id));
    assert!(wt(false).contains(&wt_gone.id));

    let all = |x| {
        ids(crate::workflow::list_all_workflow_runs_filtered_paginated(
            &conn,
            None,
            50,
            0,
            flags(x),
        )
        .unwrap())
    };
    assert!(!all(true).contains(&gone.id));
    assert!(!all(true).contains(&wt_gone.id));
    assert!(all(true).contains(&kept.id));
    assert!(all(false).contains(&gone.id));
}
