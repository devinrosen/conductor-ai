//! Conductor's database, for all of conductor: [`crate::db_base`] with the two functions of the
//! queue and the workflows that its migrations need.
//!
//! What opens or migrates a database is defined here and passes them; everything else is
//! `db_base`'s own.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

pub use crate::db_base::*;

use crate::db_base;
use crate::db_base::migrations::MigrationSteps;
use crate::error::Result;

/// The queue's and the workflows' part in the migrations.
const MIGRATION_STEPS: MigrationSteps = MigrationSteps {
    prepare_queue: crate::queue::store::prepare,
    backfill_run_figures: crate::workflow::run_figures::backfill,
};

/// Open (or create) the SQLite database with WAL mode enabled and a 5 s busy
/// timeout. Migrations run at `synchronous = FULL` and the connection is at `NORMAL` afterward.
///
/// A debug build refuses, before migrating anything, the default database of the user's home
/// when a schema in it is older than the build's, unless `CONDUCTOR_ALLOW_DEV_MIGRATION=1` is set
/// (#4601, [`dev_guard`]).
pub fn open_database(path: &Path) -> Result<Connection> {
    db_base::open_database(path, MIGRATION_STEPS)
}

/// Open (or create) the SQLite database in compatibility mode.
///
/// Same as [`open_database`] but uses [`migrations::run_compat`], which treats
/// a DB schema version ahead of this binary as a warning rather than a fatal
/// error.  Use this in headless subprocesses and drain threads that must keep
/// running after an `implement` agent step has applied a newer migration.
///
/// A debug build refuses the default database of the user's home with an older schema, as
/// [`open_database`] does.
pub fn open_database_compat(path: &Path) -> Result<Connection> {
    db_base::open_database_compat(path, MIGRATION_STEPS)
}

/// Like [`open_database_compat`] but with a caller-chosen busy timeout.
///
/// Used by `conductor session hook`, which must never stall the developer's
/// Claude Code session: it waits a fraction of a second for a lock, then gives up.
///
/// Also disables the checkpoint SQLite runs when the last connection closes
/// (`SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`). A hook that is the only open connection
/// would otherwise checkpoint the whole WAL under an exclusive lock on close, making
/// a concurrent hook get busy and spool. The WAL is still checkpointed by the
/// auto-checkpoint after a later commit in any process, so it stays bounded.
///
/// A debug build refuses the default database of the user's home with an older schema, as
/// [`open_database`] does.
pub fn open_database_compat_with_busy_timeout(
    path: &Path,
    busy_timeout: Duration,
) -> Result<Connection> {
    db_base::open_database_compat_with_busy_timeout(path, busy_timeout, MIGRATION_STEPS)
}

/// [`open_database`] with the given settings of the debug build's guard.
#[cfg(test)]
pub(crate) fn open_database_with(
    path: &Path,
    guard: &dev_guard::GuardSettings,
) -> Result<Connection> {
    db_base::open_database_with(path, guard, MIGRATION_STEPS)
}

/// [`open_database_compat`] with the given settings, those of the debug build's guard included.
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

/// [`crate::db_base::migrations`], run with the two functions.
pub mod migrations {
    use rusqlite::Connection;

    pub use crate::db_base::migrations::*;

    use super::MIGRATION_STEPS;
    use crate::db_base::migrations as base;
    use crate::error::Result;

    /// Run all schema migrations: [`crate::db_base::migrations::run`].
    pub fn run(conn: &Connection) -> Result<()> {
        base::run(conn, MIGRATION_STEPS)
    }

    /// Run all schema migrations in compatibility mode:
    /// [`crate::db_base::migrations::run_compat`].
    pub fn run_compat(conn: &Connection) -> Result<()> {
        base::run_compat(conn, MIGRATION_STEPS)
    }

    /// Conductor's own migrations with the given runkon-flow step and later migrations.
    #[cfg(test)]
    pub(crate) fn run_own_with(
        conn: &Connection,
        flow: &FlowStep,
        later: &[LaterMigration],
    ) -> Result<()> {
        base::run_own_with(conn, flow, later, MIGRATION_STEPS)
    }

    /// The migrations up to 106.
    #[cfg(test)]
    pub(crate) fn run_to_106(conn: &Connection) -> Result<()> {
        base::run_to_106(conn, MIGRATION_STEPS)
    }
}

/// [`crate::db_base::query_plan`], on a database migrated with the two functions.
#[cfg(feature = "test-helpers")]
pub mod query_plan {
    use std::path::Path;

    use runkon_sql_check::CheckConfig;

    pub use crate::db_base::query_plan::*;

    /// The check's configuration for the workspace at `root`.
    pub fn config(root: &Path) -> CheckConfig {
        crate::db_base::query_plan::config(root, super::MIGRATION_STEPS)
    }
}
