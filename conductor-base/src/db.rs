//! A stand-in for `conductor_core::db`, for the tests and the test helpers of this crate: the
//! functions that migrate a database, with this crate's own version of the two
//! [`MigrationSteps`].
//!
//! `prepare_queue` does what conductor-core's does. `backfill_run_figures` does nothing, as it
//! only fills in rows; the test of that is in conductor-core. The test
//! `test_helpers::template_tests::template_matches_fresh_migration` there compares the schema that
//! these steps make with that of the real ones.

use std::path::Path;
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::time::Duration;

use rusqlite::Connection;

pub(crate) use crate::db_base::*;

use crate::db_base;
use crate::db_base::migrations::MigrationSteps;
use crate::error::Result;

const MIGRATION_STEPS: MigrationSteps = MigrationSteps {
    prepare_queue,
    backfill_run_figures: |_, _| Ok(()),
};

/// Bring runkon-queue's and runkon-pool's own tables in `conn`'s database up to date.
pub(crate) fn prepare_queue(conn: &Connection) -> Result<()> {
    use runkon_pool::SchemaStore as _;
    use runkon_queue::SchemaStore as _;

    if db_base::migrations::runkon_schemas_are_current(conn)? {
        return Ok(());
    }
    // SAFETY: `from_handle` doesn't take ownership, so dropping the new connection doesn't close
    // the handle. `conn` is borrowed for the whole call, the stores don't outlive it, and all of
    // it is on this thread.
    let shared = unsafe { Connection::from_handle(conn.handle()) }?;
    let shared = Arc::new(Mutex::new(shared));
    runkon_queue::SqliteQueueStore::open_checked(Arc::clone(&shared))?.migrate()?;
    runkon_pool::SqlitePoolStore::open_checked(shared, Vec::new())?.migrate()?;
    Ok(())
}

pub(crate) fn open_database(path: &Path) -> Result<Connection> {
    db_base::open_database(path, MIGRATION_STEPS)
}

#[cfg(test)]
pub(crate) fn open_database_compat(path: &Path) -> Result<Connection> {
    db_base::open_database_compat(path, MIGRATION_STEPS)
}

#[cfg(test)]
pub(crate) fn open_database_compat_with_busy_timeout(
    path: &Path,
    busy_timeout: Duration,
) -> Result<Connection> {
    db_base::open_database_compat_with_busy_timeout(path, busy_timeout, MIGRATION_STEPS)
}

#[cfg(test)]
pub(crate) fn open_database_with(
    path: &Path,
    guard: &dev_guard::GuardSettings,
) -> Result<Connection> {
    db_base::open_database_with(path, guard, MIGRATION_STEPS)
}

#[cfg(test)]
pub(crate) fn open_compat_with(
    path: &Path,
    busy_timeout: Duration,
    skip_close_checkpoint: bool,
    guard: &dev_guard::GuardSettings,
) -> Result<Connection> {
    db_base::open_compat_with(
        path,
        busy_timeout,
        skip_close_checkpoint,
        guard,
        MIGRATION_STEPS,
    )
}

/// [`crate::db_base::migrations`], run with this module's steps.
pub(crate) mod migrations {
    use rusqlite::Connection;

    pub(crate) use crate::db_base::migrations::*;

    use super::MIGRATION_STEPS;
    use crate::db_base::migrations as base;
    use crate::error::Result;

    pub(crate) fn run(conn: &Connection) -> Result<()> {
        base::run(conn, MIGRATION_STEPS)
    }

    #[cfg(test)]
    pub(crate) fn run_compat(conn: &Connection) -> Result<()> {
        base::run_compat(conn, MIGRATION_STEPS)
    }

    #[cfg(test)]
    pub(crate) fn run_own_with(
        conn: &Connection,
        flow: &FlowStep,
        later: &[LaterMigration],
    ) -> Result<()> {
        base::run_own_with(conn, flow, later, MIGRATION_STEPS)
    }

    #[cfg(test)]
    pub(crate) fn run_to_106(conn: &Connection) -> Result<()> {
        base::run_to_106(conn, MIGRATION_STEPS)
    }
}
