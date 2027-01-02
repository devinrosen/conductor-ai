//! Running the API server: `conductor server run`.

use std::io::IsTerminal;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Result;
use conductor_core::agent::AgentManager;
use conductor_core::config::db_path;
use conductor_core::queue::pools::{open_pools, ChangeWatcher};
use conductor_core::server_keys::{self, Adoption};
use conductor_core::server_service::{DEFAULT_HOST, DEFAULT_PORT};
use conductor_core::server_token;
use conductor_core::Conductor;
use runkon_http::LiveUpdates;

use crate::auth::{check_bind, KeyCheck, NO_KEY_WARNING};
use crate::checks::with_checks;
use crate::events::ConductorEvent;
use crate::fallback::app_router;
use crate::state::AppState;
use crate::timings::Timings;
use crate::{
    db_gone, milestone_sync, pool_assignments, pools, queue_routes, reaper, step_progress,
    tailscale, ticket_sync,
};

/// The options of `conductor server run`.
#[derive(Debug, Default)]
pub struct Options {
    /// The address to bind; else `CONDUCTOR_HOST`, else [`DEFAULT_HOST`].
    pub host: Option<IpAddr>,
    /// The port to listen on; else `CONDUCTOR_PORT`, else [`DEFAULT_PORT`].
    pub port: Option<u16>,
    /// Start with a server token or key on a non-loopback address without a TLS terminator.
    pub allow_plain_http: bool,
}

/// Serve the API until the process ends: `conductor server run`.
///
/// A plain function, not an async one: the caller's environment may only change before the
/// runtime starts its worker threads, and only this command starts a runtime for the server. It
/// installs the server's log subscriber, so the caller must not have installed one.
pub fn run(options: Options) -> Result<()> {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        // Colour codes only clutter a file, such as the log of the launchd agent.
        .with_ansi(std::io::stdout().is_terminal() && !no_color)
        .init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(options))
}

/// `flag`, else the value of the environment variable `name`, else `default`.
fn setting<T: FromStr>(flag: Option<T>, name: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    if let Some(value) = flag {
        return Ok(value);
    }
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid {name}: {e}")),
        Err(_) => Ok(default),
    }
}

async fn serve(options: Options) -> Result<()> {
    // Check the bind address against the token and the keys before opening the database for
    // writing, so a refused start leaves no database behind.
    let host = setting(options.host, "CONDUCTOR_HOST", DEFAULT_HOST)?;
    let port = setting(options.port, "CONDUCTOR_PORT", DEFAULT_PORT)?;
    server_token::refuse_old_env(std::env::var_os(server_token::OLD_ENV_VAR))?;
    let token_file = server_token::resolve_file(conductor_core::config::conductor_dir())?;
    if let Some(warning) = &token_file.warning {
        tracing::warn!("{warning}");
    }
    let token =
        server_token::load_configured(std::env::var_os(server_token::ENV_VAR), &token_file.path)?;
    // Keys can only be where a database is: read it without migrating, or making one.
    let had_key = server_keys::count_of_db(&db_path())?.ever;
    let bind_check = check_bind(host, token.is_some() || had_key, options.allow_plain_http)
        .map_err(|e| anyhow::anyhow!(e))?;
    bind_check.log(host);
    // `[server]` values it can't start with, also before the database opens.
    conductor_core::config::load_config()?.server.validate()?;

    let conductor = Conductor::open()?;
    // The file the server opened first, which it looks at every 30 seconds (#4701).
    let database_file = conductor_core::db::DatabaseFile::of(&conductor.conn);
    // The old token becomes a key, so the apps that send it go on working, and the server has a
    // key before the first request: one with a token is never a server without a key. A failure
    // fails the start: the server would otherwise lock those apps out, or take no changes.
    if let Some(token) = &token {
        match server_keys::adopt_token(&conductor.conn, token, chrono::Utc::now())? {
            Adoption::Stored(_) => tracing::info!(
                "stored the server token as the person key `{}`",
                server_keys::TOKEN_KEY_NAME
            ),
            Adoption::Replaced { .. } => tracing::info!(
                "the server token changed: it replaced the person key `{}`, and the old token is \
                 revoked",
                server_keys::TOKEN_KEY_NAME
            ),
            Adoption::AlreadyThere => {}
        }
    }
    if !server_keys::ever_had_key(&conductor.conn)? {
        tracing::warn!("{NO_KEY_WARNING}");
    }
    let server_hosts =
        tailscale::accepted_hosts(&conductor.config.server, &tailscale::tailscale_program()).await;
    let http_config =
        pools::http_config(host, port, &server_hosts).map_err(|e| anyhow::anyhow!(e))?;
    tracing::info!(
        "Accepted host names: {}",
        pools::host_names(host, &server_hosts)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _process_guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Server,
    );

    // Reap orphaned agent runs on startup.
    let agent_mgr = AgentManager::new(&conductor.conn);
    match agent_mgr.reap_orphaned_runs() {
        Ok(n) if n > 0 => tracing::info!("Reaped {n} orphaned agent run(s) on startup"),
        Ok(_) => {}
        Err(e) => tracing::warn!("reap_orphaned_runs failed on startup: {e}"),
    }

    // Reap stale worktrees on startup.
    {
        use conductor_core::worktree::WorktreeManager;
        let wt_mgr = WorktreeManager::new(&conductor.conn, &conductor.config);
        match wt_mgr.reap_stale_worktrees() {
            Ok(n) if n > 0 => tracing::info!("Reaped {n} stale worktree(s) on startup"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_stale_worktrees failed on startup: {e}"),
        }
        if conductor.config.general.auto_cleanup_merged_branches {
            match wt_mgr.cleanup_merged_worktrees(None) {
                Ok(r) if r.cleaned > 0 => {
                    let n = r.cleaned;
                    tracing::info!("Auto-cleaned {n} merged worktree(s) on startup")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("cleanup_merged_worktrees failed on startup: {e}"),
            }
        }
    }

    // Reap orphaned workflow runs on startup.
    {
        match conductor_core::workflow::reap_orphaned_workflow_runs(&conductor.conn) {
            Ok(n) if n > 0 => tracing::info!("Reaped {n} orphaned workflow run(s) on startup"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_orphaned_workflow_runs failed on startup: {e}"),
        }
        match conductor_core::workflow::reap_orphaned_script_steps(&conductor.conn) {
            Ok(n) if n > 0 => {
                tracing::info!("Reaped {n} orphaned script step(s) on startup")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_orphaned_script_steps failed on startup: {e}"),
        }
        match conductor_core::workflow::reap_finalization_stuck_workflow_runs(&conductor.conn, 60) {
            Ok(n) if n > 0 => {
                tracing::info!("Reaper finalized {n} stuck workflow run(s) on startup")
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("reap_finalization_stuck_workflow_runs failed on startup: {e}")
            }
        }
        if conductor.config.general.stale_workflow_minutes > 0 {
            match conductor_core::workflow::reap_stale_workflow_runs(
                &conductor.conn,
                conductor.config.general.stale_workflow_minutes as i64,
            ) {
                Ok(reaped) if !reaped.is_empty() => {
                    tracing::info!("Reaped {} stale workflow run(s) on startup", reaped.len());
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("reap_stale_workflow_runs failed on startup: {e}"),
            }
        }
    }

    // Install the conductor's connection and config in Axum router state.
    let Conductor { conn, config } = conductor;
    let timings = Arc::new(Timings::new(config.server.slow_request_ms));
    let state = AppState::new(conn, config, db_path(), 64).with_timings(Arc::clone(&timings));

    // Every 30 seconds: reap orphaned runs and stale worktrees, and notify about ended runs.
    reaper::spawn(state.clone());

    // Every 30 seconds: end the server when its database file is gone or replaced.
    if let Some(file) = database_file {
        db_gone::spawn(file);
    }

    // Shortly after startup and then every `sync_interval_minutes`: sync every repo's tickets.
    let _ = ticket_sync::spawn(&state).await;

    // Spawn a 2-second background poller that emits AgentStep SSE events for
    // each new agent_run_events row written by running CLI agents.
    //
    // Circuit-breaker: after POLLER_FAIL_THRESHOLD consecutive failures the
    // poll interval backs off to POLLER_BACKOFF_SECS and logs at ERROR level.
    // The interval and log level reset to normal on the next success.
    const POLLER_FAIL_THRESHOLD: u32 = 5;
    const POLLER_NORMAL_SECS: u64 = 2;
    const POLLER_BACKOFF_SECS: u64 = 30;
    let step_poller_state = state.clone();
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(POLLER_NORMAL_SECS));
        let mut tracker: StepTracker = StepTracker::new();
        let mut consecutive_failures: u32 = 0;
        loop {
            interval.tick().await;
            let db = step_poller_state.db.clone();
            let events_bus = step_poller_state.events.clone();
            // Clone the tracker so the original is preserved if spawn_blocking fails,
            // preventing duplicate SSE emissions on the next tick.
            let tracker_snapshot = tracker.clone();
            let result = tokio::task::spawn_blocking(move || {
                let conn = db.blocking_lock();
                let mgr = AgentManager::new(&conn);
                let running_runs = mgr.list_agent_runs(
                    None,
                    None,
                    Some(&conductor_core::agent::AgentRunStatus::Running),
                    100,
                    0,
                    false,
                )?;
                let new_events_by_run: std::collections::HashMap<String, Vec<_>> = running_runs
                    .iter()
                    .map(|run| {
                        let (last_id, _) = tracker_snapshot
                            .get(&run.id)
                            .cloned()
                            .unwrap_or_else(|| (String::new(), 0));
                        let evs = mgr.list_step_events_for_run_since(&run.id, &last_id)?;
                        Ok::<_, conductor_core::error::ConductorError>((run.id.clone(), evs))
                    })
                    .collect::<Result<_, _>>()?;
                let (new_tracker, to_emit) =
                    compute_step_events(&running_runs, tracker_snapshot, &new_events_by_run);
                for (run_id, description, step_index) in to_emit {
                    events_bus.emit(ConductorEvent::AgentStep {
                        agent_run_id: run_id,
                        description,
                        step_index: Some(step_index),
                    });
                }
                Ok::<_, conductor_core::error::ConductorError>(new_tracker)
            })
            .await;
            match result {
                Ok(Ok(new_tracker)) => {
                    if consecutive_failures >= POLLER_FAIL_THRESHOLD {
                        tracing::info!("step-event poller recovered after {consecutive_failures} consecutive failures");
                        interval = tokio::time::interval(std::time::Duration::from_secs(
                            POLLER_NORMAL_SECS,
                        ));
                    }
                    consecutive_failures = 0;
                    tracker = new_tracker;
                }
                Ok(Err(e)) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= POLLER_FAIL_THRESHOLD {
                        tracing::error!(
                            consecutive_failures,
                            "step-event poller failing repeatedly: {e} — backing off to {POLLER_BACKOFF_SECS}s interval"
                        );
                        interval = tokio::time::interval(std::time::Duration::from_secs(
                            POLLER_BACKOFF_SECS,
                        ));
                    } else {
                        tracing::warn!("step-event poller failed: {e}");
                    }
                }
                Err(join_err) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= POLLER_FAIL_THRESHOLD {
                        tracing::error!(
                            consecutive_failures,
                            "step-event poller panicking repeatedly: {join_err} — backing off to {POLLER_BACKOFF_SECS}s interval"
                        );
                        interval = tokio::time::interval(std::time::Duration::from_secs(
                            POLLER_BACKOFF_SECS,
                        ));
                    } else {
                        tracing::warn!("step-event poller panicked: {join_err}");
                    }
                }
            }
        }
    });

    // Spawn a task that detects feedback requests and waiting gates written to the database
    // by other processes, fires their hooks and emits them on the EventBus (drives SSE). It
    // also emits an event when the milestone queue or a pool assignment changed, and starts the
    // process that serves runs waiting for a pool place when none is running.
    //
    // It has its own connection, kept between ticks: a hook of a trusted repo runs `git`, and
    // the API must not wait for that on the shared one (#4305).
    let db_event_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        let mut own_conn: Option<rusqlite::Connection> = None;
        // The detectors and notifiers; `None` until the first tick, and after a tick that
        // panicked. notification_log dedup prevents duplicates with fresh ones.
        let mut watchers: Option<DbEventState> = None;
        loop {
            interval.tick().await;
            let db_path = db_event_state.db_path.clone();
            let work_db_path = db_path.clone();
            let events_bus = db_event_state.events.clone();
            let cfg = db_event_state.config.clone();
            // A failed open skips the tick and keeps what the detectors have seen.
            let Some((res, queue_res, pool_res, idle_res, worktree_res)) = crate::own_conn::tick(
                &mut own_conn,
                &mut watchers,
                &db_path,
                "db event detector",
                DbEventState::new,
                move |conn, w| {
                    let db_path = work_db_path;
                    // Apply hook events that were spooled while the database was busy,
                    // so a drained PermissionRequest notifies on this same tick.
                    conductor_core::session::spool::drain_for_db(conn, &db_path);
                    let now = chrono::Utc::now();
                    // Bounded by the small server per-tick byte budget, so the events below aren't late.
                    w.transcript_ingester.poll(conn, now);
                    let cfg = cfg.blocking_read();
                    w.idle_notifier.poll(
                        conn,
                        &cfg.notifications,
                        cfg.notify_hooks(),
                        Arc::new(conductor_core::notify::SqliteDedupStore::new(
                            db_path.clone(),
                        )),
                        now,
                    );
                    // Advances the idle spell even with no hook, for `/api/idle` (#4044).
                    let spell = w.conductor_idle_notifier.poll(
                        conn,
                        &cfg,
                        cfg.notify_hooks(),
                        Arc::new(conductor_core::notify::SqliteDedupStore::new(
                            db_path.clone(),
                        )),
                        now,
                    );
                    // Tell a person of what no agent is handling, once per request; shares its
                    // notices with the TUI (#4473).
                    w.needs_you_notifier.poll(
                        conn,
                        &cfg,
                        cfg.notify_hooks(),
                        Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path)),
                        now,
                    );
                    let res = crate::db_events::poll_pending(
                        &mut w.detector,
                        &mut w.pending_notifier,
                        conn,
                        &cfg.notifications,
                        cfg.notify_hooks(),
                        now,
                    );
                    let queue_res = w.queue_watcher.poll(conn, &cfg);
                    let pool_res = w.pool_keeper.poll(conn, &cfg, now);
                    let idle_res = w.idle_watcher.poll(conn, &spell);
                    let worktree_res = w.worktree_watcher.poll(conn);
                    (res, queue_res, pool_res, idle_res, worktree_res)
                },
            )
            .await
            else {
                continue;
            };
            match res {
                Ok(events) => {
                    for ev in events {
                        events_bus.emit(ev);
                    }
                }
                Err(e) => tracing::warn!("db event detector failed: {e}"),
            }
            match queue_res {
                Ok(Some(ev)) => events_bus.emit(ev),
                Ok(None) => {}
                Err(e) => tracing::warn!("queue watcher failed: {e}"),
            }
            match pool_res {
                Ok(Some(ev)) => events_bus.emit(ev),
                Ok(None) => {}
                Err(e) => tracing::warn!("pool assignment watcher failed: {e}"),
            }
            match idle_res {
                Ok(Some(ev)) => events_bus.emit(ev),
                Ok(None) => {}
                Err(e) => tracing::warn!("idle watcher failed: {e}"),
            }
            match worktree_res {
                Ok(Some(ev)) => events_bus.emit(ev),
                Ok(None) => {}
                Err(e) => tracing::warn!("worktree watcher failed: {e}"),
            }
        }
    });

    // Apple push to the iPhone app (#4045): follows the idle spell and the needs-you notices in
    // the database, in a task of its own so a slow APNs call holds up nothing else. It sends
    // nothing without `[notifications.apns]`.
    crate::push::dispatch::spawn(state.clone());

    // What a running script step reports is written by the workflow engine, another process.
    tokio::spawn(step_progress::forward_step_progress(
        state.db_path.clone(),
        state.events.clone(),
    ));

    // The queue runner, another process, asks for a sync of a repo's milestones after a merge.
    tokio::spawn(milestone_sync::sync_requested(state.clone()));

    // A pool's size, holders and waiters can change in any process. This polls every 2 seconds
    // and passes a change on to the EventBus.
    let pool_ops = open_pools(&state.db_path)?;
    let pool_changes = LiveUpdates::new(ChangeWatcher::new(pool_ops.clone()));
    tokio::spawn(pools::forward_pool_changes(
        pool_changes,
        state.events.clone(),
    ));
    let keys = KeyCheck::open(&state.db_path)?;
    let assignment_routes = pool_assignments::router(Arc::clone(&keys));
    let queue = queue_routes::router(pool_ops.clone(), http_config.clone(), Arc::clone(&keys));
    let pool_routes = pools::router(
        pool_ops,
        &state.db_path,
        http_config.clone(),
        Arc::clone(&keys),
    )
    .merge(assignment_routes)
    .merge(queue);

    // CORS stays outermost, so a preflight OPTIONS request is answered without a key. The
    // Host and Origin checks run inside it and ahead of the key check, so a foreign host or a
    // cross-site browser write gets a 403 whether or not the server has a key. gzip wraps the
    // timings, so they count the size before compression, and covers the pool routes too. The
    // order is `with_checks`'s.
    let app = with_checks(
        app_router().merge(pool_routes),
        &http_config,
        keys,
        port,
        timings,
    )
    .with_state(state);
    let addr = std::net::SocketAddr::from((host, port));
    tracing::info!("Listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;

    Ok(())
}

/// What the db-event task keeps between its ticks.
struct DbEventState {
    detector: crate::db_events::DbEventDetector,
    queue_watcher: crate::db_events::QueueWatcher,
    pool_keeper: crate::db_events::PoolKeeper,
    // Fires `feedback.requested` and `gate.waiting` through hooks; shares claims with the TUI.
    pending_notifier: conductor_core::notify::PendingNotifier,
    // Fires `session.idle` through hooks from this 2 s loop, so the delay is precise.
    idle_notifier: conductor_core::notify::SessionIdleNotifier,
    // Advances the idle spell and fires `conductor.idle` / `conductor.busy`; shares the spell and
    // its claims with the TUI.
    conductor_idle_notifier: conductor_core::notify::ConductorIdleNotifier,
    // Fires `needs_you.waiting` and `needs_you.done` (#4473); shares its notices with the TUI.
    needs_you_notifier: conductor_core::notify::NeedsYouNotifier,
    // Sends `idle_changed` when a spell began or ended, in any process.
    idle_watcher: crate::db_events::IdleWatcher,
    // Sends `worktrees_changed` when a worktree was created, deleted or cleaned up, in any
    // process (#4827).
    worktree_watcher: crate::db_events::WorktreeWatcher,
    // Reads interactive session transcripts (cost/token metrics, denied permissions).
    transcript_ingester: conductor_core::session::TranscriptIngester,
}

impl DbEventState {
    fn new() -> Self {
        Self {
            detector: Default::default(),
            queue_watcher: Default::default(),
            pool_keeper: Default::default(),
            pending_notifier: conductor_core::notify::PendingNotifier::new(),
            idle_notifier: conductor_core::notify::SessionIdleNotifier::new(),
            conductor_idle_notifier: conductor_core::notify::ConductorIdleNotifier::new(),
            needs_you_notifier: conductor_core::notify::NeedsYouNotifier::new(),
            idle_watcher: Default::default(),
            worktree_watcher: Default::default(),
            transcript_ingester: conductor_core::session::TranscriptIngester::with_tick_budget(
                conductor_core::session::WEB_TICK_BYTE_BUDGET,
            ),
        }
    }
}

/// Tracks the last-seen event ID and step count per active run.
type StepTracker = std::collections::HashMap<String, (String, i64)>;

/// Pure step-event computation for the background poller.
///
/// Given the list of currently-running agent runs, the previous tracker state
/// (`run_id → (last_event_id, step_count)`), and a pre-fetched map of new
/// step events per run, returns:
/// - the updated tracker (pruned to active runs)
/// - a list of `(run_id, description, step_index)` tuples to emit as SSE events
///
/// Keeping this logic pure (no I/O) makes it straightforward to unit-test.
fn compute_step_events(
    running_runs: &[conductor_core::agent::AgentRun],
    mut tracker: StepTracker,
    new_events_by_run: &std::collections::HashMap<
        String,
        Vec<conductor_core::agent::AgentRunEvent>,
    >,
) -> (StepTracker, Vec<(String, String, i64)>) {
    let mut to_emit: Vec<(String, String, i64)> = Vec::new();
    for run in running_runs {
        let (last_id, step_count) = tracker
            .get(&run.id)
            .cloned()
            .unwrap_or_else(|| (String::new(), 0));
        let mut current_last_id = last_id;
        let mut current_step_count = step_count;
        if let Some(events) = new_events_by_run.get(&run.id) {
            for ev in events {
                to_emit.push((run.id.clone(), ev.summary.clone(), current_step_count));
                current_step_count += 1;
                current_last_id = ev.id.clone();
            }
        }
        tracker.insert(run.id.clone(), (current_last_id, current_step_count));
    }
    // Prune stale entries for runs that are no longer active.
    let active_ids: std::collections::HashSet<&str> =
        running_runs.iter().map(|r| r.id.as_str()).collect();
    tracker.retain(|id, _| active_ids.contains(id.as_str()));
    (tracker, to_emit)
}

#[cfg(test)]
mod tests {
    use super::compute_step_events;
    use conductor_core::agent::{AgentRun, AgentRunEvent, AgentRunStatus};

    fn make_run(id: &str) -> AgentRun {
        AgentRun {
            id: id.to_string(),
            worktree_id: None,
            repo_id: None,
            session_id: None,
            prompt: String::new(),
            status: AgentRunStatus::Running,
            result_text: None,
            cost_usd: None,
            num_turns: None,
            duration_ms: None,
            started_at: String::new(),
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
        }
    }

    fn make_event(id: &str, run_id: &str, summary: &str) -> AgentRunEvent {
        AgentRunEvent {
            id: id.to_string(),
            run_id: run_id.to_string(),
            kind: "tool".to_string(),
            summary: summary.to_string(),
            started_at: String::new(),
            ended_at: None,
            metadata: None,
        }
    }

    #[test]
    fn test_compute_step_events_advances_tracker() {
        let run = make_run("run1");
        let ev1 = make_event("ev1", "run1", "Step 1");
        let ev2 = make_event("ev2", "run1", "Step 2");

        let tracker = std::collections::HashMap::new();
        let mut events_map = std::collections::HashMap::new();
        events_map.insert("run1".to_string(), vec![ev1.clone(), ev2.clone()]);

        let (new_tracker, to_emit) = compute_step_events(&[run], tracker, &events_map);

        assert_eq!(to_emit.len(), 2);
        assert_eq!(to_emit[0], ("run1".to_string(), "Step 1".to_string(), 0));
        assert_eq!(to_emit[1], ("run1".to_string(), "Step 2".to_string(), 1));
        assert_eq!(new_tracker["run1"], ("ev2".to_string(), 2));
    }

    #[test]
    fn test_compute_step_events_resumes_from_tracker() {
        let run = make_run("run1");
        let ev3 = make_event("ev3", "run1", "Step 3");

        let mut tracker = std::collections::HashMap::new();
        tracker.insert("run1".to_string(), ("ev2".to_string(), 2_i64));

        let mut events_map = std::collections::HashMap::new();
        events_map.insert("run1".to_string(), vec![ev3.clone()]);

        let (new_tracker, to_emit) = compute_step_events(&[run], tracker, &events_map);

        assert_eq!(to_emit.len(), 1);
        assert_eq!(to_emit[0], ("run1".to_string(), "Step 3".to_string(), 2));
        assert_eq!(new_tracker["run1"], ("ev3".to_string(), 3));
    }

    #[test]
    fn test_compute_step_events_prunes_stale_runs() {
        let run_a = make_run("runA");
        let ev = make_event("ev1", "runA", "Step A");

        // Tracker has a stale entry for runB which is no longer running
        let mut tracker = std::collections::HashMap::new();
        tracker.insert("runB".to_string(), ("ev_old".to_string(), 5_i64));

        let mut events_map = std::collections::HashMap::new();
        events_map.insert("runA".to_string(), vec![ev]);

        let (new_tracker, _) = compute_step_events(&[run_a], tracker, &events_map);

        assert!(new_tracker.contains_key("runA"));
        assert!(
            !new_tracker.contains_key("runB"),
            "stale run must be pruned"
        );
    }

    #[test]
    fn test_compute_step_events_no_new_events() {
        let run = make_run("run1");
        let mut tracker = std::collections::HashMap::new();
        tracker.insert("run1".to_string(), ("ev1".to_string(), 1_i64));

        let events_map: std::collections::HashMap<String, Vec<AgentRunEvent>> =
            std::collections::HashMap::new();

        let (new_tracker, to_emit) = compute_step_events(&[run], tracker, &events_map);

        assert!(to_emit.is_empty());
        assert_eq!(new_tracker["run1"], ("ev1".to_string(), 1));
    }
}
