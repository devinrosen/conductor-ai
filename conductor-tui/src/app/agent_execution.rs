use std::path::PathBuf;
use std::sync::Arc;

use conductor_core::agent::{AgentManager, AgentRun, FeedbackRequest};
use conductor_core::agent_config::{AgentDef, AgentRole};
use conductor_core::agent_runtime::{RuntimeEvent, RuntimeEventSink};
use conductor_core::config::AutoStartAgent;
use conductor_core::runtime::adapter::ConductorRuntimeResolver;
use conductor_core::runtime::adapter::SqliteHostAdapter;
use conductor_core::runtime::{RuntimeOptions, RuntimeRequest, RuntimeResolver};
use conductor_core::tickets::build_agent_prompt;
use conductor_core::worktree::{WorktreeCreateOptions, WorktreeManager};

use crate::action::Action;
use crate::state::{InputAction, Modal, WorkflowPickerItem, WorktreeDetailFocus};

use super::App;

/// Owned configuration for spawning a headless agent run, sized to the union
/// of inputs the three TUI launch flows (`start_agent_headless`,
/// `start_repo_agent_headless`, `handle_restart_agent`) need to pass into
/// [`drive_headless_run`].
///
/// All fields are captured on the main thread so `drive_headless_run` runs
/// purely off-thread without re-reading process-wide state — see the
/// [TUI threading rule](../../../../docs/tui-threading.md).
pub(super) struct HeadlessRunConfig {
    pub working_dir: String,
    pub prompt: String,
    pub resume_session_id: Option<String>,
    pub model: Option<String>,
    pub bot_name: Option<String>,
    pub permission_mode: Option<conductor_core::config::AgentPermissionMode>,
    pub stall_threshold: std::time::Duration,
    /// Runtime name resolved from the picker (`Some("qwen-local")`, …) or `None`
    /// to use the built-in `"claude"` runtime.
    pub runtime: Option<String>,
    /// Snapshot of `[runtimes.*]` from the host config (cloned from `self.config`
    /// on the main thread). Used by `resolve_runtime` to look up `env` overlays
    /// and binary paths for non-claude runtimes.
    pub runtimes: std::collections::HashMap<String, conductor_core::config::RuntimeConfig>,
}

fn synthesize_tui_agent_def(model: Option<&str>, runtime: &str) -> AgentDef {
    AgentDef {
        name: "tui-ad-hoc".to_string(),
        role: AgentRole::Actor,
        can_commit: true,
        model: model.map(String::from),
        runtime: runtime.to_string(),
        prompt: String::new(),
    }
}

struct TuiEventSink {
    inner: Arc<SqliteHostAdapter>,
    tx: std::sync::Mutex<crate::event::BackgroundSender>,
}

impl RuntimeEventSink for TuiEventSink {
    fn on_event(&self, run_id: &str, event: RuntimeEvent) {
        self.inner.on_event(run_id, event);
    }

    fn on_raw_value(&self, run_id: &str, value: &serde_json::Value) {
        let events = conductor_core::agent::parse_events_from_value(value);
        let tx = self.tx.lock().unwrap_or_else(|e| {
            tracing::warn!("TuiEventSink: mutex poisoned, recovering");
            e.into_inner()
        });
        for ev in events {
            let _ = tx.send(Action::AgentEvent {
                run_id: run_id.to_string(),
                event: ev,
            });
        }
    }
}

/// Shared post-creation logic for the three TUI headless launch flows.
///
/// Routes through the `AgentRuntime` trait (`resolve_runtime` →
/// `spawn_validated` → `poll`) so the TUI uses the same execution machinery
/// as workflow Claude steps. `on_launched` decides which `Action` variant
/// carries the launch result — flows differ (`AgentLaunchComplete`,
/// `RepoAgentLaunched`, `AgentRestartComplete`) but all wrap a
/// `Result<String, String>`.
pub(super) fn drive_headless_run(
    run: AgentRun,
    config: HeadlessRunConfig,
    tx: &crate::event::BackgroundSender,
    on_launched: impl FnOnce(std::result::Result<String, String>) -> Action,
    success_msg: &str,
) {
    let permission_mode = config
        .permission_mode
        .map(|m| m.to_runtime_permission_mode())
        .unwrap_or_default();

    let bot_name_args: Vec<(
        std::borrow::Cow<'static, str>,
        std::borrow::Cow<'static, str>,
    )> = match &config.bot_name {
        Some(name) => vec![(
            std::borrow::Cow::Borrowed("--bot-name"),
            std::borrow::Cow::Owned(name.clone()),
        )],
        None => vec![],
    };

    let runtime_options = RuntimeOptions {
        binary_path: conductor_core::agent_runtime::resolve_conductor_bin().into(),
        env: Default::default(),
        log_path_for_run: Arc::new(|run_id: &str| {
            conductor_core::config::agent_log_path(run_id)
                .unwrap_or_else(|_| std::env::temp_dir().join(format!("{run_id}.log")))
        }),
        workspace_root: PathBuf::from(&config.working_dir),
        stall_threshold: Some(config.stall_threshold),
        max_turns: None,
    };

    let runtime_name: &str = config.runtime.as_deref().unwrap_or("claude");
    let resolver = ConductorRuntimeResolver {
        permission_mode: permission_mode.clone(),
        runtimes: config.runtimes.clone(),
        options: runtime_options,
    };
    let runtime = match RuntimeResolver::resolve(&resolver, runtime_name) {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(on_launched(Err(e.to_string())));
            return;
        }
    };

    let db = conductor_core::config::db_path();
    let adapter = match SqliteHostAdapter::new(db) {
        Ok(a) => Arc::new(a),
        Err(e) => {
            let _ = tx.send(on_launched(Err(e.to_string())));
            return;
        }
    };

    let event_sink: Arc<dyn conductor_core::agent_runtime::RunEventSink> = Arc::new(TuiEventSink {
        inner: adapter.clone(),
        tx: std::sync::Mutex::new(tx.clone()),
    });
    let tracker: Arc<dyn conductor_core::agent_runtime::RunTracker> = adapter;

    let request = RuntimeRequest {
        run_id: run.id.clone(),
        agent_def: synthesize_tui_agent_def(config.model.as_deref(), runtime_name),
        prompt: config.prompt.clone(),
        working_dir: PathBuf::from(&config.working_dir),
        model: config.model.clone(),
        extra_cli_args: bot_name_args,
        plugin_dirs: vec![],
        resume_session_id: config.resume_session_id.clone(),
        effective_runtime: runtime_name.to_string(),
        tracker,
        event_sink,
    };

    if let Err(e) = runtime.spawn_validated(&request) {
        if let Err(mark_err) = request
            .tracker
            .mark_failed_if_running(&run.id, &e.to_string())
        {
            tracing::warn!(
                "drive_headless_run: failed to mark run {} failed: {mark_err}",
                run.id
            );
        }
        let _ = tx.send(on_launched(Err(e.to_string())));
        return;
    }

    let _ = tx.send(on_launched(Ok(success_msg.to_string())));

    let run_id = run.id.clone();
    let step_timeout = std::time::Duration::from_secs(24 * 60 * 60);
    if let Err(e) = runtime.poll(&run_id, None, step_timeout) {
        tracing::warn!("drive_headless_run: poll ended for run {run_id}: {e}");
    }

    let _ = tx.send(Action::AgentComplete { run_id });
}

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

    /// Returns `true` (and sets a status message) if the worktree already has
    /// an active agent, meaning the caller should abort.
    pub(super) fn agent_busy_guard(&mut self, worktree_id: &str) -> bool {
        use conductor_core::agent::AgentRunStatus;
        let latest = self.state.data.latest_agent_runs.get(worktree_id);
        let interactive = latest.is_some_and(|run| run.is_interactive());
        match latest.map(|run| &run.status) {
            Some(AgentRunStatus::Running) => {
                self.state.status_message = Some(if interactive {
                    "An interactive Claude Code session is active in this worktree".to_string()
                } else {
                    "Agent already running — press x to stop".to_string()
                });
                true
            }
            Some(AgentRunStatus::WaitingForFeedback) => {
                self.state.status_message =
                    Some("Agent waiting for feedback — press f to respond".to_string());
                true
            }
            Some(AgentRunStatus::Idle) => {
                self.state.status_message =
                    Some("Interactive session is idle — continue it in its terminal".to_string());
                true
            }
            _ => false,
        }
    }

    pub(super) fn handle_launch_agent(&mut self) {
        let wt = self
            .state
            .selected_worktree_id
            .as_ref()
            .and_then(|id| self.state.data.worktrees.iter().find(|w| &w.id == id))
            .cloned();

        let Some(wt) = wt else {
            self.state.status_message = Some("Select a worktree first".to_string());
            return;
        };

        if self.agent_busy_guard(&wt.id) {
            return;
        }

        // Check for existing session to resume (from DB)
        let latest_run = self.state.data.latest_agent_runs.get(&wt.id);

        // Determine resume state: either a normal resume (completed run with session_id)
        // or a needs_resume (failed/cancelled run with incomplete plan steps)
        let (resume_session_id, needs_resume) = match latest_run {
            Some(run) if run.needs_resume() => (self.state.data.resumable_session_for(run), true),
            Some(run) => (self.state.data.resumable_session_for(run), false),
            None => (None, false),
        };

        let has_prior_runs = AgentManager::new(&self.conn)
            .has_runs_for_worktree(&wt.id)
            .unwrap_or(false);

        let (title, prefill) = if needs_resume {
            // Auto-build resume prompt from incomplete plan steps
            let incomplete_count = latest_run
                .map(|r| r.incomplete_plan_steps().len())
                .unwrap_or(0);
            let resume_prompt = latest_run
                .map(|r| r.build_resume_prompt())
                .unwrap_or_default();
            (
                format!("Claude Agent (Resume — {incomplete_count} steps remaining)"),
                resume_prompt,
            )
        } else if resume_session_id.is_some() {
            ("Claude Agent (Resume)".to_string(), String::new())
        } else if has_prior_runs {
            // Skip pre-fill when worktree has prior agent activity
            ("Claude Agent".to_string(), String::new())
        } else {
            // Pre-fill prompt with rich ticket context if available
            let prefill = wt
                .ticket_id
                .as_ref()
                .and_then(|tid| self.state.data.ticket_map.get(tid))
                .map(build_agent_prompt)
                .unwrap_or_default();
            ("Claude Agent".to_string(), prefill)
        };

        self.open_agent_prompt_modal(
            title,
            prefill,
            wt.id.clone(),
            wt.path.clone(),
            wt.slug.clone(),
            resume_session_id,
        );
    }

    /// Submit the persistent prompt input box (bottom of the Agent Activity pane).
    /// Reuses the same ModelPicker → AgentModelOverride → start_agent_headless path as
    /// the old modal flow, but skips the text-entry modal since we already have the text.
    pub(super) fn handle_submit_prompt_input(&mut self) {
        let prompt = self.state.prompt_textarea.lines().join("\n");
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() {
            return;
        }

        let wt = self
            .state
            .selected_worktree_id
            .as_ref()
            .and_then(|id| self.state.data.worktrees.iter().find(|w| &w.id == id))
            .cloned();

        let Some(wt) = wt else {
            self.state.status_message = Some("Select a worktree first".to_string());
            return;
        };

        if self.agent_busy_guard(&wt.id) {
            return;
        }

        // Reset the textarea immediately after capturing the prompt text.
        self.state.prompt_textarea = crate::state::make_prompt_textarea();

        // Blur back to LogPanel so navigation keys are immediately usable.
        self.state.worktree_detail_focus = WorktreeDetailFocus::LogPanel;

        // Determine resume session from the latest run for this worktree.
        let resume_session_id = self
            .state
            .data
            .latest_agent_runs
            .get(&wt.id)
            .and_then(|r| self.state.data.resumable_session_for(r));

        // Resolve the default model: per-worktree → per-repo → global config.
        let wt_model = wt.model.as_deref();
        let repo_model = self
            .state
            .data
            .repos
            .iter()
            .find(|r| r.id == wt.repo_id)
            .and_then(|r| r.model.as_deref());
        let resolved_default = conductor_core::models::resolve_model(
            wt_model,
            repo_model,
            self.config.general.model.as_deref(),
        );

        let suggested = conductor_core::models::suggest_model(&prompt);

        // If auto-use suggested model is enabled, skip the picker and use the suggestion directly
        if self.config.general.auto_use_suggested_model {
            let selected_model = Some(suggested.to_string());
            self.start_agent_headless(
                prompt,
                wt.id.clone(),
                wt.path.clone(),
                wt.slug.clone(),
                resume_session_id,
                selected_model,
                None, // Auto-suggest path uses the default claude runtime
            );
            return;
        }

        // Otherwise, show the model picker (current behavior)
        let (effective_default, effective_source) = match &resolved_default {
            Some(m) => {
                let source = if wt_model.is_some() {
                    "worktree"
                } else if repo_model.is_some() {
                    "repo"
                } else {
                    "global config"
                };
                (Some(m.clone()), source.to_string())
            }
            None => (None, "not set".to_string()),
        };

        // Build runtime sections from config
        let runtime_sections = crate::app::input_handling::build_runtime_sections(&self.config);

        let initial_selected = crate::app::input_handling::picker_initial_selected(
            &runtime_sections,
            effective_default.as_deref(),
            Some(suggested),
            true,
        );

        self.state.modal = Modal::ModelPicker {
            context_label: "agent run".to_string(),
            effective_default,
            effective_source,
            selected: initial_selected,
            runtime_sections,
            suggested: Some(suggested.to_string()),
            allow_default: true,
            on_submit: InputAction::AgentModelOverride {
                prompt,
                worktree_id: wt.id.clone(),
                worktree_path: wt.path.clone(),
                worktree_slug: wt.slug.clone(),
                resume_session_id,
                resolved_default,
                runtime: None, // Filled in from picker selection at submit time
            },
        };
    }

    /// Submit the persistent prompt input box in the RepoDetail Repo Agent pane.
    /// Mirrors `handle_submit_prompt_input` but routes to the read-only repo
    /// agent (no model picker — repo agent runs without a configurable model).
    pub(super) fn handle_submit_repo_prompt_input(&mut self) {
        let prompt = self.state.repo_agent_prompt_textarea.lines().join("\n");
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() {
            return;
        }

        let repo = self
            .state
            .selected_repo_id
            .as_ref()
            .and_then(|id| self.state.data.repos.iter().find(|r| &r.id == id))
            .cloned();

        let Some(repo) = repo else {
            self.state.status_message = Some("No repo selected".to_string());
            return;
        };

        // Reset the textarea immediately after capturing the prompt text.
        self.state.repo_agent_prompt_textarea = crate::state::make_prompt_textarea();

        // Blur back to the activity pane so navigation keys work right away.
        self.state.repo_detail_focus = crate::state::RepoDetailFocus::RepoAgent;

        let resume_session_id = self
            .state
            .data
            .latest_repo_agent_runs
            .get(&repo.id)
            .and_then(|r| self.state.data.resumable_session_for(r));

        self.start_repo_agent_headless(
            prompt,
            repo.id,
            repo.local_path,
            repo.slug,
            resume_session_id,
        );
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
        worktree_slug: String,
        ticket_id: String,
        repo_id: String,
    ) {
        match self.config.general.auto_start_agent {
            AutoStartAgent::Never => return,
            AutoStartAgent::Always => {
                // Skip the picker and go straight to the agent prompt
                self.show_agent_prompt_for_ticket(
                    worktree_id,
                    worktree_path,
                    worktree_slug,
                    ticket_id,
                );
                return;
            }
            AutoStartAgent::Ask => {}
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
            let manual_defs: Vec<_> = match conductor_core::workflow::list_defs(&wt_path, &rp) {
                Ok((defs, _warnings)) => defs
                    .into_iter()
                    .filter(|d| d.trigger == WorkflowTrigger::Manual)
                    .filter(|d| d.targets.iter().any(|t| t == "worktree"))
                    .collect(),
                Err(e) => {
                    tracing::warn!("failed to list workflow defs: {e}");
                    Vec::new()
                }
            };

            let mut items = vec![WorkflowPickerItem::StartAgent];
            items.extend(crate::app::workflow_management::insert_group_headers(
                manual_defs,
            ));
            items.push(WorkflowPickerItem::Skip);

            if let Some(ref tx) = bg_tx {
                let _ = tx.send(Action::PostCreatePickerReady {
                    items,
                    worktree_id,
                    worktree_path,
                    worktree_slug,
                    ticket_id,
                    repo_path,
                });
            }
        });
    }

    pub(super) fn show_agent_prompt_for_ticket(
        &mut self,
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        ticket_id: String,
    ) {
        let has_prior_runs = AgentManager::new(&self.conn)
            .has_runs_for_worktree(&worktree_id)
            .unwrap_or(false);

        let prefill = if has_prior_runs {
            String::new()
        } else {
            self.state
                .data
                .ticket_map
                .get(&ticket_id)
                .map(build_agent_prompt)
                .unwrap_or_default()
        };

        self.open_agent_prompt_modal(
            "Agent Prompt".to_string(),
            prefill,
            worktree_id,
            worktree_path,
            worktree_slug,
            None,
        );
    }

    /// Shared helper to open the multiline agent prompt modal.
    pub(super) fn open_agent_prompt_modal(
        &mut self,
        title: String,
        prefill: String,
        worktree_id: String,
        worktree_path: String,
        worktree_slug: String,
        resume_session_id: Option<String>,
    ) {
        let lines = if prefill.is_empty() {
            vec![String::new()]
        } else {
            prefill.lines().map(String::from).collect()
        };
        let mut textarea = tui_textarea::TextArea::new(lines);
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        textarea.set_placeholder_text("Type your prompt here...");

        self.state.modal = Modal::AgentPrompt {
            title,
            prompt: "Enter prompt for Claude:".to_string(),
            textarea: Box::new(textarea),
            on_submit: InputAction::AgentPrompt {
                worktree_id,
                worktree_path,
                worktree_slug,
                resume_session_id,
            },
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_agent_headless(
        &mut self,
        prompt: String,
        worktree_id: String,
        worktree_path: String,
        _worktree_slug: String,
        resume_session_id: Option<String>,
        model: Option<String>,
        runtime: Option<String>,
    ) {
        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        let stall_threshold = self.config.agents.stall_threshold();
        // Capture runtimes on the main thread per the TUI threading rule —
        // drive_headless_run runs off-thread and must not re-read process state.
        let runtimes = self.config.runtimes.clone();

        self.state.modal = Modal::Progress {
            message: "Launching agent…".into(),
        };

        std::thread::spawn(move || {
            let db = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database(&db) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Action::AgentLaunchComplete {
                        result: Err(e.to_string()),
                    });
                    return;
                }
            };
            let mgr = AgentManager::new(&conn);

            let run = match mgr.create_run(Some(&worktree_id), &prompt, model.as_deref()) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Action::AgentLaunchComplete {
                        result: Err(format!("Failed to create agent run: {e}")),
                    });
                    return;
                }
            };

            // Persist the runtime selection on the run so list/detail views show
            // which runtime serviced the request.
            if let Some(ref rt_name) = runtime {
                if let Err(e) = mgr.update_run_runtime(&run.id, rt_name) {
                    tracing::warn!(
                        "failed to persist runtime '{rt_name}' on run {}: {e}",
                        run.id
                    );
                }
            }

            drive_headless_run(
                run,
                HeadlessRunConfig {
                    working_dir: worktree_path,
                    prompt,
                    resume_session_id,
                    model,
                    bot_name: None,
                    permission_mode: None,
                    stall_threshold,
                    runtime,
                    runtimes,
                },
                &tx,
                |result| Action::AgentLaunchComplete { result },
                "Agent launched (headless)",
            );
        });
    }

    /// `p` in RepoDetail: jump column focus into the persistent repo-agent
    /// prompt input. (Previously opened a `Modal::AgentPrompt` — now consolidated
    /// onto the same persistent box used for the worktree agent.)
    pub(super) fn handle_prompt_repo_agent(&mut self) {
        if self.state.selected_repo_id.is_none() {
            self.state.status_message = Some("No repo selected".to_string());
            return;
        }
        self.state.column_focus = crate::state::ColumnFocus::Content;
        self.state.repo_detail_focus = crate::state::RepoDetailFocus::RepoAgentPromptInput;
    }

    pub(super) fn start_repo_agent_headless(
        &mut self,
        prompt: String,
        repo_id: String,
        repo_path: String,
        _repo_slug: String,
        resume_session_id: Option<String>,
    ) {
        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        let stall_threshold = self.config.agents.stall_threshold();
        let runtimes = self.config.runtimes.clone();

        self.state.modal = Modal::Progress {
            message: "Launching repo agent…".into(),
        };

        std::thread::spawn(move || {
            let db = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database(&db) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Action::RepoAgentLaunched {
                        result: Err(e.to_string()),
                    });
                    return;
                }
            };
            let mgr = AgentManager::new(&conn);

            let run = match mgr.create_repo_run(&repo_id, &prompt, None) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Action::RepoAgentLaunched {
                        result: Err(format!("Failed to create repo agent run: {e}")),
                    });
                    return;
                }
            };

            drive_headless_run(
                run,
                HeadlessRunConfig {
                    working_dir: repo_path,
                    prompt,
                    resume_session_id,
                    model: None,
                    bot_name: None,
                    permission_mode: Some(conductor_core::config::AgentPermissionMode::RepoSafe),
                    stall_threshold,
                    runtime: None,
                    runtimes,
                },
                &tx,
                |result| Action::RepoAgentLaunched { result },
                "Repo agent launched (headless)",
            );
        });
    }

    /// Restart a failed/cancelled agent run by creating a new run with the same
    /// config and re-spawning a headless subprocess.
    /// Runs on a background thread per the TUI threading rule.
    pub(super) fn handle_restart_agent(&mut self) {
        let run = self.selected_worktree_run().cloned();

        let Some(run) = run else {
            self.state.status_message = Some("No agent run to restart".to_string());
            return;
        };

        if run.is_active() {
            self.state.status_message = Some("Agent is still active — stop it first".to_string());
            return;
        }

        // Resolve worktree path on the main thread (from cached data)
        let worktree_path = run.worktree_id.as_ref().and_then(|wt_id| {
            self.state
                .data
                .worktrees
                .iter()
                .find(|w| &w.id == wt_id)
                .map(|w| w.path.clone())
        });

        let Some(worktree_path) = worktree_path else {
            self.state.status_message =
                Some("Cannot restart: no worktree found for this run".to_string());
            return;
        };

        let Some(ref tx) = self.bg_tx else { return };
        let tx = tx.clone();
        let run_id = run.id.clone();
        let stall_threshold = self.config.agents.stall_threshold();
        let runtimes = self.config.runtimes.clone();

        self.state.modal = crate::state::Modal::Progress {
            message: "Restarting agent…".into(),
        };

        std::thread::spawn(move || {
            let db = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database(&db) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Action::AgentRestartComplete {
                        result: Err(e.to_string()),
                    });
                    return;
                }
            };
            let mgr = AgentManager::new(&conn);

            let new_run = match mgr.restart_run(&run_id) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Action::AgentRestartComplete {
                        result: Err(format!("Failed to restart agent run: {e}")),
                    });
                    return;
                }
            };

            let prompt = new_run.prompt.clone();
            let model = new_run.model.clone();
            let bot_name = new_run.bot_name.clone();
            // Restart inherits the previous run's runtime (already on the row).
            let runtime = new_run.runtime.clone();
            drive_headless_run(
                new_run,
                HeadlessRunConfig {
                    working_dir: worktree_path,
                    prompt,
                    resume_session_id: None,
                    model,
                    bot_name,
                    permission_mode: None,
                    stall_threshold,
                    runtime: Some(runtime),
                    runtimes,
                },
                &tx,
                |result| Action::AgentRestartComplete { result },
                "Agent restarted (headless)",
            );
        });
    }

    /// Returns true if the current context is the repo agent pane in RepoDetail.
    pub(super) fn is_repo_agent_context(&self) -> bool {
        self.state.view == crate::state::View::RepoDetail
            && self.state.repo_detail_focus == crate::state::RepoDetailFocus::RepoAgent
    }

    /// Stop the running repo-scoped agent for the currently selected repo.
    /// Runs blocking subprocess calls on a background thread per the TUI threading rule.
    pub(super) fn handle_stop_repo_agent(&mut self) {
        let run = self
            .state
            .selected_repo_id
            .as_ref()
            .and_then(|id| self.state.data.latest_repo_agent_runs.get(id))
            .cloned();

        let Some(run) = run else { return };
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
            message: "Stopping repo agent…".into(),
        };

        std::thread::spawn(move || {
            let db = conductor_core::config::db_path();
            let conn = match conductor_core::db::open_database(&db) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Action::RepoAgentStopComplete {
                        result: Err(format!("Failed to open database: {e}")),
                    });
                    return;
                }
            };
            let mgr = AgentManager::new(&conn);

            let result = mgr
                .cancel_run(&run_id, subprocess_pid)
                .map(|()| "Repo agent cancelled".to_string())
                .map_err(|e| format!("Failed to cancel repo agent: {e}"));

            let _ = tx.send(Action::RepoAgentStopComplete { result });
        });
    }

    /// Submit feedback for the repo-scoped agent.
    pub(super) fn handle_submit_repo_feedback(&mut self) {
        let Some(fb) = self.state.data.pending_repo_feedback.clone() else {
            self.state.status_message = Some("No pending feedback request".to_string());
            return;
        };
        self.open_feedback_modal(&fb, "Repo Agent Feedback");
    }

    /// Dismiss feedback for the repo-scoped agent.
    pub(super) fn handle_dismiss_repo_feedback(&mut self) {
        let Some(fb) = self.state.data.pending_repo_feedback.clone() else {
            self.state.status_message = Some("No pending feedback request".to_string());
            return;
        };

        let mgr = AgentManager::new(&self.conn);
        match mgr.dismiss_feedback(&fb.id) {
            Ok(()) => {
                self.state.status_message =
                    Some("Feedback dismissed — repo agent resumed".to_string());
                self.state.data.pending_repo_feedback = None;
                self.refresh_data();
                self.reload_repo_agent_events();
            }
            Err(e) => {
                self.state.status_message = Some(format!("Failed to dismiss feedback: {e}"));
            }
        }
    }

    /// Expand a repo agent event detail modal.
    pub(super) fn handle_expand_repo_agent_event(&mut self) {
        let idx = self
            .state
            .repo_agent_list_state
            .borrow()
            .selected()
            .unwrap_or(0);
        let Some(ev) = self.state.data.repo_agent_event_at_visual_index(idx) else {
            return;
        };

        let title = format!("[{}] {}", ev.kind, ev.started_at);
        let body = ev.summary.clone();
        let line_count = body.lines().count();

        self.state.modal = Modal::EventDetail {
            title,
            body,
            line_count,
            scroll_offset: 0,
            horizontal_offset: 0,
        };
    }
}

// Suppress unused import for Arc — it's used indirectly via the workflow_shutdown field
#[allow(unused_imports)]
use std::sync::atomic::AtomicBool;
const _: Option<Arc<AtomicBool>> = None;
