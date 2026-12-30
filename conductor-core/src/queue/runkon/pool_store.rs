//! The sizes of the pools that repos name for their steps (#4094).
//!
//! The runner records the sizes in `[queue.pools]` when it starts. A repo can also name a pool
//! that has no size there: it gets one place, recorded the first time a run asks for it.
//!
//! While the runner notes a disk space hold (#4449), the `compute` pool gives no new place: a
//! fresh `acquire` joins the line and gets none, and no waiter is grantable. A holder that has a
//! place keeps it (`acquire` and `reacquire` of a place it holds are unchanged): that is a run that
//! goes on between two of its steps.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use runkon_pool::{
    Fenced, Holder, Place, PoolError, PoolKey, PoolSize, PoolSpec, PoolStatus, PoolStore,
    SpecCapacity, SqlitePoolStore,
};
use rusqlite::Connection;

use super::item::{is_reserved_pool, pool_size, COMPUTE_POOL};
use crate::config::QueueConfig;
use crate::db;
use crate::error::ConductorError;
use crate::queue::assignments::own_spec;
use crate::queue::outside;
use crate::queue::runner::read_notes;

/// The pool store of the runs and of the queue's runner: a pool nobody sized yet gets its size
/// when a run first asks for a place in it.
///
/// Not a `*` spec, which would also size the bare `merge` pool: that one has no size on purpose
/// ([`phases`](super::item::phases)).
pub(crate) struct RunPoolStore {
    inner: SqlitePoolStore,
    db: PathBuf,
    config: QueueConfig,
    user: User,
    /// Whether the runner's notes held a disk space hold, and when that was read.
    disk_held: Mutex<Option<(Instant, bool)>>,
}

/// How long a [`RunPoolStore`] that isn't the runner's trusts its reading of the disk space hold.
const DISK_HOLD_READ_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Who uses a [`RunPoolStore`].
enum User {
    /// The engine of a run the queue started.
    QueueRun,
    /// The engine of a run started outside the queue. Nothing may be there to give it a place, so
    /// it sees to that when it has to wait.
    OutsideRun {
        bin_dir: Option<PathBuf>,
        asked: Mutex<Option<Instant>>,
    },
    /// The queue's runner, with a connection to look runs up.
    Runner(Mutex<Connection>),
}

#[cfg(test)]
thread_local! {
    /// Each [`PoolStore::set_priority`] a [`RunPoolStore`] was asked on this thread: the pool, the
    /// holder and the priority. The tests' runner polls on the test's own thread.
    pub(crate) static SET_PRIORITIES: std::cell::RefCell<Vec<(PoolKey, Holder, i64)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// How often a run that waits in its own process looks whether something serves it.
const SERVER_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

impl RunPoolStore {
    /// Opened with no sizes: the queue's runner recorded those it knows in the database.
    pub(crate) fn open(db: &Path, config: &QueueConfig) -> Result<Self, PoolError> {
        let inner = pool_store_on(db, Vec::new())?;
        Ok(Self {
            inner,
            db: db.to_path_buf(),
            config: config.clone(),
            user: User::QueueRun,
            disk_held: Mutex::new(None),
        })
    }

    /// For a run started outside the queue. `bin_dir` has the `conductor` that serves it.
    pub(crate) fn of_outside_run(mut self, bin_dir: Option<&Path>) -> Self {
        self.user = User::OutsideRun {
            bin_dir: bin_dir.map(Path::to_path_buf),
            asked: Mutex::new(None),
        };
        self
    }

    /// For the queue's runner, which looks runs up with `conn`.
    ///
    /// It treats two kinds of holder other than runkon would. A run that waits in its own process
    /// keeps its place in line: runkon's runner takes out everyone who isn't suspended. And a run
    /// started outside the queue goes back in line ahead of the queue's.
    pub(crate) fn of_runner(mut self, conn: Connection) -> Self {
        self.user = User::Runner(Mutex::new(conn));
        self
    }

    /// Pass `place` on. When an outside run got none, make sure something will give it one.
    fn served(&self, place: Option<Place>) -> Option<Place> {
        if let (None, User::OutsideRun { bin_dir, asked }) = (&place, &self.user) {
            let mut asked = asked.lock().unwrap_or_else(PoisonError::into_inner);
            if asked.is_none_or(|at| at.elapsed() >= SERVER_CHECK_EVERY) {
                *asked = Some(Instant::now());
                outside::ensure_server_of(&self.db, bin_dir.as_deref());
            }
        }
        place
    }

    /// What `look` finds with the runner's connection. A failed lookup is logged and gives
    /// `None`, as for any other user: runkon's own rule applies then.
    fn as_runner<T>(&self, look: impl FnOnce(&Connection) -> crate::error::Result<T>) -> Option<T> {
        let User::Runner(conn) = &self.user else {
            return None;
        };
        let conn = conn.lock().unwrap_or_else(PoisonError::into_inner);
        look(&conn)
            .inspect_err(|e| tracing::warn!("queue runner: looking up a waiting run: {e}"))
            .ok()
    }

    /// Whether `pool` gives no new place for a disk space hold (#4449): only `compute`, while the
    /// runner's notes hold one. The runner reads its notes at every ask, a run at most every
    /// [`DISK_HOLD_READ_EVERY`]. A failed read is logged and holds nothing.
    fn disk_holds(&self, pool: &PoolKey) -> bool {
        if pool.as_str() != COMPUTE_POOL {
            return false;
        }
        let read = |conn: &Connection| {
            read_notes(conn)
                .inspect_err(|e| tracing::warn!("queue: reading the disk space hold: {e}"))
                .is_ok_and(|notes| notes.disk_hold.is_some())
        };
        if let User::Runner(conn) = &self.user {
            return read(&conn.lock().unwrap_or_else(PoisonError::into_inner));
        }
        let mut cached = self
            .disk_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, held)) = *cached {
            if at.elapsed() < DISK_HOLD_READ_EVERY {
                return held;
            }
        }
        let held = match db::open_store_connection(&self.db) {
            Ok(conn) => read(&conn.lock().unwrap_or_else(PoisonError::into_inner)),
            Err(e) => {
                tracing::warn!("queue: reading the disk space hold: {e}");
                false
            }
        };
        *cached = Some((Instant::now(), held));
        held
    }

    /// Whether `holder` has a place in `pool`, whatever its step.
    fn has_place(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        Ok(self.inner.status(now)?.iter().any(|status| {
            &status.pool == pool
                && status
                    .places
                    .iter()
                    .any(|p| p.holder.kind() == holder.kind() && p.holder.id() == holder.id())
        }))
    }

    /// Ask the store about `pool`, again with the pool's size recorded when nobody sized it yet.
    fn sized<T>(
        &self,
        pool: &PoolKey,
        ask: impl Fn() -> Result<T, PoolError>,
    ) -> Result<T, PoolError> {
        match ask() {
            Err(error @ PoolError::UnknownPool(_)) => {
                // Its own size, if any: a runner that starts meanwhile records the same.
                let spec = match own_size(&self.db, &self.config, pool)? {
                    Some(spec) => spec,
                    None if is_reserved_pool(pool) => return Err(error),
                    None => PoolSpec::new(pool.clone(), pool_size(&self.config, pool)),
                };
                record(&self.db, vec![spec])?;
                ask()
            }
            other => other,
        }
    }
}

/// runkon's pool store on the database file `db`, on a connection of its own that conductor
/// configured ([`db::open_store_connection`], `synchronous = NORMAL`). Opening it records `specs`
/// as the sizes their pools have when none is set live, as runkon's `open` does.
pub(crate) fn pool_store_on(db: &Path, specs: Vec<PoolSpec>) -> Result<SqlitePoolStore, PoolError> {
    let conn = db::open_store_connection(db).map_err(|e| backend("opening the pools", e))?;
    SqlitePoolStore::open_checked(conn, specs)
}

/// A conductor error as runkon's pool store reports a failure of its backend.
fn backend(message: &str, e: ConductorError) -> PoolError {
    PoolError::Backend {
        message: message.into(),
        source: Some(Box::new(e)),
    }
}

/// The size `pool` has when none is set live ([`own_spec`]).
fn own_size(
    db: &Path,
    config: &QueueConfig,
    pool: &PoolKey,
) -> Result<Option<PoolSpec>, PoolError> {
    db::open_writer(db)
        .and_then(|conn| own_spec(&conn, config, pool))
        .map_err(|e| backend("reading the size of a pool", e))
}

/// Record `specs` as the sizes of their pools, which only opening a store does.
fn record(db: &Path, specs: Vec<PoolSpec>) -> Result<(), PoolError> {
    pool_store_on(db, specs).map(drop)
}

/// Give each recorded pool that `[queue.pools]` doesn't list (any more) its one place back, or the
/// size an assignment made it with (#4086). The store keeps a size until another is recorded. The
/// queue's own pools and sizes that were set live are left alone. `now` decides which of those
/// still count.
pub(crate) fn reset_unlisted_pools(
    db: &Path,
    pools: &dyn PoolStore,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<(), PoolError> {
    let mut stale = Vec::new();
    for status in pools.status(now)? {
        if is_reserved_pool(&status.pool) || config.pools.contains_key(status.pool.as_str()) {
            continue;
        }
        let own = match own_size(db, config, &status.pool)?.map(|spec| spec.size) {
            None => 1,
            Some(SpecCapacity::Limited { places }) => places,
            // As `PoolSpec::new(.., 0)` stored it before the size was one value.
            Some(SpecCapacity::Unlimited | SpecCapacity::External) => 0,
            // A kind this conductor doesn't know: runkon's own places for it.
            Some(size) => size.places().unwrap_or(0),
        };
        if status.size.default().is_some_and(|size| size != own) {
            stale.push(PoolSpec::new(status.pool, own));
        }
    }
    if stale.is_empty() {
        return Ok(());
    }
    record(db, stale)
}

impl PoolStore for RunPoolStore {
    fn acquire(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        priority: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Option<Place>, PoolError> {
        // The holder waits in line, as runkon expects of a `None`, until the hold ends.
        if self.disk_holds(pool) && !self.has_place(pool, holder, now)? {
            self.sized(pool, || {
                self.inner.join(
                    pool,
                    holder,
                    priority,
                    holder.is_process().then_some(lease),
                    now,
                )
            })?;
            return Ok(self.served(None));
        }
        self.sized(pool, || {
            self.inner.acquire(pool, holder, priority, lease, now)
        })
        .map(|place| self.served(place))
    }

    fn reacquire(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        priority: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Option<Place>, PoolError> {
        self.sized(pool, || {
            self.inner.reacquire(pool, holder, priority, lease, now)
        })
        .map(|place| self.served(place))
    }

    fn reinstate(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Place, PoolError> {
        self.inner.reinstate(pool, holder, lease, now)
    }

    fn renew(
        &self,
        place: &Place,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Fenced<Place>, PoolError> {
        self.inner.renew(place, lease, now)
    }

    fn release(&self, place: &Place) -> Result<Fenced<()>, PoolError> {
        self.inner.release(place)
    }

    fn join(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        priority: i64,
        lease: Option<Duration>,
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        let outside = self.as_runner(|conn| {
            Ok(outside::is_outside_holder(conn, holder)?
                .then(|| outside::priority_of(conn, holder)))
        });
        // A run outside the queue stands ahead of it, but the device suites of a base branch
        // (#4491) stand behind the steps already in line.
        let priority = match outside {
            Some(Some(outside)) => outside,
            _ => priority,
        };
        self.sized(pool, || self.inner.join(pool, holder, priority, lease, now))
    }

    fn renew_wait(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        self.sized(pool, || self.inner.renew_wait(pool, holder, lease, now))
    }

    fn transfer(
        &self,
        place: &Place,
        to: &Holder,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Fenced<Place>, PoolError> {
        self.inner.transfer(place, to, lease, now)
    }

    fn cancel_wait(&self, pool: &PoolKey, holder: &Holder) -> Result<bool, PoolError> {
        let waits =
            self.as_runner(|conn| outside::waits_in_process(conn, pool, holder, Utc::now()));
        if waits == Some(true) {
            return Ok(false);
        }
        self.inner.cancel_wait(pool, holder)
    }

    fn set_priority(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        priority: i64,
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        #[cfg(test)]
        SET_PRIORITIES.with(|asked| {
            asked
                .borrow_mut()
                .push((pool.clone(), holder.clone(), priority))
        });
        self.inner.set_priority(pool, holder, priority, now)
    }

    fn grantable(&self, pool: &PoolKey, now: DateTime<Utc>) -> Result<Vec<Holder>, PoolError> {
        // The waiters stay in line, and are granted at the first poll after the hold ends.
        if self.disk_holds(pool) {
            return Ok(Vec::new());
        }
        self.inner.grantable(pool, now)
    }

    fn reap_expired(&self, now: DateTime<Utc>) -> Result<Vec<Place>, PoolError> {
        self.inner.reap_expired(now)
    }

    fn status(&self, now: DateTime<Utc>) -> Result<Vec<PoolStatus>, PoolError> {
        self.inner.status(now)
    }

    fn sizes(&self, now: DateTime<Utc>) -> Result<Vec<PoolSize>, PoolError> {
        self.inner.sizes(now)
    }

    /// Forwarded, so a pool list through this store is the inner store's one reading, not the
    /// default `status` and then `sizes` in two transactions.
    fn status_and_sizes(
        &self,
        now: DateTime<Utc>,
    ) -> Result<(Vec<PoolStatus>, Vec<PoolSize>), PoolError> {
        self.inner.status_and_sizes(now)
    }

    fn set_capacity(
        &self,
        key: &PoolKey,
        capacity: u32,
        until: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<(), PoolError> {
        self.inner.set_capacity(key, capacity, until, now)
    }

    fn reset_capacity(&self, key: &PoolKey, now: DateTime<Utc>) -> Result<bool, PoolError> {
        self.inner.reset_capacity(key, now)
    }
}

#[cfg(test)]
mod tests {
    use super::super::item::{merge_pool, pool_specs, EXTERNAL_POOL};
    use super::*;
    use crate::test_helpers::t0;
    use runkon_pool::PoolCapacity;

    fn config(pools: &[(&str, u32)]) -> QueueConfig {
        QueueConfig {
            pools: pools.iter().map(|(k, n)| (k.to_string(), *n)).collect(),
            ..QueueConfig::default()
        }
    }

    /// A database file with the pool tables, as the runner leaves it.
    fn started(config: &QueueConfig) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pools.db");
        use runkon_pool::SchemaStore as _;
        let store = SqlitePoolStore::open(&db, Vec::new()).unwrap();
        store.migrate().unwrap();
        start(&db, config);
        (dir, db)
    }

    /// What a starting runner does.
    fn start(db: &Path, config: &QueueConfig) {
        let store = SqlitePoolStore::open(db, pool_specs(config)).unwrap();
        reset_unlisted_pools(db, &store, config, t0()).unwrap();
    }

    fn take(store: &dyn PoolStore, pool: &PoolKey, run: &str) -> Result<bool, PoolError> {
        let holder = Holder::run(run, "verify");
        store
            .acquire(pool, &holder, 0, Duration::minutes(5), t0())
            .map(|place| place.is_some())
    }

    /// The places `pool` has: `None` when it isn't in use or has no limit.
    fn size(db: &Path, pool: &PoolKey) -> Option<u32> {
        let store = SqlitePoolStore::open(db, Vec::new()).unwrap();
        let mut status = store.status(t0()).unwrap().into_iter();
        match status.find(|s| s.pool == *pool)?.size {
            PoolCapacity::Limited { places, .. } => Some(places),
            PoolCapacity::NotConfigured => Some(0),
            PoolCapacity::Unlimited | PoolCapacity::External => None,
            size => size.limit(),
        }
    }

    /// The connection a pool store opens on is in WAL mode at `synchronous = NORMAL`, and the
    /// store opened on one records its sizes.
    #[test]
    fn a_pool_store_on_a_conductor_connection_is_at_normal_and_records_sizes() {
        let (_dir, db) = started(&config(&[]));
        let conn = db::open_store_connection(&db).unwrap();
        crate::db::assert_wal_and_normal(&conn.lock().unwrap());
        let store = SqlitePoolStore::open_checked(conn, vec![PoolSpec::new("simulator", 3)]);
        drop(store.unwrap());
        assert_eq!(size(&db, &PoolKey::new("simulator")), Some(3));
        drop(pool_store_on(&db, Vec::new()).unwrap());
    }

    #[test]
    fn a_pool_nobody_sized_has_one_place() {
        let (_dir, db) = started(&config(&[]));
        let store = RunPoolStore::open(&db, &config(&[])).unwrap();
        let simulator = PoolKey::new("simulator");
        assert!(take(&store, &simulator, "r1").unwrap());
        assert!(!take(&store, &simulator, "r2").unwrap());
        assert_eq!(size(&db, &simulator), Some(1));
    }

    /// Also one that was added after the runner started.
    #[test]
    fn a_configured_size_wins_and_zero_counts_as_one() {
        let sized = config(&[("simulator", 2), ("board", 0)]);
        let simulator = PoolKey::new("simulator");
        for at_start in [&config(&[]), &sized] {
            let (_dir, db) = started(at_start);
            let store = RunPoolStore::open(&db, &sized).unwrap();
            assert!(take(&store, &simulator, "r1").unwrap());
            assert!(take(&store, &simulator, "r2").unwrap());
            assert!(!take(&store, &simulator, "r3").unwrap());
            assert!(take(&store, &PoolKey::new("board"), "r1").unwrap());
            assert!(!take(&store, &PoolKey::new("board"), "r2").unwrap());
        }
    }

    /// What runkon asks between two steps on one pool.
    #[test]
    fn a_run_keeps_its_place_between_steps_until_the_pool_shrinks() {
        let (_dir, db) = started(&config(&[]));
        let store = RunPoolStore::open(&db, &config(&[])).unwrap();
        let agent = PoolKey::new("agent");
        let next = |step: &str| {
            let holder = Holder::run("r1", step);
            let place = store.reacquire(&agent, &holder, 0, Duration::minutes(5), t0());
            place.unwrap().is_some()
        };
        assert!(take(&store, &agent, "r1").unwrap());
        assert!(next("implement"));
        store.set_capacity(&agent, 0, None, t0()).unwrap();
        assert!(!next("check-plan"));
        store.reset_capacity(&agent, t0()).unwrap();
        assert!(next("check-plan"));
    }

    /// `external` has no limit (#4274), also when a run asks before a runner recorded it.
    #[test]
    fn everyone_who_asks_for_the_external_pool_has_a_place() {
        let dir = tempfile::tempdir().unwrap();
        let unstarted = dir.path().join("conductor.db");
        drop(crate::test_helpers::open_test_db_file(&unstarted));
        let (_dir, started) = started(&config(&[]));
        let external = PoolKey::new(EXTERNAL_POOL);
        for db in [&unstarted, &started] {
            let store = RunPoolStore::open(db, &config(&[])).unwrap();
            for run in ["r1", "r2", "r3", "r4", "r5"] {
                assert!(take(&store, &external, run).unwrap(), "{run}");
            }
            let status = store.status(t0()).unwrap();
            let status = status.iter().find(|s| s.pool == external).unwrap();
            assert_eq!(status.size, PoolCapacity::External, "{status:?}");
            assert_eq!(status.places.len(), 5);
            // A runner that starts leaves it as it is.
            start(db, &config(&[]));
            assert!(take(&store, &external, "r6").unwrap());
        }
    }

    #[test]
    fn a_queues_own_pool_never_gets_a_size_here() {
        let (_dir, db) = started(&config(&[]));
        let store = RunPoolStore::open(&db, &config(&[])).unwrap();
        let bare = PoolKey::new("merge");
        assert!(matches!(
            take(&store, &bare, "r1"),
            Err(PoolError::UnknownPool(_))
        ));
        assert_eq!(size(&db, &bare), None);
    }

    #[test]
    fn a_size_that_left_the_config_goes_back_to_one_place() {
        let (_dir, db) = started(&config(&[("simulator", 3), ("board", 2)]));
        let (simulator, board) = (PoolKey::new("simulator"), PoolKey::new("board"));
        let merge = merge_pool("alpha", "main");
        let store = SqlitePoolStore::open(&db, Vec::new()).unwrap();
        store.set_capacity(&board, 4, None, t0()).unwrap();
        assert!(take(&store, &merge, "m1").unwrap());

        start(&db, &config(&[]));

        assert_eq!(size(&db, &simulator), Some(1));
        assert_eq!(size(&db, &board), Some(4), "a size set live stays");
        store.reset_capacity(&board, t0()).unwrap();
        assert_eq!(size(&db, &board), Some(1));
        // The merge pools are still sized by their pattern.
        store
            .set_capacity(&PoolKey::new("merge:*"), 2, None, t0())
            .unwrap();
        assert_eq!(size(&db, &merge), Some(2));
    }

    /// The config doesn't know a pool that `queue pool assign --capacity` made (#4086).
    #[test]
    fn a_pool_that_an_assignment_made_keeps_its_size_over_a_runner_start() {
        use crate::queue::assignments::{assign, AssignRequest, RunsChoice};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("conductor.db");
        let conn = crate::test_helpers::open_test_db_file(&db);
        let request = AssignRequest {
            workflow: "review-pr".into(),
            pool: "reviews".into(),
            repo: None,
            runs: Some(RunsChoice::Outside),
            capacity: Some(3),
            for_: None,
        };
        assign(&conn, &config(&[]), &request, t0()).unwrap();
        let reviews = PoolKey::new("reviews");
        start(&db, &config(&[]));
        assert_eq!(size(&db, &reviews), Some(3));
        // One that the config sizes has that size.
        start(&db, &config(&[("reviews", 2)]));
        assert_eq!(size(&db, &reviews), Some(2));
        start(&db, &config(&[]));
        assert_eq!(size(&db, &reviews), Some(3));
    }

    /// The statements of `log` that read the pool specs, and those that begin a transaction.
    fn specs_and_begins(log: &[String]) -> (usize, usize) {
        let specs = log.iter().filter(|s| s.contains("runkon_pool_specs"));
        let begins = log.iter().filter(|s| s.trim_start().starts_with("BEGIN"));
        (specs.count(), begins.count())
    }

    /// A pool with a place, a waiter and a live size.
    fn held_and_waited(store: &RunPoolStore) {
        let agent = PoolKey::new("agent");
        store
            .set_capacity(&agent, 1, Some(t0() + Duration::hours(1)), t0())
            .unwrap();
        assert!(take(store, &agent, "r1").unwrap());
        let waiter = Holder::run("r2", "verify");
        store.join(&agent, &waiter, 0, None, t0()).unwrap();
    }

    #[test]
    fn status_and_sizes_reads_the_specs_once_in_one_transaction() {
        let (_dir, db) = started(&config(&[]));
        let store = RunPoolStore::open(&db, &config(&[])).unwrap();
        held_and_waited(&store);
        // The one-time schema lookup isn't counted.
        store.status(t0()).unwrap();

        let (both, after) = db::with_statement_log(|| store.status_and_sizes(t0()).unwrap());
        let (apart, before) =
            db::with_statement_log(|| (store.status(t0()).unwrap(), store.sizes(t0()).unwrap()));

        assert_eq!(both, apart, "the same as status and sizes");
        assert!(!both.0.is_empty() && !both.1.is_empty(), "{both:?}");
        let report = db::statement_report(&after);
        assert_eq!(specs_and_begins(&after), (1, 1), "{report}");
        assert!(
            after.len() < before.len(),
            "{} statements, against {} for status and sizes: {report}",
            after.len(),
            before.len()
        );
    }

    #[test]
    fn a_pool_list_through_the_store_reads_the_specs_once() {
        let (_dir, db) = started(&config(&[]));
        let store = RunPoolStore::open(&db, &config(&[])).unwrap();
        held_and_waited(&store);
        store.status(t0()).unwrap();
        let ops = runkon_ops::PoolOps::new(std::sync::Arc::new(store));

        let (pools, log) = db::with_statement_log(|| ops.list(t0()).unwrap());

        assert!(!pools.is_empty());
        let report = db::statement_report(&log);
        assert_eq!(
            specs_and_begins(&log),
            (1, 1),
            "{} statements: {report}",
            log.len()
        );
    }
}
