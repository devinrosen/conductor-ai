//! The periodic reaper: every 30 seconds it ends orphaned runs, ends the workflow steps whose
//! agent run has ended, cleans up stale and merged worktrees, and fires the notifications of runs
//! that ended.
//!
//! A tick runs `gh` and `git` and can take minutes on a slow network. It opens its own database
//! connection and never takes `AppState::db`, so the API answers meanwhile (#4305).

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use conductor_core::agent::{AgentManager, AgentRunStatus};
use conductor_core::config::Config;
use conductor_core::error::Result;
use conductor_core::notify::SqliteDedupStore;
use conductor_core::workflow::{ConductorWorkflowRun, WorkflowRunStatus};
use conductor_core::worktree::{MergedCleanup, WorktreeManager};
use rusqlite::Connection;
use tokio::time::MissedTickBehavior;

use crate::state::AppState;

const PERIOD: Duration = Duration::from_secs(30);
/// A tick that takes longer than this is logged.
const SLOW_TICK: Duration = Duration::from_secs(10);

/// The run statuses of the last tick, from which the next one tells which runs have ended.
#[derive(Clone, Default)]
struct Seen {
    agents: HashMap<String, AgentRunStatus>,
    agents_initialized: bool,
    workflows: HashMap<String, WorkflowRunStatus>,
    workflows_initialized: bool,
}

/// Start the reaper. Its first tick is one period from now: the server cleans up on startup.
pub fn spawn(state: AppState) {
    tokio::spawn(run_loop(PERIOD, move |seen| {
        tick(state.clone(), seen, |wt_mgr| {
            wt_mgr.cleanup_merged_worktrees(None)
        })
    }));
}

/// Run `tick` every `period`, each one with what the one before it returned.
///
/// Ticks never overlap. One that takes longer than `period` delays the next, and the ticks missed
/// meanwhile are dropped. `Delay` rather than `Skip`: `Skip` keeps to the original grid, so a late
/// tick could be followed by another almost at once.
async fn run_loop<F, Fut>(period: Duration, mut tick: F)
where
    F: FnMut(Seen) -> Fut,
    Fut: Future<Output = Seen>,
{
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seen = Seen::default();
    loop {
        interval.tick().await;
        seen = tick(seen).await;
    }
}

/// One tick, on a blocking thread. `cleanup` is the merged-worktree cleanup, which tests stub.
///
/// A tick that fails still returns the statuses it knows. Without them, the next tick would take
/// every ended run for a new one.
async fn tick<F>(state: AppState, seen: Seen, cleanup: F) -> Seen
where
    F: FnOnce(&WorktreeManager<'_>) -> Result<MergedCleanup> + Send + 'static,
{
    // A clone, not the read guard: a tick can take minutes, and a waiting writer would block
    // every other reader.
    let config = state.config.read().await.clone();
    let db_path = state.db_path;
    let before = seen.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut seen = seen;
        let mut cleanup_time = Duration::ZERO;
        let started = Instant::now();
        let result = conductor_core::db::open_database(&db_path).and_then(|conn| {
            reap(
                &conn,
                &config,
                &db_path,
                &mut seen,
                &mut cleanup_time,
                cleanup,
            )
        });
        let total = started.elapsed();
        if is_slow(total) {
            tracing::warn!(
                "periodic reaper took {:.1}s, {:.1}s of it in the merged-worktree cleanup",
                total.as_secs_f64(),
                cleanup_time.as_secs_f64()
            );
        }
        if let Err(e) = result {
            tracing::warn!("periodic reaper failed: {e}");
        }
        seen
    })
    .await;
    result.unwrap_or_else(|join_err| {
        tracing::warn!("periodic reaper panicked: {join_err}");
        before
    })
}

fn is_slow(tick: Duration) -> bool {
    tick > SLOW_TICK
}

/// The work of one tick. Holds no write transaction while `gh` or `git` runs, so other
/// connections can write meanwhile.
fn reap(
    conn: &Connection,
    cfg: &Config,
    db_path: &Path,
    seen: &mut Seen,
    cleanup_time: &mut Duration,
    cleanup: impl FnOnce(&WorktreeManager<'_>) -> Result<MergedCleanup>,
) -> Result<()> {
    let dedup_store = Arc::new(SqliteDedupStore::new(db_path.to_path_buf()));
    let mgr = AgentManager::new(conn);
    mgr.reap_orphaned_runs()?;
    mgr.dismiss_expired_feedback_requests()?;
    let wt_mgr = WorktreeManager::new(conn, cfg);
    wt_mgr.reap_stale_worktrees()?;
    if cfg.general.auto_cleanup_merged_branches {
        let started = Instant::now();
        let result = cleanup(&wt_mgr);
        *cleanup_time = started.elapsed();
        match result {
            Ok(r) if r.cleaned > 0 => {
                let n = r.cleaned;
                tracing::info!("Auto-cleaned {n} merged worktree(s)")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("cleanup_merged_worktrees failed: {e}"),
        }
    }
    // Before the orphaned workflow runs, so a step whose agent run has ended ends with that run's
    // status rather than as a failure of its workflow run.
    match conductor_core::workflow::recover_stuck_steps_from_db(conn, db_path) {
        Ok(n) if n > 0 => tracing::info!("Recovered {n} stuck workflow step(s)"),
        Ok(_) => {}
        Err(e) => tracing::warn!("recover_stuck_steps_from_db failed: {e}"),
    }
    conductor_core::workflow::reap_orphaned_workflow_runs(conn)?;
    conductor_core::workflow::reap_orphaned_script_steps(conn)?;
    match conductor_core::workflow::reap_finalization_stuck_workflow_runs(conn, 60) {
        Ok(n) if n > 0 => tracing::info!("Reaper finalized {n} stuck workflow run(s)"),
        Ok(_) => {}
        Err(e) => tracing::warn!("reap_finalization_stuck_workflow_runs failed: {e}"),
    }
    if cfg.general.stale_workflow_minutes > 0 {
        match conductor_core::workflow::reap_stale_workflow_runs(
            conn,
            cfg.general.stale_workflow_minutes as i64,
        ) {
            Ok(reaped) if !reaped.is_empty() => {
                tracing::info!("Reaped {} stale workflow run(s)", reaped.len());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("reap_stale_workflow_runs failed: {e}"),
        }
    }

    // Detect agent run terminal transitions and fire notifications.
    let latest_runs = mgr.latest_runs_by_worktree()?;
    let worktrees = wt_mgr.list(None, false)?;
    let wt_slugs: HashMap<&str, &str> = worktrees
        .iter()
        .map(|wt| (wt.id.as_str(), wt.slug.as_str()))
        .collect();
    let runs_iter = latest_runs.iter().map(|(wt_id, run)| {
        let slug = wt_slugs.get(wt_id.as_str()).copied();
        (slug, run)
    });
    let transitions = crate::notify::detect_agent_terminal_transitions(
        runs_iter,
        &mut seen.agents,
        &mut seen.agents_initialized,
    );
    for t in &transitions {
        crate::notify::fire_agent_run_notification(
            conn,
            &cfg.notifications,
            cfg.notify_hooks(),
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

    // Detect workflow run terminal transitions and fire notifications.
    let workflow_runs = conductor_core::workflow::list_all_workflow_runs(conn, 200)?;
    let wf_transitions = crate::notify::detect_workflow_terminal_transitions(
        workflow_runs.iter(),
        &mut seen.workflows,
        &mut seen.workflows_initialized,
    );
    for t in &wf_transitions {
        let wf_ctx = crate::notify::NotificationCtx {
            conn,
            config: &cfg.notifications,
            hooks: cfg.notify_hooks(),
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
    }

    // Fire cost/duration spike notifications for completed root runs.
    let run_by_id: HashMap<&str, &ConductorWorkflowRun> =
        workflow_runs.iter().map(|r| (r.id.as_str(), r)).collect();
    for t in &wf_transitions {
        if let Some(run) = run_by_id.get(t.run_id.as_str()) {
            conductor_core::notify::fire_spike_notifications(
                conn,
                &cfg.notifications,
                cfg.notify_hooks(),
                dedup_store.clone(),
                t,
                &run.run,
            );
        }
    }

    // Fire gate-pending-too-long notifications.
    let waiting_steps = conductor_core::workflow::list_all_waiting_gate_steps(conn)?;
    let now = chrono::Utc::now();
    for (step, workflow_name, target_label) in &waiting_steps {
        if let Some(ref started_at_str) = step.started_at {
            let pending_ms = conductor_core::notify::gate_pending_ms(started_at_str, now);
            let (rs, br) = conductor_core::notify::parse_target_label(target_label.as_deref());
            crate::notify::fire_gate_pending_too_long_notification(
                conn,
                &cfg.notifications,
                cfg.notify_hooks(),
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

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tokio::sync::mpsc as async_mpsc;
    use tower::ServiceExt;

    use super::*;
    use crate::routes::api_router;
    use crate::test_helpers::seeded_state;

    /// How long a test waits for something that should happen at once.
    const PATIENCE: Duration = Duration::from_secs(20);

    fn nothing_merged(_: &WorktreeManager<'_>) -> Result<MergedCleanup> {
        Ok(MergedCleanup::default())
    }

    /// A tick running the real cleanup, blocked in a stubbed merge check.
    struct BlockedTick {
        release: mpsc::Sender<()>,
        tick: tokio::task::JoinHandle<Seen>,
    }

    impl BlockedTick {
        async fn start(state: &AppState) -> Self {
            let (entered_tx, mut entered) = async_mpsc::unbounded_channel();
            let (release, released) = mpsc::channel::<()>();
            let tick = tokio::spawn(tick(state.clone(), Seen::default(), move |wt_mgr| {
                wt_mgr.cleanup_merged_worktrees_stubbed(
                    |_, _| {
                        let _ = entered_tx.send(());
                        // Ends when the test releases it, fails or runs out of time.
                        let _ = released.recv_timeout(PATIENCE);
                        HashMap::new()
                    },
                    |_, _| Ok(()),
                )
            }));
            tokio::time::timeout(PATIENCE, entered.recv())
                .await
                .expect("the tick reaches the merge check")
                .expect("the merge check is called");
            Self { release, tick }
        }

        /// Check that the cleanup was blocked until now, then let the tick end.
        async fn finish(self) {
            assert!(!self.tick.is_finished(), "the cleanup was still blocked");
            self.release.send(()).unwrap();
            tokio::time::timeout(PATIENCE, self.tick)
                .await
                .expect("the tick ends")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn the_api_answers_while_the_cleanup_is_blocked() {
        let (_db_file, state) = seeded_state();
        let blocked = BlockedTick::start(&state).await;

        let request = Request::builder()
            .uri("/api/repos")
            .body(Body::empty())
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            api_router().with_state(state).oneshot(request),
        )
        .await
        .expect("GET /api/repos answers in under 1 second")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        blocked.finish().await;
    }

    #[tokio::test]
    async fn another_connection_can_write_while_the_cleanup_is_blocked() {
        let (_db_file, state) = seeded_state();
        let blocked = BlockedTick::start(&state).await;

        let other = Connection::open(&state.db_path).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        let rows = other
            .execute("UPDATE repos SET slug = 'renamed' WHERE id = 'r1'", [])
            .expect("no write lock is held");
        assert_eq!(rows, 1);

        blocked.finish().await;
    }

    #[tokio::test]
    async fn a_tick_never_takes_the_shared_connection() {
        let (_db_file, state) = seeded_state();
        let _shared = state.db.lock().await;
        let seen = tokio::time::timeout(
            PATIENCE,
            tick(state.clone(), Seen::default(), nothing_merged),
        )
        .await
        .expect("the tick doesn't wait for the shared connection");
        assert!(seen.workflows_initialized, "the tick ran to its end");
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_tick_is_followed_by_one_tick() {
        let start = tokio::time::Instant::now();
        let starts = Arc::new(Mutex::new(Vec::new()));
        let recorded = starts.clone();
        let ticks = run_loop(Duration::from_secs(30), move |seen| {
            let starts = recorded.clone();
            async move {
                let first = {
                    let mut starts = starts.lock().unwrap();
                    starts.push(start.elapsed().as_secs());
                    starts.len() == 1
                };
                if first {
                    tokio::time::sleep(Duration::from_secs(100)).await;
                }
                seen
            }
        });
        let ended = tokio::time::timeout(Duration::from_secs(200), ticks).await;
        assert!(ended.is_err(), "the loop never ends");
        assert_eq!(*starts.lock().unwrap(), [30, 130, 160, 190]);
    }

    #[test]
    fn a_tick_is_slow_above_ten_seconds() {
        assert!(!is_slow(Duration::from_secs(10)));
        assert!(is_slow(Duration::from_millis(10_001)));
    }

    #[tokio::test]
    async fn a_tick_ends_a_running_step_whose_agent_run_has_ended() {
        let (_db_file, state) = seeded_state();
        let conn = conductor_core::db::open_database(&state.db_path).unwrap();
        let agent_mgr = AgentManager::new(&conn);
        let parent = agent_mgr.create_run(None, "workflow", None).unwrap();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, \
              started_at, parent_workflow_run_id) \
             VALUES ('stuck-run', 'deploy', NULL, :parent_run_id, 'running', 0, 'manual', \
                     '2025-01-01T00:00:00Z', NULL)",
            rusqlite::named_params! { ":parent_run_id": parent.id },
        )
        .unwrap();
        let child = agent_mgr.create_run(None, "step prompt", None).unwrap();
        conn.execute(
            "UPDATE agent_runs SET status = 'completed', result_text = 'done' WHERE id = :id",
            rusqlite::named_params! { ":id": child.id },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration, \
              started_at, child_run_id) \
             VALUES ('s1', 'stuck-run', 'code-review', 'actor', 0, 'running', 0, \
                     '2020-01-01T00:00:00Z', :child_run_id)",
            rusqlite::named_params! { ":child_run_id": child.id },
        )
        .unwrap();

        tick(state.clone(), Seen::default(), nothing_merged).await;

        let (status, ended_at): (String, Option<String>) = conn
            .query_row(
                "SELECT status, ended_at FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "completed");
        assert!(ended_at.is_some(), "the step has an end time");
    }

    #[tokio::test]
    async fn a_failed_tick_keeps_the_seen_statuses() {
        let (_db_file, mut state) = seeded_state();
        let dir = tempfile::tempdir().unwrap();
        // A directory can't be opened as a database.
        state.db_path = dir.path().to_path_buf();
        let seen = Seen {
            agents: HashMap::from([("ar1".to_string(), AgentRunStatus::Completed)]),
            agents_initialized: true,
            workflows: HashMap::from([("wr1".to_string(), WorkflowRunStatus::Completed)]),
            workflows_initialized: true,
        };
        let after = tick(state, seen, nothing_merged).await;
        assert!(after.agents.contains_key("ar1"));
        assert!(after.agents_initialized);
        assert!(after.workflows.contains_key("wr1"));
        assert!(after.workflows_initialized);
    }
}
