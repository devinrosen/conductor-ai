use super::super::helpers::advance_form_field;
use super::super::App;
use crate::action::Action;
use crate::state::{FormField, Modal, SearchPane, View, WorkflowsFocus};
use crate::theme::Theme;
use conductor_core::config::Config;

fn make_app() -> App {
    crate::test_support::isolate_conductor_home();
    let conn = conductor_core::db::open_database(std::path::Path::new(":memory:")).unwrap();
    App::new(
        conn,
        Config::default(),
        crate::config::TuiConfig::default(),
        Theme::default(),
    )
}

// Action::Quit with an open modal immediately sets should_quit = true
// (bypasses the confirm dialog which only shows when modal is None).
#[test]
fn quit_sets_should_quit() {
    let mut app = make_app();
    app.state.modal = Modal::Help;
    app.update(Action::Quit);
    assert!(app.state.should_quit);
}

#[test]
fn help_modal_opens_and_dismisses() {
    let mut app = make_app();
    assert!(matches!(app.state.modal, Modal::None));

    app.update(Action::ShowHelp);
    assert!(matches!(app.state.modal, Modal::Help));

    app.update(Action::DismissModal);
    assert!(matches!(app.state.modal, Modal::None));
}

#[test]
fn label_filter_state_lifecycle() {
    let mut app = make_app();

    // Enter label filter mode
    app.update(Action::EnterLabelFilter);
    assert!(app.state.label_filter.active);
    assert!(app.state.label_filter.text.is_empty());

    // Type two chars
    app.update(Action::FilterChar('f'));
    app.update(Action::FilterChar('o'));
    assert_eq!(app.state.label_filter.text, "fo");

    // Backspace removes one char
    app.update(Action::FilterBackspace);
    assert_eq!(app.state.label_filter.text, "f");

    // Exit clears active flag (text is preserved until next Enter)
    app.update(Action::ExitFilter);
    assert!(!app.state.label_filter.active);
}

#[test]
fn ticket_search_lifecycle() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Tickets;
    app.state.detail_tickets = vec![
        crate::state::tests::make_ticket("1", "open"),
        crate::state::tests::make_ticket("2", "open"),
    ];
    app.state.rebuild_filtered_tickets();

    app.update(Action::OpenSearch);
    assert_eq!(
        app.state.editing_search_pane(),
        Some(SearchPane::RepoTickets)
    );
    for c in "ticket 2".chars() {
        app.update(Action::SearchInput(c));
    }
    assert_eq!(app.state.filtered_detail_tickets.len(), 1);
    assert_eq!(app.state.filtered_detail_tickets[0].id, "2");

    // Enter keeps the filter.
    app.update(Action::SearchConfirm);
    assert_eq!(app.state.filtered_detail_tickets.len(), 1);

    // Esc (after reopening) clears it.
    app.update(Action::OpenSearch);
    app.update(Action::SearchCancel);
    assert_eq!(app.state.filtered_detail_tickets.len(), 2);
}

#[test]
fn worktree_created_action_updates_status() {
    let mut app = make_app();
    app.update(Action::WorktreeCreated {
        wt_id: "01TEST".to_string(),
        wt_path: "/tmp/my-wt".to_string(),
        wt_slug: "my-wt".to_string(),
        wt_repo_id: "01REPO".to_string(),
        warnings: vec![],
        ticket_id: None,
    });
    assert!(matches!(app.state.modal, Modal::None));
    assert!(app.state.status_message.is_some());
    let msg = app.state.status_message.as_deref().unwrap();
    assert!(msg.contains("my-wt"), "expected wt slug in message: {msg}");
}

#[test]
fn data_refreshed_updates_repos() {
    let mut app = make_app();
    assert!(app.state.data.repos.is_empty());

    let repos = vec![
        conductor_core::repo::Repo {
            id: "01AAA".to_string(),
            slug: "repo-a".to_string(),
            local_path: "/tmp/repo-a".to_string(),
            remote_url: "https://github.com/x/a".to_string(),
            default_branch: "main".to_string(),
            workspace_dir: "/tmp".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        },
        conductor_core::repo::Repo {
            id: "01BBB".to_string(),
            slug: "repo-b".to_string(),
            local_path: "/tmp/repo-b".to_string(),
            remote_url: "https://github.com/x/b".to_string(),
            default_branch: "main".to_string(),
            workspace_dir: "/tmp".to_string(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        },
    ];

    app.update(Action::DataRefreshed(Box::new(
        crate::action::DataRefreshedPayload {
            repos,
            worktrees: vec![],
            tickets: vec![],
            ticket_labels: std::collections::HashMap::new(),
            ticket_dependencies: std::collections::HashMap::new(),
            latest_agent_runs: std::collections::HashMap::new(),
            takeover_links: vec![],
            ticket_agent_totals: std::collections::HashMap::new(),
            latest_workflow_runs_by_worktree: std::collections::HashMap::new(),
            workflow_step_summaries: std::collections::HashMap::new(),
            workflow_current_step_attempts: std::collections::HashMap::new(),
            active_non_worktree_workflow_runs: vec![],
            pending_feedback_requests: vec![],
            waiting_gate_steps: vec![],
            person_gate_steps: vec![],
            live_turns_by_worktree: std::collections::HashMap::new(),
            worktree_agent_events: vec![],
            worktree_agent_events_id: None,
            workflow_run_estimates: std::collections::HashMap::new(),
            completed_token_totals_by_worktree: std::collections::HashMap::new(),
            needs_you: crate::state::NeedsYouView::default(),
        },
    )));

    assert_eq!(app.state.data.repos.len(), 2);
}

#[test]
fn confirm_no_clears_modal_without_side_effect() {
    let mut app = make_app();
    app.state.modal = Modal::Confirm {
        title: "Delete?".to_string(),
        message: "Are you sure?".to_string(),
        on_confirm: crate::state::ConfirmAction::Quit,
    };
    app.update(Action::ConfirmNo);
    assert!(matches!(app.state.modal, Modal::None));
    assert!(
        !app.state.should_quit,
        "ConfirmNo must not trigger the action"
    );
}

#[test]
fn workflow_data_refreshed_populates_declared_inputs() {
    let mut app = make_app();
    assert!(app.state.data.workflow_run_declared_inputs.is_empty());

    // A minimal workflow DSL snapshot that declares one required input.
    let snapshot = r#"
workflow my-wf {
    meta { trigger = "manual" targets = ["worktree"] }
    inputs {
        pr_url required
    }
    call agent
}
"#;

    let mut run = crate::state::tests::make_wf_run_full(
        "run-abc",
        conductor_core::workflow::WorkflowRunStatus::Running,
        None,
    );
    run.run.workflow_name = "my-wf".to_string();
    run.run.parent_run_id = String::new();
    run.run.definition_snapshot = Some(snapshot.to_string());
    run.run
        .inputs
        .insert("pr_url".to_string(), "https://example.com".to_string());

    app.update(Action::WorkflowDataRefreshed(Box::new(
        crate::action::WorkflowDataPayload {
            workflow_runs: vec![run],
            workflow_steps: vec![],
            workflow_step_attempts: std::collections::HashMap::new(),
            step_agent_events: vec![],
            step_agent_run: None,
            all_run_steps: Some(std::collections::HashMap::new()),
            fan_out_items: std::collections::HashMap::new(),
            workflow_stuck_signs: vec![],
        },
    )));

    let decls = app
        .state
        .data
        .workflow_run_declared_inputs
        .get("run-abc")
        .expect("declared inputs should be populated for run-abc");
    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].name, "pr_url");
    assert!(decls[0].required);
}

fn make_field(readonly: bool) -> FormField {
    FormField {
        label: String::new(),
        value: String::new(),
        placeholder: String::new(),
        manually_edited: false,
        required: false,
        readonly,
        field_type: crate::state::FormFieldType::Text,
    }
}

#[test]
fn test_advance_form_field_forward_skips_readonly() {
    // [editable, readonly, editable] — from 0 forward should land on 2
    let fields = vec![make_field(false), make_field(true), make_field(false)];
    assert_eq!(advance_form_field(&fields, 0, true), Some(2));
}

#[test]
fn test_advance_form_field_backward_skips_readonly() {
    // [editable, readonly, editable] — from 2 backward should land on 0
    let fields = vec![make_field(false), make_field(true), make_field(false)];
    assert_eq!(advance_form_field(&fields, 2, false), Some(0));
}

#[test]
fn test_advance_form_field_wraps_forward() {
    // [editable, editable, editable] — from last position wraps to 0
    let fields = vec![make_field(false), make_field(false), make_field(false)];
    assert_eq!(advance_form_field(&fields, 2, true), Some(0));
}

#[test]
fn test_advance_form_field_wraps_backward() {
    // [editable, editable] — from 0 backward wraps to last
    let fields = vec![make_field(false), make_field(false)];
    assert_eq!(advance_form_field(&fields, 0, false), Some(1));
}

#[test]
fn test_advance_form_field_all_readonly_returns_none() {
    let fields = vec![make_field(true), make_field(true), make_field(true)];
    assert_eq!(advance_form_field(&fields, 0, true), None);
    assert_eq!(advance_form_field(&fields, 0, false), None);
}

#[test]
fn test_advance_form_field_empty_returns_none() {
    let fields: Vec<FormField> = vec![];
    assert_eq!(advance_form_field(&fields, 0, true), None);
    assert_eq!(advance_form_field(&fields, 0, false), None);
}

#[test]
fn test_advance_form_field_only_start_editable() {
    // All others are readonly — should stay at start
    let fields = vec![make_field(false), make_field(true), make_field(true)];
    assert_eq!(advance_form_field(&fields, 0, true), Some(0));
    assert_eq!(advance_form_field(&fields, 0, false), Some(0));
}

// ═══════════════════════════════════════════════════════════════════════
// Task 2: Navigation tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn back_from_repo_detail_goes_to_dashboard() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.selected_repo_id = Some("r1".into());
    app.update(Action::Back);
    assert_eq!(app.state.view, View::Dashboard);
    assert!(app.state.selected_repo_id.is_none());
}

#[test]
fn back_from_worktree_detail_with_repo_goes_to_repo_detail() {
    let mut app = make_app();
    app.state.view = View::WorktreeDetail;
    app.state.previous_view = Some(View::RepoDetail);
    app.state.selected_repo_id = Some("r1".into());
    app.state.selected_worktree_id = Some("w1".into());
    app.update(Action::Back);
    assert_eq!(app.state.view, View::RepoDetail);
    assert!(app.state.selected_worktree_id.is_none());
}

#[test]
fn back_from_worktree_detail_without_repo_goes_to_dashboard() {
    let mut app = make_app();
    app.state.view = View::WorktreeDetail;
    app.state.previous_view = Some(View::Dashboard);
    app.state.selected_worktree_id = Some("w1".into());
    app.update(Action::Back);
    assert_eq!(app.state.view, View::Dashboard);
    assert!(app.state.selected_worktree_id.is_none());
}

#[test]
fn next_panel_cycles_repo_detail_focus() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Info;
    // Cycle: Info → Worktrees → Prs → Tickets → Info
    app.update(Action::NextPanel);
    assert_eq!(
        app.state.repo_detail_focus,
        crate::state::RepoDetailFocus::Worktrees
    );
    app.update(Action::NextPanel);
    assert_eq!(
        app.state.repo_detail_focus,
        crate::state::RepoDetailFocus::Prs
    );
    app.update(Action::NextPanel);
    assert_eq!(
        app.state.repo_detail_focus,
        crate::state::RepoDetailFocus::Tickets
    );
}

#[test]
fn prev_panel_cycles_repo_detail_focus_backward() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Worktrees;
    app.update(Action::PrevPanel);
    assert_eq!(
        app.state.repo_detail_focus,
        crate::state::RepoDetailFocus::Info
    );
}

#[test]
fn next_panel_cycles_worktree_detail_focus() {
    let mut app = make_app();
    app.state.view = View::WorktreeDetail;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.worktree_detail_focus = crate::state::WorktreeDetailFocus::InfoPanel;
    app.update(Action::NextPanel);
    assert_eq!(
        app.state.worktree_detail_focus,
        crate::state::WorktreeDetailFocus::LogPanel
    );
    app.update(Action::NextPanel);
    assert_eq!(
        app.state.worktree_detail_focus,
        crate::state::WorktreeDetailFocus::InfoPanel
    );
}

#[test]
fn clamp_indices_handles_empty_lists() {
    let mut app = make_app();
    app.state.dashboard_index = 5;
    // With no data, dashboard_rows is empty → index stays as-is (clamp only when len > 0)
    app.clamp_indices();
    // dashboard_rows is empty so the clamp block doesn't fire
    assert_eq!(app.state.dashboard_index, 5);
}

#[test]
fn move_down_dashboard_clamps_at_end() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    // No repos/worktrees → dashboard_rows is empty
    app.update(Action::MoveDown);
    assert_eq!(app.state.dashboard_index, 0);
}

#[test]
fn move_up_dashboard_clamps_at_zero() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.dashboard_index = 0;
    app.update(Action::MoveUp);
    assert_eq!(app.state.dashboard_index, 0);
}

// ═══════════════════════════════════════════════════════════════════════
// Task 3: Modal dialog tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn confirm_quit_sets_should_quit() {
    let mut app = make_app();
    app.state.modal = Modal::Confirm {
        title: "Confirm Quit".into(),
        message: "Quit?".into(),
        on_confirm: crate::state::ConfirmAction::Quit,
    };
    app.update(Action::ConfirmYes);
    assert!(app.state.should_quit);
}

#[test]
fn show_confirm_quit_no_agents_generic_message() {
    let mut app = make_app();
    app.show_confirm_quit();
    if let Modal::Confirm { message, .. } = &app.state.modal {
        assert_eq!(message, "Quit conductor?");
    } else {
        panic!("expected Confirm modal");
    }
}

#[test]
fn show_confirm_quit_with_running_agents_includes_count() {
    let mut app = make_app();
    // Insert a running agent run
    app.state.data.latest_agent_runs.insert(
        "wt1".into(),
        conductor_core::agent::AgentRun {
            id: "run1".into(),
            worktree_id: Some("wt1".into()),
            repo_id: None,
            session_id: None,
            prompt: String::new(),
            status: conductor_core::agent::AgentRunStatus::Running,
            result_text: None,
            cost_usd: None,
            num_turns: None,
            duration_ms: None,
            started_at: "2024-01-01T00:00:00Z".into(),
            ended_at: None,
            log_file: None,
            model: None,
            plan: None,
            parent_run_id: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            bot_name: None,
            subprocess_pid: None,
            runtime: "claude".to_string(),
            idle_since: None,
            subprocess_started_at: None,
            usage_estimated: false,
        },
    );
    app.show_confirm_quit();
    if let Modal::Confirm { message, .. } = &app.state.modal {
        assert!(
            message.contains("1 agent is running"),
            "expected agent count in message: {message}"
        );
    } else {
        panic!("expected Confirm modal");
    }
}

#[test]
fn delete_worktree_no_bg_tx_no_crash() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());
    app.execute_confirm_action(crate::state::ConfirmAction::DeleteWorktree(
        crate::state::WorktreeDeleteTarget {
            repo_slug: "test".into(),
            wt_slug: "test-wt".into(),
            wt_id: "w1".into(),
            repo_id: "r1".into(),
        },
    ));
    // No crash, modal should show error (bg_tx is None → user gets feedback)
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn unregister_repo_no_bg_tx_no_crash() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());
    app.execute_confirm_action(crate::state::ConfirmAction::UnregisterRepo {
        repo_slug: "test".into(),
    });
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn push_no_bg_tx_shows_error() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());

    // Set up a worktree with a known repo_id and a slug map entry so the
    // bg_tx guard is actually reached (no early-return on missing repo).
    app.state.data.worktrees = vec![conductor_core::worktree::Worktree {
        id: "w1".into(),
        repo_id: "r1".into(),
        slug: "feat-a".into(),
        branch: "feat/a".into(),
        path: "/tmp/ws/feat-a".into(),
        ticket_id: None,
        status: conductor_core::worktree::WorktreeStatus::Active,
        created_at: "2024-01-01T00:00:00Z".into(),
        completed_at: None,
        model: None,
        base_branch: None,
    }];
    app.state
        .data
        .repo_slug_map
        .insert("r1".into(), "my-repo".into());
    app.state.selected_worktree_id = Some("w1".into());

    app.update(Action::Push);
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn create_pr_no_bg_tx_shows_error() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());

    app.state.data.worktrees = vec![conductor_core::worktree::Worktree {
        id: "w1".into(),
        repo_id: "r1".into(),
        slug: "feat-a".into(),
        branch: "feat/a".into(),
        path: "/tmp/ws/feat-a".into(),
        ticket_id: None,
        status: conductor_core::worktree::WorktreeStatus::Active,
        created_at: "2024-01-01T00:00:00Z".into(),
        completed_at: None,
        model: None,
        base_branch: None,
    }];
    app.state
        .data
        .repo_slug_map
        .insert("r1".into(), "my-repo".into());
    app.state.selected_worktree_id = Some("w1".into());

    app.update(Action::CreatePr);
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn settings_test_hook_no_bg_tx_shows_error() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());

    // Add a hook so the hook-not-found guard doesn't fire first.
    app.config.notify = conductor_core::config::NotifyConfig {
        hooks: vec![conductor_core::config::HookConfig {
            on: "agent.completed".into(),
            run: Some("echo test".into()),
            ..Default::default()
        }],
    };

    app.update(Action::SettingsTestHook { hook_index: 0 });
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn import_repos_no_bg_tx_shows_error() {
    use conductor_core::github::DiscoveredRepo;

    let mut app = make_app();
    assert!(app.bg_tx.is_none());

    // Set up a GithubDiscover modal with one selected repo that isn't yet registered.
    app.state.modal = Modal::GithubDiscover {
        owner: "my-org".into(),
        repos: vec![DiscoveredRepo {
            name: "my-repo".into(),
            full_name: "my-org/my-repo".into(),
            description: String::new(),
            clone_url: "https://github.com/my-org/my-repo.git".into(),
            ssh_url: "git@github.com:my-org/my-repo.git".into(),
            default_branch: "main".into(),
            private: false,
        }],
        registered_urls: vec![],
        selected: vec![true],
        cursor: 0,
        loading: false,
        error: None,
    };

    app.update(Action::GithubDiscoverImport);
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn spawn_worktree_create_no_bg_tx_shows_error() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());
    app.spawn_worktree_create(
        "my-repo".into(),
        "feat-new".into(),
        conductor_core::worktree::WorktreeCreateOptions::default(),
    );
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn spawn_main_health_check_no_bg_tx_shows_error() {
    let mut app = make_app();
    assert!(app.bg_tx.is_none());
    app.spawn_main_health_check("my-repo".into(), "feat-new".into(), None, None, None);
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

// ═══════════════════════════════════════════════════════════════════════
// Task 4: Git operations result handling tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn push_complete_ok_clears_modal_sets_status() {
    let mut app = make_app();
    app.state.modal = Modal::Progress {
        message: "Pushing…".into(),
    };
    app.update(Action::PushComplete {
        result: Ok("Pushed to origin/feat-x".into()),
    });
    assert!(matches!(app.state.modal, Modal::None));
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Pushed to origin/feat-x")
    );
}

#[test]
fn push_complete_err_shows_error_modal() {
    let mut app = make_app();
    app.update(Action::PushComplete {
        result: Err("auth failed".into()),
    });
    if let Modal::Error { message } = &app.state.modal {
        assert!(message.contains("auth failed"));
    } else {
        panic!("expected Error modal");
    }
}

#[test]
fn pr_create_complete_ok_sets_status() {
    let mut app = make_app();
    app.update(Action::PrCreateComplete {
        result: Ok("https://github.com/x/y/pull/1".into()),
    });
    assert!(matches!(app.state.modal, Modal::None));
    let msg = app.state.status_message.as_deref().unwrap();
    assert!(msg.contains("PR created"));
}

#[test]
fn pr_create_complete_err_shows_error() {
    let mut app = make_app();
    app.update(Action::PrCreateComplete {
        result: Err("no commits".into()),
    });
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

fn delete_target(wt_id: &str, repo_id: &str) -> crate::state::WorktreeDeleteTarget {
    crate::state::WorktreeDeleteTarget {
        repo_slug: "my-repo".into(),
        wt_slug: "feat-x".into(),
        wt_id: wt_id.into(),
        repo_id: repo_id.into(),
    }
}

fn worktree_delete_ok(wt_id: &str, repo_id: &str) -> Action {
    Action::WorktreeDeleteComplete {
        target: delete_target(wt_id, repo_id),
        result: Ok("Merged".into()),
    }
}

#[test]
fn worktree_delete_complete_from_repo_detail_returns_to_repo_detail() {
    let mut app = make_app();
    conductor_core::test_helpers::insert_test_repo(&app.conn, "r1", "my-repo", "/tmp/my-repo");
    app.state.view = View::WorktreeDetail;
    app.state.previous_view = Some(View::RepoDetail);
    app.state.selected_repo_id = Some("r1".into());
    app.state.selected_worktree_id = Some("w1".into());
    app.update(worktree_delete_ok("w1", "r1"));
    assert!(matches!(app.state.modal, Modal::None));
    assert_eq!(app.state.view, View::RepoDetail);
    assert_eq!(app.state.selected_repo_id.as_deref(), Some("r1"));
    assert!(app.state.selected_worktree_id.is_none());
    let msg = app.state.status_message.as_deref().unwrap();
    assert!(msg.contains("feat-x") && msg.contains("Merged"));
}

#[test]
fn worktree_delete_complete_from_dashboard_opened_detail_goes_to_repo_detail() {
    let mut app = make_app();
    conductor_core::test_helpers::insert_test_repo(&app.conn, "r1", "my-repo", "/tmp/my-repo");
    app.state.view = View::WorktreeDetail;
    app.state.previous_view = Some(View::Dashboard);
    app.state.selected_repo_id = Some("r1".into());
    app.state.selected_worktree_id = Some("w1".into());
    app.update(worktree_delete_ok("w1", "r1"));
    assert_eq!(app.state.view, View::RepoDetail);
    assert_eq!(app.state.selected_repo_id.as_deref(), Some("r1"));
    assert!(app.state.selected_worktree_id.is_none());
}

#[test]
fn worktree_delete_complete_missing_repo_falls_back_to_dashboard() {
    let mut app = make_app();
    app.state.view = View::WorktreeDetail;
    app.state.previous_view = Some(View::Dashboard);
    app.state.selected_repo_id = Some("r1".into());
    app.state.selected_worktree_id = Some("w1".into());
    app.update(worktree_delete_ok("w1", "r1"));
    assert_eq!(app.state.view, View::Dashboard);
    assert!(app.state.selected_repo_id.is_none());
    assert!(app.state.selected_worktree_id.is_none());
}

#[test]
fn worktree_delete_complete_other_view_keeps_view_and_selection() {
    let mut app = make_app();
    conductor_core::test_helpers::insert_test_repo(&app.conn, "r1", "my-repo", "/tmp/my-repo");
    app.state.view = View::RepoDetail;
    app.state.selected_repo_id = Some("r1".into());
    app.state.selected_worktree_id = Some("w2".into());
    app.update(worktree_delete_ok("w1", "r1"));
    assert_eq!(app.state.view, View::RepoDetail);
    assert_eq!(app.state.selected_repo_id.as_deref(), Some("r1"));
    assert_eq!(app.state.selected_worktree_id.as_deref(), Some("w2"));
}

#[test]
fn worktree_delete_complete_err_shows_error() {
    let mut app = make_app();
    app.update(Action::WorktreeDeleteComplete {
        target: delete_target("w1", "r1"),
        result: Err("worktree busy".into()),
    });
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn repo_unregister_complete_ok_navigates_to_dashboard() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.selected_repo_id = Some("r1".into());
    app.update(Action::RepoUnregisterComplete {
        repo_slug: "my-repo".into(),
        result: Ok(()),
    });
    assert_eq!(app.state.view, View::Dashboard);
    assert!(app.state.selected_repo_id.is_none());
    let msg = app.state.status_message.as_deref().unwrap();
    assert!(msg.contains("my-repo"));
}

#[test]
fn repo_unregister_complete_err_shows_error() {
    let mut app = make_app();
    app.update(Action::RepoUnregisterComplete {
        repo_slug: "my-repo".into(),
        result: Err("has worktrees".into()),
    });
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn background_error_shows_error_modal() {
    let mut app = make_app();
    app.update(Action::BackgroundError {
        message: "something broke".into(),
    });
    if let Modal::Error { message } = &app.state.modal {
        assert_eq!(message, "something broke");
    } else {
        panic!("expected Error modal");
    }
}

#[test]
fn background_success_sets_status_message() {
    let mut app = make_app();
    app.update(Action::BackgroundSuccess {
        message: "done".into(),
    });
    assert_eq!(app.state.status_message.as_deref(), Some("done"));
}

#[test]
fn handle_push_no_worktree_selected() {
    let mut app = make_app();
    app.state.selected_worktree_id = None;
    app.handle_push();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Select a worktree first")
    );
}

#[test]
fn handle_create_pr_no_worktree_selected() {
    let mut app = make_app();
    app.state.selected_worktree_id = None;
    app.handle_create_pr();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Select a worktree first")
    );
}

#[test]
fn handle_sync_tickets_already_in_progress() {
    let mut app = make_app();
    app.state.ticket_sync_in_progress = true;
    app.handle_sync_tickets();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Sync already in progress...")
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Task 5: Input handling tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn form_char_appends_to_active_field() {
    let mut app = make_app();
    app.state.modal = Modal::Form {
        title: "Test".into(),
        fields: vec![FormField {
            label: "Name".into(),
            value: String::new(),
            placeholder: String::new(),
            manually_edited: false,
            required: false,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        }],
        active_field: 0,
        on_submit: crate::state::FormAction::RegisterRepo,
    };
    app.update(Action::FormChar('x'));
    if let Modal::Form { ref fields, .. } = app.state.modal {
        assert_eq!(fields[0].value, "x");
        assert!(fields[0].manually_edited);
    } else {
        panic!("expected Form modal");
    }
}

#[test]
fn form_backspace_removes_last_char() {
    let mut app = make_app();
    app.state.modal = Modal::Form {
        title: "Test".into(),
        fields: vec![FormField {
            label: "Name".into(),
            value: "abc".into(),
            placeholder: String::new(),
            manually_edited: true,
            required: false,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        }],
        active_field: 0,
        on_submit: crate::state::FormAction::RegisterRepo,
    };
    app.update(Action::FormBackspace);
    if let Modal::Form { ref fields, .. } = app.state.modal {
        assert_eq!(fields[0].value, "ab");
    } else {
        panic!("expected Form modal");
    }
}

#[test]
fn form_next_prev_field_skips_readonly() {
    let mut app = make_app();
    app.state.modal = Modal::Form {
        title: "Test".into(),
        fields: vec![
            FormField {
                label: "A".into(),
                value: String::new(),
                placeholder: String::new(),
                manually_edited: false,
                required: false,
                readonly: false,
                field_type: crate::state::FormFieldType::Text,
            },
            FormField {
                label: "B".into(),
                value: String::new(),
                placeholder: String::new(),
                manually_edited: false,
                required: false,
                readonly: true,
                field_type: crate::state::FormFieldType::Text,
            },
            FormField {
                label: "C".into(),
                value: String::new(),
                placeholder: String::new(),
                manually_edited: false,
                required: false,
                readonly: false,
                field_type: crate::state::FormFieldType::Text,
            },
        ],
        active_field: 0,
        on_submit: crate::state::FormAction::RegisterRepo,
    };
    // Next from 0 should skip readonly field 1 and land on 2
    app.update(Action::FormNextField);
    if let Modal::Form { active_field, .. } = app.state.modal {
        assert_eq!(active_field, 2);
    } else {
        panic!("expected Form modal");
    }
    // Prev from 2 should skip readonly field 1 and land on 0
    app.update(Action::FormPrevField);
    if let Modal::Form { active_field, .. } = app.state.modal {
        assert_eq!(active_field, 0);
    } else {
        panic!("expected Form modal");
    }
}

#[test]
fn input_char_appends_to_modal_value() {
    let mut app = make_app();
    app.state.modal = Modal::Input {
        title: "Test".into(),
        prompt: "Enter:".into(),
        value: "hel".into(),
        on_submit: crate::state::InputAction::CreateWorktree {
            repo_slug: "r".into(),
            ticket_id: None,
        },
    };
    app.update(Action::InputChar('l'));
    app.update(Action::InputChar('o'));
    if let Modal::Input { ref value, .. } = app.state.modal {
        assert_eq!(value, "hello");
    } else {
        panic!("expected Input modal");
    }
}

#[test]
fn create_worktree_name_with_a_slash_shows_the_suggested_name() {
    let mut app = make_app();
    app.state.modal = Modal::Input {
        title: "Test".into(),
        prompt: "Enter:".into(),
        value: "fix/ed-418-foo".into(),
        on_submit: crate::state::InputAction::CreateWorktree {
            repo_slug: "r".into(),
            ticket_id: None,
        },
    };
    app.update(Action::InputSubmit);
    match app.state.modal {
        Modal::Error { ref message } => {
            assert!(message.contains("use \"fix-ed-418-foo\""), "{message}");
        }
        ref other => panic!("expected Error modal, got {other:?}"),
    }
}

#[test]
fn input_backspace_removes_from_modal_value() {
    let mut app = make_app();
    app.state.modal = Modal::Input {
        title: "Test".into(),
        prompt: "Enter:".into(),
        value: "abc".into(),
        on_submit: crate::state::InputAction::CreateWorktree {
            repo_slug: "r".into(),
            ticket_id: None,
        },
    };
    app.update(Action::InputBackspace);
    if let Modal::Input { ref value, .. } = app.state.modal {
        assert_eq!(value, "ab");
    } else {
        panic!("expected Input modal");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Task 6: Theme management tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn themes_loaded_opens_theme_picker_modal() {
    let mut app = make_app();
    let themes = vec![
        ("conductor".to_string(), "Conductor".to_string()),
        ("dark".to_string(), "Dark".to_string()),
    ];
    let loaded_themes = vec![Theme::default(), Theme::default()];
    app.handle_themes_loaded(themes.clone(), loaded_themes, vec![]);
    if let Modal::ThemePicker {
        themes: ref t,
        selected,
        ..
    } = app.state.modal
    {
        assert_eq!(t.len(), 2);
        // Default config theme is None → fallback "conductor" → should select idx 0
        assert_eq!(selected, 0);
    } else {
        panic!("expected ThemePicker modal");
    }
}

#[test]
fn theme_preview_updates_theme() {
    let mut app = make_app();
    let default_theme = Theme::default();
    let other_theme = Theme::default(); // same type, different instance
    app.state.modal = Modal::ThemePicker {
        themes: vec![("a".into(), "A".into()), ("b".into(), "B".into())],
        loaded_themes: vec![default_theme, other_theme],
        selected: 0,
        original_theme: default_theme,
        original_name: "a".into(),
    };
    app.handle_theme_preview(1);
    if let Modal::ThemePicker { selected, .. } = app.state.modal {
        assert_eq!(selected, 1);
    } else {
        panic!("expected ThemePicker modal");
    }
}

#[test]
fn theme_save_complete_ok_sets_status() {
    let mut app = make_app();
    app.update(Action::ThemeSaveComplete {
        result: Ok("Theme set to \"dark\"".into()),
    });
    assert!(matches!(app.state.modal, Modal::None));
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Theme set to \"dark\"")
    );
}

#[test]
fn theme_save_complete_err_shows_error() {
    let mut app = make_app();
    app.update(Action::ThemeSaveComplete {
        result: Err("permission denied".into()),
    });
    if let Modal::Error { message } = &app.state.modal {
        assert!(message.contains("permission denied"));
    } else {
        panic!("expected Error modal");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Task 7: URL operations tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn selected_ticket_url_from_ticket_info_modal() {
    let mut app = make_app();
    app.state.modal = Modal::TicketInfo {
        ticket: Box::new(conductor_core::tickets::Ticket {
            id: "t1".into(),
            repo_id: "r1".into(),
            source_type: "github".into(),
            source_id: "123".into(),
            title: "Test".into(),
            body: "body".into(),
            state: "open".into(),
            labels: "".into(),
            assignee: None,
            priority: None,
            url: "https://github.com/x/y/issues/123".into(),
            synced_at: "2024-01-01T00:00:00Z".into(),
            raw_json: "{}".into(),
            workflow: None,
            agent_map: None,
        }),
    };
    assert_eq!(
        app.selected_ticket_url(),
        Some("https://github.com/x/y/issues/123".into())
    );
}

#[test]
fn selected_ticket_url_no_ticket_available() {
    let app = make_app();
    assert!(app.selected_ticket_url().is_none());
}

#[test]
fn repo_web_url_with_valid_github_remote() {
    let mut app = make_app();
    let repo = conductor_core::repo::Repo {
        id: "r1".into(),
        slug: "my-repo".into(),
        local_path: "/tmp/my-repo".into(),
        remote_url: "https://github.com/user/my-repo.git".into(),
        default_branch: "main".into(),
        workspace_dir: "/tmp".into(),
        created_at: "2024-01-01T00:00:00Z".into(),
        model: None,
        allow_agent_issue_creation: false,
        runtime_overrides: None,
    };
    app.state.selected_repo_id = Some("r1".into());
    app.state.data.repos = vec![repo];
    let url = app.repo_web_url();
    assert_eq!(url, Some("https://github.com/user/my-repo".into()));
}

#[test]
fn repo_web_url_no_selected_repo() {
    let app = make_app();
    assert!(app.repo_web_url().is_none());
}

#[test]
fn selected_pr_url_with_pr() {
    let mut app = make_app();
    app.state.detail_prs = vec![conductor_core::github::GithubPr {
        number: 1,
        title: "PR".into(),
        url: "https://github.com/x/y/pull/1".into(),
        author: "user".into(),
        head_ref_name: "feat-x".into(),
        state: "open".into(),
        is_draft: false,
        review_decision: None,
        ci_status: "success".into(),
    }];
    app.state.rebuild_filtered_prs();
    app.state.detail_pr_index = 0;
    assert_eq!(
        app.selected_pr_url(),
        Some("https://github.com/x/y/pull/1".into())
    );
}

#[test]
fn selected_pr_url_empty_list() {
    let app = make_app();
    assert!(app.selected_pr_url().is_none());
}

#[test]
fn selected_ticket_url_from_repo_detail_tickets() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Tickets;
    app.state.filtered_detail_tickets = vec![conductor_core::tickets::Ticket {
        id: "t1".into(),
        repo_id: "r1".into(),
        source_type: "github".into(),
        source_id: "42".into(),
        title: "A ticket".into(),
        body: "".into(),
        state: "open".into(),
        labels: "".into(),
        assignee: None,
        priority: None,
        url: "https://github.com/x/y/issues/42".into(),
        synced_at: "2024-01-01T00:00:00Z".into(),
        raw_json: "{}".into(),
        workflow: None,
        agent_map: None,
    }];
    app.state.detail_ticket_index = 0;
    assert_eq!(
        app.selected_ticket_url(),
        Some("https://github.com/x/y/issues/42".into())
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Task 6: Tick behavior, scroll, input modal, dismiss modal tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn tick_auto_clears_status_after_timeout() {
    let mut app = make_app();
    app.state.status_message = Some("hello".into());
    // Backdate so it appears to have been set 5 seconds ago
    app.state.status_message_at =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
    app.handle_action(Action::Tick);
    assert!(app.state.status_message.is_none());
}

#[test]
fn tick_preserves_recent_status_message() {
    let mut app = make_app();
    app.state.status_message = Some("fresh".into());
    app.state.status_message_at = Some(std::time::Instant::now());
    app.handle_action(Action::Tick);
    assert_eq!(app.state.status_message.as_deref(), Some("fresh"));
}

#[test]
fn tick_prunes_finished_workflow_threads() {
    let mut app = make_app();
    // Spawn a thread that finishes immediately
    let handle = std::thread::spawn(|| {});
    // Wait for it to finish
    std::thread::sleep(std::time::Duration::from_millis(10));
    app.workflow_threads.push(handle);
    assert_eq!(app.workflow_threads.len(), 1);
    app.handle_action(Action::Tick);
    assert_eq!(app.workflow_threads.len(), 0);
}

#[test]
fn scroll_left_decrements_horizontal_offset() {
    let mut app = make_app();
    app.state.modal = Modal::EventDetail {
        title: "Test".into(),
        body: "long line".into(),
        line_count: 1,
        scroll_offset: 0,
        horizontal_offset: 8,
    };
    app.handle_action(Action::ScrollLeft);
    if let Modal::EventDetail {
        horizontal_offset, ..
    } = app.state.modal
    {
        assert_eq!(horizontal_offset, 4);
    } else {
        panic!("expected EventDetail");
    }
}

#[test]
fn scroll_right_increments_horizontal_offset() {
    let mut app = make_app();
    app.state.modal = Modal::EventDetail {
        title: "Test".into(),
        body: "long line".into(),
        line_count: 1,
        scroll_offset: 0,
        horizontal_offset: 0,
    };
    app.handle_action(Action::ScrollRight);
    if let Modal::EventDetail {
        horizontal_offset, ..
    } = app.state.modal
    {
        assert_eq!(horizontal_offset, 4);
    } else {
        panic!("expected EventDetail");
    }
}

#[test]
fn scroll_left_noop_outside_event_detail() {
    let mut app = make_app();
    app.state.modal = Modal::Help;
    app.handle_action(Action::ScrollLeft);
    assert!(matches!(app.state.modal, Modal::Help));
}

#[test]
fn input_char_appends_to_input_modal_value() {
    let mut app = make_app();
    app.state.modal = Modal::Input {
        title: "Test".into(),
        prompt: "Enter:".into(),
        value: "ab".into(),
        on_submit: crate::state::InputAction::LinkTicket {
            worktree_id: "w1".into(),
        },
    };
    app.handle_action(Action::InputChar('c'));
    if let Modal::Input { ref value, .. } = app.state.modal {
        assert_eq!(value, "abc");
    } else {
        panic!("expected Input modal");
    }
}

#[test]
fn input_backspace_removes_from_input_modal_value() {
    let mut app = make_app();
    app.state.modal = Modal::Input {
        title: "Test".into(),
        prompt: "Enter:".into(),
        value: "abc".into(),
        on_submit: crate::state::InputAction::LinkTicket {
            worktree_id: "w1".into(),
        },
    };
    app.handle_action(Action::InputBackspace);
    if let Modal::Input { ref value, .. } = app.state.modal {
        assert_eq!(value, "ab");
    } else {
        panic!("expected Input modal");
    }
}

#[test]
fn dismiss_modal_noop_on_progress() {
    let mut app = make_app();
    app.state.modal = Modal::Progress {
        message: "Working…".into(),
    };
    app.handle_action(Action::DismissModal);
    // Progress modal should NOT be dismissed
    assert!(matches!(app.state.modal, Modal::Progress { .. }));
}

#[test]
fn dismiss_modal_theme_picker_restores_original_theme() {
    let mut app = make_app();
    let original = app.state.theme;
    // Create a modified theme to simulate preview
    let preview_theme = crate::theme::Theme {
        border_focused: ratatui::style::Color::Red,
        ..Default::default()
    };
    app.state.theme = preview_theme;
    // Set up ThemePicker modal with original saved
    app.state.modal = Modal::ThemePicker {
        themes: vec![("dark".into(), "Built-in".into())],
        loaded_themes: vec![preview_theme],
        selected: 0,
        original_theme: original,
        original_name: "default".into(),
    };
    app.handle_action(Action::DismissModal);
    assert!(matches!(app.state.modal, Modal::None));
    // Theme should be restored to original (Cyan border, not Red)
    assert_eq!(app.state.theme.border_focused, original.border_focused);
}

// Navigation dispatch smoke tests (detailed logic tested in navigation.rs)

#[test]
fn action_select_dispatches_to_select() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    // Empty dashboard → select is a no-op, but doesn't crash
    app.handle_action(Action::Select);
    assert_eq!(app.state.view, View::Dashboard);
}

#[test]
fn action_move_up_dispatches() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.dashboard_index = 1;
    app.state.data.repos = vec![conductor_core::repo::Repo {
        id: "r1".into(),
        slug: "repo".into(),
        local_path: "/tmp/repo".into(),
        remote_url: "https://github.com/x/r".into(),
        default_branch: "main".into(),
        workspace_dir: "/tmp".into(),
        created_at: "2024-01-01T00:00:00Z".into(),
        model: None,
        allow_agent_issue_creation: false,
        runtime_overrides: None,
    }];
    app.state.data.worktrees = vec![conductor_core::worktree::Worktree {
        id: "w1".into(),
        repo_id: "r1".into(),
        slug: "feat-a".into(),
        branch: "feat/a".into(),
        path: "/tmp/ws/feat-a".into(),
        ticket_id: None,
        status: conductor_core::worktree::WorktreeStatus::Active,
        created_at: "2024-01-01T00:00:00Z".into(),
        completed_at: None,
        model: None,
        base_branch: None,
    }];
    app.handle_action(Action::MoveUp);
    assert_eq!(app.state.dashboard_index, 0);
}

#[test]
fn input_backspace_on_model_picker_non_custom_clears_model() {
    use crate::state::InputAction;

    // Set up a repo so SetRepoModel has something to work with
    let mut app = make_app();
    let repo_mgr = conductor_core::repo::RepoManager::new(&app.conn, &app.config);
    repo_mgr
        .register(
            "test-repo",
            "/tmp/test-repo",
            "https://github.com/test/test-repo",
            None,
        )
        .expect("register repo");

    app.state.modal = Modal::ModelPicker {
        context_label: "test".into(),
        effective_default: Some("claude-sonnet-4-5-20250514".into()),
        effective_source: "global config".into(),
        selected: 0,
        runtime_sections: vec![crate::state::RuntimeSection {
            name: "claude".into(),
            models: vec!["opus".into(), "sonnet".into(), "haiku".into()],
        }],
        suggested: None,
        on_submit: InputAction::SetRepoModel {
            slug: "test-repo".into(),
        },
        allow_default: false,
    };

    app.handle_action(Action::InputBackspace);

    // Modal should be dismissed (not ModelPicker anymore)
    assert!(
        !matches!(app.state.modal, Modal::ModelPicker { .. }),
        "ModelPicker should be dismissed after Backspace"
    );
}

// ─── workflow picker: Repo & standalone Worktree target tests ────────────────

fn make_workflow_def(name: &str, target: &str) -> conductor_core::workflow::WorkflowDef {
    conductor_core::workflow::WorkflowDef {
        name: name.to_string(),
        title: None,
        description: String::new(),
        trigger: conductor_core::workflow::WorkflowTrigger::Manual,
        targets: vec![target.to_string()],
        group: None,
        inputs: vec![],
        body: vec![],
        always: vec![],
        source_path: format!(".conductor/workflows/{name}.wf"),
        schedule: None,
    }
}

// WorkflowPickerDefsLoaded with a Repo target should open the WorkflowPicker modal.
// The guard `state.loading_workflow_picker_defs = true` must be set first to avoid
// the race-condition early-return in handle_workflow_picker_defs_loaded.
#[test]
fn workflow_picker_defs_loaded_repo_target() {
    let mut app = make_app();
    app.state.loading_workflow_picker_defs = true;
    app.update(Action::WorkflowPickerDefsLoaded {
        target: crate::state::WorkflowPickerTarget::Repo {
            repo_id: "r1".into(),
            repo_path: "/tmp/repo".into(),
            repo_name: "my-repo".into(),
        },
        defs: vec![make_workflow_def("deploy", "repo")],
        warnings: vec![],
        error: None,
    });
    assert!(
        matches!(app.state.modal, Modal::WorkflowPicker { .. }),
        "expected WorkflowPicker modal after loading repo-target defs"
    );
}

// WorkflowPickerDefsLoaded with a Worktree target opens the WorkflowPicker modal.
#[test]
fn workflow_picker_defs_loaded_worktree_target() {
    let mut app = make_app();
    app.state.loading_workflow_picker_defs = true;
    app.update(Action::WorkflowPickerDefsLoaded {
        target: crate::state::WorkflowPickerTarget::Worktree {
            worktree_id: "w1".into(),
            worktree_path: "/tmp/ws/feat-a".into(),
            repo_path: "/tmp/my-repo".into(),
        },
        defs: vec![make_workflow_def("build", "worktree")],
        warnings: vec![],
        error: None,
    });
    assert!(
        matches!(app.state.modal, Modal::WorkflowPicker { .. }),
        "expected WorkflowPicker modal after loading worktree-target defs"
    );
}

// ─── workflow picker: loading a worktree's definitions from disk ────────────

fn write_wf(dir: &std::path::Path, name: &str, content: &str) {
    let wf_dir = dir.join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(wf_dir.join(format!("{name}.wf")), content).unwrap();
}

fn targeted_wf(name: &str, target: &str) -> String {
    format!(
        "workflow {name} {{\n    meta {{ trigger = \"manual\" targets = [\"{target}\"] }}\n    call agent\n}}\n"
    )
}

fn worktree_wf(name: &str) -> String {
    targeted_wf(name, "worktree")
}

fn picker_repo(id: &str, path: &std::path::Path) -> conductor_core::repo::Repo {
    conductor_core::repo::Repo {
        id: id.into(),
        slug: format!("repo-{id}"),
        local_path: path.to_string_lossy().into_owned(),
        remote_url: format!("https://github.com/x/{id}"),
        default_branch: "main".into(),
        workspace_dir: "/tmp".into(),
        created_at: "2024-01-01T00:00:00Z".into(),
        model: None,
        allow_agent_issue_creation: false,
        runtime_overrides: None,
    }
}

fn picker_worktree(
    id: &str,
    repo_id: &str,
    path: &std::path::Path,
) -> conductor_core::worktree::Worktree {
    conductor_core::worktree::Worktree {
        id: id.into(),
        repo_id: repo_id.into(),
        slug: format!("feat-{id}"),
        branch: format!("feat/{id}"),
        path: path.to_string_lossy().into_owned(),
        ticket_id: None,
        status: conductor_core::worktree::WorktreeStatus::Active,
        created_at: "2024-01-01T00:00:00Z".into(),
        completed_at: None,
        model: None,
        base_branch: None,
    }
}

/// Two repos, each with a repo-level workflow and worktrees holding their own:
/// repo A (`ra`) with worktree `wa` (`a`) and worktree `wa2` (`a2`), and repo B (`rb`)
/// with worktree `wb` (`b`). A worktree with its own `.conductor/` is the repo layer too,
/// so it doesn't list the registered checkout's workflows (#3568). Returns the app, its test channel and the temp dir.
fn make_picker_app() -> (App, std::sync::mpsc::Receiver<Action>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let ra = tmp.path().join("repo-a");
    let wa = tmp.path().join("wt-a");
    let wa2 = tmp.path().join("wt-a2");
    let rb = tmp.path().join("repo-b");
    let wb = tmp.path().join("wt-b");
    write_wf(&ra, "ra", &worktree_wf("ra"));
    write_wf(&wa, "a", &worktree_wf("a"));
    write_wf(&wa2, "a2", &worktree_wf("a2"));
    write_wf(&rb, "rb", &worktree_wf("rb"));
    write_wf(&wb, "b", &worktree_wf("b"));

    let mut app = make_app();
    let (bg_tx, bg_rx) = crate::event::BackgroundSender::channel_for_test();
    app.bg_tx = Some(bg_tx);
    app.state.data.repos = vec![picker_repo("A", &ra), picker_repo("B", &rb)];
    app.state.data.worktrees = vec![
        picker_worktree("wa", "A", &wa),
        picker_worktree("wa2", "A", &wa2),
        picker_worktree("wb", "B", &wb),
    ];
    (app, bg_rx, tmp)
}

// --- Post-create picker (after a worktree is created for a ticket) ---

/// App with a test channel, one repo and an `auto_start_agent` mode, for the post-create picker.
fn make_post_create_app(
    mode: conductor_core::config::AutoStartAgent,
    repo_path: &std::path::Path,
) -> (App, std::sync::mpsc::Receiver<Action>) {
    let mut app = make_app();
    app.config.general.auto_start_agent = mode;
    let (bg_tx, bg_rx) = crate::event::BackgroundSender::channel_for_test();
    app.bg_tx = Some(bg_tx);
    app.state.data.repos = vec![picker_repo("A", repo_path)];
    (app, bg_rx)
}

#[test]
fn post_create_picker_offers_workflows_and_skip_for_ask_and_always() {
    use crate::state::WorkflowPickerItem;
    use conductor_core::config::AutoStartAgent;
    // `always` is deprecated and treated as `ask`.
    for mode in [AutoStartAgent::Ask, AutoStartAgent::Always] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        write_wf(&wt, "build", &worktree_wf("build"));
        let (mut app, rx) = make_post_create_app(mode, &repo);

        app.maybe_start_agent_for_worktree(
            "wt1".into(),
            wt.to_string_lossy().into_owned(),
            "t1".into(),
            "A".into(),
        );
        assert!(
            matches!(app.state.modal, Modal::None),
            "{mode:?}: no agent prompt opens"
        );

        let action = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the post-create picker loads");
        let Action::PostCreatePickerReady { items, .. } = action else {
            panic!("{mode:?}: expected PostCreatePickerReady");
        };
        let names: Vec<&str> = items.iter().map(|i| i.name()).collect();
        assert_eq!(names, vec!["build", "Skip"], "{mode:?}");
        assert!(matches!(items[0], WorkflowPickerItem::Workflow(_)));
        assert!(matches!(items[1], WorkflowPickerItem::Skip));
    }
}

#[test]
fn post_create_picker_is_skipped_without_workflows_or_with_never() {
    use conductor_core::config::AutoStartAgent;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let with_wf = tmp.path().join("wt-wf");
    write_wf(&with_wf, "build", &worktree_wf("build"));

    // `ask` with no workflow to offer, and `never` even with one.
    for (mode, wt_path) in [
        (AutoStartAgent::Ask, &wt),
        (AutoStartAgent::Never, &with_wf),
    ] {
        let (mut app, rx) = make_post_create_app(mode, &repo);
        app.maybe_start_agent_for_worktree(
            "wt1".into(),
            wt_path.to_string_lossy().into_owned(),
            "t1".into(),
            "A".into(),
        );
        assert!(matches!(app.state.modal, Modal::None), "{mode:?}");
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).is_err(),
            "{mode:?}: no picker opens"
        );
    }
}

#[test]
fn settings_cycle_auto_start_agent_never_offers_always() {
    use conductor_core::config::AutoStartAgent;
    for (from, to) in [
        (AutoStartAgent::Ask, AutoStartAgent::Never),
        (AutoStartAgent::Always, AutoStartAgent::Never),
        (AutoStartAgent::Never, AutoStartAgent::Ask),
    ] {
        let mut app = make_app();
        app.config.general.auto_start_agent = from;
        app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
        app.state.settings_category = crate::state::SettingsCategory::General;
        app.state.settings_row_index = crate::ui::settings::general_row::AUTO_START;

        app.handle_settings_cycle_value();

        assert_eq!(app.config.general.auto_start_agent, to, "from {from:?}");
    }
}

#[test]
fn post_create_reports_a_broken_workflow_file_with_and_without_a_picker() {
    use conductor_core::config::AutoStartAgent;
    for has_workflow in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        write_wf(&wt, "broken", "workflow broken {{{ this is not a workflow");
        if has_workflow {
            write_wf(&wt, "build", &worktree_wf("build"));
        }
        let (mut app, rx) = make_post_create_app(AutoStartAgent::Ask, &repo);

        app.maybe_start_agent_for_worktree(
            "wt1".into(),
            wt.to_string_lossy().into_owned(),
            "t1".into(),
            "A".into(),
        );
        let action = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the parse warning is sent back");
        app.update(action);

        let status = app.state.status_message.clone().unwrap_or_default();
        assert!(
            status.contains("failed to parse") && status.contains("broken"),
            "has_workflow={has_workflow}: got {status:?}"
        );
        assert_eq!(
            matches!(app.state.modal, Modal::WorkflowPicker { .. }),
            has_workflow,
            "got {:?}",
            app.state.modal
        );
    }
}

#[cfg(unix)]
#[test]
fn post_create_shows_an_error_when_workflows_cannot_be_listed() {
    use conductor_core::config::AutoStartAgent;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    write_wf(&wt, "build", &worktree_wf("build"));
    let wf_dir = wt.join(".conductor").join("workflows");
    std::fs::set_permissions(&wf_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (mut app, rx) = make_post_create_app(AutoStartAgent::Ask, &repo);

    app.maybe_start_agent_for_worktree(
        "wt1".into(),
        wt.to_string_lossy().into_owned(),
        "t1".into(),
        "A".into(),
    );
    let action = rx.recv_timeout(std::time::Duration::from_secs(10));
    // Restore before asserting so the temp dir can be removed.
    std::fs::set_permissions(&wf_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    app.update(action.expect("the listing error is sent back"));

    match &app.state.modal {
        Modal::Error { message } => {
            assert!(message.contains("Failed to list workflows"), "{message}")
        }
        other => panic!("expected an error modal, got {other:?}"),
    }
}

/// Dispatch PickWorkflow, check it loads off the main thread, and return the loaded action.
fn pick_and_receive(app: &mut App, rx: &std::sync::mpsc::Receiver<Action>) -> Action {
    open_picker_and_receive(app, rx, Action::PickWorkflow)
}

/// Like `pick_and_receive`, for any action that opens a workflow picker.
fn open_picker_and_receive(
    app: &mut App,
    rx: &std::sync::mpsc::Receiver<Action>,
    open: Action,
) -> Action {
    app.update(open);
    assert!(
        matches!(app.state.modal, Modal::Progress { .. }),
        "the picker must show a progress modal while it loads, got {:?}",
        app.state.modal
    );
    assert!(app.state.loading_workflow_picker_defs);
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .expect("the picker loader sends its result")
}

/// The target and sorted workflow names of a successful picker load.
fn loaded_defs(action: &Action) -> (&crate::state::WorkflowPickerTarget, Vec<String>) {
    match action {
        Action::WorkflowPickerDefsLoaded {
            target,
            defs,
            error,
            ..
        } => {
            assert!(error.is_none(), "unexpected load error: {error:?}");
            let mut names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
            names.sort();
            (target, names)
        }
        other => panic!("expected WorkflowPickerDefsLoaded, got {other:?}"),
    }
}

/// The names loaded for worktree `wa`'s picker.
fn loaded_names(action: &Action) -> Vec<String> {
    let (target, names) = loaded_defs(action);
    assert!(
        matches!(target, crate::state::WorkflowPickerTarget::Worktree { worktree_id, .. } if worktree_id == "wa"),
        "expected the worktree target for wa, got {target:?}"
    );
    names
}

/// Put `app` on repo A's PRs pane with one PR selected.
fn focus_repo_a_pr(app: &mut App) {
    app.state.view = View::RepoDetail;
    app.state.selected_repo_id = Some("A".into());
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Prs;
    app.state.filtered_detail_prs = vec![conductor_core::github::GithubPr {
        number: 7,
        title: "a pr".into(),
        url: "https://github.com/x/A/pull/7".into(),
        author: "someone".into(),
        state: "OPEN".into(),
        head_ref_name: "feat/a".into(),
        is_draft: false,
        review_decision: None,
        ci_status: "success".into(),
    }];
    app.state.detail_pr_index = 0;
}

#[test]
fn pr_picker_loads_only_the_selected_repos_worktree_workflows() {
    for open in [Action::PickWorkflow, Action::RunPrWorkflow] {
        let (mut app, rx, tmp) = make_picker_app();
        for (dir, name) in [
            ("repo-a", "ra"),
            ("wt-a", "a"),
            ("wt-a2", "a2"),
            ("repo-b", "rb"),
            ("wt-b", "b"),
        ] {
            write_wf(&tmp.path().join(dir), name, &targeted_wf(name, "pr"));
        }
        focus_repo_a_pr(&mut app);
        let action = open_picker_and_receive(&mut app, &rx, open);
        let (target, names) = loaded_defs(&action);
        assert!(
            matches!(
                target,
                crate::state::WorkflowPickerTarget::Pr { pr_number: 7, .. }
            ),
            "expected the PR target, got {target:?}"
        );
        assert_eq!(names, vec!["a", "a2"]);
    }
}

#[test]
fn pr_picker_reports_an_unknown_repo_without_loading() {
    for open in [Action::PickWorkflow, Action::RunPrWorkflow] {
        let (mut app, _rx, _tmp) = make_picker_app();
        focus_repo_a_pr(&mut app);
        app.state.selected_repo_id = Some("gone".into());
        app.update(open);
        assert_eq!(
            app.state.status_message.as_deref(),
            Some("Repo not found for this PR")
        );
        assert!(!app.state.loading_workflow_picker_defs);
        assert!(matches!(app.state.modal, Modal::None));
    }
}

#[test]
fn pick_workflow_from_worktree_detail_loads_only_that_worktree() {
    let (mut app, rx, _tmp) = make_picker_app();
    app.state.view = View::WorktreeDetail;
    app.state.selected_worktree_id = Some("wa".into());
    let action = pick_and_receive(&mut app, &rx);
    assert_eq!(loaded_names(&action), vec!["a"]);
    app.update(action);
    assert!(
        matches!(app.state.modal, Modal::WorkflowPicker { .. }),
        "expected the picker to open, got {:?}",
        app.state.modal
    );
}

#[test]
fn pick_workflow_from_dashboard_worktree_row_loads_only_that_worktree() {
    let (mut app, rx, _tmp) = make_picker_app();
    app.state.view = View::Dashboard;
    let row = app
        .state
        .dashboard_rows()
        .iter()
        .position(|r| matches!(r, crate::state::DashboardRow::Worktree { idx: 0, .. }))
        .expect("the dashboard lists worktree wa");
    app.state.dashboard_index = row;
    let action = pick_and_receive(&mut app, &rx);
    assert_eq!(loaded_names(&action), vec!["a"]);
}

#[test]
fn pick_workflow_from_repo_detail_worktrees_loads_only_that_worktree() {
    let (mut app, rx, _tmp) = make_picker_app();
    app.state.view = View::RepoDetail;
    app.state.selected_repo_id = Some("A".into());
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Worktrees;
    app.state.detail_worktrees = vec![app.state.data.worktrees[0].clone()];
    app.state.detail_wt_index = 0;
    let action = pick_and_receive(&mut app, &rx);
    assert_eq!(loaded_names(&action), vec!["a"]);
}

#[test]
fn pick_workflow_on_a_worktree_without_its_own_conductor_dir_loads_its_repo() {
    let (mut app, rx, tmp) = make_picker_app();
    std::fs::remove_dir_all(tmp.path().join("wt-a").join(".conductor")).unwrap();
    app.state.view = View::WorktreeDetail;
    app.state.selected_worktree_id = Some("wa".into());
    let action = pick_and_receive(&mut app, &rx);
    assert_eq!(loaded_names(&action), vec!["ra"]);
}

#[test]
fn pick_workflow_reports_a_broken_workflow_file_in_the_status_line() {
    let (mut app, rx, tmp) = make_picker_app();
    write_wf(
        &tmp.path().join("wt-a"),
        "broken",
        "workflow broken {{{ this is not a workflow",
    );
    app.state.view = View::WorktreeDetail;
    app.state.selected_worktree_id = Some("wa".into());
    let action = pick_and_receive(&mut app, &rx);
    match &action {
        Action::WorkflowPickerDefsLoaded { warnings, .. } => {
            assert!(
                warnings.iter().any(|w| w.file.contains("broken")),
                "expected a warning for broken.wf, got {warnings:?}"
            );
        }
        other => panic!("expected WorkflowPickerDefsLoaded, got {other:?}"),
    }
    app.update(action);
    let status = app.state.status_message.clone().unwrap_or_default();
    assert!(
        status.contains("failed to parse") && status.contains("broken"),
        "expected a parse warning in the status line, got {status:?}"
    );
    assert!(
        matches!(app.state.modal, Modal::WorkflowPicker { .. }),
        "the valid workflows still open the picker, got {:?}",
        app.state.modal
    );
}

// Confirming a Repo-targeted workflow with no inputs should open the ModelPicker.
#[test]
fn workflow_picker_confirm_repo_target() {
    let mut app = make_app();
    let def = make_workflow_def("deploy", "repo");
    app.state.modal = Modal::WorkflowPicker {
        target: crate::state::WorkflowPickerTarget::Repo {
            repo_id: "r1".into(),
            repo_path: "/tmp/repo".into(),
            repo_name: "my-repo".into(),
        },
        items: vec![crate::state::WorkflowPickerItem::Workflow(def)],
        selected: 0,
        scroll_offset: 0,
    };
    app.handle_workflow_picker_confirm();
    assert!(
        matches!(app.state.modal, Modal::ModelPicker { .. }),
        "expected ModelPicker after confirming repo workflow with no inputs"
    );
}

// --- ToggleForeachStepExpand ---

#[test]
fn toggle_foreach_step_expand_inserts_and_removes() {
    use conductor_core::workflow::STEP_ROLE_FOREACH;
    let mut app = make_app();

    // Set up a foreach step at index 0.
    let base = crate::state::tests::make_wf_step("step-foreach", "run-1", "items", 0);
    app.state.data.workflow_steps = vec![conductor_core::workflow::WorkflowRunStep {
        role: STEP_ROLE_FOREACH.into(),
        ..base
    }];
    app.state.workflow_step_index = 0;

    // First toggle: step ID should be inserted into the expanded set.
    assert!(!app.state.expanded_foreach_step_ids.contains("step-foreach"));
    app.update(Action::ToggleForeachStepExpand);
    assert!(app.state.expanded_foreach_step_ids.contains("step-foreach"));

    // Second toggle: step ID should be removed.
    app.update(Action::ToggleForeachStepExpand);
    assert!(!app.state.expanded_foreach_step_ids.contains("step-foreach"));
}

#[test]
fn toggle_foreach_step_expand_ignores_non_foreach_step() {
    let mut app = make_app();

    // A step with a different role (e.g. "actor") should be ignored.
    let step = crate::state::tests::make_wf_step("step-actor", "run-1", "build", 0);
    app.state.data.workflow_steps = vec![step]; // default role is "actor"
    app.state.workflow_step_index = 0;

    app.update(Action::ToggleForeachStepExpand);
    assert!(
        app.state.expanded_foreach_step_ids.is_empty(),
        "non-foreach step must not be expanded"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// sync_selection_arcs: clears stale events when selection changes
// ═══════════════════════════════════════════════════════════════════════

fn make_agent_event(id: &str) -> conductor_core::agent::AgentRunEvent {
    conductor_core::agent::AgentRunEvent {
        id: id.to_string(),
        run_id: "run1".to_string(),
        kind: "text".to_string(),
        summary: "hello".to_string(),
        started_at: "2024-01-01T00:00:00Z".to_string(),
        ended_at: None,
        metadata: None,
    }
}

#[test]
fn sync_selection_arcs_clears_worktree_events_on_change() {
    let mut app = make_app();
    // Seed some events and set the old Arc value to "w1"
    app.state.data.agent_events = vec![make_agent_event("e1")];
    *app.selected_worktree_id_shared.lock().unwrap() = Some("w1".into());

    // Navigate to a different worktree
    app.state.selected_worktree_id = Some("w2".into());
    app.sync_selection_arcs();

    assert!(
        app.state.data.agent_events.is_empty(),
        "events must be cleared when worktree selection changes"
    );
    assert_eq!(
        *app.selected_worktree_id_shared.lock().unwrap(),
        Some("w2".into()),
        "shared Arc must reflect the new selection"
    );
}

#[test]
fn sync_selection_arcs_preserves_events_when_selection_unchanged() {
    let mut app = make_app();
    app.state.data.agent_events = vec![make_agent_event("e1")];
    *app.selected_worktree_id_shared.lock().unwrap() = Some("w1".into());

    // Same worktree — no change
    app.state.selected_worktree_id = Some("w1".into());
    app.sync_selection_arcs();

    assert_eq!(
        app.state.data.agent_events.len(),
        1,
        "events must NOT be cleared when worktree selection is unchanged"
    );
}

#[test]
fn sync_selection_arcs_clears_on_deselect() {
    let mut app = make_app();
    app.state.data.agent_events = vec![make_agent_event("e3")];
    *app.selected_worktree_id_shared.lock().unwrap() = Some("w1".into());

    // Deselect (None)
    app.state.selected_worktree_id = None;
    app.sync_selection_arcs();

    assert!(
        app.state.data.agent_events.is_empty(),
        "events must be cleared when worktree is deselected"
    );
    assert_eq!(*app.selected_worktree_id_shared.lock().unwrap(), None);
}

#[test]
fn sync_selection_arcs_no_clear_on_first_select() {
    let mut app = make_app();
    // Arc starts None, state moves to Some — this IS a change, so events clear.
    // (Going from no selection to a selection means stale data should be dropped.)
    app.state.data.agent_events = vec![make_agent_event("e4")];
    // Arc already None (default), state transitions from None → Some
    app.state.selected_worktree_id = Some("w1".into());
    app.sync_selection_arcs();

    assert!(
        app.state.data.agent_events.is_empty(),
        "events should be cleared on first selection (None → Some)"
    );
}

// Confirming a standalone Worktree-targeted workflow with no inputs and no
// ═══════════════════════════════════════════════════════════════════════
// Workflow name filter action tests
// ═══════════════════════════════════════════════════════════════════════

/// App with the workflow column's Runs pane focused.
fn make_app_runs_focused() -> App {
    let mut app = make_app();
    app.state.column_focus = crate::state::ColumnFocus::Workflow;
    app.state.workflows_focus = WorkflowsFocus::Runs;
    app
}

#[test]
fn open_search_in_runs_keeps_current_query() {
    let mut app = make_app_runs_focused();
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.update(Action::OpenSearch);
    let search = app.state.search(SearchPane::WorkflowRuns);
    assert!(search.editing);
    assert_eq!(search.query, "release");
    assert_eq!(
        app.state.editing_search_pane(),
        Some(SearchPane::WorkflowRuns)
    );
}

#[test]
fn open_search_in_runs_starts_empty_when_no_query() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    assert!(app.state.search(SearchPane::WorkflowRuns).editing);
    assert_eq!(app.state.search(SearchPane::WorkflowRuns).query, "");
}

#[test]
fn search_input_appends_chars_to_the_open_search() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput('f'));
    app.update(Action::SearchInput('o'));
    app.update(Action::SearchInput('o'));
    assert_eq!(app.state.search(SearchPane::WorkflowRuns).query, "foo");
}

#[test]
fn search_input_ignored_when_no_search_is_open() {
    let mut app = make_app_runs_focused();
    app.update(Action::SearchInput('x'));
    assert_eq!(app.state.search(SearchPane::WorkflowRuns).query, "");
}

#[test]
fn search_backspace_removes_char() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput('a'));
    app.update(Action::SearchInput('b'));
    app.update(Action::SearchBackspace);
    assert_eq!(app.state.search(SearchPane::WorkflowRuns).query, "a");
}

#[test]
fn search_confirm_keeps_query_and_returns_to_navigation() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput('r'));
    app.update(Action::SearchInput('e'));
    app.update(Action::SearchConfirm);
    let search = app.state.search(SearchPane::WorkflowRuns);
    assert!(!search.editing);
    assert_eq!(search.query, "re");
    assert_eq!(app.state.workflows_focus, WorkflowsFocus::Runs);
    assert_eq!(app.state.editing_search_pane(), None);
}

#[test]
fn search_confirm_with_whitespace_only_clears_search() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput(' '));
    app.update(Action::SearchConfirm);
    assert!(!app.state.search(SearchPane::WorkflowRuns).is_on());
    assert_eq!(app.state.search_query(SearchPane::WorkflowRuns), None);
}

#[test]
fn search_cancel_clears_query() {
    let mut app = make_app_runs_focused();
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.update(Action::OpenSearch);
    app.update(Action::SearchCancel);
    let search = app.state.search(SearchPane::WorkflowRuns);
    assert!(!search.editing);
    assert_eq!(search.query, "");
    assert_eq!(app.state.workflows_focus, WorkflowsFocus::Runs);
}

#[test]
fn runs_search_filters_live_while_typing() {
    let mut app = make_app_runs_focused();
    app.state.selected_repo_id = Some("repo1".to_string());
    app.state.data.workflow_runs = vec![
        make_wf_run_named("r1", "process-release"),
        make_wf_run_named("r2", "process-feature"),
    ];
    app.state.rebuild_workflow_run_rows();
    app.state.workflow_run_index = 1;
    app.update(Action::OpenSearch);
    for c in "rel".chars() {
        app.update(Action::SearchInput(c));
    }
    assert_eq!(app.state.visible_workflow_run_rows_len(), 1);
    assert_eq!(app.state.workflow_run_index, 0, "selection clamped");
    app.update(Action::SearchCancel);
    assert_eq!(app.state.visible_workflow_run_rows_len(), 2);
}

#[test]
fn opening_a_search_confirms_another_one_still_being_typed() {
    let mut app = make_app_runs_focused();
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput('x'));
    app.state.column_focus = crate::state::ColumnFocus::Content;
    app.state.view = View::Dashboard;
    app.update(Action::OpenSearch);
    assert!(!app.state.search(SearchPane::WorkflowRuns).editing);
    assert_eq!(app.state.search(SearchPane::WorkflowRuns).query, "x");
    assert_eq!(app.state.editing_search_pane(), Some(SearchPane::Dashboard));
}

#[test]
fn search_queries_persist_per_pane_across_focus_switches() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Worktrees;
    app.update(Action::OpenSearch);
    for c in "fix".chars() {
        app.update(Action::SearchInput(c));
    }
    app.update(Action::SearchConfirm);

    // Switch to the PRs pane, search there, then to the workflow column and back.
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Prs;
    app.update(Action::OpenSearch);
    app.update(Action::SearchInput('7'));
    app.update(Action::SearchConfirm);
    app.update(Action::FocusWorkflowColumn);
    app.update(Action::FocusContentColumn);
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Worktrees;

    assert_eq!(app.state.search(SearchPane::RepoWorktrees).query, "fix");
    assert_eq!(app.state.search(SearchPane::RepoPrs).query, "7");

    // Esc clears only the pane being searched.
    app.update(Action::OpenSearch);
    app.update(Action::SearchCancel);
    assert_eq!(app.state.search(SearchPane::RepoWorktrees).query, "");
    assert_eq!(app.state.search(SearchPane::RepoPrs).query, "7");
}

#[test]
fn open_search_does_nothing_in_a_pane_without_search() {
    let mut app = make_app();
    app.state.view = View::RepoDetail;
    app.state.repo_detail_focus = crate::state::RepoDetailFocus::Info;
    app.update(Action::OpenSearch);
    assert_eq!(app.state.editing_search_pane(), None);
}

#[test]
fn search_next_and_prev_jump_between_step_agent_matches() {
    let mut app = make_app();
    app.state.view = View::WorkflowRunDetail;
    app.state.workflow_run_detail_focus = crate::state::WorkflowRunDetailFocus::AgentActivity;
    let mut events = Vec::new();
    for (i, summary) in ["alpha", "needle one", "beta", "needle two"]
        .iter()
        .enumerate()
    {
        let mut ev = crate::state::tests::make_event(&format!("e{i}"), "run");
        ev.summary = summary.to_string();
        events.push(ev);
    }
    app.state.data.step_agent_events = events;

    app.update(Action::OpenSearch);
    for c in "NEEDLE".chars() {
        app.update(Action::SearchInput(c));
    }
    assert_eq!(
        app.state.step_agent_event_index, 1,
        "typing jumps to first match"
    );
    app.update(Action::SearchConfirm);
    app.update(Action::SearchNext);
    assert_eq!(app.state.step_agent_event_index, 3);
    app.update(Action::SearchNext);
    assert_eq!(app.state.step_agent_event_index, 1, "n wraps around");
    app.update(Action::SearchPrev);
    assert_eq!(app.state.step_agent_event_index, 3, "N wraps around");
}

#[test]
fn search_next_in_event_detail_scrolls_to_matching_line() {
    let mut app = make_app();
    app.state.modal = Modal::EventDetail {
        title: "event".to_string(),
        body: "first\nsecond match\nthird\nfourth match".to_string(),
        line_count: 4,
        scroll_offset: 0,
        horizontal_offset: 0,
    };
    app.update(Action::OpenSearch);
    for c in "match".chars() {
        app.update(Action::SearchInput(c));
    }
    app.update(Action::SearchConfirm);
    let offset = |app: &App| match app.state.modal {
        Modal::EventDetail { scroll_offset, .. } => scroll_offset,
        _ => panic!("event detail closed"),
    };
    assert_eq!(offset(&app), 1);
    app.update(Action::SearchNext);
    assert_eq!(offset(&app), 3);
    app.update(Action::SearchNext);
    assert_eq!(offset(&app), 1);

    // Closing the modal closes its search bar but keeps the query.
    app.update(Action::OpenSearch);
    app.update(Action::DismissModal);
    assert!(!app.state.search(SearchPane::EventDetail).editing);
    assert_eq!(app.state.search(SearchPane::EventDetail).query, "match");
}

// ═══════════════════════════════════════════════════════════════════════
// workflow_name_filter applied consistently in visible_workflow_run_rows
// and visible_workflow_run_rows_len
// ═══════════════════════════════════════════════════════════════════════

fn make_wf_run_named(id: &str, name: &str) -> conductor_core::workflow::ConductorWorkflowRun {
    let mut run = crate::state::tests::make_wf_run_full(
        id,
        conductor_core::workflow::WorkflowRunStatus::Running,
        None,
    );
    run.run.workflow_name = name.to_string();
    run
}

#[test]
fn workflow_name_filter_hides_non_matching_runs() {
    let mut app = make_app();
    // Use repo-scoped mode to avoid global-mode RepoHeader/TargetHeader overhead.
    app.state.selected_repo_id = Some("repo1".to_string());
    app.state.data.workflow_runs = vec![
        make_wf_run_named("r1", "process-release"),
        make_wf_run_named("r2", "process-feature"),
        make_wf_run_named("r3", "process-release"),
    ];
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();

    // Only the two release runs should be visible
    assert_eq!(rows.len(), len, "rows() and rows_len() must agree");
    // Each matching run produces exactly one Parent row (no children, no steps in test data)
    assert_eq!(len, 2);
}

#[test]
fn workflow_name_filter_case_insensitive() {
    let mut app = make_app();
    app.state.selected_repo_id = Some("repo1".to_string());
    app.state.data.workflow_runs = vec![
        make_wf_run_named("r1", "Process-Release"),
        make_wf_run_named("r2", "process-feature"),
    ];
    app.state.search_mut(SearchPane::WorkflowRuns).query = "RELEASE".to_string();
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();
    assert_eq!(rows.len(), len);
    assert_eq!(len, 1);
}

#[test]
fn no_workflow_name_filter_shows_all_runs() {
    let mut app = make_app();
    app.state.selected_repo_id = Some("repo1".to_string());
    app.state.data.workflow_runs = vec![
        make_wf_run_named("r1", "process-release"),
        make_wf_run_named("r2", "process-feature"),
    ];
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();
    assert_eq!(rows.len(), len);
    assert_eq!(len, 2);
}

#[test]
fn workflow_name_filter_global_mode_hides_non_matching_runs() {
    let mut app = make_app();
    // Global mode: no repo or worktree selected.
    app.state.selected_repo_id = None;
    app.state.selected_worktree_id = None;
    // Two runs under the same target label so they end up in one repo+target group.
    let mut r1 = make_wf_run_named("r1", "process-release");
    r1.target_label = Some("my-repo/wt1".to_string());
    let mut r2 = make_wf_run_named("r2", "process-feature");
    r2.target_label = Some("my-repo/wt1".to_string());
    app.state.data.workflow_runs = vec![r1, r2];
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();

    // rows() and rows_len() must agree.
    assert_eq!(
        rows.len(),
        len,
        "rows() and rows_len() must agree in global mode"
    );
    // 1 RepoHeader + 1 TargetHeader + 1 Parent (only the release run).
    assert_eq!(len, 3);
    let parent_count = rows
        .iter()
        .filter(|r| matches!(r, crate::state::WorkflowRunRow::Parent { .. }))
        .count();
    assert_eq!(
        parent_count, 1,
        "only the matching run should be a Parent row"
    );
}

#[test]
fn workflow_name_filter_global_mode_no_filter_shows_all() {
    let mut app = make_app();
    app.state.selected_repo_id = None;
    app.state.selected_worktree_id = None;
    let mut r1 = make_wf_run_named("r1", "process-release");
    r1.target_label = Some("my-repo/wt1".to_string());
    let mut r2 = make_wf_run_named("r2", "process-feature");
    r2.target_label = Some("my-repo/wt1".to_string());
    app.state.data.workflow_runs = vec![r1, r2];
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();

    assert_eq!(
        rows.len(),
        len,
        "rows() and rows_len() must agree in global mode"
    );
    // 1 RepoHeader + 1 TargetHeader + 2 Parent rows.
    assert_eq!(len, 4);
}

#[test]
fn workflow_name_filter_matching_parent_shows_child_even_when_child_name_differs() {
    let mut app = make_app();
    app.state.selected_repo_id = Some("repo1".to_string());
    // Parent matches filter; child does not match by name but is still shown as a child.
    let parent = make_wf_run_named("p1", "process-release");
    let mut child = make_wf_run_named("c1", "process-feature");
    child.run.parent_workflow_run_id = Some("p1".to_string());
    app.state.data.workflow_runs = vec![parent, child];
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();
    assert_eq!(rows.len(), len);
    // Name filter is applied only to root runs; children of matching roots are always shown.
    // 1 Parent row + 1 Child row.
    assert_eq!(len, 2);
    assert!(
        matches!(&rows[0], crate::state::WorkflowRunRow::Parent { run_id, .. } if run_id == "p1"),
        "matching parent should be the first row"
    );
    assert!(
        matches!(&rows[1], crate::state::WorkflowRunRow::Child { run_id, .. } if run_id == "c1"),
        "child of matching parent must appear even though its name does not match the filter"
    );
}

#[test]
fn workflow_name_filter_filter_does_not_suppress_expanded_steps() {
    let mut app = make_app();
    app.state.selected_repo_id = Some("repo1".to_string());
    let run = make_wf_run_named("r1", "process-release");
    app.state.data.workflow_runs = vec![run];
    app.state.data.workflow_run_steps.insert(
        "r1".to_string(),
        vec![
            crate::state::tests::make_wf_step("s1", "r1", "step-one", 0),
            crate::state::tests::make_wf_step("s2", "r1", "step-two", 1),
        ],
    );
    app.state.expanded_step_run_ids.insert("r1".to_string());
    app.state.search_mut(SearchPane::WorkflowRuns).query = "release".to_string();
    app.state.rebuild_workflow_run_rows();

    let rows = app.state.visible_workflow_run_rows();
    let len = app.state.visible_workflow_run_rows_len();
    assert_eq!(rows.len(), len);
    // 1 Parent + 2 Step rows.
    assert_eq!(len, 3);
    let step_count = rows
        .iter()
        .filter(|r| matches!(r, crate::state::WorkflowRunRow::Step { .. }))
        .count();
    assert_eq!(
        step_count, 2,
        "expanded steps must appear alongside matching parent"
    );
}

// active agent run should open the ModelPicker.
#[test]
fn workflow_picker_confirm_worktree_target() {
    let mut app = make_app();
    let def = make_workflow_def("build", "worktree");
    app.state.modal = Modal::WorkflowPicker {
        target: crate::state::WorkflowPickerTarget::Worktree {
            worktree_id: "w1".into(),
            worktree_path: "/tmp/ws/w1".into(),
            repo_path: "/tmp/repo".into(),
        },
        items: vec![crate::state::WorkflowPickerItem::Workflow(def)],
        selected: 0,
        scroll_offset: 0,
    };
    // Empty in-memory DB → active_run_blocks_dispatch returns false → proceeds to ModelPicker.
    app.handle_workflow_picker_confirm();
    assert!(
        matches!(app.state.modal, Modal::ModelPicker { .. }),
        "expected ModelPicker after confirming worktree workflow with no inputs"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Settings → Runtimes CRUD (settings_management.rs)
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn runtimes_edit_builtin_claude_drills_into_detail_view() {
    let mut app = make_app();
    app.update(Action::OpenSettings);
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.state.settings_row_index = 0; // claude built-in is always rendered first
    app.handle_runtimes_edit();
    let detail = app
        .state
        .settings_runtime_detail
        .as_ref()
        .expect("drill-in active");
    assert_eq!(detail.name, "claude");
}

#[test]
fn runtimes_add_action_opens_input_modal_for_name() {
    let mut app = make_app();
    app.update(Action::OpenSettings);
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.update(Action::RuntimesAdd);
    match &app.state.modal {
        Modal::Input {
            title, on_submit, ..
        } => {
            assert!(title.contains("Add"));
            assert!(matches!(
                on_submit,
                crate::state::InputAction::SettingsAddRuntime
            ));
        }
        other => panic!("expected Input modal for runtime name, got {other:?}"),
    }
}

#[test]
fn runtimes_add_name_step_creates_runtime_and_drills_in() {
    use crate::state::InputAction;
    let mut app = make_app();
    app.handle_settings_input_submit(InputAction::SettingsAddRuntime, "qwen-local".into());
    assert!(matches!(app.state.modal, Modal::None));
    let rt = app
        .config
        .runtimes
        .get("qwen-local")
        .expect("runtime created");
    assert!(rt.supported_models.is_empty());
    let detail = app
        .state
        .settings_runtime_detail
        .as_ref()
        .expect("drill-in active");
    assert_eq!(detail.name, "qwen-local");
}

#[test]
fn runtimes_add_rejects_claude_name() {
    use crate::state::InputAction;
    let mut app = make_app();
    app.handle_settings_input_submit(InputAction::SettingsAddRuntime, "claude".into());
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    assert!(!app.config.runtimes.contains_key("claude"));
}

#[test]
fn runtimes_add_rejects_duplicate_name() {
    use crate::state::InputAction;
    let mut app = make_app();
    app.config.runtimes.insert(
        "qwen-local".to_string(),
        conductor_core::config::RuntimeConfig::default(),
    );
    app.handle_settings_input_submit(InputAction::SettingsAddRuntime, "qwen-local".into());
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn runtimes_edit_action_drills_into_detail_view() {
    let mut app = make_app();
    let rt = conductor_core::config::RuntimeConfig {
        runtime_type: Some("claude".into()),
        supported_models: vec!["a".into(), "b".into()],
        ..Default::default()
    };
    app.config.runtimes.insert("qwen-local".into(), rt);
    app.refresh_settings_display();
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    // Index 0 is built-in claude; 1 is qwen-local.
    app.state.settings_row_index = 1;
    app.handle_runtimes_edit();
    let detail = app
        .state
        .settings_runtime_detail
        .as_ref()
        .expect("drill-in active");
    assert_eq!(detail.name, "qwen-local");
}

#[test]
fn runtimes_delete_built_in_claude_is_noop_with_status_message() {
    let mut app = make_app();
    app.refresh_settings_display();
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.state.settings_row_index = 0; // claude built-in
    app.handle_runtimes_delete();
    assert!(matches!(app.state.modal, Modal::None));
    assert!(app
        .state
        .status_message
        .as_deref()
        .unwrap_or("")
        .contains("Cannot delete"));
}

#[test]
fn runtimes_delete_user_runtime_opens_confirm_modal() {
    let mut app = make_app();
    app.config.runtimes.insert(
        "qwen-local".into(),
        conductor_core::config::RuntimeConfig::default(),
    );
    app.refresh_settings_display();
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.state.settings_row_index = 1;
    app.handle_runtimes_delete();
    match &app.state.modal {
        Modal::Confirm {
            message,
            on_confirm,
            ..
        } => {
            assert!(message.contains("qwen-local"));
            assert!(matches!(
                on_confirm,
                crate::state::ConfirmAction::DeleteRuntime { name } if name == "qwen-local"
            ));
        }
        other => panic!("expected Confirm modal, got {other:?}"),
    }
}

#[test]
fn runtimes_confirm_delete_removes_runtime_from_config() {
    let mut app = make_app();
    app.config.runtimes.insert(
        "qwen-local".into(),
        conductor_core::config::RuntimeConfig::default(),
    );
    app.execute_confirm_action(crate::state::ConfirmAction::DeleteRuntime {
        name: "qwen-local".into(),
    });
    assert!(!app.config.runtimes.contains_key("qwen-local"));
}

// ── Runtime detail view (drill-in) ────────────────────────────────────────

fn make_app_with_runtime(name: &str, models: Vec<&str>) -> App {
    let mut app = make_app();
    let rt = conductor_core::config::RuntimeConfig {
        runtime_type: Some("claude".into()),
        supported_models: models.into_iter().map(String::from).collect(),
        ..Default::default()
    };
    app.config.runtimes.insert(name.to_string(), rt);
    app.refresh_settings_display();
    app
}

#[test]
fn runtime_detail_model_add_appends_and_focuses_new_row() {
    use crate::state::InputAction;
    let mut app = make_app_with_runtime("qwen-local", vec!["a"]);
    app.enter_runtime_detail("qwen-local");
    app.handle_settings_input_submit(
        InputAction::SettingsAddModel {
            runtime: "qwen-local".into(),
        },
        "b".into(),
    );
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string(), "b".to_string()]);
    let detail = app.state.settings_runtime_detail.as_ref().unwrap();
    assert_eq!(detail.model_index, 1);
}

#[test]
fn runtime_detail_model_add_rejects_duplicate() {
    use crate::state::InputAction;
    let mut app = make_app_with_runtime("qwen-local", vec!["a"]);
    app.enter_runtime_detail("qwen-local");
    app.handle_settings_input_submit(
        InputAction::SettingsAddModel {
            runtime: "qwen-local".into(),
        },
        "a".into(),
    );
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string()]);
}

#[test]
fn runtime_detail_model_edit_replaces_focused_row() {
    use crate::state::InputAction;
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b"]);
    app.enter_runtime_detail("qwen-local");
    app.handle_settings_input_submit(
        InputAction::SettingsEditModel {
            runtime: "qwen-local".into(),
            index: 1,
        },
        "c".into(),
    );
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string(), "c".to_string()]);
}

#[test]
fn runtime_detail_model_move_up_swaps_with_previous() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b", "c"]);
    app.enter_runtime_detail("qwen-local");
    app.state
        .settings_runtime_detail
        .as_mut()
        .unwrap()
        .model_index = 2;
    app.handle_runtime_detail_model_move_up();
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(
        rt.supported_models,
        vec!["a".to_string(), "c".to_string(), "b".to_string()]
    );
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        1
    );
}

#[test]
fn runtime_detail_model_move_up_at_top_is_noop() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b"]);
    app.enter_runtime_detail("qwen-local");
    // model_index defaults to 0
    app.handle_runtime_detail_model_move_up();
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        0
    );
}

#[test]
fn runtime_detail_model_move_down_at_bottom_is_noop() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b"]);
    app.enter_runtime_detail("qwen-local");
    app.state
        .settings_runtime_detail
        .as_mut()
        .unwrap()
        .model_index = 1;
    app.handle_runtime_detail_model_move_down();
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn runtime_detail_model_move_down_swaps_with_next() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b", "c"]);
    app.enter_runtime_detail("qwen-local");
    // Focus the first row, then move it down.
    app.handle_runtime_detail_model_move_down();
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(
        rt.supported_models,
        vec!["b".to_string(), "a".to_string(), "c".to_string()]
    );
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        1
    );
}

#[test]
fn runtime_detail_model_delete_removes_and_clamps_focus() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b", "c"]);
    app.enter_runtime_detail("qwen-local");
    app.state
        .settings_runtime_detail
        .as_mut()
        .unwrap()
        .model_index = 2;
    app.execute_confirm_action(crate::state::ConfirmAction::DeleteRuntimeModel {
        runtime: "qwen-local".into(),
        index: 2,
    });
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(rt.supported_models, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        1
    );
}

#[test]
fn runtime_detail_env_add_inserts_new_pair() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    let fields = vec![
        FormField {
            label: "Key".into(),
            value: "ANTHROPIC_BASE_URL".into(),
            placeholder: String::new(),
            manually_edited: true,
            required: true,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
        FormField {
            label: "Value".into(),
            value: "https://x".into(),
            placeholder: String::new(),
            manually_edited: true,
            required: false,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
    ];
    app.submit_add_runtime_env_var(fields, "qwen-local");
    let rt = app.config.runtimes.get("qwen-local").unwrap();
    assert_eq!(
        rt.env.get("ANTHROPIC_BASE_URL").map(String::as_str),
        Some("https://x")
    );
}

#[test]
fn runtime_detail_env_add_rejects_duplicate_key() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.config
        .runtimes
        .get_mut("qwen-local")
        .unwrap()
        .env
        .insert("FOO".into(), "old".into());
    app.refresh_settings_display();
    app.enter_runtime_detail("qwen-local");
    let fields = vec![
        FormField {
            label: "Key".into(),
            value: "FOO".into(),
            placeholder: String::new(),
            manually_edited: true,
            required: true,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
        FormField {
            label: "Value".into(),
            value: "new".into(),
            placeholder: String::new(),
            manually_edited: true,
            required: false,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
    ];
    app.submit_add_runtime_env_var(fields, "qwen-local");
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    // Existing value preserved.
    assert_eq!(
        app.config
            .runtimes
            .get("qwen-local")
            .unwrap()
            .env
            .get("FOO")
            .map(String::as_str),
        Some("old")
    );
}

#[test]
fn runtime_detail_env_edit_value_replaces_value_only() {
    use crate::state::InputAction;
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.config
        .runtimes
        .get_mut("qwen-local")
        .unwrap()
        .env
        .insert("FOO".into(), "old".into());
    app.refresh_settings_display();
    app.enter_runtime_detail("qwen-local");
    app.handle_settings_input_submit(
        InputAction::SettingsEditEnvValue {
            runtime: "qwen-local".into(),
            key: "FOO".into(),
        },
        "new".into(),
    );
    assert_eq!(
        app.config
            .runtimes
            .get("qwen-local")
            .unwrap()
            .env
            .get("FOO")
            .map(String::as_str),
        Some("new")
    );
}

#[test]
fn runtime_detail_env_delete_removes_pair_and_reveal_state() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.config
        .runtimes
        .get_mut("qwen-local")
        .unwrap()
        .env
        .insert("FOO_TOKEN".into(), "secret".into());
    app.refresh_settings_display();
    app.enter_runtime_detail("qwen-local");
    app.state
        .settings_runtime_detail
        .as_mut()
        .unwrap()
        .revealed_env_keys
        .insert("FOO_TOKEN".into());
    app.execute_confirm_action(crate::state::ConfirmAction::DeleteRuntimeEnvVar {
        runtime: "qwen-local".into(),
        key: "FOO_TOKEN".into(),
    });
    assert!(app
        .config
        .runtimes
        .get("qwen-local")
        .unwrap()
        .env
        .is_empty());
    assert!(!app
        .state
        .settings_runtime_detail
        .as_ref()
        .unwrap()
        .revealed_env_keys
        .contains("FOO_TOKEN"));
}

#[test]
fn runtime_detail_toggle_section_cycles_focus() {
    use crate::state::RuntimeDetailFocus;
    let mut app = make_app_with_runtime("qwen-local", vec!["a"]);
    app.enter_runtime_detail("qwen-local");
    assert!(matches!(
        app.state.settings_runtime_detail.as_ref().unwrap().focus,
        RuntimeDetailFocus::Models
    ));
    app.handle_runtime_detail_toggle_section();
    assert!(matches!(
        app.state.settings_runtime_detail.as_ref().unwrap().focus,
        RuntimeDetailFocus::Environment
    ));
    app.handle_runtime_detail_toggle_section();
    assert!(matches!(
        app.state.settings_runtime_detail.as_ref().unwrap().focus,
        RuntimeDetailFocus::Models
    ));
}

#[test]
fn runtime_detail_toggle_section_noop_without_detail() {
    let mut app = make_app();
    app.handle_runtime_detail_toggle_section();
    assert!(app.state.settings_runtime_detail.is_none());
}

#[test]
fn runtime_detail_env_toggle_reveal_flips_state() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.config
        .runtimes
        .get_mut("qwen-local")
        .unwrap()
        .env
        .insert("FOO_TOKEN".into(), "secret".into());
    app.refresh_settings_display();
    app.enter_runtime_detail("qwen-local");
    app.state.settings_runtime_detail.as_mut().unwrap().focus =
        crate::state::RuntimeDetailFocus::Environment;

    app.handle_runtime_detail_env_toggle_reveal();
    assert!(app
        .state
        .settings_runtime_detail
        .as_ref()
        .unwrap()
        .revealed_env_keys
        .contains("FOO_TOKEN"));

    app.handle_runtime_detail_env_toggle_reveal();
    assert!(!app
        .state
        .settings_runtime_detail
        .as_ref()
        .unwrap()
        .revealed_env_keys
        .contains("FOO_TOKEN"));
}

#[test]
fn runtime_detail_env_toggle_reveal_noop_when_no_env_vars() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    app.handle_runtime_detail_env_toggle_reveal();
    assert!(app
        .state
        .settings_runtime_detail
        .as_ref()
        .unwrap()
        .revealed_env_keys
        .is_empty());
}

fn env_form_fields(key: &str, value: &str) -> Vec<FormField> {
    vec![
        FormField {
            label: "Key".into(),
            value: key.into(),
            placeholder: String::new(),
            manually_edited: true,
            required: true,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
        FormField {
            label: "Value".into(),
            value: value.into(),
            placeholder: String::new(),
            manually_edited: true,
            required: false,
            readonly: false,
            field_type: crate::state::FormFieldType::Text,
        },
    ]
}

#[test]
fn submit_add_runtime_env_var_rejects_empty_key() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    app.submit_add_runtime_env_var(env_form_fields("   ", "v"), "qwen-local");
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    assert!(app
        .config
        .runtimes
        .get("qwen-local")
        .unwrap()
        .env
        .is_empty());
}

#[test]
fn submit_add_runtime_env_var_rejects_key_with_equals_sign() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    app.submit_add_runtime_env_var(env_form_fields("FOO=BAR", "v"), "qwen-local");
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    assert!(app
        .config
        .runtimes
        .get("qwen-local")
        .unwrap()
        .env
        .is_empty());
}

#[test]
fn submit_add_runtime_env_var_rejects_key_with_whitespace() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    app.submit_add_runtime_env_var(env_form_fields("FOO BAR", "v"), "qwen-local");
    assert!(matches!(app.state.modal, Modal::Error { .. }));
    assert!(app
        .config
        .runtimes
        .get("qwen-local")
        .unwrap()
        .env
        .is_empty());
}

#[test]
fn submit_add_runtime_env_var_rejects_missing_runtime() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.enter_runtime_detail("qwen-local");
    app.submit_add_runtime_env_var(env_form_fields("FOO", "v"), "ghost-runtime");
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn runtime_detail_move_empty_models_section_is_noop() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    // No models — both directions should leave model_index alone (and not panic).
    app.settings_move_up();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        0
    );
    app.settings_move_down();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        0
    );
}

#[test]
fn runtime_detail_move_empty_env_section_is_noop() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a"]);
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    app.state.settings_runtime_detail.as_mut().unwrap().focus =
        crate::state::RuntimeDetailFocus::Environment;
    // No env vars — both directions should leave env_index alone (and not panic).
    app.settings_move_up();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .env_index,
        0
    );
    app.settings_move_down();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .env_index,
        0
    );
}

#[test]
fn runtime_detail_move_wraps_models_top_to_bottom() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b", "c"]);
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    // model_index defaults to 0; pressing up should wrap to last index.
    app.settings_move_up();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        2
    );
}

#[test]
fn runtime_detail_move_wraps_models_bottom_to_top() {
    let mut app = make_app_with_runtime("qwen-local", vec!["a", "b", "c"]);
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    app.state
        .settings_runtime_detail
        .as_mut()
        .unwrap()
        .model_index = 2;
    // Pressing down at the last row should wrap to 0.
    app.settings_move_down();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .model_index,
        0
    );
}

#[test]
fn runtime_detail_move_wraps_env_top_to_bottom() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    let rt = app.config.runtimes.get_mut("qwen-local").unwrap();
    rt.env.insert("AAA".into(), "1".into());
    rt.env.insert("BBB".into(), "2".into());
    rt.env.insert("CCC".into(), "3".into());
    app.refresh_settings_display();
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    app.state.settings_runtime_detail.as_mut().unwrap().focus =
        crate::state::RuntimeDetailFocus::Environment;
    // env_index defaults to 0; pressing up should wrap to last env index.
    app.settings_move_up();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .env_index,
        2
    );
}

#[test]
fn runtime_detail_move_wraps_env_bottom_to_top() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    let rt = app.config.runtimes.get_mut("qwen-local").unwrap();
    rt.env.insert("AAA".into(), "1".into());
    rt.env.insert("BBB".into(), "2".into());
    rt.env.insert("CCC".into(), "3".into());
    app.refresh_settings_display();
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    let detail = app.state.settings_runtime_detail.as_mut().unwrap();
    detail.focus = crate::state::RuntimeDetailFocus::Environment;
    detail.env_index = 2;
    app.settings_move_down();
    assert_eq!(
        app.state
            .settings_runtime_detail
            .as_ref()
            .unwrap()
            .env_index,
        0
    );
}

#[test]
fn runtime_detail_back_returns_to_list_not_dashboard() {
    let mut app = make_app_with_runtime("qwen-local", vec![]);
    app.update(Action::OpenSettings);
    app.state.settings_category = crate::state::SettingsCategory::Runtimes;
    app.state.settings_focus = crate::state::SettingsFocus::SettingsList;
    app.enter_runtime_detail("qwen-local");
    app.update(Action::Back);
    assert!(app.state.settings_runtime_detail.is_none());
    assert_eq!(app.state.view, View::Settings);
    // Second Esc exits Settings entirely.
    app.update(Action::Back);
    assert_ne!(app.state.view, View::Settings);
}

#[test]
fn is_secret_env_key_classifies_common_secret_names() {
    use crate::state::is_secret_env_key;
    assert!(is_secret_env_key("ANTHROPIC_AUTH_TOKEN"));
    assert!(is_secret_env_key("OPENAI_API_KEY"));
    assert!(is_secret_env_key("FOO_SECRET"));
    assert!(is_secret_env_key("MY_PASSWORD"));
    assert!(!is_secret_env_key("ANTHROPIC_BASE_URL"));
    assert!(!is_secret_env_key("PATH"));
}

#[test]
fn stop_agent_refuses_idle_interactive_run() {
    let mut app = make_app();
    app.state.selected_worktree_id = Some("wt1".into());
    app.state.data.latest_agent_runs.insert(
        "wt1".into(),
        conductor_core::agent::AgentRun {
            id: "run1".into(),
            worktree_id: Some("wt1".into()),
            repo_id: None,
            session_id: None,
            prompt: String::new(),
            status: conductor_core::agent::AgentRunStatus::Idle,
            result_text: Some("done".into()),
            cost_usd: None,
            num_turns: None,
            duration_ms: None,
            started_at: "2024-01-01T00:00:00Z".into(),
            ended_at: None,
            log_file: None,
            model: None,
            plan: None,
            parent_run_id: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            bot_name: None,
            subprocess_pid: Some(1),
            runtime: "interactive".to_string(),
            idle_since: Some("2024-01-01T00:05:00Z".into()),
            subprocess_started_at: None,
            usage_estimated: false,
        },
    );
    app.handle_stop_agent();
    assert!(
        matches!(app.state.modal, Modal::None),
        "no stop progress modal for idle runs"
    );
    assert!(app
        .state
        .status_message
        .as_deref()
        .is_some_and(|m| m.contains("can't be stopped")));
}

fn make_interactive_run(
    status: conductor_core::agent::AgentRunStatus,
    runtime: &str,
) -> conductor_core::agent::AgentRun {
    conductor_core::agent::AgentRun {
        id: "run1".into(),
        worktree_id: Some("wt1".into()),
        repo_id: None,
        session_id: None,
        prompt: String::new(),
        status,
        result_text: None,
        cost_usd: None,
        num_turns: None,
        duration_ms: None,
        started_at: "2024-01-01T00:00:00Z".into(),
        ended_at: None,
        log_file: None,
        model: None,
        plan: None,
        parent_run_id: None,
        input_tokens: None,
        output_tokens: None,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        bot_name: None,
        subprocess_pid: Some(1),
        runtime: runtime.to_string(),
        idle_since: None,
        subprocess_started_at: None,
        usage_estimated: false,
    }
}

#[test]
fn set_takeover_links_maps_both_directions() {
    use conductor_core::session::takeover::TakeoverLink;
    let mut app = make_app();

    app.state.data.set_takeover_links(vec![TakeoverLink {
        interactive_run_id: "i1".into(),
        headless_run_id: "run1".into(),
        interactive_status: "idle".into(),
        step_name: None,
    }]);
    assert_eq!(
        app.state.data.taken_over_by["run1"].interactive_run_id,
        "i1"
    );
    assert_eq!(app.state.data.taken_over_from["i1"].headless_run_id, "run1");
}

#[test]
fn stop_agent_refuses_running_and_waiting_interactive_run() {
    use conductor_core::agent::AgentRunStatus;
    for status in [AgentRunStatus::Running, AgentRunStatus::WaitingForFeedback] {
        let mut app = make_app();
        app.state.selected_worktree_id = Some("wt1".into());
        app.state
            .data
            .latest_agent_runs
            .insert("wt1".into(), make_interactive_run(status, "interactive"));
        app.handle_stop_agent();
        assert!(
            matches!(app.state.modal, Modal::None),
            "no stop progress modal for interactive {status}"
        );
        assert!(app
            .state
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("interactive Claude Code session")));
    }
}

// --- Take over (#3163): status-message branches, none of which spawn tmux ---

fn app_with_latest_run(status: conductor_core::agent::AgentRunStatus, runtime: &str) -> App {
    let mut app = make_app();
    app.state.selected_worktree_id = Some("wt1".into());
    app.state
        .data
        .latest_agent_runs
        .insert("wt1".into(), make_interactive_run(status, runtime));
    app
}

#[test]
fn take_over_without_selected_worktree_asks_to_select_one() {
    let mut app = make_app();
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Select a worktree first")
    );
    assert!(matches!(app.state.modal, Modal::None));
}

#[test]
fn take_over_with_no_run_reports_nothing_to_take_over() {
    let mut app = make_app();
    app.state.selected_worktree_id = Some("wt1".into());
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("No agent run to take over")
    );
}

#[test]
fn take_over_of_interactive_latest_run_points_at_open_session() {
    use conductor_core::agent::AgentRunStatus;
    let mut app = app_with_latest_run(AgentRunStatus::Idle, "interactive");
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Latest run is an interactive session — press C")
    );
}

#[test]
fn take_over_of_active_run_is_refused_before_launching() {
    use conductor_core::agent::AgentRunStatus;
    let mut app = app_with_latest_run(AgentRunStatus::Running, "claude");
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("Run is still active; stop it first (x) and try again")
    );
    assert!(matches!(app.state.modal, Modal::None));
}

#[test]
fn take_over_of_finished_run_without_background_sender_errors() {
    use conductor_core::agent::AgentRunStatus;
    let mut app = app_with_latest_run(AgentRunStatus::Completed, "claude");
    app.bg_tx = None;
    app.handle_take_over_run();
    assert!(matches!(app.state.modal, Modal::Error { .. }));
}

#[test]
fn take_over_in_workflow_view_needs_a_step_with_a_child_run() {
    use conductor_core::workflow::WorkflowRunStep;
    let mut app = make_app();
    app.state.view = View::WorkflowRunDetail;
    // No steps at all.
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("The selected step has no agent run")
    );
    // A step that never started an agent run.
    app.state.status_message = None;
    let step = crate::state::tests::make_wf_step("step-1", "run-1", "review", 0);
    app.state.data.workflow_steps = vec![WorkflowRunStep {
        child_run_id: None,
        ..step
    }];
    app.handle_take_over_run();
    assert_eq!(
        app.state.status_message.as_deref(),
        Some("The selected step has no agent run")
    );
}

#[test]
fn take_over_complete_error_opens_error_modal() {
    let mut app = make_app();
    app.state.modal = Modal::Progress {
        message: "Taking over session…".into(),
    };
    app.handle_take_over_complete(Err("boom".into()));
    match &app.state.modal {
        Modal::Error { message } => assert_eq!(message, "Take over failed: boom"),
        _ => panic!("expected an error modal"),
    }
}

#[test]
fn take_over_complete_success_clears_modal_and_reports_summary() {
    use conductor_core::session::takeover::TakeOverOutcome;
    let mut app = make_app();
    app.state.modal = Modal::Progress {
        message: "Taking over session…".into(),
    };
    // `LiveNoPane` has no attach command, so nothing is copied to the clipboard.
    let outcome = TakeOverOutcome::LiveNoPane {
        interactive_run_id: "i1".into(),
    };
    let summary = outcome.summary();
    app.handle_take_over_complete(Ok(outcome));
    assert!(matches!(app.state.modal, Modal::None));
    assert_eq!(app.state.status_message.as_deref(), Some(summary.as_str()));
}

// ── workflow poll requests ────────────────────────────────────────────

/// Install a workflow poll channel and mark the current scope as already sent.
fn install_poll_channel(
    app: &mut App,
) -> std::sync::mpsc::Receiver<crate::background::PollRequest> {
    let (tx, rx) = std::sync::mpsc::channel();
    app.workflow_poll_tx = Some(tx);
    app.last_poll_scope = Some(app.workflow_poll_scope());
    rx
}

#[test]
fn tick_sends_no_workflow_poll() {
    let mut app = make_app();
    let rx = install_poll_channel(&mut app);
    for _ in 0..50 {
        app.update(Action::Tick);
    }
    assert_eq!(rx.try_iter().count(), 0);
}

#[test]
fn first_action_sends_an_immediate_poll() {
    let mut app = make_app();
    let (tx, rx) = std::sync::mpsc::channel();
    app.workflow_poll_tx = Some(tx);
    app.update(Action::None);
    let reqs: Vec<_> = rx.try_iter().collect();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].immediate);
}

#[test]
fn workflow_column_toggle_sends_one_immediate_poll() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.workflow_column_visible = true;
    let rx = install_poll_channel(&mut app);

    app.update(Action::ToggleWorkflowColumn);
    let reqs: Vec<_> = rx.try_iter().collect();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].immediate);
    assert!(!reqs[0].scope.runs_list_visible);

    // Toggling it back shows the runs list again and polls again.
    app.update(Action::ToggleWorkflowColumn);
    let reqs: Vec<_> = rx.try_iter().collect();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].scope.runs_list_visible);
}

#[test]
fn view_change_sends_one_immediate_poll() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.workflow_column_visible = true;
    let rx = install_poll_channel(&mut app);

    app.update(Action::OpenSettings);
    assert_eq!(app.state.view, View::Settings);
    let reqs: Vec<_> = rx.try_iter().collect();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].immediate);
    assert!(!reqs[0].scope.runs_list_visible);
}

#[test]
fn action_that_changes_no_scope_sends_no_poll() {
    let mut app = make_app();
    let rx = install_poll_channel(&mut app);
    app.update(Action::None);
    app.update(Action::FocusContentColumn);
    assert_eq!(rx.try_iter().count(), 0);
}

#[test]
fn refresh_sends_no_poll() {
    let mut app = make_app();
    let rx = install_poll_channel(&mut app);
    app.update(Action::WorkflowDataRefreshed(Box::new(
        crate::action::WorkflowDataPayload {
            workflow_runs: vec![],
            workflow_steps: vec![],
            workflow_step_attempts: std::collections::HashMap::new(),
            step_agent_events: vec![],
            step_agent_run: None,
            all_run_steps: None,
            fan_out_items: std::collections::HashMap::new(),
            workflow_stuck_signs: vec![],
        },
    )));
    assert_eq!(rx.try_iter().count(), 0);
}

#[test]
fn dashboard_with_workflow_column_hidden_hides_runs_list() {
    let mut app = make_app();
    app.state.view = View::Dashboard;
    app.state.workflow_column_visible = false;
    assert!(!app.workflow_poll_scope().runs_list_visible);

    app.state.workflow_column_visible = true;
    assert!(app.workflow_poll_scope().runs_list_visible);

    app.state.workflow_column_visible = false;
    app.state.view = View::WorkflowRunDetail;
    assert!(app.workflow_poll_scope().runs_list_visible);
}

#[test]
fn refresh_without_run_steps_keeps_cache() {
    let mut app = make_app();
    app.state
        .data
        .workflow_run_steps
        .insert("run-1".into(), vec![]);
    app.update(Action::WorkflowDataRefreshed(Box::new(
        crate::action::WorkflowDataPayload {
            workflow_runs: vec![],
            workflow_steps: vec![],
            workflow_step_attempts: std::collections::HashMap::new(),
            step_agent_events: vec![],
            step_agent_run: None,
            all_run_steps: None,
            fan_out_items: std::collections::HashMap::new(),
            workflow_stuck_signs: vec![],
        },
    )));
    assert!(app.state.data.workflow_run_steps.contains_key("run-1"));
}

// ── redraws on ticks and resizes (#4319) ──────────────────────────────

/// Make the last redraw look `secs` seconds old.
fn backdate_last_redraw(app: &mut App, secs: u64) {
    app.last_redraw_at = std::time::Instant::now() - std::time::Duration::from_secs(secs);
}

#[test]
fn tick_with_nothing_time_dependent_asks_for_no_redraw() {
    let mut app = make_app();
    assert!(!app.update(Action::Tick));
    backdate_last_redraw(&mut app, 120);
    assert!(!app.update(Action::Tick));
}

#[test]
fn tick_redraws_a_running_agents_elapsed_time_once_per_interval() {
    let mut app = app_with_latest_run(conductor_core::agent::AgentRunStatus::Running, "claude");
    app.state.view = View::WorktreeDetail;
    backdate_last_redraw(&mut app, 1);
    assert!(app.update(Action::Tick));
    // That redraw restarted the interval.
    assert!(!app.update(Action::Tick));
}

#[test]
fn any_redraw_restarts_the_clock_interval() {
    let mut app = app_with_latest_run(conductor_core::agent::AgentRunStatus::Running, "claude");
    app.state.view = View::WorktreeDetail;
    backdate_last_redraw(&mut app, 1);
    assert!(app.update(Action::Resize));
    assert!(!app.update(Action::Tick));
}

#[test]
fn tick_redraws_for_a_status_message_only_when_it_expires() {
    let mut app = make_app();
    app.state.status_message = Some("hello".into());
    app.state.status_message_at = Some(std::time::Instant::now());
    backdate_last_redraw(&mut app, 120);
    assert!(!app.update(Action::Tick));
    assert_eq!(app.state.status_message.as_deref(), Some("hello"));

    app.state.status_message_at =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
    assert!(app.update(Action::Tick));
    assert!(app.state.status_message.is_none());
    assert!(!app.update(Action::Tick));
}

#[test]
fn tick_does_not_redraw_a_static_progress_modal() {
    let mut app = make_app();
    app.state.modal = Modal::Progress {
        message: "Pushing branch…".into(),
    };
    backdate_last_redraw(&mut app, 120);
    assert!(!app.update(Action::Tick));
}

#[test]
fn resize_asks_for_a_redraw() {
    let mut app = make_app();
    assert!(app.update(Action::Resize));
}

// What `clock_redraw_interval` finds on each screen.

fn needs_you_row() -> crate::state::NeedsYouRow {
    crate::state::NeedsYouRow {
        label: "gate",
        subject: "repo#1".into(),
        asks: "approve".into(),
        claim_note: None,
        since: "2026-01-01T00:00:00Z".into(),
        target: crate::state::NeedsYouTarget::Failed("not looked up".into()),
    }
}

#[test]
fn clock_redraw_interval_is_none_for_a_default_state() {
    assert_eq!(make_app().state.clock_redraw_interval(), None);
}

#[test]
fn clock_redraw_interval_is_seconds_only_for_a_running_agent_on_worktree_detail() {
    use conductor_core::agent::AgentRunStatus;
    let mut app = app_with_latest_run(AgentRunStatus::Running, "claude");
    app.state.view = View::WorktreeDetail;
    // The shorter interval wins over the Needs you rows beside it.
    app.state.needs_you.rows.push(needs_you_row());
    assert_eq!(
        app.state.clock_redraw_interval(),
        Some(crate::state::SECONDS_TEXT_REDRAW)
    );

    app.state.needs_you.rows.clear();
    app.state.view = View::Dashboard;
    assert_eq!(app.state.clock_redraw_interval(), None);

    for status in [AgentRunStatus::Completed, AgentRunStatus::Idle] {
        let mut app = app_with_latest_run(status, "claude");
        app.state.view = View::WorktreeDetail;
        assert_eq!(app.state.clock_redraw_interval(), None, "{status}");
    }
}

#[test]
fn clock_redraw_interval_is_minutes_for_visible_needs_you_rows() {
    let mut app = make_app();
    app.state.needs_you.rows.push(needs_you_row());
    for view in [View::Dashboard, View::RepoDetail, View::WorktreeDetail] {
        app.state.view = view;
        assert_eq!(
            app.state.clock_redraw_interval(),
            Some(crate::state::MINUTES_TEXT_REDRAW)
        );
    }

    app.state.view = View::Settings;
    assert_eq!(app.state.clock_redraw_interval(), None);

    app.state.view = View::Dashboard;
    app.state.workflow_column_visible = false;
    assert_eq!(app.state.clock_redraw_interval(), None);
}

#[test]
fn clock_redraw_interval_is_minutes_for_a_usage_limit_on_run_detail() {
    use conductor_core::workflow::{UsageLimitState, WorkflowRunStatus};
    let mut run = super::make_test_run("run-1");
    run.run.status = WorkflowRunStatus::Failed;
    run.run.error = Some("You've hit your 5-hour limit".into());
    let mut app = make_app();
    app.state.view = View::WorkflowRunDetail;
    app.state.selected_workflow_run_id = Some("run-1".into());
    app.state.data.workflow_runs = vec![run];
    assert_eq!(app.state.clock_redraw_interval(), None);

    app.state.data.workflow_runs[0].usage_limit = Some(UsageLimitState {
        resume_after: "2026-01-01T05:00:00Z".into(),
        waiter_pid: None,
        auto_resumes: 0,
    });
    assert_eq!(
        app.state.clock_redraw_interval(),
        Some(crate::state::MINUTES_TEXT_REDRAW)
    );

    app.state.view = View::Dashboard;
    assert_eq!(app.state.clock_redraw_interval(), None);
}
