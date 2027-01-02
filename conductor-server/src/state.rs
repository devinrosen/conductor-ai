use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use conductor_core::agent::TimelineCache;
use conductor_core::config::Config;
use rusqlite::Connection;
use tokio::sync::{Mutex, RwLock};

use crate::events::EventBus;
use crate::milestone_sync::MilestoneSyncs;
use crate::repo_adds::{BeforeClone, RepoAdds};
use crate::ticket_sync::TicketSyncs;
use crate::timings::Timings;

/// How often a live event stream opened with a key checks that the key is still in use. A stream
/// ends at the first check after a revoke, so within this and one read of the keys.
pub const REVOKED_KEY_RECHECK: Duration = Duration::from_secs(30);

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
    /// How often `GET /api/events` checks the key a stream was opened with:
    /// [`REVOKED_KEY_RECHECK`], shorter in tests.
    pub key_recheck: Duration,
    /// The repos being added over the API, and the adds that failed (#4586).
    pub repo_adds: Arc<RepoAdds>,
    /// GitHub as `gh` sees it, for `GET /api/github/owners` and `/repos`; a fake in tests.
    pub github: Arc<dyn conductor_core::repo::GithubDirectory>,
    /// Called on the blocking thread before `DELETE /api/worktrees/{id}` deletes: lets a test
    /// hold a delete while it runs. `None` outside tests.
    pub before_worktree_delete: Option<BeforeWorktreeDelete>,
}

/// Called before a worktree delete over the API: lets a test hold one while it runs.
pub type BeforeWorktreeDelete = Arc<dyn Fn() + Send + Sync>;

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
            key_recheck: REVOKED_KEY_RECHECK,
            repo_adds: Default::default(),
            github: Arc::new(conductor_core::repo::LiveGithub),
            before_worktree_delete: None,
        }
    }

    /// This state, with `timings` in place of the default (which logs at 500 ms).
    pub fn with_timings(mut self, timings: Arc<Timings>) -> Self {
        self.timings = timings;
        self
    }

    /// This state, with live event streams that check their key every `every` instead of every
    /// [`REVOKED_KEY_RECHECK`]: for tests.
    pub fn with_key_recheck(mut self, every: Duration) -> Self {
        self.key_recheck = every;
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

    /// This state, with `github` in place of `gh`: for tests.
    pub fn with_github(mut self, github: Arc<dyn conductor_core::repo::GithubDirectory>) -> Self {
        self.github = github;
        self
    }

    /// This state, with adds over the API that call `hook` before they clone: for tests, which
    /// hold an add with it.
    pub fn with_before_clone(mut self, hook: BeforeClone) -> Self {
        self.repo_adds = Arc::new(RepoAdds::with_before_clone(hook));
        self
    }

    /// This state, with worktree deletes over the API that call `hook` before they delete: for
    /// tests, which hold a delete with it.
    pub fn with_before_worktree_delete(mut self, hook: BeforeWorktreeDelete) -> Self {
        self.before_worktree_delete = Some(hook);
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
