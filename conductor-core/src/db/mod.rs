mod dev_guard;
pub mod file_look;
pub mod migrations;
#[cfg(feature = "test-helpers")]
pub mod query_plan;
pub(crate) mod record;
pub mod seed;
pub mod statements;
pub(crate) mod trace;
#[cfg(test)]
mod workflow_table_rules;

pub use file_look::{DatabaseFile, Gone, GoneWhy, Look, Watcher, DATABASE_GONE_EXIT_CODE};
pub use statements::{current_statement_sink, with_statement_sink};
#[cfg(any(test, feature = "test-helpers"))]
pub use statements::{statement_report, with_statement_log};

use rusqlite::config::DbConfig;
use rusqlite::types::ToSql;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{ConductorError, Result};
use dev_guard::{DevGuard, GuardSettings};

/// How long a connection waits for a conflicting lock before returning `SQLITE_BUSY`.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Apply connection pragmas. The busy timeout is set first so that every later
/// statement that takes a lock (notably `journal_mode=wal`) waits instead of
/// failing immediately.
fn configure_connection(conn: &Connection, busy_timeout: Duration) -> Result<()> {
    conn.busy_timeout(busy_timeout)?;
    conn.pragma_update(None, "journal_mode", "wal")?;
    conn.pragma_update(None, "foreign_keys", "on")?;
    Ok(())
}

/// How long a commit waits for the disk (`PRAGMA synchronous`). It is per connection and can't
/// change inside a transaction, so the openers set it between statements.
#[derive(Clone, Copy)]
enum Synchronous {
    /// Every commit waits until the WAL is on the disk. Migrations run so, so that a power cut
    /// can't lose a schema change that a later commit relies on.
    Full,
    /// With WAL, a commit doesn't wait for the disk: SQLite syncs at checkpoints. A crash of
    /// conductor loses nothing; a power cut or an operating system crash can lose the last commits,
    /// and the database stays consistent (`docs/architecture.md`, "Database").
    Normal,
}

fn set_synchronous(conn: &Connection, level: Synchronous) -> Result<()> {
    let value = match level {
        Synchronous::Full => "FULL",
        Synchronous::Normal => "NORMAL",
    };
    conn.pragma_update(None, "synchronous", value)?;
    Ok(())
}

/// A read-write connection to `path` for one of runkon's stores, passed to its `open_checked`:
/// what runkon's own `open` sets (WAL, foreign keys, the 5 s busy timeout), and
/// `synchronous = NORMAL`, which `open` leaves at `FULL`. It runs no migration, as runkon's `open`
/// doesn't: the caller's [`open_database`] has migrated the file. And it records no query plans,
/// so the query-plan check sees the same SQL as with `open`. It creates a missing file, as
/// [`open_database`] does.
pub(crate) fn open_store_connection(path: &Path) -> Result<Arc<Mutex<Connection>>> {
    Ok(Arc::new(Mutex::new(open_writer(path)?)))
}

/// [`open_store_connection`] for a caller that uses the connection alone.
pub(crate) fn open_writer(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    trace::install(&mut conn);
    configure_connection(&conn, BUSY_TIMEOUT)?;
    set_synchronous(&conn, Synchronous::Normal)?;
    Ok(conn)
}

/// Assert that `conn` is in WAL mode and commits at `synchronous = NORMAL` (1).
#[cfg(test)]
pub(crate) fn assert_wal_and_normal(conn: &Connection) {
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let level: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    assert_eq!(level, 1, "synchronous should be NORMAL (1)");
}

/// A transaction that takes the write lock when it starts, so that what it reads can't change
/// before it writes. Claims rely on this: of two claimers, one wins.
pub(crate) fn immediate(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Path of the file `conn` is open on, or `None` for an in-memory connection.
///
/// Background threads that open their own connection must use this rather than
/// [`crate::config::db_path`], so a caller working on a temp database (as tests
/// do) never sends the thread to the real `~/.conductor` database.
pub fn connection_db_path(conn: &Connection) -> Option<std::path::PathBuf> {
    conn.path()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
}

/// Open `path` for append with owner-only permissions, refusing symlinks. For the trace log.
pub(crate) fn open_owner_only(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Install the SQL profile hooks (the statement count, the slow-statement trace and the query plan
/// recorder) on a connection that needs no migrations, such as a test connection from a template.
/// rusqlite has one profile slot per connection, so the recorder, installed last, chains to the
/// statement count's callback, which chains to the trace's; it does nothing in a build without `test-helpers`. The open paths below install the
/// trace right after opening, so that it sees the migrations, and only the recorder after them, so
/// that their SQL isn't recorded. Only the test helpers open such connections.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) fn install_profilers(conn: &mut Connection) {
    trace::install(conn);
    record::install(conn);
}

/// Open (or create) the SQLite database with WAL mode enabled and a 5 s busy
/// timeout. Migrations run at `synchronous = FULL` and the connection is at `NORMAL` afterward.
///
/// A debug build refuses, before migrating anything, the default database of the user's home
/// when a schema in it is older than the build's, unless `CONDUCTOR_ALLOW_DEV_MIGRATION=1` is set
/// (#4601, [`dev_guard`]).
pub fn open_database(path: &Path) -> Result<Connection> {
    open_database_with(path, &GuardSettings::from_env())
}

/// [`open_database`] with the given settings of the debug build's guard.
fn open_database_with(path: &Path, guard: &GuardSettings) -> Result<Connection> {
    file_look::open_guard(path)?;
    let guard = DevGuard::for_path(path, guard);
    let mut conn = Connection::open(path)?;
    trace::install(&mut conn);
    configure_connection(&conn, BUSY_TIMEOUT)?;
    guard.check(&conn)?;
    // synchronous=FULL: the migrations, runkon's store migrations in `migrations::run` included,
    // commit at FULL so that a power cut can't lose a schema change.
    set_synchronous(&conn, Synchronous::Full)?;
    migrations::run(&conn)?;
    set_synchronous(&conn, Synchronous::Normal)?;
    record::install(&mut conn);
    Ok(conn)
}

/// Open an existing database read-only, without migrating it.
///
/// Used by static `workflow validate` (#3470), which must never create, migrate
/// or write the database. Returns `Ok(None)` when `path` doesn't exist and
/// `Err(ConductorError::Schema)` when the schema, or that of a runkon store in
/// the same file, is newer than this binary supports. An older schema is allowed and left as it is.
pub fn open_database_read_only(path: &Path) -> Result<Option<Connection>> {
    if !path.exists() {
        return Ok(None);
    }
    let (conn, _) = open_read_only(path, BUSY_TIMEOUT)?;
    Ok(Some(conn))
}

/// Open an existing database read-only, and only when its schema, and those of runkon's stores in
/// it, are exactly the ones this binary knows.
///
/// Used by `conductor statusline`, which prints nothing rather than wait or guess: a missing
/// file, an older or newer schema and a lock held longer than `busy_timeout` are all errors.
/// The file is never created or migrated.
pub fn open_current_database_read_only(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    let (conn, version) = open_read_only(path, busy_timeout)?;
    if version != i64::from(migrations::LATEST_SCHEMA_VERSION) {
        return Err(ConductorError::Schema(format!(
            "Database schema version ({version}) is older than this binary needs ({})",
            migrations::LATEST_SCHEMA_VERSION
        )));
    }
    if !migrations::runkon_schemas_are_current(&conn)? {
        return Err(ConductorError::Schema(
            "runkon's tables (queue, pool, workflow) aren't at the version this binary needs yet"
                .to_string(),
        ));
    }
    Ok(conn)
}

/// A read-only connection to the existing file `path`, and its schema version, which is never
/// newer than this binary supports.
fn open_read_only(path: &Path, busy_timeout: Duration) -> Result<(Connection, i64)> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    trace::install(&mut conn);
    conn.busy_timeout(busy_timeout)?;
    // It never writes, so `synchronous` doesn't matter and is left alone.
    conn.pragma_update(None, "query_only", "1")?;
    let version = migrations::read_schema_version(&conn)?;
    migrations::check_not_newer(version)?;
    migrations::check_runkon_not_newer(&conn)?;
    record::install(&mut conn);
    Ok((conn, version))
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
    open_compat(path, BUSY_TIMEOUT, false)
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
    open_compat(path, busy_timeout, true)
}

/// Shared compat opener. `skip_close_checkpoint` is set only for the hook path,
/// so headless subprocesses and drain threads keep SQLite's default close behavior.
fn open_compat(
    path: &Path,
    busy_timeout: Duration,
    skip_close_checkpoint: bool,
) -> Result<Connection> {
    open_compat_with(
        path,
        busy_timeout,
        skip_close_checkpoint,
        &GuardSettings::from_env(),
    )
}

/// [`open_compat`] with the given settings of the debug build's guard. The guard is checked
/// before [`migrations::run_compat`], which would create `_conductor_meta`.
fn open_compat_with(
    path: &Path,
    busy_timeout: Duration,
    skip_close_checkpoint: bool,
    guard: &GuardSettings,
) -> Result<Connection> {
    file_look::open_guard(path)?;
    let guard = DevGuard::for_path(path, guard);
    let mut conn = Connection::open(path)?;
    trace::install(&mut conn);
    if skip_close_checkpoint {
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    }
    configure_connection(&conn, busy_timeout)?;
    guard.check(&conn)?;
    // synchronous=FULL for the migrations, as in `open_database`.
    set_synchronous(&conn, Synchronous::Full)?;
    migrations::run_compat(&conn)?;
    set_synchronous(&conn, Synchronous::Normal)?;
    record::install(&mut conn);
    Ok(conn)
}

/// Prepend `prefix` to every column token in a comma-separated column list.
///
/// Splits `cols` on `','`, trims whitespace from each token, prepends `prefix`,
/// and joins the results with `", "`. Used to derive table-aliased column lists
/// (e.g. `"s.id, s.name"`) from bare column constants without duplication.
pub(crate) fn prefix_columns(cols: &str, prefix: &str) -> String {
    cols.split(',')
        .map(|col| format!("{}{}", prefix, col.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build a comma-separated list of anonymous SQLite positional placeholders:
/// `?, ?, …`.  Returns an empty string when `n == 0`.
pub(crate) fn sql_placeholders(n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut s = String::with_capacity(n.saturating_mul(3));
    for i in 0..n {
        if i > 0 {
            s.push_str(", ");
        }
        s.push('?');
    }
    s
}

/// Build a parameterised IN-clause query and execute a closure with the
/// prepared params slice.
///
/// `prefix` is everything before the `IN (...)` — e.g.
/// `"SELECT id FROM tickets WHERE repo_id = ? AND source_id IN"`.
/// `leading_params` are bound first; `items` are bound after as anonymous `?`.
///
/// The closure receives `(&str, &[&dyn ToSql])` — the SQL string and a
/// ready-to-use params slice — so callers never need to manually convert
/// boxed params.
pub(crate) fn with_in_clause<T>(
    prefix: &str,
    leading_params: &[&dyn ToSql],
    items: &[String],
    f: impl FnOnce(&str, &[&dyn ToSql]) -> T,
) -> T {
    debug_assert!(
        !items.is_empty(),
        "with_in_clause called with empty items — produces invalid SQL `IN ()`"
    );
    let placeholders = sql_placeholders(items.len());
    let sql = format!("{prefix} ({placeholders})");
    let mut params: Vec<&dyn ToSql> = leading_params.to_vec();
    for item in items {
        params.push(item);
    }
    f(&sql, &params)
}

/// Return the set of `parent_run_id` values for all non-terminal workflow runs.
///
/// A free DB helper — intentionally not on `WorkflowManager` — so that the
/// agent orphan reaper can call it without creating a mutual module dependency
/// between the `agent` and `workflow` modules.
pub(crate) fn active_workflow_parent_run_ids(conn: &Connection) -> Result<HashSet<String>> {
    let ids: Vec<String> = query_collect(
        conn,
        "SELECT parent_run_id FROM workflow_runs \
         WHERE status IN ('pending', 'running', 'waiting')",
        [],
        |row| row.get("parent_run_id"),
    )?;
    Ok(ids.into_iter().collect())
}

/// Run `f` inside the savepoint `name`: released when `f` succeeds, rolled back when it fails.
/// A savepoint works both inside a caller's transaction and outside one.
pub(crate) fn with_savepoint<T>(
    conn: &Connection,
    name: &'static str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    conn.execute_batch(&format!("SAVEPOINT {name}"))?;
    let result = f();
    match result {
        Ok(v) => {
            conn.execute_batch(&format!("RELEASE {name}"))?;
            Ok(v)
        }
        Err(e) => {
            if let Err(rb_err) = conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT {name}")) {
                tracing::warn!("savepoint '{name}' rollback failed: {rb_err}");
            }
            if let Err(rel_err) = conn.execute_batch(&format!("RELEASE {name}")) {
                tracing::warn!("savepoint '{name}' release-after-rollback failed: {rel_err}");
            }
            Err(e)
        }
    }
}

/// Raise runkon's wake counter, so a queue runner waiting for its next poll polls now (#4130).
///
/// Call it inside the write's transaction or savepoint, and only when the write changed a row: a
/// runner that sees the new count then sees the change too, and a write that changed nothing
/// wakes no one. Where the write commits in a transaction of its own (a runkon store's), call it
/// right after: a raise after the change can only cause one more poll, never a missed one.
pub(crate) fn raise_wake(conn: &Connection) -> Result<()> {
    runkon_pool::raise_wake(conn)?;
    Ok(())
}

/// Prepare a query, map each row, and collect results into a `Vec`.
pub fn query_collect<T, P, F>(conn: &Connection, sql: &str, params: P, f: F) -> Result<Vec<T>>
where
    P: rusqlite::Params,
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params, f)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// `ids` once each, in their first order: what a batch lookup takes, so an ID read twice is asked
/// for once.
pub(crate) fn unique_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// `ids` as the JSON array a query reads with `json_each(:ids)`: the one way a batch lookup
/// passes a list of IDs, with one error for a list that can't be written.
pub(crate) fn json_ids(ids: &[&str]) -> Result<String> {
    serde_json::to_string(ids)
        .map_err(|e| crate::error::ConductorError::InvalidInput(e.to_string()))
}

/// [`query_collect`] of a query that reads `ids` with `json_each(:ids)` (its one parameter).
/// No IDs give no rows, without a statement.
pub(crate) fn query_by_ids<T, F>(conn: &Connection, sql: &str, ids: &[&str], f: F) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    query_collect(
        conn,
        sql,
        rusqlite::named_params! { ":ids": json_ids(ids)? },
        f,
    )
}

/// Group `(key, value)` rows by key, each key's values in the order the rows came in.
pub(crate) fn group_by_key<K, V>(
    rows: impl IntoIterator<Item = (K, V)>,
) -> std::collections::HashMap<K, Vec<V>>
where
    K: std::hash::Hash + Eq,
{
    let mut grouped: std::collections::HashMap<K, Vec<V>> = std::collections::HashMap::new();
    for (key, value) in rows {
        grouped.entry(key).or_default().push(value);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_conn, TestDb};

    #[test]
    fn unique_ids_keeps_the_first_order() {
        assert_eq!(
            unique_ids(["b", "a", "b", "c", "a"]),
            vec!["b", "a", "c"],
            "each once, in the order first seen"
        );
        assert!(unique_ids(std::iter::empty()).is_empty());
    }

    #[test]
    fn json_ids_is_the_json_array_json_each_reads() {
        assert_eq!(json_ids(&["a", "b\"c"]).unwrap(), r#"["a","b\"c"]"#);
        assert_eq!(json_ids(&[]).unwrap(), "[]");
    }

    #[test]
    fn query_by_ids_reads_the_rows_of_the_ids_and_nothing_for_none() {
        let conn = create_test_conn();
        let sql = "SELECT value FROM json_each(:ids) ORDER BY value";
        let read = |ids: &[&str]| query_by_ids(&conn, sql, ids, |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(read(&["b", "a"]), vec!["a", "b"]);
        assert!(read(&[]).is_empty());
    }

    /// Hold an exclusive lock on a non-WAL database for ~300 ms from another
    /// connection, and check that `open` waits for it rather than failing.
    fn assert_open_waits_for_lock(open: fn(&Path) -> Result<Connection>) {
        let tmp = TestDb::new();
        let holder = Connection::open(tmp.path()).unwrap();
        holder
            .execute_batch("BEGIN EXCLUSIVE; CREATE TABLE lock_probe (id INTEGER);")
            .unwrap();

        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            holder.execute_batch("COMMIT").unwrap();
        });

        let start = std::time::Instant::now();
        let conn = open(tmp.path()).expect("open should wait for the lock, not fail");
        let elapsed = start.elapsed();
        handle.join().unwrap();

        assert!(
            elapsed >= Duration::from_millis(200),
            "open returned after {elapsed:?}; expected it to wait for the lock"
        );
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    #[test]
    fn migration_check_takes_no_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        drop(open_database(&path).unwrap());

        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch(
                "BEGIN IMMEDIATE; UPDATE _conductor_meta SET value = value WHERE key = 'schema_version';",
            )
            .unwrap();

        // A zero timeout fails at once with SQLITE_BUSY if anything wants the write lock.
        let conn = open_database_compat_with_busy_timeout(&path, Duration::ZERO)
            .expect("migration check must not need the write lock");
        drop(conn);
        holder.execute_batch("COMMIT").unwrap();
    }

    /// Migrate a fresh DB, write through a connection from `open`, close it, and
    /// return the `-wal` file length left behind.
    fn wal_len_after_compat_write(
        open: impl FnOnce(&std::path::Path) -> Result<rusqlite::Connection>,
    ) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        // Create and migrate, then make sure the next open is the only connection.
        drop(open_database(&path).unwrap());

        let conn = open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ckpt_probe (id INTEGER); INSERT INTO ckpt_probe VALUES (1);",
        )
        .unwrap();
        drop(conn);

        let mut wal = path.into_os_string();
        wal.push("-wal");
        std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0)
    }

    #[test]
    fn hook_connection_skips_checkpoint_on_close() {
        let len = wal_len_after_compat_write(|p| {
            open_database_compat_with_busy_timeout(p, Duration::ZERO)
        });
        assert!(len > 0, "WAL should survive close of the hook connection");
    }

    #[test]
    fn plain_compat_connection_checkpoints_on_close() {
        let len = wal_len_after_compat_write(open_database_compat);
        assert_eq!(
            len, 0,
            "non-hook compat connection should checkpoint on close"
        );
    }

    #[test]
    fn open_database_waits_for_lock() {
        assert_open_waits_for_lock(open_database);
    }

    #[test]
    fn open_database_compat_waits_for_lock() {
        assert_open_waits_for_lock(open_database_compat);
    }

    #[test]
    fn open_database_success() {
        let tmp = TestDb::new();
        let conn = open_database(tmp.path()).expect("open_database should succeed");
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[test]
    fn open_database_compat_success() {
        let tmp = TestDb::new();
        let conn = open_database_compat(tmp.path()).expect("open_database_compat should succeed");
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    /// A named database opener, as a function from a path to a connection.
    type NamedOpener = (&'static str, fn(&Path) -> Result<Connection>);

    #[test]
    fn each_read_write_opener_gives_wal_at_normal() {
        let openers: [NamedOpener; 4] = [
            ("open_database", open_database),
            ("open_database_compat", open_database_compat),
            ("open_database_compat_with_busy_timeout", |p| {
                open_database_compat_with_busy_timeout(p, Duration::from_millis(100))
            }),
            ("open_writer", open_writer),
        ];
        for (name, open) in openers {
            let tmp = TestDb::new();
            let conn = open(tmp.path()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_wal_and_normal(&conn);
        }
        // A store connection too, on a database that has been migrated.
        let tmp = TestDb::new();
        drop(open_database(tmp.path()).unwrap());
        let shared = open_store_connection(tmp.path()).unwrap();
        let conn = shared.lock().unwrap();
        assert_wal_and_normal(&conn);
        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        let timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    /// Migrations, runkon's included, commit at FULL (2); the connection is at NORMAL afterward.
    #[test]
    fn migrations_run_at_full_and_the_connection_is_at_normal_afterward() {
        let openers: [NamedOpener; 3] = [
            ("open_database", open_database),
            ("open_database_compat", open_database_compat),
            ("open_database_compat_with_busy_timeout", |p| {
                open_database_compat_with_busy_timeout(p, BUSY_TIMEOUT)
            }),
        ];
        for (name, open) in openers {
            migrations::MIGRATION_SYNCHRONOUS.with(|levels| levels.borrow_mut().clear());
            let tmp = TestDb::new();
            let conn = open(tmp.path()).unwrap_or_else(|e| panic!("{name}: {e}"));
            let levels = migrations::MIGRATION_SYNCHRONOUS.with(|levels| levels.take());
            // Once at the start of conductor's migrations, once after runkon's.
            assert_eq!(levels, vec![2, 2], "{name}");
            assert_wal_and_normal(&conn);
        }
    }

    #[test]
    fn connection_db_path_none_for_in_memory() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(connection_db_path(&conn), None);
    }

    #[test]
    fn connection_db_path_some_for_file_backed() {
        let tmp = TestDb::new();
        let conn = Connection::open(tmp.path()).unwrap();
        let got = connection_db_path(&conn).expect("file-backed connection has a path");
        assert_eq!(
            got.canonicalize().unwrap(),
            tmp.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn open_database_error_on_bad_path() {
        let bad = std::path::Path::new("/tmp/conductor_no_such_dir_xyz/test.db");
        assert!(open_database(bad).is_err());
    }

    #[test]
    fn open_database_compat_error_on_bad_path() {
        let bad = std::path::Path::new("/tmp/conductor_no_such_dir_xyz/test.db");
        assert!(open_database_compat(bad).is_err());
    }
}

#[cfg(test)]
mod read_only_tests {
    use super::*;

    fn set_version(path: &Path, v: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "UPDATE _conductor_meta SET value = ?1 WHERE key = 'schema_version'",
            [v.to_string()],
        )
        .unwrap();
    }

    fn version_of(path: &Path) -> i64 {
        let conn = Connection::open(path).unwrap();
        migrations::read_schema_version(&conn).unwrap()
    }

    #[test]
    fn missing_file_is_none_and_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        assert!(open_database_read_only(&path).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn opens_and_rejects_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        crate::test_helpers::open_test_db_file(&path);
        let conn = open_database_read_only(&path).unwrap().unwrap();
        conn.query_row("SELECT COUNT(*) FROM repos", [], |r| r.get::<_, i64>(0))
            .unwrap();
        assert!(conn.execute("DELETE FROM _conductor_meta", []).is_err());
    }

    #[test]
    fn newer_schema_is_an_error_and_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        crate::test_helpers::open_test_db_file(&path);
        let newer = migrations::LATEST_SCHEMA_VERSION as i64 + 1;
        set_version(&path, newer);
        let err = open_database_read_only(&path).unwrap_err();
        assert!(matches!(err, ConductorError::Schema(_)));
        assert_eq!(version_of(&path), newer);
    }

    #[test]
    fn older_schema_opens_and_is_not_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        crate::test_helpers::open_test_db_file(&path);
        let older = migrations::LATEST_SCHEMA_VERSION as i64 - 1;
        set_version(&path, older);
        assert!(open_database_read_only(&path).unwrap().is_some());
        assert_eq!(version_of(&path), older);
    }

    #[test]
    fn the_current_schema_opens_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        crate::test_helpers::open_test_db_file(&path);
        let conn = open_current_database_read_only(&path, Duration::ZERO).unwrap();
        conn.query_row("SELECT COUNT(*) FROM repos", [], |r| r.get::<_, i64>(0))
            .unwrap();
        assert!(conn.execute("DELETE FROM _conductor_meta", []).is_err());
    }

    /// `conductor statusline` shows nothing rather than an empty queue.
    #[test]
    fn runkon_tables_that_arent_there_are_an_error_for_the_current_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = crate::test_helpers::open_test_db_file(&path);
        conn.execute_batch("DROP TABLE runkon_queue_schema_versions")
            .unwrap();
        let err = open_current_database_read_only(&path, Duration::ZERO).unwrap_err();
        assert!(matches!(err, ConductorError::Schema(_)), "{err}");
    }

    #[test]
    fn a_missing_file_is_an_error_for_the_current_schema_and_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        assert!(open_current_database_read_only(&path, Duration::ZERO).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn any_other_schema_is_an_error_for_the_current_schema_and_unchanged() {
        let latest = i64::from(migrations::LATEST_SCHEMA_VERSION);
        for version in [latest - 1, latest + 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("conductor.db");
            crate::test_helpers::open_test_db_file(&path);
            set_version(&path, version);
            let err = open_current_database_read_only(&path, Duration::ZERO).unwrap_err();
            assert!(matches!(err, ConductorError::Schema(_)), "{err}");
            assert_eq!(version_of(&path), version);
        }
    }
}

#[cfg(test)]
mod runkon_schema_tests {
    use runkon_pool::{SchemaStore as _, SqlitePoolStore};
    use runkon_queue::{SchemaStore as _, SqliteQueueStore};

    use super::*;

    /// Each runkon store's crate and version table.
    const STORES: [(&str, &str); 3] = [
        ("runkon-queue", "runkon_queue_schema_versions"),
        ("runkon-pool", "runkon_pool_schema_versions"),
        ("runkon-flow", "runkon_flow_schema_versions"),
    ];

    /// A database with both runkon stores' tables, at the versions this build knows.
    fn database(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("conductor.db");
        crate::test_helpers::open_test_db_file(&path);
        SqliteQueueStore::open(&path).unwrap().migrate().unwrap();
        SqlitePoolStore::open(&path, Vec::new())
            .unwrap()
            .migrate()
            .unwrap();
        path
    }

    /// Record in `table` the version after the latest it has, as a newer build would.
    fn make_newer(path: &Path, table: &str) {
        let n = Connection::open(path)
            .unwrap()
            .execute(
                &format!(
                    "INSERT INTO {table} (version, description, applied_at) \
                     SELECT MAX(version) + 1, 'newer', '2031-01-01T00:00:00.000000Z' FROM {table}"
                ),
                [],
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn the_current_runkon_schemas_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir);
        open_database(&path).unwrap();
        open_database_compat(&path).unwrap();
        open_database_read_only(&path).unwrap().unwrap();
        open_current_database_read_only(&path, Duration::ZERO).unwrap();
    }

    #[test]
    fn a_newer_runkon_schema_is_refused() {
        for (name, table) in STORES {
            let dir = tempfile::tempdir().unwrap();
            let path = database(&dir);
            make_newer(&path, table);
            for (how, opened) in [
                ("strict", open_database(&path).map(drop)),
                ("read-only", open_database_read_only(&path).map(drop)),
                (
                    "current read-only",
                    open_current_database_read_only(&path, Duration::ZERO).map(drop),
                ),
            ] {
                let err = opened.expect_err(&format!("{how} open with a newer {table}"));
                // The message a newer queue schema gets, naming the store.
                let start = format!("Database {name} schema version (");
                assert!(
                    matches!(&err, ConductorError::Schema(m)
                        if m.starts_with(&start) && m.contains("is newer than this binary")),
                    "{how}, {table}: {err}"
                );
            }
        }
    }

    #[test]
    fn a_newer_runkon_schema_still_opens_in_compat_mode() {
        for (_, table) in STORES {
            let dir = tempfile::tempdir().unwrap();
            let path = database(&dir);
            make_newer(&path, table);
            open_database_compat(&path).unwrap_or_else(|e| panic!("{table}: {e}"));
        }
    }

    #[test]
    fn group_by_key_keeps_each_keys_rows_in_order() {
        let grouped = group_by_key([("a", 1), ("b", 2), ("a", 3)]);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped["a"], vec![1, 3]);
        assert_eq!(grouped["b"], vec![2]);
    }
}
