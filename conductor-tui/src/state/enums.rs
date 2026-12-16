#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Dashboard,
    RepoDetail,
    WorktreeDetail,
    WorkflowRunDetail,
    WorkflowDefDetail,
    Settings,
}

/// Which pane of the Settings view has keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsFocus {
    /// Left pane: category list.
    #[default]
    CategoryList,
    /// Right pane: settings rows for the selected category.
    SettingsList,
}

/// Top-level categories in the Settings view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsCategory {
    #[default]
    General,
    Appearance,
    Notifications,
    Runtimes,
}

impl SettingsCategory {
    pub fn all() -> &'static [SettingsCategory] {
        &[
            SettingsCategory::General,
            SettingsCategory::Appearance,
            SettingsCategory::Notifications,
            SettingsCategory::Runtimes,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Notifications => "Notifications",
            Self::Runtimes => "Runtimes",
        }
    }
}

/// One section in the runtime-aware model picker.
/// `name` is the runtime key (e.g. `"claude"`, `"gemini"`).
/// `models` is the ordered list of model strings for that runtime.
#[derive(Debug, Clone)]
pub struct RuntimeSection {
    pub name: String,
    pub models: Vec<String>,
}

/// Total number of selectable rows in the model picker (model entries + optional Default row).
pub fn model_picker_total(sections: &[RuntimeSection], allow_default: bool) -> usize {
    sections.iter().map(|s| s.models.len()).sum::<usize>() + usize::from(allow_default)
}

/// A display row for a runtime entry in the Settings → Runtimes pane.
#[derive(Debug, Clone, Default)]
pub struct RuntimeDisplayRow {
    pub name: String,
    pub type_hint: String,
    pub model_count: usize,
    pub env_count: usize,
    pub is_built_in: bool,
    /// Full ordered model list (used by the detail view).
    pub models: Vec<String>,
    /// Env vars sorted alphabetically by key (used by the detail view).
    pub env: Vec<(String, String)>,
}

/// Which sub-section of the Runtime detail view has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuntimeDetailFocus {
    #[default]
    Models,
    Environment,
}

impl RuntimeDetailFocus {
    pub fn next(self) -> Self {
        match self {
            Self::Models => Self::Environment,
            Self::Environment => Self::Models,
        }
    }
}

/// In-memory state for the Settings → Runtimes drill-in detail view.
///
/// `revealed_env_keys` is intentionally session-only: secrets are masked by
/// default and the reveal state is never persisted.
#[derive(Debug, Clone, Default)]
pub struct RuntimeDetailState {
    pub name: String,
    pub focus: RuntimeDetailFocus,
    pub model_index: usize,
    pub env_index: usize,
    pub revealed_env_keys: std::collections::HashSet<String>,
}

/// Iterate over user-defined runtimes (excluding the built-in `"claude"` entry)
/// in name-sorted order. Used by both the picker and Settings → Runtimes so
/// they agree on iteration order.
pub fn user_runtimes_sorted(
    runtimes: &std::collections::HashMap<String, conductor_core::config::RuntimeConfig>,
) -> Vec<(&String, &conductor_core::config::RuntimeConfig)> {
    let mut other: Vec<_> = runtimes
        .iter()
        .filter(|(k, _)| k.as_str() != "claude")
        .collect();
    other.sort_by_key(|(k, _)| k.as_str());
    other
}

/// A row in the unified dashboard list — repo header or worktree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardRow {
    /// Index into `AppState::data.repos`.
    Repo(usize),
    /// Index into `AppState::data.worktrees`. `prefix` carries the tree-drawing
    /// prefix string (e.g. "├ ", "│ └ ") produced by `TreePosition::to_prefix()`.
    Worktree { idx: usize, prefix: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoDetailFocus {
    Info,
    Worktrees,
    Tickets,
    Prs,
    RepoAgent,
    RepoAgentPromptInput,
}

impl RepoDetailFocus {
    pub fn next(self) -> Self {
        match self {
            Self::Info => Self::Worktrees,
            Self::Worktrees => Self::Prs,
            Self::Prs => Self::Tickets,
            Self::Tickets => Self::RepoAgent,
            Self::RepoAgent => Self::RepoAgentPromptInput,
            Self::RepoAgentPromptInput => Self::Info,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Info => Self::RepoAgentPromptInput,
            Self::Worktrees => Self::Info,
            Self::Prs => Self::Worktrees,
            Self::Tickets => Self::Prs,
            Self::RepoAgent => Self::Tickets,
            Self::RepoAgentPromptInput => Self::RepoAgent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowsFocus {
    Defs,
    /// The Needs you pane at the top of the workflow column: every open person request.
    Gates,
    Runs,
}

/// Whether a target header row represents a worktree or a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetType {
    Worktree,
    Pr,
}

impl WorkflowsFocus {
    /// Cycle forward: Gates (Needs you) → Runs → Defs → Gates, skipping Gates when empty.
    pub fn next_for_gates(self, has_gates: bool) -> Self {
        match self {
            Self::Gates => Self::Runs,
            Self::Runs => Self::Defs,
            Self::Defs => {
                if has_gates {
                    Self::Gates
                } else {
                    Self::Runs
                }
            }
        }
    }

    /// Cycle backward: Defs → Runs → Gates (Needs you) → Defs, skipping Gates when empty.
    pub fn prev_for_gates(self, has_gates: bool) -> Self {
        match self {
            Self::Defs => Self::Runs,
            Self::Runs => {
                if has_gates {
                    Self::Gates
                } else {
                    Self::Defs
                }
            }
            Self::Gates => Self::Defs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowRunDetailFocus {
    Info,
    Error,
    Steps,
    AgentActivity,
}

impl WorkflowRunDetailFocus {
    /// Cycle forward: Info → Error (if has_error) → Steps → AgentActivity (if has_agent) → Info.
    pub fn next(self, has_agent: bool, has_error: bool) -> Self {
        match self {
            Self::Info => {
                if has_error {
                    Self::Error
                } else {
                    Self::Steps
                }
            }
            Self::Error => Self::Steps,
            Self::Steps => {
                if has_agent {
                    Self::AgentActivity
                } else {
                    Self::Info
                }
            }
            Self::AgentActivity => Self::Info,
        }
    }

    /// Cycle backward: Info ← Error (if has_error) ← Steps ← AgentActivity (if has_agent) ← Info.
    pub fn prev(self, has_agent: bool, has_error: bool) -> Self {
        match self {
            Self::Info => {
                if has_agent {
                    Self::AgentActivity
                } else {
                    Self::Steps
                }
            }
            Self::Error => Self::Info,
            Self::Steps => {
                if has_error {
                    Self::Error
                } else {
                    Self::Info
                }
            }
            Self::AgentActivity => Self::Steps,
        }
    }
}

/// Focus state for the workflow column when viewing workflow definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkflowDefFocus {
    /// Definition list has focus; right column shows workflow runs.
    #[default]
    List,
    /// Step tree has focus; right column shows the step tree for the selected def.
    Steps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorktreeDetailFocus {
    #[default]
    InfoPanel,
    LogPanel,
    PromptInput,
}

impl WorktreeDetailFocus {
    pub fn next(self) -> Self {
        match self {
            Self::InfoPanel => Self::LogPanel,
            Self::LogPanel => Self::PromptInput,
            Self::PromptInput => Self::InfoPanel,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::InfoPanel => Self::PromptInput,
            Self::LogPanel => Self::InfoPanel,
            Self::PromptInput => Self::LogPanel,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnFocus {
    #[default]
    Content, // left column (repos, worktrees, detail panels)
    Workflow, // right persistent workflow column
}

/// Named row indices for the WorktreeDetail info panel.
/// These constants must stay in sync with the row order rendered in
/// `ui/worktree_detail.rs`. Centralising them here eliminates magic numbers
/// in `app.rs` and makes row-order changes an explicit, single-site update.
pub mod info_row {
    pub const SLUG: usize = 0;
    pub const REPO: usize = 1;
    pub const BRANCH: usize = 2;
    pub const BASE: usize = 3;
    pub const PATH: usize = 4;
    pub const STATUS: usize = 5;
    pub const MODEL: usize = 6;
    pub const CREATED: usize = 7;
    pub const TICKET: usize = 8;
    pub const PR: usize = 9;
    /// Total number of navigable rows (used for bounds clamping).
    pub const COUNT: usize = 10;
}

/// Named row indices for the RepoDetail info panel.
/// These constants must stay in sync with the row order rendered in
/// `ui/repo_detail.rs`.
pub mod repo_info_row {
    pub const SLUG: usize = 0;
    pub const REMOTE: usize = 1;
    #[allow(dead_code)]
    pub const BRANCH: usize = 2;
    pub const PATH: usize = 3;
    pub const WORKTREES_DIR: usize = 4;
    pub const MODEL: usize = 5;
    pub const AGENT_ISSUES: usize = 6;
    /// Total number of navigable rows (used for bounds clamping).
    pub const COUNT: usize = 7;
}

/// Named row indices for the WorkflowRunDetail info panel.
/// These constants must stay in sync with the row order rendered in
/// `ui/workflows.rs::render_run_detail()`.
pub mod workflow_run_info_row {
    pub const RUN_ID: usize = 0;
    pub const WORKFLOW: usize = 1;
    pub const STATUS: usize = 2;
    pub const BRANCH: usize = 3;
    pub const PATH: usize = 4;
    pub const TICKET: usize = 5;
    pub const STARTED: usize = 6;
    pub const SUMMARY: usize = 7;
    pub const DISMISSED: usize = 8;
    /// Total number of navigable rows (used for bounds clamping).
    pub const COUNT: usize = 9;
}

/// One selectable item in the workflow picker modal.
///
/// `Workflow` is used in all picker contexts.  `StartAgent` and `Skip` are
/// extras appended only by the **post-create** flow (after a worktree is
/// created with a linked ticket) so the user can launch an agent or dismiss
/// instead of choosing a workflow.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // WorkflowDef grew in runkon 0.10 (schedule); short UI list, boxing adds churn
pub enum WorkflowPickerItem {
    Workflow(conductor_core::workflow::WorkflowDef),
    /// Non-selectable section header row, grouping workflows by their `group` field.
    Header(String),
    /// Post-create only: launch an AI agent on the new worktree.
    StartAgent,
    /// Post-create only: dismiss without running anything.
    Skip,
}

impl WorkflowPickerItem {
    pub fn is_selectable(&self) -> bool {
        !matches!(self, WorkflowPickerItem::Header(_))
    }

    pub fn name(&self) -> &str {
        match self {
            WorkflowPickerItem::Workflow(def) => def.display_name(),
            WorkflowPickerItem::Header(label) => label.as_str(),
            WorkflowPickerItem::StartAgent => "Start agent",
            WorkflowPickerItem::Skip => "Skip",
        }
    }

    pub fn description(&self) -> &str {
        match self {
            WorkflowPickerItem::Workflow(def) => &def.description,
            WorkflowPickerItem::Header(_) => "",
            WorkflowPickerItem::StartAgent => "Launch an AI agent to work on this ticket",
            WorkflowPickerItem::Skip => "Dismiss and do nothing",
        }
    }
}

/// One selectable row in the branch picker modal.
#[derive(Debug, Clone, Default)]
pub struct BranchPickerItem {
    /// `None` → repo default branch; `Some(branch)` → feature branch name.
    pub branch: Option<String>,
    /// Number of worktrees on this branch (0 for default branch entry).
    pub worktree_count: i64,
    /// Number of linked tickets (0 for default branch entry).
    pub ticket_count: i64,
    /// The base branch this item is based on (`None` for default branch entry).
    pub base_branch: Option<String>,
    /// Days since last activity (commit or worktree creation), if stale.
    pub stale_days: Option<u64>,
    /// Milestone title when this item was inferred from ticket metadata (`None` otherwise).
    pub inferred_from: Option<String>,
}

/// Target context for the generic workflow picker.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum WorkflowPickerTarget {
    Worktree {
        worktree_id: String,
        worktree_path: String,
        repo_path: String,
    },
    Pr {
        pr_number: i64,
        pr_title: String,
    },
    Ticket {
        ticket_id: String,
        ticket_title: String,
        ticket_url: String,
        repo_id: String,
        repo_path: String,
    },
    Repo {
        repo_id: String,
        repo_path: String,
        repo_name: String,
    },
    WorkflowRun {
        workflow_run_id: String,
        workflow_name: String,
        worktree_id: Option<String>,
        worktree_path: Option<String>,
        repo_path: String,
    },
    PostCreate {
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        ticket_id: String,
        repo_path: String,
    },
}

impl WorkflowPickerTarget {
    /// Returns the workflow target filter string for this picker target.
    pub fn target_filter(&self) -> &'static str {
        match self {
            Self::Pr { .. } => "pr",
            Self::Worktree { .. } => "worktree",
            Self::Ticket { .. } => "ticket",
            Self::Repo { .. } => "repo",
            Self::WorkflowRun { .. } => "workflow_run",
            Self::PostCreate { .. } => "worktree",
        }
    }
}

/// Identity of a worktree being deleted, carried from the delete prompt through
/// the background delete and back to the main thread.
#[derive(Debug, Clone)]
pub struct WorktreeDeleteTarget {
    pub repo_slug: String,
    pub wt_slug: String,
    pub wt_id: String,
    pub repo_id: String,
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    /// Carry creation params through the clone-warning confirm flow.
    CreateWorktree {
        repo_slug: String,
        wt_name: String,
        ticket_id: Option<String>,
        from_pr: Option<u32>,
        from_branch: Option<String>,
        /// When true, skip the dirty-state error in `ensure_base_up_to_date()`.
        /// Set after the user confirms they want to proceed despite uncommitted changes.
        force_dirty: bool,
    },
    DeleteWorktree(WorktreeDeleteTarget),
    UnregisterRepo {
        repo_slug: String,
    },
    DeleteIssueSource {
        source_id: String,
        repo_id: String,
        repo_slug: String,
        remote_url: String,
    },
    CancelWorkflow {
        workflow_run_id: String,
    },
    ResumeWorkflow {
        workflow_run_id: String,
    },
    DeleteRuntime {
        name: String,
    },
    /// Settings → Runtimes detail: remove the model at `index` from `runtime`.
    DeleteRuntimeModel {
        runtime: String,
        index: usize,
    },
    /// Settings → Runtimes detail: remove env var `key` from `runtime`.
    DeleteRuntimeEnvVar {
        runtime: String,
        key: String,
    },
    /// Auto-add a github issue source inferred from the repo's remote URL.
    AddGithubIssueSource {
        repo_id: String,
        repo_slug: String,
        remote_url: String,
    },
    Quit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TicketSort {
    NumberAsc,
    #[default]
    NumberDesc,
}

impl TicketSort {
    pub fn cycle(self) -> Self {
        match self {
            Self::NumberAsc => Self::NumberDesc,
            Self::NumberDesc => Self::NumberAsc,
        }
    }
    pub fn title_fragment(self) -> Option<&'static str> {
        match self {
            Self::NumberAsc => Some("sort: #\u{2191}"),
            Self::NumberDesc => Some("sort: #\u{2193}"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum FormFieldType {
    #[default]
    Text,
    Boolean,
}

#[derive(Debug, Clone)]
pub struct FormField {
    pub label: String,
    pub value: String,
    pub placeholder: String,
    pub manually_edited: bool,
    pub required: bool,
    pub readonly: bool,
    #[allow(dead_code)]
    pub field_type: FormFieldType,
}

#[derive(Debug, Clone)]
pub struct RunWorkflowAction {
    pub target: WorkflowPickerTarget,
    pub workflow_def: conductor_core::workflow::WorkflowDef,
}

#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)]
pub enum FormAction {
    RegisterRepo,
    AddIssueSource {
        repo_id: String,
        repo_slug: String,
        remote_url: String,
    },
    RunWorkflow(Box<RunWorkflowAction>),
    /// Settings → Runtimes detail: add a new env var (key + value).
    AddRuntimeEnvVar {
        runtime: String,
    },
}

#[derive(Debug, Clone)]
pub enum InputAction {
    CreateWorktree {
        repo_slug: String,
        ticket_id: Option<String>,
    },
    /// Second step of worktree creation: user optionally enters a PR number.
    CreateWorktreePrStep {
        repo_slug: String,
        wt_name: String,
        ticket_id: Option<String>,
        from_branch: Option<String>,
    },
    LinkTicket {
        worktree_id: String,
    },
    AgentPrompt {
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        resume_session_id: Option<String>,
    },
    /// Second step: optionally override the model for this run.
    /// `resolved_default` is the already-resolved model (worktree → repo → global config).
    /// `runtime` is the runtime chosen in the picker (`Some("qwen-local")`, `Some("claude")`, …);
    /// `None` means the user picked the "Default" row and no override is applied.
    AgentModelOverride {
        prompt: String,
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        resume_session_id: Option<String>,
        resolved_default: Option<String>,
        runtime: Option<String>,
    },
    /// Set (or clear) the default model for a worktree.
    SetWorktreeModel {
        worktree_id: String,
        repo_slug: String,
        slug: String,
    },
    /// Set (or clear) the default model for a repo.
    SetRepoModel {
        slug: String,
    },
    /// Submit a response to a pending feedback request. Carries the request's type and
    /// options, which turn the typed answer into the stored one, so a question from the Needs
    /// you list is answered with its own, not the selected worktree's.
    FeedbackResponse {
        feedback_id: String,
        feedback_type: conductor_core::agent::FeedbackType,
        options: Option<Vec<conductor_core::agent::FeedbackOption>>,
    },
    /// Second step: model picker for workflow runs.
    /// Carries the workflow target + inputs through the modal roundtrip.
    /// `runtime` is set when the picker selection came from a non-default
    /// runtime section; the executor uses it to override the agent file's
    /// `runtime:` frontmatter so env vars from `[runtimes.<name>]` reach the
    /// spawned subprocess.
    WorkflowModelOverride {
        action: Box<RunWorkflowAction>,
        inputs: std::collections::HashMap<String, String>,
        runtime: Option<String>,
    },
    /// Settings view: set the global model string (blank to clear).
    SettingsSetModel,
    /// Settings view: set the sync interval in minutes.
    SettingsSetSyncInterval,
    /// Settings view: set the stall timeout in seconds (blank to reset to default).
    SettingsSetStallTimeout,
    /// Settings view: set agents.max_turns (positive u32, blank to reset to None)
    SettingsSetMaxTurns,
    /// Adopt an existing on-disk git worktree: user enters the path.
    AdoptWorktree {
        repo_slug: String,
    },
    /// Settings → Runtimes: add a new runtime entry (first step: name).
    SettingsAddRuntime,
    /// Settings → Runtimes detail: append a single model to a runtime's
    /// `supported_models` list.
    SettingsAddModel {
        runtime: String,
    },
    /// Settings → Runtimes detail: replace the model at `index` with a new value.
    SettingsEditModel {
        runtime: String,
        index: usize,
    },
    /// Settings → Runtimes detail: edit the value of an existing env var.
    /// The key is fixed; only the value changes.
    SettingsEditEnvValue {
        runtime: String,
        key: String,
    },
}
