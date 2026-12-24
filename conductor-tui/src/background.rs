use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use conductor_core::agent::AgentManager;
use conductor_core::config::{db_path, load_config, Config};
use conductor_core::db::open_database;
use conductor_core::error::ConductorError;
use conductor_core::github;
use conductor_core::github_app;
use conductor_core::issue_source::IssueSourceManager;
use conductor_core::repo::RepoManager;
use conductor_core::ticket_source::TicketSource;
use conductor_core::tickets::{TicketInput, TicketSyncer};
use conductor_core::workflow::WorkflowHistory;
use conductor_core::worktree::{MergedCleanup, WorktreeManager};
use rusqlite::Connection;

use crate::action::{Action, DataRefreshedPayload, WorkflowDataPayload};
use crate::event::BackgroundSender;

// Workflow terminal transition detection is now in conductor_core::notify::detect_workflow_terminal_transitions.

/// The longest the data poller goes without a load while nothing changes.
///
/// Some of what a load returns depends on the clock or the process table, not only on the
/// database: the time-left estimates of running runs, a queue runner whose process died (it
/// commits nothing), and the live turn counts read from agent logs. A load runs at least this
/// often so they don't freeze on screen.
pub const MAX_DATA_STALENESS: Duration = Duration::from_secs(60);

/// How often the data poller reaps orphaned runs and stale worktrees, in seconds.
const REAP_INTERVAL_SECS: i64 = 30;

/// The data poller's state: one long-lived connection and what the last good load saw.
///
/// A poll is skipped, with no queries, while `PRAGMA data_version` (other connections'
/// commits), `Connection::total_changes` (this connection's own writes) and the selected
/// worktree are unchanged since the last good load, and that load is under
/// [`MAX_DATA_STALENESS`] old.
pub struct DataPoller {
    conn: Connection,
    /// The selected worktree of the last good load; `None` before the first one.
    last_worktree: Option<Option<String>>,
    last_data_version: Option<i64>,
    /// `total_changes()` right after the last good load, so a later write on this
    /// connection, which `data_version` doesn't count, makes the next poll load.
    last_total_changes: u64,
    last_load_at: Option<Instant>,
    /// Each workflow's history for the time estimates, valid for `history_version`.
    history: HashMap<String, WorkflowHistory>,
    history_version: Option<i64>,
    /// Unix seconds of the last reap.
    last_reap: i64,
    /// Who cleaned up merged worktrees at the last reap: the server with this pid, or with
    /// `Some(None)` this TUI. `None` before the first.
    merged_cleanup_by: Option<Option<u32>>,
    /// Number of loads attempted.
    loads: u64,
    /// Number of workflow histories loaded.
    history_loads: u64,
}

impl DataPoller {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            last_worktree: None,
            last_data_version: None,
            last_total_changes: 0,
            last_load_at: None,
            history: HashMap::new(),
            history_version: None,
            last_reap: 0,
            merged_cleanup_by: None,
            loads: 0,
            history_loads: 0,
        }
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    #[cfg(test)]
    pub fn loads(&self) -> u64 {
        self.loads
    }

    #[cfg(test)]
    pub fn history_loads(&self) -> u64 {
        self.history_loads
    }

    /// The work done on every tick whether or not anything changed: the session spool drain,
    /// and at most every [`REAP_INTERVAL_SECS`] the reapers. `db` is this connection's path.
    ///
    /// Merged worktrees are the API server's to clean up. The TUI does it only while no server
    /// runs on this home (#4352).
    pub fn housekeeping(&mut self, db: &Path, config: &Config) {
        self.housekeeping_with(
            db,
            config,
            || conductor_core::process_registry::running_server().map(|server| server.pid),
            |wt_mgr| wt_mgr.cleanup_merged_worktrees(None),
        );
    }

    /// [`Self::housekeeping`] with the lookup of the running server's pid and the cleanup of
    /// merged worktrees given, so that tests can count the calls.
    fn housekeeping_with(
        &mut self,
        db: &Path,
        config: &Config,
        server_pid: impl Fn() -> Option<u32>,
        clean_merged: impl Fn(&WorktreeManager<'_>) -> conductor_core::error::Result<MergedCleanup>,
    ) {
        let conn = &self.conn;
        // Apply interactive-session hook events spooled while the database was
        // busy (#3160). Every tick; a `read_dir` when there is nothing to do.
        conductor_core::session::spool::drain_for_db(conn, db);

        // Reap orphaned runs whose subprocess PID is no longer live and clean up
        // stale worktrees whose artifacts persist on disk after merge/abandon.
        // Throttled to avoid subprocess liveness checks on every poll tick.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        if now - self.last_reap < REAP_INTERVAL_SECS {
            return;
        }
        self.last_reap = now;
        let agent_mgr = AgentManager::new(conn);
        let wt_mgr = WorktreeManager::new(conn, config);
        if let Err(e) = agent_mgr.reap_orphaned_runs() {
            tracing::warn!("reap_orphaned_runs failed: {e}");
        }
        if let Err(e) = agent_mgr.dismiss_expired_feedback_requests() {
            tracing::warn!("dismiss_expired_feedback_requests failed: {e}");
        }
        if let Err(e) = wt_mgr.reap_stale_worktrees() {
            tracing::warn!("reap_stale_worktrees failed: {e}");
        }
        if config.general.auto_cleanup_merged_branches {
            let server = server_pid();
            // Said when it changes, not at every reap.
            if self.merged_cleanup_by.replace(server) != Some(server) {
                match server {
                    Some(pid) => tracing::info!(
                        "leaving the cleanup of merged worktrees to the API server (pid {pid})"
                    ),
                    None => tracing::info!(
                        "no API server is running: the TUI cleans up merged worktrees"
                    ),
                }
            }
            if server.is_none() {
                match clean_merged(&wt_mgr) {
                    Ok(r) if r.cleaned > 0 => {
                        tracing::info!("Auto-cleaned {} merged worktree(s)", r.cleaned)
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("cleanup_merged_worktrees failed: {e}"),
                }
            }
        }
        // recover_stuck_steps_from_db opens its own write connection internally,
        // so the read `conn` and the write path don't deadlock on the same mutex
        // inside SqliteWorkflowPersistence. Surfaces open_database failures as
        // tracing::warn! instead of swallowing them silently.
        match conductor_core::workflow::recover_stuck_steps_from_db(conn, db) {
            Ok(n) if n > 0 => tracing::debug!("Recovered {n} stuck workflow step(s)"),
            Ok(_) => {}
            Err(e) => tracing::warn!("recover_stuck_steps_from_db failed: {e}"),
        }
        match conductor_core::workflow::reap_orphaned_workflow_runs(conn) {
            Ok(n) if n > 0 => tracing::debug!("Reaped {n} orphaned workflow run(s)"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_orphaned_workflow_runs failed: {e}"),
        }
        match conductor_core::workflow::reap_orphaned_script_steps(conn) {
            Ok(n) if n > 0 => tracing::debug!("Reaped {n} orphaned script step(s)"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_orphaned_script_steps failed: {e}"),
        }
        match conductor_core::workflow::reap_finalization_stuck_workflow_runs(conn, 60) {
            Ok(n) if n > 0 => {
                tracing::info!("Reaper finalized {n} stuck workflow run(s)")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}"),
        }
    }

    /// Load the dashboard data, or return `None` without a query when nothing changed since
    /// the last good load (see [`DataPoller`]). A failed load also returns `None`, and the
    /// next poll retries it.
    pub fn poll(
        &mut self,
        selected_worktree_id: Option<String>,
        config: &Config,
        now: Instant,
    ) -> Option<Box<DataRefreshedPayload>> {
        // Read the version before loading, so a commit that lands during the load
        // still shows up as a change on the next poll.
        let data_version = read_data_version(&self.conn);

        let fresh = self
            .last_load_at
            .is_some_and(|at| now.saturating_duration_since(at) < MAX_DATA_STALENESS);
        let unchanged = fresh
            && self.last_worktree.as_ref() == Some(&selected_worktree_id)
            && data_version.is_some()
            && data_version == self.last_data_version
            && self.conn.total_changes() == self.last_total_changes;
        if unchanged {
            return None;
        }

        // The history changes only when a run completes, which another connection commits.
        if data_version.is_none() || data_version != self.history_version {
            self.history.clear();
            self.history_version = data_version;
        }

        self.loads += 1;
        let loaded = load_poll_data(
            &self.conn,
            config,
            selected_worktree_id.clone(),
            &mut self.history,
            &mut self.history_loads,
        );
        match loaded {
            Ok(payload) => {
                self.last_worktree = Some(selected_worktree_id);
                self.last_data_version = data_version;
                self.last_total_changes = self.conn.total_changes();
                self.last_load_at = Some(now);
                Some(Box::new(payload))
            }
            Err(e) => {
                // Don't record the failed load: the next poll must retry it, and the UI
                // keeps its last good data.
                tracing::warn!("data poll failed, will retry: {e}");
                self.last_data_version = None;
                None
            }
        }
    }
}

/// Read `PRAGMA data_version`, which changes when another connection commits. Callers read
/// it before loading. A failed read returns `None`, which they treat as "changed" so the
/// poll loads anyway.
fn read_data_version(conn: &Connection) -> Option<i64> {
    match conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("reading PRAGMA data_version failed, loading anyway: {e}");
            None
        }
    }
}

/// The notification inputs of the last good load, kept for the ticks that skip the load.
#[derive(Default)]
struct NotifyInputs {
    pending_feedback_requests: Vec<conductor_core::agent::FeedbackRequest>,
    waiting_gate_steps: Vec<WaitingGateRow>,
    person_gate_steps: Vec<WaitingGateRow>,
}

/// The data poller thread's state between ticks, apart from the [`DataPoller`].
struct TickState {
    seen: HashMap<String, conductor_core::workflow::WorkflowRunStatus>,
    // On the first load `seen` is empty, so every pre-existing terminal run would
    // look like a fresh transition. Skip notifications until the map is seeded.
    initialized: bool,
    /// Fires `feedback.requested` and `gate.waiting`, and remembers which items it handled.
    pending_notifier: conductor_core::notify::PendingNotifier,
    /// `session.idle` queries the DB itself and remembers which idle periods it handled.
    session_idle_notifier: conductor_core::notify::SessionIdleNotifier,
    /// Reads interactive session transcripts for cost/token metrics and denied
    /// permissions (RFC 021 §9, §11). Keeps a denial-scan cursor between ticks.
    transcript_ingester: conductor_core::session::TranscriptIngester,
    /// Agent run terminal transition tracking (similar to workflow transitions).
    seen_agent_statuses: HashMap<String, conductor_core::agent::AgentRunStatus>,
    agent_initialized: bool,
    /// Incremental turn-counting state: run_id → (byte_offset, turn_count).
    /// Keyed by run ID (not worktree ID) so that a new run on the same
    /// worktree starts with a fresh offset instead of inheriting a stale one.
    turn_state: HashMap<String, (u64, i64)>,
    notify_inputs: NotifyInputs,
    /// Shared by every notification of a tick, built once.
    dedup_store: Arc<conductor_core::notify::SqliteDedupStore>,
}

impl TickState {
    fn new() -> Self {
        Self {
            seen: HashMap::new(),
            initialized: false,
            pending_notifier: conductor_core::notify::PendingNotifier::new(),
            session_idle_notifier: conductor_core::notify::SessionIdleNotifier::new(),
            transcript_ingester: conductor_core::session::TranscriptIngester::new(),
            seen_agent_statuses: HashMap::new(),
            agent_initialized: false,
            turn_state: HashMap::new(),
            notify_inputs: NotifyInputs::default(),
            dedup_store: Arc::new(conductor_core::notify::SqliteDedupStore::default_db()),
        }
    }

    /// Compute live turn counts incrementally, reusing byte offsets from
    /// the previous load so only newly-appended log bytes are parsed.
    fn fill_live_turns(&mut self, payload: &mut DataRefreshedPayload) {
        use conductor_core::agent::{count_turns_incremental, AgentRunStatus};

        let mut live_turns = HashMap::new();
        let mut live_run_ids = HashSet::new();
        for (wt_id, run) in &payload.latest_agent_runs {
            if run.status == AgentRunStatus::Running {
                if let Some(ref path) = run.log_file {
                    let (prev_offset, prev_count) =
                        self.turn_state.get(&run.id).copied().unwrap_or((0, 0));
                    let (new_offset, new_count) =
                        count_turns_incremental(path, prev_offset, prev_count);
                    self.turn_state
                        .insert(run.id.clone(), (new_offset, new_count));
                    live_turns.insert(wt_id.clone(), new_count);
                    live_run_ids.insert(run.id.clone());
                }
            }
        }
        // Prune entries for runs that are no longer active.
        self.turn_state
            .retain(|run_id, _| live_run_ids.contains(run_id));

        payload.live_turns_by_worktree = live_turns;
    }

    /// Fire the notifications a load can trigger: workflow and agent run terminal
    /// transitions and cost/duration spikes. They only change when the database does.
    fn fire_load_notifications(
        &mut self,
        conn: &Connection,
        config: &Config,
        payload: &DataRefreshedPayload,
    ) {
        let all_runs = payload
            .latest_workflow_runs_by_worktree
            .values()
            .chain(payload.active_non_worktree_workflow_runs.iter());
        let transitions = conductor_core::notify::detect_workflow_terminal_transitions(
            all_runs,
            &mut self.seen,
            &mut self.initialized,
        );
        let dedup_store = self.dedup_store.clone();
        // Build a run_id → ConductorWorkflowRun lookup for spike detection.
        let run_by_id: HashMap<&str, &conductor_core::workflow::ConductorWorkflowRun> = payload
            .latest_workflow_runs_by_worktree
            .values()
            .chain(payload.active_non_worktree_workflow_runs.iter())
            .map(|r| (r.id.as_str(), r))
            .collect();

        for t in transitions {
            let wf_ctx = crate::notify::NotificationCtx {
                conn,
                config: &config.notifications,
                hooks: config.notify_hooks(),
                dedup_store: dedup_store.clone(),
            };
            crate::notify::fire_workflow_notification(
                &wf_ctx,
                &crate::notify::WorkflowNotificationArgs {
                    run_id: &t.run_id,
                    workflow_name: &t.workflow_name,
                    target_label: t.target_label.as_deref(),
                    succeeded: t.succeeded,
                    parent_workflow_run_id: t.parent_workflow_run_id.as_deref(),
                    repo_slug: &t.repo_slug,
                    branch: &t.branch,
                    duration_ms: t.duration_ms,
                    ticket_url: None,
                    error: t.error.as_deref(),
                    repo_id: t.repo_id.as_deref(),
                    worktree_id: t.worktree_id.as_deref(),
                },
            );

            // Fire cost/duration spike notifications for completed root runs.
            if let Some(run) = run_by_id.get(t.run_id.as_str()) {
                conductor_core::notify::fire_spike_notifications(
                    conn,
                    &config.notifications,
                    config.notify_hooks(),
                    dedup_store.clone(),
                    &t,
                    &run.run,
                );
            }
        }

        // Detect agent run terminal transitions and fire notifications.
        // Build worktree_id → slug lookup for notification text.
        let wt_slugs: HashMap<&str, &str> = payload
            .worktrees
            .iter()
            .map(|wt| (wt.id.as_str(), wt.slug.as_str()))
            .collect();
        let runs_iter = payload.latest_agent_runs.iter().map(|(wt_id, run)| {
            let slug = wt_slugs.get(wt_id.as_str()).copied();
            (slug, run)
        });
        let transitions = conductor_core::notify::detect_agent_terminal_transitions(
            runs_iter,
            &mut self.seen_agent_statuses,
            &mut self.agent_initialized,
        );
        for t in transitions {
            crate::notify::fire_agent_run_notification(
                conn,
                &config.notifications,
                config.notify_hooks(),
                dedup_store.clone(),
                &crate::notify::AgentRunNotificationArgs {
                    run_id: &t.run_id,
                    worktree_slug: t.worktree_slug.as_deref(),
                    succeeded: t.succeeded,
                    error_msg: t.error_msg.as_deref(),
                    repo_slug: &t.repo_slug,
                    branch: &t.branch,
                    duration_ms: t.duration_ms,
                    ticket_url: None,
                },
            );
        }
    }

    /// The work of every tick, whether the load ran or was skipped: the transcript ingest,
    /// then the notifications that depend on the clock, from the last loaded inputs.
    fn fire_tick_notifications(&mut self, conn: &Connection, config: &Config) {
        // Ingest before notifications so a denial that moves a session to idle
        // can notify on this tick. This is the poller thread, not the UI thread.
        self.transcript_ingester.poll(conn, chrono::Utc::now());

        let dedup_store = self.dedup_store.clone();
        let inputs = &self.notify_inputs;

        // Fire feedback.requested and gate.waiting for items that started
        // waiting; the server's poller shares the claims.
        self.pending_notifier.poll(
            conn,
            &config.notifications,
            config.notify_hooks(),
            chrono::Utc::now(),
            &inputs.pending_feedback_requests,
            &inputs.person_gate_steps,
        );

        // Fire session.idle for interactive sessions idle past the delay.
        self.session_idle_notifier.poll(
            conn,
            &config.notifications,
            config.notify_hooks(),
            dedup_store.clone(),
            chrono::Utc::now(),
        );

        // Fire gate-pending-too-long notifications for any gate step that has
        // been waiting past the configured threshold.
        let now = chrono::Utc::now();
        for (step, workflow_name, target_label) in &inputs.waiting_gate_steps {
            if let Some(ref started_at_str) = step.started_at {
                let pending_ms = conductor_core::notify::gate_pending_ms(started_at_str, now);
                let (rs, br) = conductor_core::notify::parse_target_label(target_label.as_deref());
                crate::notify::fire_gate_pending_too_long_notification(
                    conn,
                    &config.notifications,
                    config.notify_hooks(),
                    dedup_store.clone(),
                    &crate::notify::GatePendingTooLongArgs {
                        step_id: &step.id,
                        step_name: &step.step_name,
                        workflow_run_id: &step.workflow_run_id,
                        workflow_name,
                        target_label: target_label.as_deref(),
                        pending_ms,
                        duration_ms: None,
                        repo_slug: rs,
                        branch: br,
                        repo_id: None,
                        worktree_id: None,
                    },
                );
            }
        }
    }
}

/// Spawn the DB poller thread. Every `interval` it does the housekeeping, then loads the
/// dashboard data and sends `DataRefreshed` unless nothing changed (see [`DataPoller`]).
/// `db_path` is the caller's database, never the default home's.
pub fn spawn_db_poller(
    tx: BackgroundSender,
    db_path: PathBuf,
    interval: Duration,
    selected_worktree_id: Arc<Mutex<Option<String>>>,
) {
    thread::spawn(move || {
        let mut poller: Option<DataPoller> = None;
        let mut state = TickState::new();
        loop {
            thread::sleep(interval);
            let sel_wt = selected_worktree_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if poller.is_none() {
                // Retry the open on every tick: a transient error such as SQLITE_BUSY must
                // not end data refreshes for the whole session.
                match open_database(&db_path) {
                    Ok(conn) => poller = Some(DataPoller::new(conn)),
                    Err(e) => {
                        tracing::warn!(
                            "data poller could not open {}, will retry: {e}",
                            db_path.display()
                        );
                        continue;
                    }
                }
            }
            let Some(poller) = poller.as_mut() else {
                continue;
            };
            let config = load_config().unwrap_or_else(|e| {
                tracing::warn!("config parse error (using defaults): {e}");
                Config::default()
            });

            poller.housekeeping(&db_path, &config);
            let loaded = poller.poll(sel_wt, &config, Instant::now());
            if let Some(mut payload) = loaded {
                state.fill_live_turns(&mut payload);
                state.fire_load_notifications(poller.conn(), &config, &payload);
                // Only the notifiers read these, so move them out rather than copy them.
                state.notify_inputs = NotifyInputs {
                    pending_feedback_requests: std::mem::take(
                        &mut payload.pending_feedback_requests,
                    ),
                    waiting_gate_steps: std::mem::take(&mut payload.waiting_gate_steps),
                    person_gate_steps: std::mem::take(&mut payload.person_gate_steps),
                };
                if !tx.send(Action::DataRefreshed(payload)) {
                    break;
                }
            }
            state.fire_tick_notifications(poller.conn(), &config);
        }
    });
}

/// Run `f` only when `enabled` is true; return an empty `Vec` otherwise.
fn query_if_enabled<T>(enabled: bool, f: impl FnOnce() -> Vec<T>) -> Vec<T> {
    if enabled {
        f()
    } else {
        vec![]
    }
}

/// A waiting gate step with its workflow name and target label.
type WaitingGateRow = (
    conductor_core::workflow::WorkflowRunStep,
    String,
    Option<String>,
);

/// Load pending feedback requests, every waiting gate step (for `gate.pending_too_long`) and
/// the gate steps that wait for a person (for `gate.waiting`) for the notification loop.
/// All come back empty when no notification sink is configured.
fn load_notification_queries(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
) -> (
    Vec<conductor_core::agent::FeedbackRequest>,
    Vec<WaitingGateRow>,
    Vec<WaitingGateRow>,
) {
    let needed = config.notification_sink_configured();
    let pending_feedback_requests = query_if_enabled(needed, || {
        AgentManager::new(conn)
            .list_all_pending_feedback_requests()
            .unwrap_or_else(|e| {
                tracing::warn!("list_all_pending_feedback_requests failed: {e}");
                vec![]
            })
    });
    let waiting_gate_steps = query_if_enabled(needed, || {
        conductor_core::workflow::list_all_waiting_gate_steps(conn).unwrap_or_else(|e| {
            tracing::warn!("list_all_waiting_gate_steps failed: {e}");
            vec![]
        })
    });
    let person_gate_steps = query_if_enabled(needed, || {
        conductor_core::workflow::list_person_waiting_gates(conn).unwrap_or_else(|e| {
            tracing::warn!("list_person_waiting_gates failed: {e}");
            vec![]
        })
    });
    (
        pending_feedback_requests,
        waiting_gate_steps,
        person_gate_steps,
    )
}

/// Build fallback `AgentRunEvent`s by parsing log files for runs that lack DB event records.
/// Called on the background thread so file I/O never blocks the TUI main thread.
fn build_fallback_events(
    runs: &[conductor_core::agent::AgentRun],
) -> Vec<conductor_core::agent::AgentRunEvent> {
    use conductor_core::agent::{parse_agent_log, AgentRunEvent};

    let mut fallback = Vec::new();
    for run in runs {
        if let Some(ref path) = run.log_file {
            let events = parse_agent_log(path);
            for ev in events {
                fallback.push(AgentRunEvent {
                    id: conductor_core::new_id(),
                    run_id: run.id.clone(),
                    kind: ev.kind,
                    summary: ev.summary,
                    started_at: run.started_at.clone(),
                    ended_at: None,
                    metadata: None,
                });
            }
        }
    }
    fallback
}

/// Load the dashboard data on `conn`. Returns the error of the first query the dashboard
/// can't do without that fails.
///
/// `selected_worktree_id` scopes the agent-event query to the currently-viewed
/// worktree only, preventing a full table scan on every load. `history` holds each
/// workflow's history for the time estimates; a workflow missing from it is loaded and
/// counted in `history_loads`.
fn load_poll_data(
    conn: &Connection,
    config: &Config,
    selected_worktree_id: Option<String>,
    history: &mut HashMap<String, WorkflowHistory>,
    history_loads: &mut u64,
) -> Result<DataRefreshedPayload, ConductorError> {
    let repo_mgr = RepoManager::new(conn, config);
    let wt_mgr = WorktreeManager::new(conn, config);
    let ticket_syncer = TicketSyncer::new(conn);
    let agent_mgr = AgentManager::new(conn);
    let repos = repo_mgr.list()?;
    let worktrees = wt_mgr.list(None, true)?;
    let tickets = ticket_syncer.list(None)?;
    let ticket_labels = ticket_syncer.get_all_labels().unwrap_or_default();
    let ticket_dependencies = ticket_syncer.get_all_dependencies().unwrap_or_default();
    let latest_agent_runs = agent_mgr.latest_runs_by_worktree().unwrap_or_default();
    let takeover_links =
        conductor_core::session::takeover::takeover_links(conn).unwrap_or_default();
    let ticket_agent_totals = agent_mgr.totals_by_ticket_all().unwrap_or_default();
    let completed_token_totals_by_worktree = agent_mgr.totals_by_worktree().unwrap_or_default();

    // Fetch agent events only for the currently-selected worktree (scoped query).
    // Fall back to log-file parsing for pre-DB-event runs.
    let (worktree_agent_events, worktree_agent_events_id) =
        if let Some(ref wt_id) = selected_worktree_id {
            let mut events = agent_mgr
                .list_events_for_worktree(wt_id)
                .unwrap_or_default();
            if events.is_empty() {
                let mut runs = agent_mgr.list_for_worktree(wt_id).unwrap_or_default();
                runs.reverse();
                events = build_fallback_events(&runs);
            }
            (events, Some(wt_id.clone()))
        } else {
            (Vec::new(), None)
        };

    use conductor_core::workflow::WorkflowRunStatus;
    // Build a per-worktree map of the most recent *root* run for inline indicators.
    // Using list_root_workflow_runs ensures the parent run wins the per-worktree slot
    // rather than a concurrently-active child sub-workflow run.
    // Fetch recent runs sorted DESC; the first entry per worktree_id wins.
    let mut latest_workflow_runs_by_worktree = HashMap::new();
    for run in conductor_core::workflow::list_root_workflow_runs(conn, 100).unwrap_or_default() {
        // Skip ephemeral runs (no registered worktree) — they have no worktree
        // entry to display inline indicators for.
        if let Some(ref wt_id) = run.worktree_id {
            latest_workflow_runs_by_worktree
                .entry(wt_id.clone())
                .or_insert(run);
        }
    }

    // Fetch active non-worktree workflow runs (repo/ticket-targeted).
    let active_non_worktree_workflow_runs =
        conductor_core::workflow::list_active_non_worktree_workflow_runs(conn, 50)
            .unwrap_or_default();

    // Collect IDs of active runs to fetch current step summaries in a single batch query.
    let active_run_ids: Vec<String> = latest_workflow_runs_by_worktree
        .values()
        .filter(|r| {
            matches!(
                r.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Waiting
            )
        })
        .map(|r| r.id.clone())
        .chain(
            active_non_worktree_workflow_runs
                .iter()
                .map(|r| r.id.clone()),
        )
        .collect();
    let active_run_id_refs: Vec<&str> = active_run_ids.iter().map(|s| s.as_str()).collect();
    let (workflow_step_summaries, workflow_current_step_attempts) =
        conductor_core::workflow::get_step_summaries_and_attempts_for_runs(
            conn,
            &active_run_id_refs,
        )
        .unwrap_or_else(|e| {
            tracing::warn!("get_step_summaries_and_attempts_for_runs failed: {e}");
            Default::default()
        });

    // ── Time estimation for active workflow runs ──
    let workflow_run_estimates = {
        use conductor_core::workflow::estimation;
        use conductor_core::workflow::{ConductorWorkflowRun, WorkflowRunStatus};

        let mut estimates = HashMap::new();
        let active_runs: Vec<&ConductorWorkflowRun> = latest_workflow_runs_by_worktree
            .values()
            .chain(active_non_worktree_workflow_runs.iter())
            .filter(|r| {
                matches!(
                    r.status,
                    WorkflowRunStatus::Running | WorkflowRunStatus::Pending
                )
            })
            .collect();

        // Batch-fetch steps for all active runs to avoid one query per run.
        let active_est_run_ids: Vec<String> = active_runs.iter().map(|r| r.id.clone()).collect();
        let active_est_run_id_refs: Vec<&str> =
            active_est_run_ids.iter().map(|s| s.as_str()).collect();
        let all_steps_by_run =
            conductor_core::workflow::get_steps_for_runs(conn, &active_est_run_id_refs)
                .unwrap_or_default();
        // The waits don't count in the time a run has spent so far.
        let waits_by_run = conductor_core::workflow::load_run_waits_or_none(
            conn,
            &active_est_run_id_refs,
            chrono::Utc::now(),
        );

        // Each workflow's history comes from the poller's cache, loaded on a miss. A failed
        // load is used empty for this load and not cached, so the next load retries it.
        let empty_history = WorkflowHistory::default();
        for run in &active_runs {
            let name = run.workflow_name.as_str();
            if !history.contains_key(name) {
                *history_loads += 1;
                match conductor_core::workflow::load_workflow_history(conn, name) {
                    Ok(h) => {
                        history.insert(name.to_string(), h);
                    }
                    Err(e) => tracing::warn!("load_workflow_history({name}) failed: {e}"),
                }
            }
            let wf_history = history.get(name).unwrap_or(&empty_history);

            let steps = all_steps_by_run
                .get(&run.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let estimate = wf_history.estimate_run(
                steps,
                estimation::extract_llm_estimate_ms(steps),
                &run.started_at,
                conductor_core::workflow::waits_of(&waits_by_run, &run.id),
            );
            if let Some(est) = estimate.remaining {
                estimates.insert(run.id.clone(), est);
            }
        }
        estimates
    };

    // Only run notification-specific queries when a notification sink is configured:
    // desktop/Slack (`[notifications] enabled`) or at least one `[[notify.hooks]]` entry.
    let (pending_feedback_requests, waiting_gate_steps, person_gate_steps) =
        load_notification_queries(conn, config);

    // Live turn counts are computed incrementally by the background loop caller.
    // Return an empty map here; the loop merges in the incremental state.
    let live_turns_by_worktree = HashMap::new();

    let needs_you = crate::state::load_needs_you(conn, config);

    Ok(DataRefreshedPayload {
        repos,
        worktrees,
        tickets,
        ticket_labels,
        ticket_dependencies,
        latest_agent_runs,
        takeover_links,
        ticket_agent_totals,
        latest_workflow_runs_by_worktree,
        workflow_step_summaries,
        workflow_current_step_attempts,
        active_non_worktree_workflow_runs,
        pending_feedback_requests,
        waiting_gate_steps,
        person_gate_steps,
        live_turns_by_worktree,
        worktree_agent_events,
        worktree_agent_events_id,
        workflow_run_estimates,
        completed_token_totals_by_worktree,
        needs_you,
    })
}

/// Spawn the stale-process poller. Reads the process registry (file I/O and a few
/// `stat` calls) off the main thread every `interval`, with a first check shortly
/// after startup, and sends `StaleProcesses`.
pub fn spawn_stale_process_poller(tx: BackgroundSender, interval: Duration) {
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        loop {
            let stale = conductor_core::process_registry::stale_processes();
            let action = Action::StaleProcesses {
                count: stale.len(),
                tui_is_stale: stale.iter().any(|s| s.is_self),
            };
            if !tx.send(action) {
                break;
            }
            thread::sleep(interval);
        }
    });
}

/// Spawn the ticket sync timer. Syncs all repos every `interval`.
pub fn spawn_ticket_sync(tx: BackgroundSender, interval: Duration) {
    thread::spawn(move || loop {
        thread::sleep(interval);
        sync_all_tickets(&tx);
    });
}

/// Spawn a one-shot ticket sync for all repos. Sends per-repo
/// `TicketSyncComplete`/`TicketSyncFailed` actions followed by a final
/// `TicketSyncDone` when all repos have been processed.
pub fn spawn_ticket_sync_once(tx: BackgroundSender) {
    thread::spawn(move || {
        sync_all_tickets(&tx);
        if !tx.send(Action::TicketSyncDone) {
            tracing::warn!("failed to send TicketSyncDone: channel closed");
        }
    });
}

fn sync_all_tickets(tx: &BackgroundSender) {
    let db = db_path();
    let Ok(conn) = open_database(&db) else { return };
    let Ok(config) = load_config() else { return };

    let repo_mgr = RepoManager::new(&conn, &config);
    let Ok(repos) = repo_mgr.list() else { return };

    let syncer = TicketSyncer::new(&conn).with_hooks(config.notify_hooks());
    let source_mgr = IssueSourceManager::new(&conn);

    for repo in repos {
        let repo_owner = github::parse_github_remote(&repo.remote_url)
            .map(|(o, _)| o)
            .unwrap_or_default();
        let token_res =
            github_app::resolve_named_app_token(&config, None, &repo_owner, "github-issues-sync");
        let token = token_res.token();
        if !sync_sources_for_repo(
            tx,
            &conn,
            &syncer,
            &source_mgr,
            &repo.id,
            &repo.slug,
            &repo.remote_url,
            token,
        ) {
            return;
        }
    }
}

/// Sync issues for a single repo using the given fetch closure, returning the appropriate Action.
fn sync_repo(
    syncer: &TicketSyncer,
    repo_id: &str,
    repo_slug: &str,
    source_type: &str,
    fetch: impl FnOnce() -> Result<Vec<TicketInput>, ConductorError>,
) -> Action {
    match fetch() {
        Ok(tickets) => {
            let synced_ids: Vec<&str> = tickets.iter().map(|t| t.source_id.as_str()).collect();
            match syncer.upsert_tickets(repo_id, &tickets) {
                Ok(count) => {
                    if let Err(e) = syncer.close_missing_tickets(repo_id, source_type, &synced_ids)
                    {
                        tracing::warn!("close_missing_tickets failed for {repo_slug}: {e}");
                    }
                    if let Err(e) = syncer.mark_worktrees_for_closed_tickets(repo_id) {
                        tracing::warn!(
                            "mark_worktrees_for_closed_tickets failed for {repo_slug}: {e}"
                        );
                    }
                    Action::TicketSyncComplete {
                        repo_slug: repo_slug.to_string(),
                        count,
                    }
                }
                Err(e) => Action::TicketSyncFailed {
                    repo_slug: repo_slug.to_string(),
                    error: e.to_string(),
                },
            }
        }
        Err(e) => Action::TicketSyncFailed {
            repo_slug: repo_slug.to_string(),
            error: e.to_string(),
        },
    }
}

/// Staleness threshold for auto-sync: skip sync if tickets were synced within this duration.
pub const TICKET_SYNC_STALE_SECS: i64 = 300; // 5 minutes

/// Sync sources for a single repo, sending per-source actions to `tx`.
/// Returns `false` if the channel is closed (caller should stop).
///
/// First heals a GitHub rename (`heal_github_rename_or_keep`), so the sources and the
/// no-sources fallback sync under the repo's current name. A failed check is
/// logged and the sync goes on.
#[allow(clippy::too_many_arguments)]
fn sync_sources_for_repo(
    tx: &BackgroundSender,
    conn: &rusqlite::Connection,
    syncer: &TicketSyncer,
    source_mgr: &IssueSourceManager,
    repo_id: &str,
    repo_slug: &str,
    remote_url: &str,
    token: Option<&str>,
) -> bool {
    let remote_url = conductor_core::tickets::heal_github_rename_or_keep(
        conn, repo_id, repo_slug, remote_url, token,
    );
    sync_sources_for_repo_with(
        tx,
        syncer,
        source_mgr,
        repo_id,
        repo_slug,
        &remote_url,
        token,
        |ts, tok| ts.sync(tok),
    )
}

/// [`sync_sources_for_repo`] with the per-source fetch injected, so tests can
/// drive the loop without calling `gh` or `acli`. A source that can't be built
/// (an unknown or removed type) is reported and the loop moves on.
#[allow(clippy::too_many_arguments)]
fn sync_sources_for_repo_with(
    tx: &BackgroundSender,
    syncer: &TicketSyncer,
    source_mgr: &IssueSourceManager,
    repo_id: &str,
    repo_slug: &str,
    remote_url: &str,
    token: Option<&str>,
    fetch: impl Fn(&TicketSource, Option<&str>) -> Result<Vec<TicketInput>, ConductorError>,
) -> bool {
    let sources = source_mgr.list(repo_id).unwrap_or_default();

    if sources.is_empty() {
        // Backward compat: auto-detect GitHub from remote_url
        if let Some((owner, name)) = github::parse_github_remote(remote_url) {
            let action = sync_repo(syncer, repo_id, repo_slug, "github", || {
                github::sync_github_issues(&owner, &name, token)
            });
            if !tx.send(action) {
                return false;
            }
        }
    } else {
        for source in sources {
            let action = match TicketSource::from_issue_source(&source) {
                Ok(ts) => {
                    let source_type = ts.source_type_str();
                    sync_repo(syncer, repo_id, repo_slug, source_type, || {
                        fetch(&ts, token)
                    })
                }
                Err(e) => Action::TicketSyncFailed {
                    repo_slug: repo_slug.to_string(),
                    error: e.to_string(),
                },
            };
            if !tx.send(action) {
                return false;
            }
        }
    }
    true
}

/// Spawn a one-shot ticket sync for a single repo. Checks staleness inside the
/// background thread, then sends per-source `TicketSyncComplete`/`TicketSyncFailed`
/// actions followed by `TicketSyncDone`.
pub fn spawn_ticket_sync_for_repo(
    tx: BackgroundSender,
    repo_id: String,
    repo_slug: String,
    remote_url: String,
    force: bool,
) {
    thread::spawn(move || {
        let db = db_path();
        let conn = match open_database(&db) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(Action::TicketSyncFailed {
                    repo_slug: repo_slug.clone(),
                    error: format!("failed to open database: {e}"),
                });
                let _ = tx.send(Action::TicketSyncDone);
                return;
            }
        };
        let config = match load_config() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(Action::TicketSyncFailed {
                    repo_slug: repo_slug.clone(),
                    error: format!("failed to load config: {e}"),
                });
                let _ = tx.send(Action::TicketSyncDone);
                return;
            }
        };

        // Check staleness: skip sync if tickets were synced recently.
        let syncer = TicketSyncer::new(&conn);
        let is_stale = match syncer.latest_synced_at(&repo_id) {
            Ok(Some(ts)) => chrono::DateTime::parse_from_rfc3339(&ts)
                .map(|dt| {
                    chrono::Utc::now().signed_duration_since(dt).num_seconds()
                        > TICKET_SYNC_STALE_SECS
                })
                .unwrap_or(true),
            Ok(None) => true,
            Err(_) => true,
        };

        if !force && !is_stale {
            let _ = tx.send(Action::TicketSyncDone);
            return;
        }

        let source_mgr = IssueSourceManager::new(&conn);
        let repo_owner = github::parse_github_remote(&remote_url)
            .map(|(o, _)| o)
            .unwrap_or_default();
        let token_res =
            github_app::resolve_named_app_token(&config, None, &repo_owner, "github-issues-sync");
        let token = token_res.token();

        sync_sources_for_repo(
            &tx,
            &conn,
            &syncer,
            &source_mgr,
            &repo_id,
            &repo_slug,
            &remote_url,
            token,
        );

        let _ = tx.send(Action::TicketSyncDone);
    });
}

/// How often the workflow poller checks for changes when nothing asks it to poll sooner.
pub const WORKFLOW_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Everything a workflow poll reads from the main thread's state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowPollScope {
    pub worktree_id: Option<String>,
    pub repo_id: Option<String>,
    pub selected_run_id: Option<String>,
    pub selected_step_child_run_id: Option<String>,
    /// Whether the runs list (workflow column or `WorkflowRunDetail`) is on screen.
    /// The steps of all listed runs load only while it is.
    pub runs_list_visible: bool,
}

/// A request from the main thread to the workflow poller.
#[derive(Debug, Clone)]
pub struct PollRequest {
    pub scope: WorkflowPollScope,
    /// Load even when neither the scope nor the database changed.
    pub immediate: bool,
}

/// The workflow poller's state: one long-lived connection and what the last load saw.
///
/// A timed poll (`poll(None)`) of an unchanged scope is skipped while
/// `PRAGMA data_version` is unchanged, i.e. no other connection has committed.
pub struct WorkflowPoller {
    conn: Connection,
    last_scope: Option<WorkflowPollScope>,
    last_data_version: Option<i64>,
    /// Number of full loads performed.
    loads: u64,
}

impl WorkflowPoller {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            last_scope: None,
            last_data_version: None,
            loads: 0,
        }
    }

    #[cfg(test)]
    pub fn loads(&self) -> u64 {
        self.loads
    }

    /// `None` is a timed poll of the last scope; `Some(req)` is a request from the main thread.
    /// Returns the `WorkflowDataRefreshed` action when it loaded, `None` when it skipped.
    pub fn poll(&mut self, req: Option<PollRequest>) -> Option<Action> {
        let (scope, immediate) = match req {
            Some(req) => (req.scope, req.immediate),
            None => (self.last_scope.clone()?, false),
        };

        // Read the version before loading, so a commit that lands during the load
        // still shows up as a change on the next timed poll.
        let data_version = read_data_version(&self.conn);

        let unchanged = !immediate
            && self.last_scope.as_ref() == Some(&scope)
            && data_version.is_some()
            && data_version == self.last_data_version;
        if unchanged {
            return None;
        }

        self.loads += 1;
        match poll_workflow_data(&self.conn, &scope) {
            Ok(action) => {
                self.last_scope = Some(scope);
                self.last_data_version = data_version;
                Some(action)
            }
            Err(e) => {
                // Don't record the failed load: the next timed poll must retry it,
                // and the UI keeps its last good data instead of getting empty runs.
                tracing::warn!("workflow poll failed, will retry: {e}");
                self.last_scope = Some(scope);
                self.last_data_version = None;
                None
            }
        }
    }
}

/// Spawn the workflow poller: one thread that owns one database connection.
///
/// It waits for a [`PollRequest`] on the returned channel for up to `interval`.
/// A request loads at once; a timeout is a timed poll of the last scope, skipped
/// when nothing changed. The thread exits when the channel or `tx` closes.
pub fn spawn_workflow_poller(
    tx: BackgroundSender,
    db_path: PathBuf,
    interval: Duration,
) -> mpsc::Sender<PollRequest> {
    let (req_tx, req_rx) = mpsc::channel::<PollRequest>();
    thread::spawn(move || {
        let mut poller: Option<WorkflowPoller> = None;
        // A request received while the connection could not be opened, kept for the retry.
        let mut pending: Option<PollRequest> = None;
        loop {
            let req = match req_rx.recv_timeout(interval) {
                Ok(mut req) => {
                    // Coalesce queued requests: keep the latest scope, and load if any was immediate.
                    while let Ok(next) = req_rx.try_recv() {
                        let immediate = req.immediate || next.immediate;
                        req = PollRequest {
                            scope: next.scope,
                            immediate,
                        };
                    }
                    Some(req)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let req = match (req, pending.take()) {
                (Some(r), Some(p)) => Some(PollRequest {
                    scope: r.scope,
                    immediate: r.immediate || p.immediate,
                }),
                (r, p) => r.or(p),
            };
            if poller.is_none() {
                // Retry the open on every wake-up: a transient error such as SQLITE_BUSY must not
                // end workflow refreshes for the whole session.
                match open_database(&db_path) {
                    Ok(conn) => poller = Some(WorkflowPoller::new(conn)),
                    Err(e) => {
                        tracing::warn!(
                            "workflow poller could not open {}, will retry: {e}",
                            db_path.display()
                        );
                        pending = req.map(|r| PollRequest {
                            immediate: true,
                            ..r
                        });
                        continue;
                    }
                }
            }
            if let Some(action) = poller.as_mut().and_then(|p| p.poll(req)) {
                if !tx.send(action) {
                    break;
                }
            }
        }
    });
    req_tx
}

fn poll_workflow_data(
    conn: &Connection,
    scope: &WorkflowPollScope,
) -> Result<Action, ConductorError> {
    let selected_run_id = scope.selected_run_id.as_deref();

    let runs = if let Some(wt_id) = scope.worktree_id.as_deref() {
        conductor_core::workflow::list_workflow_runs(conn, wt_id)?
    } else if let Some(rid) = scope.repo_id.as_deref() {
        conductor_core::workflow::list_workflow_runs_for_repo(conn, rid, 50)?
    } else {
        conductor_core::workflow::list_all_workflow_runs(conn, 50)?
    };
    let steps = if let Some(run_id) = selected_run_id {
        conductor_core::workflow::get_workflow_steps(conn, run_id)?
    } else {
        Vec::new()
    };
    // Labelled from the full step list; the main thread collapses loop iterations later.
    let step_attempts = match selected_run_id {
        Some(run_id) => conductor_core::workflow::step_attempts_or_empty(conn, run_id, &steps),
        None => Default::default(),
    };

    // The steps of all listed runs feed only the runs list, so load them only while it is drawn.
    let all_run_steps = scope
        .runs_list_visible
        .then(|| load_all_run_steps(conn, &runs));

    // Load fan-out items for all foreach steps in the selected run (single batch query).
    let foreach_step_ids: Vec<&str> = steps
        .iter()
        .filter(|s| s.role == conductor_core::workflow::STEP_ROLE_FOREACH)
        .map(|s| s.id.as_str())
        .collect();
    let fan_out_items =
        match conductor_core::workflow::get_fan_out_items_for_steps(conn, &foreach_step_ids) {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!("get_fan_out_items_for_steps failed: {e}");
                std::collections::HashMap::new()
            }
        };

    // Load agent events for the selected step's child run
    let agent_mgr = AgentManager::new(conn);
    let (step_agent_events, step_agent_run) =
        if let Some(child_run_id) = scope.selected_step_child_run_id.as_deref() {
            let events = agent_mgr.list_events_for_run(child_run_id)?;
            let run = agent_mgr.get_run(child_run_id).ok().flatten();
            (events, run)
        } else {
            (Vec::new(), None)
        };

    Ok(Action::WorkflowDataRefreshed(Box::new(
        WorkflowDataPayload {
            workflow_runs: runs,
            workflow_steps: steps,
            workflow_step_attempts: step_attempts,
            step_agent_events,
            step_agent_run,
            all_run_steps,
            fan_out_items,
        },
    )))
}

/// Steps for every listed run, plus the steps of their parents outside the list.
fn load_all_run_steps(
    conn: &Connection,
    runs: &[conductor_core::workflow::ConductorWorkflowRun],
) -> std::collections::HashMap<String, Vec<conductor_core::workflow::WorkflowRunStep>> {
    // Batch-fetch steps for ALL runs (not just leaves) so that:
    // 1. Direct-call steps on non-leaf parents are available for interleaving
    // 2. Step detail panel works for non-leaf parents
    let all_run_ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    let mut all_run_steps = match conductor_core::workflow::get_steps_for_runs(conn, &all_run_ids) {
        Ok(steps) => steps,
        Err(e) => {
            tracing::warn!("get_steps_for_runs failed for runs {:?}: {e}", all_run_ids);
            Default::default()
        }
    };

    // Ancestor fetch: collect parent_workflow_run_id values that aren't in the
    // current run set and fetch their steps too. This covers global/repo 50-run-limit
    // mode where the parent may be outside the paginated window.
    let known_ids: std::collections::HashSet<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    let ancestor_ids: Vec<String> = runs
        .iter()
        .filter_map(|r| r.parent_workflow_run_id.as_deref())
        .filter(|pid| !known_ids.contains(pid))
        .map(|s| s.to_string())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if !ancestor_ids.is_empty() {
        let ancestor_refs: Vec<&str> = ancestor_ids.iter().map(|s| s.as_str()).collect();
        match conductor_core::workflow::get_steps_for_runs(conn, &ancestor_refs) {
            Ok(ancestor_steps) => all_run_steps.extend(ancestor_steps),
            Err(e) => {
                tracing::warn!(
                    "get_steps_for_runs failed for ancestor runs {:?}: {e}",
                    ancestor_ids
                );
            }
        }
    }
    all_run_steps
}

/// Module-level flag: true while a PR fetch thread is running.
/// Declared at module level so `PrFetchGuard` can reset it on drop (panic-safe).
static PR_FETCH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// RAII guard that clears `PR_FETCH_IN_FLIGHT` on drop, even if the thread panics.
struct PrFetchGuard;

impl Drop for PrFetchGuard {
    fn drop(&mut self) {
        PR_FETCH_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// Spawn a one-shot PR fetch for a single repo. Sends `Action::PrsRefreshed`
/// with the results (or an empty list if `gh` is unavailable).
///
/// A static in-flight guard prevents concurrent `gh` subprocesses when the
/// user navigates quickly between repos. The guard is RAII so a thread panic cannot
/// leave the flag stuck `true`.
pub fn spawn_pr_fetch_once(tx: BackgroundSender, remote_url: String, repo_id: String) {
    if PR_FETCH_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        // A fetch is already running; skip to avoid redundant `gh` subprocesses.
        return;
    }
    thread::spawn(move || {
        let _guard = PrFetchGuard;
        let prs = conductor_core::github::list_open_prs(&remote_url).unwrap_or_default();
        let _ = tx.send(Action::PrsRefreshed { repo_id, prs });
    });
}

/// Spawn a one-shot load of the Needs you list on its own connection to `db_path`, and send
/// `NeedsYouLoaded`. The caller passes its own connection's path, never the default home's.
pub fn spawn_needs_you_load(
    tx: BackgroundSender,
    db_path: std::path::PathBuf,
    config: conductor_core::config::Config,
) {
    thread::spawn(move || {
        let view = match open_database(&db_path) {
            Ok(conn) => crate::state::load_needs_you(&conn, &config),
            Err(e) => {
                tracing::warn!("needs-you: opening the database failed: {e}");
                crate::state::NeedsYouView::failed(format!(
                    "Needs you: opening the database failed: {e}"
                ))
            }
        };
        let _ = tx.send(Action::NeedsYouLoaded(Box::new(view)));
    });
}

/// Spawn a one-shot background operation for blocking tasks.
#[allow(dead_code)]
pub fn spawn_blocking(tx: BackgroundSender, f: impl FnOnce() -> Action + Send + 'static) {
    thread::spawn(move || {
        let action = f();
        let _ = tx.send(action);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    // ── notification query gating ─────────────────────────────────────

    fn hooks_only_config() -> conductor_core::config::Config {
        let mut config = conductor_core::config::Config::default();
        config.notifications.enabled = false;
        config.notify.hooks = vec![conductor_core::config::HookConfig {
            on: "*".into(),
            run: Some("true".into()),
            ..Default::default()
        }];
        config
    }

    #[test]
    fn notification_sink_configured_cases() {
        let mut config = conductor_core::config::Config::default();
        assert!(!config.notification_sink_configured());
        config.notifications.enabled = true;
        assert!(config.notification_sink_configured());
        assert!(hooks_only_config().notification_sink_configured());
    }

    fn seed_feedback_and_gate() -> rusqlite::Connection {
        use conductor_core::test_helpers::{insert_test_agent_run, insert_test_wf_run, setup_db};
        let conn = setup_db();
        insert_test_agent_run(&conn, "ar1", "w1");
        AgentManager::new(&conn)
            .request_feedback("ar1", "need input", None)
            .unwrap();
        insert_test_wf_run(&conn, "wr1", "wf", "waiting", None);
        conductor_core::test_helpers::insert_test_wf_step(
            &conn,
            "s1",
            "wr1",
            "approval",
            "gate",
            "waiting",
            0,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = 's1'",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn load_notification_queries_hooks_only_returns_feedback_and_gates() {
        let conn = seed_feedback_and_gate();
        let (feedback, gates, person_gates) =
            load_notification_queries(&conn, &hooks_only_config());
        assert_eq!(feedback.len(), 1);
        assert_eq!(gates.len(), 1);
        assert_eq!(person_gates.len(), 1);
    }

    #[test]
    fn load_notification_queries_lists_a_pr_checks_gate_for_pending_too_long_only() {
        let conn = seed_feedback_and_gate();
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'pr_checks' WHERE id = 's1'",
            [],
        )
        .unwrap();
        let (_, gates, person_gates) = load_notification_queries(&conn, &hooks_only_config());
        assert_eq!(gates.len(), 1);
        assert!(person_gates.is_empty());
    }

    #[test]
    fn load_notification_queries_default_config_returns_nothing() {
        let conn = seed_feedback_and_gate();
        let (feedback, gates, person_gates) =
            load_notification_queries(&conn, &conductor_core::config::Config::default());
        assert!(feedback.is_empty());
        assert!(gates.is_empty());
        assert!(person_gates.is_empty());
    }

    // ── query_if_enabled ──────────────────────────────────────────────

    #[test]
    fn query_if_enabled_returns_result_when_true() {
        let result = query_if_enabled(true, || vec![1, 2, 3]);
        assert_eq!(result, vec![1, 2, 3]);
    }

    #[test]
    fn query_if_enabled_returns_empty_when_false() {
        let result: Vec<i32> = query_if_enabled(false, || vec![1, 2, 3]);
        assert!(result.is_empty());
    }

    #[test]
    fn query_if_enabled_closure_not_called_when_false() {
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_clone = called.clone();
        let _: Vec<i32> = query_if_enabled(false, move || {
            called_clone.store(true, Ordering::SeqCst);
            vec![1]
        });
        assert!(!called.load(Ordering::SeqCst));
    }

    // ── sync_repo ─────────────────────────────────────────────────────

    #[test]
    fn sync_repo_returns_ticket_sync_complete_on_success() {
        let conn = conductor_core::test_helpers::setup_db();
        let syncer = TicketSyncer::new(&conn);

        let ticket = TicketInput {
            source_type: "github".into(),
            source_id: "42".into(),
            title: "Test issue".into(),
            body: "".into(),
            state: "open".into(),
            labels: vec![],
            assignee: None,
            priority: None,
            url: "https://example.com".into(),
            raw_json: None,
            label_details: vec![],
            blocked_by: vec![],
            children: vec![],
            parent: None,
            github_deps: None,
        };

        let action = sync_repo(&syncer, "r1", "test-repo", "github", || Ok(vec![ticket]));
        match action {
            Action::TicketSyncComplete { repo_slug, count } => {
                assert_eq!(repo_slug, "test-repo");
                assert_eq!(count, 1);
            }
            other => panic!("expected TicketSyncComplete, got {other:?}"),
        }
    }

    #[test]
    fn sync_repo_returns_ticket_sync_failed_on_fetch_error() {
        let conn = conductor_core::test_helpers::setup_db();
        let syncer = TicketSyncer::new(&conn);

        let action = sync_repo(&syncer, "r1", "test-repo", "github", || {
            Err(ConductorError::TicketSync("fetch failed".into()))
        });
        match action {
            Action::TicketSyncFailed { repo_slug, error } => {
                assert_eq!(repo_slug, "test-repo");
                assert!(error.contains("fetch failed"));
            }
            other => panic!("expected TicketSyncFailed, got {other:?}"),
        }
    }

    #[test]
    fn sync_repo_returns_ticket_sync_failed_on_upsert_error() {
        // Use a connection with no repo registered — foreign key constraint will fail
        let conn = conductor_core::test_helpers::create_test_conn();
        let syncer = TicketSyncer::new(&conn);

        let ticket = TicketInput {
            source_type: "github".into(),
            source_id: "1".into(),
            title: "Test".into(),
            body: "".into(),
            state: "open".into(),
            labels: vec![],
            assignee: None,
            priority: None,
            url: "https://example.com".into(),
            raw_json: None,
            label_details: vec![],
            blocked_by: vec![],
            children: vec![],
            parent: None,
            github_deps: None,
        };

        let action = sync_repo(&syncer, "nonexistent-repo", "test-repo", "github", || {
            Ok(vec![ticket])
        });
        match action {
            Action::TicketSyncFailed { repo_slug, .. } => {
                assert_eq!(repo_slug, "test-repo");
            }
            other => panic!("expected TicketSyncFailed, got {other:?}"),
        }
    }

    #[test]
    fn sync_sources_reports_removed_vantage_source_and_syncs_the_rest() {
        use conductor_core::test_helpers::{create_test_conn, insert_test_repo};

        let conn = create_test_conn();
        insert_test_repo(&conn, "ra", "repo-a", "/tmp/repo-a");
        insert_test_repo(&conn, "rb", "repo-b", "/tmp/repo-b");
        let source_mgr = IssueSourceManager::new(&conn);
        // A source stored before support was removed (#3856).
        source_mgr
            .add(
                "ra",
                "vantage",
                r#"{"project_id":"PROJ-001","sdlc_root":"/path/to/sdlc"}"#,
                "repo-a",
            )
            .unwrap();
        source_mgr
            .add("ra", "github", r#"{"owner":"acme","repo":"a"}"#, "repo-a")
            .unwrap();
        source_mgr
            .add(
                "rb",
                "jira",
                r#"{"jql":"project = B","url":"https://acme.atlassian.net"}"#,
                "repo-b",
            )
            .unwrap();

        fn fake_fetch(
            ts: &TicketSource,
            _tok: Option<&str>,
        ) -> Result<Vec<TicketInput>, ConductorError> {
            Ok(vec![TicketInput {
                source_type: ts.source_type_str().into(),
                source_id: "1".into(),
                title: format!("{} ticket", ts.source_type_str()),
                body: "".into(),
                state: "open".into(),
                labels: vec![],
                assignee: None,
                priority: None,
                url: "https://example.com".into(),
                raw_json: None,
                label_details: vec![],
                blocked_by: vec![],
                children: vec![],
                parent: None,
                github_deps: None,
            }])
        }

        let (tx, rx) = BackgroundSender::channel_for_test();
        let syncer = TicketSyncer::new(&conn);
        for (id, slug) in [("ra", "repo-a"), ("rb", "repo-b")] {
            assert!(sync_sources_for_repo_with(
                &tx,
                &syncer,
                &source_mgr,
                id,
                slug,
                "https://github.com/acme/x.git",
                None,
                fake_fetch,
            ));
        }
        let actions: Vec<Action> = rx.try_iter().collect();

        let failed: Vec<(&str, &str)> = actions
            .iter()
            .filter_map(|a| match a {
                Action::TicketSyncFailed { repo_slug, error } => {
                    Some((repo_slug.as_str(), error.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "actions: {actions:?}");
        assert_eq!(failed[0].0, "repo-a");
        assert!(failed[0].1.contains("vantage"), "error: {}", failed[0].1);
        assert!(failed[0].1.contains("removed"), "error: {}", failed[0].1);
        assert!(
            failed[0].1.contains("repo sources remove"),
            "error: {}",
            failed[0].1
        );

        let completed: Vec<&str> = actions
            .iter()
            .filter_map(|a| match a {
                Action::TicketSyncComplete { repo_slug, .. } => Some(repo_slug.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(completed, vec!["repo-a", "repo-b"], "actions: {actions:?}");

        let tickets_a = syncer.list(Some("ra")).unwrap();
        assert_eq!(tickets_a.len(), 1);
        assert_eq!(tickets_a[0].source_type, "github");
        let tickets_b = syncer.list(Some("rb")).unwrap();
        assert_eq!(tickets_b.len(), 1);
        assert_eq!(tickets_b[0].source_type, "jira");

        // The stored source can still be removed the usual way.
        assert!(source_mgr.remove_by_type("ra", "vantage").unwrap());
        let remaining: Vec<String> = source_mgr
            .list("ra")
            .unwrap()
            .into_iter()
            .map(|s| s.source_type)
            .collect();
        assert_eq!(remaining, vec!["github"]);
    }

    // ── TICKET_SYNC_STALE_SECS ────────────────────────────────────────

    #[test]
    fn ticket_sync_stale_secs_is_five_minutes() {
        assert_eq!(TICKET_SYNC_STALE_SECS, 300);
    }

    // ── PR_FETCH_IN_FLIGHT guard ──────────────────────────────────────

    #[test]
    fn pr_fetch_guard_drop_clears_flag() {
        PR_FETCH_IN_FLIGHT.store(true, Ordering::SeqCst);
        {
            let _guard = PrFetchGuard;
            assert!(PR_FETCH_IN_FLIGHT.load(Ordering::SeqCst));
        }
        // After guard is dropped, flag should be cleared
        assert!(!PR_FETCH_IN_FLIGHT.load(Ordering::SeqCst));
    }

    #[test]
    fn pr_fetch_in_flight_swap_prevents_concurrent() {
        // Reset first
        PR_FETCH_IN_FLIGHT.store(false, Ordering::SeqCst);

        // First swap returns false (was not in flight)
        let was_in_flight = PR_FETCH_IN_FLIGHT.swap(true, Ordering::SeqCst);
        assert!(!was_in_flight, "first swap should return false");

        // Second swap returns true (already in flight → skip)
        let was_in_flight = PR_FETCH_IN_FLIGHT.swap(true, Ordering::SeqCst);
        assert!(was_in_flight, "second swap should return true");

        // Clean up
        PR_FETCH_IN_FLIGHT.store(false, Ordering::SeqCst);
    }

    // ── workflow poller ───────────────────────────────────────────────

    /// A poller on a temp-file database, a second connection to the same file, and the dir.
    fn poller_with_other_conn() -> (WorkflowPoller, rusqlite::Connection, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let poller_conn = conductor_core::test_helpers::open_test_db_file(&path);
        let other = open_database(&path).unwrap();
        conductor_core::test_helpers::insert_test_wf_run(&other, "wr1", "wf", "running", None);
        (WorkflowPoller::new(poller_conn), other, dir)
    }

    fn visible_scope() -> WorkflowPollScope {
        WorkflowPollScope {
            runs_list_visible: true,
            ..Default::default()
        }
    }

    fn immediate(scope: WorkflowPollScope) -> Option<PollRequest> {
        Some(PollRequest {
            scope,
            immediate: true,
        })
    }

    fn payload(action: Option<Action>) -> Box<WorkflowDataPayload> {
        match action {
            Some(Action::WorkflowDataRefreshed(payload)) => payload,
            other => panic!("expected WorkflowDataRefreshed, got {other:?}"),
        }
    }

    #[test]
    fn failed_load_sends_nothing_and_next_timed_poll_retries() {
        let (mut poller, other, _dir) = poller_with_other_conn();
        poller.poll(immediate(visible_scope())).unwrap();
        // Break the runs query: the load must fail, not send empty runs.
        other
            .execute_batch("ALTER TABLE workflow_runs RENAME TO workflow_runs_gone")
            .unwrap();
        assert!(poller.poll(immediate(visible_scope())).is_none());
        // The failure is not recorded as a good load: the next timed poll tries again.
        let before = poller.loads();
        assert!(poller.poll(None).is_none());
        assert_eq!(poller.loads(), before + 1);
        other
            .execute_batch("ALTER TABLE workflow_runs_gone RENAME TO workflow_runs")
            .unwrap();
        assert!(poller.poll(None).is_some());
    }

    #[test]
    fn timed_poll_before_any_request_does_nothing() {
        let (mut poller, _other, _dir) = poller_with_other_conn();
        assert!(poller.poll(None).is_none());
        assert_eq!(poller.loads(), 0);
    }

    #[test]
    fn timed_poll_same_scope_unchanged_version_skips() {
        let (mut poller, _other, _dir) = poller_with_other_conn();
        assert!(poller.poll(immediate(visible_scope())).is_some());
        assert_eq!(poller.loads(), 1);

        assert!(poller.poll(None).is_none());
        assert!(poller.poll(None).is_none());
        assert_eq!(poller.loads(), 1);
    }

    #[test]
    fn timed_poll_loads_after_commit_on_other_connection() {
        let (mut poller, other, _dir) = poller_with_other_conn();
        poller.poll(immediate(visible_scope())).unwrap();
        assert_eq!(poller.loads(), 1);

        conductor_core::test_helpers::insert_test_wf_run(&other, "wr2", "wf", "running", None);
        assert!(poller.poll(None).is_some());
        assert_eq!(poller.loads(), 2);
        // Nothing has changed since that load.
        assert!(poller.poll(None).is_none());
        assert_eq!(poller.loads(), 2);
    }

    #[test]
    fn immediate_request_loads_with_nothing_changed() {
        let (mut poller, _other, _dir) = poller_with_other_conn();
        poller.poll(immediate(visible_scope())).unwrap();
        assert!(poller.poll(immediate(visible_scope())).is_some());
        assert_eq!(poller.loads(), 2);
    }

    #[test]
    fn scope_change_loads_with_nothing_changed() {
        let (mut poller, _other, _dir) = poller_with_other_conn();
        poller.poll(immediate(visible_scope())).unwrap();

        let changed = WorkflowPollScope {
            selected_run_id: Some("wr1".into()),
            ..visible_scope()
        };
        let req = Some(PollRequest {
            scope: changed.clone(),
            immediate: false,
        });
        assert!(poller.poll(req).is_some());
        assert_eq!(poller.loads(), 2);

        // A timed poll then polls the new scope, and skips it while nothing changes.
        assert!(poller.poll(None).is_none());
        assert_eq!(poller.last_scope, Some(changed));
    }

    #[test]
    fn runs_list_hidden_loads_no_run_steps() {
        let (mut poller, _other, _dir) = poller_with_other_conn();
        let hidden = payload(poller.poll(immediate(WorkflowPollScope::default())));
        assert!(hidden.all_run_steps.is_none());

        let shown = payload(poller.poll(immediate(visible_scope())));
        assert!(shown.all_run_steps.is_some());
    }

    #[test]
    fn poller_thread_answers_each_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        drop(conductor_core::test_helpers::open_test_db_file(&path));
        let (bg_tx, bg_rx) = BackgroundSender::channel_for_test();
        let req_tx = spawn_workflow_poller(bg_tx, path, Duration::from_secs(3600));
        for _ in 0..2 {
            req_tx
                .send(PollRequest {
                    scope: visible_scope(),
                    immediate: true,
                })
                .unwrap();
            let action = bg_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("no WorkflowDataRefreshed from the poller thread");
            assert!(matches!(action, Action::WorkflowDataRefreshed(_)));
        }
    }

    // ── data poller ───────────────────────────────────────────────────

    /// A data poller on a temp-file database, a second connection to the same file, and the dir.
    fn data_poller_with_other_conn() -> (DataPoller, rusqlite::Connection, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let poller_conn = conductor_core::test_helpers::open_test_db_file(&path);
        let other = open_database(&path).unwrap();
        (DataPoller::new(poller_conn), other, dir)
    }

    fn default_config() -> conductor_core::config::Config {
        conductor_core::config::Config::default()
    }

    /// How often a reap of `poller` calls the merged-worktree cleanup.
    fn merged_cleanups(
        poller: &mut DataPoller,
        dir: &tempfile::TempDir,
        config: &Config,
        server_pid: impl Fn() -> Option<u32>,
    ) -> usize {
        let calls = std::cell::Cell::new(0);
        poller.last_reap = 0;
        poller.housekeeping_with(&dir.path().join("conductor.db"), config, server_pid, |_| {
            calls.set(calls.get() + 1);
            Ok(MergedCleanup::default())
        });
        calls.get()
    }

    #[test]
    fn merged_worktrees_are_cleaned_up_only_while_no_server_runs() {
        let (mut poller, _other, dir) = data_poller_with_other_conn();
        let config = default_config();

        assert_eq!(merged_cleanups(&mut poller, &dir, &config, || None), 1);
        assert_eq!(poller.merged_cleanup_by, Some(None));

        assert_eq!(merged_cleanups(&mut poller, &dir, &config, || Some(7)), 0);
        assert_eq!(poller.merged_cleanup_by, Some(Some(7)));

        // The server stopped.
        assert_eq!(merged_cleanups(&mut poller, &dir, &config, || None), 1);
    }

    #[test]
    fn a_registered_server_takes_the_cleanup_from_the_tui() {
        use conductor_core::process_registry::{register, running_server, ProcessKind};
        let (mut poller, _other, dir) = data_poller_with_other_conn();
        let config = default_config();
        let server_pid = || running_server().map(|server| server.pid);

        let server = register(ProcessKind::Server).unwrap();
        assert_eq!(merged_cleanups(&mut poller, &dir, &config, server_pid), 0);

        drop(server);
        assert_eq!(merged_cleanups(&mut poller, &dir, &config, server_pid), 1);
    }

    #[test]
    fn no_cleanup_and_no_server_lookup_with_the_setting_off() {
        let (mut poller, _other, dir) = data_poller_with_other_conn();
        let mut config = default_config();
        config.general.auto_cleanup_merged_branches = false;

        let cleanups = merged_cleanups(&mut poller, &dir, &config, || {
            panic!("looked for a server with the cleanup off")
        });

        assert_eq!(cleanups, 0);
    }

    #[test]
    fn data_poll_unchanged_skips() {
        let (mut poller, _other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        assert!(poller.poll(None, &config, now).is_some());
        assert_eq!(poller.loads(), 1);

        assert!(poller.poll(None, &config, now).is_none());
        assert!(poller.poll(None, &config, now).is_none());
        assert_eq!(poller.loads(), 1);
    }

    #[test]
    fn data_poll_loads_after_commit_on_other_connection() {
        let (mut poller, other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        poller.poll(None, &config, now).unwrap();

        conductor_core::test_helpers::insert_test_wf_run(&other, "wr1", "wf", "running", None);
        assert!(poller.poll(None, &config, now).is_some());
        assert_eq!(poller.loads(), 2);
        // Nothing has changed since that load.
        assert!(poller.poll(None, &config, now).is_none());
        assert_eq!(poller.loads(), 2);
    }

    #[test]
    fn data_poll_loads_on_selected_worktree_change() {
        let (mut poller, _other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        poller.poll(None, &config, now).unwrap();

        let payload = poller.poll(Some("wt1".into()), &config, now).unwrap();
        assert_eq!(payload.worktree_agent_events_id.as_deref(), Some("wt1"));
        assert!(poller.poll(Some("wt1".into()), &config, now).is_none());
        assert!(poller.poll(Some("wt2".into()), &config, now).is_some());
        assert!(poller.poll(None, &config, now).is_some());
        assert_eq!(poller.loads(), 4);
    }

    #[test]
    fn data_poll_loads_after_own_write() {
        let (mut poller, _other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        poller.poll(None, &config, now).unwrap();

        // `data_version` doesn't count this connection's own commits.
        conductor_core::test_helpers::insert_test_wf_run(
            poller.conn(),
            "wr1",
            "wf",
            "running",
            None,
        );
        assert!(poller.poll(None, &config, now).is_some());
        assert_eq!(poller.loads(), 2);
        assert!(poller.poll(None, &config, now).is_none());
    }

    #[test]
    fn data_poll_reloads_when_stale() {
        let (mut poller, _other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        poller.poll(None, &config, now).unwrap();

        let almost = now + MAX_DATA_STALENESS - Duration::from_secs(1);
        assert!(poller.poll(None, &config, almost).is_none());
        let stale = now + MAX_DATA_STALENESS;
        assert!(poller.poll(None, &config, stale).is_some());
        assert_eq!(poller.loads(), 2);
        // The staleness is measured from the latest load.
        assert!(poller.poll(None, &config, stale).is_none());
    }

    #[test]
    fn data_poll_failed_load_retries() {
        let (mut poller, other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        let now = Instant::now();
        poller.poll(None, &config, now).unwrap();

        // Break the tickets query: the load must fail and send nothing.
        other
            .execute_batch("ALTER TABLE tickets RENAME TO tickets_gone")
            .unwrap();
        assert!(poller.poll(None, &config, now).is_none());
        assert_eq!(poller.loads(), 2);
        // The failure is not recorded as a good load: the next poll tries again.
        assert!(poller.poll(None, &config, now).is_none());
        assert_eq!(poller.loads(), 3);
        other
            .execute_batch("ALTER TABLE tickets_gone RENAME TO tickets")
            .unwrap();
        assert!(poller.poll(None, &config, now).is_some());
        assert_eq!(poller.loads(), 4);
    }

    #[test]
    fn workflow_history_cached_until_data_version_changes() {
        let (mut poller, other, _dir) = data_poller_with_other_conn();
        let config = default_config();
        conductor_core::test_helpers::insert_test_wf_run(&other, "wr1", "wf", "running", None);
        conductor_core::test_helpers::insert_test_wf_run(&other, "wr2", "wf", "running", None);
        let now = Instant::now();

        poller.poll(None, &config, now).unwrap();
        assert_eq!(poller.history_loads(), 1, "one load for both runs of wf");

        // Reloads with nothing committed keep the cached history.
        poller.poll(Some("wt1".into()), &config, now).unwrap();
        poller
            .poll(Some("wt1".into()), &config, now + MAX_DATA_STALENESS)
            .unwrap();
        assert_eq!(poller.loads(), 3);
        assert_eq!(poller.history_loads(), 1);

        // A commit on another connection drops it.
        conductor_core::test_helpers::insert_test_wf_run(&other, "wr3", "other-wf", "failed", None);
        poller
            .poll(Some("wt1".into()), &config, now + MAX_DATA_STALENESS)
            .unwrap();
        assert_eq!(poller.history_loads(), 2);
    }
}
