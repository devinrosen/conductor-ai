//! The ticket syncs of the server: the timer, shortly after startup and then every
//! `[general] sync_interval_minutes`, and `POST /api/tickets/sync` and `POST /api/queue`, which sync
//! on demand. The TUI's own timer stands down while a server runs.
//!
//! All of them go through [`TicketSyncs`], one sync per repo at a time: a sync asked for while one
//! of the repo runs waits for that one and gets its result. A sync calls `gh` and can take minutes.
//! It opens its own database connection and never takes `AppState::db`, so the API answers
//! meanwhile, and each source is fetched before anything is written
//! (`conductor_core::tickets::sync_repo`). Timer rounds never overlap.

use std::collections::HashMap;
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use conductor_core::repo::{Repo, RepoManager};
use conductor_core::tickets::{
    sync_repo, sync_repos, sync_timer_period, LiveFetch, RepoSyncSummary, SourceStep, SourceSync,
    SyncErrorLog, TicketFetch,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::events::ConductorEvent;
use crate::state::{on_database, AppState, DbWorkError};

/// How long after startup the first round runs.
const STARTUP_DELAY: Duration = Duration::from_secs(10);

/// What the sync of one repo did, source by source.
#[derive(Debug, Clone)]
pub struct RepoSyncOutcome {
    pub repo_id: String,
    pub repo_slug: String,
    pub sources: Vec<SourceSync>,
}

impl RepoSyncOutcome {
    /// The counts and the error, as `POST /api/tickets/sync` answers them.
    pub fn summary(&self) -> RepoSyncSummary {
        RepoSyncSummary::from_sources(&self.repo_id, &self.repo_slug, &self.sources)
    }

    /// The outcome of a sync that ended without one: it panicked.
    fn without_result(repo: &Repo) -> Self {
        RepoSyncOutcome {
            repo_id: repo.id.clone(),
            repo_slug: repo.slug.clone(),
            sources: vec![SourceSync {
                repo_id: repo.id.clone(),
                repo_slug: repo.slug.clone(),
                source_type: "tickets".to_string(),
                step: SourceStep::Sync,
                result: Err(format!("the sync of {} ended without a result", repo.slug)),
            }],
        }
    }
}

/// A result to come: `None` until the sync has ended.
type Pending = watch::Receiver<Option<Arc<RepoSyncOutcome>>>;

/// A sync that is running, and how many callers wait for it.
struct Running {
    result: Pending,
    waiting: usize,
}

/// The ticket syncs of the repos: one per repo at a time, whose result every caller that asked for
/// it meanwhile gets.
pub struct TicketSyncs {
    fetch: Arc<dyn TicketFetch + Send + Sync>,
    running: Mutex<HashMap<String, Running>>,
}

impl Default for TicketSyncs {
    fn default() -> Self {
        Self::new(Arc::new(LiveFetch))
    }
}

impl TicketSyncs {
    /// Syncs that fetch with `fetch`: [`LiveFetch`] but in tests.
    pub fn new(fetch: Arc<dyn TicketFetch + Send + Sync>) -> Self {
        TicketSyncs {
            fetch,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Sync the tickets of `repo`, or, while a sync of it runs, wait for that one, and return its
    /// outcome.
    ///
    /// The sync runs in a task of its own, so it goes on when the caller stops waiting, and its
    /// result goes to whoever waits then. A sync that added or closed a ticket emits
    /// `milestones_changed`, since `/api/milestones` is the one response built from the tickets.
    pub async fn sync(self: &Arc<Self>, state: &AppState, repo: Repo) -> Arc<RepoSyncOutcome> {
        let (mut result, lead) = {
            let mut running = self.lock();
            // A sync whose sender is gone has ended without a result: it isn't joined.
            let joined = running
                .get_mut(&repo.id)
                .filter(|sync| sync.result.has_changed().is_ok())
                .map(|sync| {
                    sync.waiting += 1;
                    sync.result.clone()
                });
            match joined {
                Some(result) => (result, None),
                None => {
                    let (sender, result) = watch::channel(None);
                    running.insert(
                        repo.id.clone(),
                        Running {
                            result: result.clone(),
                            waiting: 1,
                        },
                    );
                    let entry = Entry {
                        syncs: self.clone(),
                        repo_id: repo.id.clone(),
                        result: result.clone(),
                    };
                    (result, Some((sender, entry)))
                }
            }
        };
        if let Some((sender, entry)) = lead {
            // A clone, not the read guard: a sync can take minutes.
            let config = state.config.read().await.clone();
            let (db_path, events) = (state.db_path.clone(), state.events.clone());
            let fetch = self.fetch.clone();
            let repo = repo.clone();
            tokio::spawn(async move {
                let synced = repo.clone();
                let done = on_database(db_path, move |conn| {
                    Ok(sync_repo(conn, &config, &synced, fetch.as_ref()))
                })
                .await;
                let sources = match done {
                    Ok(sources) => sources,
                    Err(DbWorkError::Core(e)) => vec![SourceSync {
                        repo_id: repo.id.clone(),
                        repo_slug: repo.slug.clone(),
                        source_type: "database".to_string(),
                        step: SourceStep::Sync,
                        result: Err(format!("opening the database failed: {e}")),
                    }],
                    Err(DbWorkError::Join(e)) => {
                        tracing::warn!("the ticket sync of {} panicked: {e}", repo.slug);
                        // The entry goes first, then the sender: the callers get no result, and
                        // the next one starts anew.
                        drop(entry);
                        drop(sender);
                        return;
                    }
                };
                let outcome = Arc::new(RepoSyncOutcome {
                    repo_id: repo.id.clone(),
                    repo_slug: repo.slug.clone(),
                    sources,
                });
                // A sync asked for from now on starts anew and sees what this one wrote.
                drop(entry);
                if outcome.summary().changed() {
                    events.emit(ConductorEvent::MilestonesChanged {});
                }
                let _ = sender.send(Some(outcome));
            });
        }
        // The sender gone without a result: the sync panicked.
        let outcome = match result.wait_for(Option::is_some).await {
            Ok(outcome) => outcome.clone(),
            Err(_) => None,
        };
        outcome.unwrap_or_else(|| Arc::new(RepoSyncOutcome::without_result(&repo)))
    }

    /// How many callers wait for the running sync of `repo_id`, the one that started it too.
    #[cfg(test)]
    pub(crate) fn waiting(&self, repo_id: &str) -> usize {
        self.lock().get(repo_id).map_or(0, |sync| sync.waiting)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The running sync of a repo, removed on drop, so also when the sync panicked. Only this sync's
/// entry is removed, not one a later sync put in its place.
struct Entry {
    syncs: Arc<TicketSyncs>,
    repo_id: String,
    result: Pending,
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut running = self.syncs.lock();
        let ours = running
            .get(&self.repo_id)
            .is_some_and(|sync| sync.result.same_channel(&self.result));
        if ours {
            running.remove(&self.repo_id);
        }
    }
}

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
    Some(tokio::spawn(run_loop(STARTUP_DELAY, period, move |log| {
        round(state.clone(), log)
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

/// One round: the repos, listed on a connection of its own, synced one after another through
/// [`TicketSyncs`], so a repo already syncing isn't synced twice. Each repo that changed emits
/// `milestones_changed`. A round whose repos can't be listed keeps the error log it was given.
async fn round(state: AppState, log: SyncErrorLog) -> SyncErrorLog {
    let config = state.config.read().await.clone();
    let started = Instant::now();
    let listed = on_database(state.db_path.clone(), move |conn| {
        RepoManager::new(conn, &config).list()
    })
    .await;
    let repos = match listed {
        Ok(repos) => repos,
        Err(e) => {
            tracing::warn!("ticket sync round failed: {e}");
            return log;
        }
    };
    // The loop and the counting are core's; each repo is synced through `TicketSyncs`. A thread of
    // its own waits for each sync, so the runtime isn't blocked.
    let runtime = tokio::runtime::Handle::current();
    let syncing = state.clone();
    let round = crate::timings::spawn_blocking(move || {
        sync_repos(&repos, |repo| {
            let outcome = runtime.block_on(syncing.ticket_syncs.sync(&syncing, repo.clone()));
            (ControlFlow::Continue(()), outcome.sources.clone())
        })
    })
    .await;
    let round = match round {
        Ok(round) => round,
        Err(e) => {
            tracing::warn!("ticket sync round panicked: {e}");
            return log;
        }
    };
    let mut log = log;
    log.record(&round);
    let failed = round.sources.iter().filter(|s| s.result.is_err()).count();
    let secs = started.elapsed().as_secs_f64();
    if round.changed() {
        tracing::info!(
            "ticket sync: {} source(s), {failed} failed, tickets added or closed, {secs:.1}s",
            round.sources.len()
        );
    } else {
        tracing::debug!(
            "ticket sync: {} source(s), {failed} failed, nothing added or closed, {secs:.1}s",
            round.sources.len()
        );
    }
    log
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use conductor_core::config::Config;
    use conductor_core::test_helpers::StubTicketFetch;
    use rusqlite::Connection;

    use super::*;
    use crate::test_helpers::{empty_state, two_repos};

    fn ticket_count(conn: &Connection, repo_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM tickets WHERE repo_id = :repo_id",
            rusqlite::named_params! { ":repo_id": repo_id },
            |row| row.get(0),
        )
        .unwrap()
    }

    fn repo(state: &AppState, slug: &str) -> Repo {
        let conn = Connection::open(&state.db_path).unwrap();
        RepoManager::new(&conn, &Config::default())
            .get_by_slug(slug)
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_due_timer_syncs_two_registered_repos() {
        let (_db, state) = empty_state();
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1"])
                .with_tickets("acme/b", &["1"]),
        );
        let state = state.with_ticket_fetch(fetch.clone());
        let conn = Connection::open(&state.db_path).unwrap();
        two_repos(&conn);
        let mut events = state.events.subscribe();
        // The round never takes the shared connection behind the API.
        let _shared = state.db.lock().await;

        let round_state = state.clone();
        let timer = tokio::spawn(run_loop(
            STARTUP_DELAY,
            Duration::from_secs(15 * 60),
            move |log| round(round_state.clone(), log),
        ));

        tokio::time::sleep(STARTUP_DELAY / 2).await;
        assert_eq!(fetch.fetches(), 0, "not due yet");

        // One event for each repo that changed. The test state's bus holds one event, so the
        // first may be passed over.
        let mut seen = 0;
        while seen < 2 {
            let received = tokio::time::timeout(Duration::from_secs(60), events.recv())
                .await
                .expect("the due round emits an event");
            match received {
                Ok(event) => {
                    assert_eq!(event.event_name(), "milestones_changed");
                    seen += 1;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    seen += usize::try_from(n).unwrap();
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(fetch.fetches(), 2);
        assert_eq!(ticket_count(&conn, "ra"), 1);
        assert_eq!(ticket_count(&conn, "rb"), 1);
        timer.abort();
    }

    #[tokio::test]
    async fn a_background_round_asks_for_no_milestone_sync() {
        use conductor_core::milestones::{repos_to_sync, SyncReason};

        let (_db, state) = empty_state();
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1"])
                .with_tickets("acme/b", &["1"]),
        );
        let state = state.with_ticket_fetch(fetch.clone());
        let conn = Connection::open(&state.db_path).unwrap();
        two_repos(&conn);

        round(state.clone(), SyncErrorLog::default()).await;

        assert_eq!(fetch.fetches(), 2, "both GitHub repos were synced");
        // It runs every few minutes, so asking would undo the milestones' 5-minute limit.
        let requested = repos_to_sync(&conn, SyncReason::Requested, chrono::Utc::now()).unwrap();
        assert_eq!(requested, Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_syncs_of_one_repo_at_once_fetch_once_and_both_get_the_result() {
        let (_db, state) = empty_state();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, release_rx) = (Mutex::new(started_tx), Mutex::new(release_rx));
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1", "2"])
                .during_fetch(move |_| {
                    started_tx.lock().unwrap().send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }),
        );
        let state = state.with_ticket_fetch(fetch.clone());
        two_repos(&Connection::open(&state.db_path).unwrap());
        let repo_a = repo(&state, "repo-a");

        let (s1, r1) = (state.clone(), repo_a.clone());
        let first = tokio::spawn(async move { s1.ticket_syncs.sync(&s1, r1).await });
        crate::timings::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        let (s2, r2) = (state.clone(), repo_a.clone());
        let second = tokio::spawn(async move { s2.ticket_syncs.sync(&s2, r2).await });
        // The fetch is held open until the second has joined.
        while state.ticket_syncs.waiting("ra") < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release_tx.send(()).unwrap();

        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert_eq!(fetch.fetches(), 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.summary().synced, 2);
        assert_eq!(first.summary().added, 2);
        assert_eq!(
            state.ticket_syncs.waiting("ra"),
            0,
            "the repo is free again"
        );
    }

    #[tokio::test]
    async fn a_sync_that_panics_frees_the_repo() {
        let (_db, state) = empty_state();
        let panicked = Arc::new(AtomicBool::new(false));
        let once = panicked.clone();
        let fetch = Arc::new(
            StubTicketFetch::default()
                .with_tickets("acme/a", &["1"])
                .during_fetch(move |_| {
                    if !once.swap(true, Ordering::SeqCst) {
                        panic!("the first fetch panics");
                    }
                }),
        );
        let state = state.with_ticket_fetch(fetch.clone());
        two_repos(&Connection::open(&state.db_path).unwrap());
        let repo_a = repo(&state, "repo-a");

        let failed = state.ticket_syncs.sync(&state, repo_a.clone()).await;
        let error = failed.summary().error.unwrap();
        assert!(error.contains("ended without a result"), "{error}");
        assert!(panicked.load(Ordering::SeqCst));

        let again = state.ticket_syncs.sync(&state, repo_a).await;
        assert_eq!(again.summary().error, None);
        assert_eq!(again.summary().added, 1);
        assert_eq!(fetch.fetches(), 2);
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
