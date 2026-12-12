use std::sync::Arc;

use anyhow::Result;
use axum::http::{header, HeaderValue, Method};
use conductor_core::agent::AgentManager;
use conductor_core::config::db_path;
use conductor_core::Conductor;
use conductor_web::config::{load_web_config, save_web_config, WebConfig};
use rusqlite::Connection;
use tokio::sync::{Mutex, RwLock};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use conductor_web::assets::static_handler;
use conductor_web::events::{ConductorEvent, EventBus};
use conductor_web::openapi::ApiDoc;
use conductor_web::push::{self, PushPayload};
use conductor_web::routes::api_router;
use conductor_web::state::AppState;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

#[tokio::main]
async fn main() -> Result<()> {
    conductor_core::build_info::init(conductor_core::git_build_info!());

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let conductor = Conductor::open()?;
    let _process_guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Web,
    );

    let mut web_cfg = load_web_config()?;

    // Generate or load VAPID keys for push notifications.
    // The placeholder check detects zero-filled keys written by older versions.
    fn is_placeholder_key(key: &str) -> bool {
        key == "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    }
    let needs_keygen = web_cfg.push.vapid_public_key.is_none()
        || web_cfg.push.vapid_private_key.is_none()
        || web_cfg
            .push
            .vapid_private_key
            .as_deref()
            .map(is_placeholder_key)
            .unwrap_or(false)
        || web_cfg
            .push
            .vapid_public_key
            .as_deref()
            .map(is_placeholder_key)
            .unwrap_or(false);
    if needs_keygen {
        tracing::info!("Generating VAPID keys for push notifications");

        use p256::ecdsa::SigningKey;
        let signing_key = SigningKey::random(&mut rand_core::OsRng);
        let private_key_bytes = signing_key.to_bytes();
        let public_key_bytes = signing_key
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec();

        let private_key = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            private_key_bytes,
        );
        let public_key = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            public_key_bytes,
        );

        web_cfg.push.vapid_private_key = Some(private_key);
        web_cfg.push.vapid_public_key = Some(public_key);
        web_cfg.push.vapid_subject = Some("mailto:notifications@conductor.local".to_string());

        if let Err(e) = save_web_config(&web_cfg) {
            tracing::warn!("Failed to save VAPID keys to config: {e}");
        } else {
            tracing::info!("VAPID keys saved to config");
        }
    }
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
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        config: Arc::new(RwLock::new(config)),
        web_config: Arc::new(RwLock::new(web_cfg)),
        events: EventBus::new(64),
        db_path: db_path(),
        workflow_done_notify: None,
        opened_sessions: Default::default(),
    };

    // Spawn a background task that periodically reaps orphaned runs,
    // stale worktrees, and detects agent run terminal transitions for
    // notifications. Uses spawn_blocking to avoid blocking the tokio
    // runtime with synchronous DB queries and subprocess calls.
    let reaper_state = state.clone();
    let reaper_config = state.config.clone();
    let reaper_web_config = state.web_config.clone();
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

                // Collect push payloads for agent run transitions (sent in outer async context).
                let mut agent_push_payloads: Vec<PushPayload> = Vec::new();
                for t in &transitions {
                    agent_push_payloads.push(PushPayload {
                        title: if t.succeeded {
                            "Agent Run Completed"
                        } else {
                            "Agent Run Failed"
                        }
                        .to_string(),
                        body: format!(
                            "Agent run {} for worktree {}",
                            if t.succeeded {
                                "completed successfully"
                            } else {
                                "failed"
                            },
                            t.worktree_slug.as_deref().unwrap_or("unknown")
                        ),
                        tag: Some(format!("agent-run-{}", t.run_id)),
                        url: t
                            .worktree_slug
                            .as_ref()
                            .map(|slug| format!("/worktrees/{}", slug)),
                    });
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

                // Collect push payloads for workflow run transitions (sent in outer async context).
                let mut wf_push_payloads: Vec<PushPayload> = Vec::new();
                for t in &wf_transitions {
                    // A failed run that stopped on purpose says so, with its reason.
                    let stop_reason = if t.succeeded {
                        None
                    } else {
                        workflow_runs
                            .iter()
                            .find(|r| r.id == t.run_id)
                            .and_then(|r| r.stop_reason.as_deref())
                    };
                    let (title, body) = conductor_core::notify::workflow_push_text(
                        t.succeeded,
                        &t.workflow_name,
                        stop_reason,
                    );
                    wf_push_payloads.push(PushPayload {
                        title,
                        body,
                        tag: Some(format!("workflow-run-{}", t.run_id)),
                        url: Some(format!("/workflows/runs/{}", t.run_id)),
                    });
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
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    for (step, workflow_name, target_label) in &waiting_steps {
                        if let Some(ref started_at_str) = step.started_at {
                            let pending_ms = chrono::DateTime::parse_from_rfc3339(started_at_str)
                                .ok()
                                .map(|dt| {
                                    now_ms.saturating_sub(dt.timestamp_millis().max(0) as u64)
                                })
                                .unwrap_or(0);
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

                Ok::<_, conductor_core::error::ConductorError>((
                    seen,
                    init,
                    wf_seen,
                    wf_init,
                    agent_push_payloads,
                    wf_push_payloads,
                ))
            })
            .await;
            match result {
                Ok(Ok((
                    new_seen,
                    new_init,
                    new_wf_seen,
                    new_wf_init,
                    agent_payloads,
                    wf_payloads,
                ))) => {
                    seen_agent_statuses = new_seen;
                    agent_initialized = new_init;
                    seen_workflow_statuses = new_wf_seen;
                    workflow_initialized = new_wf_init;
                    if !agent_payloads.is_empty() || !wf_payloads.is_empty() {
                        let subscriptions = fetch_subscriptions(&reaper_state.db, "").await;
                        let web_cfg = reaper_web_config.read().await;
                        let mut all_expired = Vec::new();
                        for payload in agent_payloads.iter().chain(wf_payloads.iter()) {
                            match push::send_all(&subscriptions, &web_cfg.push, payload).await {
                                Ok(mut expired) => all_expired.append(&mut expired),
                                Err(e) => {
                                    tracing::warn!("push notification failed: {e}");
                                }
                            }
                        }
                        drop(web_cfg);
                        cleanup_expired_endpoints(&reaper_state.db, all_expired).await;
                    }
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
    // by other processes, fires their hooks and emits them on the EventBus (drives Web Push
    // and SSE).
    let db_event_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        let mut detector = conductor_web::db_events::DbEventDetector::default();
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
                let idle_cfg = &cfg.notifications.session_idle;
                // One candidate query per tick, shared by the hook notifier and the
                // Web Push detector; each loads details only for periods it hasn't handled.
                let candidates = conductor_core::notify::idle_candidates_for_tick(
                    &conn,
                    &cfg.notifications,
                    cfg.notify_hooks(),
                    now,
                );
                idle_notifier.poll_candidates(
                    &conn,
                    &cfg.notifications,
                    cfg.notify_hooks(),
                    Arc::new(conductor_core::notify::SqliteDedupStore::new(db_path)),
                    now,
                    &candidates,
                );
                let mut res = conductor_web::db_events::poll_pending(
                    &mut detector,
                    &mut pending_notifier,
                    &conn,
                    &cfg.notifications,
                    cfg.notify_hooks(),
                    now,
                );
                if idle_cfg.web_push {
                    res = res.and_then(|mut evs| {
                        evs.extend(detector.poll_session_idle_candidates(
                            &conn,
                            now,
                            &candidates,
                        )?);
                        Ok(evs)
                    });
                }
                (
                    detector,
                    pending_notifier,
                    idle_notifier,
                    transcript_ingester,
                    res,
                )
            })
            .await;
            match result {
                Ok((d, p, n, t, res)) => {
                    detector = d;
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
                }
                Err(e) => {
                    // notification_log dedup prevents duplicates with a fresh detector.
                    tracing::warn!("db event detector panicked: {e}");
                    detector = conductor_web::db_events::DbEventDetector::default();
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

    // Spawn a task that subscribes to the EventBus and sends push notifications
    // for high-urgency gate-waiting and feedback-requested events in real time.
    let gate_state = state.clone();
    tokio::spawn(async move {
        let mut rx = gate_state.events.subscribe();
        loop {
            match rx.recv().await {
                Ok(ConductorEvent::WorkflowGateWaiting { run_id, .. }) => {
                    let db = gate_state.db.clone();
                    let web_cfg = gate_state.web_config.clone();
                    let run_id = run_id.clone();
                    tokio::spawn(async move {
                        let payload = PushPayload {
                            title: "Workflow paused — your review is needed".into(),
                            body: "Gate waiting for approval".into(),
                            tag: Some(format!("gate-{run_id}")),
                            url: Some(format!("/workflows/runs/{run_id}")),
                        };
                        dispatch_push(&db, &web_cfg, &payload, &format!(" for gate run {run_id}"))
                            .await;
                    });
                }
                Ok(ConductorEvent::FeedbackRequested {
                    run_id,
                    worktree_id,
                    ..
                }) => {
                    let db = gate_state.db.clone();
                    let web_cfg = gate_state.web_config.clone();
                    let run_id = run_id.clone();
                    let worktree_id = worktree_id.clone();
                    tokio::spawn(async move {
                        let payload = PushPayload {
                            title: "Agent needs your input".into(),
                            body: format!("Feedback requested for run {run_id}"),
                            tag: Some(format!("feedback-{run_id}")),
                            url: Some(if worktree_id.is_empty() {
                                "/".to_string()
                            } else {
                                format!("/worktrees/{worktree_id}")
                            }),
                        };
                        dispatch_push(
                            &db,
                            &web_cfg,
                            &payload,
                            &format!(" for feedback run {run_id}"),
                        )
                        .await;
                    });
                }
                Ok(ConductorEvent::SessionIdle {
                    run_id,
                    worktree_id,
                    worktree_slug,
                    last_message_preview,
                    background_tasks,
                }) => {
                    let db = gate_state.db.clone();
                    let web_cfg = gate_state.web_config.clone();
                    tokio::spawn(async move {
                        let payload = push::session_idle_push_payload(
                            &run_id,
                            &worktree_id,
                            &worktree_slug,
                            &last_message_preview,
                            background_tasks,
                        );
                        dispatch_push(
                            &db,
                            &web_cfg,
                            &payload,
                            &format!(" for idle session {run_id}"),
                        )
                        .await;
                    });
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("gate-push subscriber lagged by {n} events");
                }
                Err(_) => break,
            }
        }
    });

    let host: std::net::IpAddr = std::env::var("CONDUCTOR_HOST")
        .unwrap_or_else(|_| "127.0.0.1".to_string())
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid CONDUCTOR_HOST: {e}"))?;
    let port: u16 = std::env::var("CONDUCTOR_PORT")
        .unwrap_or_else(|_| "3000".to_string())
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid CONDUCTOR_PORT: {e}"))?;

    if !host.is_loopback() {
        tracing::warn!(
            host = %host,
            "CONDUCTOR_HOST is bound to a non-loopback address; the conductor-web API has no \
             authentication and will be reachable by anyone who can reach this host. Use \
             127.0.0.1 (the default) unless an external auth layer (reverse proxy, VPN, etc.) \
             is in front of this server."
        );
    }

    let mut origins: Vec<HeaderValue> = vec![
        format!("http://localhost:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
        format!("http://127.0.0.1:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
    ];
    if let Ok(v) = "http://localhost:5173".parse() {
        origins.push(v);
    }
    if let Ok(v) = "http://127.0.0.1:5173".parse() {
        origins.push(v);
    }

    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);

    let app = api_router()
        .merge(SwaggerUi::new("/api/docs").url("/api/openapi.json", ApiDoc::openapi()))
        .fallback(static_handler)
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

async fn fetch_subscriptions(
    db: &Arc<Mutex<Connection>>,
    context: &str,
) -> Vec<push::PushSubscription> {
    let conn = db.lock().await;
    match push::get_all_subscriptions(&conn) {
        Ok(subs) => subs,
        Err(e) => {
            tracing::warn!("Failed to get push subscriptions{context}: {e}");
            Vec::new()
        }
    }
}

async fn cleanup_expired_endpoints(db: &Arc<Mutex<Connection>>, expired: Vec<String>) {
    if !expired.is_empty() {
        let conn = db.lock().await;
        for endpoint in expired {
            if let Err(e) = push::delete_subscription(&conn, &endpoint) {
                tracing::warn!("Failed to delete expired subscription {endpoint}: {e}");
            }
        }
    }
}

async fn dispatch_push(
    db: &Arc<Mutex<Connection>>,
    web_config: &Arc<RwLock<WebConfig>>,
    payload: &push::PushPayload,
    context: &str,
) {
    let subscriptions = fetch_subscriptions(db, context).await;
    let web_cfg = web_config.read().await;
    match push::send_all(&subscriptions, &web_cfg.push, payload).await {
        Ok(expired_endpoints) => {
            drop(web_cfg);
            cleanup_expired_endpoints(db, expired_endpoints).await;
        }
        Err(e) => {
            tracing::warn!("push notification failed{context}: {e}");
        }
    }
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
            conversation_id: None,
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
