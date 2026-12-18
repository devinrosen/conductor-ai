use std::sync::Arc;

use anyhow::Result;
use axum::http::{header, HeaderValue, Method};
use conductor_core::agent::AgentManager;
use conductor_core::config::db_path;
use conductor_core::Conductor;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use conductor_core::web_token;
use conductor_web::auth::{check_bind, with_auth};
use conductor_web::events::ConductorEvent;
use conductor_web::fallback::app_router;
use conductor_web::state::AppState;

/// A plain function, not `#[tokio::main]`: the environment may only change before the
/// runtime starts its worker threads.
fn main() -> Result<()> {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            print!("{USAGE}");
            return Ok(());
        }
        Err(e) => {
            eprintln!("conductor-web: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    conductor_core::config::drop_redundant_db_path_env();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(options))
}

const USAGE: &str = "\
Usage: conductor-web [--allow-plain-http]

Serves the conductor API on CONDUCTOR_HOST:CONDUCTOR_PORT (127.0.0.1:3000 by default).

Options:
  --allow-plain-http  Start with a web token on a non-loopback address without a TLS terminator
  -h, --help          Print this help
";

/// The command-line options of conductor-web.
struct Options {
    allow_plain_http: bool,
}

/// The options in `args`, `None` for `--help`, or an error naming an unknown argument.
fn parse_args(
    args: impl IntoIterator<Item = String>,
) -> std::result::Result<Option<Options>, String> {
    let mut options = Options {
        allow_plain_http: false,
    };
    for arg in args {
        match arg.as_str() {
            "--allow-plain-http" => options.allow_plain_http = true,
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(options))
}

async fn serve(options: Options) -> Result<()> {
    conductor_core::build_info::init(conductor_core::git_build_info!());

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Check the bind address against the token before opening the database, so a refused
    // start has no side effects.
    let host: std::net::IpAddr = std::env::var("CONDUCTOR_HOST")
        .unwrap_or_else(|_| "127.0.0.1".to_string())
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid CONDUCTOR_HOST: {e}"))?;
    let port: u16 = std::env::var("CONDUCTOR_PORT")
        .unwrap_or_else(|_| "3000".to_string())
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid CONDUCTOR_PORT: {e}"))?;
    let token = web_token::load_configured(
        std::env::var_os(web_token::ENV_VAR),
        &web_token::token_path(),
    )?;
    let bind_check = check_bind(host, token.is_some(), options.allow_plain_http)
        .map_err(|e| anyhow::anyhow!(e))?;
    bind_check.log(host);

    let conductor = Conductor::open()?;
    let _process_guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Web,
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
        {
            let conductor_bin_dir = conductor_core::workflow::resolve_conductor_bin_dir();
            conductor_core::workflow::claim_and_resume_expired_leases(
                &conductor.conn,
                &conductor.config,
                conductor_bin_dir,
            );
        }
    }

    // Install the conductor's connection and config in Axum router state.
    let Conductor { conn, config } = conductor;
    let state = AppState::new(conn, config, db_path(), 64);

    // Spawn a background task that periodically reaps orphaned runs,
    // stale worktrees, and detects agent run terminal transitions for
    // notifications. Uses spawn_blocking to avoid blocking the tokio
    // runtime with synchronous DB queries and subprocess calls.
    let reaper_state = state.clone();
    let reaper_config = state.config.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
        );
        let mut seen_agent_statuses: std::collections::HashMap<
            String,
            conductor_core::agent::AgentRunStatus,
        > = std::collections::HashMap::new();
        let mut agent_initialized = false;
        let mut seen_workflow_statuses: std::collections::HashMap<
            String,
            conductor_core::workflow::WorkflowRunStatus,
        > = std::collections::HashMap::new();
        let mut workflow_initialized = false;
        loop {
            interval.tick().await;
            let db = reaper_state.db.clone();
            let cfg = reaper_config.clone();
            let mut seen = std::mem::take(&mut seen_agent_statuses);
            let mut init = agent_initialized;
            let mut wf_seen = std::mem::take(&mut seen_workflow_statuses);
            let mut wf_init = workflow_initialized;
            let result = tokio::task::spawn_blocking(move || {
                let conn = db.blocking_lock();
                let mgr = AgentManager::new(&conn);
                mgr.reap_orphaned_runs()?;
                mgr.dismiss_expired_feedback_requests()?;
                let cfg = cfg.blocking_read();
                let wt_mgr = conductor_core::worktree::WorktreeManager::new(&conn, &cfg);
                wt_mgr.reap_stale_worktrees()?;
                if cfg.general.auto_cleanup_merged_branches {
                    match wt_mgr.cleanup_merged_worktrees(None) {
                        Ok(r) if r.cleaned > 0 => {
                            let n = r.cleaned;
                            tracing::info!("Auto-cleaned {n} merged worktree(s)")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("cleanup_merged_worktrees failed: {e}"),
                    }
                }
                conductor_core::workflow::reap_orphaned_workflow_runs(&conn)?;
                conductor_core::workflow::reap_orphaned_script_steps(&conn)?;
                match conductor_core::workflow::reap_finalization_stuck_workflow_runs(&conn, 60) {
                    Ok(n) if n > 0 => {
                        tracing::info!("Reaper finalized {n} stuck workflow run(s)")
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}")
                    }
                }
                if cfg.general.stale_workflow_minutes > 0 {
                    match conductor_core::workflow::reap_stale_workflow_runs(
                        &conn,
                        cfg.general.stale_workflow_minutes as i64,
                    ) {
                        Ok(reaped) if !reaped.is_empty() => {
                            tracing::info!("Reaped {} stale workflow run(s)", reaped.len());
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("reap_stale_workflow_runs failed: {e}"),
                    }
                }
                {
                    let conductor_bin_dir = conductor_core::workflow::resolve_conductor_bin_dir();
                    conductor_core::workflow::claim_and_resume_expired_leases(
                        &conn,
                        &cfg,
                        conductor_bin_dir.clone(),
                    );
                    let auto_resume_limit = cfg.general.auto_resume_limit;
                    if auto_resume_limit > 0 {
                        match conductor_core::workflow::classify_resumable_workflows(
                            &conn,
                            auto_resume_limit,
                        ) {
                            Ok(n) if n > 0 => {
                                tracing::info!(
                                    "Classifier flagged {n} workflow run(s) for auto-resume"
                                )
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("classify_resumable_workflows failed: {e}"),
                        }
                        match conductor_core::workflow::claim_needs_resume_runs(&conn, &cfg) {
                            Ok(claimed) => {
                                for run_id in claimed {
                                    conductor_core::workflow::spawn_workflow_resume(
                                        run_id,
                                        Arc::new((*cfg).clone()),
                                        conductor_bin_dir.clone(),
                                        conductor_core::db::connection_db_path(&conn),
                                    );
                                }
                            }
                            Err(e) => tracing::warn!("claim_needs_resume_runs failed: {e}"),
                        }
                    }
                }

                // Detect agent run terminal transitions and fire notifications.
                let latest_runs = mgr.latest_runs_by_worktree()?;
                let worktrees = wt_mgr.list(None, false)?;
                let wt_slugs: std::collections::HashMap<&str, &str> = worktrees
                    .iter()
                    .map(|wt| (wt.id.as_str(), wt.slug.as_str()))
                    .collect();
                let runs_iter = latest_runs.iter().map(|(wt_id, run)| {
                    let slug = wt_slugs.get(wt_id.as_str()).copied();
                    (slug, run)
                });
                let transitions = conductor_web::notify::detect_agent_terminal_transitions(
                    runs_iter, &mut seen, &mut init,
                );
                for t in &transitions {
                    conductor_web::notify::fire_agent_run_notification(
                        &conn,
                        &cfg.notifications,
                        cfg.notify_hooks(),
                        Arc::new(conductor_core::notify::SqliteDedupStore::default_db()),
                        &conductor_web::notify::AgentRunNotificationArgs {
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

                // Detect workflow run terminal transitions and fire notifications.
                let workflow_runs = conductor_core::workflow::list_all_workflow_runs(&conn, 200)?;
                let wf_transitions = conductor_web::notify::detect_workflow_terminal_transitions(
                    workflow_runs.iter(),
                    &mut wf_seen,
                    &mut wf_init,
                );
                for t in &wf_transitions {
                    let wf_ctx = conductor_web::notify::NotificationCtx {
                        conn: &conn,
                        config: &cfg.notifications,
                        hooks: cfg.notify_hooks(),
                        dedup_store: Arc::new(
                            conductor_core::notify::SqliteDedupStore::default_db(),
                        ),
                    };
                    conductor_web::notify::fire_workflow_notification(
                        &wf_ctx,
                        &conductor_web::notify::WorkflowNotificationArgs {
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
                }

                // Fire cost/duration spike notifications for completed root runs.
                {
                    let run_by_id: std::collections::HashMap<
                        &str,
                        &conductor_core::workflow::ConductorWorkflowRun,
                    > = workflow_runs.iter().map(|r| (r.id.as_str(), r)).collect();
                    for t in &wf_transitions {
                        if t.succeeded && t.parent_workflow_run_id.is_none() {
                            if let Ok(Some(baseline)) =
                                conductor_core::workflow::get_workflow_spike_baseline(
                                    &conn,
                                    &t.workflow_name,
                                    30,
                                    5,
                                )
                            {
                                if let Some(run) = run_by_id.get(t.run_id.as_str()) {
                                    let llm_metrics = run.extensions.get::<conductor_core::workflow::LlmRunMetrics>();
                                    if let Some(cost_usd) = llm_metrics.as_ref().and_then(|m| m.total_cost_usd) {
                                        if baseline.avg_cost_usd > 0.0 {
                                            let multiple = cost_usd / baseline.avg_cost_usd;
                                            conductor_web::notify::fire_cost_spike_notification(
                                                &conn,
                                                &cfg.notifications,
                                                cfg.notify_hooks(),
                                                Arc::new(conductor_core::notify::SqliteDedupStore::default_db()),
                                                &conductor_web::notify::CostSpikeArgs {
                                                    common: conductor_web::notify::SpikeCommon {
                                                        run_id: &t.run_id,
                                                        workflow_name: &t.workflow_name,
                                                        target_label: t.target_label.as_deref(),
                                                        multiple,
                                                        duration_ms: run.total_duration_ms,
                                                        repo_slug: &t.repo_slug,
                                                        branch: &t.branch,
                                                        parent_workflow_run_id: t
                                                            .parent_workflow_run_id
                                                            .as_deref(),
                                                        repo_id: t.repo_id.as_deref(),
                                                        worktree_id: t.worktree_id.as_deref(),
                                                    },
                                                    cost_usd,
                                                },
                                            );
                                        }
                                    }
                                    if let Some(dur_ms) = run.total_duration_ms {
                                        if baseline.p75_duration_ms > 0.0 {
                                            let multiple = dur_ms as f64 / baseline.p75_duration_ms;
                                            conductor_web::notify::fire_duration_spike_notification(
                                                &conn,
                                                &cfg.notifications,
                                                cfg.notify_hooks(),
                                                Arc::new(conductor_core::notify::SqliteDedupStore::default_db()),
                                                &conductor_web::notify::DurationSpikeArgs {
                                                    common: conductor_web::notify::SpikeCommon {
                                                        run_id: &t.run_id,
                                                        workflow_name: &t.workflow_name,
                                                        target_label: t.target_label.as_deref(),
                                                        multiple,
                                                        duration_ms: run.total_duration_ms,
                                                        repo_slug: &t.repo_slug,
                                                        branch: &t.branch,
                                                        parent_workflow_run_id: t
                                                            .parent_workflow_run_id
                                                            .as_deref(),
                                                        repo_id: t.repo_id.as_deref(),
                                                        worktree_id: t.worktree_id.as_deref(),
                                                    },
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Fire gate-pending-too-long notifications.
                {
                    let waiting_steps =
                        conductor_core::workflow::list_all_waiting_gate_steps(&conn)?;
                    let now = chrono::Utc::now();
                    for (step, workflow_name, target_label) in &waiting_steps {
                        if let Some(ref started_at_str) = step.started_at {
                            let pending_ms =
                                conductor_core::notify::gate_pending_ms(started_at_str, now);
                            let (rs, br) =
                                conductor_core::notify::parse_target_label(target_label.as_deref());
                            conductor_web::notify::fire_gate_pending_too_long_notification(
                                &conn,
                                &cfg.notifications,
                                cfg.notify_hooks(),
                                Arc::new(conductor_core::notify::SqliteDedupStore::default_db()),
                                &conductor_web::notify::GatePendingTooLongArgs {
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

                Ok::<_, conductor_core::error::ConductorError>((seen, init, wf_seen, wf_init))
            })
            .await;
            match result {
                Ok(Ok((new_seen, new_init, new_wf_seen, new_wf_init))) => {
                    seen_agent_statuses = new_seen;
                    agent_initialized = new_init;
                    seen_workflow_statuses = new_wf_seen;
                    workflow_initialized = new_wf_init;
                }
                Ok(Err(e)) => tracing::warn!("periodic reaper failed: {e}"),
                Err(join_err) => tracing::warn!("periodic reaper panicked: {join_err}"),
            }
        }
    });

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
    // also emits an event when the milestone queue changed.
    let db_event_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        let mut detector = conductor_web::db_events::DbEventDetector::default();
        let mut queue_watcher = conductor_web::db_events::QueueWatcher::default();
        // Fires `feedback.requested` and `gate.waiting` through hooks; shares claims with the TUI.
        let mut pending_notifier = conductor_core::notify::PendingNotifier::new();
        // Fires `session.idle` through hooks from this 2 s loop, so the delay is precise.
        let mut idle_notifier = conductor_core::notify::SessionIdleNotifier::new();
        // Reads interactive session transcripts (cost/token metrics, denied permissions).
        let mut transcript_ingester = conductor_core::session::TranscriptIngester::with_tick_budget(
            conductor_core::session::WEB_TICK_BYTE_BUDGET,
        );
        loop {
            interval.tick().await;
            let db = db_event_state.db.clone();
            let events_bus = db_event_state.events.clone();
            let db_path = db_event_state.db_path.clone();
            let cfg = db_event_state.config.clone();
            let result = tokio::task::spawn_blocking(move || {
                let conn = db.blocking_lock();
                // Apply hook events that were spooled while the database was busy,
                // so a drained PermissionRequest notifies on this same tick.
                conductor_core::session::spool::drain_for_db(&conn, &db_path);
                let now = chrono::Utc::now();
                // Bounded by the small web per-tick byte budget: the shared connection is held here.
                transcript_ingester.poll(&conn, now);
                let cfg = cfg.blocking_read();
                idle_notifier.poll(
                    &conn,
                    &cfg.notifications,
                    cfg.notify_hooks(),
                    Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path)),
                    now,
                );
                let res = conductor_web::db_events::poll_pending(
                    &mut detector,
                    &mut pending_notifier,
                    &conn,
                    &cfg.notifications,
                    cfg.notify_hooks(),
                    now,
                );
                let queue_res = queue_watcher.poll(&conn, &cfg);
                (
                    detector,
                    queue_watcher,
                    pending_notifier,
                    idle_notifier,
                    transcript_ingester,
                    res,
                    queue_res,
                )
            })
            .await;
            match result {
                Ok((d, q, p, n, t, res, queue_res)) => {
                    detector = d;
                    queue_watcher = q;
                    pending_notifier = p;
                    idle_notifier = n;
                    transcript_ingester = t;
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
                }
                Err(e) => {
                    // notification_log dedup prevents duplicates with a fresh detector.
                    tracing::warn!("db event detector panicked: {e}");
                    detector = conductor_web::db_events::DbEventDetector::default();
                    queue_watcher = conductor_web::db_events::QueueWatcher::default();
                    pending_notifier = conductor_core::notify::PendingNotifier::new();
                    idle_notifier = conductor_core::notify::SessionIdleNotifier::new();
                    transcript_ingester =
                        conductor_core::session::TranscriptIngester::with_tick_budget(
                            conductor_core::session::WEB_TICK_BYTE_BUDGET,
                        );
                }
            }
        }
    });

    let origins: Vec<HeaderValue> = vec![
        format!("http://localhost:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
        format!("http://127.0.0.1:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
    ];

    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);

    // CORS stays outermost, so a preflight OPTIONS request is answered without the token.
    let app = with_auth(app_router(), token)
        .layer(TraceLayer::new_for_http())
        .layer(cors)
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
    use super::{compute_step_events, parse_args};
    use conductor_core::agent::{AgentRun, AgentRunEvent, AgentRunStatus};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_accepts_the_flag_and_help() {
        assert!(!parse_args(args(&[])).unwrap().unwrap().allow_plain_http);
        assert!(
            parse_args(args(&["--allow-plain-http"]))
                .unwrap()
                .unwrap()
                .allow_plain_http
        );
        assert!(parse_args(args(&["--help"])).unwrap().is_none());
        assert!(parse_args(args(&["-h"])).unwrap().is_none());
    }

    #[test]
    fn parse_args_refuses_an_unknown_argument() {
        let err = parse_args(args(&["--tls"])).err().unwrap();
        assert!(err.contains("--tls"), "{err}");
    }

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

#[cfg(test)]
conductor_core::isolate_test_home!();
