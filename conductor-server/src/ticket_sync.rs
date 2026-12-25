//! The ticket-sync timer: shortly after startup and then every `[general] sync_interval_minutes`,
//! sync the tickets of every registered repo. The TUI's own timer stands down while a server runs.
//!
//! A round calls `gh` and can take minutes. It opens its own database connection and never takes
//! `AppState::db`, so the API answers meanwhile, and each source is fetched before anything is
//! written (`conductor_core::tickets::sync_all_repos`). Rounds never overlap.

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use conductor_core::tickets::{
    sync_all_repos_with, sync_timer_period, LiveFetch, SyncErrorLog, TicketFetch,
};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::events::ConductorEvent;
use crate::state::AppState;

/// How long after startup the first round runs.
const STARTUP_DELAY: Duration = Duration::from_secs(10);

/// Start the timer, or nothing when `sync_interval_minutes` is 0. The interval is read once: a
/// change takes effect after a restart.
pub async fn spawn(state: &AppState) -> Option<JoinHandle<()>> {
    let minutes = state.config.read().await.general.sync_interval_minutes;
    let Some(period) = sync_timer_period(minutes) else {
        tracing::info!("ticket sync timer is off (sync_interval_minutes = 0)");
        return None;
    };
    tracing::info!("syncing the tickets of every repo every {minutes} min");
    let state = state.clone();
    let fetch = Arc::new(LiveFetch);
    Some(tokio::spawn(run_loop(STARTUP_DELAY, period, move |log| {
        round(state.clone(), log, fetch.clone())
    })))
}

/// Run `round` after `first` and then every `period`, each one with the error log the one before
/// it returned.
///
/// Rounds never overlap: each is awaited before the next tick. One that takes longer than
/// `period` delays the next, and the ticks missed meanwhile are dropped.
async fn run_loop<F, Fut>(first: Duration, period: Duration, mut round: F)
where
    F: FnMut(SyncErrorLog) -> Fut,
    Fut: Future<Output = SyncErrorLog>,
{
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + first, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut log = SyncErrorLog::default();
    loop {
        interval.tick().await;
        log = round(log).await;
    }
}

/// One round on a blocking thread, with its own connection. Emits `milestones_changed` when a
/// ticket was added or closed, since `/api/milestones` is the one response built from the
/// tickets. A round that panics keeps the error log it was given.
async fn round<T>(state: AppState, log: SyncErrorLog, fetch: Arc<T>) -> SyncErrorLog
where
    T: TicketFetch + Send + Sync + 'static,
{
    // A clone, not the read guard: a round can take minutes.
    let config = state.config.read().await.clone();
    let db_path = state.db_path.clone();
    let events = state.events.clone();
    let before = log.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut log = log;
        let started = Instant::now();
        let round = conductor_core::db::open_database(&db_path).and_then(|conn| {
            sync_all_repos_with(&conn, &config, fetch.as_ref(), |_| {
                ControlFlow::Continue(())
            })
        });
        match round {
            Ok(round) => {
                log.record(&round);
                let failed = round.sources.iter().filter(|s| s.result.is_err()).count();
                let secs = started.elapsed().as_secs_f64();
                if round.changed() {
                    tracing::info!(
                        "ticket sync: {} source(s), {failed} failed, tickets added or closed, {secs:.1}s",
                        round.sources.len()
                    );
                    events.emit(ConductorEvent::MilestonesChanged {});
                } else {
                    tracing::debug!(
                        "ticket sync: {} source(s), {failed} failed, nothing added or closed, {secs:.1}s",
                        round.sources.len()
                    );
                }
            }
            Err(e) => tracing::warn!("ticket sync round failed: {e}"),
        }
        log
    })
    .await;
    result.unwrap_or_else(|join_err| {
        tracing::warn!("ticket sync round panicked: {join_err}");
        before
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use conductor_core::config::Config;
    use conductor_core::error::Result;
    use conductor_core::test_helpers::{insert_test_repo, make_ticket};
    use conductor_core::ticket_source::TicketSource;
    use conductor_core::tickets::{RepoTarget, TicketInput};
    use rusqlite::Connection;

    use super::*;
    use crate::test_helpers::empty_state;

    /// A fetch that returns one ticket for every source, without `gh`.
    struct OneTicket {
        fetches: AtomicUsize,
    }

    impl TicketFetch for OneTicket {
        fn token(&self, _config: &Config, _repo_owner: &str) -> Option<String> {
            None
        }

        fn current_remote(
            &self,
            _conn: &Connection,
            repo: RepoTarget<'_>,
            _token: Option<&str>,
        ) -> String {
            repo.remote_url.to_string()
        }

        fn fetch(&self, _source: &TicketSource, _token: Option<&str>) -> Result<Vec<TicketInput>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(vec![make_ticket("1", "a ticket")])
        }
    }

    fn ticket_count(conn: &Connection, repo_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM tickets WHERE repo_id = :repo_id",
            rusqlite::named_params! { ":repo_id": repo_id },
            |row| row.get(0),
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_due_timer_syncs_two_registered_repos() {
        let (_db, state) = empty_state();
        let conn = Connection::open(&state.db_path).unwrap();
        for (id, slug, remote) in [
            ("ra", "repo-a", "https://github.com/acme/a.git"),
            ("rb", "repo-b", "https://github.com/acme/b.git"),
        ] {
            insert_test_repo(&conn, id, slug, &format!("/tmp/{slug}"));
            conn.execute(
                "UPDATE repos SET remote_url = :remote WHERE id = :id",
                rusqlite::named_params! { ":remote": remote, ":id": id },
            )
            .unwrap();
        }
        let mut events = state.events.subscribe();
        // The round never takes the shared connection behind the API.
        let _shared = state.db.lock().await;

        let fetch = Arc::new(OneTicket {
            fetches: AtomicUsize::new(0),
        });
        let round_state = state.clone();
        let round_fetch = fetch.clone();
        let timer = tokio::spawn(run_loop(
            STARTUP_DELAY,
            Duration::from_secs(15 * 60),
            move |log| round(round_state.clone(), log, round_fetch.clone()),
        ));

        tokio::time::sleep(STARTUP_DELAY / 2).await;
        assert_eq!(fetch.fetches.load(Ordering::SeqCst), 0, "not due yet");

        let event = tokio::time::timeout(Duration::from_secs(60), events.recv())
            .await
            .expect("the due round emits an event")
            .unwrap();
        assert_eq!(event.event_name(), "milestones_changed");
        assert_eq!(fetch.fetches.load(Ordering::SeqCst), 2);
        assert_eq!(ticket_count(&conn, "ra"), 1);
        assert_eq!(ticket_count(&conn, "rb"), 1);
        timer.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_round_longer_than_the_interval_never_runs_beside_another() {
        let period = Duration::from_secs(60);
        let start = tokio::time::Instant::now();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(Mutex::new(Vec::new()));
        let (a, m, s) = (active.clone(), max_active.clone(), starts.clone());
        let timer = run_loop(STARTUP_DELAY, period, move |log| {
            let (active, max_active, starts) = (a.clone(), m.clone(), s.clone());
            async move {
                starts.lock().unwrap().push(start.elapsed().as_secs());
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(3 * period).await;
                active.fetch_sub(1, Ordering::SeqCst);
                log
            }
        });
        let ended = tokio::time::timeout(Duration::from_secs(600), timer).await;
        assert!(ended.is_err(), "the loop never ends");
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        // One round each time the one before ends, not one per period.
        assert_eq!(*starts.lock().unwrap(), [10, 190, 370, 550]);
    }

    #[tokio::test]
    async fn sync_interval_zero_starts_no_timer() {
        let (_db, state) = empty_state();
        state.config.write().await.general.sync_interval_minutes = 0;
        assert!(spawn(&state).await.is_none());

        state.config.write().await.general.sync_interval_minutes = 15;
        let timer = spawn(&state).await.expect("a timer at 15 minutes");
        timer.abort();
    }
}
