use conductor_core::issue_source::IssueSourceManager;
use conductor_core::queue::{resume_run, ResumeError, ResumeOptions};
use conductor_core::workflow::{resume_workflow_standalone, WorkflowResumeStandalone};
use conductor_core::worktree::WorktreeCreateOptions;

use crate::action::Action;
use crate::state::{ConfirmAction, Modal};

use super::App;

const NO_DB_FILE: &str =
    "This view has no database file, so the action can't run in the background.";

/// Resume the run `run_id` on its own connection to `db`, and follow it until it ends or waits.
/// Returns what to tell the person. Blocks, so call it from a background thread.
fn resume_and_follow(
    config: conductor_core::config::Config,
    db: std::path::PathBuf,
    run_id: &str,
) -> Result<String, ResumeError> {
    let resumed = {
        let conn = conductor_core::db::open_database(&db)?;
        resume_run(&conn, &config, run_id, &ResumeOptions::default())?
    };
    let start = match resumed.into_caller() {
        Ok(start) => start,
        Err(message) => return Ok(message),
    };
    let result = resume_workflow_standalone(&WorkflowResumeStandalone {
        usage_admission: start.usage_admission,
        config,
        workflow_run_id: start.run_id,
        model: start.options.model,
        runtime: start.options.runtime,
        from_step: start.options.step,
        restart: start.options.restart,
        db_path: Some(db),
        conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
        branch_build: None,
        shutdown: None,
        event_sinks: vec![],
    })?;
    Ok(if result.all_succeeded {
        "Workflow resumed and completed successfully".to_string()
    } else if let Some(wait) = conductor_core::workflow::result_wait(&result) {
        format!("Workflow resumed; it {wait}")
    } else if let Some(reason) = conductor_core::workflow::result_stop_reason(&result) {
        format!("Workflow resumed and stopped: {reason}")
    } else {
        "Workflow resumed but finished with failures".to_string()
    })
}

impl App {
    /// The database this app shows, for a thread that opens its own connection.
    /// `None` for a connection with no file, such as an in-memory one: a thread must then refuse
    /// the action rather than open the real home's database.
    fn db_path(&self) -> Option<std::path::PathBuf> {
        conductor_core::db::connection_db_path(&self.conn)
    }

    pub(super) fn handle_confirm_yes(&mut self) {
        let modal = std::mem::replace(&mut self.state.modal, Modal::None);
        if let Modal::Confirm { on_confirm, .. } = modal {
            self.execute_confirm_action(on_confirm);
        }
    }

    pub(super) fn execute_confirm_action(&mut self, on_confirm: ConfirmAction) {
        match on_confirm {
            ConfirmAction::CreateWorktree {
                repo_slug,
                wt_name,
                ticket_id,
                from_pr,
                from_branch,
                force_dirty,
            } => {
                self.spawn_worktree_create(
                    repo_slug,
                    wt_name,
                    WorktreeCreateOptions {
                        ticket_id,
                        from_pr,
                        from_branch,
                        force_dirty,
                        ..Default::default()
                    },
                );
            }
            ConfirmAction::DeleteWorktree(target) => {
                let Some(bg_tx) = self.require_bg_tx() else {
                    return;
                };
                self.state.modal = Modal::Progress {
                    message: "Deleting worktree…".to_string(),
                };
                let config = self.config.clone();
                std::thread::spawn(move || {
                    let result = (|| -> anyhow::Result<String> {
                        let db = conductor_core::config::db_path();
                        let conn = conductor_core::db::open_database(&db)?;
                        // The person confirmed the delete in the modal already, so work in
                        // it is discarded; one in use or removed already is still refused.
                        let wt = conductor_core::worktree::delete_worktree(
                            &conn,
                            &config,
                            conductor_core::worktree::WorktreeKey::Slug {
                                repo: &target.repo_slug,
                                slug: &target.wt_slug,
                            },
                            conductor_core::worktree::DeleteWorktree { discard_work: true },
                        )?;
                        Ok(wt.status.to_string())
                    })();
                    let _ = bg_tx.send(Action::WorktreeDeleteComplete {
                        target,
                        result: result.map_err(|e| e.to_string()),
                    });
                });
            }
            ConfirmAction::UnregisterRepo { repo_slug } => {
                let Some(bg_tx) = self.require_bg_tx() else {
                    return;
                };
                self.state.modal = Modal::Progress {
                    message: "Unregistering repo…".to_string(),
                };
                std::thread::spawn(move || {
                    let result = (|| -> anyhow::Result<()> {
                        let db = conductor_core::config::db_path();
                        let conn = conductor_core::db::open_database(&db)?;
                        conductor_core::repo::remove_repo(
                            &conn,
                            &repo_slug,
                            &conductor_core::private_names::GhVisibility::default_cache(),
                        )?;
                        Ok(())
                    })();
                    let _ = bg_tx.send(Action::RepoUnregisterComplete {
                        repo_slug,
                        result: result.map_err(|e| e.to_string()),
                    });
                });
            }
            ConfirmAction::CancelWorkflow { workflow_run_id } => {
                let Some(bg_tx) = self.require_bg_tx() else {
                    return;
                };
                let run_id = workflow_run_id.clone();
                let Some(db) = self.db_path() else {
                    self.state.modal = Modal::Error {
                        message: NO_DB_FILE.to_string(),
                    };
                    return;
                };
                self.state.modal = Modal::Progress {
                    message: "Cancelling workflow…".to_string(),
                };
                std::thread::spawn(move || {
                    let result = (|| -> anyhow::Result<()> {
                        let conn = conductor_core::db::open_database(&db)?;
                        conductor_core::workflow::cancel_run(&conn, &run_id, "Cancelled by user")?;
                        Ok(())
                    })();
                    let _ = bg_tx.send(Action::WorkflowCancelComplete {
                        result: result.map_err(|e| e.to_string()),
                    });
                });
            }
            ConfirmAction::ResumeWorkflow { workflow_run_id } => {
                let config = self.config.clone();
                let bg_tx = self.bg_tx.clone();
                let run_id = workflow_run_id.clone();
                let Some(db) = self.db_path() else {
                    self.state.modal = Modal::Error {
                        message: NO_DB_FILE.to_string(),
                    };
                    return;
                };

                std::thread::spawn(move || {
                    let message = resume_and_follow(config, db, &run_id)
                        .unwrap_or_else(|e| format!("Resume failed: {e}"));
                    if let Some(ref tx) = bg_tx {
                        let _ = tx.send(Action::BackgroundSuccess { message });
                    }
                });

                self.state.status_message = Some("Resuming workflow…".to_string());
            }
            ConfirmAction::DeleteIssueSource {
                source_id,
                repo_id,
                repo_slug,
                remote_url,
            } => {
                let mgr = IssueSourceManager::new(&self.conn);
                match mgr.remove(&source_id) {
                    Ok(()) => {
                        let sources = mgr.list(&repo_id).unwrap_or_default();
                        self.state.modal = Modal::IssueSourceManager {
                            repo_id,
                            repo_slug: repo_slug.clone(),
                            remote_url,
                            sources,
                            selected: 0,
                        };
                        self.state.status_message =
                            Some(format!("Removed issue source from {repo_slug}"));
                        self.refresh_data();
                    }
                    Err(e) => {
                        self.state.modal = Modal::Error {
                            message: format!("Failed to remove source: {e}"),
                        };
                    }
                }
            }
            ConfirmAction::AddGithubIssueSource {
                repo_id,
                repo_slug,
                remote_url,
            } => {
                use conductor_core::ticket_source::TicketSource;
                match TicketSource::default_config("github", None, &remote_url) {
                    Ok(config_json) => {
                        let mgr = IssueSourceManager::new(&self.conn);
                        match mgr.add(&repo_id, "github", &config_json, &repo_slug) {
                            Ok(_) => {
                                self.state.status_message =
                                    Some(format!("Added github issue source for {repo_slug}"));
                                self.refresh_data();
                                if let Some(ref tx) = self.bg_tx.clone() {
                                    crate::background::spawn_ticket_sync_for_repo(
                                        tx.clone(),
                                        repo_id,
                                        repo_slug,
                                        remote_url,
                                        true,
                                    );
                                }
                            }
                            Err(e) => {
                                self.state.modal = Modal::Error {
                                    message: format!("Failed to add github source: {e}"),
                                };
                            }
                        }
                    }
                    Err(e) => {
                        self.state.modal = Modal::Error {
                            message: format!(
                                "Cannot infer GitHub owner/repo from remote URL: {remote_url}: {e}"
                            ),
                        };
                    }
                }
            }
            ConfirmAction::DeleteRuntime { name } => {
                self.config.runtimes.remove(&name);
                self.save_config_background();
                self.refresh_settings_display();
            }
            ConfirmAction::DeleteRuntimeModel { runtime, index } => {
                if let Some(rt) = self.config.runtimes.get_mut(&runtime) {
                    if index < rt.supported_models.len() {
                        rt.supported_models.remove(index);
                        let new_len = rt.supported_models.len();
                        self.save_config_background();
                        self.refresh_settings_display();
                        if let Some(detail) = self.state.settings_runtime_detail.as_mut() {
                            if detail.name == runtime {
                                detail.model_index =
                                    detail.model_index.min(new_len.saturating_sub(1));
                            }
                        }
                    }
                }
            }
            ConfirmAction::DeleteRuntimeEnvVar { runtime, key } => {
                if let Some(rt) = self.config.runtimes.get_mut(&runtime) {
                    if rt.env.remove(&key).is_some() {
                        let new_len = rt.env.len();
                        self.save_config_background();
                        self.refresh_settings_display();
                        if let Some(detail) = self.state.settings_runtime_detail.as_mut() {
                            if detail.name == runtime {
                                detail.revealed_env_keys.remove(&key);
                                detail.env_index = detail.env_index.min(new_len.saturating_sub(1));
                            }
                        }
                    }
                }
            }
            ConfirmAction::Quit => {
                self.state.should_quit = true;
            }
        }
    }

    pub(super) fn show_confirm_quit(&mut self) {
        let running = self
            .state
            .data
            .latest_agent_runs
            .values()
            .filter(|r| r.status == conductor_core::agent::AgentRunStatus::Running)
            .count();
        let message = if running == 0 {
            "Quit conductor?".to_string()
        } else {
            format!(
                "{running} agent{} running. Quit anyway?",
                if running == 1 { " is" } else { "s are" }
            )
        };
        self.state.modal = Modal::Confirm {
            title: "Confirm Quit".to_string(),
            message,
            on_confirm: ConfirmAction::Quit,
        };
    }
}
