use std::path::PathBuf;
use std::sync::Arc;

use conductor_core::agent::TimelineCache;
use conductor_core::config::Config;
use rusqlite::Connection;
use tokio::sync::{Mutex, RwLock};

use crate::events::EventBus;
use crate::milestone_sync::MilestoneSyncs;
use crate::ticket_sync::TicketSyncs;
use crate::timings::Timings;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub config: Arc<RwLock<Config>>,
    pub events: EventBus,
    /// Path to the SQLite database file. Used by `spawn_blocking` closures that
    /// need their own `rusqlite::Connection` (which is not `Send`).
    pub db_path: PathBuf,
    /// Lets a repeated `GET /api/agent/runs/{id}/timeline` read only the end of the log.
    pub timelines: Arc<TimelineCache>,
    /// The repos whose milestones are being synced: one sync per repo at a time.
    pub milestone_syncs: Arc<MilestoneSyncs>,
    /// The ticket syncs of the repos: one per repo at a time, which a caller asking meanwhile
    /// joins. The timer, `POST /api/tickets/sync` and `POST /api/queue` go through it.
    pub ticket_syncs: Arc<TicketSyncs>,
    /// What the requests since the server started cost, which `GET /api/debug/timings` reports.
    /// The same as the measuring layer's ([`crate::checks::with_checks`]).
    pub timings: Arc<Timings>,
}

impl AppState {
    /// Construct a production `AppState` with the given connection, config, and event bus capacity.
    pub fn new(conn: Connection, config: Config, db_path: PathBuf, event_capacity: usize) -> Self {
        Self {
            db: Arc::new(Mutex::new(conn)),
            config: Arc::new(RwLock::new(config)),
            events: EventBus::new(event_capacity),
            db_path,
            timelines: Default::default(),
            milestone_syncs: Default::default(),
            ticket_syncs: Default::default(),
            timings: Default::default(),
        }
    }

    /// This state, with `timings` in place of the default (which logs at 500 ms).
    pub fn with_timings(mut self, timings: Arc<Timings>) -> Self {
        self.timings = timings;
        self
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

/// Why [`on_database`] gave no value.
#[derive(Debug)]
pub enum DbWorkError {
    /// The database wouldn't open, or the work failed.
    Core(conductor_core::error::ConductorError),
    /// The blocking thread panicked or was cancelled.
    Join(tokio::task::JoinError),
}

impl std::fmt::Display for DbWorkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbWorkError::Core(e) => e.fmt(f),
            DbWorkError::Join(e) => e.fmt(f),
        }
    }
}

impl From<DbWorkError> for crate::error::ApiError {
    fn from(err: DbWorkError) -> Self {
        match err {
            DbWorkError::Core(e) => e.into(),
            DbWorkError::Join(e) => e.into(),
        }
    }
}

/// `work` on a connection of its own to the database at `db_path`, off the async threads. The one
/// way the server opens a connection for work that may take a while: the shared `AppState::db`
/// stays free, and the connection is closed when `work` returns.
pub async fn on_database<T: Send + 'static>(
    db_path: PathBuf,
    work: impl FnOnce(&Connection) -> conductor_core::error::Result<T> + Send + 'static,
) -> std::result::Result<T, DbWorkError> {
    crate::timings::spawn_blocking(move || {
        let conn = conductor_core::db::open_database(&db_path)?;
        work(&conn)
    })
    .await
    .map_err(DbWorkError::Join)?
    .map_err(DbWorkError::Core)
}
