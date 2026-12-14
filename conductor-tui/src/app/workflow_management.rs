use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use conductor_core::queue::{answer_gate, GateAnswer};
use conductor_core::worktree::WorktreeManager;

/// (target_label, ticket_id) resolved from a worktree.
type WorktreeLabelParts = (Option<String>, Option<String>);

use crate::action::Action;
use crate::state::{ConfirmAction, Modal, View, WorkflowPickerItem, WorkflowRunDetailFocus};

/// Build the flat item list for the workflow picker, inserting non-selectable
/// `Header` rows before each named group.  Groups are sorted alphabetically;
/// workflows within each group are also sorted alphabetically by name.
/// Ungrouped workflows appear after all named groups, with no header.
pub(crate) fn insert_group_headers(
    defs: Vec<conductor_core::workflow::WorkflowDef>,
) -> Vec<WorkflowPickerItem> {
    use std::collections::BTreeMap;

    let mut grouped: BTreeMap<String, Vec<conductor_core::workflow::WorkflowDef>> = BTreeMap::new();
    let mut ungrouped: Vec<conductor_core::workflow::WorkflowDef> = Vec::new();

    for def in defs {
        match def.group.clone() {
            Some(g) => grouped.entry(g).or_default().push(def),
            None => ungrouped.push(def),
        }
    }

    let mut items: Vec<WorkflowPickerItem> = Vec::new();

    for (group_name, mut group_defs) in grouped {
        group_defs.sort_by(|a, b| a.name.cmp(&b.name));
        items.push(WorkflowPickerItem::Header(group_name));
        for def in group_defs {
            items.push(WorkflowPickerItem::Workflow(def));
        }
    }

    ungrouped.sort_by(|a, b| a.name.cmp(&b.name));
    for def in ungrouped {
        items.push(WorkflowPickerItem::Workflow(def));
    }

    items
}

/// Error type for [`App::resolve_workflow_target`].
///
/// Most errors are transient status messages, but some (e.g. a missing repo
/// for a ticket) should be surfaced as a modal to ensure the user sees them.
pub(super) enum WorkflowTargetError {
    /// Show as a transient status-bar message.
    Status(String),
    /// Show as a blocking error modal.
    Modal(String),
}

impl From<String> for WorkflowTargetError {
    fn from(s: String) -> Self {
        WorkflowTargetError::Status(s)
    }
}

use super::helpers::{
    build_form_fields, collapse_loop_iterations, send_workflow_result,
    workflow_parse_warning_message,
};
use super::App;

/// Parameters bundle for the `spawn_*_workflow_in_background` family of methods.
/// Using a struct avoids `too_many_arguments` violations and keeps call sites readable.
pub(super) struct SpawnWorkflowParams {
    pub def: conductor_core::workflow::WorkflowDef,
    pub repo_path: String,
    pub inputs: std::collections::HashMap<String, String>,
    pub model: Option<String>,
    /// Workflow-run-level runtime override (e.g. set by the model picker).
    /// `None` lets the executor adapter derive a runtime from `model`.
    pub runtime: Option<String>,
    /// Worktree context (`spawn_workflow_in_background`)
    pub worktree_id: Option<String>,
    pub worktree_path: Option<String>,
    pub ticket_id: Option<String>,
    pub target_label: Option<String>,
    /// Ticket / repo context (`spawn_ticket_workflow_in_background`, `spawn_repo_workflow_in_background`)
    pub repo_id: Option<String>,
    pub extra_plugin_dirs: Vec<String>,
}

fn open_bg_db(db_path: &std::path::Path) -> Result<rusqlite::Connection, String> {
    conductor_core::db::open_database(db_path).map_err(|e| e.to_string())
}

/// The gate modal's feedback text as stored: `None` when nothing was typed.
fn gate_feedback(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

impl App {
    /// Dispatch workflow data loading to a background thread. The result
    /// arrives as a `WorkflowDataRefreshed` action, avoiding synchronous
    /// FS + DB I/O on the main loop tick.
    /// When no worktree is selected (global mode), loads all runs across worktrees.
    pub(super) fn poll_workflow_data_async(&self) {
        let Some(ref tx) = self.bg_tx else { return };

        // Skip if a poll is already in flight to avoid thread pile-up.
        if self
            .workflow_poll_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let wt_id = self.state.selected_worktree_id.clone();
        // In RepoDetail with no worktree selected, scope to the selected repo.
        let repo_id = if wt_id.is_none() && self.state.view == View::RepoDetail {
            self.state.selected_repo_id.clone()
        } else {
            None
        };
        let (worktree_path, repo_path) = if let Some(ref id) = wt_id {
            match self.resolve_worktree_paths(id) {
                Some((wt_path, rp)) => (Some(wt_path), Some(rp)),
                None => {
                    self.workflow_poll_in_flight.store(false, Ordering::SeqCst);
                    return;
                }
            }
        } else {
            (None, None)
        };

        let selected_run_id = self.state.selected_workflow_run_id.clone();
        let selected_step_child_run_id = self.selected_step_child_run_id();

        let in_flight = Arc::clone(&self.workflow_poll_in_flight);
        crate::background::spawn_workflow_poll_once_guarded(
            tx.clone(),
            wt_id,
            worktree_path,
            repo_path,
            repo_id,
            selected_run_id,
            selected_step_child_run_id,
            in_flight,
        );
    }

    pub(super) fn reload_workflow_data(&mut self) {
        if let Some(ref wt_id) = self.state.selected_worktree_id.clone() {
            // Worktree-scoped: load defs from FS in a background thread
            if let Some((wt_path, rp)) = self.resolve_worktree_paths(wt_id) {
                if let Some(ref tx) = self.bg_tx {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let (defs, warnings) =
                            match conductor_core::workflow::list_defs(&wt_path, &rp) {
                                Ok(result) => result,
                                Err(e) => {
                                    tracing::warn!("Failed to load workflow definitions: {e}");
                                    (vec![], vec![])
                                }
                            };
                        let _ = tx.send(Action::WorkflowDefsReloaded { defs, warnings });
                    });
                }
            }
        } else if self.state.view == View::RepoDetail {
            // Repo-scoped: defs cleared here, background poller will repopulate
            self.state.data.workflow_defs.clear();
            self.state.data.workflow_def_slugs.clear();
        } else {
            // Global mode: defs are cross-worktree, cleared here and populated by background poller
            self.state.data.workflow_defs.clear();
            self.state.data.workflow_def_slugs.clear();
        }
        self.state.data.workflow_runs = if let Some(ref wt_id) =
            self.state.selected_worktree_id.clone()
        {
            conductor_core::workflow::list_workflow_runs(&self.conn, wt_id).unwrap_or_else(|e| {
                tracing::warn!("Failed to list workflow runs for worktree '{wt_id}': {e}");
                Default::default()
            })
        } else if self.state.view == View::RepoDetail {
            let repo_id = self.state.selected_repo_id.as_deref().unwrap_or("");
            conductor_core::workflow::list_workflow_runs_for_repo(&self.conn, repo_id, 50)
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to list workflow runs for repo '{repo_id}': {e}");
                    Default::default()
                })
        } else {
            conductor_core::workflow::list_all_workflow_runs(&self.conn, 50).unwrap_or_else(|e| {
                tracing::warn!("Failed to list all workflow runs: {e}");
                Default::default()
            })
        };

        // Load steps for the currently selected run
        self.state.init_collapse_state();
        self.reload_workflow_steps();
        self.clamp_workflow_indices();
    }

    pub(super) fn reload_workflow_steps(&mut self) {
        if let Some(ref run_id) = self.state.selected_workflow_run_id {
            let steps = conductor_core::workflow::get_workflow_steps(&self.conn, run_id)
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to load steps for run '{run_id}': {e}");
                    Default::default()
                });
            // Attempt labels are computed by the background poller (the definition parse
            // is too slow for this thread) and keyed by step id, so the map from the last
            // poll stays valid across a reload and a stale one never matches another run.
            self.state.data.workflow_steps = collapse_loop_iterations(steps);
        } else {
            self.state.data.workflow_steps.clear();
            self.state.data.workflow_step_attempts.clear();
        }
        // Clear stale agent event cache; the background poller will refresh it.
        self.state.data.step_agent_events.clear();
        self.state.data.step_agent_run = None;
    }

    /// Get the child_run_id of the currently selected workflow step.
    pub(super) fn selected_step_child_run_id(&self) -> Option<String> {
        self.state
            .selected_workflow_step()
            .and_then(|s| s.child_run_id.clone())
    }

    pub(super) fn clamp_workflow_indices(&mut self) {
        let def_len = self.state.visible_workflow_def_indices().len();
        if def_len > 0 && self.state.workflow_def_index >= def_len {
            self.state.workflow_def_index = def_len - 1;
        }
        let run_len = self.state.visible_workflow_run_rows_len();
        if run_len > 0 && self.state.workflow_run_index >= run_len {
            self.state.workflow_run_index = run_len - 1;
        }
        let step_len = self.state.visible_workflow_step_indices().len();
        if step_len > 0 && self.state.workflow_step_index >= step_len {
            self.state.workflow_step_index = step_len - 1;
        }
        let event_len = self.state.data.step_agent_events.len();
        if event_len > 0 && self.state.step_agent_event_index >= event_len {
            self.state.step_agent_event_index = event_len - 1;
        }
        // Auto-reset to Steps only when focus is on the hidden AgentActivity pane
        // (i.e. the user navigated to a step that no longer has an agent).
        // Do NOT reset when focus is on Info or Error — that breaks intentional navigation.
        if self.state.workflow_run_detail_focus == WorkflowRunDetailFocus::AgentActivity
            && !self.state.selected_step_has_agent()
        {
            self.state.workflow_run_detail_focus = WorkflowRunDetailFocus::Steps;
        }
    }

    /// Resolve the workflow target for the current view/focus context.
    ///
    /// Consolidates the dispatch logic used by both `handle_pick_workflow()` and
    /// `handle_run_workflow()`. Returns `Ok(target)` or `Err(message)` for the
    /// caller to surface (e.g. via `status_message`).
    pub(super) fn resolve_workflow_target(
        &self,
    ) -> Result<crate::state::WorkflowPickerTarget, WorkflowTargetError> {
        use crate::state::{RepoDetailFocus, WorkflowPickerTarget};

        if self.state.view == View::WorktreeDetail {
            let wt = self
                .state
                .selected_worktree_id
                .as_ref()
                .and_then(|id| self.state.data.worktrees.iter().find(|w| &w.id == id))
                .ok_or_else(|| "No worktree selected".to_string())?
                .clone();
            self.worktree_picker_target(&wt).ok_or_else(|| {
                WorkflowTargetError::Status("Repo not found for this worktree".to_string())
            })
        } else if self.state.view == View::RepoDetail
            && self.state.repo_detail_focus == RepoDetailFocus::Prs
        {
            let pr = self
                .state
                .filtered_detail_prs
                .get(self.state.detail_pr_index)
                .ok_or_else(|| "No PR selected".to_string())?;
            Ok(WorkflowPickerTarget::Pr {
                pr_number: pr.number,
                pr_title: pr.title.clone(),
            })
        } else if self.state.view == View::RepoDetail
            && self.state.repo_detail_focus == RepoDetailFocus::Info
        {
            let repo = self
                .state
                .selected_repo_id
                .as_ref()
                .and_then(|id| self.state.data.repos.iter().find(|r| &r.id == id))
                .ok_or_else(|| "No repo selected".to_string())?
                .clone();
            Ok(self.repo_picker_target(&repo))
        } else if self.state.column_focus == crate::state::ColumnFocus::Workflow
            && self.state.workflows_focus == crate::state::WorkflowsFocus::Runs
        {
            // Resolve the selected workflow run from the runs pane (non-mutating)
            let rows = self.state.visible_workflow_run_rows();
            let run_id = rows
                .get(self.state.workflow_run_index)
                .and_then(|r| r.run_id())
                .ok_or_else(|| "No workflow run selected".to_string())?
                .to_string();
            let run = self
                .state
                .data
                .workflow_runs
                .iter()
                .find(|r| r.id == run_id)
                .ok_or_else(|| "Workflow run not found".to_string())?
                .clone();
            self.workflow_run_picker_target(&run).ok_or_else(|| {
                WorkflowTargetError::Status(
                    "Cannot determine repo for this workflow run".to_string(),
                )
            })
        } else if self.state.view == View::RepoDetail
            && self.state.repo_detail_focus == RepoDetailFocus::Worktrees
        {
            let wt = self
                .state
                .detail_worktrees
                .get(self.state.detail_wt_index)
                .ok_or_else(|| "No worktree selected".to_string())?
                .clone();
            self.worktree_picker_target(&wt).ok_or_else(|| {
                WorkflowTargetError::Status("Repo not found for this worktree".to_string())
            })
        } else if self.state.view == View::Dashboard {
            use crate::state::DashboardRow;
            let rows = self.state.dashboard_rows();
            match rows.get(self.state.dashboard_index) {
                Some(&DashboardRow::Repo(repo_idx)) => {
                    let repo = self
                        .state
                        .data
                        .repos
                        .get(repo_idx)
                        .ok_or_else(|| format!("Internal error: repo index {repo_idx} not found"))?
                        .clone();
                    Ok(self.repo_picker_target(&repo))
                }
                Some(&DashboardRow::Worktree { idx: wt_idx, .. }) => {
                    let wt = self
                        .state
                        .data
                        .worktrees
                        .get(wt_idx)
                        .ok_or_else(|| "No worktree selected".to_string())?
                        .clone();
                    self.worktree_picker_target(&wt).ok_or_else(|| {
                        WorkflowTargetError::Status("Repo not found for this worktree".to_string())
                    })
                }
                None => Err(WorkflowTargetError::Status("No item selected".to_string())),
            }
        } else if self.state.view == View::WorkflowRunDetail {
            let run = self
                .state
                .selected_workflow_run_id
                .as_ref()
                .and_then(|id| self.state.data.workflow_runs.iter().find(|r| &r.id == id))
                .ok_or_else(|| "No workflow run selected".to_string())?
                .clone();
            self.workflow_run_picker_target(&run).ok_or_else(|| {
                WorkflowTargetError::Status(
                    "Cannot determine repo for this workflow run".to_string(),
                )
            })
        } else if self.state.view == View::RepoDetail
            && self.state.repo_detail_focus == RepoDetailFocus::Tickets
        {
            let ticket = self
                .state
                .filtered_detail_tickets
                .get(self.state.detail_ticket_index)
                .ok_or_else(|| "No ticket selected".to_string())?
                .clone();
            let repo_path = self
                .state
                .data
                .repos
                .iter()
                .find(|r| r.id == ticket.repo_id)
                .map(|r| r.local_path.clone())
                .ok_or_else(|| {
                    WorkflowTargetError::Modal(
                        "Cannot run workflow: ticket's repository is not registered in Conductor."
                            .to_string(),
                    )
                })?;
            Ok(WorkflowPickerTarget::Ticket {
                ticket_id: ticket.id.clone(),
                ticket_title: ticket.title.clone(),
                ticket_url: ticket.url.clone(),
                repo_path,
                repo_id: ticket.repo_id.clone(),
            })
        } else {
            Err(WorkflowTargetError::Status(
                "No valid target for workflow in this context".to_string(),
            ))
        }
    }

    /// Open a workflow picker appropriate for the current context.
    pub(super) fn handle_pick_workflow(&mut self) {
        use crate::state::WorkflowPickerTarget;

        let target = match self.resolve_workflow_target() {
            Ok(t) => t,
            Err(WorkflowTargetError::Status(msg)) => {
                self.state.status_message = Some(msg);
                return;
            }
            Err(WorkflowTargetError::Modal(msg)) => {
                self.state.modal = Modal::Error { message: msg };
                return;
            }
        };

        // Targets that require background disk I/O: spawn and return early.
        match &target {
            WorkflowPickerTarget::Ticket {
                repo_path, repo_id, ..
            }
            | WorkflowPickerTarget::Repo {
                repo_path, repo_id, ..
            } => {
                let rp = repo_path.clone();
                let rid = repo_id.clone();
                let wt_paths: Vec<String> = self
                    .state
                    .data
                    .worktrees
                    .iter()
                    .filter(|w| w.repo_id == rid)
                    .map(|w| w.path.clone())
                    .collect();
                self.spawn_load_picker_defs(target, rp, wt_paths);
                return;
            }
            WorkflowPickerTarget::WorkflowRun {
                repo_path,
                worktree_path,
                ..
            } => {
                let rp = repo_path.clone();
                let wt_paths: Vec<String> = worktree_path.iter().cloned().collect();
                self.spawn_load_picker_defs(target, rp, wt_paths);
                return;
            }
            _ => {}
        }

        // Filter workflow defs based on target type (in-memory, no I/O)
        let filter = target.target_filter();
        let defs: Vec<conductor_core::workflow::WorkflowDef> = self
            .state
            .data
            .workflow_defs
            .iter()
            .filter(|d| d.targets.iter().any(|t| t == filter))
            .cloned()
            .collect();

        if defs.is_empty() {
            self.state.modal = Modal::Error {
                message: format!(
                    "No {filter}-compatible workflows found.\nAdd targets: [{filter}] to a workflow definition."
                ),
            };
            return;
        }

        let items = insert_group_headers(defs);
        let selected = items.iter().position(|i| i.is_selectable()).unwrap_or(0);
        self.state.modal = Modal::WorkflowPicker {
            target,
            items,
            selected,
            scroll_offset: 0,
        };
    }

    /// Spawn a background thread to load workflow defs from disk for the picker.
    ///
    /// `worktree_paths` lists the filesystem paths of all relevant worktrees for
    /// the target repo. When non-empty the loader applies the same multi-worktree
    /// scan used by the background poller: iterate worktrees in order, call
    /// `list_defs(wt_path, repo_path)` per worktree (which merges repo + worktree,
    /// with worktree winning on conflicts), and deduplicate by name (first-seen
    /// wins across worktrees). Falls back to a repo-only load when the list is empty.
    fn spawn_load_picker_defs(
        &mut self,
        target: crate::state::WorkflowPickerTarget,
        repo_path: String,
        worktree_paths: Vec<String>,
    ) {
        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        self.state.modal = Modal::Progress {
            message: "Loading workflows…".into(),
        };
        self.state.loading_workflow_picker_defs = true;
        std::thread::spawn(move || {
            let filter = target.target_filter();

            let load_result: conductor_core::error::Result<
                Vec<conductor_core::workflow::WorkflowDef>,
            > = (|| {
                use std::collections::HashSet;
                let mut seen: HashSet<String> = HashSet::new();
                let mut all_defs = Vec::new();

                for wt_path in &worktree_paths {
                    let (defs, _warnings) =
                        conductor_core::workflow::list_defs(wt_path, &repo_path)?;
                    for def in defs {
                        if seen.insert(def.name.clone()) {
                            all_defs.push(def);
                        }
                    }
                }

                // Fallback: no worktrees provided (or none had defs) → repo-only load.
                if all_defs.is_empty() {
                    let (defs, _warnings) = conductor_core::workflow::list_defs("", &repo_path)?;
                    all_defs = defs;
                }

                Ok(all_defs)
            })();

            match load_result {
                Ok(all_defs) => {
                    let defs = all_defs
                        .into_iter()
                        .filter(|d| d.targets.iter().any(|t| t == filter))
                        .collect();
                    let _ = tx.send(Action::WorkflowPickerDefsLoaded {
                        target,
                        defs,
                        error: None,
                    });
                }
                Err(e) => {
                    let _ = tx.send(Action::WorkflowPickerDefsLoaded {
                        target,
                        defs: vec![],
                        error: Some(e.to_string()),
                    });
                }
            }
        });
    }

    /// Handle background result: workflow defs loaded for a picker.
    pub(super) fn handle_workflow_picker_defs_loaded(
        &mut self,
        target: crate::state::WorkflowPickerTarget,
        defs: Vec<conductor_core::workflow::WorkflowDef>,
        error: Option<String>,
    ) {
        // Guard against race condition: if we're not expecting picker defs
        // (e.g. user navigated away), silently discard.
        if !self.state.loading_workflow_picker_defs {
            return;
        }
        self.state.loading_workflow_picker_defs = false;

        // Surface I/O errors instead of silently showing "no workflows found".
        if let Some(err_msg) = error {
            self.state.modal = Modal::Error {
                message: format!("Failed to load workflow definitions: {err_msg}"),
            };
            return;
        }

        if defs.is_empty() {
            let kind = match &target {
                crate::state::WorkflowPickerTarget::Pr { .. } => "PR",
                crate::state::WorkflowPickerTarget::Worktree { .. } => "worktree",
                crate::state::WorkflowPickerTarget::PostCreate { .. } => "post-create",
                crate::state::WorkflowPickerTarget::Ticket { .. } => "ticket",
                crate::state::WorkflowPickerTarget::Repo { .. } => "repo",
                crate::state::WorkflowPickerTarget::WorkflowRun { .. } => "workflow_run",
            };
            self.state.modal = Modal::Error {
                message: format!(
                    "No {kind}-compatible workflows found.\nAdd targets: [{kind}] to a workflow definition."
                ),
            };
            return;
        }

        let items = insert_group_headers(defs);
        let selected = items.iter().position(|i| i.is_selectable()).unwrap_or(0);
        self.state.modal = Modal::WorkflowPicker {
            target,
            items,
            selected,
            scroll_offset: 0,
        };
    }

    /// Handle background result: worktree-scoped workflow defs reloaded.
    pub(super) fn handle_workflow_defs_reloaded(
        &mut self,
        defs: Vec<conductor_core::workflow::WorkflowDef>,
        warnings: Vec<conductor_core::workflow::WorkflowWarning>,
    ) {
        let mut defs = defs;
        defs.sort_by(|a, b| {
            let ka = (
                if a.group.is_none() { 1u8 } else { 0u8 },
                a.group.as_deref().unwrap_or(""),
                a.name.as_str(),
            );
            let kb = (
                if b.group.is_none() { 1u8 } else { 0u8 },
                b.group.as_deref().unwrap_or(""),
                b.name.as_str(),
            );
            ka.cmp(&kb)
        });
        self.state.data.workflow_defs = defs;
        if let Some(msg) = workflow_parse_warning_message(&warnings) {
            self.state.status_message = Some(msg);
        }
    }

    /// Confirm the workflow selection from the generic WorkflowPicker modal.
    pub(super) fn handle_workflow_picker_confirm(&mut self) {
        use crate::state::{WorkflowPickerItem, WorkflowPickerTarget};

        let (target, item) = if let Modal::WorkflowPicker {
            ref target,
            ref items,
            selected,
            ..
        } = self.state.modal
        {
            let item = match items.get(selected) {
                Some(i) => i.clone(),
                None => return,
            };
            (target.clone(), item)
        } else {
            return;
        };

        // Headers are non-selectable: ignore Enter presses on them.
        if matches!(item, WorkflowPickerItem::Header(_)) {
            return;
        }

        self.state.modal = Modal::None;

        match item {
            WorkflowPickerItem::Header(_) => {
                unreachable!("Header items are non-selectable and guarded above")
            }
            WorkflowPickerItem::Workflow(def) => {
                let mut prefill = std::collections::HashMap::new();
                match &target {
                    WorkflowPickerTarget::Worktree {
                        ref worktree_id, ..
                    } => {
                        if let Some(wt) = self
                            .state
                            .data
                            .worktrees
                            .iter()
                            .find(|w| &w.id == worktree_id)
                        {
                            if let Some(tid) = &wt.ticket_id {
                                prefill.insert("ticket_id".to_string(), tid.clone());
                            }
                        }
                    }
                    WorkflowPickerTarget::PostCreate { ref ticket_id, .. } => {
                        prefill.insert("ticket_id".to_string(), ticket_id.clone());
                    }
                    WorkflowPickerTarget::WorkflowRun {
                        ref workflow_run_id,
                        ..
                    } => {
                        prefill.insert("workflow_run_id".to_string(), workflow_run_id.clone());
                    }
                    WorkflowPickerTarget::Ticket { ref ticket_id, .. } => {
                        prefill.insert("ticket_id".to_string(), ticket_id.clone());
                    }
                    _ => {}
                }
                self.show_workflow_inputs_or_run(target, def, prefill);
            }
            WorkflowPickerItem::StartAgent => {
                if let WorkflowPickerTarget::PostCreate {
                    worktree_id,
                    worktree_path,
                    worktree_slug,
                    ticket_id,
                    ..
                } = target
                {
                    self.show_agent_prompt_for_ticket(
                        worktree_id,
                        worktree_path,
                        worktree_slug,
                        ticket_id,
                    );
                }
            }
            WorkflowPickerItem::Skip => {
                // No-op — modal already dismissed
            }
        }
    }

    pub(super) fn handle_run_workflow(&mut self) {
        use crate::state::WorkflowPickerTarget;

        // Resolve target using the consolidated method
        let target = match self.resolve_workflow_target() {
            Ok(t) => t,
            Err(WorkflowTargetError::Status(msg)) => {
                self.state.status_message = Some(msg);
                return;
            }
            Err(WorkflowTargetError::Modal(msg)) => {
                self.state.modal = Modal::Error { message: msg };
                return;
            }
        };

        // For WorkflowRun targets, look up the workflow def by name from the
        // run rather than using the currently-highlighted index, which may
        // point to an unrelated workflow.
        let def = if let WorkflowPickerTarget::WorkflowRun {
            ref workflow_name, ..
        } = target
        {
            match self
                .state
                .data
                .workflow_defs
                .iter()
                .find(|d| &d.name == workflow_name)
            {
                Some(d) => d.clone(),
                None => {
                    self.state.status_message =
                        Some(format!("Workflow definition '{}' not found", workflow_name));
                    return;
                }
            }
        } else {
            match self.state.selected_list_workflow_def() {
                Some((_, d)) => d.clone(),
                None => {
                    self.state.status_message = Some("No workflow definition selected".to_string());
                    return;
                }
            }
        };

        // Block if a workflow run is already active on the target worktree
        if let WorkflowPickerTarget::Worktree {
            ref worktree_id, ..
        } = target
        {
            match conductor_core::workflow::get_active_run_for_worktree(&self.conn, worktree_id) {
                Ok(Some(active)) => {
                    self.state.status_message = Some(format!(
                        "Workflow '{}' is already running — cancel it before starting another",
                        active.display_name()
                    ));
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    self.state.status_message =
                        Some(format!("Failed to check active workflow run: {e}"));
                    return;
                }
            }
        }

        let mut prefill = std::collections::HashMap::new();
        if let WorkflowPickerTarget::Worktree {
            ref worktree_id, ..
        } = target
        {
            if let Some(wt) = self
                .state
                .data
                .worktrees
                .iter()
                .find(|w| &w.id == worktree_id)
            {
                if let Some(tid) = &wt.ticket_id {
                    prefill.insert("ticket_id".to_string(), tid.clone());
                }
            }
        } else if let WorkflowPickerTarget::WorkflowRun {
            ref workflow_run_id,
            ..
        } = target
        {
            prefill.insert("workflow_run_id".to_string(), workflow_run_id.clone());
        } else if let WorkflowPickerTarget::Ticket { ref ticket_id, .. } = target {
            prefill.insert("ticket_id".to_string(), ticket_id.clone());
        }

        self.show_workflow_inputs_or_run(target, def, prefill);
    }

    /// Show the input form if the workflow declares inputs, otherwise dispatch immediately.
    /// This is the shared entry point from both `handle_workflow_picker_confirm` and
    /// `handle_pr_workflow_picker_confirm`.
    pub(super) fn show_workflow_inputs_or_run(
        &mut self,
        target: crate::state::WorkflowPickerTarget,
        def: conductor_core::workflow::WorkflowDef,
        prefill: std::collections::HashMap<String, String>,
    ) {
        if !def.inputs.is_empty() {
            let mut fields = build_form_fields(&def.inputs);
            for field in &mut fields {
                if let Some(v) = prefill.get(&field.label) {
                    field.value = v.clone();
                    field.manually_edited = true;
                }
            }
            // Mark engine-injected fields as readonly when they have been pre-populated
            for field in &mut fields {
                if conductor_core::workflow::injected_variable_keys()
                    .contains(&field.label.as_str())
                    && !field.value.is_empty()
                {
                    field.readonly = true;
                    field.manually_edited = false;
                }
            }
            // Start cursor on the first editable field (or 0 as fallback)
            let first_editable = fields.iter().position(|f| !f.readonly).unwrap_or(0);
            self.state.modal = Modal::Form {
                title: format!("Inputs for '{}'", def.name),
                fields,
                active_field: first_editable,
                on_submit: crate::state::FormAction::RunWorkflow(Box::new(
                    crate::state::RunWorkflowAction {
                        target,
                        workflow_def: def,
                    },
                )),
            };
        } else {
            self.submit_run_workflow_with_inputs(prefill, target, def);
        }
    }

    pub(super) fn submit_run_workflow_with_inputs(
        &mut self,
        inputs: std::collections::HashMap<String, String>,
        target: crate::state::WorkflowPickerTarget,
        def: conductor_core::workflow::WorkflowDef,
    ) {
        use crate::state::WorkflowPickerTarget;

        // Active-run check must happen before showing the model picker
        match &target {
            WorkflowPickerTarget::Worktree {
                ref worktree_id, ..
            }
            | WorkflowPickerTarget::PostCreate {
                ref worktree_id, ..
            } if self.active_run_blocks_dispatch(worktree_id) => {
                return;
            }
            _ => {}
        }

        // Resolve the effective model from the per-worktree → per-repo → global config chain
        let (effective_default, effective_source) = match &target {
            WorkflowPickerTarget::Worktree { worktree_id, .. }
            | WorkflowPickerTarget::PostCreate { worktree_id, .. } => {
                self.resolve_model_for_worktree(worktree_id)
            }
            _ => match self.config.general.model.clone() {
                Some(m) => (Some(m), "global config".to_string()),
                None => (None, "not set".to_string()),
            },
        };

        let runtime_sections = crate::app::input_handling::build_runtime_sections(&self.config);

        self.state.modal = Modal::ModelPicker {
            context_label: format!("workflow: {}", def.name),
            effective_default,
            effective_source,
            selected: 0, // "Default" row pre-selected
            runtime_sections,
            suggested: None,
            allow_default: true,
            on_submit: crate::state::InputAction::WorkflowModelOverride {
                action: Box::new(crate::state::RunWorkflowAction {
                    target,
                    workflow_def: def,
                }),
                inputs,
                // Filled in at picker submit time from the selected runtime
                // section. Constructed `None` here because the picker has not
                // yet been shown.
                runtime: None,
            },
        };
    }

    /// Dispatch a workflow to the appropriate spawn function based on the target type.
    /// Called from the WorkflowModelOverride input handler after the model picker is submitted.
    pub(super) fn do_dispatch_workflow(
        &mut self,
        target: crate::state::WorkflowPickerTarget,
        def: conductor_core::workflow::WorkflowDef,
        inputs: std::collections::HashMap<String, String>,
        model: Option<String>,
        runtime: Option<String>,
    ) {
        use crate::state::WorkflowPickerTarget;

        match target {
            WorkflowPickerTarget::PostCreate {
                worktree_id,
                worktree_path,
                repo_path,
                ..
            }
            | WorkflowPickerTarget::Worktree {
                worktree_id,
                worktree_path,
                repo_path,
            } => {
                // Re-check active run at dispatch time to close the race window between
                // the model picker being shown and the user submitting their selection.
                if self.active_run_blocks_dispatch(&worktree_id) {
                    return;
                }

                // Try the in-memory cache first.  If the worktree was just
                // created and the background refresh hasn't fired yet, the
                // cache will miss and we fall back to a direct DB query so
                // that target_label is never stored as an empty string.
                let (wt_target_label, wt_ticket_id) = self
                    .state
                    .data
                    .worktrees
                    .iter()
                    .find(|w| w.id == worktree_id)
                    .and_then(|w| {
                        self.state
                            .data
                            .repos
                            .iter()
                            .find(|r| r.id == w.repo_id)
                            .map(|r| (Some(format!("{}/{}", r.slug, w.slug)), w.ticket_id.clone()))
                    })
                    .unwrap_or_else(|| {
                        // Cache miss — go through the managed layer rather than raw SQL,
                        // reusing the App's existing `conn` and `config` rather than reopening.
                        use conductor_core::repo::RepoManager;
                        let label = (|| -> Option<WorktreeLabelParts> {
                            let wt = WorktreeManager::new(&self.conn, &self.config)
                                .get_by_id(&worktree_id)
                                .ok()?;
                            let repo = RepoManager::new(&self.conn, &self.config)
                                .get_by_id(&wt.repo_id)
                                .ok()?;
                            Some((Some(format!("{}/{}", repo.slug, wt.slug)), wt.ticket_id))
                        })();
                        if label.is_none() {
                            tracing::warn!(
                                worktree_id = %worktree_id,
                                "label resolution fell through on cache-miss DB lookup; dispatching workflow with empty target_label"
                            );
                        }
                        label.unwrap_or((None, None))
                    });
                // Fall back to inputs["ticket_id"] when the worktree's in-memory state
                // hasn't been refreshed yet (e.g. post-create flow).
                let ticket_id = wt_ticket_id.or_else(|| inputs.get("ticket_id").cloned());
                self.spawn_workflow_in_background(SpawnWorkflowParams {
                    def,
                    worktree_id: Some(worktree_id),
                    worktree_path: Some(worktree_path),
                    repo_path,
                    ticket_id,
                    inputs,
                    target_label: wt_target_label,
                    model,
                    runtime,
                    repo_id: None,
                    extra_plugin_dirs: vec![],
                });
            }
            WorkflowPickerTarget::Pr { pr_number, .. } => {
                let remote_url = match self
                    .state
                    .selected_repo_id
                    .as_ref()
                    .and_then(|id| self.state.data.repos.iter().find(|r| &r.id == id))
                    .map(|r| r.remote_url.clone())
                {
                    Some(url) => url,
                    None => {
                        self.state.modal = Modal::Error {
                            message: "No repo selected".to_string(),
                        };
                        return;
                    }
                };
                let (owner, repo) = match conductor_core::github::parse_github_remote(&remote_url) {
                    Some(pair) => pair,
                    None => {
                        self.state.modal = Modal::Error {
                            message: format!(
                                "Could not parse GitHub owner/repo from remote URL: {remote_url}"
                            ),
                        };
                        return;
                    }
                };
                let pr_ref = conductor_core::workflow_ephemeral::PrRef {
                    owner,
                    repo,
                    number: pr_number as u64,
                };
                self.spawn_pr_workflow_in_background(pr_ref, def, inputs, model, runtime);
            }
            WorkflowPickerTarget::Ticket {
                ticket_id,
                ticket_title,
                repo_id,
                repo_path,
                ..
            } => {
                // Feature resolution happens off-thread inside spawn_ticket_workflow_in_background.
                let extra_dirs = self.worktree_conductor_dirs(&repo_id);
                self.spawn_ticket_workflow_in_background(SpawnWorkflowParams {
                    def,
                    ticket_id: Some(ticket_id),
                    repo_id: Some(repo_id),
                    repo_path,
                    target_label: Some(ticket_title),
                    inputs,
                    model,
                    runtime,
                    extra_plugin_dirs: extra_dirs,
                    worktree_id: None,
                    worktree_path: None,
                });
            }
            WorkflowPickerTarget::Repo {
                repo_id,
                repo_path,
                repo_name,
            } => {
                let extra_dirs = self.worktree_conductor_dirs(&repo_id);
                self.spawn_repo_workflow_in_background(SpawnWorkflowParams {
                    def,
                    repo_id: Some(repo_id),
                    repo_path,
                    target_label: Some(repo_name),
                    inputs,
                    model,
                    runtime,
                    extra_plugin_dirs: extra_dirs,
                    worktree_id: None,
                    worktree_path: None,
                    ticket_id: None,
                });
            }
            WorkflowPickerTarget::WorkflowRun {
                workflow_run_id,
                worktree_id,
                worktree_path,
                repo_path,
                ..
            } => {
                let mut run_inputs = inputs;
                run_inputs.insert("workflow_run_id".to_string(), workflow_run_id.clone());
                let working_dir = worktree_path.unwrap_or_else(|| repo_path.clone());
                if let Some(wt_id) = worktree_id {
                    let ticket_id = self
                        .state
                        .data
                        .worktrees
                        .iter()
                        .find(|w| w.id == wt_id)
                        .and_then(|w| w.ticket_id.clone());
                    self.spawn_workflow_in_background(SpawnWorkflowParams {
                        def,
                        worktree_id: Some(wt_id),
                        worktree_path: Some(working_dir),
                        repo_path,
                        ticket_id,
                        inputs: run_inputs,
                        target_label: Some(format!("workflow_run:{workflow_run_id}")),
                        model,
                        runtime,
                        repo_id: None,
                        extra_plugin_dirs: vec![],
                    });
                } else {
                    self.spawn_workflow_run_target_in_background(
                        def,
                        repo_path,
                        run_inputs,
                        workflow_run_id,
                        model,
                        runtime,
                    );
                }
            }
        }
    }

    /// Spawn a workflow execution in a background thread, reporting result via bg_tx.
    pub(super) fn spawn_workflow_in_background(&mut self, p: SpawnWorkflowParams) {
        let SpawnWorkflowParams {
            def,
            worktree_id,
            worktree_path,
            repo_path,
            ticket_id,
            inputs,
            target_label,
            model,
            runtime,
            ..
        } = p;
        let config = self.config.clone();
        let bg_tx = self.bg_tx.clone();
        let workflow_display_name = def.display_name().to_string();
        let shutdown = Arc::clone(&self.workflow_shutdown);

        let handle = std::thread::spawn(move || {
            use conductor_core::workflow::{
                execute_workflow_standalone, WorkflowExecConfig, WorkflowExecStandalone,
            };

            let working_dir = match worktree_path {
                Some(p) => p,
                None => {
                    if let Some(ref tx) = bg_tx {
                        tx.send(crate::action::Action::BackgroundError {
                            message: "Cannot run workflow: worktree path is not set".to_string(),
                        });
                    }
                    return;
                }
            };

            let params = WorkflowExecStandalone {
                usage_admission: conductor_core::workflow::UsageAdmission::Check { force: false },
                worktree_id,
                ticket_id,
                model,
                runtime,
                inputs,
                target_label,
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                ..WorkflowExecStandalone::new(
                    config,
                    def.clone(),
                    working_dir,
                    repo_path,
                    WorkflowExecConfig {
                        shutdown: Some(shutdown),
                        ..WorkflowExecConfig::default()
                    },
                )
            };

            let result = execute_workflow_standalone(&params);

            send_workflow_result(&bg_tx, def.display_name(), None, result);
        });

        self.workflow_threads.push(handle);
        self.state.status_message = Some(format!("Starting workflow '{workflow_display_name}'…"));
    }

    pub(super) fn spawn_ticket_workflow_in_background(&mut self, p: SpawnWorkflowParams) {
        let SpawnWorkflowParams {
            def,
            ticket_id,
            repo_id,
            repo_path,
            target_label,
            inputs,
            model,
            runtime,
            extra_plugin_dirs,
            ..
        } = p;
        let config = self.config.clone();
        let bg_tx = self.bg_tx.clone();
        let workflow_display_name = def.display_name().to_string();
        let shutdown = Arc::clone(&self.workflow_shutdown);

        let handle = std::thread::spawn(move || {
            use conductor_core::workflow::{
                execute_workflow_standalone, WorkflowExecConfig, WorkflowExecStandalone,
            };

            let working_dir = repo_path.clone();

            let params = WorkflowExecStandalone {
                usage_admission: conductor_core::workflow::UsageAdmission::Check { force: false },
                ticket_id,
                repo_id,
                model,
                runtime,
                inputs,
                target_label,
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                extra_plugin_dirs,
                ..WorkflowExecStandalone::new(
                    config,
                    def.clone(),
                    working_dir,
                    repo_path,
                    WorkflowExecConfig {
                        shutdown: Some(shutdown),
                        ..WorkflowExecConfig::default()
                    },
                )
            };

            let result = execute_workflow_standalone(&params);

            send_workflow_result(&bg_tx, def.display_name(), None, result);
        });

        self.workflow_threads.push(handle);
        self.state.status_message = Some(format!(
            "Starting workflow '{workflow_display_name}' on ticket…"
        ));
    }

    pub(super) fn spawn_repo_workflow_in_background(&mut self, p: SpawnWorkflowParams) {
        let SpawnWorkflowParams {
            def,
            repo_id,
            repo_path,
            target_label,
            inputs,
            model,
            runtime,
            extra_plugin_dirs,
            ..
        } = p;
        let config = self.config.clone();
        let bg_tx = self.bg_tx.clone();
        let workflow_display_name = def.display_name().to_string();
        let shutdown = Arc::clone(&self.workflow_shutdown);

        let handle = std::thread::spawn(move || {
            use conductor_core::workflow::{
                execute_workflow_standalone, WorkflowExecConfig, WorkflowExecStandalone,
            };

            let params = WorkflowExecStandalone {
                usage_admission: conductor_core::workflow::UsageAdmission::Check { force: false },
                repo_id,
                model,
                runtime,
                inputs,
                target_label,
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                extra_plugin_dirs,
                ..WorkflowExecStandalone::new(
                    config,
                    def.clone(),
                    repo_path.clone(),
                    repo_path,
                    WorkflowExecConfig {
                        shutdown: Some(shutdown),
                        ..WorkflowExecConfig::default()
                    },
                )
            };

            let result = execute_workflow_standalone(&params);

            send_workflow_result(&bg_tx, def.display_name(), None, result);
        });

        self.workflow_threads.push(handle);
        self.state.status_message = Some(format!(
            "Starting workflow '{workflow_display_name}' on repo…"
        ));
    }

    pub(super) fn spawn_workflow_run_target_in_background(
        &mut self,
        def: conductor_core::workflow::WorkflowDef,
        repo_path: String,
        inputs: std::collections::HashMap<String, String>,
        target_label: String,
        model: Option<String>,
        runtime: Option<String>,
    ) {
        let config = self.config.clone();
        let bg_tx = self.bg_tx.clone();
        let workflow_display_name = def.display_name().to_string();
        let shutdown = Arc::clone(&self.workflow_shutdown);

        let handle = std::thread::spawn(move || {
            use conductor_core::workflow::{
                execute_workflow_standalone, WorkflowExecConfig, WorkflowExecStandalone,
            };

            let params = WorkflowExecStandalone {
                usage_admission: conductor_core::workflow::UsageAdmission::Check { force: false },
                model,
                runtime,
                inputs,
                target_label: Some(target_label),
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                ..WorkflowExecStandalone::new(
                    config,
                    def.clone(),
                    repo_path.clone(),
                    repo_path,
                    WorkflowExecConfig {
                        shutdown: Some(shutdown),
                        ..WorkflowExecConfig::default()
                    },
                )
            };

            let result = execute_workflow_standalone(&params);

            send_workflow_result(&bg_tx, def.display_name(), None, result);
        });

        self.workflow_threads.push(handle);
        self.state.status_message = Some(format!(
            "Starting workflow '{workflow_display_name}' on workflow run…"
        ));
    }

    pub(super) fn handle_run_pr_workflow(&mut self) {
        let pr = match self
            .state
            .filtered_detail_prs
            .get(self.state.detail_pr_index)
        {
            Some(pr) => pr.clone(),
            None => {
                self.state.status_message = Some("No PR selected".to_string());
                return;
            }
        };

        // Load defs directly from the selected repo's local path so the PR workflow
        // picker works even when no worktrees are registered (the background poller
        // only scans worktrees, leaving workflow_defs empty in that case).
        let repo_local_path = self
            .state
            .selected_repo_id
            .as_ref()
            .and_then(|id| self.state.data.repos.iter().find(|r| &r.id == id))
            .map(|r| r.local_path.clone());

        if let Some(rp) = repo_local_path {
            let target = crate::state::WorkflowPickerTarget::Pr {
                pr_number: pr.number,
                pr_title: pr.title.clone(),
            };
            let wt_paths: Vec<String> = self
                .state
                .selected_repo_id
                .as_ref()
                .map(|rid| {
                    self.state
                        .data
                        .worktrees
                        .iter()
                        .filter(|w| &w.repo_id == rid)
                        .map(|w| w.path.clone())
                        .collect()
                })
                .unwrap_or_default();
            self.spawn_load_picker_defs(target, rp, wt_paths);
        } else {
            let pr_defs: Vec<conductor_core::workflow::WorkflowDef> = self
                .state
                .data
                .workflow_defs
                .iter()
                .filter(|d| d.targets.iter().any(|t| t == "pr"))
                .cloned()
                .collect();

            if pr_defs.is_empty() {
                self.state.modal = Modal::Error {
                    message:
                        "No PR-compatible workflows found.\nAdd targets: [pr] to a workflow definition."
                            .to_string(),
                };
                return;
            }

            self.state.modal = Modal::WorkflowPicker {
                target: crate::state::WorkflowPickerTarget::Pr {
                    pr_number: pr.number,
                    pr_title: pr.title.clone(),
                },
                items: pr_defs
                    .into_iter()
                    .map(crate::state::WorkflowPickerItem::Workflow)
                    .collect(),
                selected: 0,
                scroll_offset: 0,
            };
        }
    }

    /// Spawn an ephemeral PR workflow execution in a background thread.
    pub(super) fn spawn_pr_workflow_in_background(
        &mut self,
        pr_ref: conductor_core::workflow_ephemeral::PrRef,
        def: conductor_core::workflow::WorkflowDef,
        inputs: std::collections::HashMap<String, String>,
        model: Option<String>,
        runtime: Option<String>,
    ) {
        let config = self.config.clone();
        let bg_tx = self.bg_tx.clone();
        let workflow_display_name = def.display_name().to_string();
        let pr_label = format!("{}#{}", pr_ref.repo_slug(), pr_ref.number);
        let shutdown = Arc::clone(&self.workflow_shutdown);

        self.state.status_message = Some(format!(
            "Starting workflow '{workflow_display_name}' on {pr_label}…"
        ));

        let handle = std::thread::spawn(move || {
            use conductor_core::workflow::WorkflowExecConfig;
            use conductor_core::workflow_ephemeral::run_workflow_on_pr;

            let exec_config = WorkflowExecConfig {
                shutdown: Some(shutdown),
                ..WorkflowExecConfig::default()
            };

            let result = run_workflow_on_pr(
                &config,
                &pr_ref,
                &def.name,
                model.as_deref(),
                runtime.as_deref(),
                exec_config,
                inputs,
                false,
                conductor_core::workflow::resolve_conductor_bin_dir(),
                conductor_core::workflow::UsageAdmission::Check { force: false },
            );

            send_workflow_result(&bg_tx, &workflow_display_name, Some(&pr_label), result);
        });

        self.workflow_threads.push(handle);
    }

    pub(super) fn handle_resume_workflow(&mut self) {
        let run = match self
            .state
            .selected_workflow_run_id
            .as_ref()
            .and_then(|id| self.state.data.workflow_runs.iter().find(|r| &r.id == id))
        {
            Some(r) => r.clone(),
            None => {
                self.state.status_message = Some("No workflow run selected".to_string());
                return;
            }
        };

        if let Err(e) =
            conductor_core::workflow::validate_resume_preconditions(&run.status, false, None)
        {
            self.state.status_message = Some(e.to_string());
            return;
        }

        self.state.modal = Modal::Confirm {
            title: "Resume Workflow".to_string(),
            message: format!("Resume workflow run '{}'?", run.display_name()),
            on_confirm: ConfirmAction::ResumeWorkflow {
                workflow_run_id: run.id.clone(),
            },
        };
    }

    pub(super) fn handle_resume_worktree_workflow(&mut self) {
        let worktree_id = match self.state.selected_worktree_id.as_deref() {
            Some(id) => id.to_string(),
            None => return,
        };

        let run = match self
            .state
            .data
            .latest_workflow_runs_by_worktree
            .get(&worktree_id)
            .cloned()
        {
            Some(r) => r,
            None => {
                self.state.status_message = Some("No workflow runs for this worktree".to_string());
                return;
            }
        };

        if let Err(e) =
            conductor_core::workflow::validate_resume_preconditions(&run.status, false, None)
        {
            self.state.status_message = Some(format!("Cannot resume: {e}"));
            return;
        }

        self.state.modal = Modal::Confirm {
            title: "Resume Workflow".to_string(),
            message: format!("Resume workflow run '{}'?", run.display_name()),
            on_confirm: ConfirmAction::ResumeWorkflow {
                workflow_run_id: run.id.clone(),
            },
        };
    }

    pub(super) fn handle_cancel_workflow(&mut self) {
        let run = match self
            .state
            .selected_workflow_run_id
            .as_ref()
            .and_then(|id| self.state.data.workflow_runs.iter().find(|r| &r.id == id))
        {
            Some(r) => r.clone(),
            None => {
                self.state.status_message = Some("No workflow run selected".to_string());
                return;
            }
        };

        self.state.modal = Modal::Confirm {
            title: "Cancel Workflow".to_string(),
            message: format!("Cancel workflow run '{}'?", run.display_name()),
            on_confirm: ConfirmAction::CancelWorkflow {
                workflow_run_id: run.id.clone(),
            },
        };
    }

    pub(super) fn handle_approve_gate(&mut self) {
        // If we're in GateAction modal, use its data
        if let Modal::GateAction {
            ref run_id,
            ref step_id,
            ref feedback,
            ref options,
            ref selected,
            ..
        } = self.state.modal
        {
            let (run_id, step_id) = (run_id.clone(), step_id.clone());
            let fb = gate_feedback(feedback);
            // Collect checked selections (only when options are present).
            let selections: Option<Vec<String>> = if options.is_empty() {
                None
            } else {
                Some(
                    options
                        .iter()
                        .zip(selected.iter())
                        .filter_map(
                            |(opt, &checked)| if checked { Some(opt.clone()) } else { None },
                        )
                        .collect(),
                )
            };
            let context_out = selections
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(conductor_core::workflow::helpers::format_gate_selection_context);

            self.state.modal = Modal::Progress {
                message: "Approving gate…".into(),
            };

            let Some(ref tx) = self.bg_tx else { return };
            let tx = tx.clone();
            // The thread opens its own connection on the caller's database, never the real home's.
            let db_path = conductor_core::db::connection_db_path(&self.conn)
                .unwrap_or_else(conductor_core::config::db_path);
            let config = self.config.clone();

            std::thread::spawn(move || {
                let result = (|| {
                    let conn = open_bg_db(&db_path)?;
                    let answer = GateAnswer::Approve {
                        feedback: fb.as_deref(),
                        selections: selections.as_deref(),
                        context_out,
                    };
                    answer_gate(&conn, &config, &run_id, Some(&step_id), "tui-user", answer)
                        .map(|gate| gate.after)
                        .map_err(|e| e.to_string())
                })();
                let _ = tx.send(Action::GateApproveComplete { result });
            });
            return;
        }

        // Otherwise, find the waiting gate and show the GateAction modal
        if let Some(ref run_id) = self.state.selected_workflow_run_id {
            if let Ok(Some(step)) = conductor_core::workflow::find_waiting_gate(&self.conn, run_id)
            {
                // Deserialize gate_options if present.
                let options: Vec<String> = step
                    .gate_options
                    .as_deref()
                    .map(conductor_core::workflow::helpers::parse_gate_options)
                    .unwrap_or_default();
                let n = options.len();
                self.state.modal = Modal::GateAction {
                    run_id: run_id.clone(),
                    step_id: step.id.clone(),
                    gate_prompt: step.gate_prompt.unwrap_or_default(),
                    feedback: String::new(),
                    selected: vec![false; n],
                    focused_option: 0,
                    scroll_offset: 0,
                    options,
                };
            } else {
                self.state.status_message = Some("No waiting gate found".to_string());
            }
        }
    }

    pub(super) fn page_gate_prompt(&mut self, down: bool) {
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        if let Modal::GateAction {
            ref gate_prompt,
            ref feedback,
            ref options,
            ref selected,
            focused_option,
            ref mut scroll_offset,
            ..
        } = self.state.modal
        {
            let view = crate::ui::modal::GateActionView {
                gate_prompt,
                feedback,
                options,
                selected,
                focused_option,
                scroll_offset: *scroll_offset,
            };
            let area = ratatui::layout::Rect::new(0, 0, width, height);
            *scroll_offset = view.paged_offset(area, &self.state.theme, down);
        }
    }

    pub(super) fn handle_reject_gate(&mut self) {
        if let Modal::GateAction {
            ref run_id,
            ref step_id,
            ref feedback,
            ..
        } = self.state.modal
        {
            let (run_id, step_id) = (run_id.clone(), step_id.clone());
            let fb = gate_feedback(feedback);

            self.state.modal = Modal::Progress {
                message: "Rejecting gate…".into(),
            };

            let Some(ref tx) = self.bg_tx else { return };
            let tx = tx.clone();
            // The thread opens its own connection on the caller's database, never the real home's.
            let db_path = conductor_core::db::connection_db_path(&self.conn)
                .unwrap_or_else(conductor_core::config::db_path);
            let config = self.config.clone();

            std::thread::spawn(move || {
                let result = (|| {
                    let conn = open_bg_db(&db_path)?;
                    let answer = GateAnswer::Reject {
                        feedback: fb.as_deref(),
                    };
                    answer_gate(&conn, &config, &run_id, Some(&step_id), "tui-user", answer)
                        .map(|gate| gate.after)
                        .map_err(|e| e.to_string())
                })();
                let _ = tx.send(Action::GateRejectComplete { result });
            });
        }
    }

    /// Show the selected workflow definition's source file in a scrollable modal.
    pub(super) fn handle_view_workflow_def(&mut self) {
        let Some(def) = self.selected_workflow_def() else {
            self.state.status_message = Some("No workflow definition selected".to_string());
            return;
        };

        let body = match std::fs::read_to_string(&def.source_path) {
            Ok(s) => s,
            Err(e) => format!("Could not read {}: {e}", def.source_path),
        };
        let line_count = body.lines().count();
        self.state.modal = Modal::EventDetail {
            title: format!(" {} ", def.source_path),
            body,
            line_count,
            scroll_offset: 0,
            horizontal_offset: 0,
        };
    }

    /// Open the selected workflow definition's source file in $EDITOR.
    pub(super) fn handle_edit_workflow_def(&mut self) {
        let Some(def) = self.selected_workflow_def() else {
            self.state.status_message = Some("No workflow definition selected".to_string());
            return;
        };

        let editor = std::env::var("EDITOR")
            .or_else(|_| std::env::var("VISUAL"))
            .unwrap_or_else(|_| "vi".to_string());

        // Suspend the TUI, open the editor, then restore
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);

        let status = Command::new(&editor).arg(&def.source_path).status();

        let _ = crossterm::terminal::enable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen);

        match status {
            Ok(s) if s.success() => {
                self.state.status_message = Some(format!("Saved {}", def.source_path));
                // Reload defs so changes are reflected immediately
                self.reload_workflow_data();
            }
            Ok(_) => {
                self.state.status_message = Some("Editor exited with non-zero status".to_string());
            }
            Err(e) => {
                self.state.status_message = Some(format!("Could not launch {editor}: {e}"));
            }
        }
    }

    /// Return `(worktree_path, repo_local_path)` for the given worktree ID,
    /// or `None` if the worktree (or its repo) is not found in the data cache.
    pub(super) fn resolve_worktree_paths(&self, wt_id: &str) -> Option<(String, String)> {
        let wt = self.state.data.worktrees.iter().find(|w| w.id == wt_id)?;
        let repo_path = self
            .state
            .data
            .repos
            .iter()
            .find(|r| r.id == wt.repo_id)
            .map(|r| r.local_path.clone())
            .unwrap_or_default();
        let effective_path = if std::path::Path::new(&wt.path).exists() {
            wt.path.clone()
        } else {
            repo_path.clone()
        };
        Some((effective_path, repo_path))
    }

    /// Return the currently selected workflow definition, if any.
    pub(super) fn selected_workflow_def(&self) -> Option<conductor_core::workflow::WorkflowDef> {
        self.state
            .selected_list_workflow_def()
            .map(|(_, d)| d.clone())
    }

    /// Resolve a worktree to a `WorkflowPickerTarget::Worktree`, looking up the repo path from
    /// `self.state.data.repos`. Returns `None` if the repo is not found.
    pub(super) fn worktree_picker_target(
        &self,
        wt: &conductor_core::worktree::Worktree,
    ) -> Option<crate::state::WorkflowPickerTarget> {
        let repo_path = self
            .state
            .data
            .repos
            .iter()
            .find(|r| r.id == wt.repo_id)
            .map(|r| r.local_path.clone())?;
        Some(crate::state::WorkflowPickerTarget::Worktree {
            worktree_id: wt.id.clone(),
            worktree_path: wt.path.clone(),
            repo_path,
        })
    }

    /// Construct a `WorkflowPickerTarget::Repo` from a `&Repo`.
    pub(super) fn repo_picker_target(
        &self,
        repo: &conductor_core::repo::Repo,
    ) -> crate::state::WorkflowPickerTarget {
        crate::state::WorkflowPickerTarget::Repo {
            repo_id: repo.id.clone(),
            repo_path: repo.local_path.clone(),
            repo_name: repo.slug.clone(),
        }
    }

    /// Return the `.conductor` sub-path of every worktree belonging to `repo_id`.
    ///
    /// These are passed as `extra_plugin_dirs` when spawning repo/ticket-level workflows so
    /// that agents defined only in a feature-branch worktree (not yet on the primary checkout)
    /// are still discoverable.  The engine searches `<dir>/agents/<name>.md` for each entry,
    /// which matches `<worktree>/.conductor/agents/<name>.md`.
    pub(super) fn worktree_conductor_dirs(&self, repo_id: &str) -> Vec<String> {
        self.state
            .data
            .worktrees
            .iter()
            .filter(|w| w.repo_id == repo_id)
            .map(|w| {
                std::path::Path::new(&w.path)
                    .join(".conductor")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// Build a `WorkflowPickerTarget::WorkflowRun` from a `ConductorWorkflowRun`, resolving repo_path.
    pub(super) fn workflow_run_picker_target(
        &self,
        run: &conductor_core::workflow::ConductorWorkflowRun,
    ) -> Option<crate::state::WorkflowPickerTarget> {
        // Resolve repo_id: try in-memory worktrees first, then DB fallback for
        // deleted/merged worktrees, then the run's own repo_id field.
        let resolved_repo_id = if let Some(wt_id) = &run.worktree_id {
            self.state
                .data
                .worktrees
                .iter()
                .find(|w| &w.id == wt_id)
                .map(|wt| wt.repo_id.clone())
                .or_else(|| {
                    // Worktree not in memory (deleted/merged) — look up via manager.
                    WorktreeManager::new(&self.conn, &self.config)
                        .get_by_id(wt_id)
                        .ok()
                        .map(|wt| wt.repo_id)
                })
                .or(run.repo_id.clone())
        } else {
            run.repo_id.clone()
        };
        let repo_path = resolved_repo_id.as_ref().and_then(|repo_id| {
            self.state
                .data
                .repos
                .iter()
                .find(|r| &r.id == repo_id)
                .map(|r| r.local_path.clone())
        })?;
        let worktree_path = run.worktree_id.as_ref().and_then(|wt_id| {
            self.state
                .data
                .worktrees
                .iter()
                .find(|w| &w.id == wt_id)
                .map(|w| w.path.clone())
        });
        Some(crate::state::WorkflowPickerTarget::WorkflowRun {
            workflow_run_id: run.id.clone(),
            workflow_name: run.workflow_name.clone(),
            worktree_id: run.worktree_id.clone(),
            worktree_path,
            repo_path,
        })
    }

    /// Check whether a workflow is already active for `worktree_id`.
    ///
    /// Returns `true` and sets `self.state.status_message` when the check detects
    /// an active run (or fails), signalling the caller to abort the dispatch.
    /// Returns `false` when no active run is found and dispatch may proceed.
    fn active_run_blocks_dispatch(&mut self, worktree_id: &str) -> bool {
        match conductor_core::workflow::get_active_run_for_worktree(&self.conn, worktree_id) {
            Ok(Some(active)) => {
                self.state.status_message = Some(format!(
                    "Workflow '{}' is already running — cancel it before starting another",
                    active.display_name()
                ));
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.state.status_message =
                    Some(format!("Failed to check active workflow run: {e}"));
                true
            }
        }
    }

    /// Resolve the effective model for `worktree_id` using the
    /// per-worktree → per-repo → global config precedence chain.
    ///
    /// Returns `(model, source_label)` where `source_label` is one of
    /// `"worktree"`, `"repo"`, `"global config"`, or `"not set"`.
    pub(super) fn resolve_model_for_worktree(&self, worktree_id: &str) -> (Option<String>, String) {
        let wt = self
            .state
            .data
            .worktrees
            .iter()
            .find(|w| w.id == worktree_id);
        let wt_model = wt.and_then(|w| w.model.clone());
        let repo_model = wt
            .and_then(|w| self.state.data.repos.iter().find(|r| r.id == w.repo_id))
            .and_then(|r| r.model.clone());
        let is_wt = wt_model.is_some();
        let is_repo = !is_wt && repo_model.is_some();
        let model = conductor_core::models::resolve_model(
            wt_model.as_deref(),
            repo_model.as_deref(),
            self.config.general.model.as_deref(),
        );
        match model {
            Some(m) => {
                let source = if is_wt {
                    "worktree"
                } else if is_repo {
                    "repo"
                } else {
                    "global config"
                };
                (Some(m), source.to_string())
            }
            None => (None, "not set".to_string()),
        }
    }

    /// Open the template picker modal with embedded templates.
    pub(super) fn handle_pick_template(&mut self) {
        use conductor_core::workflow_template::list_embedded_templates;

        let templates = list_embedded_templates();
        if templates.is_empty() {
            self.state.modal = Modal::Error {
                message: "No workflow templates available.".to_string(),
            };
            return;
        }

        // Resolve repo context
        let (repo_slug, repo_path) = match self.selected_repo_slug_and_path() {
            Some(v) => v,
            None => {
                self.state.status_message = Some("No repo selected".to_string());
                return;
            }
        };

        // Resolve optional worktree context
        let wt_path = self
            .state
            .selected_worktree_id
            .as_ref()
            .and_then(|wt_id| self.resolve_worktree_paths(wt_id))
            .map(|(path, _)| path);

        self.state.modal = Modal::TemplatePicker {
            items: templates,
            selected: 0,
            repo_slug,
            repo_path,
            worktree_path: wt_path,
        };
    }

    /// Confirm the selected template and build the instantiation prompt off-thread.
    pub(super) fn handle_template_picker_confirm(&mut self) {
        let (template, repo_path, wt_path) = if let Modal::TemplatePicker {
            ref items,
            selected,
            ref repo_path,
            ref worktree_path,
            ..
        } = self.state.modal
        {
            if let Some(tmpl) = items.get(selected) {
                (tmpl.clone(), repo_path.clone(), worktree_path.clone())
            } else {
                return;
            }
        } else {
            return;
        };

        let Some(ref bg_tx) = self.bg_tx else {
            return;
        };
        let tx = bg_tx.clone();

        self.state.modal = Modal::Progress {
            message: "Building template prompt…".into(),
        };

        let working_dir = wt_path.unwrap_or_else(|| repo_path.clone());
        let repo_path_owned = repo_path;
        std::thread::spawn(move || {
            use conductor_core::workflow_template::{
                build_instantiation_prompt, collect_existing_workflow_names,
            };

            let existing_names = collect_existing_workflow_names(&working_dir, &repo_path_owned);
            let prompt_result =
                build_instantiation_prompt(&template, &working_dir, &existing_names);

            let _ = tx.send(Action::TemplateInstantiateReady {
                template_name: format!("{} v{}", template.metadata.name, template.metadata.version),
                suggested_filename: prompt_result.suggested_filename,
                prompt: prompt_result.prompt,
            });
        });
    }

    /// Helper: get the repo slug and local path for the selected repo.
    fn selected_repo_slug_and_path(&self) -> Option<(String, String)> {
        let repo_id = self.state.selected_repo_id.as_ref()?;
        let repo = self.state.data.repos.iter().find(|r| r.id == *repo_id)?;
        Some((repo.slug.clone(), repo.local_path.clone()))
    }

    /// Handle the `ToggleWorkflowRunDismissed` action.
    pub(super) fn handle_toggle_workflow_run_dismissed(&mut self) {
        let Some(run_id) = self.state.selected_workflow_run_id.clone() else {
            self.state.status_message = Some("No workflow run selected".to_string());
            return;
        };

        let run = match self
            .state
            .data
            .workflow_runs
            .iter()
            .find(|r| r.id == run_id)
        {
            Some(r) => r.clone(),
            None => {
                self.state.status_message = Some("Workflow run not found".to_string());
                return;
            }
        };

        if !run.status.is_terminal() {
            self.state.status_message =
                Some("Cannot dismiss an active run — cancel it first (x)".to_string());
            return;
        }

        let new_dismissed = !run.dismissed;
        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        let run_id_clone = run_id.clone();

        std::thread::spawn(move || {
            let result = (|| {
                let db_path = conductor_core::config::db_path();
                let conn =
                    conductor_core::db::open_database(&db_path).map_err(|e| e.to_string())?;
                conductor_core::workflow::set_dismissed(&conn, &run_id_clone, new_dismissed)
                    .map_err(|e| e.to_string())
            })();
            let _ = tx.send(Action::DismissComplete {
                run_id: run_id_clone,
                dismissed: new_dismissed,
                result,
            });
        });
    }

    /// Handle the `D` (DeleteWorkflowRun) action.
    ///
    /// Resolves the target run from either the detail view or the list view,
    /// guards against deleting non-terminal runs, then spawns a background thread
    /// to call `WorkflowManager::delete_run`. Sends `WorkflowDeleteComplete` when done.
    pub(super) fn handle_delete_workflow_run(&mut self) {
        // Resolve the run ID: in the detail view use the selected run; in the list
        // view use the currently highlighted row.
        let run_id = if self.state.view == View::WorkflowRunDetail {
            self.state.selected_workflow_run_id.clone()
        } else {
            self.state
                .visible_workflow_run_rows()
                .get(self.state.workflow_run_index)
                .and_then(|row| row.run_id())
                .map(str::to_owned)
        };

        let Some(run_id) = run_id else {
            self.state.status_message = Some("No workflow run selected".to_string());
            return;
        };

        // Look up the run to check its status.
        let run = match self
            .state
            .data
            .workflow_runs
            .iter()
            .find(|r| r.id == run_id)
        {
            Some(r) => r.clone(),
            None => {
                self.state.status_message = Some("Workflow run not found".to_string());
                return;
            }
        };

        // Guard: only terminal runs may be deleted.
        if !run.status.is_terminal() {
            self.state.status_message =
                Some("Cannot delete an active run — cancel it first (x)".to_string());
            return;
        }

        self.state.modal = Modal::Progress {
            message: "Deleting run…".into(),
        };

        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();

        std::thread::spawn(move || {
            let result = (|| {
                let db_path = conductor_core::config::db_path();
                let conn =
                    conductor_core::db::open_database(&db_path).map_err(|e| e.to_string())?;
                conductor_core::workflow::delete_run(&conn, &run_id).map_err(|e| e.to_string())
            })();
            let _ = tx.send(Action::WorkflowDeleteComplete { result });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use conductor_core::queue::AfterAnswer;
    use conductor_core::{config::Config, repo::Repo, worktree::Worktree};

    fn make_app() -> App {
        crate::test_support::isolate_conductor_home();
        let conn = conductor_core::test_helpers::create_test_conn();
        App::new(
            conn,
            Config::default(),
            crate::config::TuiConfig::default(),
            Theme::default(),
        )
    }

    fn make_worktree(id: &str, repo_id: &str, model: Option<&str>) -> Worktree {
        Worktree {
            id: id.to_string(),
            repo_id: repo_id.to_string(),
            slug: "feat-test".to_string(),
            branch: "feat/test".to_string(),
            path: "/tmp/wt".to_string(),
            ticket_id: None,
            status: conductor_core::worktree::WorktreeStatus::Active,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            completed_at: None,
            model: model.map(String::from),
            base_branch: None,
        }
    }

    fn make_repo(id: &str, model: Option<&str>) -> Repo {
        Repo {
            id: id.to_string(),
            slug: "test-repo".to_string(),
            local_path: "/tmp/repo".to_string(),
            remote_url: "https://github.com/test/repo.git".to_string(),
            default_branch: "main".to_string(),
            workspace_dir: "/tmp/ws".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            model: model.map(String::from),
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        }
    }

    #[test]
    fn resolve_model_worktree_level_wins_over_repo_and_global() {
        let mut app = make_app();
        app.config.general.model = Some("haiku".to_string());
        app.state.data.repos = vec![make_repo("r1", Some("sonnet"))];
        app.state.data.worktrees = vec![make_worktree("w1", "r1", Some("opus"))];
        let (model, source) = app.resolve_model_for_worktree("w1");
        assert_eq!(model.as_deref(), Some("opus"));
        assert_eq!(source, "worktree");
    }

    #[test]
    fn resolve_model_repo_level_when_no_worktree_model() {
        let mut app = make_app();
        app.config.general.model = Some("haiku".to_string());
        app.state.data.repos = vec![make_repo("r1", Some("sonnet"))];
        app.state.data.worktrees = vec![make_worktree("w1", "r1", None)];
        let (model, source) = app.resolve_model_for_worktree("w1");
        assert_eq!(model.as_deref(), Some("sonnet"));
        assert_eq!(source, "repo");
    }

    #[test]
    fn resolve_model_global_config_fallback_when_no_wt_or_repo_model() {
        let mut app = make_app();
        app.config.general.model = Some("haiku".to_string());
        app.state.data.repos = vec![make_repo("r1", None)];
        app.state.data.worktrees = vec![make_worktree("w1", "r1", None)];
        let (model, source) = app.resolve_model_for_worktree("w1");
        assert_eq!(model.as_deref(), Some("haiku"));
        assert_eq!(source, "global config");
    }

    #[test]
    fn resolve_model_not_set_when_nothing_configured() {
        let mut app = make_app();
        app.state.data.repos = vec![make_repo("r1", None)];
        app.state.data.worktrees = vec![make_worktree("w1", "r1", None)];
        let (model, source) = app.resolve_model_for_worktree("w1");
        assert!(model.is_none());
        assert_eq!(source, "not set");
    }

    #[test]
    fn resolve_model_unknown_worktree_id_returns_not_set() {
        let mut app = make_app();
        app.state.data.repos = vec![make_repo("r1", Some("opus"))];
        app.state.data.worktrees = vec![make_worktree("w1", "r1", Some("sonnet"))];
        let (model, source) = app.resolve_model_for_worktree("nonexistent");
        assert!(model.is_none());
        assert_eq!(source, "not set");
    }

    #[test]
    fn workflow_run_target_prefills_workflow_run_id_readonly() {
        use conductor_core::workflow::{InputDecl, InputType, WorkflowDef, WorkflowTrigger};

        let mut app = make_app();

        let target = crate::state::WorkflowPickerTarget::WorkflowRun {
            workflow_run_id: "run-123".into(),
            workflow_name: "test-wf".into(),
            worktree_id: None,
            worktree_path: None,
            repo_path: "/tmp/repo".into(),
        };

        let def = WorkflowDef {
            name: "test-wf".into(),
            title: None,
            description: "test".into(),
            trigger: WorkflowTrigger::Manual,
            targets: vec![],
            group: None,
            inputs: vec![InputDecl {
                name: "workflow_run_id".into(),
                required: false,
                default: None,
                description: None,
                input_type: InputType::String,
            }],
            body: vec![],
            always: vec![],
            source_path: "test.wf".into(),
            schedule: None,
        };

        let mut prefill = std::collections::HashMap::new();
        prefill.insert("workflow_run_id".to_string(), "run-123".to_string());
        app.show_workflow_inputs_or_run(target, def, prefill);

        match &app.state.modal {
            Modal::Form {
                fields,
                active_field,
                ..
            } => {
                let field = fields
                    .iter()
                    .find(|f| f.label == "workflow_run_id")
                    .unwrap();
                assert_eq!(field.value, "run-123");
                assert!(field.readonly, "workflow_run_id should be readonly");
                // active_field should not point to a readonly field
                assert!(!fields[*active_field].readonly || fields.iter().all(|f| f.readonly));
            }
            other => panic!("Expected Modal::Form, got {:?}", other),
        }
    }

    #[test]
    fn handle_defs_loaded_discards_when_not_loading() {
        let mut app = make_app();
        // loading_workflow_picker_defs is false by default — simulate a stale result arriving
        assert!(!app.state.loading_workflow_picker_defs);
        let target = crate::state::WorkflowPickerTarget::Repo {
            repo_id: "r1".into(),
            repo_path: "/tmp".into(),
            repo_name: "test".into(),
        };
        app.handle_workflow_picker_defs_loaded(target, vec![], None);
        // Modal should remain None — the result was discarded
        assert!(
            matches!(app.state.modal, Modal::None),
            "Expected Modal::None after discarding stale result, got {:?}",
            app.state.modal
        );
    }

    #[test]
    fn handle_defs_loaded_shows_error_on_io_failure() {
        let mut app = make_app();
        app.state.loading_workflow_picker_defs = true;
        let target = crate::state::WorkflowPickerTarget::Repo {
            repo_id: "r1".into(),
            repo_path: "/tmp".into(),
            repo_name: "test".into(),
        };
        app.handle_workflow_picker_defs_loaded(
            target,
            vec![],
            Some("permission denied".to_string()),
        );
        assert!(!app.state.loading_workflow_picker_defs);
        match &app.state.modal {
            Modal::Error { message } => {
                assert!(
                    message.contains("permission denied"),
                    "Error modal should contain the original error, got: {message}"
                );
            }
            other => panic!("Expected Modal::Error, got {:?}", other),
        }
    }

    // ── insert_group_headers ──────────────────────────────────────────────────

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
    fn insert_group_headers_empty_input_returns_empty() {
        let items = insert_group_headers(vec![]);
        assert!(items.is_empty());
    }

    #[test]
    fn insert_group_headers_all_ungrouped_no_headers() {
        let defs = vec![make_def("beta", None), make_def("alpha", None)];
        let items = insert_group_headers(defs);
        // No headers — all items are Workflow variants, sorted alphabetically.
        assert_eq!(items.len(), 2);
        assert!(items
            .iter()
            .all(|i| matches!(i, WorkflowPickerItem::Workflow(_))));
        assert!(matches!(&items[0], WorkflowPickerItem::Workflow(d) if d.name == "alpha"));
        assert!(matches!(&items[1], WorkflowPickerItem::Workflow(d) if d.name == "beta"));
    }

    #[test]
    fn insert_group_headers_all_grouped_inserts_headers() {
        let defs = vec![
            make_def("b-wf", Some("GroupB")),
            make_def("a-wf", Some("GroupA")),
        ];
        let items = insert_group_headers(defs);
        // GroupA comes before GroupB (alphabetical). Each group gets a Header + Workflow.
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[0], WorkflowPickerItem::Header(l) if l == "GroupA"));
        assert!(matches!(&items[1], WorkflowPickerItem::Workflow(d) if d.name == "a-wf"));
        assert!(matches!(&items[2], WorkflowPickerItem::Header(l) if l == "GroupB"));
        assert!(matches!(&items[3], WorkflowPickerItem::Workflow(d) if d.name == "b-wf"));
    }

    #[test]
    fn insert_group_headers_mixed_grouped_and_ungrouped() {
        let defs = vec![
            make_def("ungrouped-z", None),
            make_def("grouped-a", Some("G")),
            make_def("ungrouped-a", None),
        ];
        let items = insert_group_headers(defs);
        // Group "G" first (header + workflow), then ungrouped sorted alphabetically.
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[0], WorkflowPickerItem::Header(l) if l == "G"));
        assert!(matches!(&items[1], WorkflowPickerItem::Workflow(d) if d.name == "grouped-a"));
        assert!(matches!(&items[2], WorkflowPickerItem::Workflow(d) if d.name == "ungrouped-a"));
        assert!(matches!(&items[3], WorkflowPickerItem::Workflow(d) if d.name == "ungrouped-z"));
    }

    #[test]
    fn insert_group_headers_workflows_within_group_sorted() {
        let defs = vec![
            make_def("zzz", Some("G")),
            make_def("aaa", Some("G")),
            make_def("mmm", Some("G")),
        ];
        let items = insert_group_headers(defs);
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[0], WorkflowPickerItem::Header(_)));
        assert!(matches!(&items[1], WorkflowPickerItem::Workflow(d) if d.name == "aaa"));
        assert!(matches!(&items[2], WorkflowPickerItem::Workflow(d) if d.name == "mmm"));
        assert!(matches!(&items[3], WorkflowPickerItem::Workflow(d) if d.name == "zzz"));
    }

    // ── clamp_workflow_indices — WorkflowRunDetailFocus regression ────────────

    fn make_step_without_agent(id: &str) -> conductor_core::workflow::WorkflowRunStep {
        conductor_core::workflow::WorkflowRunStep {
            id: id.to_string(),
            status: conductor_core::workflow::WorkflowStepStatus::Completed,
            ..Default::default()
        }
    }

    /// Regression test: Info focus must NOT be reset to Steps on a tick where the
    /// selected step has no agent activity (this was the bug fixed in
    /// "fix: clamp_indices resets Info/Error focus to Steps on every tick").
    #[test]
    fn clamp_workflow_indices_preserves_info_focus_when_no_agent() {
        let mut app = make_app();
        app.state.data.workflow_steps = vec![make_step_without_agent("s1")];
        app.state.workflow_step_index = 0;
        app.state.workflow_run_detail_focus = WorkflowRunDetailFocus::Info;
        app.clamp_workflow_indices();
        assert_eq!(
            app.state.workflow_run_detail_focus,
            WorkflowRunDetailFocus::Info,
            "Info focus should not be reset to Steps when there is no agent"
        );
    }

    /// Regression test: Error focus must NOT be reset to Steps on a tick where the
    /// selected step has no agent activity.
    #[test]
    fn clamp_workflow_indices_preserves_error_focus_when_no_agent() {
        let mut app = make_app();
        app.state.data.workflow_steps = vec![make_step_without_agent("s1")];
        app.state.workflow_step_index = 0;
        app.state.workflow_run_detail_focus = WorkflowRunDetailFocus::Error;
        app.clamp_workflow_indices();
        assert_eq!(
            app.state.workflow_run_detail_focus,
            WorkflowRunDetailFocus::Error,
            "Error focus should not be reset to Steps when there is no agent"
        );
    }

    /// AgentActivity focus SHOULD be reset to Steps when the selected step has no agent.
    #[test]
    fn clamp_workflow_indices_resets_agent_activity_focus_when_no_agent() {
        let mut app = make_app();
        app.state.data.workflow_steps = vec![make_step_without_agent("s1")];
        app.state.workflow_step_index = 0;
        app.state.workflow_run_detail_focus = WorkflowRunDetailFocus::AgentActivity;
        app.clamp_workflow_indices();
        assert_eq!(
            app.state.workflow_run_detail_focus,
            WorkflowRunDetailFocus::Steps,
            "AgentActivity focus should be reset to Steps when there is no agent"
        );
    }

    // ── spawn_workflow_in_background: None worktree_path ─────────────────────

    /// Regression test: when `worktree_path` is `None`,
    /// `spawn_workflow_in_background` must send a `BackgroundError` and return
    /// early — it must NOT pass an empty string to `execute_workflow_standalone`.
    ///
    /// Prior to fix this used `worktree_path.unwrap_or_default()` which silently
    /// provided `""` as the working directory.
    #[test]
    fn spawn_workflow_in_background_none_worktree_path_sends_background_error() {
        use conductor_core::workflow::{WorkflowDef, WorkflowTrigger};

        let mut app = make_app();

        // Wire up a test channel so we can observe what the background thread sends.
        let (bg_tx, bg_rx) = crate::event::BackgroundSender::channel_for_test();
        app.bg_tx = Some(bg_tx);

        let def = WorkflowDef {
            name: "test-wf".into(),
            title: None,
            description: String::new(),
            trigger: WorkflowTrigger::Manual,
            targets: vec!["worktree".to_string()],
            group: None,
            inputs: vec![],
            body: vec![],
            always: vec![],
            source_path: ".conductor/workflows/test-wf.wf".into(),
            schedule: None,
        };

        app.spawn_workflow_in_background(SpawnWorkflowParams {
            def,
            worktree_id: Some("w1".into()),
            worktree_path: None, // the problematic case
            repo_path: "/tmp/repo".into(),
            ticket_id: None,
            inputs: std::collections::HashMap::new(),
            target_label: None,
            model: None,
            runtime: None,
            repo_id: None,
            extra_plugin_dirs: vec![],
        });

        // Join all background threads — must complete quickly because the None
        // worktree_path path returns early without executing any workflow.
        for handle in app.workflow_threads.drain(..) {
            handle.join().expect("background thread panicked");
        }

        // The background thread must have sent exactly one BackgroundError.
        let actions: Vec<crate::action::Action> =
            std::iter::from_fn(|| bg_rx.try_recv().ok()).collect();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                crate::action::Action::BackgroundError { message }
                    if message.contains("worktree path is not set")
            )),
            "expected a BackgroundError about missing worktree path; got: {actions:?}"
        );
    }

    /// Open the modal of a waiting gate without options, type `note`, press `submit`, and
    /// return the background result with the step's stored `status` and `gate_feedback`.
    fn submit_gate(
        note: &str,
        submit: crossterm::event::KeyEvent,
    ) -> (Action, String, Option<String>) {
        submit_gate_after(note, submit, |_| {})
    }

    /// [`submit_gate`], with `seed` run on the database first.
    fn submit_gate_after(
        note: &str,
        submit: crossterm::event::KeyEvent,
        seed: impl FnOnce(&rusqlite::Connection),
    ) -> (Action, String, Option<String>) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        crate::test_support::isolate_conductor_home();
        let dir = tempfile::tempdir().unwrap();
        let conn = conductor_core::test_helpers::open_test_db_file(&dir.path().join("test.db"));
        conductor_core::test_helpers::insert_test_wf_run(
            &conn,
            "run1",
            "iterate-pr",
            "waiting",
            None,
        );
        conductor_core::test_helpers::insert_test_wf_step(
            &conn,
            "step1",
            "run1",
            "review-gate",
            "gate",
            "waiting",
            0,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        seed(&conn);
        let mut app = App::new(
            conn,
            Config::default(),
            crate::config::TuiConfig::default(),
            Theme::default(),
        );
        let (bg_tx, bg_rx) = crate::event::BackgroundSender::channel_for_test();
        app.bg_tx = Some(bg_tx);
        app.state.modal = Modal::GateAction {
            run_id: "run1".into(),
            step_id: "step1".into(),
            gate_prompt: "Review the changes".into(),
            feedback: String::new(),
            options: vec![],
            selected: vec![],
            focused_option: 0,
            scroll_offset: 0,
        };

        for c in note.chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty());
            let action = crate::input::map_key(key, &app.state);
            app.update(action);
        }
        assert!(
            matches!(&app.state.modal, Modal::GateAction { feedback, .. } if feedback == note),
            "typing must keep the modal open with the text, got {:?}",
            app.state.modal
        );

        let action = crate::input::map_key(submit, &app.state);
        app.update(action);
        let result = bg_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected a gate result from the background thread within 5s");
        let (status, feedback) = app
            .conn
            .query_row(
                "SELECT status, gate_feedback FROM workflow_run_steps WHERE id = 'step1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (result, status, feedback)
    }

    fn ctrl_r() -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('r'),
            crossterm::event::KeyModifiers::CONTROL,
        )
    }

    #[test]
    fn reject_gate_stores_typed_feedback() {
        let note = "No, try Your own naming";
        let (result, status, feedback) = submit_gate(note, ctrl_r());
        assert!(
            matches!(
                result,
                Action::GateRejectComplete {
                    result: Ok(AfterAnswer::Continues)
                }
            ),
            "got {result:?}"
        );
        assert_eq!(status, "failed");
        assert_eq!(feedback.as_deref(), Some(note));
    }

    #[test]
    fn reject_gate_without_feedback_stores_none() {
        let (result, status, feedback) = submit_gate("", ctrl_r());
        assert!(
            matches!(
                result,
                Action::GateRejectComplete {
                    result: Ok(AfterAnswer::Continues)
                }
            ),
            "got {result:?}"
        );
        assert_eq!(status, "failed");
        assert_eq!(feedback, None);
    }

    #[test]
    fn a_gate_answer_says_when_the_run_waits_for_a_queue_slot() {
        let (result, status, _) = submit_gate_after("", ctrl_r(), |conn| {
            conductor_core::test_helpers::insert_test_repo(conn, "r1", "alpha", "/tmp/alpha");
            conductor_core::test_helpers::seed_full_queue(conn, "r1", "run1");
        });
        assert!(
            matches!(
                result,
                Action::GateRejectComplete {
                    result: Ok(AfterAnswer::WaitsForSlot)
                }
            ),
            "got {result:?}"
        );
        assert_eq!(status, "failed");

        let mut app = make_app();
        app.update(result);
        let message = app.state.status_message.clone().unwrap();
        assert!(message.starts_with("Gate rejected. "), "{message}");
        assert!(message.contains("free queue slot"), "{message}");
    }

    /// The gate in the modal is answered elsewhere and the next one opens before the submit.
    #[test]
    fn an_answer_goes_to_the_gate_the_modal_shows() {
        use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        use conductor_core::workflow::{approve_gate, get_workflow_steps, is_waiting_gate};

        crate::test_support::isolate_conductor_home();
        let dir = tempfile::tempdir().unwrap();
        let conn = conductor_core::test_helpers::open_test_db_file(&dir.path().join("test.db"));
        insert_test_wf_run(&conn, "run1", "iterate-pr", "waiting", None);
        let add_gate = |conn: &rusqlite::Connection, id: &str, position: i64| {
            insert_test_wf_step(
                conn,
                id,
                "run1",
                "review-gate",
                "gate",
                "waiting",
                position,
                "2026-01-01T00:00:00Z",
                None,
                None,
            );
        };
        add_gate(&conn, "step1", 0);
        let mut app = App::new(
            conn,
            Config::default(),
            crate::config::TuiConfig::default(),
            Theme::default(),
        );
        let (bg_tx, bg_rx) = crate::event::BackgroundSender::channel_for_test();
        app.bg_tx = Some(bg_tx);
        app.state.selected_workflow_run_id = Some("run1".into());
        app.update(Action::ApproveGate);
        assert!(
            matches!(&app.state.modal, Modal::GateAction { step_id, .. } if step_id == "step1"),
            "got {:?}",
            app.state.modal
        );

        approve_gate(&app.conn, "step1", "alice", Some("first"), None, None).unwrap();
        add_gate(&app.conn, "step2", 1);
        app.update(Action::ApproveGate);
        let result = bg_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected a gate result from the background thread within 5s");
        app.update(result);

        match &app.state.modal {
            Modal::Error { message } => {
                assert!(message.contains("already approved by alice"), "{message}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        let steps = get_workflow_steps(&app.conn, "run1").unwrap();
        assert_eq!(steps[0].gate_approved_by.as_deref(), Some("alice"));
        assert_eq!(steps[0].gate_feedback.as_deref(), Some("first"));
        assert!(is_waiting_gate(&steps[1]), "the next gate still waits");
        // The screen behind the error shows the new state.
        let shown = &app.state.data.workflow_steps;
        assert!(shown.iter().any(|s| s.id == "step2"), "{shown:?}");
    }

    #[test]
    fn approve_gate_stores_typed_feedback() {
        let enter = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::empty(),
        );
        let (result, status, feedback) = submit_gate("Nice, ship it", enter);
        assert!(
            matches!(
                result,
                Action::GateApproveComplete {
                    result: Ok(AfterAnswer::Continues)
                }
            ),
            "got {result:?}"
        );
        assert_eq!(status, "completed");
        assert_eq!(feedback.as_deref(), Some("Nice, ship it"));
    }
}
