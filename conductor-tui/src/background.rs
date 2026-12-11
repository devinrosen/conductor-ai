use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use conductor_core::agent::AgentManager;
use conductor_core::config::{db_path, load_config};
use conductor_core::db::open_database;
use conductor_core::error::ConductorError;
use conductor_core::github;
use conductor_core::github_app;
use conductor_core::issue_source::IssueSourceManager;
use conductor_core::repo::RepoManager;
use conductor_core::ticket_source::TicketSource;
use conductor_core::tickets::{TicketInput, TicketSyncer};
use conductor_core::worktree::WorktreeManager;

use crate::action::{Action, DataRefreshedPayload, WorkflowDataPayload};
use crate::event::BackgroundSender;

pub(crate) struct PollResult {
    pub action: Action,
    pub config: conductor_core::config::Config,
    pub conn: rusqlite::Connection,
}

// Workflow terminal transition detection is now in conductor_core::notify::detect_workflow_terminal_transitions.

/// Spawn the DB poller thread. Polls every `interval` and sends DataRefreshed events.
pub fn spawn_db_poller(
    tx: BackgroundSender,
    interval: Duration,
    selected_worktree_id: Arc<Mutex<Option<String>>>,
    selected_repo_id: Arc<Mutex<Option<String>>>,
) {
    use std::collections::{HashMap, HashSet};

    thread::spawn(move || {
        let mut seen: HashMap<String, conductor_core::workflow::WorkflowRunStatus> = HashMap::new();
        // On the first poll `seen` is empty, so every pre-existing terminal run would
        // look like a fresh transition. Skip notifications until the map is seeded.
        let mut initialized = false;
        // Track IDs that have already been notified this session so we skip redundant
        // INSERT OR IGNORE attempts on every subsequent tick.
        let mut notified_feedback_ids: HashSet<String> = HashSet::new();
        let mut notified_gate_ids: HashSet<String> = HashSet::new();
        let mut notified_grouped_run_ids: HashSet<String> = HashSet::new();
        // `session.idle` queries the DB itself and remembers which idle periods it handled.
        let mut session_idle_notifier = conductor_core::notify::SessionIdleNotifier::new();
        // Reads interactive session transcripts for cost/token metrics and denied
        // permissions (RFC 021 §9, §11). Keeps a denial-scan cursor between ticks.
        let mut transcript_ingester = conductor_core::session::TranscriptIngester::new();
        // Agent run terminal transition tracking (similar to workflow transitions).
        let mut seen_agent_statuses: HashMap<String, conductor_core::agent::AgentRunStatus> =
            HashMap::new();
        let mut agent_initialized = false;
        // Incremental turn-counting state: run_id → (byte_offset, turn_count).
        // Keyed by run ID (not worktree ID) so that a new run on the same
        // worktree starts with a fresh offset instead of inheriting a stale one.
        let mut turn_state: HashMap<String, (u64, i64)> = HashMap::new();
        loop {
            thread::sleep(interval);
            let sel_wt = selected_worktree_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let sel_repo = selected_repo_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(PollResult {
                mut action,
                config,
                conn,
            }) = poll_data(sel_wt, sel_repo)
            {
                // Compute live turn counts incrementally, reusing byte offsets from
                // the previous tick so only newly-appended log bytes are parsed.
                if let Action::DataRefreshed(ref mut payload) = action {
                    use conductor_core::agent::{count_turns_incremental, AgentRunStatus};

                    let mut live_turns = HashMap::new();
                    let mut live_run_ids = HashSet::new();
                    for (wt_id, run) in &payload.latest_agent_runs {
                        if run.status == AgentRunStatus::Running {
                            if let Some(ref path) = run.log_file {
                                let (prev_offset, prev_count) =
                                    turn_state.get(&run.id).copied().unwrap_or((0, 0));
                                let (new_offset, new_count) =
                                    count_turns_incremental(path, prev_offset, prev_count);
                                turn_state.insert(run.id.clone(), (new_offset, new_count));
                                live_turns.insert(wt_id.clone(), new_count);
                                live_run_ids.insert(run.id.clone());
                            }
                        }
                    }
                    // Prune entries for runs that are no longer active.
                    turn_state.retain(|run_id, _| live_run_ids.contains(run_id));

                    payload.live_turns_by_worktree = live_turns;

                    // Ingest before notifications so a denial that moves a session to idle
                    // can notify on this tick. This is the poller thread, not the UI thread.
                    transcript_ingester.poll(&conn, chrono::Utc::now());

                    // Reuse the connection returned by poll_data() — no need to open a
                    // second connection just for notification claims.
                    // Always pass the connection so dedup and hooks can run even when
                    // desktop/Slack notifications are disabled.
                    let claim_conn = Some(conn);

                    let all_runs = payload
                        .latest_workflow_runs_by_worktree
                        .values()
                        .chain(payload.active_non_worktree_workflow_runs.iter());
                    let transitions = conductor_core::notify::detect_workflow_terminal_transitions(
                        all_runs,
                        &mut seen,
                        &mut initialized,
                    );
                    if let Some(ref conn) = claim_conn {
                        let dedup_store =
                            Arc::new(conductor_core::notify::SqliteDedupStore::default_db());
                        // Build a run_id → ConductorWorkflowRun lookup for spike detection.
                        let run_by_id: HashMap<
                            &str,
                            &conductor_core::workflow::ConductorWorkflowRun,
                        > = payload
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
                            if t.succeeded && t.parent_workflow_run_id.is_none() {
                                if let Ok(Some(baseline)) =
                                    conductor_core::workflow::get_workflow_spike_baseline(
                                        conn,
                                        &t.workflow_name,
                                        30,
                                        5,
                                    )
                                {
                                    // Cost spike detection
                                    if let Some(run) = run_by_id.get(t.run_id.as_str()) {
                                        let metrics =
                                            run.run
                                                .extensions
                                                .get::<conductor_core::workflow::LlmRunMetrics>();
                                        if let Some(cost_usd) =
                                            metrics.as_ref().and_then(|m| m.total_cost_usd)
                                        {
                                            if baseline.avg_cost_usd > 0.0 {
                                                let multiple = cost_usd / baseline.avg_cost_usd;
                                                crate::notify::fire_cost_spike_notification(
                                                    conn,
                                                    &config.notifications,
                                                    config.notify_hooks(),
                                                    dedup_store.clone(),
                                                    &crate::notify::CostSpikeArgs {
                                                        common: crate::notify::SpikeCommon {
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
                                        // Duration spike detection
                                        if let Some(dur_ms) = run.total_duration_ms {
                                            if baseline.p75_duration_ms > 0.0 {
                                                let multiple =
                                                    dur_ms as f64 / baseline.p75_duration_ms;
                                                crate::notify::fire_duration_spike_notification(
                                                    conn,
                                                    &config.notifications,
                                                    config.notify_hooks(),
                                                    dedup_store.clone(),
                                                    &crate::notify::DurationSpikeArgs {
                                                        common: crate::notify::SpikeCommon {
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

                        // Fire feedback-requested notifications, skipping IDs already notified
                        // this session to avoid a redundant INSERT OR IGNORE on every tick.
                        let feedback_now = chrono::Utc::now();
                        let feedback_max_age =
                            chrono::Duration::seconds(conductor_core::notify::NOTIFY_MAX_AGE_SECS);
                        let to_notify: Vec<_> = payload
                            .pending_feedback_requests
                            .iter()
                            .filter(|req| {
                                notified_feedback_ids.insert(req.id.clone())
                                    && conductor_core::notify::is_recent(
                                        &req.created_at,
                                        feedback_now,
                                        feedback_max_age,
                                    )
                            })
                            .collect();
                        if !to_notify.is_empty() {
                            let run_ids: Vec<&str> =
                                to_notify.iter().map(|r| r.run_id.as_str()).collect();
                            let contexts = crate::notify::feedback_run_contexts(conn, &run_ids)
                                .unwrap_or_else(|e| {
                                    tracing::warn!("feedback run context lookup failed: {e}");
                                    Default::default()
                                });
                            let empty = crate::notify::FeedbackRunContext::default();
                            for req in to_notify {
                                let ctx = contexts.get(&req.run_id).unwrap_or(&empty);
                                crate::notify::fire_feedback_notification(
                                    conn,
                                    &config.notifications,
                                    config.notify_hooks(),
                                    dedup_store.clone(),
                                    &crate::notify::FeedbackNotificationParams {
                                        request_id: &req.id,
                                        run_id: &req.run_id,
                                        prompt_preview: &req.prompt,
                                        repo_slug: &ctx.repo_slug,
                                        branch: &ctx.branch,
                                        worktree_slug: ctx.worktree_slug.as_deref(),
                                    },
                                );
                            }
                        }

                        // Fire session.idle for interactive sessions idle past the delay.
                        session_idle_notifier.poll(
                            conn,
                            &config.notifications,
                            config.notify_hooks(),
                            dedup_store.clone(),
                            chrono::Utc::now(),
                        );

                        // Fire gate-waiting notifications, grouping by workflow_run_id.
                        // For runs with >1 waiting gate, fire a single grouped notification
                        // instead of one per gate.
                        {
                            // Group un-notified steps by workflow_run_id
                            type GateEntry = (
                                conductor_core::workflow::WorkflowRunStep,
                                String,
                                Option<String>,
                            );
                            let mut by_run: HashMap<String, Vec<&GateEntry>> = HashMap::new();
                            for entry in &payload.waiting_gate_steps {
                                let (step, _, _) = entry;
                                if !notified_gate_ids.contains(&step.id) {
                                    by_run
                                        .entry(step.workflow_run_id.clone())
                                        .or_default()
                                        .push(entry);
                                }
                            }

                            for (run_id, steps) in &by_run {
                                if steps.len() == 1 {
                                    // Single gate: fire individual notification (no behavior change)
                                    let (step, workflow_name, target_label) = steps[0];
                                    notified_gate_ids.insert(step.id.clone());
                                    let (rs, br) = conductor_core::notify::parse_target_label(
                                        target_label.as_deref(),
                                    );
                                    let gate_type = step
                                        .gate_type
                                        .as_deref()
                                        .map(conductor_core::workflow::GateType::from);
                                    crate::notify::fire_gate_notification(
                                        conn,
                                        &config.notifications,
                                        config.notify_hooks(),
                                        dedup_store.clone(),
                                        &crate::notify::GateNotificationParams {
                                            step_id: &step.id,
                                            step_name: &step.step_name,
                                            workflow_name,
                                            target_label: target_label.as_deref(),
                                            gate_type: gate_type.as_ref(),
                                            gate_prompt: step.gate_prompt.as_deref(),
                                            repo_slug: rs,
                                            branch: br,
                                            ticket_url: None,
                                        },
                                    );
                                } else if !notified_grouped_run_ids.contains(run_id) {
                                    // Multiple gates: fire a single grouped notification
                                    let (_, workflow_name, target_label) = steps[0];
                                    let parsed_gates: Vec<
                                        Option<conductor_core::workflow::GateType>,
                                    > = steps
                                        .iter()
                                        .map(|(s, _, _)| {
                                            s.gate_type
                                                .as_deref()
                                                .map(conductor_core::workflow::GateType::from)
                                        })
                                        .collect();
                                    let gate_types: Vec<
                                        Option<&conductor_core::workflow::GateType>,
                                    > = parsed_gates.iter().map(|o| o.as_ref()).collect();
                                    crate::notify::fire_grouped_gate_notification(
                                        conn,
                                        &config.notifications,
                                        config.notify_hooks(),
                                        dedup_store.clone(),
                                        &crate::notify::GroupedGateNotificationParams {
                                            run_id,
                                            workflow_name,
                                            target_label: target_label.as_deref(),
                                            gate_types,
                                            count: steps.len(),
                                        },
                                    );
                                    notified_grouped_run_ids.insert(run_id.clone());
                                    // Mark all individual step IDs to prevent re-processing
                                    for (step, _, _) in steps {
                                        notified_gate_ids.insert(step.id.clone());
                                    }
                                }
                            }
                        }

                        // Fire gate-pending-too-long notifications for any gate step that has
                        // been waiting past the configured threshold.
                        {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            for (step, workflow_name, target_label) in &payload.waiting_gate_steps {
                                if let Some(ref started_at_str) = step.started_at {
                                    let pending_ms =
                                        chrono::DateTime::parse_from_rfc3339(started_at_str)
                                            .ok()
                                            .map(|dt| {
                                                now_ms.saturating_sub(
                                                    dt.timestamp_millis().max(0) as u64
                                                )
                                            })
                                            .unwrap_or(0);
                                    let (rs, br) = conductor_core::notify::parse_target_label(
                                        target_label.as_deref(),
                                    );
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

                        // Detect agent run terminal transitions and fire notifications.
                        {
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
                            let transitions =
                                conductor_core::notify::detect_agent_terminal_transitions(
                                    runs_iter,
                                    &mut seen_agent_statuses,
                                    &mut agent_initialized,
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

                        // Prune resolved feedback requests to prevent unbounded growth.
                        notified_feedback_ids.retain(|id| {
                            payload
                                .pending_feedback_requests
                                .iter()
                                .any(|r| &r.id == id)
                        });

                        // Prune resolved gate steps to prevent unbounded growth.
                        notified_gate_ids.retain(|id| {
                            payload
                                .waiting_gate_steps
                                .iter()
                                .any(|(step, _, _)| &step.id == id)
                        });

                        // Prune grouped run IDs when all gates for that run are resolved.
                        notified_grouped_run_ids.retain(|run_id| {
                            payload
                                .waiting_gate_steps
                                .iter()
                                .any(|(step, _, _)| &step.workflow_run_id == run_id)
                        });
                    }
                }
                if !tx.send(action) {
                    break;
                }
            }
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

/// Load pending feedback requests and waiting gate steps for the notification loop.
/// Both come back empty when no notification sink is configured.
#[allow(clippy::type_complexity)]
fn load_notification_queries(
    conn: &rusqlite::Connection,
    config: &conductor_core::config::Config,
) -> (
    Vec<conductor_core::agent::FeedbackRequest>,
    Vec<(
        conductor_core::workflow::WorkflowRunStep,
        String,
        Option<String>,
    )>,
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
    (pending_feedback_requests, waiting_gate_steps)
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

/// Poll all data from the database. Returns a DataRefreshed action, the loaded config, and the
/// open DB connection so the caller can reuse it (e.g. for notification claims) without opening
/// a second connection on the same tick.
///
/// `selected_worktree_id` and `selected_repo_id` scope the agent-event queries to the
/// currently-viewed worktree/repo only, preventing a full table scan on every tick.
pub fn poll_data(
    selected_worktree_id: Option<String>,
    selected_repo_id: Option<String>,
) -> Option<PollResult> {
    let db = db_path();
    let conn = open_database(&db).ok()?;
    let config = load_config().unwrap_or_else(|e| {
        tracing::warn!("config parse error (using defaults): {e}");
        conductor_core::config::Config::default()
    });

    let repo_mgr = RepoManager::new(&conn, &config);
    let wt_mgr = WorktreeManager::new(&conn, &config);
    let ticket_syncer = TicketSyncer::new(&conn);
    let agent_mgr = AgentManager::new(&conn);

    // Apply interactive-session hook events spooled while the database was
    // busy (#3160). Every tick; a `read_dir` when there is nothing to do.
    conductor_core::session::spool::drain_for_db(&conn, &db);

    // Reap orphaned runs whose subprocess PID is no longer live and clean up
    // stale worktrees whose artifacts persist on disk after merge/abandon.
    // Throttle to at most once every 30 seconds to avoid subprocess liveness
    // checks on every poll tick.
    {
        static LAST_REAP: AtomicI64 = AtomicI64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        if now - LAST_REAP.load(Ordering::Relaxed) >= 30 {
            LAST_REAP.store(now, Ordering::Relaxed);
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
                match wt_mgr.cleanup_merged_worktrees(None) {
                    Ok(r) if r.cleaned > 0 => {
                        tracing::info!("Auto-cleaned {} merged worktree(s)", r.cleaned)
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("cleanup_merged_worktrees failed: {e}"),
                }
            }
            // recover_stuck_steps_from_db opens its own write connection internally,
            // so the read `conn` and the write path don't deadlock on the same mutex
            // inside SqliteWorkflowPersistence. Surfaces open_database failures as
            // tracing::warn! instead of swallowing them silently.
            match conductor_core::workflow::recover_stuck_steps_from_db(&conn, &db) {
                Ok(n) if n > 0 => tracing::debug!("Recovered {n} stuck workflow step(s)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("recover_stuck_steps_from_db failed: {e}"),
            }
            match conductor_core::workflow::reap_orphaned_workflow_runs(&conn) {
                Ok(n) if n > 0 => tracing::debug!("Reaped {n} orphaned workflow run(s)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("reap_orphaned_workflow_runs failed: {e}"),
            }
            match conductor_core::workflow::reap_orphaned_script_steps(&conn) {
                Ok(n) if n > 0 => tracing::debug!("Reaped {n} orphaned script step(s)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("reap_orphaned_script_steps failed: {e}"),
            }
            match conductor_core::workflow::reap_finalization_stuck_workflow_runs(&conn, 60) {
                Ok(n) if n > 0 => {
                    tracing::info!("Reaper finalized {n} stuck workflow run(s)")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}"),
            }
            {
                let conductor_bin_dir = conductor_core::workflow::resolve_conductor_bin_dir();
                let stale_mins = config.general.stale_workflow_minutes;
                let configurable_threshold = if stale_mins > 0 {
                    Some((stale_mins * 60) as i64)
                } else {
                    None
                };
                match conductor_core::workflow::claim_stuck_workflows(
                    &conn,
                    &config,
                    configurable_threshold,
                ) {
                    Ok(claimed) => conductor_core::workflow::spawn_claimed_runs(
                        claimed,
                        Arc::new(config.clone()),
                        conductor_bin_dir.clone(),
                        conductor_core::db::connection_db_path(&conn),
                    ),
                    Err(e) => tracing::warn!("claim_stuck_workflows failed: {e}"),
                }
                let auto_resume_limit = config.general.auto_resume_limit;
                if auto_resume_limit > 0 {
                    match conductor_core::workflow::classify_resumable_workflows(
                        &conn,
                        auto_resume_limit,
                    ) {
                        Ok(n) if n > 0 => {
                            tracing::info!("Classifier flagged {n} workflow run(s) for auto-resume")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("classify_resumable_workflows failed: {e}"),
                    }
                    match conductor_core::workflow::claim_needs_resume_runs(&conn, &config) {
                        Ok(claimed) => conductor_core::workflow::spawn_claimed_runs(
                            claimed,
                            Arc::new(config.clone()),
                            conductor_bin_dir.clone(),
                            conductor_core::db::connection_db_path(&conn),
                        ),
                        Err(e) => tracing::warn!("claim_needs_resume_runs failed: {e}"),
                    }
                }
            }
        }
    }

    let repos = repo_mgr.list().ok()?;
    let worktrees = wt_mgr.list(None, true).ok()?;
    let tickets = ticket_syncer.list(None).ok()?;
    let ticket_labels = ticket_syncer.get_all_labels().unwrap_or_default();
    let ticket_dependencies = ticket_syncer.get_all_dependencies().unwrap_or_default();
    let latest_agent_runs = agent_mgr.latest_runs_by_worktree().unwrap_or_default();
    let takeover_links =
        conductor_core::session::takeover::takeover_links(&conn).unwrap_or_default();
    let latest_repo_agent_runs = agent_mgr.latest_repo_scoped_runs_all().unwrap_or_default();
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

    // Same pattern for repo-scoped events, scoped to the currently-selected repo.
    let (repo_agent_events, repo_agent_events_id) = if let Some(ref repo_id) = selected_repo_id {
        let mut events = agent_mgr.list_events_for_repo(repo_id).unwrap_or_default();
        if events.is_empty() {
            let mut runs = agent_mgr.list_repo_scoped(repo_id).unwrap_or_default();
            runs.reverse();
            events = build_fallback_events(&runs);
        }
        (events, Some(repo_id.clone()))
    } else {
        (Vec::new(), None)
    };

    use conductor_core::workflow::WorkflowRunStatus;
    // Build a per-worktree map of the most recent *root* run for inline indicators.
    // Using list_root_workflow_runs ensures the parent run wins the per-worktree slot
    // rather than a concurrently-active child sub-workflow run.
    // Fetch recent runs sorted DESC; the first entry per worktree_id wins.
    let mut latest_workflow_runs_by_worktree = std::collections::HashMap::new();
    for run in conductor_core::workflow::list_root_workflow_runs(&conn, 100).unwrap_or_default() {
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
        conductor_core::workflow::list_active_non_worktree_workflow_runs(&conn, 50)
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
    let workflow_step_summaries =
        conductor_core::workflow::get_step_summaries_for_runs(&conn, &active_run_id_refs)
            .unwrap_or_default();
    let workflow_current_step_attempts =
        conductor_core::workflow::get_current_step_attempts_for_runs(&conn, &active_run_id_refs)
            .unwrap_or_else(|e| {
                tracing::warn!("get_current_step_attempts_for_runs failed: {e}");
                Default::default()
            });

    // ── Time estimation for active workflow runs ──
    let workflow_run_estimates = {
        use conductor_core::workflow::estimation;
        use conductor_core::workflow::{ConductorWorkflowRun, WorkflowRunStatus};

        let mut estimates = std::collections::HashMap::new();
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
            conductor_core::workflow::get_steps_for_runs(&conn, &active_est_run_id_refs)
                .unwrap_or_default();

        // Cache step histories per workflow name to avoid redundant queries
        let mut step_history_cache: std::collections::HashMap<
            String,
            std::collections::HashMap<String, Vec<i64>>,
        > = std::collections::HashMap::new();

        for run in &active_runs {
            let step_histories = step_history_cache
                .entry(run.workflow_name.clone())
                .or_insert_with(|| {
                    conductor_core::workflow::get_completed_step_durations(
                        &conn,
                        &run.workflow_name,
                        20,
                    )
                    .unwrap_or_default()
                });

            if step_histories.is_empty() {
                // Fall back to workflow-level estimate
                let hist = conductor_core::workflow::get_completed_run_durations(
                    &conn,
                    &run.workflow_name,
                    20,
                )
                .unwrap_or_default();
                if let Some(est) = estimation::estimate_with_confidence(None, &hist) {
                    let remaining =
                        estimation::estimated_remaining_ms(est.point_ms, &run.started_at);
                    let remaining_low =
                        estimation::estimated_remaining_ms(est.low_ms, &run.started_at);
                    let remaining_high =
                        estimation::estimated_remaining_ms(est.high_ms, &run.started_at);
                    estimates.insert(
                        run.id.clone(),
                        conductor_core::workflow::LiveEstimate {
                            remaining_ms: remaining,
                            low_remaining_ms: remaining_low,
                            high_remaining_ms: remaining_high,
                            confidence: est.confidence,
                        },
                    );
                }
                continue;
            }

            let step_ests = estimation::estimate_all_steps(step_histories);
            let empty = vec![];
            let steps = all_steps_by_run.get(&run.id).unwrap_or(&empty);
            if let Some(live_est) = estimation::live_remaining_estimate(steps, &step_ests) {
                estimates.insert(run.id.clone(), live_est);
            }
        }
        estimates
    };

    // Only run notification-specific queries when a notification sink is configured:
    // desktop/Slack (`[notifications] enabled`) or at least one `[[notify.hooks]]` entry.
    let (pending_feedback_requests, waiting_gate_steps) = load_notification_queries(&conn, &config);

    // Live turn counts are computed incrementally by the background loop caller.
    // Return an empty map here; the loop merges in the incremental state.
    let live_turns_by_worktree = std::collections::HashMap::new();

    let action = Action::DataRefreshed(Box::new(DataRefreshedPayload {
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
        live_turns_by_worktree,
        latest_repo_agent_runs,
        worktree_agent_events,
        worktree_agent_events_id,
        repo_agent_events,
        repo_agent_events_id,
        workflow_run_estimates,
        completed_token_totals_by_worktree,
    }));
    Some(PollResult {
        action,
        config,
        conn,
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
fn sync_sources_for_repo(
    tx: &BackgroundSender,
    syncer: &TicketSyncer,
    source_mgr: &IssueSourceManager,
    repo_id: &str,
    repo_slug: &str,
    remote_url: &str,
    token: Option<&str>,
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
                    let ts = ts.with_repo_slug(repo_slug);
                    let source_type = ts.source_type_str();
                    sync_repo(syncer, repo_id, repo_slug, source_type, || ts.sync(token))
                }
                Err(e) => Action::TicketSyncFailed {
                    repo_slug: repo_slug.to_string(),
                    error: format!("unsupported source type {:?}: {e}", source.source_type),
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

/// Spawn the workflow data poller. Polls workflow runs/steps for the given
/// worktree and run IDs every `interval` and sends WorkflowDataRefreshed events.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn spawn_workflow_poller(
    tx: BackgroundSender,
    interval: Duration,
    worktree_id: Option<String>,
    worktree_path: Option<String>,
    repo_path: Option<String>,
    repo_id: Option<String>,
    selected_run_id: Option<String>,
    selected_step_child_run_id: Option<String>,
) {
    thread::spawn(move || loop {
        thread::sleep(interval);
        if let Some(action) = poll_workflow_data(
            worktree_id.as_deref(),
            worktree_path.as_deref(),
            repo_path.as_deref(),
            repo_id.as_deref(),
            selected_run_id.as_deref(),
            selected_step_child_run_id.as_deref(),
        ) {
            if !tx.send(action) {
                break;
            }
        }
    });
}

fn poll_workflow_data(
    worktree_id: Option<&str>,
    worktree_path: Option<&str>,
    repo_path: Option<&str>,
    repo_id: Option<&str>,
    selected_run_id: Option<&str>,
    selected_step_child_run_id: Option<&str>,
) -> Option<Action> {
    use conductor_core::workflow::{WorkflowDef, WorkflowWarning};

    let db = db_path();
    let conn = open_database(&db).ok()?;

    // Skip FS scan when a run is selected — defs don't change during a run.
    let (defs, def_slugs, parse_warnings): (
        Option<Vec<_>>,
        Option<Vec<String>>,
        Vec<WorkflowWarning>,
    ) = if selected_run_id.is_some() {
        (None, None, Vec::new())
    } else if let Some(wt_path) = worktree_path {
        // Worktree-scoped: load defs from this worktree's filesystem path.
        let (mut defs, warnings) =
            conductor_core::workflow::list_defs(wt_path, repo_path.unwrap_or(""))
                .unwrap_or_default();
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
        (Some(defs), Some(Vec::new()), warnings)
    } else if let Some(rid) = repo_id {
        // Repo-scoped: scan all active worktrees of this repo, deduplicate by name.
        let mut all_defs: Vec<WorkflowDef> = Vec::new();
        let mut all_warnings = Vec::new();
        if let Ok(config) = conductor_core::config::load_config() {
            let wt_mgr = conductor_core::worktree::WorktreeManager::new(&conn, &config);
            let repo_mgr = conductor_core::repo::RepoManager::new(&conn, &config);
            let rp = repo_mgr
                .list()
                .unwrap_or_default()
                .into_iter()
                .find(|r| r.id == rid)
                .map(|r| r.local_path)
                .unwrap_or_default();
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for wt in wt_mgr.list(None, true).unwrap_or_default() {
                if wt.repo_id != rid {
                    continue;
                }
                let (mut wt_defs, warnings) =
                    conductor_core::workflow::list_defs(&wt.path, &rp).unwrap_or_default();
                all_warnings.extend(warnings);
                wt_defs.retain(|d| seen.insert(d.name.clone()));
                all_defs.extend(wt_defs);
            }
            // Fallback: no active worktrees → load from repo root
            if all_defs.is_empty() && !rp.is_empty() {
                let (repo_defs, warnings) =
                    conductor_core::workflow::list_defs(&rp, &rp).unwrap_or_default();
                all_warnings.extend(warnings);
                all_defs.extend(repo_defs);
            }
        }
        all_defs.sort_by(|a, b| {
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
        // def_slugs empty: all defs belong to the same repo, no slug labels needed.
        (Some(all_defs), Some(Vec::new()), all_warnings)
    } else {
        // Global mode: scan every registered worktree for workflow definitions.
        let mut all_defs = Vec::new();
        let mut all_slugs = Vec::new();
        let mut all_warnings = Vec::new();
        if let Ok(config) = conductor_core::config::load_config() {
            let wt_mgr = conductor_core::worktree::WorktreeManager::new(&conn, &config);
            let repo_mgr = conductor_core::repo::RepoManager::new(&conn, &config);
            let repos: std::collections::HashMap<String, (String, String)> = repo_mgr
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|r| (r.id, (r.slug, r.local_path)))
                .collect();
            let mut seen: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            let mut tagged: Vec<(String, String, WorkflowDef)> = Vec::new();
            for wt in wt_mgr.list(None, true).unwrap_or_default() {
                let (repo_slug, rp) = repos
                    .get(&wt.repo_id)
                    .map(|(s, p)| (s.as_str(), p.as_str()))
                    .unwrap_or(("?", ""));
                let (mut wt_defs, warnings) =
                    conductor_core::workflow::list_defs(&wt.path, rp).unwrap_or_default();
                all_warnings.extend(warnings);
                // Deduplicate by (repo_id, workflow_name): each worktree has its own
                // filesystem copy of .conductor/workflows/, so source_path differs per
                // worktree even for the same logical workflow.
                wt_defs.retain(|d| seen.insert((wt.repo_id.clone(), d.name.clone())));
                for d in wt_defs {
                    tagged.push((wt.repo_id.clone(), repo_slug.to_string(), d));
                }
            }
            // Fallback per repo: if no worktree-sourced defs were seen, load from repo root
            for (repo_id, (repo_slug, repo_path)) in &repos {
                if seen.iter().any(|(rid, _)| rid == repo_id) {
                    continue; // at least one def was found from a worktree
                }
                if repo_path.is_empty() {
                    continue;
                }
                let (mut repo_defs, warnings) =
                    conductor_core::workflow::list_defs(repo_path, repo_path).unwrap_or_default();
                all_warnings.extend(warnings);
                repo_defs.retain(|d| seen.insert((repo_id.clone(), d.name.clone())));
                for d in repo_defs {
                    tagged.push((repo_id.clone(), repo_slug.clone(), d));
                }
            }
            // Sort by repo_id, then group (named first, ungrouped last), then name.
            tagged.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| {
                        let ga = a.2.group.as_deref().unwrap_or("");
                        let gb = b.2.group.as_deref().unwrap_or("");
                        let ka: (u8, &str) = (if a.2.group.is_none() { 1 } else { 0 }, ga);
                        let kb: (u8, &str) = (if b.2.group.is_none() { 1 } else { 0 }, gb);
                        ka.cmp(&kb)
                    })
                    .then_with(|| a.2.name.cmp(&b.2.name))
            });
            for (_, slug, d) in tagged {
                all_slugs.push(slug);
                all_defs.push(d);
            }
        }
        (Some(all_defs), Some(all_slugs), all_warnings)
    };
    let runs = if let Some(wt_id) = worktree_id {
        conductor_core::workflow::list_workflow_runs(&conn, wt_id).unwrap_or_default()
    } else if let Some(rid) = repo_id {
        conductor_core::workflow::list_workflow_runs_for_repo(&conn, rid, 50).unwrap_or_default()
    } else {
        conductor_core::workflow::list_all_workflow_runs(&conn, 50).unwrap_or_default()
    };
    let steps = if let Some(run_id) = selected_run_id {
        conductor_core::workflow::get_workflow_steps(&conn, run_id).unwrap_or_default()
    } else {
        Vec::new()
    };
    // Labelled from the full step list; the main thread collapses loop iterations later.
    let step_attempts = match selected_run_id {
        Some(run_id) => conductor_core::workflow::step_attempts_for_steps(&conn, run_id, &steps)
            .unwrap_or_else(|e| {
                tracing::warn!("step_attempts_for_steps failed for run {run_id}: {e}");
                Default::default()
            }),
        None => Default::default(),
    };

    // Batch-fetch steps for ALL runs (not just leaves) so that:
    // 1. Direct-call steps on non-leaf parents are available for interleaving
    // 2. Step detail panel works for non-leaf parents
    let all_run_ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    let mut all_run_steps = match conductor_core::workflow::get_steps_for_runs(&conn, &all_run_ids)
    {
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
        match conductor_core::workflow::get_steps_for_runs(&conn, &ancestor_refs) {
            Ok(ancestor_steps) => all_run_steps.extend(ancestor_steps),
            Err(e) => {
                tracing::warn!(
                    "get_steps_for_runs failed for ancestor runs {:?}: {e}",
                    ancestor_ids
                );
            }
        }
    }

    // Load fan-out items for all foreach steps in the selected run (single batch query).
    let foreach_step_ids: Vec<&str> = steps
        .iter()
        .filter(|s| s.role == conductor_core::workflow::STEP_ROLE_FOREACH)
        .map(|s| s.id.as_str())
        .collect();
    let fan_out_items =
        match conductor_core::workflow::get_fan_out_items_for_steps(&conn, &foreach_step_ids) {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!("get_fan_out_items_for_steps failed: {e}");
                std::collections::HashMap::new()
            }
        };

    // Load agent events for the selected step's child run
    let agent_mgr = AgentManager::new(&conn);
    let (step_agent_events, step_agent_run) = if let Some(child_run_id) = selected_step_child_run_id
    {
        let events = agent_mgr
            .list_events_for_run(child_run_id)
            .unwrap_or_default();
        let run = agent_mgr.get_run(child_run_id).ok().flatten();
        (events, run)
    } else {
        (Vec::new(), None)
    };

    Some(Action::WorkflowDataRefreshed(Box::new(
        WorkflowDataPayload {
            workflow_defs: defs,
            workflow_def_slugs: def_slugs,
            workflow_runs: runs,
            workflow_steps: steps,
            workflow_step_attempts: step_attempts,
            step_agent_events,
            step_agent_run,
            workflow_parse_warnings: parse_warnings,
            all_run_steps,
            fan_out_items,
        },
    )))
}

/// One-shot async workflow data poll. Spawns a thread that loads defs, runs,
/// and steps and sends a `WorkflowDataRefreshed` action back.
#[allow(dead_code)]
pub fn spawn_workflow_poll_once(
    tx: BackgroundSender,
    worktree_id: Option<String>,
    worktree_path: Option<String>,
    repo_path: Option<String>,
    repo_id: Option<String>,
    selected_run_id: Option<String>,
    selected_step_child_run_id: Option<String>,
) {
    thread::spawn(move || {
        if let Some(action) = poll_workflow_data(
            worktree_id.as_deref(),
            worktree_path.as_deref(),
            repo_path.as_deref(),
            repo_id.as_deref(),
            selected_run_id.as_deref(),
            selected_step_child_run_id.as_deref(),
        ) {
            let _ = tx.send(action);
        }
    });
}

/// Like [`spawn_workflow_poll_once`] but clears an `AtomicBool` guard when done,
/// so the caller can prevent concurrent polls.
#[allow(clippy::too_many_arguments)]
pub fn spawn_workflow_poll_once_guarded(
    tx: BackgroundSender,
    worktree_id: Option<String>,
    worktree_path: Option<String>,
    repo_path: Option<String>,
    repo_id: Option<String>,
    selected_run_id: Option<String>,
    selected_step_child_run_id: Option<String>,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    thread::spawn(move || {
        let result = poll_workflow_data(
            worktree_id.as_deref(),
            worktree_path.as_deref(),
            repo_path.as_deref(),
            repo_id.as_deref(),
            selected_run_id.as_deref(),
            selected_step_child_run_id.as_deref(),
        );
        // Clear the guard before sending so the next tick can enqueue a new poll.
        in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(action) = result {
            let _ = tx.send(action);
        }
    });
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
/// user navigates quickly between repos (same pattern as the `LAST_REAP` guard
/// used for orphan reaping above). The guard is RAII so a thread panic cannot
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
        let (feedback, gates) = load_notification_queries(&conn, &hooks_only_config());
        assert_eq!(feedback.len(), 1);
        assert_eq!(gates.len(), 1);
    }

    #[test]
    fn load_notification_queries_default_config_returns_nothing() {
        let conn = seed_feedback_and_gate();
        let (feedback, gates) =
            load_notification_queries(&conn, &conductor_core::config::Config::default());
        assert!(feedback.is_empty());
        assert!(gates.is_empty());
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
}
