//! The sizes of the pools that repos name for their steps (#4094).
//!
//! The runner records the sizes in `[queue.pools]` when it starts. A repo can also name a pool
//! that has no size there: it gets one place, recorded the first time a run asks for it.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use runkon_pool::{
    Fenced, Holder, Place, PoolError, PoolKey, PoolSize, PoolSpec, PoolStatus, PoolStore,
    SqlitePoolStore,
};

use super::item::{is_reserved_pool, pool_size};
use crate::config::QueueConfig;

/// The pool store of a queue's runs: a pool nobody sized yet gets its size when a run first asks
/// for a place in it.
///
/// Not a `*` spec, which would also size the bare `merge` pool: that one has no size on purpose
/// ([`phases`](super::item::phases)).
pub(crate) struct RunPoolStore {
    inner: SqlitePoolStore,
    db: PathBuf,
    config: QueueConfig,
}

impl RunPoolStore {
    /// Opened with no sizes: the queue's runner recorded those it knows in the database.
    pub(crate) fn open(db: &Path, config: &QueueConfig) -> Result<Self, PoolError> {
        Ok(Self {
            inner: SqlitePoolStore::open(db, Vec::new())?,
            db: db.to_path_buf(),
            config: config.clone(),
        })
    }

    /// Ask the store for a place in `pool`, again with the pool's size recorded when nobody
    /// sized it yet.
    fn sized(
        &self,
        pool: &PoolKey,
        ask: impl Fn() -> Result<Option<Place>, PoolError>,
    ) -> Result<Option<Place>, PoolError> {
        match ask() {
            Err(PoolError::UnknownPool(_)) if !is_reserved_pool(pool) => {
                // The configured size, if any: a runner that starts meanwhile records the same.
                let spec = PoolSpec::new(pool.clone(), pool_size(&self.config, pool));
                record(&self.db, vec![spec])?;
                ask()
            }
            other => other,
        }
    }
}

/// Record `specs` as the sizes of their pools, which only opening a store does.
fn record(db: &Path, specs: Vec<PoolSpec>) -> Result<(), PoolError> {
    SqlitePoolStore::open(db, specs).map(drop)
}

/// Give each recorded pool that `[queue.pools]` doesn't list (any more) its one place back. The
/// store keeps a size until another is recorded. The queue's own pools and sizes that were set
/// live are left alone. `now` decides which of those still count.
pub(crate) fn reset_unlisted_pools(
    db: &Path,
    pools: &dyn PoolStore,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<(), PoolError> {
    let stale: Vec<PoolSpec> = pools
        .status(now)?
        .into_iter()
        .filter(|status| {
            !is_reserved_pool(&status.pool)
                && !config.pools.contains_key(status.pool.as_str())
                && status.default_capacity.is_some_and(|size| size != 1)
        })
        .map(|status| PoolSpec::new(status.pool, 1))
        .collect();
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
        self.sized(pool, || {
            self.inner.acquire(pool, holder, priority, lease, now)
        })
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
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        self.inner.join(pool, holder, priority, now)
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
        self.inner.cancel_wait(pool, holder)
    }

    fn set_priority(
        &self,
        pool: &PoolKey,
        holder: &Holder,
        priority: i64,
        now: DateTime<Utc>,
    ) -> Result<bool, PoolError> {
        self.inner.set_priority(pool, holder, priority, now)
    }

    fn grantable(&self, pool: &PoolKey, now: DateTime<Utc>) -> Result<Vec<Holder>, PoolError> {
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
    use super::super::item::{merge_pool, pool_specs};
    use super::*;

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
        reset_unlisted_pools(db, &store, config, Utc::now()).unwrap();
    }

    fn take(store: &dyn PoolStore, pool: &PoolKey, run: &str) -> Result<bool, PoolError> {
        let holder = Holder::run(run, "verify");
        store
            .acquire(pool, &holder, 0, Duration::minutes(5), Utc::now())
            .map(|place| place.is_some())
    }

    fn size(db: &Path, pool: &PoolKey) -> Option<u32> {
        let store = SqlitePoolStore::open(db, Vec::new()).unwrap();
        let status = store.status(Utc::now()).unwrap().into_iter();
        status
            .filter(|s| s.pool == *pool)
            .map(|s| s.capacity)
            .next()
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
            let place = store.reacquire(&agent, &holder, 0, Duration::minutes(5), Utc::now());
            place.unwrap().is_some()
        };
        assert!(take(&store, &agent, "r1").unwrap());
        assert!(next("implement"));
        store.set_capacity(&agent, 0, None, Utc::now()).unwrap();
        assert!(!next("check-plan"));
        store.reset_capacity(&agent, Utc::now()).unwrap();
        assert!(next("check-plan"));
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
        store.set_capacity(&board, 4, None, Utc::now()).unwrap();
        assert!(take(&store, &merge, "m1").unwrap());

        start(&db, &config(&[]));

        assert_eq!(size(&db, &simulator), Some(1));
        assert_eq!(size(&db, &board), Some(4), "a size set live stays");
        store.reset_capacity(&board, Utc::now()).unwrap();
        assert_eq!(size(&db, &board), Some(1));
        // The merge pools are still sized by their pattern.
        store
            .set_capacity(&PoolKey::new("merge:*"), 2, None, Utc::now())
            .unwrap();
        assert_eq!(size(&db, &merge), Some(2));
    }
}
