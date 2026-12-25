use std::path::PathBuf;
use std::sync::Arc;

use conductor_core::agent::TimelineCache;
use conductor_core::config::Config;
use rusqlite::Connection;
use tokio::sync::{Mutex, RwLock};

use crate::events::EventBus;
use crate::milestone_sync::MilestoneSyncs;
use crate::routes::sessions::OpenedSessions;
use crate::ticket_sync::TicketSyncs;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub config: Arc<RwLock<Config>>,
    pub events: EventBus,
    /// Path to the SQLite database file. Used by `spawn_blocking` closures that
    /// need their own `rusqlite::Connection` (which is not `Send`).
    pub db_path: PathBuf,
    /// Sessions `POST /api/repos/{id}/sessions` launched. A POST holds the lock for its whole
    /// open, so two can't race to launch; no other route takes it.
    pub opened_sessions: Arc<Mutex<OpenedSessions>>,
    /// Lets a repeated `GET /api/agent/runs/{id}/timeline` read only the end of the log.
    pub timelines: Arc<TimelineCache>,
    /// The repos whose milestones are being synced: one sync per repo at a time.
    pub milestone_syncs: Arc<MilestoneSyncs>,
    /// The ticket syncs of the repos: one per repo at a time, which a caller asking meanwhile
    /// joins. The timer, `POST /api/tickets/sync` and `POST /api/queue` go through it.
    pub ticket_syncs: Arc<TicketSyncs>,
}

impl AppState {
    /// Construct a production `AppState` with the given connection, config, and event bus capacity.
    pub fn new(conn: Connection, config: Config, db_path: PathBuf, event_capacity: usize) -> Self {
        Self {
            db: Arc::new(Mutex::new(conn)),
            config: Arc::new(RwLock::new(config)),
            events: EventBus::new(event_capacity),
            db_path,
            opened_sessions: Default::default(),
            timelines: Default::default(),
            milestone_syncs: Default::default(),
            ticket_syncs: Default::default(),
        }
    }

    /// This state, with ticket syncs that fetch with `fetch` instead of `gh`: for tests.
    pub fn with_ticket_fetch(
        mut self,
        fetch: Arc<dyn conductor_core::tickets::TicketFetch + Send + Sync>,
    ) -> Self {
        self.ticket_syncs = Arc::new(TicketSyncs::new(fetch));
        self
    }
}
