use conductor_core::{
    issue_source::IssueSource,
    repo::Repo,
    tickets::Ticket,
    worktree::{Worktree, WorktreeStatus},
};
use conductor_tui::state::{
    AppState, BranchPickerItem, FormAction, FormField, FormFieldType, InputAction, Modal,
    RepoDetailFocus, TreePosition, View, WorktreeDetailFocus,
};
use conductor_tui::ui;
use conductor_tui::ui::graph::{
    EdgeType, GraphData, GraphEdge, GraphNavState, GraphNodeType, TicketGraphNode,
};
use ratatui::{backend::TestBackend, Terminal};

// ─── Fixture helpers ────────────────────────────────────────────────────────

fn make_state() -> AppState {
    AppState::new()
}

fn make_repos() -> Vec<Repo> {
    vec![
        Repo {
            id: "01REPO0000000000000000000A".into(),
            slug: "my-app".into(),
            local_path: "/home/user/my-app".into(),
            remote_url: "https://github.com/user/my-app".into(),
            default_branch: "main".into(),
            workspace_dir: "/home/user/.conductor/workspaces/my-app".into(),
            created_at: "2024-01-01T00:00:00Z".into(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        },
        Repo {
            id: "01REPO0000000000000000000B".into(),
            slug: "backend-api".into(),
            local_path: "/home/user/backend-api".into(),
            remote_url: "https://github.com/user/backend-api".into(),
            default_branch: "main".into(),
            workspace_dir: "/home/user/.conductor/workspaces/backend-api".into(),
            created_at: "2024-01-02T00:00:00Z".into(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        },
    ]
}

fn make_worktrees(repos: &[Repo]) -> Vec<Worktree> {
    vec![
        Worktree {
            id: "01WT00000000000000000000A1".into(),
            repo_id: repos[0].id.clone(),
            slug: "feat-123-add-login".into(),
            branch: "feat/123-add-login".into(),
            path: "/home/user/my-app/.worktrees/feat-123-add-login".into(),
            ticket_id: None,
            status: WorktreeStatus::Active,
            created_at: "2024-01-10T00:00:00Z".into(),
            completed_at: None,
            model: None,
            base_branch: None,
        },
        Worktree {
            id: "01WT00000000000000000000A2".into(),
            repo_id: repos[0].id.clone(),
            slug: "fix-456-null-ptr".into(),
            branch: "fix/456-null-ptr".into(),
            path: "/home/user/my-app/.worktrees/fix-456-null-ptr".into(),
            ticket_id: None,
            status: WorktreeStatus::Active,
            created_at: "2024-01-11T00:00:00Z".into(),
            completed_at: None,
            model: None,
            base_branch: None,
        },
        Worktree {
            id: "01WT00000000000000000000B1".into(),
            repo_id: repos[1].id.clone(),
            slug: "feat-789-auth".into(),
            branch: "feat/789-auth".into(),
            path: "/home/user/backend-api/.worktrees/feat-789-auth".into(),
            ticket_id: None,
            status: WorktreeStatus::Merged,
            created_at: "2024-01-05T00:00:00Z".into(),
            completed_at: Some("2024-01-12T00:00:00Z".into()),
            model: None,
            base_branch: None,
        },
    ]
}

fn make_tickets(repos: &[Repo]) -> Vec<Ticket> {
    vec![
        Ticket {
            id: "01TKT0000000000000000000A1".into(),
            repo_id: repos[0].id.clone(),
            source_type: "github".into(),
            source_id: "123".into(),
            title: "Add login flow".into(),
            body: "Implement OAuth login using GitHub provider.".into(),
            state: "open".into(),
            labels: "".into(),
            assignee: Some("devinrosen".into()),
            priority: None,
            url: "https://github.com/user/my-app/issues/123".into(),
            synced_at: "2024-01-10T00:00:00Z".into(),
            raw_json: "{}".into(),
            workflow: None,
            agent_map: None,
        },
        Ticket {
            id: "01TKT0000000000000000000B1".into(),
            repo_id: repos[1].id.clone(),
            source_type: "github".into(),
            source_id: "456".into(),
            title: "Fix null pointer in auth middleware".into(),
            body: "Crash occurs when token is missing from request headers.".into(),
            state: "open".into(),
            labels: "bug".into(),
            assignee: None,
            priority: None,
            url: "https://github.com/user/backend-api/issues/456".into(),
            synced_at: "2024-01-10T00:00:00Z".into(),
            raw_json: "{}".into(),
            workflow: None,
            agent_map: None,
        },
    ]
}

fn render_to_string(state: &AppState) -> String {
    render_sized(state, 120, 40)
}

fn render_sized(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("failed to create terminal");
    terminal
        .draw(|frame| ui::render(frame, state))
        .expect("failed to draw");
    let backend = terminal.backend();
    format!("{}", backend)
}

// ─── Modal snapshot tests ────────────────────────────────────────────────────

#[test]
fn snap_modal_error() {
    let mut state = make_state();
    state.modal = Modal::Error {
        message: "Something went wrong: connection refused".into(),
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_progress() {
    let mut state = make_state();
    state.modal = Modal::Progress {
        message: "Pushing branch…".into(),
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_confirm() {
    use conductor_tui::state::ConfirmAction;
    let mut state = make_state();
    state.modal = Modal::Confirm {
        title: "Delete worktree".into(),
        message: "Are you sure you want to delete feat-123-add-login?".into(),
        on_confirm: ConfirmAction::DeleteWorktree(conductor_tui::state::WorktreeDeleteTarget {
            repo_slug: "my-app".into(),
            wt_slug: "feat-123-add-login".into(),
            wt_id: "w1".into(),
            repo_id: "r1".into(),
        }),
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_help() {
    let mut state = make_state();
    state.modal = Modal::Help;
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_input() {
    use conductor_tui::state::InputAction;
    let mut state = make_state();
    state.modal = Modal::Input {
        title: "New worktree".into(),
        prompt: "Branch name:".into(),
        value: "feat/my-feature".into(),
        on_submit: InputAction::CreateWorktree {
            repo_slug: "my-app".into(),
            ticket_id: None,
        },
    };
    insta::assert_snapshot!(render_to_string(&state));
}

// ─── View snapshot tests ─────────────────────────────────────────────────────

#[test]
fn snap_dashboard_empty() {
    let state = make_state();
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_dashboard_populated() {
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let tickets = make_tickets(&repos);
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.tickets = tickets;
    state.data.rebuild_maps();
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_repo_detail() {
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let tickets = make_tickets(&repos);
    let repo_id = repos[0].id.clone();
    state.selected_repo_id = Some(repo_id.clone());
    state.detail_tickets = tickets.clone();
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.tickets = tickets;
    state.data.rebuild_maps();
    state.rebuild_detail_worktree_tree(&repo_id);
    state.view = View::RepoDetail;
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_repo_detail_tickets_focus() {
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let tickets = make_tickets(&repos);
    let repo_id = repos[0].id.clone();
    state.selected_repo_id = Some(repo_id.clone());
    state.detail_tickets = tickets.clone();
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.tickets = tickets;
    state.data.rebuild_maps();
    state.rebuild_detail_worktree_tree(&repo_id);
    state.rebuild_filtered_tickets();
    state.repo_detail_focus = RepoDetailFocus::Tickets;
    state.view = View::RepoDetail;
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_worktree_detail_info_focus() {
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let wt = worktrees[0].clone();
    state.selected_repo_id = Some(repos[0].id.clone());
    state.selected_worktree_id = Some(wt.id.clone());
    state.detail_worktrees = vec![wt];
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.rebuild_maps();
    state.worktree_detail_focus = WorktreeDetailFocus::InfoPanel;
    state.view = View::WorktreeDetail;
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_worktree_detail_log_focus() {
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let wt = worktrees[0].clone();
    state.selected_repo_id = Some(repos[0].id.clone());
    state.selected_worktree_id = Some(wt.id.clone());
    state.detail_worktrees = vec![wt];
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.rebuild_maps();
    state.worktree_detail_focus = WorktreeDetailFocus::LogPanel;
    state.view = View::WorktreeDetail;
    insta::assert_snapshot!(render_to_string(&state));
}

/// Runs made before 0.30.0 have a plan, newer ones don't (#3810).
#[test]
fn worktree_detail_shows_a_plan_only_when_the_run_has_one() {
    use conductor_core::agent::{AgentManager, StepStatus};
    use conductor_core::test_helpers::{insert_test_plan_step, setup_db};

    let conn = setup_db();
    let mgr = AgentManager::new(&conn);
    let mut state = make_state();
    let repos = make_repos();
    let worktrees = make_worktrees(&repos);
    let wt = worktrees[0].clone();
    state.selected_repo_id = Some(repos[0].id.clone());
    state.selected_worktree_id = Some(wt.id.clone());
    state.detail_worktrees = vec![wt.clone()];
    state.data.repos = repos;
    state.data.worktrees = worktrees;
    state.data.rebuild_maps();
    state.worktree_detail_focus = WorktreeDetailFocus::InfoPanel;
    state.view = View::WorktreeDetail;

    let run = mgr.create_run(Some("w1"), "Fix the bug", None).unwrap();
    let without_plan = mgr.get_run(&run.id).unwrap().unwrap();
    state
        .data
        .latest_agent_runs
        .insert(wt.id.clone(), without_plan);
    let screen = render_to_string(&state);
    assert!(!screen.contains("Plan:"), "{screen}");

    insert_test_plan_step(&conn, &run.id, 0, "Read the code", StepStatus::Pending);
    let with_plan = mgr.get_run(&run.id).unwrap().unwrap();
    state.data.latest_agent_runs.insert(wt.id, with_plan);
    let screen = render_to_string(&state);
    assert!(screen.contains("Plan:"), "{screen}");
    assert!(screen.contains("[ ] Read the code"), "{screen}");
}

// ─── Task 8: Workflow view snapshot tests ─────────────────────────────────

#[test]
fn snap_workflow_run_detail_with_steps() {
    use conductor_core::workflow::{
        ConductorWorkflowRun, WorkflowRun, WorkflowRunStatus, WorkflowRunStep,
    };
    let mut state = make_state();
    let repos = make_repos();
    state.data.repos = repos;
    state.data.rebuild_maps();

    let run = ConductorWorkflowRun {
        run: WorkflowRun {
            id: "01RUN0000000000000000000001".into(),
            workflow_name: "deploy".into(),
            parent_run_id: String::new(),
            status: WorkflowRunStatus::Running,
            dry_run: false,
            trigger: "manual".into(),
            started_at: "2024-01-15T10:00:00Z".into(),
            ended_at: None,
            result_summary: None,
            error: None,
            definition_snapshot: None,
            inputs: std::collections::HashMap::new(),
            parent_workflow_run_id: None,
            iteration: 0,
            waiting_on: None,
            workflow_title: None,
            total_duration_ms: None,
            extensions: Default::default(),
            dismissed: false,
            pause: None,
            owner_token: None,
            lease_until: None,
            generation: 0,
        },
        worktree_id: Some("01WT00000000000000000000A1".into()),
        ticket_id: None,
        repo_id: None,
        target_label: None,
        default_bot_name: None,
        usage_limit: None,
        stop_reason: None,
        refused: None,
        figures: Default::default(),
        releases_milestone: None,
        pull_request: None,
        replaced_by: None,
        waits_so_far: Default::default(),
    };

    let steps = vec![
        WorkflowRunStep {
            id: "step1".into(),
            workflow_run_id: "01RUN0000000000000000000001".into(),
            step_name: "build".into(),
            role: "agent".into(),
            can_commit: false,
            condition_expr: None,
            status: conductor_core::workflow::WorkflowStepStatus::Completed,
            started_at: Some("2024-01-15T10:00:00Z".into()),
            ended_at: Some("2024-01-15T10:05:00Z".into()),
            result_text: Some("Build succeeded".into()),
            child_run_id: None,
            position: 0,
            iteration: 0,
            condition_met: None,
            parallel_group_id: None,
            context_out: None,
            markers_out: None,
            retry_count: 0,
            gate_type: None,
            gate_prompt: None,
            gate_timeout: None,
            gate_approved_by: None,
            gate_approved_at: None,
            gate_feedback: None,
            structured_output: None,
            output_file: None,
            gate_options: None,
            gate_selections: None,
            fan_out_total: None,
            fan_out_completed: 0,
            fan_out_failed: 0,
            fan_out_skipped: 0,
            step_error: None,
            ..Default::default()
        },
        WorkflowRunStep {
            id: "step2".into(),
            workflow_run_id: "01RUN0000000000000000000001".into(),
            step_name: "test".into(),
            role: "agent".into(),
            can_commit: false,
            condition_expr: None,
            status: conductor_core::workflow::WorkflowStepStatus::Running,
            started_at: Some("2024-01-15T10:05:00Z".into()),
            ended_at: None,
            result_text: None,
            child_run_id: None,
            position: 1,
            iteration: 0,
            condition_met: None,
            parallel_group_id: None,
            context_out: None,
            markers_out: None,
            retry_count: 0,
            gate_type: None,
            gate_prompt: None,
            gate_timeout: None,
            gate_approved_by: None,
            gate_approved_at: None,
            gate_feedback: None,
            structured_output: None,
            output_file: None,
            gate_options: None,
            gate_selections: None,
            fan_out_total: None,
            fan_out_completed: 0,
            fan_out_failed: 0,
            fan_out_skipped: 0,
            step_error: None,
            ..Default::default()
        },
    ];

    state.selected_workflow_run_id = Some(run.id.clone());
    state.data.workflow_runs = vec![run];
    state.data.workflow_steps = steps;
    state.view = View::WorkflowRunDetail;
    state.workflow_step_index = 0;
    insta::assert_snapshot!(render_to_string(&state));
}

/// A running script step shows the progress it reported, and one that reported none shows as
/// before (#4123). No snapshot, since the age of the last output moves.
#[test]
fn a_running_script_shows_its_progress_in_the_step_list() {
    use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};
    use conductor_core::workflow::{get_workflow_run, get_workflow_steps, StepProgress};

    let conn = setup_db();
    insert_test_wf_run(&conn, "run1", "deploy", "running", None);
    let started = "2024-01-15T10:00:00Z";
    insert_test_wf_step(
        &conn, "s1", "run1", "verify", "script", "running", 0, started, None, None,
    );
    let mut state = make_state();
    state.selected_workflow_run_id = Some("run1".into());
    state.data.workflow_runs = vec![get_workflow_run(&conn, "run1").unwrap().unwrap()];
    state.data.workflow_steps = get_workflow_steps(&conn, "run1").unwrap();
    state.view = View::WorkflowRunDetail;

    let screen = render_sized(&state, 240, 40);
    assert!(screen.contains("verify"), "{screen}");
    assert!(!screen.contains("last output"), "{screen}");

    let step = &mut state.data.workflow_steps[0];
    step.last_output_at = Some(started.into());
    step.progress = Some(StepProgress {
        doing: "UI tests".into(),
        done: Some(43),
        total: Some(74),
    });
    let screen = render_sized(&state, 240, 40);
    let shown = "UI tests · 43 of 74 (last output ";
    assert!(screen.contains(shown), "{screen}");

    // A long text is cut, so that the time still shows.
    state.data.workflow_steps[0].progress = Some(StepProgress {
        doing: "x".repeat(200),
        ..Default::default()
    });
    let screen = render_sized(&state, 240, 40);
    let shown = format!(" {}… (last output ", "x".repeat(59));
    assert!(screen.contains(&shown), "{screen}");
}

#[test]
fn snap_workflow_run_detail_ticket_targeted() {
    use conductor_core::workflow::{ConductorWorkflowRun, WorkflowRun, WorkflowRunStatus};
    let mut state = make_state();
    let repos = make_repos();
    state.data.repos = repos;

    let ticket = conductor_core::tickets::Ticket {
        id: "01TK00000000000000000000T1".into(),
        repo_id: "01REPO0000000000000000000A".into(),
        source_type: "github".into(),
        source_id: "2936".into(),
        title: "Some ticket title".into(),
        body: String::new(),
        state: "open".into(),
        labels: "[]".into(),
        assignee: None,
        priority: None,
        url: "https://github.com/user/my-app/issues/2936".into(),
        synced_at: "2024-01-15T10:00:00Z".into(),
        raw_json: String::new(),
        workflow: None,
        agent_map: None,
    };
    state
        .data
        .ticket_map
        .insert("01TK00000000000000000000T1".into(), ticket);

    let run = ConductorWorkflowRun {
        run: WorkflowRun {
            id: "01RUN0000000000000000000002".into(),
            workflow_name: "qualify-ticket-comment".into(),
            parent_run_id: String::new(),
            status: WorkflowRunStatus::Running,
            dry_run: false,
            trigger: "manual".into(),
            started_at: "2024-01-15T10:00:00Z".into(),
            ended_at: None,
            result_summary: None,
            error: None,
            definition_snapshot: None,
            inputs: std::collections::HashMap::new(),
            parent_workflow_run_id: None,
            iteration: 0,
            waiting_on: None,
            workflow_title: None,
            total_duration_ms: None,
            extensions: Default::default(),
            dismissed: false,
            pause: None,
            owner_token: None,
            lease_until: None,
            generation: 0,
        },
        worktree_id: None,
        ticket_id: Some("01TK00000000000000000000T1".into()),
        repo_id: None,
        target_label: None,
        default_bot_name: None,
        usage_limit: None,
        stop_reason: None,
        refused: None,
        figures: Default::default(),
        releases_milestone: None,
        pull_request: None,
        replaced_by: None,
        waits_so_far: Default::default(),
    };

    state.selected_workflow_run_id = Some(run.id.clone());
    state.data.workflow_runs = vec![run];
    state.data.workflow_steps = vec![];
    state.view = View::WorkflowRunDetail;
    state.workflow_step_index = 0;
    insta::assert_snapshot!(render_to_string(&state));
}

// ─── Task 9: Remaining modal snapshot tests ───────────────────────────────

#[test]
fn snap_modal_form() {
    let mut state = make_state();
    state.modal = Modal::Form {
        title: "Register Repo".into(),
        fields: vec![
            FormField {
                label: "Remote URL".into(),
                value: "https://github.com/user/my-app.git".into(),
                placeholder: "https://github.com/...".into(),
                manually_edited: true,
                required: true,
                readonly: false,
                field_type: FormFieldType::Text,
            },
            FormField {
                label: "Slug".into(),
                value: "my-app".into(),
                placeholder: String::new(),
                manually_edited: false,
                required: true,
                readonly: false,
                field_type: FormFieldType::Text,
            },
            FormField {
                label: "Local Path".into(),
                value: "/home/user/my-app".into(),
                placeholder: String::new(),
                manually_edited: false,
                required: true,
                readonly: false,
                field_type: FormFieldType::Text,
            },
        ],
        active_field: 0,
        on_submit: FormAction::RegisterRepo,
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_ticket_info() {
    let mut state = make_state();
    state.modal = Modal::TicketInfo {
        ticket: Box::new(Ticket {
            id: "t1".into(),
            repo_id: "r1".into(),
            source_type: "github".into(),
            source_id: "42".into(),
            title: "Fix authentication bug".into(),
            body: "Users are unable to log in when session expires.\n\nSteps:\n1. Log in\n2. Wait 30 min\n3. Try to navigate".into(),
            state: "open".into(),
            labels: "bug,auth".into(),
            assignee: Some("alice".into()),
            priority: Some("high".into()),
            url: "https://github.com/user/my-app/issues/42".into(),
            synced_at: "2024-01-15T00:00:00Z".into(),
            raw_json: "{}".into(),
            workflow: None,
            agent_map: None,
        }),
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_branch_picker() {
    let mut state = make_state();
    state.modal = Modal::BranchPicker {
        repo_slug: "my-app".into(),
        wt_name: "feat-login".into(),
        ticket_id: None,
        items: vec![
            BranchPickerItem {
                branch: None,
                worktree_count: 0,
                ticket_count: 0,
                base_branch: None,
                stale_days: None,
                inferred_from: None,
            },
            BranchPickerItem {
                branch: Some("feat/auth-flow".into()),
                worktree_count: 1,
                ticket_count: 1,
                base_branch: Some("main".into()),
                stale_days: None,
                inferred_from: None,
            },
            BranchPickerItem {
                branch: Some("feat/dashboard".into()),
                worktree_count: 2,
                ticket_count: 0,
                base_branch: Some("main".into()),
                stale_days: None,
                inferred_from: None,
            },
        ],
        tree_positions: vec![
            TreePosition {
                depth: 0,
                is_last_sibling: false,
                ancestors_are_last: vec![],
                is_parent: true,
            },
            TreePosition {
                depth: 1,
                is_last_sibling: false,
                ancestors_are_last: vec![false],
                is_parent: false,
            },
            TreePosition {
                depth: 1,
                is_last_sibling: true,
                ancestors_are_last: vec![true],
                is_parent: false,
            },
        ],
        selected: 0,
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_model_picker() {
    let mut state = make_state();
    state.modal = Modal::ModelPicker {
        context_label: "worktree: feat-login".into(),
        effective_default: Some("claude-sonnet-5-5".into()),
        effective_source: "global config".into(),
        selected: 1,
        runtime_sections: vec![conductor_tui::state::RuntimeSection {
            name: "claude".into(),
            models: vec!["opus".into(), "sonnet".into(), "haiku".into()],
        }],
        suggested: None,
        on_submit: InputAction::SetWorktreeModel {
            worktree_id: "w1".into(),
            repo_slug: "my-app".into(),
            slug: "feat-login".into(),
        },
        allow_default: false,
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_gate_action() {
    let mut state = make_state();
    state.modal = Modal::GateAction {
        run_id: "run1".into(),
        step_id: "step1".into(),
        gate_prompt: "Review the changes and approve if they look correct.".into(),
        feedback: String::new(),
        options: vec![],
        selected: vec![],
        focused_option: 0,
        scroll_offset: 0,
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn gate_action_hints_survive_a_long_prompt() {
    let mut state = make_state();
    state.modal = Modal::GateAction {
        run_id: "run1".into(),
        step_id: "step1".into(),
        gate_prompt: "Review the changes and approve if they look correct. ".repeat(40),
        feedback: String::new(),
        options: vec![],
        selected: vec![],
        focused_option: 0,
        scroll_offset: 0,
    };
    let screen = render_to_string(&state);
    assert!(
        screen.contains("Enter approve  Ctrl+R reject  Esc cancel"),
        "{screen}"
    );
}

fn gate_action_state(gate_prompt: &str, options: &[&str], scroll_offset: u16) -> AppState {
    let mut state = make_state();
    state.modal = Modal::GateAction {
        run_id: "run1".into(),
        step_id: "step1".into(),
        gate_prompt: gate_prompt.into(),
        feedback: "my answer".into(),
        options: options.iter().map(|o| o.to_string()).collect(),
        selected: vec![false; options.len()],
        focused_option: 0,
        scroll_offset,
    };
    state
}

#[test]
fn gate_action_keeps_the_prompts_line_breaks() {
    let prompt = "1. Use bats?\n   **Default:** no\n\n2. Port now?\n   **Default:** yes";
    let screen = render_to_string(&gate_action_state(prompt, &[], 0));
    let row = |text: &str| {
        screen
            .lines()
            .position(|l| l.contains(text))
            .unwrap_or_else(|| panic!("{text:?} is not shown:\n{screen}"))
    };
    let first = row("│1. Use bats?");
    assert_eq!(row("│   **Default:** no"), first + 1);
    assert_eq!(row("│2. Port now?"), first + 3);
    assert_eq!(row("│   **Default:** yes"), first + 4);
    assert!(!screen.contains("PgUp/PgDn"), "{screen}");
}

#[test]
fn gate_action_long_prompt_scrolls_above_the_answer() {
    let prompt: String = (0..60).map(|i| format!("prompt line {i}.\n")).collect();
    let cases: [(&[&str], &str); 2] = [(&[], "> my answer_"), (&["first", "second"], "[ ] first")];
    for (options, answer) in cases {
        let top = render_to_string(&gate_action_state(&prompt, options, 0));
        assert!(top.contains("prompt line 0."), "{top}");
        assert!(top.contains(answer), "{top}");
        assert!(top.contains("PgUp/PgDn scroll"), "{top}");

        // Past the end: the last line is shown and the text can't scroll away.
        let end = render_to_string(&gate_action_state(&prompt, options, 500));
        assert!(end.contains("prompt line 59."), "{end}");
        assert!(end.contains("prompt line 58."), "{end}");
        assert!(end.contains(answer), "{end}");
    }
}

#[test]
fn gate_action_scrolls_to_the_focused_option() {
    let options: Vec<String> = (0..30).map(|i| format!("option {i:02}")).collect();
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    let mut state = gate_action_state("Pick the findings to fix.", &options, 0);
    if let Modal::GateAction { focused_option, .. } = &mut state.modal {
        *focused_option = options.len() - 1;
    }
    let screen = render_to_string(&state);
    assert!(screen.contains("[ ] option 29"), "{screen}");
    assert!(!screen.contains("[ ] option 00"), "{screen}");
}

#[test]
fn gate_action_shows_the_end_of_a_long_note() {
    let mut state = gate_action_state("Approve?", &[], 0);
    if let Modal::GateAction { feedback, .. } = &mut state.modal {
        *feedback = format!("note-start {}note-end", "word ".repeat(80));
    }
    let screen = render_sized(&state, 120, 20);
    assert!(screen.contains("note-end_"), "{screen}");
    assert!(!screen.contains("note-start"), "{screen}");
}

#[test]
fn gate_action_checklist_hints_match_its_keys() {
    let mut state = make_state();
    state.modal = Modal::GateAction {
        run_id: "run1".into(),
        step_id: "step1".into(),
        gate_prompt: "Pick the findings to fix.".into(),
        feedback: String::new(),
        options: vec!["first".into(), "second".into()],
        selected: vec![false, true],
        focused_option: 0,
        scroll_offset: 0,
    };
    let screen = render_to_string(&state);
    assert!(screen.contains("Enter = submit"), "{screen}");
    assert!(screen.contains("n = reject"), "{screen}");
    assert!(!screen.contains("Ctrl+R"), "{screen}");
}

#[test]
fn snap_modal_issue_source_manager() {
    let mut state = make_state();
    state.modal = Modal::IssueSourceManager {
        repo_id: "r1".into(),
        repo_slug: "my-app".into(),
        remote_url: "https://github.com/user/my-app".into(),
        sources: vec![IssueSource {
            id: "src1".into(),
            repo_id: "r1".into(),
            source_type: "github".into(),
            config_json: r#"{"owner":"user","repo":"my-app"}"#.into(),
        }],
        selected: 0,
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_modal_theme_picker() {
    let mut state = make_state();
    let default_theme = conductor_tui::theme::Theme::default();
    state.modal = Modal::ThemePicker {
        themes: vec![
            ("conductor".into(), "Conductor (default)".into()),
            ("dark".into(), "Dark".into()),
            ("light".into(), "Light".into()),
        ],
        loaded_themes: vec![default_theme, default_theme, default_theme],
        selected: 0,
        original_theme: default_theme,
        original_name: "conductor".into(),
    };
    insta::assert_snapshot!(render_to_string(&state));
}

#[test]
fn snap_graph_view() {
    let mut state = make_state();

    // 4 connected nodes: A blocks B, C is parent of D
    // 2 unconnected nodes (not in the graph)
    let nodes = vec![
        GraphNodeType::Ticket(TicketGraphNode {
            id: "01TKT00000000000000000001A".into(),
            source_id: "101".into(),
            title: "Setup CI pipeline".into(),
            state: "closed".into(),
            labels: "infra".into(),
            assignee: None,
            has_worktree: false,
        }),
        GraphNodeType::Ticket(TicketGraphNode {
            id: "01TKT00000000000000000002B".into(),
            source_id: "102".into(),
            title: "Add deployment step".into(),
            state: "open".into(),
            labels: "".into(),
            assignee: None,
            has_worktree: false,
        }),
        GraphNodeType::Ticket(TicketGraphNode {
            id: "01TKT00000000000000000003C".into(),
            source_id: "103".into(),
            title: "Auth epic".into(),
            state: "open".into(),
            labels: "epic".into(),
            assignee: Some("alice".into()),
            has_worktree: false,
        }),
        GraphNodeType::Ticket(TicketGraphNode {
            id: "01TKT00000000000000000004D".into(),
            source_id: "104".into(),
            title: "OAuth login flow".into(),
            state: "open".into(),
            labels: "".into(),
            assignee: None,
            has_worktree: false,
        }),
    ];

    let edges = vec![
        GraphEdge {
            from: "01TKT00000000000000000001A".into(),
            to: "01TKT00000000000000000002B".into(),
            edge_type: EdgeType::BlockedBy,
        },
        GraphEdge {
            from: "01TKT00000000000000000003C".into(),
            to: "01TKT00000000000000000004D".into(),
            edge_type: EdgeType::ParentChild,
        },
    ];

    state.modal = Modal::GraphView {
        data: GraphData {
            nodes,
            edges,
            unconnected_count: 2,
        },
        nav: GraphNavState::default(),
        title: "Dependency Graph — my-app tickets".into(),
    };

    insta::assert_snapshot!(render_to_string(&state));
}

conductor_core::isolate_test_home!();
