use std::collections::HashMap;

use conductor_core::agent::{AgentRun, AgentRunEvent, FeedbackRequest, TicketAgentTotals};
use conductor_core::github::DiscoveredRepo;
use conductor_core::queue::AfterAnswer;
use conductor_core::repo::Repo;
use conductor_core::tickets::{Ticket, TicketDependencies, TicketLabel};
use conductor_core::workflow::{
    ConductorWorkflowRun, FanOutItemRow, LiveEstimate, StepAttempt, WorkflowDef, WorkflowRunStep,
    WorkflowStepSummary, WorkflowWarning,
};
use conductor_core::worktree::Worktree;
use crossterm::event::KeyEvent;

/// Payload for the DataRefreshed action (boxed to keep Action enum small).
#[derive(Debug)]
pub struct GithubDiscoverPayload {
    /// Owner whose repos were fetched ("" = personal account).
    pub owner: String,
    pub repos: Vec<DiscoveredRepo>,
    /// HTTPS/SSH URLs of repos already registered in Conductor
    pub registered_urls: Vec<String>,
}

/// Payload for workflow data refresh (workflow runs + steps for current context).
#[derive(Debug)]
pub struct WorkflowDataPayload {
    pub workflow_defs: Option<Vec<WorkflowDef>>, // None = defs not re-scanned, keep existing
    /// Pre-computed repo slug for each def in `workflow_defs` (parallel vec, same length).
    /// Empty in worktree-scoped mode (single repo implied).
    pub workflow_def_slugs: Option<Vec<String>>,
    pub workflow_runs: Vec<ConductorWorkflowRun>,
    pub workflow_steps: Vec<WorkflowRunStep>,
    /// "attempt x of up to y" for the selected run's steps, keyed by step id.
    pub workflow_step_attempts: HashMap<String, StepAttempt>,
    /// Agent events for the selected step's child_run_id (live activity)
    pub step_agent_events: Vec<AgentRunEvent>,
    /// Agent run metadata for the selected step's child_run_id
    pub step_agent_run: Option<AgentRun>,
    /// Structured parse warnings for any `.wf` files that failed to load
    pub workflow_parse_warnings: Vec<WorkflowWarning>,
    /// Steps for every leaf run in the current scope (run_id → ordered steps).
    pub all_run_steps: HashMap<String, Vec<WorkflowRunStep>>,
    /// Fan-out items for foreach steps (step_run_id → ordered items).
    pub fan_out_items: HashMap<String, Vec<FanOutItemRow>>,
}

/// Payload for the DataRefreshed action (boxed to keep Action enum small).
#[derive(Debug)]
pub struct DataRefreshedPayload {
    pub repos: Vec<Repo>,
    pub worktrees: Vec<Worktree>,
    pub tickets: Vec<Ticket>,
    pub ticket_labels: HashMap<String, Vec<TicketLabel>>,
    pub ticket_dependencies: HashMap<String, TicketDependencies>,
    pub latest_agent_runs: HashMap<String, AgentRun>,
    /// Takeover links between headless and interactive runs (#3163).
    pub takeover_links: Vec<conductor_core::session::takeover::TakeoverLink>,
    pub ticket_agent_totals: HashMap<String, TicketAgentTotals>,
    /// Most recent workflow run per worktree (for inline indicators in the Worktrees panel).
    pub latest_workflow_runs_by_worktree: HashMap<String, ConductorWorkflowRun>,
    /// Currently-running step summary per workflow_run_id (for inline step indicators).
    pub workflow_step_summaries: HashMap<String, WorkflowStepSummary>,
    /// Attempt of the currently-running step per root workflow_run_id, when it can repeat.
    pub workflow_current_step_attempts: HashMap<String, StepAttempt>,
    /// Active root workflow runs with no associated worktree (repo/ticket-targeted).
    pub active_non_worktree_workflow_runs: Vec<ConductorWorkflowRun>,
    /// All pending agent feedback requests (for cross-process notifications).
    pub pending_feedback_requests: Vec<FeedbackRequest>,
    /// All waiting gate steps with their workflow name and optional target label (for cross-process notifications).
    pub waiting_gate_steps: Vec<(WorkflowRunStep, String, Option<String>)>,
    /// The waiting gate steps that wait for a person, the ones `gate.waiting` announces.
    pub person_gate_steps: Vec<(WorkflowRunStep, String, Option<String>)>,
    /// Live turn count for currently running agents, keyed by worktree_id.
    /// Computed in the background poller to avoid blocking the main thread.
    pub live_turns_by_worktree: HashMap<String, i64>,
    /// repo_id -> latest repo-scoped AgentRun (populated by DB poller)
    pub latest_repo_agent_runs: HashMap<String, AgentRun>,
    /// Agent events for the currently-selected worktree (populated by background poller).
    pub worktree_agent_events: Vec<AgentRunEvent>,
    /// The worktree_id these events belong to; used as a staleness guard on the main thread.
    pub worktree_agent_events_id: Option<String>,
    /// Agent events for the currently-selected repo's repo-scoped agent (populated by background poller).
    pub repo_agent_events: Vec<AgentRunEvent>,
    /// The repo_id these events belong to; used as a staleness guard on the main thread.
    pub repo_agent_events_id: Option<String>,
    /// Estimated remaining time for active workflow runs, keyed by run_id.
    pub workflow_run_estimates: HashMap<String, LiveEstimate>,
    /// Cumulative completed token totals per worktree (worktree_id -> (input, output)).
    pub completed_token_totals_by_worktree: HashMap<String, (i64, i64)>,
    /// The Needs you list: every open person request, and the resource waits' summary.
    pub needs_you: crate::state::NeedsYouView,
}

/// Every user intent or background result flows through this enum.
#[derive(Debug)]
pub enum Action {
    // Navigation
    Quit,
    Back,
    NextPanel,
    PrevPanel,
    MoveUp,
    MoveDown,
    Select,

    FocusContentColumn,
    FocusWorkflowColumn,
    ToggleWorkflowColumn,
    // CRUD triggers
    RegisterRepo,
    Create,
    AdoptWorktree,
    Delete,
    #[allow(dead_code)]
    Push,
    /// Open, resume or focus the selected worktree's interactive Claude session in tmux.
    OpenSession,
    /// Take over the selected headless run's Claude session interactively in tmux (#3163).
    TakeOverRun,
    #[allow(dead_code)]
    CreatePr,
    SyncTickets,
    #[allow(dead_code)]
    LinkTicket,
    ManageIssueSources,
    IssueSourceAdd,
    IssueSourceDelete,

    // GitHub repo discovery — org level
    #[allow(dead_code)]
    DiscoverGithubOrgs,
    GithubOrgsLoaded {
        orgs: Vec<String>,
    },
    GithubOrgsFailed {
        error: String,
    },
    /// Drill into an owner's repos. Empty string = personal account.
    GithubDrillIntoOwner {
        owner: String,
    },
    /// Go back from the repo list to the org list.
    GithubBackToOrgs,

    // GitHub repo discovery — repo level
    GithubDiscoverLoaded(Box<GithubDiscoverPayload>),
    GithubDiscoverFailed {
        error: String,
    },
    GithubDiscoverToggle,
    GithubDiscoverSelectAll,
    GithubDiscoverImport,

    // Model configuration
    SetModel,

    // Base branch change (worktree detail)
    SetBaseBranch,
    SelectBaseBranch(Option<usize>),
    /// Background result: set_base_branch() completed.
    SetBaseBranchComplete {
        result: Result<String, String>,
    },

    // Theme picker
    ShowThemePicker,
    /// Background result: theme directory scan completed; open the picker modal.
    ThemesLoaded {
        themes: Vec<(String, String)>,
        /// Pre-loaded `Theme` objects corresponding 1-to-1 with `themes`.
        /// Loaded off-thread so keypress preview is a pure in-memory lookup.
        loaded_themes: Vec<crate::theme::Theme>,
        warnings: Vec<String>,
    },
    /// Temporarily apply the theme at this index (live preview while browsing).
    ThemePreview(usize),
    /// Background result: config write after theme selection completed.
    ThemeSaveComplete {
        result: Result<String, String>,
    },

    // Agent issue creation toggle (repo-level)
    ToggleAgentIssues,

    // Toggle visibility of closed tickets in all ticket views
    ToggleClosedTickets,

    // Toggle visibility of completed/cancelled workflow runs in the workflow column
    ToggleCompletedRuns,

    // Toggle visibility of dismissed workflow runs in the workflow column
    ToggleDismissedRuns,

    /// Toggle the dismissed flag on the currently-selected workflow run.
    ToggleWorkflowRunDismissed,

    /// Background result: set_dismissed() completed.
    DismissComplete {
        run_id: String,
        dismissed: bool,
        result: Result<(), String>,
    },

    // Agent triggers
    #[allow(dead_code)]
    LaunchAgent,
    /// Submit the persistent prompt input box in WorktreeDetail.
    SubmitPromptInput,
    /// Forward a raw key event to the persistent prompt textarea widget.
    PromptTextAreaInput(crossterm::event::KeyEvent),
    /// Submit the persistent prompt input box in RepoDetail (repo agent).
    SubmitRepoPromptInput,
    /// Forward a raw key event to the RepoDetail repo-agent prompt textarea.
    RepoPromptTextAreaInput(crossterm::event::KeyEvent),
    PromptRepoAgent,
    StopAgent,
    RestartAgent,
    #[allow(dead_code)]
    CopyLastCodeBlock,
    ExpandAgentEvent,
    AgentActivityDown,
    AgentActivityUp,
    SubmitFeedback,
    DismissFeedback,
    /// Copy context-dependent value: in InfoPanel copies selected row value; in LogPanel copies last code block.
    WorktreeDetailCopy,
    /// Act on the selected info panel row: Path → open tmux window, Ticket → show ticket modal, PR → open browser.
    WorktreeDetailOpen,
    /// Act on the selected row in the RepoDetail info pane.
    RepoDetailInfoOpen,
    /// Copy the value of the selected row in the RepoDetail info pane.
    RepoDetailInfoCopy,
    /// Copy the value of the selected row in the WorkflowRunDetail info pane.
    WorkflowRunDetailCopy,
    ScrollLeft,
    ScrollRight,

    // Scroll navigation (all views)
    GoToTop,
    GoToBottom,
    HalfPageDown,
    HalfPageUp,

    // Label filter (`L` in the Tickets pane)
    EnterLabelFilter,
    FilterChar(char),
    FilterBackspace,
    ExitFilter,

    // Per-pane `/` search (#3658)
    /// Open the focused pane's search bar (`/`).
    OpenSearch,
    /// A character typed into the open search bar.
    SearchInput(char),
    /// Backspace in the open search bar.
    SearchBackspace,
    /// Keep the query and return to navigation (Enter).
    SearchConfirm,
    /// Clear the query and close the bar (Esc).
    SearchCancel,
    /// Jump to the next match in a find pane (`n`).
    SearchNext,
    /// Jump to the previous match in a find pane (`N`).
    SearchPrev,

    // Modal
    ShowHelp,
    DismissModal,
    OpenTicketUrl,
    CopyErrorMessage,
    CopyTicketUrl,
    OpenRepoUrl,
    CopyRepoUrl,
    OpenPrUrl,
    CopyPrUrl,
    ConfirmYes,
    ConfirmNo,
    InputChar(char),
    InputBackspace,
    InputSubmit,
    TextAreaInput(KeyEvent),
    TextAreaClear,
    FormChar(char),
    FormBackspace,
    FormNextField,
    FormPrevField,
    FormSubmit,
    FormToggle,

    // Background results
    PrsRefreshed {
        repo_id: String,
        prs: Vec<conductor_core::github::GithubPr>,
    },
    DataRefreshed(Box<DataRefreshedPayload>),
    /// Background result: the Needs you list, reloaded after an answer.
    NeedsYouLoaded(Box<crate::state::NeedsYouView>),
    /// `f` on the Needs you pane: answer the selected row's question.
    AnswerNeedsYouQuestion,
    /// Result of the background stale-process check: how many registered conductor
    /// processes run an older build than their binary, and whether the TUI is one of them.
    StaleProcesses {
        count: usize,
        tui_is_stale: bool,
    },
    TicketSyncComplete {
        repo_slug: String,
        count: usize,
    },
    TicketSyncFailed {
        repo_slug: String,
        error: String,
    },
    /// Sent after all repos have been processed in a manual one-shot sync.
    TicketSyncDone,
    #[allow(dead_code)]
    BackgroundError {
        message: String,
    },
    #[allow(dead_code)]
    BackgroundSuccess {
        message: String,
    },

    // Background result for pre-creation main branch health check
    MainHealthCheckComplete {
        repo_slug: String,
        wt_name: String,
        ticket_id: Option<String>,
        from_pr: Option<u32>,
        from_branch: Option<String>,
        status: Result<conductor_core::worktree::MainHealthStatus, String>,
    },

    // Background results for worktree creation
    WorktreeCreated {
        wt_id: String,
        wt_path: String,
        wt_slug: String,
        wt_repo_id: String,
        warnings: Vec<String>,
        ticket_id: Option<String>,
    },
    WorktreeCreateFailed {
        message: String,
    },

    // Background result for repo agent launch
    RepoAgentLaunched {
        result: Result<String, String>,
    },
    // Background result for repo agent stop
    RepoAgentStopComplete {
        result: Result<String, String>,
    },
    // Background result for worktree agent launch
    AgentLaunchComplete {
        result: Result<String, String>,
    },
    // Background result for worktree agent stop
    AgentStopComplete {
        result: Result<String, String>,
    },
    // Background result for agent restart
    AgentRestartComplete {
        result: Result<String, String>,
    },
    /// Live event streamed from a headless agent subprocess via drain_stream_json.
    AgentEvent {
        run_id: String,
        event: conductor_core::agent::AgentEvent,
    },
    /// Fired when drain_stream_json returns (agent process has exited).
    #[allow(dead_code)]
    AgentComplete {
        run_id: String,
    },

    // Background result for worktree delete readiness check
    DeleteWorktreeReady {
        target: crate::state::WorktreeDeleteTarget,
        issue_closed: bool,
        pr_merged: bool,
        has_ticket: bool,
    },

    // Background results for async blocking operations
    PushComplete {
        result: Result<String, String>,
    },
    OpenSessionComplete {
        result: Result<conductor_core::session::launch::OpenSessionOutcome, String>,
    },
    TakeOverComplete {
        result: Result<conductor_core::session::takeover::TakeOverOutcome, String>,
    },
    PrCreateComplete {
        result: Result<String, String>,
    },
    WorktreeDeleteComplete {
        target: crate::state::WorktreeDeleteTarget,
        result: Result<String, String>,
    },
    RepoUnregisterComplete {
        repo_slug: String,
        result: Result<(), String>,
    },
    GithubImportComplete {
        imported: usize,
        errors: Vec<String>,
    },
    /// Background result: repo model set/cleared via file I/O.
    SetRepoModelComplete {
        slug: String,
        result: Result<Option<String>, String>,
    },

    // Branch picker (during worktree creation)
    SelectBranch(Option<usize>),
    /// Background result: existing worktree branches loaded for the branch picker.
    WorktreeBranchesLoaded {
        repo_slug: String,
        wt_name: String,
        ticket_id: Option<String>,
        items: Vec<crate::state::BranchPickerItem>,
    },
    /// Background result: failed to load worktree branches.
    WorktreeBranchesFailed {
        error: String,
    },

    /// Background result: candidate base-branches loaded for BaseBranchPicker.
    BaseBranchesLoaded {
        repo_slug: String,
        wt_slug: String,
        items: Vec<crate::state::BranchPickerItem>,
    },
    /// Background result: failed to enumerate base branches.
    BaseBranchesFailed {
        error: String,
    },

    /// Select a list-picker item by number-key shortcut (0-indexed).
    /// Used by both WorkflowPicker and TemplatePicker modals.
    SelectListItem(usize),
    /// Background result: workflow items loaded, ready to show post-create workflow picker.
    PostCreatePickerReady {
        items: Vec<crate::state::WorkflowPickerItem>,
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        ticket_id: String,
        repo_path: String,
    },

    // Workflow actions
    /// Toggle expand/collapse for the selected foreach step in WorkflowRunDetail.
    ToggleForeachStepExpand,
    /// Toggle collapse/expand for the selected parent ticket row.
    ToggleTicketCollapse,
    /// Cycle the ticket sort order (default → #↑ → #↓ → default).
    CycleTicketSort,
    /// Toggle expand/collapse for the hovered parent run row.
    ToggleWorkflowRunCollapse,
    /// Toggle collapse/expand for the workflow definitions pane (Space key on Defs focus).
    ToggleWorkflowDefsCollapse,
    /// Open a workflow picker for the current context (worktree, PR, etc.)
    PickWorkflow,
    /// Open the template picker for the current context (scaffold a new workflow from a template).
    PickTemplate,
    /// Background result: template instantiation prompt was built successfully.
    TemplateInstantiateReady {
        template_name: String,
        prompt: String,
        suggested_filename: String,
    },
    RunWorkflow,
    RunPrWorkflow,
    ResumeWorkflow,
    /// Resume the latest failed/paused workflow run for the selected worktree (WorktreeDetail view).
    ResumeWorktreeWorkflow,
    CancelWorkflow,
    /// Background result: workflow cancel completed.
    WorkflowCancelComplete {
        result: Result<(), String>,
    },
    /// Delete a single terminal workflow run (D key).
    DeleteWorkflowRun,
    /// Background result: workflow run deletion completed.
    WorkflowDeleteComplete {
        result: Result<(), String>,
    },
    /// Background result: gate approve completed.
    GateApproveComplete {
        result: Result<AfterAnswer, String>,
    },
    /// Background result: gate reject completed.
    GateRejectComplete {
        result: Result<AfterAnswer, String>,
    },
    ApproveGate,
    RejectGate,
    /// View the selected workflow definition's YAML source in a scrollable modal.
    ViewWorkflowDef,
    /// Open the selected workflow definition's source file in $EDITOR.
    EditWorkflowDef,
    /// Enter or exit the step tree pane for the selected workflow definition.
    ToggleDefStepTree,
    GateInputChar(char),
    GateInputBackspace,
    /// Toggle the focused checklist option in a multi-select gate modal.
    GateToggleOption,
    /// Scroll the prompt of the gate modal by a page.
    GatePromptPageUp,
    GatePromptPageDown,
    WorkflowDataRefreshed(Box<WorkflowDataPayload>),

    /// Background result: workflow defs loaded from disk for a picker.
    WorkflowPickerDefsLoaded {
        target: crate::state::WorkflowPickerTarget,
        defs: Vec<WorkflowDef>,
        /// If list_defs failed, carries the error message so the user sees the real reason.
        error: Option<String>,
    },
    /// Background result: worktree-scoped workflow defs reloaded.
    WorkflowDefsReloaded {
        defs: Vec<WorkflowDef>,
        warnings: Vec<WorkflowWarning>,
    },

    // Settings → Runtimes
    /// Open Input modal to add a new runtime entry (step 1: name).
    RuntimesAdd,
    /// Drill into the selected runtime's detail view.
    RuntimesEdit,
    /// Open Confirm modal to delete the selected runtime.
    RuntimesDelete,
    /// Toggle the focused section (Models ↔ Environment) inside the runtime
    /// detail view.
    RuntimeDetailToggleSection,
    /// Open Input modal to add a single model to the focused runtime.
    RuntimeDetailModelAdd,
    /// Open Input modal to edit the focused model row.
    RuntimeDetailModelEdit,
    /// Open Confirm modal to delete the focused model row.
    RuntimeDetailModelDelete,
    /// Move the focused model up by one position.
    RuntimeDetailModelMoveUp,
    /// Move the focused model down by one position.
    RuntimeDetailModelMoveDown,
    /// Open Form modal to add a new env var (key + value).
    RuntimeDetailEnvAdd,
    /// Open Input modal to edit the focused env var's value.
    RuntimeDetailEnvEdit,
    /// Open Confirm modal to delete the focused env var.
    RuntimeDetailEnvDelete,
    /// Toggle reveal/mask for the focused env var (session-only).
    RuntimeDetailEnvToggleReveal,

    // Settings view
    /// Navigate to View::Settings.
    OpenSettings,
    /// Fire a synthetic test event through the hook at the given index.
    SettingsTestHook {
        hook_index: usize,
    },
    /// Open the selected hook's local script file via the OS `open` command.
    SettingsOpenHookScript {
        hook_index: usize,
    },
    /// Background result: hook test completed.
    SettingsHookTestComplete {
        hook_index: usize,
        result: Result<(), String>,
    },
    /// Open an edit modal for the selected setting (string/numeric values).
    SettingsEditSetting,
    /// Cycle through enum options for the selected setting.
    SettingsCycleValue,
    /// Toggle the selected boolean setting.
    #[allow(dead_code)]
    SettingsToggleBool,

    // Timer tick — also triggers workflow data refresh on workflow views
    Tick,

    // No-op (unhandled key)
    None,

    // ── Graph view actions ─────────────────────────────────────────────────
    /// Open the ticket dependency graph for the current repo's tickets.
    OpenTicketGraphView,
    /// Stub: open workflow step graph (keybinding reserved for future use).
    OpenWorkflowStepGraphView,
    /// Move graph selection left (to previous layer).
    GraphNavLeft,
    /// Move graph selection right (to next layer).
    GraphNavRight,
    /// Move graph selection up (to previous node in layer).
    GraphNavUp,
    /// Move graph selection down (to next node in layer).
    GraphNavDown,
    /// Pan the graph viewport left.
    GraphPanLeft,
    /// Pan the graph viewport right.
    GraphPanRight,
    /// Pan the graph viewport up.
    GraphPanUp,
    /// Pan the graph viewport down.
    GraphPanDown,
}
