use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::DefaultTerminal;
use rusqlite::Connection;

use conductor_core::config::Config;

use crate::action::Action;
use crate::background;
use crate::config::TuiConfig;
use crate::event::{BackgroundSender, EventLoop};
use crate::input;
use crate::state::AppState;
use crate::theme::Theme;
use crate::ui;

mod action_dispatch;
mod agent_events;
mod agent_execution;
mod crud_operations;
mod data_refresh;
mod git_operations;
mod github_discovery;
mod helpers;
mod info_pane;
mod input_handling;
mod modal_dialog;
mod navigation;
mod session_launch;
mod settings_management;
mod theme_management;
mod url_operations;
mod workflow_management;

#[cfg(test)]
mod tests;

const BG_TX_NOT_READY: &str = "Background task sender not ready.";

pub struct App {
    state: AppState,
    conn: Connection,
    config: Config,
    tui_config: TuiConfig,
    bg_tx: Option<BackgroundSender>,
    /// Requests to the workflow poller thread; `None` until `run()` spawns it.
    workflow_poll_tx: Option<std::sync::mpsc::Sender<background::PollRequest>>,
    /// The scope last sent to the workflow poller, so only changes are sent.
    last_poll_scope: Option<background::WorkflowPollScope>,
    /// Background workflow execution thread handles.
    workflow_threads: Vec<std::thread::JoinHandle<()>>,
    /// Shutdown signal sent to workflow executor threads on TUI exit.
    workflow_shutdown: Arc<AtomicBool>,
    /// Shared selection state written by navigation, read by background poller to scope event queries.
    selected_worktree_id_shared: Arc<Mutex<Option<String>>>,
    /// When an action last asked for a redraw. A tick measures the age of clock text from it.
    last_redraw_at: Instant,
}

impl App {
    pub fn new(conn: Connection, config: Config, tui_config: TuiConfig, theme: Theme) -> Self {
        let mut state = AppState::new();
        state.theme = theme;
        Self {
            state,
            conn,
            config,
            tui_config,
            bg_tx: None,
            workflow_poll_tx: None,
            last_poll_scope: None,
            workflow_threads: Vec::new(),
            workflow_shutdown: Arc::new(AtomicBool::new(false)),
            selected_worktree_id_shared: Arc::new(Mutex::new(None)),
            last_redraw_at: Instant::now(),
        }
    }

    /// Main run loop.
    pub fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        // Initial data load
        self.refresh_data();

        let events = EventLoop::new(Duration::from_millis(200));

        // Spawn background workers
        let bg_tx = events.bg_sender();
        self.bg_tx = Some(bg_tx.clone());
        // The real TUI connection is file-backed; config::db_path() is only a fallback
        // for a connection that reports no path.
        let poller_db_path =
            conductor_core::db::connection_db_path(&self.conn).unwrap_or_else(|| {
                tracing::warn!("TUI connection has no file path; the pollers use the default");
                conductor_core::config::db_path()
            });
        background::spawn_db_poller(
            bg_tx.clone(),
            poller_db_path.clone(),
            Duration::from_secs(5),
            Arc::clone(&self.selected_worktree_id_shared),
        );
        background::spawn_stale_process_poller(bg_tx.clone(), Duration::from_secs(60));
        self.workflow_poll_tx = Some(background::spawn_workflow_poller(
            bg_tx.clone(),
            poller_db_path.clone(),
            background::WORKFLOW_POLL_INTERVAL,
        ));
        self.request_workflow_poll(true);
        // Syncs nothing while an API server runs: the server's own timer does.
        let _ = background::spawn_ticket_sync(
            bg_tx,
            poller_db_path,
            self.config.general.sync_interval_minutes,
        );

        let mut dirty = true; // tracks whether state changed since last draw

        loop {
            // Only redraw when state has actually changed.
            if dirty {
                terminal.draw(|frame| ui::render(frame, &self.state))?;
                dirty = false;
            }

            // Block until at least one event is available
            events.wait();

            // PRIORITY 1: Drain all key events first — input is never starved
            for key in events.drain_input() {
                let action = input::map_key(key, &self.state);
                dirty |= self.update(action);
            }

            // PRIORITY 2: Drain all background events
            let bg_actions = events.drain_background();
            for action in bg_actions {
                dirty |= self.update(action);
            }

            if self.state.should_quit {
                break;
            }
        }

        // Signal all workflow executor threads to stop, then join them with a
        // 10-second bounded timeout. Threads that don't finish in time are
        // abandoned; the startup recovery path will reconcile their steps.
        self.workflow_shutdown.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        for handle in self.workflow_threads.drain(..) {
            loop {
                if handle.is_finished() {
                    let _ = handle.join();
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        Ok(())
    }

    /// Return a cloned background sender, or show an error modal and return `None`.
    ///
    /// Use this as a guard at the top of any action that requires the background
    /// channel (any action that spawns a thread). The three call sites in
    /// `modal_dialog.rs` (DeleteWorktree, UnregisterRepo, CancelWorkflow) all
    /// follow the same pattern — this method eliminates that duplication.
    pub(super) fn require_bg_tx(&mut self) -> Option<crate::event::BackgroundSender> {
        match self.bg_tx.clone() {
            Some(tx) => Some(tx),
            None => {
                self.state.modal = crate::state::Modal::Error {
                    message: BG_TX_NOT_READY.into(),
                };
                None
            }
        }
    }

    /// Handle an action by mutating state. Returns true if the UI needs a redraw.
    ///
    /// This thin wrapper delegates to `handle_action` and updates
    /// `status_message_at` whenever the status message presence changes, and
    /// `last_redraw_at` whenever a redraw is needed.
    pub(crate) fn update(&mut self, action: Action) -> bool {
        let had_message = self.state.status_message.is_some();
        // The tick no longer polls: the poller thread times its own polls. Any other
        // action (a key press, a view change) that changes the poll scope polls at once.
        // A refresh is left out so a poll never triggers the next one directly.
        let check_poll_scope = !matches!(action, Action::Tick | Action::WorkflowDataRefreshed(_));
        let dirty = self.handle_action(action);
        self.state.track_status_message_change(had_message);
        if check_poll_scope {
            self.request_workflow_poll(false);
        }
        if dirty {
            // Any redraw also refreshes the text that follows the clock.
            self.last_redraw_at = Instant::now();
        }
        dirty
    }
}
