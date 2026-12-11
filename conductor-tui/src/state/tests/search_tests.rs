//! Per-pane `/` search (#3658): search state, matching, find and the
//! filtering of each list pane.

use super::*;

// ── SearchState ─────────────────────────────────────────────────────────────

#[test]
fn search_state_open_keeps_query_and_confirm_trims() {
    let mut s = SearchState {
        editing: false,
        query: "fix".to_string(),
    };
    s.open();
    assert!(s.editing);
    assert_eq!(s.query, "fix");
    s.push(' ');
    s.confirm();
    assert!(!s.editing);
    assert_eq!(s.query, "fix");
    assert_eq!(s.query_lower().as_deref(), Some("fix"));
}

#[test]
fn search_state_clear_drops_query() {
    let mut s = SearchState::default();
    s.open();
    s.push('A');
    s.push('b');
    s.backspace();
    assert_eq!(s.query_lower().as_deref(), Some("a"));
    s.clear();
    assert!(!s.editing);
    assert!(!s.is_on());
    assert_eq!(s.query_lower(), None);
}

#[test]
fn blank_query_is_no_search() {
    let s = SearchState {
        editing: true,
        query: "   ".to_string(),
    };
    assert!(!s.is_on());
    assert_eq!(s.query_lower(), None);
}

// ── matching ───────────────────────────────────────────────────────────────

#[test]
fn matches_is_case_insensitive_substring() {
    assert!(matches("Fix-Login-Bug", "login"));
    assert!(!matches("feat-docs", "login"));
    assert!(matches("anything", ""));
}

#[test]
fn match_ranges_finds_every_case_insensitive_match() {
    assert_eq!(
        match_ranges("Needle and NEEDLE", "needle"),
        vec![0..6, 11..17]
    );
    assert!(match_ranges("haystack", "needle").is_empty());
    assert!(match_ranges("haystack", "").is_empty());
}

#[test]
fn match_ranges_is_safe_on_multibyte_text() {
    let text = "héllo wörld — ÉCHO";
    let ranges = match_ranges(text, "é");
    assert_eq!(ranges.len(), 2);
    for r in &ranges {
        assert!(text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
        assert_eq!(text[r.clone()].to_lowercase(), "é");
    }
    // A char whose lowercase form has a different byte length (İ → i̇).
    let ranges = match_ranges("İstanbul", "stan");
    assert_eq!(ranges.len(), 1);
    assert_eq!(&"İstanbul"[ranges[0].clone()], "stan");
}

#[test]
fn match_ranges_non_ascii_cases_slice_text_correctly() {
    // A match spanning several non-ASCII chars, case-insensitively.
    let text = "Ünïcödé — ÜNÏ";
    let ranges = match_ranges(text, "ünï");
    assert_eq!(ranges.len(), 2);
    assert_eq!(&text[ranges[0].clone()], "Ünï");
    assert_eq!(&text[ranges[1].clone()], "ÜNÏ");

    // Adjacent matches stay non-overlapping.
    let text = "ééé—";
    assert_eq!(match_ranges(text, "éé"), vec![0..4]);

    // ASCII query against text with an em dash and curly quotes.
    let text = "“Done” — all checks ✓ done";
    let ranges = match_ranges(text, "done");
    assert_eq!(ranges.len(), 2);
    for r in &ranges {
        assert_eq!(text[r.clone()].to_lowercase(), "done");
    }

    // A match at the very end of the text.
    let text = "résumé — ÉTÉ";
    let ranges = match_ranges(text, "été");
    assert_eq!(ranges.len(), 1);
    assert_eq!(&text[ranges[0].clone()], "ÉTÉ");
    assert_eq!(ranges[0].end, text.len());

    // A query longer than the text matches nothing.
    assert!(match_ranges("é", "éé").is_empty());
}

// ── next_match (find) ───────────────────────────────────────────────────────

fn rows(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|s| s.to_string()).collect()
}

#[test]
fn next_match_wraps_forward_and_backward() {
    let r = rows(&["a", "hit", "b", "hit"]);
    let text = |i: usize| r.get(i).cloned();
    assert_eq!(next_match(4, 1, true, false, "hit", text), Some(3));
    assert_eq!(next_match(4, 3, true, false, "hit", text), Some(1));
    assert_eq!(next_match(4, 1, false, false, "hit", text), Some(3));
    assert_eq!(next_match(4, 3, false, false, "hit", text), Some(1));
}

#[test]
fn next_match_include_current_stays_on_a_matching_row() {
    let r = rows(&["a", "hit", "b"]);
    let text = |i: usize| r.get(i).cloned();
    assert_eq!(next_match(3, 1, true, true, "hit", text), Some(1));
    assert_eq!(next_match(3, 2, true, true, "hit", text), Some(1));
}

#[test]
fn next_match_single_match_wraps_to_itself_and_none_without_match() {
    let r = rows(&["a", "hit", "b"]);
    let text = |i: usize| r.get(i).cloned();
    assert_eq!(next_match(3, 1, true, false, "hit", text), Some(1));
    assert_eq!(next_match(3, 0, true, false, "zzz", text), None);
    assert_eq!(next_match(0, 0, true, false, "hit", text), None);
}

#[test]
fn next_match_skips_rows_without_text() {
    let text = |i: usize| (i != 1).then(|| "hit".to_string());
    assert_eq!(next_match(3, 0, true, false, "hit", text), Some(2));
}

#[test]
fn find_in_agent_log_skips_run_separators_and_leaves_cursor_without_match() {
    let mut state = AppState::new();
    let mut e1 = make_event("e1", "run-1");
    e1.summary = "read file".to_string();
    let mut e2 = make_event("e2", "run-2");
    e2.summary = "edit file".to_string();
    state.data.agent_events = vec![e1, e2];
    state.data.agent_run_info = std::collections::HashMap::from([
        ("run-1".to_string(), (1, None, "t".to_string())),
        ("run-2".to_string(), (2, None, "t".to_string())),
    ]);
    // Visual rows: [sep1, e1, sep2, e2]
    state.search_mut(SearchPane::AgentLog).query = "edit".to_string();
    assert!(state.find_match(SearchPane::AgentLog, true, true));
    assert_eq!(state.agent_list_state.borrow().selected(), Some(3));

    state.search_mut(SearchPane::AgentLog).query = "nothing".to_string();
    assert!(!state.find_match(SearchPane::AgentLog, true, false));
    assert_eq!(state.agent_list_state.borrow().selected(), Some(3));
}

#[test]
fn find_in_event_detail_sets_scroll_offset() {
    let mut state = AppState::new();
    state.modal = Modal::EventDetail {
        title: "t".to_string(),
        body: "one\ntwo NEEDLE\nthree".to_string(),
        line_count: 3,
        scroll_offset: 0,
        horizontal_offset: 0,
    };
    state.search_mut(SearchPane::EventDetail).query = "needle".to_string();
    state.on_search_changed(SearchPane::EventDetail);
    assert!(matches!(
        state.modal,
        Modal::EventDetail {
            scroll_offset: 1,
            ..
        }
    ));
}

// ── focused pane ─────────────────────────────────────────────────────────────

#[test]
fn focused_search_pane_follows_focus() {
    let mut state = AppState::new();
    assert_eq!(state.focused_search_pane(), Some(SearchPane::Dashboard));

    state.view = View::RepoDetail;
    for (focus, pane) in [
        (RepoDetailFocus::Info, None),
        (RepoDetailFocus::Worktrees, Some(SearchPane::RepoWorktrees)),
        (RepoDetailFocus::Tickets, Some(SearchPane::RepoTickets)),
        (RepoDetailFocus::Prs, Some(SearchPane::RepoPrs)),
        (RepoDetailFocus::RepoAgent, Some(SearchPane::RepoAgentLog)),
        (RepoDetailFocus::RepoAgentPromptInput, None),
    ] {
        state.repo_detail_focus = focus;
        assert_eq!(state.focused_search_pane(), pane, "{focus:?}");
    }

    state.view = View::WorktreeDetail;
    state.worktree_detail_focus = WorktreeDetailFocus::LogPanel;
    assert_eq!(state.focused_search_pane(), Some(SearchPane::AgentLog));
    state.worktree_detail_focus = WorktreeDetailFocus::InfoPanel;
    assert_eq!(state.focused_search_pane(), None);

    state.view = View::WorkflowRunDetail;
    state.workflow_run_detail_focus = WorkflowRunDetailFocus::Steps;
    assert_eq!(state.focused_search_pane(), Some(SearchPane::RunSteps));
    state.workflow_run_detail_focus = WorkflowRunDetailFocus::AgentActivity;
    assert_eq!(state.focused_search_pane(), Some(SearchPane::StepAgentLog));

    state.column_focus = ColumnFocus::Workflow;
    state.workflows_focus = WorkflowsFocus::Runs;
    assert_eq!(state.focused_search_pane(), Some(SearchPane::WorkflowRuns));
    state.workflows_focus = WorkflowsFocus::Defs;
    assert_eq!(state.focused_search_pane(), Some(SearchPane::WorkflowDefs));
    state.workflow_def_focus = WorkflowDefFocus::Steps;
    assert_eq!(state.focused_search_pane(), None);
    state.workflows_focus = WorkflowsFocus::Gates;
    assert_eq!(state.focused_search_pane(), None);

    state.column_focus = ColumnFocus::Content;
    state.view = View::Settings;
    assert_eq!(state.focused_search_pane(), None);
}

#[test]
fn find_panes_are_the_long_text_panes() {
    assert!(SearchPane::AgentLog.is_find());
    assert!(SearchPane::RepoAgentLog.is_find());
    assert!(SearchPane::StepAgentLog.is_find());
    assert!(SearchPane::EventDetail.is_find());
    assert!(!SearchPane::Dashboard.is_find());
    assert!(!SearchPane::RunSteps.is_find());
}

// ── list filters ─────────────────────────────────────────────────────────────

#[test]
fn repo_worktrees_search_filters_and_clamps() {
    let mut state = AppState::new();
    state.data.repos = vec![make_repo("r1", "repo-a")];
    state.data.worktrees = vec![
        make_worktree(
            "fix-a",
            "r1",
            None,
            conductor_core::worktree::WorktreeStatus::Active,
        ),
        make_worktree(
            "feat-b",
            "r1",
            None,
            conductor_core::worktree::WorktreeStatus::Active,
        ),
        make_worktree(
            "fix-c",
            "r1",
            None,
            conductor_core::worktree::WorktreeStatus::Active,
        ),
    ];
    state.selected_repo_id = Some("r1".to_string());
    state.rebuild_detail_worktree_tree("r1");
    assert_eq!(state.detail_worktrees.len(), 3);
    state.detail_wt_index = 2;

    state.search_mut(SearchPane::RepoWorktrees).query = "FIX-C".to_string();
    state.on_search_changed(SearchPane::RepoWorktrees);
    assert_eq!(state.detail_worktrees.len(), 1);
    assert_eq!(state.detail_worktrees[0].slug, "fix-c");
    assert_eq!(state.detail_wt_tree_positions.len(), 1);
    assert_eq!(state.detail_wt_index, 0);
}

fn make_pr(number: i64, title: &str, branch: &str) -> conductor_core::github::GithubPr {
    conductor_core::github::GithubPr {
        number,
        title: title.to_string(),
        url: format!("https://github.com/o/r/pull/{number}"),
        author: "someone".to_string(),
        state: "open".to_string(),
        head_ref_name: branch.to_string(),
        is_draft: false,
        review_decision: None,
        ci_status: "pending".to_string(),
    }
}

#[test]
fn repo_prs_search_matches_number_title_and_branch() {
    let mut state = AppState::new();
    state.detail_prs = vec![
        make_pr(12, "Fix login", "fix/login"),
        make_pr(34, "Add docs", "docs/readme"),
    ];
    state.rebuild_filtered_prs();
    assert_eq!(state.filtered_detail_prs.len(), 2);

    for (query, expected) in [("login", 12), ("#34", 34), ("docs/readme", 34)] {
        state.search_mut(SearchPane::RepoPrs).query = query.to_string();
        state.on_search_changed(SearchPane::RepoPrs);
        assert_eq!(state.filtered_detail_prs.len(), 1, "{query}");
        assert_eq!(state.filtered_detail_prs[0].number, expected, "{query}");
    }
    // The worktree PR lookup still sees every PR.
    assert!(state.find_pr_for_worktree("fix/login").is_some());
}

#[test]
fn repo_prs_search_clamps_selection() {
    let mut state = AppState::new();
    state.detail_prs = vec![make_pr(1, "a", "a"), make_pr(2, "b", "b")];
    state.rebuild_filtered_prs();
    state.detail_pr_index = 1;
    state.search_mut(SearchPane::RepoPrs).query = "a".to_string();
    state.on_search_changed(SearchPane::RepoPrs);
    assert_eq!(state.detail_pr_index, 0);
}

fn make_def(name: &str, group: Option<&str>) -> conductor_core::workflow::WorkflowDef {
    conductor_core::workflow::WorkflowDef {
        name: name.to_string(),
        title: None,
        description: String::new(),
        trigger: conductor_core::workflow::WorkflowTrigger::Manual,
        targets: vec![],
        group: group.map(String::from),
        inputs: vec![],
        body: vec![],
        always: vec![],
        source_path: String::new(),
        schedule: None,
    }
}

#[test]
fn workflow_defs_search_selects_from_visible_defs_in_global_mode() {
    let mut state = AppState::new();
    state.data.workflow_defs = vec![
        make_def("ticket-to-pr", Some("pipeline")),
        make_def("review-pr", Some("pipeline")),
        make_def("deploy", None),
    ];
    state.data.workflow_def_slugs = vec!["repo-a".into(), "repo-a".into(), "repo-b".into()];
    assert_eq!(state.visible_workflow_def_indices(), vec![0, 1, 2]);

    state.search_mut(SearchPane::WorkflowDefs).query = "review".to_string();
    state.workflow_def_index = 2;
    state.on_search_changed(SearchPane::WorkflowDefs);
    assert_eq!(state.visible_workflow_def_indices(), vec![1]);
    assert_eq!(state.workflow_def_index, 0);
    let (idx, def) = state.selected_list_workflow_def().unwrap();
    assert_eq!(idx, 1);
    assert_eq!(def.name, "review-pr");

    // Repo slug and group also match.
    state.search_mut(SearchPane::WorkflowDefs).query = "repo-b".to_string();
    assert_eq!(state.visible_workflow_def_indices(), vec![2]);
    state.search_mut(SearchPane::WorkflowDefs).query = "PIPELINE".to_string();
    assert_eq!(state.visible_workflow_def_indices(), vec![0, 1]);
    let (_, len) = {
        state.column_focus = ColumnFocus::Workflow;
        state.workflows_focus = WorkflowsFocus::Defs;
        state.focused_index_and_len()
    };
    assert_eq!(len, 2);
}

#[test]
fn run_steps_search_selects_from_visible_steps() {
    let mut state = AppState::new();
    state.view = View::WorkflowRunDetail;
    state.workflow_run_detail_focus = WorkflowRunDetailFocus::Steps;
    state.data.workflow_steps = vec![
        make_wf_step("s1", "run", "plan", 0),
        make_wf_step("s2", "run", "implement", 1),
        make_wf_step("s3", "run", "review-code", 2),
    ];
    state.workflow_step_index = 2;
    state.search_mut(SearchPane::RunSteps).query = "IMPL".to_string();
    state.on_search_changed(SearchPane::RunSteps);
    assert_eq!(state.visible_workflow_step_indices(), vec![1]);
    assert_eq!(state.workflow_step_index, 0);
    assert_eq!(state.selected_workflow_step().unwrap().id, "s2");
    assert_eq!(state.focused_index_and_len(), (0, 1));

    state.search_mut(SearchPane::RunSteps).clear();
    state.on_search_changed(SearchPane::RunSteps);
    assert_eq!(state.selected_workflow_step().unwrap().id, "s1");
}

#[test]
fn runs_search_reads_the_runs_pane_query() {
    let mut state = AppState::new();
    state.selected_repo_id = Some("repo1".to_string());
    let mut r1 = make_wf_run_full("r1", WorkflowRunStatus::Running, None);
    r1.run.workflow_name = "Deploy-Prod".to_string();
    let r2 = make_wf_run_full("r2", WorkflowRunStatus::Running, None);
    state.data.workflow_runs = vec![r1, r2];
    state.search_mut(SearchPane::WorkflowRuns).query = "deploy".to_string();
    state.on_search_changed(SearchPane::WorkflowRuns);
    assert_eq!(state.visible_workflow_run_rows_len(), 1);
}

#[test]
fn editing_search_pane_ignores_event_detail_when_its_modal_is_closed() {
    let mut state = AppState::new();
    state.search_mut(SearchPane::EventDetail).open();
    assert_eq!(state.editing_search_pane(), None);
    state.modal = Modal::EventDetail {
        title: String::new(),
        body: String::new(),
        line_count: 0,
        scroll_offset: 0,
        horizontal_offset: 0,
    };
    assert_eq!(state.editing_search_pane(), Some(SearchPane::EventDetail));
}
