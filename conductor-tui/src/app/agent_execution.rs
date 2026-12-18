use conductor_core::agent::{AgentManager, AgentRun, FeedbackRequest};
use conductor_core::config::AutoStartAgent;
use conductor_core::worktree::{WorktreeCreateOptions, WorktreeManager};

use crate::action::Action;
use crate::state::{InputAction, Modal, WorkflowPickerItem};

use super::App;

impl App {
    pub(super) fn handle_toggle_agent_issues(&mut self) {
        let Some(repo) = self
            .state
            .selected_repo_id
            .as_ref()
            .and_then(|id| self.state.data.repos.iter().find(|r| &r.id == id))
            .cloned()
        else {
            self.state.status_message = Some("No repo selected".to_string());
            return;
        };
        let new_value = !repo.allow_agent_issue_creation;
        let mgr = conductor_core::repo::RepoManager::new(&self.conn, &self.config);
        match mgr.set_allow_agent_issue_creation(&repo.id, new_value) {
            Ok(()) => {
                let label = if new_value { "enabled" } else { "disabled" };
                self.state.status_message =
                    Some(format!("Agent issue creation {} for {}", label, repo.slug));
                self.refresh_data();
            }
            Err(e) => {
                self.state.status_message = Some(format!("Failed to toggle agent issues: {e}"));
            }
        }
    }

    pub(super) fn selected_worktree_run(&self) -> Option<&AgentRun> {
        self.state
            .selected_worktree_id
            .as_ref()
            .and_then(|id| self.state.data.latest_agent_runs.get(id))
    }

    pub(super) fn refresh_pending_feedback(&mut self) {
        self.state.data.pending_feedback =
            self.state.selected_worktree_id.as_ref().and_then(|wt_id| {
                AgentManager::new(&self.conn)
                    .pending_feedback_for_worktree(wt_id)
                    .ok()
                    .flatten()
            });
    }

    /// Stop the running worktree agent.
    /// Runs blocking subprocess calls on a background thread per the TUI threading rule.
    pub(super) fn handle_stop_agent(&mut self) {
        let run = self.selected_worktree_run().cloned();

        let Some(run) = run else {
            return;
        };

        if let Some(msg) = run.stop_refusal() {
            self.state.status_message = Some(msg.to_string());
            return;
        }
        if !run.is_stoppable() {
            return;
        }

        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        let run_id = run.id.clone();
        let subprocess_pid = run.subprocess_pid;

        self.state.modal = crate::state::Modal::Progress {
            message: "Stopping agent…".into(),
        };

        std::thread::spawn(move || {
            let db = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database(&db) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Action::AgentStopComplete {
                        result: Err(format!("Failed to open database: {e}")),
                    });
                    return;
                }
            };
            let mgr = AgentManager::new(&conn);

            let result = mgr
                .cancel_run(&run_id, subprocess_pid)
                .map(|()| "Agent cancelled".to_string())
                .map_err(|e| format!("Failed to cancel agent: {e}"));

            let _ = tx.send(Action::AgentStopComplete { result });
        });
    }

    pub(super) fn require_pending_feedback(&mut self) -> Option<FeedbackRequest> {
        match self.state.data.pending_feedback.clone() {
            Some(fb) => Some(fb),
            None => {
                self.state.status_message = Some("No pending feedback request".to_string());
                None
            }
        }
    }

    pub(super) fn handle_submit_feedback(&mut self) {
        let Some(fb) = self.require_pending_feedback() else {
            return;
        };
        self.open_feedback_modal(&fb, "Agent Feedback");
    }

    /// Open the feedback modal for a given request, with a configurable title prefix.
    pub(super) fn open_feedback_modal(&mut self, fb: &FeedbackRequest, title_prefix: &str) {
        use conductor_core::agent::FeedbackType;

        let format_opts = |opts: &[conductor_core::agent::FeedbackOption]| -> String {
            opts.iter()
                .enumerate()
                .map(|(i, o)| format!("{}. {}", i + 1, o.label))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let placeholder = match fb.feedback_type {
            FeedbackType::Confirm => "Type y or n...".to_string(),
            FeedbackType::SingleSelect => {
                let opts_text = fb.options.as_deref().map(format_opts).unwrap_or_default();
                format!("Type the number of your choice:\n{opts_text}")
            }
            FeedbackType::MultiSelect => {
                let opts_text = fb.options.as_deref().map(format_opts).unwrap_or_default();
                format!("Type numbers separated by commas (e.g. 1,3):\n{opts_text}")
            }
            FeedbackType::Text => "Type your feedback response...".to_string(),
        };

        let mut textarea = tui_textarea::TextArea::default();
        textarea.set_placeholder_text(&placeholder);

        self.state.modal = Modal::AgentPrompt {
            title: format!("{title_prefix}: {}", fb.prompt),
            prompt: fb.prompt.clone(),
            textarea: Box::new(textarea),
            on_submit: InputAction::FeedbackResponse {
                feedback_id: fb.id.clone(),
                feedback_type: fb.feedback_type.clone(),
                options: fb.options.clone(),
            },
        };
    }

    pub(super) fn handle_dismiss_feedback(&mut self) {
        let Some(fb) = self.require_pending_feedback() else {
            return;
        };

        let mgr = AgentManager::new(&self.conn);
        match mgr.dismiss_feedback(&fb.id) {
            Ok(()) => {
                self.state.status_message = Some("Feedback dismissed — agent resumed".to_string());
                self.state.data.pending_feedback = None;
                self.refresh_data();
            }
            Err(e) => {
                self.state.status_message = Some(format!("Failed to dismiss feedback: {e}"));
            }
        }
    }

    pub(super) fn spawn_worktree_create(
        &mut self,
        repo_slug: String,
        name: String,
        opts: WorktreeCreateOptions,
    ) {
        // Guard before setting the non-dismissable Progress modal: if bg_tx is
        // None (only possible before init() completes), show an error rather than
        // permanently locking the UI with no recovery path.
        let Some(bg_tx) = self.bg_tx.clone() else {
            self.state.modal = Modal::Error {
                message: super::BG_TX_NOT_READY.into(),
            };
            return;
        };
        self.state.modal = Modal::Progress {
            message: if opts.from_pr.is_some() {
                "Fetching PR branch…".to_string()
            } else {
                "Creating worktree…".to_string()
            },
        };
        let ticket_id = opts.ticket_id.clone();
        let config = self.config.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                let db = conductor_core::config::db_path();
                let conn = conductor_core::db::open_database(&db)?;
                let wt_mgr = WorktreeManager::new(&conn, &config);
                let (wt, warnings) = wt_mgr.create(&repo_slug, &name, opts)?;

                Ok((wt, warnings))
            })();
            match result {
                Ok((wt, warnings)) => {
                    if !bg_tx.send(Action::WorktreeCreated {
                        wt_id: wt.id,
                        wt_path: wt.path,
                        wt_slug: wt.slug,
                        wt_repo_id: wt.repo_id,
                        warnings,
                        ticket_id,
                    }) {
                        tracing::warn!(
                            "worktree created but bg_tx.send failed; \
                             Progress modal may remain visible until app exit"
                        );
                    }
                }
                Err(e) => {
                    if !bg_tx.send(Action::WorktreeCreateFailed {
                        message: format!("Create failed: {e}"),
                    }) {
                        tracing::warn!(
                            "worktree creation failed and bg_tx.send also failed; \
                             Progress modal may remain visible until app exit"
                        );
                    }
                }
            }
        });
    }

    pub(super) fn spawn_worktree_adopt(&mut self, repo_slug: String, path: String) {
        let Some(bg_tx) = self.bg_tx.clone() else {
            self.state.modal = Modal::Error {
                message: super::BG_TX_NOT_READY.into(),
            };
            return;
        };
        self.state.modal = Modal::Progress {
            message: "Adopting worktree…".to_string(),
        };
        let config = self.config.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                let db = conductor_core::config::db_path();
                let conn = conductor_core::db::open_database(&db)?;
                let wt_mgr = WorktreeManager::new(&conn, &config);
                let wt = wt_mgr.adopt(
                    &repo_slug,
                    std::path::Path::new(&path),
                    conductor_core::worktree::WorktreeAdoptOptions::default(),
                )?;
                Ok(wt)
            })();
            match result {
                Ok(wt) => {
                    if !bg_tx.send(Action::WorktreeCreated {
                        wt_id: wt.id,
                        wt_path: wt.path,
                        wt_slug: wt.slug,
                        wt_repo_id: wt.repo_id,
                        warnings: vec![],
                        ticket_id: wt.ticket_id,
                    }) {
                        tracing::warn!(
                            "worktree adopted but bg_tx.send failed; \
                             Progress modal may remain visible until app exit"
                        );
                    }
                }
                Err(e) => {
                    if !bg_tx.send(Action::WorktreeCreateFailed {
                        message: format!("Adopt failed: {e}"),
                    }) {
                        tracing::warn!(
                            "worktree adoption failed and bg_tx.send also failed; \
                             Progress modal may remain visible until app exit"
                        );
                    }
                }
            }
        });
    }

    pub(super) fn maybe_start_agent_for_worktree(
        &mut self,
        worktree_id: String,
        worktree_path: String,
        ticket_id: String,
        repo_id: String,
    ) {
        if self.config.general.auto_start_agent.effective() == AutoStartAgent::Never {
            return;
        }

        // Look up the repo path for workflow discovery
        let repo_path = match self
            .state
            .data
            .repos
            .iter()
            .find(|r| r.id == repo_id)
            .map(|r| r.local_path.clone())
        {
            Some(path) => path,
            None => {
                tracing::warn!(
                    "could not find repo with id {repo_id}; \
                     falling back to empty repo_path for workflow discovery"
                );
                String::new()
            }
        };

        // Discover manual workflows in a background thread to avoid blocking the UI
        let bg_tx = self.bg_tx.clone();
        let wt_path = worktree_path.clone();
        let rp = repo_path.clone();
        std::thread::spawn(move || {
            use conductor_core::workflow::WorkflowTrigger;
            let (defs, warnings) = match conductor_core::workflow::list_defs(&wt_path, &rp) {
                Ok(loaded) => loaded,
                Err(e) => {
                    if let Some(ref tx) = bg_tx {
                        let _ = tx.send(Action::BackgroundError {
                            message: format!("Failed to list workflows in {wt_path}: {e}"),
                        });
                    }
                    return;
                }
            };
            let manual_defs: Vec<_> = defs
                .into_iter()
                .filter(|d| d.trigger == WorkflowTrigger::Manual)
                .filter(|d| d.targets.iter().any(|t| t == "worktree"))
                .collect();

            // Nothing to offer and nothing to report: skip the picker entirely.
            if manual_defs.is_empty() && warnings.is_empty() {
                return;
            }

            // Empty `items` opens no picker; the warnings are still shown.
            let mut items = Vec::new();
            if !manual_defs.is_empty() {
                items = crate::app::workflow_management::insert_group_headers(manual_defs);
                items.push(WorkflowPickerItem::Skip);
            }

            if let Some(ref tx) = bg_tx {
                let _ = tx.send(Action::PostCreatePickerReady {
                    items,
                    worktree_id,
                    worktree_path,
                    ticket_id,
                    repo_path,
                    warnings,
                });
            }
        });
    }
}
