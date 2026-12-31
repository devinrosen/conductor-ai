use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{ConductorError, Result};

/// The highest migration version this binary knows about.
/// **When adding a new migration, update this constant to match the new version.**
pub const LATEST_SCHEMA_VERSION: u32 = 125;

/// Legacy plan step shape used only for migrating JSON data from agent_runs.plan.
#[derive(Deserialize)]
struct LegacyPlanStep {
    description: String,
    #[serde(default)]
    done: bool,
}

/// Reads the current `foreign_keys` pragma value, disables FK enforcement,
/// runs the provided closure, and unconditionally restores the original value —
/// even if the closure returns an error.
fn with_foreign_keys_off<F>(conn: &Connection, f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let fk_was_on: i64 = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    conn.pragma_update(None, "foreign_keys", "off")?;
    let result = f();
    // Always restore original state, even if `f` errored.
    let restore_val = if fk_was_on != 0 { "on" } else { "off" };
    let restore_result: Result<()> = conn
        .pragma_update(None, "foreign_keys", restore_val)
        .map_err(Into::into);
    match result {
        // Closure failed: return original error; discard restore error to avoid masking it.
        Err(original) => Err(original),
        // Closure succeeded: propagate any restore error so FK enforcement is never silently lost.
        Ok(()) => restore_result,
    }
}

/// Run `f`, a table rebuild, with foreign keys off and `legacy_alter_table` on, so the RENAME
/// doesn't re-parse triggers and views elsewhere that name the table while it is briefly absent,
/// and other tables' foreign keys keep pointing at it by name. Both pragmas are restored after.
fn with_rebuild_pragmas<F>(conn: &Connection, f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let legacy_was_on: bool = conn.query_row("PRAGMA legacy_alter_table", [], |r| r.get(0))?;
    with_foreign_keys_off(conn, || {
        conn.execute_batch("PRAGMA legacy_alter_table = ON;")?;
        let result = f();
        let restore = conn.execute_batch(&format!(
            "PRAGMA legacy_alter_table = {};",
            if legacy_was_on { "ON" } else { "OFF" }
        ));
        match (result, restore) {
            (Err(e), _) => Err(e),
            (Ok(()), r) => r.map_err(Into::into),
        }
    })
}

/// The foreign key violations in the database.
fn foreign_key_violations(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?,
    )
}

/// Fail, so the caller's transaction rolls back, when a rebuild left more foreign key violations
/// than the `before` it counted. `what` names the rebuild in the error.
fn reject_new_fk_violations(conn: &Connection, before: i64, what: &str) -> Result<()> {
    let after = foreign_key_violations(conn)?;
    if after > before {
        return Err(ConductorError::Schema(format!(
            "{what} added {} foreign key violation(s); rolled back",
            after - before
        )));
    }
    Ok(())
}

/// Rebuild `table` in the transaction `tx`: create the new table with `create_new_sql` (a
/// `CREATE TABLE <table>_new`), copy every row, drop the old table, rename the new one, and
/// replay the table's indexes and triggers from `sqlite_master`, but the indexes named in
/// `skip_indexes`. Run it inside [`with_rebuild_pragmas`].
///
/// `copy_columns` runs once the new table exists and returns the column list to copy, or `None`
/// to copy `SELECT *`. `after_copy` runs once the rows are in the new table, before the old one is
/// dropped.
fn rebuild_table_in<F, A>(
    tx: &Connection,
    table: &str,
    create_new_sql: &str,
    skip_indexes: &[&str],
    copy_columns: F,
    after_copy: A,
) -> Result<()>
where
    F: FnOnce(&Connection) -> Result<Option<String>>,
    A: FnOnce(&Connection) -> Result<()>,
{
    let new_table = format!("{table}_new");
    let dependents: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT name, sql FROM sqlite_master WHERE tbl_name = ?1 \
             AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY type, name",
        )?;
        let rows = stmt.query_map([table], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(name, _)| !skip_indexes.contains(&name.as_str()))
            .map(|(_, sql)| sql)
            .collect()
    };
    tx.execute_batch(create_new_sql)?;
    let insert = match copy_columns(tx)? {
        Some(cols) => format!("INSERT INTO {new_table} ({cols}) SELECT {cols} FROM {table};"),
        None => format!("INSERT INTO {new_table} SELECT * FROM {table};"),
    };
    // Table names are fixed by the callers, never user input.
    tx.execute_batch(&insert)?;
    after_copy(tx)?;
    tx.execute_batch(&format!(
        "DROP TABLE {table};
         ALTER TABLE {new_table} RENAME TO {table};"
    ))?;
    for sql in &dependents {
        tx.execute_batch(sql)?;
    }
    Ok(())
}

fn bump_version(conn: &Connection, v: u32) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES ('schema_version', ?1)",
        params![v.to_string()],
    )?;
    Ok(())
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
        [table_name],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(Into::into)
}

/// Add each `(column, definition)` of `columns` that `table` doesn't have yet, so a database an
/// earlier build left with some of them recovers.
fn add_columns_if_missing(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    for (column, definition) in columns {
        if !column_exists(conn, table, column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(Into::into)
}

/// Migration 45 helper: copy `default_branch` and `model` column values from
/// the repos table into per-repo `.conductor/config.toml` files before the
/// columns are dropped. Errors are logged but do not abort the migration — the
/// worst case is that the user must re-set a repo-level override.
fn migrate_repo_columns_to_config(conn: &Connection) {
    use crate::config::RepoConfig;
    use std::path::Path;

    // The columns may not exist (fresh DB or already dropped by a prior attempt).
    let has_default_branch: bool = conn
        .prepare("SELECT default_branch FROM repos LIMIT 0")
        .is_ok();
    let has_model: bool = conn.prepare("SELECT model FROM repos LIMIT 0").is_ok();
    if !has_default_branch && !has_model {
        return;
    }

    // Build a query that reads whatever columns exist.
    let sql = if has_default_branch && has_model {
        "SELECT local_path, default_branch, model FROM repos"
    } else if has_default_branch {
        "SELECT local_path, default_branch, NULL FROM repos"
    } else {
        "SELECT local_path, NULL, model FROM repos"
    };

    let Ok(mut stmt) = conn.prepare(sql) else {
        return;
    };
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .ok();
    let Some(rows) = rows else { return };

    for row in rows.flatten() {
        let (local_path, default_branch, model) = row;
        let repo_path = Path::new(&local_path);

        // Skip if both are empty/default — nothing to migrate.
        let branch_is_custom = default_branch
            .as_deref()
            .is_some_and(|b| !b.is_empty() && b != "main");
        let model_is_set = model.as_deref().is_some_and(|m| !m.is_empty());
        if !branch_is_custom && !model_is_set {
            continue;
        }

        // Load existing repo config (or defaults) and merge the DB values.
        let mut rc = RepoConfig::load(repo_path).unwrap_or_default();
        if branch_is_custom && rc.defaults.default_branch.is_none() {
            rc.defaults.default_branch = default_branch;
        }
        if model_is_set && rc.defaults.model.is_none() {
            rc.defaults.model = model;
        }
        if let Err(e) = rc.save(repo_path) {
            tracing::warn!(
                path = %local_path,
                "migration 45: failed to write .conductor/config.toml: {e}"
            );
        }
    }
}

/// Read the schema version without writing anything: 0 when `_conductor_meta`
/// or its `schema_version` row is missing. Safe on a read-only connection.
pub(crate) fn read_schema_version(conn: &Connection) -> Result<i64> {
    if !table_exists(conn, "_conductor_meta")? {
        return Ok(0);
    }
    conn.query_row(
        "SELECT COALESCE(
                (SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'),
                0
            )",
        [],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// What to say when the schema `name` is at version `stored` and this binary knows only `known`.
fn newer_schema_message(name: &str, stored: i64, known: i64) -> String {
    format!(
        "{name} schema version ({stored}) is newer than this binary supports ({known}). \
         Please rebuild: `cargo build`"
    )
}

/// Fail when the database schema is newer than this binary supports.
pub(crate) fn check_not_newer(version: i64) -> Result<()> {
    if version > LATEST_SCHEMA_VERSION as i64 {
        return Err(ConductorError::Schema(newer_schema_message(
            "Database",
            version,
            LATEST_SCHEMA_VERSION as i64,
        )));
    }
    Ok(())
}

/// runkon's stores that keep tables of their own in conductor's database, each with its own
/// schema version (#4019): the crate, its version table and the version this binary knows.
const RUNKON_SCHEMAS: [(&str, &str, i64); 3] = [
    (
        "runkon-queue",
        "runkon_queue_schema_versions",
        runkon_queue::QUEUE_SCHEMA_VERSION,
    ),
    (
        "runkon-pool",
        "runkon_pool_schema_versions",
        runkon_pool::POOL_SCHEMA_VERSION,
    ),
    // runkon-flow's migration runs on the workflow tables after conductor's migration 117
    // (#4418).
    (
        "runkon-flow",
        "runkon_flow_schema_versions",
        runkon_flow::traits::schema::FLOW_SCHEMA_VERSION,
    ),
];

/// A schema in conductor's database and the newest version of it this binary knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SupportedSchema {
    /// Whose schema it is: `conductor`, or the runkon crate.
    pub name: &'static str,
    /// The table that holds its version in the database.
    pub table: &'static str,
    /// The newest version this binary knows, the one it migrates a database to.
    pub version: i64,
}

/// Every schema this binary migrates and checks: conductor's own, then each runkon store's.
/// Needs no database. Opening one migrates any schema that is older there, and is refused when
/// any is newer (#4110).
pub fn supported_schemas() -> Vec<SupportedSchema> {
    let own = SupportedSchema {
        name: "conductor",
        table: "_conductor_meta",
        version: i64::from(LATEST_SCHEMA_VERSION),
    };
    std::iter::once(own)
        .chain(
            RUNKON_SCHEMAS
                .into_iter()
                .map(|(name, table, version)| SupportedSchema {
                    name,
                    table,
                    version,
                }),
        )
        .collect()
}

/// The version in a runkon store's version table, `None` without the store's tables.
fn runkon_version(conn: &Connection, table: &str) -> Result<Option<i64>> {
    if !table_exists(conn, table)? {
        return Ok(None);
    }
    Ok(
        conn.query_row(&format!("SELECT MAX(version) FROM {table}"), [], |r| {
            r.get(0)
        })?,
    )
}

/// Whether the tables of every runkon store are there, at the version this binary knows. Writes
/// nothing.
pub(crate) fn runkon_schemas_are_current(conn: &Connection) -> Result<bool> {
    for (_, table, known) in RUNKON_SCHEMAS {
        if runkon_version(conn, table)? != Some(known) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What is wrong when a runkon store's schema is newer than this binary supports; `None` when
/// none is. A database without the store's tables is fine. Writes nothing.
fn newer_runkon_schema(conn: &Connection) -> Result<Option<String>> {
    for (name, table, known) in RUNKON_SCHEMAS {
        if let Some(stored) = runkon_version(conn, table)?.filter(|v| *v > known) {
            return Ok(Some(newer_schema_message(
                &format!("Database {name}"),
                stored,
                known,
            )));
        }
    }
    Ok(None)
}

/// Fail when the schema of a runkon store in the database is newer than this binary supports,
/// as [`check_not_newer`] does for conductor's own.
pub(crate) fn check_runkon_not_newer(conn: &Connection) -> Result<()> {
    match newer_runkon_schema(conn)? {
        Some(message) => Err(ConductorError::Schema(message)),
        None => Ok(()),
    }
}

/// A schema in the database that is older than this binary's, which opening the database would
/// migrate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OlderSchema {
    /// Whose schema it is: `conductor`, or the runkon crate.
    pub(crate) name: &'static str,
    /// Its version in the database, `None` when the store's tables aren't there yet.
    pub(crate) stored: Option<i64>,
    /// The version this binary would migrate it to.
    pub(crate) known: i64,
}

/// Every schema in the database that opening it would migrate: conductor's own when it is behind
/// [`LATEST_SCHEMA_VERSION`], and each runkon store whose tables are missing or behind. Empty when
/// conductor's own schema is newer than this binary's, which the openers refuse or leave alone
/// anyway. Writes nothing.
pub(crate) fn older_schemas(conn: &Connection) -> Result<Vec<OlderSchema>> {
    let own = read_schema_version(conn)?;
    let latest = i64::from(LATEST_SCHEMA_VERSION);
    if own > latest {
        return Ok(Vec::new());
    }
    let mut older = Vec::new();
    if own < latest {
        older.push(OlderSchema {
            name: "conductor",
            stored: Some(own),
            known: latest,
        });
    }
    for (name, table, known) in RUNKON_SCHEMAS {
        let stored = runkon_version(conn, table)?;
        if stored.is_none_or(|v| v < known) {
            older.push(OlderSchema {
                name,
                stored,
                known,
            });
        }
    }
    Ok(older)
}

/// The `_conductor_meta` key that says the queue is in runkon-queue's tables. 0.35 set it when it
/// had copied the queue of 0.34 there (#4021). Its value is when.
const QUEUE_MOVED_KEY: &str = "queue_copied_to_runkon";

/// The version that created the first of the [`OLD_QUEUE_TABLES`].
const FIRST_QUEUE_VERSION: i64 = 93;

/// The queue as 0.34 kept it, which migration 107 drops.
const OLD_QUEUE_TABLES: [&str; 3] = ["queue_items", "queue_runner", "ticket_checks"];

/// Record that there is no queue of 0.34 to move, in a database from before the queue existed.
/// One whose migration stops part way then isn't taken for a database of 0.34 at its next open.
fn record_no_queue_to_move(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO _conductor_meta (key, value) VALUES (?1, ?2)",
        params![QUEUE_MOVED_KEY, chrono::Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Fail when the database has the queue tables of 0.34 and no record that 0.35 moved the queue
/// out of them: migration 107 would drop the queue. Writes nothing.
///
/// An in-memory database never holds the queue of an earlier release.
fn check_queue_was_moved(conn: &Connection) -> Result<()> {
    if crate::db_base::connection_db_path(conn).is_none() {
        return Ok(());
    }
    let moved: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM _conductor_meta WHERE key = ?1)",
        [QUEUE_MOVED_KEY],
        |r| r.get(0),
    )?;
    if moved {
        return Ok(());
    }
    for table in OLD_QUEUE_TABLES {
        if table_exists(conn, table)? {
            return Err(ConductorError::Schema(
                "this database's queue was never moved to runkon-queue's tables: the move that \
                 conductor 0.35 makes at its first start isn't recorded. Nothing was changed. \
                 Install conductor 0.35.x, run `conductor queue status` once, then upgrade again"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// The two steps of the migrations that are domain code, which this module doesn't use:
/// [`crate::db`] passes them in.
#[derive(Clone, Copy)]
pub struct MigrationSteps {
    /// Brings the tables of runkon's queue and pool up to date, after conductor's migrations.
    pub prepare_queue: fn(&Connection) -> Result<()>,
    /// Fills in the figures of the finished runs, as of the given time, in migration 104.
    pub backfill_run_figures: fn(&Connection, DateTime<Utc>) -> Result<()>,
}

/// Run all schema migrations. Uses a simple version counter in a meta table.
///
/// The order is fixed (#4418): conductor's migrations up to and including 117, then runkon-flow's
/// own migration of the workflow tables, then conductor's later migrations (see [`run_own`]).
/// Then those of runkon's other stores, the queue and the pool. A database file that still has the queue of 0.34, which 0.35
/// moves to runkon-queue's tables, is refused before anything is migrated.
pub fn run(conn: &Connection, steps: MigrationSteps) -> Result<()> {
    check_runkon_not_newer(conn)?;
    run_own(conn, steps)?;
    (steps.prepare_queue)(conn)?;
    #[cfg(test)]
    record_synchronous(conn);
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The `synchronous` setting of the connection at the start of conductor's own migrations and
    /// at the end of runkon's, each time they ran on this thread.
    pub(crate) static MIGRATION_SYNCHRONOUS: std::cell::RefCell<Vec<i64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_synchronous(conn: &Connection) {
    let level: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .expect("read synchronous");
    MIGRATION_SYNCHRONOUS.with(|levels| levels.borrow_mut().push(level));
}

/// [`run`] without the runkon queue's and pool's schemas, whose newer versions [`run_compat`]
/// only warns about.
fn run_own(conn: &Connection, steps: MigrationSteps) -> Result<()> {
    run_own_with(conn, &RUNKON_FLOW, LATER_MIGRATIONS, steps)
}

/// runkon-flow's migration of the workflow tables, as [`run_own_with`] runs it: the version it
/// migrates to and the migration.
pub(crate) struct FlowStep {
    /// The runkon-flow schema version `migrate` records.
    version: i64,
    /// Migrates the workflow tables, outside a transaction.
    migrate: fn(&Connection) -> Result<()>,
}

/// The runkon-flow this binary is built with.
pub(crate) const RUNKON_FLOW: FlowStep = FlowStep {
    version: runkon_flow::traits::schema::FLOW_SCHEMA_VERSION,
    migrate: migrate_runkon_flow,
};

/// A conductor migration that runs after runkon-flow's: its version and its body, which runs in
/// the transaction of [`apply_migration`].
pub(crate) type LaterMigration = (u32, fn(&Connection) -> Result<()>);

/// Conductor's migrations after 117, in order. **Each runs after runkon-flow's migration** of the
/// workflow tables, so it may use what that adds. A new conductor column in those tables starts
/// with `conductor_` (`db_base::workflow_table_rules`).
pub(crate) const LATER_MIGRATIONS: &[LaterMigration] = &[
    (118, add_milestone_trends),
    (119, add_queue_watches),
    (120, add_queue_branch_suites),
    (121, add_push_devices),
    (122, add_turn_limits),
    (123, add_agent_stuck_signs),
    (124, add_server_keys),
    (125, add_ticket_flow),
];

/// Migration 118: `conductor_milestone_trends`, the figures of each finished milestone that
/// `GET /api/queue/trends` worked out (#4383). Not a workflow table.
fn add_milestone_trends(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/118_milestone_trends.sql"))?;
    Ok(())
}

/// Migration 119 (#4473): the `queue wait`s that watch the queue (`queue_watches`), and the
/// requests a person was told of (`needs_you_notices`).
fn add_queue_watches(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/119_queue_watches.sql"))?;
    Ok(())
}

/// Migration 120: the device suites on a base branch (#4491), `queue_branch_suites` and
/// `queue_branch_suite_merges`.
fn add_queue_branch_suites(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/120_queue_branch_suites.sql"))?;
    Ok(())
}

/// Migration 121 (#4045): the devices that take Apple push from the API server
/// (`push_devices`).
fn add_push_devices(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/121_push_devices.sql"))?;
    Ok(())
}

/// Migration 122 (#4089): agent steps stopped at their turn limit, the limit given to one step of
/// one run with `--max-turns` (`step_turn_limits`) and each stop with the worktree's state then
/// (`turn_limit_stops`).
fn add_turn_limits(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/122_turn_limits.sql"))?;
    Ok(())
}

/// Migration 123 (#4090): the signs that an agent step is stuck, once per step occurrence and
/// sign (`agent_stuck_signs`).
fn add_agent_stuck_signs(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/123_agent_stuck_signs.sql"))?;
    Ok(())
}

/// Migration 124 (#4533): the API server's named keys (`server_keys`), and on `queue_actions` the
/// key that took an action (`key_id`) with a copy of its name (`key_name`), so an old record still
/// reads well once the key is gone. Both are NULL for the rows there before.
fn add_server_keys(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/124_server_keys.sql"))?;
    if table_exists(tx, "queue_actions")? {
        add_columns_if_missing(
            tx,
            "queue_actions",
            &[("key_id", "TEXT"), ("key_name", "TEXT")],
        )?;
    }
    Ok(())
}

/// Migration 125 (#4632): on `tickets` the GitHub issue's filed date (`filed_at`), closing date
/// (`closed_at`) and closing reason (`closed_as`, `done` or `not_planned`), all NULL for the rows
/// there before, and the per-repo record of the closed-issue reads (`ticket_closed_reads`).
fn add_ticket_flow(tx: &Connection) -> Result<()> {
    tx.execute_batch(include_str!("migrations/125_ticket_flow.sql"))?;
    if table_exists(tx, "tickets")? {
        add_columns_if_missing(
            tx,
            "tickets",
            &[
                ("filed_at", "TEXT"),
                ("closed_at", "TEXT"),
                (
                    "closed_as",
                    "TEXT CHECK (closed_as IN ('done', 'not_planned'))",
                ),
            ],
        )?;
    }
    Ok(())
}

/// Conductor's migrations in their fixed order (#4418): up to and including 117, then `flow`,
/// then `later`. A database already past 117 gets `flow` before the first of `later` it lacks.
pub(crate) fn run_own_with(
    conn: &Connection,
    flow: &FlowStep,
    later: &[LaterMigration],
    steps: MigrationSteps,
) -> Result<()> {
    #[cfg(test)]
    record_synchronous(conn);
    run_to_106(conn, steps)?;
    drop_old_queue_tables(conn)?;
    add_runkon_flow_schema_7(conn)?;
    add_runkon_flow_schema_8(conn)?;
    add_runkon_flow_schema_9(conn)?;
    add_transcript_index(conn)?;
    add_run_list_indexes(conn)?;
    add_ticket_unresolved_blockers(conn)?;
    add_milestones(conn)?;
    add_runkon_flow_schema_10(conn)?;
    add_queue_actions(conn)?;
    rebuild_workflow_tables(conn)?;
    run_flow_step(conn, flow)?;
    for (version, body) in later {
        apply_migration(conn, *version, *body)?;
    }
    Ok(())
}

/// Runs runkon-flow's migration of the workflow tables unless its schema is already at
/// `flow.version` or newer, as the queue's and pool's are skipped when current: a database that
/// is current gets no write lock. A newer one was refused at the start of [`run`], and
/// [`run_compat`] leaves it alone. Only a partial schema (in a test) lacks `workflow_runs`, and it
/// is skipped.
fn run_flow_step(conn: &Connection, flow: &FlowStep) -> Result<()> {
    if !table_exists(conn, "workflow_runs")? {
        return Ok(());
    }
    if runkon_version(conn, "runkon_flow_schema_versions")?.is_some_and(|v| v >= flow.version) {
        return Ok(());
    }
    (flow.migrate)(conn)
}

/// runkon-flow's own migration of the workflow tables. It runs outside a transaction, as
/// runkon-flow needs for a rebuild, and every step of it is idempotent, so another process that
/// runs it at the same time does no harm.
fn migrate_runkon_flow(conn: &Connection) -> Result<()> {
    runkon_flow::create_canonical_schema(conn).map_err(|e| {
        ConductorError::Schema(format!(
            "runkon-flow's migration of the workflow tables failed: {e}"
        ))
    })
}

/// Runs `body` as the migration to `version`: one transaction that checks the version again, as
/// another process may have the database open, and records the version at its end.
fn apply_migration(
    conn: &Connection,
    version: u32,
    body: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    if read_schema_version(conn)? >= i64::from(version) {
        return Ok(());
    }
    let tx = crate::db_base::immediate(conn)?;
    if read_schema_version(&tx)? < i64::from(version) {
        body(&tx)?;
        bump_version(&tx, version)?;
    }
    tx.commit()?;
    Ok(())
}

/// Runs `sql` as the migration to `version` when every column in `required` (table, columns)
/// exists. Only a partial schema (in a test) lacks a table or a column, and it gets none of the
/// indexes.
fn add_indexes_if_columns_exist(
    conn: &Connection,
    version: u32,
    required: &[(&str, &[&str])],
    sql: &str,
) -> Result<()> {
    apply_migration(conn, version, |tx| {
        let mut indexable = true;
        for (table, columns) in required {
            for column in *columns {
                indexable &= column_exists(tx, table, column)?;
            }
        }
        if indexable {
            tx.execute_batch(sql)?;
        }
        Ok(())
    })
}

/// The two workflow tables migration 117 rebuilds, in the order it rebuilds them.
const REBUILT_WORKFLOW_TABLES: [&str; 2] = ["workflow_runs", "workflow_run_steps"];

/// The five workflow tables runkon-flow's schema has.
#[cfg(test)]
const WORKFLOW_TABLES: [&str; 5] = [
    "workflow_runs",
    "workflow_run_steps",
    "workflow_run_step_fan_out_items",
    "workflow_step_usage",
    "workflow_run_waits",
];

/// Conductor's indexes that migration 117 drops, as runkon-flow's cover the same columns in the
/// same order: `idx_steps_status_gate` and `idx_workflow_runs_parent_workflow_run_id`.
const DUPLICATE_INDEXES: [&str; 2] = [
    "idx_workflow_run_steps_status_gate",
    "idx_workflow_runs_parent_wf",
];

/// The line of migration 117's SQL after which its statements run on the rebuilt tables.
const AFTER_REBUILD: &str = "-- <after rebuild>";

#[cfg(test)]
/// How many times migration 117 rebuilt the tables of each database file, for the test of two
/// connections that open the same old database at once.
pub(crate) static WORKFLOW_TABLE_REBUILDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(Default::default);

/// Migration 117: conductor's last migration of the workflow tables (#4418). It rebuilds
/// `workflow_runs` and `workflow_run_steps` in runkon-flow's shape, so that runkon-flow's own
/// migration, which runs after it, accepts them.
fn rebuild_workflow_tables(conn: &Connection) -> Result<()> {
    rebuild_workflow_tables_to(
        conn,
        include_str!("migrations/117_workflow_tables_runkon_shape.sql"),
    )
}

/// Migration 117 with its SQL `sql`: a `CREATE TABLE IF NOT EXISTS <t>` for each of the
/// [`REBUILT_WORKFLOW_TABLES`], which runs as `CREATE TABLE <t>_new`, then, after the
/// [`AFTER_REBUILD`] line, statements on the rebuilt tables.
///
/// One transaction that checks the version again, as another process may have the database open,
/// so the tables are rebuilt once and an error leaves the database as it was. For each table it
/// keeps every row, every column (a column the new table lacks is added to it) and every index and
/// trigger but the [`DUPLICATE_INDEXES`]. It runs with foreign keys off and `legacy_alter_table`
/// on, as [`widen_check_in`] does, so the rename rewrites no other table's references. Once the
/// rows are copied, a link that can be NULL and names a row that is gone is set to NULL and logged
/// ([`null_dangling_links`]): the old table may not have had that foreign key. It fails when it
/// adds any other foreign key violation; one that was there before is left alone. A table that is
/// missing (a partial schema, in a test) is skipped. Migrations 118 to 125 add no foreign key to
/// an existing column, so this is the only place such links need it.
fn rebuild_workflow_tables_to(conn: &Connection, sql: &str) -> Result<()> {
    if read_schema_version(conn)? >= 117 {
        return Ok(());
    }
    let (tables_sql, after_sql) = sql
        .split_once(AFTER_REBUILD)
        .expect("migration 117 has an `-- <after rebuild>` line");
    with_rebuild_pragmas(conn, || {
        apply_migration(conn, 117, |tx| {
            let before = foreign_key_violations(tx)?;
            for table in REBUILT_WORKFLOW_TABLES {
                // A stub of the table (a partial schema, in a test) is skipped like a missing one.
                if is_full_workflow_table(tx, table)? {
                    rebuild_table(tx, table, tables_sql)?;
                }
            }
            for statement in after_sql.split(';').map(str::trim) {
                if statement_table_exists(tx, statement)? {
                    tx.execute_batch(statement)?;
                }
            }
            reject_new_fk_violations(tx, before, "migration 117")?;
            #[cfg(test)]
            if let Some(path) = crate::db_base::connection_db_path(tx) {
                *WORKFLOW_TABLE_REBUILDS
                    .lock()
                    .unwrap()
                    .entry(path)
                    .or_default() += 1;
            }
            Ok(())
        })
    })
}

/// Whether the statement `statement` of migration 117's [`AFTER_REBUILD`] part can run: it isn't
/// empty, and the table a `CREATE INDEX ... ON <table>(...)` is on exists.
fn statement_table_exists(conn: &Connection, statement: &str) -> Result<bool> {
    let code: String = statement
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    if code.trim().is_empty() {
        return Ok(false);
    }
    let Some((_, on)) = code.split_once(" ON ") else {
        return Ok(true);
    };
    let table = on.split('(').next().unwrap_or_default().trim();
    is_full_workflow_table(conn, table)
}

/// Whether `table` exists and, for a table migration 117 rebuilds, isn't a stub that lacks the
/// columns its rebuild and indexes use (a partial schema, in a test).
fn is_full_workflow_table(conn: &Connection, table: &str) -> Result<bool> {
    let key = match table {
        "workflow_runs" => "workflow_name",
        "workflow_run_steps" => "step_name",
        _ => return table_exists(conn, table),
    };
    Ok(table_exists(conn, table)? && column_exists(conn, table, key)?)
}

/// Rebuild `table` from its `CREATE TABLE IF NOT EXISTS <table>` statement in `tables_sql`, run
/// as `CREATE TABLE <table>_new`, in the transaction `tx` of migration 117.
fn rebuild_table(tx: &Connection, table: &str, tables_sql: &str) -> Result<()> {
    let new_table = format!("{table}_new");
    let header = format!("CREATE TABLE IF NOT EXISTS {table} (");
    let create = tables_sql
        .split(';')
        .map(str::trim)
        .find(|st| st.contains(&header))
        .expect("migration 117 creates each rebuilt table")
        .replace(&header, &format!("CREATE TABLE {new_table} ("));
    rebuild_table_in(
        tx,
        table,
        &create,
        &DUPLICATE_INDEXES,
        |tx| {
            // A column the new table lacks, which a newer build may have added, is kept.
            let new_columns = column_names(tx, &new_table)?;
            let mut stmt = tx.prepare(
                "SELECT name, type, \"notnull\", dflt_value FROM pragma_table_xinfo(?1) \
                 WHERE hidden = 0 ORDER BY cid",
            )?;
            let old_columns: Vec<(String, String, bool, Option<String>)> = stmt
                .query_map([table], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<std::result::Result<_, _>>()?;
            for (name, ty, not_null, default) in &old_columns {
                if new_columns.contains(name) {
                    continue;
                }
                // SQLite adds a NOT NULL column only with a default.
                let constraint = match default {
                    Some(d) if *not_null => format!(" NOT NULL DEFAULT {d}"),
                    Some(d) => format!(" DEFAULT {d}"),
                    None => String::new(),
                };
                tx.execute_batch(&format!(
                    "ALTER TABLE {new_table} ADD COLUMN \"{name}\" {ty}{constraint};"
                ))?;
            }
            // A partial schema (in a test) lacks some of the new table's columns, which get their
            // defaults.
            Ok(Some(
                old_columns
                    .iter()
                    .map(|(name, ..)| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", "),
            ))
        },
        |tx| null_dangling_links(tx, table, &new_table),
    )
}

/// Set to NULL, in `new_table` once the rows of the old table `table` are copied into it and
/// before the old one is dropped, each link whose row is gone, for each single-column foreign key
/// of `new_table` on a column it lets be NULL (#4548). The old table may lack the foreign key
/// (087's `workflow_runs` has none on `worktree_id`, `parent_run_id`, `ticket_id` and `repo_id`),
/// so such links were allowed and would count as new violations. Nothing is deleted, and a column
/// that can't be NULL is left alone, for [`reject_new_fk_violations`] to catch. A parent table that
/// is missing (a partial schema, in a test) is skipped. The count per column is logged. A key on
/// `table` itself (`parent_workflow_run_id`) reads the old table, which still holds every row.
fn null_dangling_links(tx: &Connection, table: &str, new_table: &str) -> Result<()> {
    let foreign_keys: Vec<(String, String, Option<String>)> = {
        // Only single-column keys: a composite key has several rows of the same id.
        let mut stmt = tx.prepare(
            "SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1) \
             WHERE id IN (SELECT id FROM pragma_foreign_key_list(?1) GROUP BY id \
                          HAVING COUNT(*) = 1) \
             ORDER BY id",
        )?;
        let rows = stmt.query_map([new_table], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (column, parent, to) in foreign_keys {
        if !table_exists(tx, &parent)? {
            continue;
        }
        let nullable: bool = tx.query_row(
            "SELECT \"notnull\" = 0 FROM pragma_table_xinfo(?1) WHERE name = ?2",
            params![new_table, column],
            |r| r.get(0),
        )?;
        if !nullable {
            continue;
        }
        // A key without a column names the parent's primary key.
        let to = match to {
            Some(to) => to,
            None => match tx
                .query_row(
                    "SELECT name FROM pragma_table_info(?1) WHERE pk = 1",
                    [&parent],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                Some(pk) => pk,
                None => continue,
            },
        };
        // Table and column names come from the schema, never user input.
        let n = tx.execute(
            &format!(
                "UPDATE \"{new_table}\" SET \"{column}\" = NULL \
                 WHERE \"{column}\" IS NOT NULL AND NOT EXISTS \
                 (SELECT 1 FROM \"{parent}\" AS p WHERE p.\"{to}\" = \"{new_table}\".\"{column}\")"
            ),
            [],
        )?;
        if n > 0 {
            tracing::warn!(
                "migration 117: set {n} {table}.{column} link(s) to NULL: the {parent} row they \
                 named is gone"
            );
        }
    }
    Ok(())
}

/// The names of the columns of `table`.
fn column_names(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_xinfo(?1) ORDER BY cid")?;
    let names = stmt
        .query_map([table], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(names)
}

/// Migration 116: who answered a gate or changed a queue item, and when (#4004), and the index
/// `queue recap` reads the gate answers of a window by. Only a partial schema (in a test) lacks
/// `workflow_run_steps`, and it gets no index.
fn add_queue_actions(conn: &Connection) -> Result<()> {
    apply_migration(conn, 116, |tx| {
        tx.execute_batch(include_str!("migrations/116_queue_actions.sql"))?;
        if column_exists(tx, "workflow_run_steps", "gate_approved_at")? {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_gate_approved_at \
                 ON workflow_run_steps(gate_approved_at) WHERE gate_approved_at IS NOT NULL;",
            )?;
        }
        Ok(())
    })
}

/// Migration 115: what runkon-flow's schema version 10 adds to the workflow tables (#3911), the
/// three columns of a run tree's pause request, each added only when `workflow_runs` lacks it, and
/// flow schema 10 recorded as 109 does 8; and `conductor_queue_pause`, the parts of a queue pause
/// that runkon's doesn't hold. Every statement is guarded, so running it again is a no-op. Only a
/// partial schema (in a test) lacks `workflow_runs`.
fn add_runkon_flow_schema_10(conn: &Connection) -> Result<()> {
    apply_migration(conn, 115, |tx| {
        let sql = include_str!("migrations/115_runkon_flow_schema_10.sql");
        add_runkon_flow_schema_10_to(tx, sql)
    })
}

/// The body of migration 115, without its version check.
fn add_runkon_flow_schema_10_to(conn: &Connection, sql: &str) -> Result<()> {
    // The statement of `sql` that starts with `start`, up to its `;`.
    let statement = |start: &str| -> String {
        let from = sql.find(start).expect("migration 115 has the statement");
        let to = sql[from..].find(';').expect("a statement ends with `;`");
        sql[from..=from + to].to_string()
    };
    if table_exists(conn, "workflow_runs")? {
        add_missing_columns(conn, "workflow_runs", sql)?;
        if table_exists(conn, "runkon_flow_schema_versions")? {
            conn.execute_batch(&statement(
                "INSERT OR IGNORE INTO runkon_flow_schema_versions",
            ))?;
        }
    }
    conn.execute_batch(&statement(
        "CREATE TABLE IF NOT EXISTS conductor_queue_pause",
    ))?;
    Ok(())
}

/// Migration 114: the open milestones, their tickets and the blockers of those (#4323).
fn add_milestones(conn: &Connection) -> Result<()> {
    apply_migration(conn, 114, |tx| {
        Ok(tx.execute_batch(include_str!("migrations/114_milestones.sql"))?)
    })
}

/// Migration 113: the blockers of a ticket that the ticket sync can't resolve (#4324).
fn add_ticket_unresolved_blockers(conn: &Connection) -> Result<()> {
    apply_migration(conn, 113, |tx| {
        Ok(tx.execute_batch(include_str!(
            "migrations/113_ticket_unresolved_blockers.sql"
        ))?)
    })
}

/// Migration 112: the indexes of the statements that read all agent runs or workflow runs (#4348).
fn add_run_list_indexes(conn: &Connection) -> Result<()> {
    add_indexes_if_columns_exist(
        conn,
        112,
        &[
            ("workflow_runs", &["started_at"]),
            (
                "agent_runs",
                &[
                    "status",
                    "started_at",
                    "ended_at",
                    "cost_usd",
                    "runtime",
                    "parent_run_id",
                ],
            ),
        ],
        include_str!("migrations/112_run_list_indexes.sql"),
    )
}

/// Migration 111: the index that finds the sessions with a transcript without reading all of
/// `agent_runs` (#4320).
fn add_transcript_index(conn: &Connection) -> Result<()> {
    add_indexes_if_columns_exist(
        conn,
        111,
        &[("agent_runs", &["runtime", "status", "transcript_path"])],
        include_str!("migrations/111_agent_runs_transcript_index.sql"),
    )
}

/// Migration 110: what runkon-flow's schema version 9 adds to the workflow tables (#4286), the
/// `workflow_run_waits` table. Conductor had one of that name since migration 104, in another
/// shape, so it is rebuilt with its rows, and its usage-limit waits, which runkon-flow doesn't
/// know, move to `conductor_usage_waits`. It also records flow schema 9, as 109 does 8. A table
/// already in the new shape is kept, and only what is missing is added. Only a partial schema
/// (in a test) lacks `workflow_runs`.
fn add_runkon_flow_schema_9(conn: &Connection) -> Result<()> {
    apply_migration(conn, 110, |tx| {
        if table_exists(tx, "workflow_runs")? {
            let sql = include_str!("migrations/110_runkon_flow_schema_9.sql");
            if column_exists(tx, "workflow_run_waits", "workflow_run_id")? {
                tx.execute_batch(sql)?;
            } else {
                tx.execute_batch(&without_old_shape_parts(sql))?;
            }
        }
        Ok(())
    })
}

/// The SQL of migrations 104 and 110 without the parts between their `<old shape>` markers, which
/// make or move the table `workflow_run_waits` as migration 104 made it.
fn without_old_shape_parts(sql: &str) -> String {
    let mut kept = String::new();
    let mut in_old_shape = false;
    for line in sql.lines() {
        match line {
            "-- <old shape>" => in_old_shape = true,
            "-- </old shape>" => in_old_shape = false,
            _ if !in_old_shape => {
                kept.push_str(line);
                kept.push('\n');
            }
            _ => {}
        }
    }
    kept
}

/// Migration 109: what runkon-flow's schema version 8 adds to the workflow tables (#4282), the
/// `workflow_step_usage` table where the engine records each agent step attempt's tokens and
/// cost, and its index. It also records flow schema 8 in runkon-flow's own
/// `runkon_flow_schema_versions`, so the store reads the tables as current. One transaction that
/// checks the version again, as 108. Every statement is `IF NOT EXISTS` or `OR IGNORE`, so a
/// half-applied run finishes. Only a partial schema (in a test) lacks `workflow_runs`.
fn add_runkon_flow_schema_8(conn: &Connection) -> Result<()> {
    apply_migration(conn, 109, |tx| {
        if table_exists(tx, "workflow_runs")? {
            tx.execute_batch(include_str!("migrations/109_runkon_flow_schema_8.sql"))?;
        }
        Ok(())
    })
}

/// Migration 108: what runkon-flow's schema versions 4 to 7 add to the workflow tables (#4100).
/// Conductor didn't run runkon-flow's own `migrate` on them before migration 117, so the step
/// columns every step read names, the indexes `list_runs` reads by and the wake counter come from
/// here. One transaction that checks the version again, as 106. Only what is missing is added,
/// so a half-applied run finishes. Only a partial schema (in a test) lacks the workflow tables or
/// the columns the indexes are on.
fn add_runkon_flow_schema_7(conn: &Connection) -> Result<()> {
    apply_migration(conn, 108, |tx| {
        let sql = include_str!("migrations/108_runkon_flow_schema_7.sql");
        if table_exists(tx, "workflow_run_steps")? {
            add_missing_columns(tx, "workflow_run_steps", sql)?;
        }
        let mut indexable = true;
        for column in ["workflow_name", "parent_workflow_run_id", "status"] {
            indexable &= column_exists(tx, "workflow_runs", column)?;
        }
        if indexable {
            let indexes: Vec<&str> = sql
                .lines()
                .filter(|l| !l.starts_with("ALTER TABLE"))
                .collect();
            tx.execute_batch(&indexes.join("\n"))?;
        }
        // runkon_wake, which the pool or queue migration may have made already.
        runkon_pool::create_wake_table(tx)?;
        Ok(())
    })
}

/// Migration 107: drop the queue tables of 0.34 (#4033). One transaction that checks the version
/// and the record of the move again, as another process may have the database open.
fn drop_old_queue_tables(conn: &Connection) -> Result<()> {
    if read_schema_version(conn)? >= 107 {
        return Ok(());
    }
    let tx = crate::db_base::immediate(conn)?;
    if read_schema_version(&tx)? < 107 {
        check_queue_was_moved(&tx)?;
        tx.execute_batch(include_str!("migrations/107_drop_old_queue_tables.sql"))?;
        bump_version(&tx, 107)?;
    }
    tx.commit()?;
    Ok(())
}

/// The migrations up to 106, the last version with the queue tables of 0.34. Apart from 107 so
/// that the tests of the migrations that made those tables can stop before it.
pub(crate) fn run_to_106(conn: &Connection, steps: MigrationSteps) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _conductor_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;

    let version = read_schema_version(conn)?;

    // Stale-binary check: if the DB schema version is newer than what this
    // binary understands, another (newer) binary already migrated the DB.
    // Continuing would produce cryptic "no such column" SQL errors.
    // We check here (before running migrations) because if version >
    // LATEST_SCHEMA_VERSION, none of the `version < N` guards below will
    // fire, so `version` still equals the on-disk schema version.
    check_not_newer(version)?;

    if version < FIRST_QUEUE_VERSION {
        record_no_queue_to_move(conn)?;
    } else if version < 107 {
        check_queue_was_moved(conn)?;
    }

    if version < 1 {
        conn.execute_batch(include_str!("migrations/001_initial.sql"))?;
        bump_version(conn, 1)?;
    }

    // Migration 002: add completed_at to worktrees.
    // Check column existence rather than version number to handle DBs that jumped
    // past version 1 via other feature branches.
    if version < 2 {
        let has_completed_at: bool = conn
            .prepare("SELECT completed_at FROM worktrees LIMIT 0")
            .is_ok();
        if !has_completed_at {
            conn.execute_batch(include_str!("migrations/002_worktree_completed_at.sql"))?;
        }
        bump_version(conn, 2)?;
    }

    if version < 3 {
        conn.execute_batch(include_str!("migrations/003_agent_runs.sql"))?;
        bump_version(conn, 3)?;
    }

    // Migration 004: add tmux_window to agent_runs.
    // Check column existence to handle DBs that already have it from feature branches.
    if version < 4 {
        let has_tmux_window: bool = conn
            .prepare("SELECT tmux_window FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_tmux_window {
            conn.execute_batch(include_str!("migrations/004_agent_tmux.sql"))?;
        }
        bump_version(conn, 4)?;
    }

    // Migration 005: add log_file to agent_runs.
    if version < 5 {
        let has_log_file: bool = conn
            .prepare("SELECT log_file FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_log_file {
            conn.execute_batch(include_str!("migrations/005_agent_log_file.sql"))?;
        }
        bump_version(conn, 5)?;
    }

    // Migration 006: drop sessions and session_worktrees tables.
    if version < 6 {
        conn.execute_batch(include_str!("migrations/006_drop_sessions.sql"))?;
        bump_version(conn, 6)?;
    }

    // Migration 007: add agent_run_events table (trace/span model).
    if version < 7 {
        let has_agent_run_events: bool = conn
            .prepare("SELECT id FROM agent_run_events LIMIT 0")
            .is_ok();
        if !has_agent_run_events {
            conn.execute_batch(include_str!("migrations/007_agent_run_events.sql"))?;
        }
        bump_version(conn, 7)?;
    }

    // Migration 008: add model column to worktrees.
    if version < 8 {
        let has_worktree_model: bool = conn.prepare("SELECT model FROM worktrees LIMIT 0").is_ok();
        if !has_worktree_model {
            conn.execute_batch(include_str!("migrations/008_worktree_model.sql"))?;
        }
        bump_version(conn, 8)?;
    }

    // Migration 009: add model column to agent_runs.
    if version < 9 {
        let has_agent_run_model: bool =
            conn.prepare("SELECT model FROM agent_runs LIMIT 0").is_ok();
        if !has_agent_run_model {
            conn.execute_batch(include_str!("migrations/009_agent_run_model.sql"))?;
        }
        bump_version(conn, 9)?;
    }

    // Migration 010: add model column to repos.
    if version < 10 {
        let has_repo_model: bool = conn.prepare("SELECT model FROM repos LIMIT 0").is_ok();
        if !has_repo_model {
            conn.execute_batch(include_str!("migrations/010_repo_model.sql"))?;
        }
        bump_version(conn, 10)?;
    }

    // Migration 011: add plan column to agent_runs.
    if version < 11 {
        let has_plan: bool = conn.prepare("SELECT plan FROM agent_runs LIMIT 0").is_ok();
        if !has_plan {
            conn.execute_batch(include_str!("migrations/011_agent_plan.sql"))?;
        }
        bump_version(conn, 11)?;
    }

    // Migration 012: add parent_run_id to agent_runs for parent/child relationships.
    if version < 12 {
        let has_parent_run_id: bool = conn
            .prepare("SELECT parent_run_id FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_parent_run_id {
            conn.execute_batch(include_str!("migrations/012_parent_run_id.sql"))?;
        }
        bump_version(conn, 12)?;
    }

    // Migration 013: add agent_created_issues table.
    if version < 13 {
        let has_agent_created_issues: bool = conn
            .prepare("SELECT id FROM agent_created_issues LIMIT 0")
            .is_ok();
        if !has_agent_created_issues {
            conn.execute_batch(include_str!("migrations/007_agent_created_issues.sql"))?;
        }
        bump_version(conn, 13)?;
    }

    // Migration 014: add allow_agent_issue_creation to repos.
    if version < 14 {
        let has_allow_agent_issue_creation: bool = conn
            .prepare("SELECT allow_agent_issue_creation FROM repos LIMIT 0")
            .is_ok();
        if !has_allow_agent_issue_creation {
            conn.execute_batch(include_str!("migrations/008_repo_allow_agent_issues.sql"))?;
        }
        bump_version(conn, 14)?;
    }

    // Migration 015: create agent_run_steps table and migrate JSON plan data.
    if version < 15 {
        let has_agent_run_steps: bool = conn
            .prepare("SELECT id FROM agent_run_steps LIMIT 0")
            .is_ok();
        if !has_agent_run_steps {
            conn.execute_batch(include_str!("migrations/015_agent_run_steps.sql"))?;

            // Migrate existing JSON plan data from agent_runs.plan into the new table.
            let mut read_stmt =
                conn.prepare("SELECT id, plan FROM agent_runs WHERE plan IS NOT NULL")?;
            let rows: Vec<(String, String)> = read_stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .filter_map(|r| r.ok())
                .collect();
            for (run_id, plan_json) in &rows {
                if let Ok(steps) = serde_json::from_str::<Vec<LegacyPlanStep>>(plan_json) {
                    for (i, step) in steps.iter().enumerate() {
                        let step_id = crate::new_id();
                        let status = if step.done { "completed" } else { "pending" };
                        conn.execute(
                            "INSERT INTO agent_run_steps (id, run_id, position, description, status) \
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![step_id, run_id, i as i64, step.description, status],
                        )?;
                    }
                }
            }
        }
        bump_version(conn, 15)?;
    }

    // Migration 017: create review_configs table for multi-agent PR review swarms.
    if version < 17 {
        let has_review_configs: bool = conn
            .prepare("SELECT id FROM review_configs LIMIT 0")
            .is_ok();
        if !has_review_configs {
            conn.execute_batch(include_str!("migrations/017_review_configs.sql"))?;
        }
        bump_version(conn, 17)?;
    }

    // Migration 018: feedback_requests table + update agent_runs CHECK constraint.
    // The agent_runs table must be recreated to add 'waiting_for_feedback' to the
    // status CHECK constraint. PRAGMA foreign_keys = OFF must be set outside a
    // transaction, so we handle the table swap in Rust code.
    if version < 18 {
        let has_feedback_requests: bool = conn
            .prepare("SELECT id FROM feedback_requests LIMIT 0")
            .is_ok();
        if !has_feedback_requests {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!(
                    "migrations/018_agent_runs_check_constraint.sql"
                ))?;
                Ok(())
            })?;

            // Now create the feedback_requests table
            conn.execute_batch(include_str!("migrations/018_feedback_requests.sql"))?;
        }
        bump_version(conn, 18)?;
    }

    // Migration 019: drop review_configs table (reviewer roles now file-based).
    if version < 19 {
        conn.execute_batch(include_str!("migrations/019_drop_review_configs.sql"))?;
        bump_version(conn, 19)?;
    }

    // Migration 020: workflow_runs and workflow_run_steps tables.
    if version < 20 {
        let has_workflow_runs: bool = conn.prepare("SELECT id FROM workflow_runs LIMIT 0").is_ok();
        if !has_workflow_runs {
            conn.execute_batch(include_str!("migrations/020_workflow_runs.sql"))?;
        }
        bump_version(conn, 20)?;
    }

    // Migration 021: workflow redesign — add structured output, iteration,
    // parallel, retry, gate, and snapshot columns.
    if version < 21 {
        let has_definition_snapshot: bool = conn
            .prepare("SELECT definition_snapshot FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_definition_snapshot {
            conn.execute_batch(include_str!("migrations/021_workflow_redesign.sql"))?;
        }
        // Recreate tables to update CHECK constraints (add 'waiting' status).
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!("migrations/021_workflow_runs_table_swap.sql"))?;

            conn.execute_batch(include_str!(
                "migrations/021_workflow_run_steps_table_swap.sql"
            ))?;

            Ok(())
        })?;
        bump_version(conn, 21)?;
    }

    // Migration 022: add base_branch column to worktrees.
    if version < 22 {
        conn.execute_batch(include_str!("migrations/022_worktree_base_branch.sql"))?;
        bump_version(conn, 22)?;
    }

    // Migration 023: add structured_output column to workflow_run_steps.
    if version < 23 {
        conn.execute_batch(include_str!("migrations/023_structured_output.sql"))?;
        bump_version(conn, 23)?;
    }

    // Migration 024: add 'timed_out' to the workflow_run_steps status CHECK constraint.
    // SQLite requires a table swap because ALTER TABLE cannot modify CHECK constraints.
    // PRAGMA foreign_keys = OFF must be done outside a transaction (handled in Rust).
    if version < 24 {
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!(
                "migrations/024_workflow_run_steps_timed_out.sql"
            ))?;
            Ok(())
        })?;
        bump_version(conn, 24)?;
    }

    // Migration 025: add 'workflow' to the workflow_run_steps role CHECK constraint.
    if version < 25 {
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!(
                "migrations/025_workflow_run_steps_workflow_role.sql"
            ))?;
            Ok(())
        })?;
        bump_version(conn, 25)?;
    }

    // Migration 026: add inputs column to workflow_runs for resume support.
    if version < 26 {
        let has_workflow_run_inputs: bool = conn
            .prepare("SELECT inputs FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_workflow_run_inputs {
            conn.execute_batch(include_str!("migrations/026_workflow_run_inputs.sql"))?;
        }
        bump_version(conn, 26)?;
    }

    // Migration 027: make workflow_runs.worktree_id nullable (for ephemeral PR runs),
    // and make agent_runs.worktree_id nullable with FK preserved (for ephemeral PR runs
    // that have no registered worktree).
    if version < 27 {
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!("migrations/027_nullable_worktree_id.sql"))?;
            Ok(())
        })?;
        bump_version(conn, 27)?;
    }

    // Migration 028: drop the merge_queue table (replaced by gh pr merge --auto).
    if version < 28 {
        conn.execute_batch(include_str!("migrations/028_drop_merge_queue.sql"))?;
        bump_version(conn, 28)?;
    }

    // Migration 029: ticket_labels join table.
    if version < 29 {
        conn.execute_batch(include_str!("migrations/029_ticket_labels.sql"))?;
        bump_version(conn, 29)?;
    }

    // Migration 030: add ticket_id and repo_id to workflow_runs for workflow targets.
    if version < 30 {
        conn.execute_batch(include_str!("migrations/030_workflow_targets.sql"))?;
        bump_version(conn, 30)?;
    }

    // Migration 031: add parent_workflow_run_id to workflow_runs for sub-workflow linking.
    if version < 31 {
        conn.execute_batch(include_str!("migrations/031_workflow_parent_run_id.sql"))?;
        bump_version(conn, 31)?;
    }

    // Migration 032: add token count columns to agent_runs.
    if version < 32 {
        let has_input_tokens: bool = conn
            .prepare("SELECT input_tokens FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_input_tokens {
            conn.execute_batch(include_str!("migrations/032_agent_run_token_counts.sql"))?;
        }
        bump_version(conn, 32)?;
    }

    // Migration 033: add target_label column to workflow_runs.
    if version < 33 {
        let has_target_label: bool = conn
            .prepare("SELECT target_label FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_target_label {
            conn.execute_batch(include_str!("migrations/033_workflow_target_label.sql"))?;
        }
        bump_version(conn, 33)?;
    }

    // Migration 034: add bot_name column to agent_runs.
    if version < 34 {
        let has_bot_name: bool = conn
            .prepare("SELECT bot_name FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_bot_name {
            conn.execute_batch(include_str!("migrations/034_agent_run_bot_name.sql"))?;
        }
        bump_version(conn, 34)?;
    }

    // Migration 035: add default_bot_name column to workflow_runs.
    if version < 35 {
        let has_wf_default_bot_name: bool = conn
            .prepare("SELECT default_bot_name FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_wf_default_bot_name {
            conn.execute_batch(include_str!(
                "migrations/035_workflow_run_default_bot_name.sql"
            ))?;
        }
        bump_version(conn, 35)?;
    }

    // Migration 036: drop source_type CHECK constraint from tickets and repo_issue_sources.
    // SQLite cannot drop CHECK constraints in-place; a table swap is required.
    // PRAGMA foreign_keys = OFF must be set outside a transaction (handled in Rust).
    if version < 36 {
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!("migrations/036_drop_source_type_check.sql"))?;
            Ok(())
        })?;
        bump_version(conn, 36)?;
    }

    // Migration 037: add 'script' to the role CHECK constraint and add output_file column.
    // Requires a table swap (FK constraint). The table swap serves two purposes:
    // (1) add output_file column, (2) update role CHECK to include 'script'.
    // We must run the swap if EITHER is missing (column absent OR constraint stale).
    if version < 37 {
        let has_output_file: bool = conn
            .prepare("SELECT output_file FROM workflow_run_steps LIMIT 0")
            .is_ok();
        let needs_swap = if !has_output_file {
            // Column missing — need the swap if the table exists at all.
            conn.prepare("SELECT 1 FROM workflow_run_steps LIMIT 0")
                .is_ok()
        } else {
            // Column exists — check if the CHECK constraint includes 'script'.
            let has_script_role: bool = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='workflow_run_steps'",
                    [],
                    |row| {
                        let ddl: String = row.get(0)?;
                        Ok(ddl.contains("'script'"))
                    },
                )
                .unwrap_or(false);
            !has_script_role
        };
        if needs_swap {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!("migrations/037_workflow_step_output_file.sql"))?;
                Ok(())
            })?;
        }
        bump_version(conn, 37)?;
    }

    // Migration 038: notification_log table for cross-process dedup.
    if version < 38 {
        conn.execute_batch(include_str!("migrations/038_notification_log.sql"))?;
        bump_version(conn, 38)?;
    }

    // Migration 039: composite index on workflow_run_steps(status, gate_type)
    // for list_all_waiting_gate_steps poll performance.
    // Guard: only create the index if the table exists (it may be absent in
    // minimal test schemas that start at version > 20).
    if version < 39 {
        if table_exists(conn, "workflow_run_steps")? {
            conn.execute_batch(include_str!("migrations/039_idx_steps_status_gate.sql"))?;
        }
        bump_version(conn, 39)?;
    }

    // Migration 040: add iteration column to workflow_runs for loop-based tree filtering.
    let has_wf_run_iteration: bool = conn
        .prepare("SELECT iteration FROM workflow_runs LIMIT 0")
        .is_ok();
    if !has_wf_run_iteration && table_exists(conn, "workflow_runs")? {
        conn.execute_batch(include_str!("migrations/040_workflow_run_iteration.sql"))?;
    }
    if version < 40 {
        bump_version(conn, 40)?;
    }

    // --- Migration 41: workflow_runs.blocked_on ---
    if version < 41 {
        let has_blocked_on: bool = conn
            .prepare("SELECT blocked_on FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_blocked_on && table_exists(conn, "workflow_runs")? {
            conn.execute_batch(include_str!("migrations/041_workflow_run_blocked_on.sql"))?;
        }
        bump_version(conn, 41)?;
    }

    // --- Migration 42: features + feature_tickets tables ---
    if version < 42 {
        conn.execute_batch(include_str!("migrations/042_features.sql"))?;
        bump_version(conn, 42)?;
    }

    // --- Migration 43: index on worktrees(repo_id, base_branch) for feature list subquery ---
    if version < 43 {
        conn.execute_batch(include_str!(
            "migrations/043_idx_worktrees_repo_base_branch.sql"
        ))?;
        bump_version(conn, 43)?;
    }

    if version < 44 {
        conn.execute_batch(include_str!("migrations/044_workflow_run_feature_id.sql"))?;
        bump_version(conn, 44)?;
    }

    if version < 45 {
        // Before dropping the columns, migrate any non-default default_branch values
        // to per-repo .conductor/config.toml so they are not lost.
        migrate_repo_columns_to_config(conn);
        conn.execute_batch(include_str!(
            "migrations/045_drop_repo_model_default_branch.sql"
        ))?;
        bump_version(conn, 45)?;
    }

    // Migration 046: notifications table for in-app notification system.
    if version < 46 {
        conn.execute_batch(include_str!("migrations/046_notifications.sql"))?;
        bump_version(conn, 46)?;
    }

    // Migration 047: widen trigger CHECK to include 'hook'.
    // SQLite cannot alter CHECK constraints in-place; a table swap is required.
    // Also recreates indexes dropped by the table swap (ticket, repo, parent_wf).
    if version < 47 {
        // Guard: check if the trigger CHECK already includes 'hook' by inspecting
        // the table schema DDL.
        let schema_sql: String = conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='workflow_runs'",
            [],
            |row| row.get(0),
        )?;
        let needs_table_swap =
            !schema_sql.contains("'hook'") || schema_sql.contains("triggered_by_hook");
        if needs_table_swap {
            // Either the CHECK is missing 'hook' or the old `triggered_by_hook`
            // column still exists — both require a full table swap.
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!("migrations/047_workflow_run_hooks.sql"))?;
                Ok(())
            })?;
        } else {
            // Table is up-to-date — just ensure indexes exist (idempotent).
            conn.execute_batch(include_str!("migrations/047_workflow_runs_indexes.sql"))?;
        }
        bump_version(conn, 47)?;
    }

    if version < 48 {
        conn.execute_batch(include_str!(
            "migrations/048_backfill_workflow_run_repo_id.sql"
        ))?;
        bump_version(conn, 48)?;
    }

    if version < 49 {
        conn.execute_batch(include_str!("migrations/049_feature_last_commit_at.sql"))?;
        bump_version(conn, 49)?;
    }

    if version < 50 {
        // Only ALTER if feedback_requests table exists (created in migration 18).
        let has_table: bool = conn
            .prepare("SELECT 1 FROM feedback_requests LIMIT 0")
            .is_ok();
        if has_table {
            let has_col: bool = conn
                .prepare("SELECT feedback_type FROM feedback_requests LIMIT 0")
                .is_ok();
            if !has_col {
                conn.execute_batch(include_str!("migrations/050_feedback_type_and_timeout.sql"))?;
            }
        }
        bump_version(conn, 50)?;
    }

    // Migration 051: add repo_id column to agent_runs for repo-scoped agents.
    if version < 51 {
        let has_repo_id: bool = conn
            .prepare("SELECT repo_id FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_repo_id {
            conn.execute_batch(include_str!("migrations/051_agent_run_repo_id.sql"))?;
        }
        bump_version(conn, 51)?;
    }

    // Migration 052: create push_subscriptions table for PWA push notifications.
    if version < 52 {
        let has_table: bool = conn
            .prepare("SELECT 1 FROM push_subscriptions LIMIT 0")
            .is_ok();
        if !has_table {
            conn.execute_batch(include_str!("migrations/052_push_subscriptions.sql"))?;
        }
        bump_version(conn, 52)?;
    }

    // Migration 053: covering index on agent_runs(worktree_id, started_at) to
    // speed up the latest-run-per-worktree subquery in list_all_with_status().
    if version < 53 {
        conn.execute_batch(include_str!(
            "migrations/053_idx_agent_runs_worktree_started.sql"
        ))?;
        bump_version(conn, 53)?;
    }

    // Migration 054: add workflow column to tickets table for routing overrides.
    if version < 54 {
        conn.execute_batch(include_str!("migrations/054_ticket_workflow.sql"))?;
        bump_version(conn, 54)?;
    }

    // Migration 055: add agent_map column to tickets table for pre-resolved agent assignments.
    if version < 55 {
        conn.execute_batch(include_str!("migrations/055_ticket_agent_map.sql"))?;
        bump_version(conn, 55)?;
    }

    // Migration 056: add gate_options and gate_selections columns to
    // workflow_run_steps for dynamic multi-select gate support.
    if version < 56 {
        conn.execute_batch(include_str!("migrations/056_gate_options.sql"))?;
        bump_version(conn, 56)?;
    }

    // Migration 057: backfill target_label for workflow_runs that have a
    // worktree_id but a NULL or empty target_label (pre-033 rows and TUI
    // race condition where cache hadn't refreshed after worktree creation).
    if version < 57 {
        conn.execute_batch(include_str!(
            "migrations/057_backfill_workflow_run_target_label.sql"
        ))?;
        bump_version(conn, 57)?;
    }

    // Migration 058: drop the FK constraint on workflow_run_steps.child_run_id
    // so that workflow-type steps can store a workflow_runs.id value (the iOS
    // app needs this for navigation to child workflow run detail views).
    if version < 58 {
        if table_exists(conn, "workflow_run_steps")? {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!(
                    "migrations/058_workflow_step_child_run_id_drop_fk.sql"
                ))?;
                Ok(())
            })?;
        }
        bump_version(conn, 58)?;
    }

    // Migration 059: add 8 aggregated metrics columns to workflow_runs
    // (total_input_tokens, total_output_tokens, total_cache_read_input_tokens,
    //  total_cache_creation_input_tokens, total_turns, total_cost_usd,
    //  total_duration_ms, model). All nullable — no backfill required.
    if version < 59 {
        conn.execute_batch(include_str!("migrations/059_workflow_run_token_usage.sql"))?;
        bump_version(conn, 59)?;
    }

    // Migration 060: create conversations table for repo/worktree-scoped agent chat.
    if version < 60 {
        let has_table: bool = conn.prepare("SELECT 1 FROM conversations LIMIT 0").is_ok();
        if !has_table {
            conn.execute_batch(include_str!("migrations/060_conversations.sql"))?;
        }
        bump_version(conn, 60)?;
    }

    // Migration 061: add conversation_id FK to agent_runs.
    if version < 61 {
        let has_col: bool = conn
            .prepare("SELECT conversation_id FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!(
                "migrations/061_agent_runs_conversation_id.sql"
            ))?;
        }
        bump_version(conn, 61)?;
    }

    // Migration 062: ticket_dependencies join table (RFC 009 prerequisite).
    if version < 62 {
        let has_table: bool = conn
            .prepare("SELECT 1 FROM ticket_dependencies LIMIT 0")
            .is_ok();
        if !has_table {
            conn.execute_batch(include_str!("migrations/062_ticket_dependencies.sql"))?;
        }
        bump_version(conn, 62)?;
    }

    // Migration 063: add dedicated error column to workflow_runs.
    if version < 63 {
        let has_col: bool = conn
            .prepare("SELECT error FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!("migrations/063_workflow_run_error.sql"))?;
        }
        bump_version(conn, 63)?;
    }

    // Migration 064: add subprocess_pid for headless agent tracking (RFC 016).
    if version < 64 {
        let has_col: bool = conn
            .prepare("SELECT subprocess_pid FROM agent_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!("migrations/064_subprocess_pid.sql"))?;
        }
        bump_version(conn, 64)?;
    }

    // Migration 065: add subprocess_pid to workflow_run_steps for script step
    // orphan detection (RFC 016).
    if version < 65 {
        let has_col: bool = conn
            .prepare("SELECT subprocess_pid FROM workflow_run_steps LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!(
                "migrations/065_workflow_step_subprocess_pid.sql"
            ))?;
        }
        bump_version(conn, 65)?;
    }

    // Migration 066: add last_heartbeat column to workflow_runs for the
    // heartbeat-based watchdog (#2041). NULL is handled by COALESCE(last_heartbeat, started_at)
    // in the detection query.
    if version < 66 {
        let has_col: bool = conn
            .prepare("SELECT last_heartbeat FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!(
                "migrations/066_workflow_run_last_heartbeat.sql"
            ))?;
        }
        bump_version(conn, 66)?;
    }

    // Migration 067: add workflow_run_step_fan_out_items table and fan-out counter
    // columns on workflow_run_steps for foreach step type (RFC 010).
    //
    // Guard checks both the new table AND ALL four ALTER TABLE columns.  SQLite's
    // autocommit means CREATE TABLE and individual ALTER TABLEs can succeed or fail
    // independently, leaving any subset of the four columns present.  We handle
    // all partial states:
    //   • neither table nor any column present  → run the full SQL file
    //   • table present, ≥1 column missing      → add only the missing columns
    //   • table and all columns present          → nothing to do
    if version < 67 {
        let has_table: bool = conn
            .prepare("SELECT id FROM workflow_run_step_fan_out_items LIMIT 0")
            .is_ok();
        // Check all four columns — partial failure can leave any subset present.
        let has_total: bool = conn
            .prepare("SELECT fan_out_total FROM workflow_run_steps LIMIT 0")
            .is_ok();
        let has_completed: bool = conn
            .prepare("SELECT fan_out_completed FROM workflow_run_steps LIMIT 0")
            .is_ok();
        let has_failed: bool = conn
            .prepare("SELECT fan_out_failed FROM workflow_run_steps LIMIT 0")
            .is_ok();
        let has_skipped: bool = conn
            .prepare("SELECT fan_out_skipped FROM workflow_run_steps LIMIT 0")
            .is_ok();
        let has_all_cols = has_total && has_completed && has_failed && has_skipped;

        if !has_table && !has_all_cols {
            conn.execute_batch(include_str!(
                "migrations/067_workflow_run_step_fan_out_items.sql"
            ))?;
        } else if has_table && !has_all_cols {
            // Partial failure recovery: table was created but some ALTER TABLEs did
            // not run (or were interrupted mid-batch).  Add only the missing columns
            // so we don't re-add ones that already exist.
            if !has_total {
                conn.execute_batch(
                    "ALTER TABLE workflow_run_steps ADD COLUMN fan_out_total INTEGER;",
                )?;
            }
            if !has_completed {
                conn.execute_batch(
                    "ALTER TABLE workflow_run_steps ADD COLUMN fan_out_completed INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !has_failed {
                conn.execute_batch(
                    "ALTER TABLE workflow_run_steps ADD COLUMN fan_out_failed INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !has_skipped {
                conn.execute_batch(
                    "ALTER TABLE workflow_run_steps ADD COLUMN fan_out_skipped INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
        }
        bump_version(conn, 67)?;
    }

    // Migration 068: add 'foreach' to the role CHECK constraint on workflow_run_steps.
    // foreach.rs inserts rows with role='foreach' but the constraint only allowed
    // ('actor','reviewer','gate','workflow','script'). Uses table-recreation pattern
    // (same as 058) to include all columns from 058, 065, and 067.
    // workflow_run_step_fan_out_items (added in 067) holds an FK to workflow_run_steps,
    // so the DROP+RENAME sequence requires FK enforcement to be disabled first.
    if version < 68 {
        with_foreign_keys_off(conn, || {
            conn.execute_batch(include_str!(
                "migrations/068_workflow_step_foreach_role.sql"
            ))?;
            Ok(())
        })?;
        bump_version(conn, 68)?;
    }

    // Migration 069: add step_error TEXT to workflow_run_steps.
    // Persists schema validation error messages from call steps so they are
    // visible in `run-show` output and the web UI.
    if version < 69 {
        conn.execute_batch(include_str!("migrations/069_workflow_step_error.sql"))?;
        bump_version(conn, 69)?;
    }

    // Migration 070: RFC-018 features — source_type, source_id, tickets_total,
    // tickets_merged; expanded status CHECK; data-migrate active → in_progress.
    //
    // Guarded: only runs when the features table exists AND has a `status` column
    // (i.e. is the real schema from migration 042, not a minimal test stub).
    // Also skips if `source_type` is already present (idempotent against partial failure).
    if version < 70 {
        let has_status_col = conn.prepare("SELECT status FROM features LIMIT 0").is_ok();
        if has_status_col {
            let has_source_type = conn
                .prepare("SELECT source_type FROM features LIMIT 0")
                .is_ok();
            if !has_source_type {
                with_foreign_keys_off(conn, || {
                    conn.execute_batch(include_str!("migrations/070_features_rfc018.sql"))?;
                    Ok(())
                })?;
            }
        }
        bump_version(conn, 70)?;
    }

    // Migration 071: add 'needs_resume' to the workflow_runs.status CHECK constraint.
    // Table-swap required (SQLite cannot ALTER CHECK constraints in-place).
    // Skipped when needs_resume is already in the CHECK (idempotent guard via sqlite_master).
    // Also skipped when workflow_runs is a stub table (migration tests create minimal schemas
    // with nullable parent_run_id; the real table has `parent_run_id TEXT NOT NULL` from
    // migration 047). Intermediate ALTER TABLE migrations add columns like last_heartbeat to
    // stub tables, so column-presence checks are insufficient — we check the DDL directly.
    if version < 71 {
        // Guard: skip the table swap on stub DBs created by migration tests.
        // Stub tables use nullable `parent_run_id TEXT`; the real schema (from
        // migration 047) has `parent_run_id TEXT NOT NULL REFERENCES agent_runs`.
        // We detect the real table by checking for "REFERENCES agent_runs" after
        // "parent_run_id" in the sqlite_master DDL (stubs omit the FK clause).
        // Multi-space alignment in the real DDL is handled by `%` wildcards.
        let workflow_runs_has_full_schema: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_runs' \
                 AND sql LIKE '%parent_run_id%REFERENCES agent_runs%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        let already_migrated: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_runs' AND sql LIKE '%needs_resume%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if workflow_runs_has_full_schema && !already_migrated {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!("migrations/071_workflow_run_needs_resume.sql"))?;
                Ok(())
            })?;
        }
        bump_version(conn, 71)?;
    }

    // Migration 072: Add 'worktree' to the item_type CHECK constraint on
    // workflow_run_step_fan_out_items. SQLite cannot ALTER CHECK constraints
    // in-place, so this uses the table-swap pattern with FK enforcement disabled.
    // Guard skips the swap when the table does not exist (test stubs) or when
    // 'worktree' is already present in the DDL (idempotent).
    if version < 72 {
        // Only run if the table exists AND has the full post-067 schema (child_run_id column).
        // Stub tables created by migration tests may lack these columns.
        let has_full_table = conn
            .prepare("SELECT child_run_id FROM workflow_run_step_fan_out_items LIMIT 0")
            .is_ok();
        if has_full_table {
            let already_has_worktree: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master \
                     WHERE type='table' AND name='workflow_run_step_fan_out_items' \
                     AND sql LIKE '%worktree%'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map(|n| n > 0)
                .unwrap_or_else(|e| {
                    tracing::warn!("migration 72: idempotency check failed, re-running: {e}");
                    false
                });
            if !already_has_worktree {
                with_foreign_keys_off(conn, || {
                    conn.execute_batch(include_str!(
                        "migrations/072_fan_out_item_type_worktree.sql"
                    ))?;
                    Ok(())
                })?;
            }
        }
        bump_version(conn, 72)?;
    }

    if version < 73 {
        let has_feature_id = conn
            .prepare("SELECT feature_id FROM workflow_runs LIMIT 0")
            .is_ok();
        if has_feature_id {
            conn.execute_batch("ALTER TABLE workflow_runs DROP COLUMN feature_id;")?;
        }
        conn.execute_batch(include_str!("migrations/073_drop_features.sql"))?;
        bump_version(conn, 73)?;
    }

    if version < 74 {
        conn.execute_batch(include_str!("migrations/074_drop_notifications.sql"))?;
        bump_version(conn, 74)?;
    }

    // Migration 075: add dismissed column to workflow_runs for soft-dismiss feature.
    if version < 75 {
        let has_col: bool = conn
            .prepare("SELECT dismissed FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!("migrations/075_workflow_run_dismissed.sql"))?;
        }
        bump_version(conn, 75)?;
    }

    // Migration 076: add runtime column to agent_runs (RFC 007 AgentRuntime trait).
    if version < 76 {
        let table_exists: bool = conn.prepare("SELECT 1 FROM agent_runs LIMIT 0").is_ok();
        if table_exists {
            let has_col: bool = conn
                .prepare("SELECT runtime FROM agent_runs LIMIT 0")
                .is_ok();
            if !has_col {
                conn.execute_batch(include_str!("migrations/076_agent_runs_runtime.sql"))?;
            }
        }
        bump_version(conn, 76)?;
    }

    // Migration 077: add runtime_overrides column to repos (RFC 007 per-repo runtime config).
    if version < 77 {
        let table_exists: bool = conn.prepare("SELECT 1 FROM repos LIMIT 0").is_ok();
        if table_exists {
            let has_col: bool = conn
                .prepare("SELECT runtime_overrides FROM repos LIMIT 0")
                .is_ok();
            if !has_col {
                conn.execute_batch(include_str!("migrations/077_repos_runtime_overrides.sql"))?;
            }
        }
        bump_version(conn, 77)?;
    }

    // Migration 078: drop tmux_window column from agent_runs (CliRuntime no longer uses tmux).
    if version < 78 {
        let table_exists: bool = conn.prepare("SELECT 1 FROM agent_runs LIMIT 0").is_ok();
        if table_exists {
            let has_col: bool = conn
                .prepare("SELECT tmux_window FROM agent_runs LIMIT 0")
                .is_ok();
            if has_col {
                conn.execute_batch(include_str!("migrations/078_drop_tmux_window.sql"))?;
            }
        }
        bump_version(conn, 78)?;
    }

    // Migration 079: add 'cancelling' to the workflow_runs.status CHECK constraint.
    // Uses the table-swap pattern (same as 071). Guard skips when the table is absent
    // or already has 'cancelling' in the DDL (idempotent).
    if version < 79 {
        let workflow_runs_has_full_schema: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_runs' \
                 AND sql LIKE '%parent_run_id%REFERENCES agent_runs%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        let already_migrated: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_runs' AND sql LIKE '%cancelling%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if workflow_runs_has_full_schema && !already_migrated {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!("migrations/079_workflow_run_cancelling.sql"))?;
                Ok(())
            })?;
        }
        bump_version(conn, 79)?;
    }

    // Migration 080: remove 'timed_out' from the workflow_runs.status CHECK constraint.
    // No code path ever writes 'timed_out' to workflow_runs — the gate-step reaper
    // marks only the step (WorkflowStepStatus::TimedOut) and transitions the run to
    // Cancelled. Guard skips when the table is absent or already lacks 'timed_out'.
    if version < 80 {
        let still_has_timed_out: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_runs' AND sql LIKE '%timed_out%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if still_has_timed_out {
            with_foreign_keys_off(conn, || {
                conn.execute_batch(include_str!(
                    "migrations/080_workflow_run_drop_timed_out_status.sql"
                ))?;
                Ok(())
            })?;
        }
        bump_version(conn, 80)?;
    }

    // Migration 081: hoist token / cost / duration columns onto workflow_run_steps.
    // Path X.1 — lets runkon-flow's persistence layer read step metrics without
    // JOINing the conductor-specific agent_runs table. Column-existence guard
    // handles DBs that already have these columns from feature branches.
    //
    // Backfill is split out of the .sql file so partial-schema test setups
    // (missing agent_runs or its token columns) survive the ALTER TABLE step.
    // Both the workflow_run_steps existence check and the agent_runs source-
    // column check are required because some unit tests build minimal fixtures
    // that omit one or both tables.
    if version < 81 {
        let has_workflow_run_steps_table: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='workflow_run_steps'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        let has_step_input_tokens: bool = has_workflow_run_steps_table
            && conn
                .prepare("SELECT input_tokens FROM workflow_run_steps LIMIT 0")
                .is_ok();
        if has_workflow_run_steps_table && !has_step_input_tokens {
            conn.execute_batch(include_str!(
                "migrations/081_workflow_step_token_columns.sql"
            ))?;
        }
        // Backfill from agent_runs only when both tables and the source columns
        // exist. In production migrations always reach here with both present;
        // only synthetic test schemas omit them.
        let agent_runs_has_input_tokens: bool = conn
            .prepare("SELECT input_tokens FROM agent_runs LIMIT 0")
            .is_ok();
        if agent_runs_has_input_tokens {
            conn.execute_batch(
                "UPDATE workflow_run_steps \
                 SET (input_tokens, output_tokens, cache_read_input_tokens, \
                      cache_creation_input_tokens, cost_usd, num_turns, duration_ms) = ( \
                     SELECT ar.input_tokens, ar.output_tokens, ar.cache_read_input_tokens, \
                            ar.cache_creation_input_tokens, ar.cost_usd, ar.num_turns, ar.duration_ms \
                     FROM agent_runs ar \
                     WHERE ar.id = workflow_run_steps.child_run_id) \
                 WHERE child_run_id IS NOT NULL \
                   AND input_tokens IS NULL",
            )?;
        }
        bump_version(conn, 81)?;
    }

    // Migration 082: rename agent_runs.claude_session_id → session_id.
    // Issue #2709 — finishes aligning the conductor-side column with the
    // already-renamed runkon-runtimes RunHandle.session_id field.
    // Column-existence guard handles DBs that already have the new name from
    // feature branches and partial-schema test setups that lack agent_runs.
    if version < 82 {
        let has_agent_runs_table = table_exists(conn, "agent_runs")?;
        // Only rename when the source column actually exists. Some unit tests
        // build minimal agent_runs fixtures with neither the old nor the new
        // column; the rename is a no-op there.
        let has_old_column: bool = has_agent_runs_table
            && conn
                .prepare("SELECT claude_session_id FROM agent_runs LIMIT 0")
                .is_ok();
        let has_new_column: bool = has_agent_runs_table
            && conn
                .prepare("SELECT session_id FROM agent_runs LIMIT 0")
                .is_ok();
        if has_old_column && !has_new_column {
            conn.execute_batch(include_str!("migrations/082_rename_claude_session_id.sql"))?;
        }
        bump_version(conn, 82)?;
    }

    // Migration 083: add workflow_title TEXT column to workflow_runs.
    // Backfills existing rows from json_extract(definition_snapshot, '$.title').
    if version < 83 {
        let has_col: bool = conn
            .prepare("SELECT workflow_title FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!("migrations/083_workflow_run_title.sql"))?;
            // Only backfill if definition_snapshot column exists (some minimal test
            // schemas omit it; the column was added in migration 021).
            let has_snapshot: bool = conn
                .prepare("SELECT definition_snapshot FROM workflow_runs LIMIT 0")
                .is_ok();
            if has_snapshot {
                conn.execute_batch(
                    "UPDATE workflow_runs \
                     SET workflow_title = json_extract(definition_snapshot, '$.title') \
                     WHERE definition_snapshot IS NOT NULL;",
                )?;
            }
        }
        bump_version(conn, 83)?;
    }

    // Migration 084: add lease-based ownership columns to workflow_runs.
    if version < 84 {
        let has_col: bool = conn
            .prepare("SELECT owner_token FROM workflow_runs LIMIT 0")
            .is_ok();
        if !has_col {
            conn.execute_batch(include_str!("migrations/084_workflow_run_lease.sql"))?;
        }
        bump_version(conn, 84)?;
    }

    // Migration 085: index workflow_run_steps(child_run_id) to convert the
    // full table scan in mirror_step_metrics_from_run into a b-tree lookup.
    // Table-existence guard is required because some unit tests build minimal
    // fixtures that omit workflow_run_steps.
    if version < 85 {
        let has_workflow_run_steps_table = table_exists(conn, "workflow_run_steps")?;
        if has_workflow_run_steps_table {
            conn.execute_batch(include_str!(
                "migrations/085_workflow_run_steps_child_run_id_index.sql"
            ))?;
        }
        bump_version(conn, 85)?;
    }

    // Migration 086: add context column to workflow_run_step_fan_out_items so
    // per-item metadata (ticket title, worktree branch, etc.) can be injected
    // into child workflow inputs as {{item.*}} template variables.
    if version < 86 {
        let has_fan_out_items_table = table_exists(conn, "workflow_run_step_fan_out_items")?;
        if has_fan_out_items_table {
            let has_context: bool = conn
                .prepare("SELECT context FROM workflow_run_step_fan_out_items LIMIT 0")
                .is_ok();
            if !has_context {
                conn.execute_batch(include_str!("migrations/086_fan_out_item_context.sql"))?;
            }
        }
        bump_version(conn, 86)?;
    }

    // Migration 087: RFC 021 interactive session tracking (#3157).
    // Rebuilds agent_runs to add 'idle' to the status CHECK plus the nullable
    // columns later RFC 021 tickets (#3155, #3158, #3159, #3160, #3164, #3165)
    // need, and adds feedback_requests.dedup_key with a partial unique index.
    // Triggers on agent_runs (e.g. trg_agent_run_delete_cascade_workflow_runs on
    // DBs that ran the paused release/0.16.0 migration) are captured from
    // sqlite_master before the swap and replayed afterwards, since DROP TABLE
    // drops them. Guards keep partial-schema test fixtures working.
    if version < 87 {
        // Only "no such table/column" means a partial test fixture; any other
        // error (e.g. SQLITE_BUSY) must propagate so the version is not bumped
        // without the swap.
        let can_swap: bool = table_exists(conn, "agent_runs")?
            && match conn.prepare(
                "SELECT id, worktree_id, session_id, prompt, status, result_text, cost_usd, \
                 num_turns, duration_ms, started_at, ended_at, log_file, model, plan, \
                 parent_run_id, input_tokens, output_tokens, cache_read_input_tokens, \
                 cache_creation_input_tokens, bot_name, repo_id, conversation_id, \
                 subprocess_pid, runtime FROM agent_runs LIMIT 0",
            ) {
                Ok(_) => true,
                Err(e) if e.to_string().contains("no such column") => false,
                Err(e) => return Err(e.into()),
            };
        let already_migrated: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='agent_runs' AND sql LIKE '%''idle''%'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)?;
        if can_swap && !already_migrated {
            with_foreign_keys_off(conn, || {
                // Swap and trigger replay share one transaction: a failed replay
                // rolls back the swap, so a retry re-runs both.
                conn.execute_batch("BEGIN IMMEDIATE;")?;
                let body = || -> Result<()> {
                    let triggers: Vec<String> = {
                        let mut stmt = conn.prepare(
                            "SELECT sql FROM sqlite_master \
                             WHERE type='trigger' AND tbl_name='agent_runs' AND sql IS NOT NULL",
                        )?;
                        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                        rows.collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    conn.execute_batch(include_str!("migrations/087_interactive_sessions.sql"))?;
                    for sql in triggers {
                        conn.execute_batch(&sql)?;
                    }
                    Ok(())
                };
                match body() {
                    Ok(()) => {
                        conn.execute_batch("COMMIT;")?;
                        Ok(())
                    }
                    Err(e) => {
                        let _ = conn.execute_batch("ROLLBACK;");
                        Err(e)
                    }
                }
            })?;
        }
        if table_exists(conn, "feedback_requests")? {
            let has_dedup_key: bool = conn
                .prepare("SELECT dedup_key FROM feedback_requests LIMIT 0")
                .is_ok();
            if !has_dedup_key {
                conn.execute_batch("ALTER TABLE feedback_requests ADD COLUMN dedup_key TEXT;")?;
            }
            conn.execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_feedback_requests_dedup_key \
                 ON feedback_requests(dedup_key) WHERE dedup_key IS NOT NULL;",
            )?;
        }
        bump_version(conn, 87)?;
    }

    // Migration 088: index for the `conductor session hook` per-event lookup
    // (`WHERE session_id = ? AND runtime = ? ORDER BY started_at DESC`). A separate
    // step from 087 so databases that already ran 087 get it too.
    if version < 88 {
        if table_exists(conn, "agent_runs")?
            && conn
                .prepare("SELECT session_id, runtime, started_at FROM agent_runs LIMIT 0")
                .is_ok()
        {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_agent_runs_session_runtime \
                 ON agent_runs(session_id, runtime, started_at) WHERE session_id IS NOT NULL;",
            )?;
        }
        bump_version(conn, 88)?;
    }

    // 089: usage_estimated marks token totals that are per-message transcript sums
    // (no cost-state entry yet) rather than the session's exact totals (RFC 021 §9).
    if version < 89 {
        if table_exists(conn, "agent_runs")?
            && conn
                .prepare("SELECT usage_estimated FROM agent_runs LIMIT 0")
                .is_err()
        {
            conn.execute_batch("ALTER TABLE agent_runs ADD COLUMN usage_estimated INTEGER;")?;
        }
        bump_version(conn, 89)?;
    }

    // 090: usage_readings — Claude usage-window readings from agent streams (#3489).
    if version < 90 {
        conn.execute_batch(include_str!("migrations/090_usage_readings.sql"))?;
        bump_version(conn, 90)?;
    }

    // 091: workflow_runs.usage_admission — the usage admission decision recorded on a run (#3491).
    if version < 91 {
        if table_exists(conn, "workflow_runs")?
            && conn
                .prepare("SELECT usage_admission FROM workflow_runs LIMIT 0")
                .is_err()
        {
            conn.execute_batch(include_str!(
                "migrations/091_workflow_run_usage_admission.sql"
            ))?;
        }
        bump_version(conn, 91)?;
    }

    // 092: workflow_runs.resume_after / resume_waiter_pid / usage_limit_resumes — a run failed by a
    // usage limit and its detached waiter (#3492).
    if version < 92 {
        if table_exists(conn, "workflow_runs")?
            && conn
                .prepare("SELECT resume_after FROM workflow_runs LIMIT 0")
                .is_err()
        {
            conn.execute_batch(include_str!("migrations/092_workflow_run_usage_limit.sql"))?;
        }
        bump_version(conn, 92)?;
    }

    // 093: queue_items — the machine-wide milestone queue (#3494).
    if version < 93 {
        if !table_exists(conn, "queue_items")? {
            conn.execute_batch(include_str!("migrations/093_queue_items.sql"))?;
        }
        bump_version(conn, 93)?;
    }

    // 094: ticket_dependencies.origin — which source wrote each edge (#3522).
    if version < 94 {
        if table_exists(conn, "ticket_dependencies")?
            && conn
                .prepare("SELECT origin FROM ticket_dependencies LIMIT 0")
                .is_err()
        {
            conn.execute_batch(include_str!("migrations/094_ticket_dependency_origin.sql"))?;
        }
        bump_version(conn, 94)?;
    }

    // 095: queue_runner — the milestone queue runner's state (#3495).
    if version < 95 {
        if !table_exists(conn, "queue_runner")? {
            conn.execute_batch(include_str!("migrations/095_queue_runner.sql"))?;
        }
        bump_version(conn, 95)?;
    }

    // 096: queue_items.merge_run_id, sign_off — the queue's merge lane (#3496).
    if version < 96 {
        if table_exists(conn, "queue_items")?
            && conn
                .prepare("SELECT merge_run_id, sign_off FROM queue_items LIMIT 0")
                .is_err()
        {
            conn.execute_batch(include_str!("migrations/096_queue_merge.sql"))?;
        }
        bump_version(conn, 96)?;
    }

    // 097: queue_items.parked_from, parked_on, resume_from_step — parking and retry (#3497).
    if version < 97 {
        if table_exists(conn, "queue_items")?
            && conn
                .prepare("SELECT parked_from, parked_on, resume_from_step FROM queue_items LIMIT 0")
                .is_err()
        {
            conn.execute_batch(include_str!("migrations/097_queue_park_retry.sql"))?;
        }
        bump_version(conn, 97)?;
    }

    // 098: workflow_runs.pipeline_base_version, pipeline_base_sha256, pipeline_overrides —
    // the pipeline base a run resolved (#3543).
    if version < 98 {
        if table_exists(conn, "workflow_runs")? {
            // Add only the columns still missing, so a database an earlier build left with
            // some of them recovers; the transaction rolls back on error.
            let tx = conn.unchecked_transaction()?;
            add_columns_if_missing(
                &tx,
                "workflow_runs",
                &[
                    ("pipeline_base_version", "TEXT"),
                    ("pipeline_base_sha256", "TEXT"),
                    ("pipeline_overrides", "TEXT"),
                ],
            )?;
            tx.commit()?;
        }
        bump_version(conn, 98)?;
    }

    // 099: widen workflow_runs.status and workflow_run_steps.status to admit 'stopped', and
    // workflow_run_steps.role to admit 'loop' (#3747). runkon 0.15.0-alpha writes a run or
    // step that stopped on purpose as `stopped`, and a loop that leaves on its cost ceiling
    // with `on_max_cost = continue` records a `loop` step row. runkon's own v3 rebuild only
    // touches tables holding its exact DDL, so conductor widens its tables here. The stored
    // CREATE SQL is edited in place, so host columns, indexes and triggers are kept.
    if version < 99 {
        widen_check_in(
            conn,
            "workflow_runs",
            &[("status", "stopped")],
            "workflow_runs.status (#3747)",
        )?;
        widen_check_in(
            conn,
            "workflow_run_steps",
            &[("status", "stopped"), ("role", "loop")],
            "workflow_run_steps.status and role (#3747)",
        )?;
        bump_version(conn, 99)?;
    }

    // 100: queue_items.state admits 'closed', and queue_items.already_fixed holds what the run
    // found when its plan said the ticket is already fixed on the base (#3891). A closed item
    // was closed as already fixed: finished, with no PR merged.
    if version < 100 {
        if table_exists(conn, "queue_items")? {
            widen_check_in(
                conn,
                "queue_items",
                &[("state", "closed")],
                "queue_items.state (#3891)",
            )?;
            if !column_exists(conn, "queue_items", "already_fixed")? {
                conn.execute_batch(include_str!("migrations/100_queue_already_fixed.sql"))?;
            }
        }
        bump_version(conn, 100)?;
    }

    // 101: queue_items.after_* record a retry that waits for another item to merge, and
    // queue_items.fixing_* a failed item marked as being fixed (#3877). Each column is added
    // only when it is missing, so a half-applied run finishes.
    if version < 101 {
        if table_exists(conn, "queue_items")? {
            add_missing_columns(
                conn,
                "queue_items",
                include_str!("migrations/101_queue_retry_after.sql"),
            )?;
        }
        bump_version(conn, 101)?;
    }

    // 102: ticket_checks holds the queue's ready check verdict per ticket, and
    // queue_items.check_* each item's check (#3872). Each column is added only when it is
    // missing, so a half-applied run finishes.
    if version < 102 {
        let sql = include_str!("migrations/102_queue_ticket_check.sql");
        if table_exists(conn, "tickets")? {
            let create = sql
                .split(';')
                .find(|s| s.contains("CREATE TABLE"))
                .expect("102 creates ticket_checks");
            conn.execute_batch(&format!("{create};"))?;
        }
        if table_exists(conn, "queue_items")? {
            add_missing_columns(conn, "queue_items", sql)?;
        }
        bump_version(conn, 102)?;
    }

    // 103: queue_items.hold_* record a hold on an item's merge until another item is done, and
    // why a hold ended (#3933). Each column is added only when it is missing, so a half-applied
    // run finishes.
    if version < 103 {
        if table_exists(conn, "queue_items")? {
            add_missing_columns(
                conn,
                "queue_items",
                include_str!("migrations/103_queue_hold.sql"),
            )?;
        }
        bump_version(conn, 103)?;
    }

    // 104: workflow_runs gets a finished run's cost, working time and percentiles, and
    // workflow_run_waits holds the waits no step row shows (#4009). Fills in the runs of the
    // last 30 days. One transaction that checks the version again, so a second process that
    // opens the database meanwhile doesn't repeat the work. The table, the indexes and the
    // backfill need columns that only a partial schema (in a test) lacks.
    if version < 104 {
        let tx = crate::db_base::immediate(conn)?;
        if read_schema_version(&tx)? < 104 {
            if table_exists(&tx, "workflow_runs")? {
                let sql = include_str!("migrations/104_workflow_run_figures.sql");
                add_missing_columns(&tx, "workflow_runs", sql)?;
                let mut complete = true;
                for column in [
                    "workflow_name",
                    "parent_workflow_run_id",
                    "status",
                    "dry_run",
                    "started_at",
                    "ended_at",
                ] {
                    complete &= column_exists(&tx, "workflow_runs", column)?;
                }
                if complete {
                    let creates: Vec<&str> = sql
                        .lines()
                        .filter(|l| !l.starts_with("ALTER TABLE"))
                        .collect();
                    let mut creates = creates.join("\n");
                    // A table that migration 110 rebuilt has its own columns and indexes.
                    if column_exists(&tx, "workflow_run_waits", "run_id")? {
                        creates = without_old_shape_parts(&creates);
                    }
                    tx.execute_batch(&creates)?;
                    (steps.backfill_run_figures)(&tx, Utc::now())?;
                }
            }
            bump_version(&tx, 104)?;
        }
        tx.commit()?;
    }

    // 105: step_delay_reports holds which slow and stalled steps `queue wait` has reported
    // (#4003). Only a partial schema (in a test) lacks the steps table.
    if version < 105 {
        if table_exists(conn, "workflow_run_steps")? {
            conn.execute_batch(include_str!("migrations/105_step_delay_reports.sql"))?;
        }
        bump_version(conn, 105)?;
    }

    // 106: which workflow runs use which pool, the sizes of the pools made for that, and the
    // pool each run keeps (#4086). One transaction that checks the version again, as 104.
    if version < 106 {
        let tx = crate::db_base::immediate(conn)?;
        if read_schema_version(&tx)? < 106 {
            let sql = include_str!("migrations/106_pool_assignments.sql");
            let creates: Vec<&str> = sql
                .lines()
                .filter(|l| !l.starts_with("ALTER TABLE"))
                .collect();
            tx.execute_batch(&creates.join("\n"))?;
            if table_exists(&tx, "workflow_runs")? {
                add_missing_columns(&tx, "workflow_runs", sql)?;
            }
            bump_version(&tx, 106)?;
        }
        tx.commit()?;
    }

    Ok(())
}

/// Run each `ALTER TABLE <table> ADD COLUMN <column> ...` line of a migration's `sql` whose
/// column `table` doesn't have yet, so a half-applied migration finishes.
fn add_missing_columns(conn: &Connection, table: &str, sql: &str) -> Result<()> {
    for statement in sql.lines().filter(|l| l.starts_with("ALTER TABLE")) {
        let column = statement
            .split_whitespace()
            .nth(5)
            .expect("a migration adds columns as `ALTER TABLE t ADD COLUMN c TYPE`");
        if !column_exists(conn, table, column)? {
            conn.execute_batch(statement)?;
        }
    }
    Ok(())
}

/// Find the `IN (...)` list of a `CHECK (<column> IN (...))` constraint in `sql` and
/// return the byte offset of its closing `)` plus the list's text. Whitespace between
/// the tokens may vary (a database migrated through older releases keeps the DDL it
/// was written with), and the column name must match as a whole word.
fn find_check_in_list<'a>(sql: &'a str, column: &str) -> Option<(usize, &'a str)> {
    let lower = sql.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut from = 0;
    while let Some(pos) = lower[from..].find("check") {
        let start = from + pos;
        from = start + 5;
        let mut i = skip_ws(start + 5);
        if bytes.get(i) != Some(&b'(') {
            continue;
        }
        i = skip_ws(i + 1);
        if !lower[i..].starts_with(column) {
            continue;
        }
        i += column.len();
        if bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            continue;
        }
        i = skip_ws(i);
        if !lower[i..].starts_with("in") {
            continue;
        }
        i = skip_ws(i + 2);
        if bytes.get(i) != Some(&b'(') {
            continue;
        }
        let list_start = i + 1;
        let close = list_start + lower[list_start..].find(')')?;
        return Some((close, &sql[list_start..close]));
    }
    None
}

/// Return `sql` with `'value'` appended to the `CHECK (<column> IN (...))` list, or
/// `None` when the list already holds it or the table has no such CHECK (a partial
/// test schema, which admits any value already).
fn add_to_check_in(sql: &str, column: &str, value: &str) -> Option<String> {
    let (close, list) = find_check_in_list(sql, column)?;
    if list.contains(&format!("'{value}'")) {
        return None;
    }
    Some(format!("{},'{value}'{}", &sql[..close], &sql[close..]))
}

/// Rebuild `table` from its stored CREATE SQL with each `(column, value)` added to that
/// column's `CHECK (... IN (...))` list. Does nothing when the table is missing or has
/// no such CHECK (partial test schemas) or every value is already admitted, so a re-run
/// is a no-op.
///
/// The rebuild runs with foreign keys off and `legacy_alter_table` on, so the RENAME
/// doesn't re-parse triggers and views elsewhere that name `table` while it is briefly
/// absent, and other tables' foreign keys keep pointing at it by name. The table's own
/// indexes and triggers are read from `sqlite_master` first and replayed afterwards,
/// and a rebuild that adds a foreign key violation is rolled back.
fn widen_check_in(
    conn: &Connection,
    table: &str,
    additions: &[(&str, &str)],
    what: &str,
) -> Result<()> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let mut new_sql = stored.clone();
    let mut changed = false;
    for (column, value) in additions {
        if let Some(widened) = add_to_check_in(&new_sql, column, value) {
            new_sql = widened;
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let new_table = format!("{table}_new");
    let header = new_sql.find(table).ok_or_else(|| {
        ConductorError::Schema(format!("{table} CREATE statement has no table name"))
    })?;
    let new_sql = format!(
        "{}{new_table}{}",
        &new_sql[..header],
        &new_sql[header + table.len()..]
    );

    with_rebuild_pragmas(conn, || {
        let tx = conn.unchecked_transaction()?;
        // Violations that predate the rebuild are left alone; only new ones fail it.
        let before = foreign_key_violations(&tx)?;
        rebuild_table_in(&tx, table, &new_sql, &[], |_| Ok(None), |_| Ok(()))?;
        reject_new_fk_violations(&tx, before, &format!("widening {what}"))?;
        tx.commit()?;
        Ok(())
    })
}

/// Run all schema migrations in compatibility mode.
///
/// Identical to [`run`] except that a DB schema version *ahead* of this binary
/// (`version > LATEST_SCHEMA_VERSION`) emits a [`tracing::warn!`] and returns
/// `Ok(())` instead of a hard error. A newer schema of a runkon store is a warning too, and
/// conductor's own migrations still run.
///
/// # Safety
/// Compat mode is safe only for **additive** migrations (ADD COLUMN, CREATE
/// TABLE, ALTER TABLE ADD). If a future migration drops or renames a column
/// that this binary actively queries, compat mode will produce silent data
/// corruption rather than a clear error. This must be revisited before any
/// destructive migration is shipped.
///
/// Migration 107 drops tables (#4033) and is safe for 0.35 in this mode: 0.35 reads them only to
/// move the queue, which it doesn't do on a newer schema.
pub fn run_compat(conn: &Connection, steps: MigrationSteps) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _conductor_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;

    let version = read_schema_version(conn)?;

    if version > LATEST_SCHEMA_VERSION as i64 {
        tracing::warn!(
            db_version = version,
            binary_version = LATEST_SCHEMA_VERSION,
            "DB schema is newer than this binary (db={}, binary={}); running in compatibility \
             mode. Safe only for additive migrations.",
            version,
            LATEST_SCHEMA_VERSION,
        );
        return Ok(());
    }

    if let Some(message) = newer_runkon_schema(conn)? {
        // Its queue can't be opened; everything else can. A newer runkon-flow schema is left as
        // it is: the flow step skips it.
        tracing::warn!("{message}; running in compatibility mode");
        return run_own(conn, steps);
    }

    // The normal migration path.
    run(conn, steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::{run, run_compat, run_own_with, run_to_106};
    use rusqlite::Connection;

    /// Verifies that migration 027 preserves existing rows in `workflow_runs` and
    /// `agent_runs` when re-creating the tables to make `worktree_id` nullable.
    ///
    /// Sets up the schema as it exists at version 26 (NOT NULL worktree_id),
    /// inserts test rows, applies migration 027, then asserts the rows survived.
    #[test]
    fn test_migration_027_preserves_existing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        // Disable FK enforcement while building the simplified pre-027 schema.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Build the minimal schema matching version 26.  The column order must
        // exactly match what migration 027 does with `INSERT … SELECT *`.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE repos (
                id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE,
                local_path TEXT NOT NULL, remote_url TEXT NOT NULL,
                default_branch TEXT NOT NULL, workspace_dir TEXT NOT NULL,
                created_at TEXT NOT NULL, model TEXT
            );
            CREATE TABLE worktrees (
                id TEXT PRIMARY KEY, repo_id TEXT NOT NULL,
                slug TEXT NOT NULL, branch TEXT NOT NULL, path TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL,
                base_branch TEXT NOT NULL DEFAULT 'main'
            );
            CREATE TABLE repo_issue_sources (
                id          TEXT PRIMARY KEY,
                repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                source_type TEXT NOT NULL CHECK (source_type IN ('github', 'jira')),
                config_json TEXT NOT NULL
            );
            CREATE TABLE tickets (
                id TEXT PRIMARY KEY, repo_id TEXT NOT NULL,
                source_type TEXT NOT NULL, source_id TEXT NOT NULL,
                title TEXT NOT NULL, body TEXT, url TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'open', priority TEXT,
                labels TEXT, assignee TEXT, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            -- agent_runs at version 26: worktree_id NOT NULL, columns in order
            CREATE TABLE agent_runs (
                id                TEXT PRIMARY KEY,
                worktree_id       TEXT NOT NULL,
                claude_session_id TEXT,
                prompt            TEXT NOT NULL,
                status            TEXT NOT NULL DEFAULT 'running',
                result_text       TEXT,
                cost_usd          REAL,
                num_turns         INTEGER,
                duration_ms       INTEGER,
                started_at        TEXT NOT NULL,
                ended_at          TEXT,
                tmux_window       TEXT,
                log_file          TEXT,
                model             TEXT,
                plan              TEXT,
                parent_run_id     TEXT
            );
            -- workflow_runs at version 26: worktree_id NOT NULL, columns in order
            CREATE TABLE workflow_runs (
                id                  TEXT PRIMARY KEY,
                workflow_name       TEXT NOT NULL,
                worktree_id         TEXT NOT NULL,
                parent_run_id       TEXT NOT NULL,
                status              TEXT NOT NULL DEFAULT 'pending',
                dry_run             INTEGER NOT NULL DEFAULT 0,
                trigger             TEXT NOT NULL DEFAULT 'manual',
                started_at          TEXT NOT NULL,
                ended_at            TEXT,
                result_summary      TEXT,
                definition_snapshot TEXT,
                inputs              TEXT
            );
            -- workflow_run_steps at version 26: columns from migrations 020, 021, 023.
            -- Migration 037 does a table swap, so this minimal form is intentional.
            CREATE TABLE workflow_run_steps (
                id                TEXT PRIMARY KEY,
                workflow_run_id   TEXT NOT NULL,
                step_name         TEXT NOT NULL,
                role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate')),
                can_commit        INTEGER NOT NULL DEFAULT 0,
                condition_expr    TEXT,
                status            TEXT NOT NULL DEFAULT 'pending',
                child_run_id      TEXT,
                position          INTEGER NOT NULL DEFAULT 0,
                started_at        TEXT,
                ended_at          TEXT,
                result_text       TEXT,
                condition_met     INTEGER,
                iteration         INTEGER NOT NULL DEFAULT 0,
                parallel_group_id TEXT,
                context_out       TEXT,
                markers_out       TEXT,
                retry_count       INTEGER NOT NULL DEFAULT 0,
                gate_type         TEXT,
                gate_prompt       TEXT,
                gate_timeout      TEXT,
                gate_approved_by  TEXT,
                gate_approved_at  TEXT,
                gate_feedback     TEXT,
                structured_output TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_run ON workflow_run_steps(workflow_run_id);
            INSERT INTO _conductor_meta VALUES ('schema_version', '26');
            INSERT INTO repos VALUES ('r1', 'test-repo', '/tmp/repo',
                'https://github.com/test/repo.git', 'main', '/tmp/ws', '2024-01-01T00:00:00Z', NULL);
            INSERT INTO worktrees VALUES ('w1', 'r1', 'feat-test', 'feat/test',
                '/tmp/ws/feat-test', 'active', '2024-01-01T00:00:00Z', 'main');
            INSERT INTO agent_runs (id, worktree_id, prompt, started_at)
                VALUES ('ar1', 'w1', 'workflow', '2024-01-01T00:00:00Z');
            INSERT INTO workflow_runs (id, workflow_name, worktree_id, parent_run_id,
                status, dry_run, trigger, started_at)
                VALUES ('wfr1', 'my-flow', 'w1', 'ar1',
                        'completed', 0, 'manual', '2024-01-01T00:00:00Z');",
        )
        .unwrap();

        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Apply migration 027 (the only pending migration given version = 26).
        run(&conn).unwrap();

        // The original workflow_runs row must survive the table recreation.
        let (name, wt_id): (String, Option<String>) = conn
            .query_row(
                "SELECT workflow_name, worktree_id FROM workflow_runs WHERE id = 'wfr1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("workflow_runs row must survive migration 027");
        assert_eq!(name, "my-flow");
        assert_eq!(wt_id.as_deref(), Some("w1"));

        // The original agent_runs row must also survive.
        let ar_wt_id: Option<String> = conn
            .query_row(
                "SELECT worktree_id FROM agent_runs WHERE id = 'ar1'",
                [],
                |row| row.get(0),
            )
            .expect("agent_runs row must survive migration 027");
        assert_eq!(ar_wt_id.as_deref(), Some("w1"));

        // After migration 027, worktree_id is nullable — a NULL insert must succeed.
        conn.execute(
            "INSERT INTO agent_runs (id, prompt, started_at) \
             VALUES ('ar2', 'ephemeral', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("agent_runs must accept NULL worktree_id after migration 027");

        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, worktree_id, parent_run_id, status, dry_run, trigger, started_at) \
             VALUES ('wfr2', 'eph-flow', NULL, 'ar2', 'running', 0, 'manual', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("workflow_runs must accept NULL worktree_id after migration 027");

        let null_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_runs WHERE worktree_id IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(null_count, 1);
    }

    /// Verifies that `with_foreign_keys_off` restores FK enforcement even when
    /// the closure returns an error.
    #[test]
    fn test_foreign_keys_restored_on_migration_error() {
        let conn = Connection::open_in_memory().unwrap();

        // Enable FK enforcement before the call.
        conn.pragma_update(None, "foreign_keys", "on").unwrap();

        // Call with a closure that always fails.
        let result = with_foreign_keys_off(&conn, || {
            Err(crate::error::ConductorError::Git(
                crate::error::SubprocessFailure::from_message(
                    "test",
                    "simulated migration error".to_string(),
                ),
            ))
        });
        assert!(result.is_err(), "helper must propagate the closure error");

        // FK pragma must be restored to ON despite the error.
        let fk_on: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(
            fk_on, 1,
            "foreign_keys pragma must be restored to ON after closure error"
        );
    }

    #[test]
    fn test_migrate_repo_columns_to_config_writes_files() {
        use crate::config::RepoConfig;

        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        let conn = Connection::open_in_memory().unwrap();
        // Create a minimal repos table with the old columns still present.
        conn.execute_batch(
            "CREATE TABLE repos (
                id TEXT PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE,
                local_path TEXT NOT NULL,
                remote_url TEXT NOT NULL,
                default_branch TEXT NOT NULL DEFAULT 'main',
                workspace_dir TEXT NOT NULL,
                created_at TEXT NOT NULL,
                model TEXT
            );",
        )
        .unwrap();

        // Repo 1: custom default_branch and model — both should be migrated.
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, default_branch, workspace_dir, created_at, model)
             VALUES ('r1', 'repo1', ?1, 'https://x/r1.git', 'develop', '/ws/repo1', '2025-01-01T00:00:00Z', 'opus')",
            rusqlite::params![dir1.path().to_str().unwrap()],
        )
        .unwrap();

        // Repo 2: default values — should be skipped (no config file created).
        conn.execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, default_branch, workspace_dir, created_at, model)
             VALUES ('r2', 'repo2', ?1, 'https://x/r2.git', 'main', '/ws/repo2', '2025-01-01T00:00:00Z', NULL)",
            rusqlite::params![dir2.path().to_str().unwrap()],
        )
        .unwrap();

        migrate_repo_columns_to_config(&conn);

        // Repo 1 should have a .conductor/config.toml with the migrated values.
        let rc1 = RepoConfig::load(dir1.path()).unwrap();
        assert_eq!(rc1.defaults.default_branch.as_deref(), Some("develop"));
        assert_eq!(rc1.defaults.model.as_deref(), Some("opus"));

        // Repo 2 should NOT have a config file (all defaults — nothing to migrate).
        assert!(
            !dir2.path().join(".conductor").join("config.toml").exists(),
            "repo with default values should not get a config file"
        );
    }

    #[test]
    fn test_migrate_repo_columns_to_config_no_columns() {
        // If columns are already gone, migration should be a no-op.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE repos (
                id TEXT PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE,
                local_path TEXT NOT NULL,
                remote_url TEXT NOT NULL,
                workspace_dir TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )
        .unwrap();

        // Should not panic.
        migrate_repo_columns_to_config(&conn);
    }

    // -----------------------------------------------------------------------
    // Migration 047 tests
    // -----------------------------------------------------------------------

    /// Helper: create a minimal v46 schema with the given `workflow_runs` DDL.
    /// Returns a connection positioned at version 46, ready for migration 047.
    fn setup_v46_schema(conn: &Connection, workflow_runs_ddl: &str) {
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE repos (
                 id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE,
                 local_path TEXT NOT NULL, remote_url TEXT NOT NULL,
                 workspace_dir TEXT NOT NULL, created_at TEXT NOT NULL
             );
             CREATE TABLE worktrees (
                 id TEXT PRIMARY KEY, repo_id TEXT NOT NULL,
                 slug TEXT NOT NULL, branch TEXT NOT NULL, path TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL,
                 base_branch TEXT NOT NULL DEFAULT 'main'
             );
             CREATE TABLE tickets (
                 id TEXT PRIMARY KEY, repo_id TEXT NOT NULL,
                 source_type TEXT NOT NULL, source_id TEXT NOT NULL,
                 title TEXT NOT NULL, body TEXT, url TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'open', priority TEXT,
                 labels TEXT, assignee TEXT, created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE TABLE agent_runs (
                 id TEXT PRIMARY KEY, worktree_id TEXT,
                 claude_session_id TEXT, prompt TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'running', result_text TEXT,
                 cost_usd REAL, num_turns INTEGER, duration_ms INTEGER,
                 started_at TEXT NOT NULL, ended_at TEXT, tmux_window TEXT,
                 log_file TEXT, model TEXT, plan TEXT, parent_run_id TEXT
             );
             CREATE TABLE features (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL
             );",
        )
        .unwrap();
        conn.execute_batch(workflow_runs_ddl).unwrap();
        // workflow_run_steps as it exists at v46 (all columns up to migration 039).
        conn.execute_batch(
            "CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script')),
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out')),
                 child_run_id      TEXT REFERENCES agent_runs(id) ON DELETE SET NULL,
                 position          INTEGER NOT NULL,
                 started_at        TEXT, ended_at TEXT, result_text TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT, markers_out TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type TEXT, gate_prompt TEXT, gate_timeout TEXT,
                 gate_approved_by TEXT, gate_approved_at TEXT, gate_feedback TEXT,
                 structured_output TEXT, output_file TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_run ON workflow_run_steps(workflow_run_id);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO _conductor_meta VALUES ('schema_version', '46');
             INSERT INTO repos VALUES ('r1', 'test-repo', '/tmp/repo',
                 'https://github.com/test/repo.git', '/tmp/ws', '2024-01-01T00:00:00Z');
             INSERT INTO agent_runs (id, prompt, started_at)
                 VALUES ('ar1', 'workflow', '2024-01-01T00:00:00Z');",
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    }

    #[test]
    fn test_migration_047_table_swap_adds_hook_trigger() {
        // Path 1: table CHECK does not include 'hook' — full table swap required.
        let conn = Connection::open_in_memory().unwrap();
        let old_ddl = "CREATE TABLE workflow_runs (
            id TEXT PRIMARY KEY, workflow_name TEXT NOT NULL,
            worktree_id TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
            parent_run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
            status TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending','running','waiting','completed','failed','cancelled','timed_out')),
            dry_run INTEGER NOT NULL DEFAULT 0,
            trigger TEXT NOT NULL DEFAULT 'manual'
                CHECK (trigger IN ('manual','pr','scheduled')),
            started_at TEXT NOT NULL, ended_at TEXT, result_summary TEXT,
            definition_snapshot TEXT, inputs TEXT,
            ticket_id TEXT REFERENCES tickets(id),
            repo_id TEXT REFERENCES repos(id),
            parent_workflow_run_id TEXT,
            target_label TEXT, default_bot_name TEXT,
            iteration INTEGER NOT NULL DEFAULT 0, blocked_on TEXT,
            feature_id TEXT REFERENCES features(id)
        );
        CREATE INDEX idx_workflow_runs_ticket ON workflow_runs(ticket_id);
        CREATE INDEX idx_workflow_runs_repo ON workflow_runs(repo_id);
        CREATE INDEX idx_workflow_runs_parent_wf ON workflow_runs(parent_workflow_run_id);
        INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, trigger, started_at)
            VALUES ('wfr1', 'my-flow', 'ar1', 'completed', 'manual', '2024-01-01T00:00:00Z');";
        setup_v46_schema(&conn, old_ddl);

        run(&conn).unwrap();

        // 'hook' trigger must now be accepted.
        conn.execute(
            "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, trigger, started_at)
             VALUES ('wfr2', 'hook-flow', 'ar1', 'hook', '2024-01-02T00:00:00Z')",
            [],
        )
        .expect("trigger='hook' should be accepted after migration 047");

        // Original row must survive.
        let name: String = conn
            .query_row(
                "SELECT workflow_name FROM workflow_runs WHERE id = 'wfr1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "my-flow");

        // Indexes must be recreated.
        let idx_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
                 AND name IN ('idx_workflow_runs_ticket','idx_workflow_runs_repo','idx_workflow_runs_parent_workflow_run_id')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 3, "all three indexes must be recreated");
    }

    #[test]
    fn test_migration_047_drops_triggered_by_hook_column() {
        // Path 2: table already has 'hook' CHECK but still has old
        // `triggered_by_hook` column — table swap should drop it.
        let conn = Connection::open_in_memory().unwrap();
        let ddl_with_old_column = "CREATE TABLE workflow_runs (
            id TEXT PRIMARY KEY, workflow_name TEXT NOT NULL,
            worktree_id TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
            parent_run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
            status TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending','running','waiting','completed','failed','cancelled','timed_out')),
            dry_run INTEGER NOT NULL DEFAULT 0,
            trigger TEXT NOT NULL DEFAULT 'manual'
                CHECK (trigger IN ('manual','pr','scheduled','hook')),
            triggered_by_hook INTEGER NOT NULL DEFAULT 0,
            started_at TEXT NOT NULL, ended_at TEXT, result_summary TEXT,
            definition_snapshot TEXT, inputs TEXT,
            ticket_id TEXT REFERENCES tickets(id),
            repo_id TEXT REFERENCES repos(id),
            parent_workflow_run_id TEXT,
            target_label TEXT, default_bot_name TEXT,
            iteration INTEGER NOT NULL DEFAULT 0, blocked_on TEXT,
            feature_id TEXT REFERENCES features(id)
        );
        INSERT INTO workflow_runs (id, workflow_name, parent_run_id, trigger, started_at)
            VALUES ('wfr1', 'old-flow', 'ar1', 'hook', '2024-01-01T00:00:00Z');";
        setup_v46_schema(&conn, ddl_with_old_column);

        run(&conn).unwrap();

        // `triggered_by_hook` column must be gone.
        let schema: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='workflow_runs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !schema.contains("triggered_by_hook"),
            "triggered_by_hook column should be removed"
        );

        // Original row must survive (trigger value preserved).
        let trigger: String = conn
            .query_row(
                "SELECT trigger FROM workflow_runs WHERE id = 'wfr1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(trigger, "hook");
    }

    #[test]
    fn test_migration_047_index_only_when_up_to_date() {
        // Path 3: table is already fully up-to-date (has 'hook' CHECK,
        // no `triggered_by_hook` column) — only indexes should be created.
        let conn = Connection::open_in_memory().unwrap();
        let up_to_date_ddl = "CREATE TABLE workflow_runs (
            id TEXT PRIMARY KEY, workflow_name TEXT NOT NULL,
            worktree_id TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
            parent_run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
            status TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending','running','waiting','completed','failed','cancelled','timed_out')),
            dry_run INTEGER NOT NULL DEFAULT 0,
            trigger TEXT NOT NULL DEFAULT 'manual'
                CHECK (trigger IN ('manual','pr','scheduled','hook')),
            started_at TEXT NOT NULL, ended_at TEXT, result_summary TEXT,
            definition_snapshot TEXT, inputs TEXT,
            ticket_id TEXT REFERENCES tickets(id),
            repo_id TEXT REFERENCES repos(id),
            parent_workflow_run_id TEXT,
            target_label TEXT, default_bot_name TEXT,
            iteration INTEGER NOT NULL DEFAULT 0, blocked_on TEXT,
            feature_id TEXT REFERENCES features(id)
        );
        INSERT INTO workflow_runs (id, workflow_name, parent_run_id, trigger, started_at)
            VALUES ('wfr1', 'ok-flow', 'ar1', 'hook', '2024-01-01T00:00:00Z');";
        setup_v46_schema(&conn, up_to_date_ddl);

        run(&conn).unwrap();

        // Indexes must exist.
        let idx_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
                 AND name IN ('idx_workflow_runs_ticket','idx_workflow_runs_repo','idx_workflow_runs_parent_workflow_run_id')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 3, "indexes must be created in index-only path");

        // Data must be intact (no table swap).
        let name: String = conn
            .query_row(
                "SELECT workflow_name FROM workflow_runs WHERE id = 'wfr1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "ok-flow");
    }

    // -----------------------------------------------------------------------
    // Migration 058 tests
    // -----------------------------------------------------------------------

    /// Verifies that migration 058 preserves existing rows in `workflow_run_steps`
    /// and removes the FK constraint on `child_run_id` so that workflow-type steps
    /// can store a `workflow_runs.id` value (not just `agent_runs.id`).
    #[test]
    fn test_migration_058_preserves_rows_and_drops_fk() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Minimal pre-058 schema: only the tables migration 058 touches.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 worktree_id TEXT,
                 parent_run_id TEXT,
                 status TEXT NOT NULL DEFAULT 'pending',
                 dry_run INTEGER NOT NULL DEFAULT 0,
                 trigger TEXT NOT NULL DEFAULT 'manual',
                 started_at TEXT NOT NULL,
                 ended_at TEXT,
                 result_summary TEXT,
                 definition_snapshot TEXT,
                 inputs TEXT,
                 ticket_id TEXT,
                 repo_id TEXT,
                 parent_workflow_run_id TEXT,
                 target_label TEXT,
                 default_bot_name TEXT,
                 iteration INTEGER NOT NULL DEFAULT 0,
                 blocked_on TEXT,
                 feature_id TEXT,
                 feature_iteration INTEGER,
                 triggered_by TEXT,
                 run_id TEXT
             );
             CREATE TABLE agent_runs (
                 id TEXT PRIMARY KEY,
                 worktree_id TEXT,
                 prompt TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'running',
                 started_at TEXT NOT NULL
             );
             -- workflow_run_steps at v57: child_run_id has FK to agent_runs
             CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script')),
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out')),
                 child_run_id      TEXT REFERENCES agent_runs(id) ON DELETE SET NULL,
                 position          INTEGER NOT NULL,
                 started_at        TEXT,
                 ended_at          TEXT,
                 result_text       TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT,
                 markers_out       TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type         TEXT,
                 gate_prompt       TEXT,
                 gate_timeout      TEXT,
                 gate_approved_by  TEXT,
                 gate_approved_at  TEXT,
                 gate_feedback     TEXT,
                 structured_output TEXT,
                 output_file       TEXT,
                 gate_options      TEXT,
                 gate_selections   TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_run
               ON workflow_run_steps(workflow_run_id);
             INSERT INTO _conductor_meta VALUES ('schema_version', '57');
             INSERT INTO agent_runs (id, prompt, started_at)
                 VALUES ('ar1', 'test', '2024-01-01T00:00:00Z');
             INSERT INTO workflow_runs (id, workflow_name, trigger, started_at)
                 VALUES ('wfr1', 'my-flow', 'manual', '2024-01-01T00:00:00Z'),
                        ('wfr2', 'child-flow', 'manual', '2024-01-01T00:00:00Z');
             INSERT INTO workflow_run_steps
                 (id, workflow_run_id, step_name, role, position, child_run_id)
                 VALUES ('s1', 'wfr1', 'workflow:child-flow', 'workflow', 0, 'ar1');",
        )
        .unwrap();

        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Apply migration 058.
        run(&conn).unwrap();

        // The original step row must survive with child_run_id intact.
        let child_id: Option<String> = conn
            .query_row(
                "SELECT child_run_id FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("step row must survive migration 058");
        assert_eq!(child_id.as_deref(), Some("ar1"));

        // After migration, child_run_id must accept a workflow_runs.id value
        // (the FK to agent_runs has been dropped).
        conn.execute(
            "INSERT INTO workflow_run_steps
             (id, workflow_run_id, step_name, role, position, child_run_id)
             VALUES ('s2', 'wfr1', 'workflow:another', 'workflow', 1, 'wfr2')",
            [],
        )
        .expect("child_run_id must accept a workflow_runs id after migration 058");

        let wf_child_id: Option<String> = conn
            .query_row(
                "SELECT child_run_id FROM workflow_run_steps WHERE id = 's2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(wf_child_id.as_deref(), Some("wfr2"));
    }

    #[test]
    fn test_migration_098_recovers_partially_applied_columns() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        // An earlier build left only the first column behind, at version 97.
        conn.execute_batch(
            "ALTER TABLE workflow_runs DROP COLUMN pipeline_base_sha256;
             ALTER TABLE workflow_runs DROP COLUMN pipeline_overrides;",
        )
        .unwrap();
        bump_version(&conn, 97).unwrap();

        run(&conn).unwrap();

        for column in [
            "pipeline_base_version",
            "pipeline_base_sha256",
            "pipeline_overrides",
        ] {
            assert!(
                column_exists(&conn, "workflow_runs", column).unwrap(),
                "{column}"
            );
        }
    }

    #[test]
    fn supported_schemas_lists_conductor_and_every_runkon_store() {
        let listed: Vec<(&str, &str, i64)> = supported_schemas()
            .into_iter()
            .map(|s| (s.name, s.table, s.version))
            .collect();
        let mut expected = vec![(
            "conductor",
            "_conductor_meta",
            i64::from(LATEST_SCHEMA_VERSION),
        )];
        expected.extend(RUNKON_SCHEMAS);
        assert_eq!(listed, expected);
    }

    #[test]
    fn test_stale_binary_detection() {
        let conn = Connection::open_in_memory().unwrap();
        // Run all migrations normally first.
        run(&conn).unwrap();

        // Simulate a newer binary having migrated the DB further.
        let future_version = LATEST_SCHEMA_VERSION + 1;
        bump_version(&conn, future_version).unwrap();

        // Now run() should detect the stale binary and fail.
        let err = run(&conn).expect_err("should fail with stale binary error");
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("Database schema version ({future_version})")),
            "error should mention the DB version, got: {msg}"
        );
        assert!(
            msg.contains(&format!("this binary supports ({LATEST_SCHEMA_VERSION})")),
            "error should mention the binary version, got: {msg}"
        );
        assert!(
            msg.contains("cargo build"),
            "error should suggest rebuilding, got: {msg}"
        );
    }

    /// Verifies that migration 056 adds `gate_options` and `gate_selections`
    /// columns to `workflow_run_steps` unconditionally.
    ///
    /// Builds a minimal schema positioned at version 55 (with `workflow_run_steps`
    /// as it exists at that point, without the new columns), then runs migration 056
    /// and asserts both columns appear.
    #[test]
    fn test_migration_056_adds_gate_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Minimal schema at v55: only the tables and columns that exist at that
        // version.  workflow_run_steps has the full v46 DDL (output_file included,
        // added by migration 037) but NOT gate_options/gate_selections.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE repos (
                 id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE,
                 local_path TEXT NOT NULL, remote_url TEXT NOT NULL,
                 workspace_dir TEXT NOT NULL, created_at TEXT NOT NULL
             );
             CREATE TABLE worktrees (
                 id TEXT PRIMARY KEY, repo_id TEXT NOT NULL,
                 slug TEXT NOT NULL, branch TEXT NOT NULL, path TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL,
                 base_branch TEXT NOT NULL DEFAULT 'main'
             );
             CREATE TABLE agent_runs (
                 id TEXT PRIMARY KEY, worktree_id TEXT,
                 prompt TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'running',
                 started_at TEXT NOT NULL
             );
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY, workflow_name TEXT NOT NULL,
                 worktree_id TEXT, parent_run_id TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL DEFAULT 'pending',
                 dry_run INTEGER NOT NULL DEFAULT 0,
                 trigger TEXT NOT NULL DEFAULT 'manual',
                 started_at TEXT NOT NULL,
                 target_label TEXT
             );
             -- workflow_run_steps at v55: all columns through migration 039,
             -- but NOT gate_options/gate_selections (added by 056).
             -- Must match the SELECT list used by migration 058's table swap.
             CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL DEFAULT 'actor',
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending',
                 child_run_id      TEXT,
                 position          INTEGER NOT NULL DEFAULT 0,
                 started_at        TEXT,
                 ended_at          TEXT,
                 result_text       TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT,
                 markers_out       TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type         TEXT,
                 gate_prompt       TEXT,
                 gate_timeout      TEXT,
                 gate_approved_by  TEXT,
                 gate_approved_at  TEXT,
                 gate_feedback     TEXT,
                 structured_output TEXT,
                 output_file       TEXT
             );
             INSERT INTO _conductor_meta VALUES ('schema_version', '55');",
        )
        .unwrap();

        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Before migration 056: neither column should exist.
        let col_names: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(workflow_run_steps)")
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(
            !col_names.contains(&"gate_options".to_string()),
            "gate_options must not exist before migration 056"
        );
        assert!(
            !col_names.contains(&"gate_selections".to_string()),
            "gate_selections must not exist before migration 056"
        );

        // Apply migration 056 (and anything beyond, though the DB has no other
        // tables needed by later migrations — they are no-ops for this test's
        // purpose because they touch different tables).
        run(&conn).unwrap();

        // After migration 056: both columns must exist.
        let col_names_after: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(workflow_run_steps)")
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(
            col_names_after.contains(&"gate_options".to_string()),
            "gate_options must exist after migration 056"
        );
        assert!(
            col_names_after.contains(&"gate_selections".to_string()),
            "gate_selections must exist after migration 056"
        );
    }

    // -----------------------------------------------------------------------
    // Migration 062 tests
    // -----------------------------------------------------------------------

    /// Inserts a minimal repo (`r1`) and two tickets (`t1`, `t2`) used by migration 062
    /// fixture tests.
    fn insert_ticket_dependency_fixtures(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at)
             VALUES ('r1', 'repo1', '/tmp/repo', 'https://example.com/repo.git', '/tmp/ws', '2024-01-01T00:00:00Z');
             INSERT INTO tickets (id, repo_id, source_type, source_id, title, url, synced_at)
             VALUES ('t1', 'r1', 'github', '1', 'Ticket 1', 'https://example.com/1', '2024-01-01T00:00:00Z');
             INSERT INTO tickets (id, repo_id, source_type, source_id, title, url, synced_at)
             VALUES ('t2', 'r1', 'github', '2', 'Ticket 2', 'https://example.com/2', '2024-01-01T00:00:00Z');",
        )
        .unwrap();
    }

    /// Verifies that `ticket_dependencies` exists on a fresh DB after all migrations.
    #[test]
    fn test_ticket_dependencies_table_exists() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        // A simple SELECT proves the table exists.
        conn.execute_batch("SELECT 1 FROM ticket_dependencies LIMIT 0")
            .expect("ticket_dependencies table must exist after migration 062");
    }

    /// Verifies that deleting a ticket cascades to its dependency rows.
    #[test]
    fn test_ticket_dependencies_on_delete_cascade() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run(&conn).unwrap();

        // Insert a minimal repo and two tickets.
        insert_ticket_dependency_fixtures(&conn);
        conn.execute_batch(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id) VALUES ('t1', 't2');",
        )
        .unwrap();

        // Confirm the row exists.
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ticket_dependencies WHERE from_ticket_id = 't1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // Delete the blocking ticket — the dependency row must cascade away.
        conn.execute("DELETE FROM tickets WHERE id = 't1'", [])
            .unwrap();

        let count_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ticket_dependencies WHERE from_ticket_id = 't1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count_after, 0,
            "dependency row must be removed on ticket delete"
        );
    }

    /// Verifies that deleting the *target* ticket (to_ticket_id) also cascades.
    #[test]
    fn test_ticket_dependencies_on_delete_cascade_to_ticket() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run(&conn).unwrap();

        insert_ticket_dependency_fixtures(&conn);
        conn.execute_batch(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id) VALUES ('t1', 't2');",
        )
        .unwrap();

        // Delete the target ticket — the dependency row must cascade away.
        conn.execute("DELETE FROM tickets WHERE id = 't2'", [])
            .unwrap();

        let count_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ticket_dependencies WHERE to_ticket_id = 't2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count_after, 0,
            "dependency row must be removed when target ticket is deleted"
        );
    }

    /// Verifies that `dep_type` defaults to `'blocks'` when omitted.
    #[test]
    fn test_ticket_dependencies_dep_type_default() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run(&conn).unwrap();

        insert_ticket_dependency_fixtures(&conn);
        conn.execute_batch(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id) VALUES ('t1', 't2');",
        )
        .unwrap();

        let dep_type: String = conn
            .query_row(
                "SELECT dep_type FROM ticket_dependencies WHERE from_ticket_id = 't1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dep_type, "blocks", "dep_type must default to 'blocks'");
    }

    /// Verifies that inserting an invalid `dep_type` value is rejected.
    #[test]
    fn test_ticket_dependencies_check_constraint() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run(&conn).unwrap();

        insert_ticket_dependency_fixtures(&conn);

        let result = conn.execute(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type)
             VALUES ('t1', 't2', 'invalid_type')",
            [],
        );
        assert!(
            result.is_err(),
            "CHECK constraint must reject invalid dep_type"
        );
    }

    #[test]
    fn test_ticket_dependencies_both_dep_types_for_same_pair() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run(&conn).unwrap();

        insert_ticket_dependency_fixtures(&conn);

        conn.execute_batch(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type)
             VALUES ('t1', 't2', 'blocks');
             INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type)
             VALUES ('t1', 't2', 'parent_of');",
        )
        .expect("both dep_types for the same ticket pair must be storable");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ticket_dependencies WHERE from_ticket_id = 't1' AND to_ticket_id = 't2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2, "both 'blocks' and 'parent_of' rows must coexist");
    }

    /// Verifies that migration 068 adds 'foreach' to the role CHECK constraint
    /// so that foreach.rs can insert rows with role='foreach', and invalid roles
    /// are still rejected.
    ///
    /// FK enforcement is left ON (the default for in-memory connections after
    /// `run()` enables it) so that `with_foreign_keys_off` in the production
    /// migration path is exercised end-to-end.
    #[test]
    fn test_migration_068_foreach_role_accepted() {
        let conn = Connection::open_in_memory().unwrap();
        // Enable FK enforcement so the with_foreign_keys_off wrapper in migration
        // 068 is exercised on the production code path (FK must be disabled to
        // DROP workflow_run_steps while workflow_run_step_fan_out_items references it).
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Minimal pre-068 schema: workflow_run_steps with the old constraint
        // (no 'foreach'), plus the fan_out_* and subprocess_pid columns from 065/067.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 started_at TEXT NOT NULL
             );
             CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script')),
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out')),
                 child_run_id      TEXT,
                 position          INTEGER NOT NULL,
                 started_at        TEXT,
                 ended_at          TEXT,
                 result_text       TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT,
                 markers_out       TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type         TEXT,
                 gate_prompt       TEXT,
                 gate_timeout      TEXT,
                 gate_approved_by  TEXT,
                 gate_approved_at  TEXT,
                 gate_feedback     TEXT,
                 structured_output TEXT,
                 output_file       TEXT,
                 gate_options      TEXT,
                 gate_selections   TEXT,
                 subprocess_pid    INTEGER,
                 fan_out_total     INTEGER,
                 fan_out_completed INTEGER DEFAULT 0,
                 fan_out_failed    INTEGER DEFAULT 0,
                 fan_out_skipped   INTEGER DEFAULT 0
             );
             CREATE TABLE workflow_run_step_fan_out_items (
                 id           TEXT PRIMARY KEY,
                 step_run_id  TEXT NOT NULL REFERENCES workflow_run_steps(id) ON DELETE CASCADE,
                 item_type    TEXT NOT NULL CHECK (item_type IN ('ticket', 'repo', 'workflow_run')),
                 item_id      TEXT NOT NULL,
                 item_ref     TEXT NOT NULL,
                 child_run_id TEXT,
                 status       TEXT NOT NULL DEFAULT 'pending'
                              CHECK (status IN ('pending', 'running', 'completed', 'failed', 'skipped')),
                 dispatched_at TEXT,
                 completed_at  TEXT,
                 UNIQUE (step_run_id, item_type, item_id)
             );
             CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_run
               ON workflow_run_steps(workflow_run_id);
             INSERT INTO _conductor_meta VALUES ('schema_version', '67');
             INSERT INTO workflow_runs (id, workflow_name, started_at)
                 VALUES ('wfr1', 'foreach-flow', '2024-01-01T00:00:00Z');
             INSERT INTO workflow_run_steps
                 (id, workflow_run_id, step_name, role, position)
                 VALUES ('s1', 'wfr1', 'label-ticket', 'actor', 0);",
        )
        .unwrap();

        // Apply migration 068.
        run(&conn).unwrap();

        // role='foreach' must now be accepted.
        conn.execute(
            "INSERT INTO workflow_run_steps
             (id, workflow_run_id, step_name, role, position)
             VALUES ('s2', 'wfr1', 'foreach-step', 'foreach', 1)",
            [],
        )
        .expect("role='foreach' must be accepted after migration 068");

        // Existing row must have survived.
        let role: String = conn
            .query_row(
                "SELECT role FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("existing step row must survive migration 068");
        assert_eq!(role, "actor");

        // Invalid role must still be rejected.
        let err = conn.execute(
            "INSERT INTO workflow_run_steps
             (id, workflow_run_id, step_name, role, position)
             VALUES ('s3', 'wfr1', 'bad-step', 'invalid_role', 2)",
            [],
        );
        assert!(
            err.is_err(),
            "invalid role must still be rejected after migration 068"
        );
    }

    /// Verifies that the COALESCE guards in migration 068's INSERT…SELECT
    /// normalise existing NULL values in fan_out_completed/failed/skipped to 0.
    ///
    /// Before 068 those columns were nullable (INTEGER DEFAULT 0); an existing
    /// row could legally have NULL if it was written by an older code path or
    /// via direct SQL.  Migration 068 declares them NOT NULL DEFAULT 0, so the
    /// COALESCE guards must convert any NULLs before the rename, otherwise the
    /// NOT NULL constraint fires and the migration fails.
    #[test]
    fn test_migration_068_coalesce_guards_normalize_nulls() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Pre-068 schema: fan_out_completed/failed/skipped are nullable (no NOT NULL).
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 started_at TEXT NOT NULL
             );
             CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script')),
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out')),
                 child_run_id      TEXT,
                 position          INTEGER NOT NULL,
                 started_at        TEXT,
                 ended_at          TEXT,
                 result_text       TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT,
                 markers_out       TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type         TEXT,
                 gate_prompt       TEXT,
                 gate_timeout      TEXT,
                 gate_approved_by  TEXT,
                 gate_approved_at  TEXT,
                 gate_feedback     TEXT,
                 structured_output TEXT,
                 output_file       TEXT,
                 gate_options      TEXT,
                 gate_selections   TEXT,
                 subprocess_pid    INTEGER,
                 fan_out_total     INTEGER,
                 fan_out_completed INTEGER,
                 fan_out_failed    INTEGER,
                 fan_out_skipped   INTEGER
             );
             CREATE TABLE workflow_run_step_fan_out_items (
                 id           TEXT PRIMARY KEY,
                 step_run_id  TEXT NOT NULL REFERENCES workflow_run_steps(id) ON DELETE CASCADE,
                 item_type    TEXT NOT NULL CHECK (item_type IN ('ticket', 'repo', 'workflow_run')),
                 item_id      TEXT NOT NULL,
                 item_ref     TEXT NOT NULL,
                 child_run_id TEXT,
                 status       TEXT NOT NULL DEFAULT 'pending'
                              CHECK (status IN ('pending', 'running', 'completed', 'failed', 'skipped')),
                 dispatched_at TEXT,
                 completed_at  TEXT,
                 UNIQUE (step_run_id, item_type, item_id)
             );
             CREATE INDEX IF NOT EXISTS idx_workflow_run_steps_run
               ON workflow_run_steps(workflow_run_id);
             INSERT INTO _conductor_meta VALUES ('schema_version', '67');
             INSERT INTO workflow_runs (id, workflow_name, started_at)
                 VALUES ('wfr1', 'foreach-flow', '2024-01-01T00:00:00Z');",
        )
        .unwrap();

        // Insert a row where fan_out_completed/failed/skipped are explicitly NULL —
        // the scenario the COALESCE guards exist to handle.
        conn.execute(
            "INSERT INTO workflow_run_steps
             (id, workflow_run_id, step_name, role, position,
              fan_out_total, fan_out_completed, fan_out_failed, fan_out_skipped)
             VALUES ('s1', 'wfr1', 'label-ticket', 'actor', 0, 5, NULL, NULL, NULL)",
            [],
        )
        .unwrap();

        // Confirm the NULLs are really there before migration.
        let (completed, failed, skipped): (Option<i64>, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT fan_out_completed, fan_out_failed, fan_out_skipped
                 FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(
            completed.is_none() && failed.is_none() && skipped.is_none(),
            "pre-condition: fan_out columns must be NULL before migration 068"
        );

        // Apply migration 068 — must succeed despite the NULLs.
        run(&conn).unwrap();

        // After migration the NULLs must have been coalesced to 0.
        let (completed, failed, skipped): (i64, i64, i64) = conn
            .query_row(
                "SELECT fan_out_completed, fan_out_failed, fan_out_skipped
                 FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            completed, 0,
            "fan_out_completed NULL must be coalesced to 0"
        );
        assert_eq!(failed, 0, "fan_out_failed NULL must be coalesced to 0");
        assert_eq!(skipped, 0, "fan_out_skipped NULL must be coalesced to 0");

        // fan_out_total (nullable by design) must pass through unchanged.
        let total: Option<i64> = conn
            .query_row(
                "SELECT fan_out_total FROM workflow_run_steps WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(total, Some(5), "fan_out_total must be preserved as-is");
    }

    /// Regression: partial-failure recovery for migration 067 must add ALL four
    /// fan_out columns, not only the first one it checks (`fan_out_total`).
    ///
    /// Simulates the case where a prior run's ALTER TABLE batch was interrupted
    /// after adding `fan_out_total` but before the remaining three columns.
    /// When `run()` is called again it must add the three missing columns so
    /// that migration 068 (which references all four) can succeed.
    #[test]
    fn test_migration_067_partial_failure_recovery_adds_all_missing_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Build the full schema at schema_version = 66 that already has
        // `workflow_run_step_fan_out_items` and `fan_out_total` present —
        // simulating a crash that created the table and added only the first
        // ALTER TABLE column before failing.
        //
        // The schema must include ALL columns referenced by migration 068's
        // INSERT…SELECT so that run() can complete the partial state and then
        // apply 068 without errors.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 started_at TEXT NOT NULL
             );
             CREATE TABLE workflow_run_steps (
                 id                TEXT PRIMARY KEY,
                 workflow_run_id   TEXT NOT NULL,
                 step_name         TEXT NOT NULL,
                 role              TEXT NOT NULL CHECK (role IN ('actor','reviewer','gate','workflow','script')),
                 can_commit        INTEGER NOT NULL DEFAULT 0,
                 condition_expr    TEXT,
                 status            TEXT NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending','running','waiting','completed','failed','skipped','timed_out')),
                 child_run_id      TEXT,
                 position          INTEGER NOT NULL,
                 started_at        TEXT,
                 ended_at          TEXT,
                 result_text       TEXT,
                 condition_met     INTEGER,
                 iteration         INTEGER NOT NULL DEFAULT 0,
                 parallel_group_id TEXT,
                 context_out       TEXT,
                 markers_out       TEXT,
                 retry_count       INTEGER NOT NULL DEFAULT 0,
                 gate_type         TEXT,
                 gate_prompt       TEXT,
                 gate_timeout      TEXT,
                 gate_approved_by  TEXT,
                 gate_approved_at  TEXT,
                 gate_feedback     TEXT,
                 structured_output TEXT,
                 output_file       TEXT,
                 gate_options      TEXT,
                 gate_selections   TEXT,
                 subprocess_pid    INTEGER,
                 fan_out_total     INTEGER
             );
             CREATE TABLE workflow_run_step_fan_out_items (
                 id           TEXT PRIMARY KEY,
                 step_run_id  TEXT NOT NULL,
                 item_type    TEXT NOT NULL,
                 item_id      TEXT NOT NULL,
                 item_ref     TEXT NOT NULL,
                 status       TEXT NOT NULL DEFAULT 'pending'
             );
             INSERT INTO _conductor_meta VALUES ('schema_version', '66');",
        )
        .unwrap();

        // Confirm the partial-failure state: table present, fan_out_total present,
        // but the other three columns absent.
        assert!(
            conn.prepare("SELECT fan_out_total FROM workflow_run_steps LIMIT 0")
                .is_ok(),
            "fan_out_total should already exist (partial failure state)"
        );
        assert!(
            conn.prepare("SELECT fan_out_completed FROM workflow_run_steps LIMIT 0")
                .is_err(),
            "fan_out_completed should NOT yet exist"
        );

        // run() must detect the partial state and add the three missing columns.
        run(&conn).unwrap();

        // All four fan_out_* columns must now exist.
        for col in &[
            "fan_out_total",
            "fan_out_completed",
            "fan_out_failed",
            "fan_out_skipped",
        ] {
            assert!(
                conn.prepare(&format!("SELECT {col} FROM workflow_run_steps LIMIT 0"))
                    .is_ok(),
                "column {col} must exist after recovery"
            );
        }

        // Migration 068's INSERT…SELECT (which references all four columns)
        // must also work — i.e., the schema is fully consistent.
        conn.execute(
            "INSERT INTO workflow_run_steps
             (id, workflow_run_id, step_name, role, position)
             VALUES ('s1', 'run1', 'step', 'foreach', 0)",
            [],
        )
        .expect("role='foreach' must be accepted after full 067+068 recovery");
    }

    /// `run_compat` must return `Ok(())` when the DB schema version is ahead of
    /// the binary (simulating a post-migration headless agent invocation).
    #[test]
    fn test_run_compat_tolerates_newer_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
        // Set schema version to LATEST_SCHEMA_VERSION + 1 to simulate a newer DB.
        conn.execute(
            "INSERT INTO _conductor_meta (key, value) VALUES ('schema_version', ?1)",
            rusqlite::params![(LATEST_SCHEMA_VERSION + 1).to_string()],
        )
        .unwrap();
        let result = run_compat(&conn);
        assert!(
            result.is_ok(),
            "run_compat must tolerate a newer schema; got: {result:?}"
        );
    }

    /// `run` (strict) must return an error when the DB schema version is ahead
    /// of the binary.
    #[test]
    fn test_run_strict_rejects_newer_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _conductor_meta (key, value) VALUES ('schema_version', ?1)",
            rusqlite::params![(LATEST_SCHEMA_VERSION + 1).to_string()],
        )
        .unwrap();
        let result = run(&conn);
        assert!(
            result.is_err(),
            "run must reject a schema newer than the binary"
        );
        assert!(
            matches!(result.unwrap_err(), ConductorError::Schema(_)),
            "error must be ConductorError::Schema"
        );
    }

    #[test]
    fn test_migration_073_drops_feature_tables_and_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Minimal pre-073 schema with feature_id column and feature tables.
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 trigger TEXT NOT NULL DEFAULT 'manual',
                 started_at TEXT NOT NULL,
                 feature_id TEXT
             );
             CREATE TABLE features (
                 id TEXT PRIMARY KEY,
                 repo_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'active',
                 created_at TEXT NOT NULL
             );
             CREATE TABLE feature_tickets (
                 id TEXT PRIMARY KEY,
                 feature_id TEXT NOT NULL REFERENCES features(id) ON DELETE CASCADE,
                 ticket_id TEXT NOT NULL
             );
             INSERT INTO _conductor_meta VALUES ('schema_version', '72');
             INSERT INTO workflow_runs (id, workflow_name, started_at, feature_id)
                 VALUES ('wfr1', 'my-flow', '2024-01-01T00:00:00Z', 'feat1'),
                        ('wfr2', 'other-flow', '2024-01-01T00:00:00Z', NULL);",
        )
        .unwrap();

        run(&conn).unwrap();

        // feature_id column must be gone from workflow_runs.
        let err = conn.prepare("SELECT feature_id FROM workflow_runs LIMIT 0");
        assert!(
            err.is_err(),
            "feature_id column should have been dropped from workflow_runs"
        );

        // features and feature_tickets tables must not exist.
        let features_gone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='features'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(features_gone, 0, "features table should be dropped");

        let ft_gone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='feature_tickets'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ft_gone, 0, "feature_tickets table should be dropped");

        // workflow_runs rows must survive with other columns intact.
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "workflow_runs rows must survive migration 073");
    }

    #[test]
    fn test_migration_073_idempotent_without_feature_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();

        // Schema already at 72 but without the feature tables/column (already cleaned).
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 trigger TEXT NOT NULL DEFAULT 'manual',
                 started_at TEXT NOT NULL
             );
             INSERT INTO _conductor_meta VALUES ('schema_version', '72');",
        )
        .unwrap();

        // Must not error when feature_id / feature tables are already absent.
        run(&conn).expect("migration 073 must be idempotent when tables are already absent");
    }

    // -----------------------------------------------------------------------
    // Migration 085 tests
    // -----------------------------------------------------------------------

    /// Verifies that migration 085 creates `idx_workflow_run_steps_child_run_id`
    /// when the `workflow_run_steps` table is present.
    #[test]
    fn test_migration_085_creates_index_when_table_exists() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE workflow_run_steps (
                 id               TEXT PRIMARY KEY,
                 workflow_run_id  TEXT NOT NULL,
                 step_name        TEXT NOT NULL,
                 role             TEXT NOT NULL,
                 status           TEXT NOT NULL DEFAULT 'pending',
                 child_run_id     TEXT,
                 position         INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO _conductor_meta VALUES ('schema_version', '84');",
        )
        .unwrap();

        run(&conn).expect("migration 085 must succeed when workflow_run_steps exists");

        let index_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='index' AND name='idx_workflow_run_steps_child_run_id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_exists, 1, "index must be created on child_run_id");

        let version: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            version, LATEST_SCHEMA_VERSION as i64,
            "schema_version must be bumped to LATEST_SCHEMA_VERSION"
        );
    }

    /// Verifies that migration 085 skips the index (and does not error) when
    /// `workflow_run_steps` is absent — minimal fixture DBs omit this table.
    /// Also confirms the schema version is still bumped, and that the
    /// `?` error propagation path is exercised (previously `.unwrap_or(false)`
    /// would have silently swallowed any query error instead of propagating it).
    #[test]
    fn test_migration_085_skips_index_when_table_absent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '84');",
        )
        .unwrap();

        run(&conn).expect("migration 085 must succeed even without workflow_run_steps");

        let index_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='index' AND name='idx_workflow_run_steps_child_run_id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            index_exists, 0,
            "no index should be created when table is absent"
        );

        let version: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            version, LATEST_SCHEMA_VERSION as i64,
            "schema_version must still be bumped to LATEST_SCHEMA_VERSION"
        );
    }

    // ── Migration 087 (RFC 021 / #3157) ─────────────────────────────────────

    const FIXTURE_086_TRIGGER: &str = "CREATE TRIGGER trg_agent_run_delete_cascade_workflow_runs \
         AFTER DELETE ON agent_runs BEGIN \
         DELETE FROM workflow_runs WHERE parent_run_id = OLD.id; END;";

    /// Builds a DB shaped like schema version 86 (agent_runs without 'idle'). `workflow_runs` has a
    /// `workflow_name`, so migration 117 rebuilds it in full, as runkon-flow's migration needs.
    fn fixture_086(with_trigger: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '86');
             CREATE TABLE repos (id TEXT PRIMARY KEY);
             CREATE TABLE worktrees (id TEXT PRIMARY KEY);
             CREATE TABLE conversations (id TEXT PRIMARY KEY);
             CREATE TABLE agent_runs (
                 id TEXT PRIMARY KEY,
                 worktree_id TEXT REFERENCES worktrees(id) ON DELETE CASCADE,
                 prompt TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'running'
                     CHECK (status IN ('running','completed','failed','cancelled','waiting_for_feedback')),
                 result_text TEXT, cost_usd REAL, num_turns INTEGER, duration_ms INTEGER,
                 started_at TEXT NOT NULL, ended_at TEXT, log_file TEXT, model TEXT, plan TEXT,
                 parent_run_id TEXT REFERENCES agent_runs(id) ON DELETE SET NULL,
                 session_id TEXT,
                 input_tokens INTEGER, output_tokens INTEGER,
                 cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                 bot_name TEXT, repo_id TEXT REFERENCES repos(id),
                 conversation_id TEXT REFERENCES conversations(id),
                 subprocess_pid INTEGER,
                 runtime TEXT NOT NULL DEFAULT 'claude'
             );
             CREATE INDEX idx_agent_runs_parent ON agent_runs(parent_run_id);
             CREATE TABLE workflow_runs (
                 id TEXT PRIMARY KEY,
                 workflow_name TEXT NOT NULL,
                 parent_run_id TEXT NOT NULL
             );
             CREATE TABLE feedback_requests (
                 id TEXT PRIMARY KEY,
                 run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
                 prompt TEXT NOT NULL
             );
             INSERT INTO conversations VALUES ('c1');
             INSERT INTO agent_runs (id, prompt, status, started_at, session_id, subprocess_pid, runtime, conversation_id)
                 VALUES ('r1', 'hello', 'running', '2026-01-01T00:00:00Z', 'sess-1', 4242, 'claude', 'c1');
             INSERT INTO workflow_runs VALUES ('w1', 'flow', 'r1');
             INSERT INTO feedback_requests VALUES ('f1', 'r1', 'q');",
        )
        .unwrap();
        if with_trigger {
            conn.execute_batch(FIXTURE_086_TRIGGER).unwrap();
        }
        conn
    }

    fn trigger_count(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' \
             AND name='trg_agent_run_delete_cascade_workflow_runs'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_migration_087_preserves_data_and_allows_idle() {
        let conn = fixture_086(false);
        run(&conn).unwrap();

        let (sid, pid, runtime, conv): (String, i64, String, String) = conn
            .query_row(
                "SELECT session_id, subprocess_pid, runtime, conversation_id FROM agent_runs WHERE id='r1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (sid.as_str(), pid, runtime.as_str(), conv.as_str()),
            ("sess-1", 4242, "claude", "c1")
        );

        conn.execute("UPDATE agent_runs SET status='idle' WHERE id='r1'", [])
            .expect("idle must satisfy the CHECK");
        assert!(conn
            .execute("UPDATE agent_runs SET status='bogus' WHERE id='r1'", [])
            .is_err());

        let nulls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_runs WHERE idle_since IS NULL AND subprocess_started_at IS NULL \
                 AND tmux_pane IS NULL AND transcript_path IS NULL AND transcript_offset IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 1);

        for idx in [
            "idx_agent_runs_parent",
            "idx_agent_runs_worktree",
            "idx_agent_runs_repo_id",
            "idx_agent_runs_worktree_started",
            "idx_agent_runs_conversation_id",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "missing index {idx}");
        }

        let version: i64 = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION as i64);
    }

    #[test]
    fn test_migration_087_commits_swap_and_trigger_together() {
        let conn = fixture_086(true);
        run(&conn).unwrap();
        assert!(conn.is_autocommit(), "migration must not leave a txn open");
        let fk: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1, "foreign_keys must be restored");
    }

    #[test]
    fn test_migration_087_preserves_existing_trigger() {
        let conn = fixture_086(true);
        assert_eq!(trigger_count(&conn), 1);
        run(&conn).unwrap();
        assert_eq!(
            trigger_count(&conn),
            1,
            "trigger must be replayed after the swap"
        );
        // Migration 117 gives workflow_runs a foreign key that cascades too: only the trigger may.
        conn.pragma_update(None, "foreign_keys", "off").unwrap();
        conn.execute("DELETE FROM agent_runs WHERE id='r1'", [])
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "replayed trigger must still cascade");
    }

    #[test]
    fn test_migration_087_does_not_invent_trigger() {
        let conn = fixture_086(false);
        run(&conn).unwrap();
        assert_eq!(trigger_count(&conn), 0);
    }

    #[test]
    fn test_migration_087_feedback_dedup_key_unique() {
        let conn = fixture_086(false);
        run(&conn).unwrap();
        conn.execute("INSERT INTO feedback_requests (id, run_id, prompt, dedup_key) VALUES ('f2','r1','q','k')", [])
            .unwrap();
        assert!(conn
            .execute("INSERT INTO feedback_requests (id, run_id, prompt, dedup_key) VALUES ('f3','r1','q','k')", [])
            .is_err());
        conn.execute(
            "INSERT INTO feedback_requests (id, run_id, prompt) VALUES ('f4','r1','q')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO feedback_requests (id, run_id, prompt) VALUES ('f5','r1','q')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn test_migration_087_idempotent() {
        let conn = fixture_086(true);
        run(&conn).unwrap();
        run(&conn).unwrap();
        assert_eq!(trigger_count(&conn), 1);
        conn.execute("UPDATE agent_runs SET status='idle' WHERE id='r1'", [])
            .unwrap();
    }

    #[test]
    fn test_migration_087_skips_swap_for_partial_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '86');
             CREATE TABLE agent_runs (id TEXT PRIMARY KEY, status TEXT);",
        )
        .unwrap();
        run(&conn).expect("087 must tolerate partial fixtures");
    }

    // ── Migration 088 (session hook lookup index) ───────────────────────────

    fn index_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
            [name],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            > 0
    }

    #[test]
    fn test_migration_088_creates_session_runtime_index() {
        let conn = fixture_086(true);
        run(&conn).unwrap();
        assert!(index_exists(&conn, "idx_agent_runs_session_runtime"));
    }

    #[test]
    fn test_migration_088_idempotent() {
        let conn = fixture_086(true);
        run(&conn).unwrap();
        run(&conn).unwrap();
        assert!(index_exists(&conn, "idx_agent_runs_session_runtime"));
    }

    #[test]
    fn test_migration_088_runs_on_db_already_at_087() {
        let conn = fixture_086(true);
        run(&conn).unwrap();
        conn.execute("DROP INDEX idx_agent_runs_session_runtime", [])
            .unwrap();
        conn.execute(
            "UPDATE _conductor_meta SET value='87' WHERE key='schema_version'",
            [],
        )
        .unwrap();
        run(&conn).unwrap();
        assert!(index_exists(&conn, "idx_agent_runs_session_runtime"));
    }

    #[test]
    fn test_migration_088_skips_when_columns_missing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '87');
             CREATE TABLE agent_runs (id TEXT PRIMARY KEY, status TEXT);",
        )
        .unwrap();
        run(&conn).expect("088 must tolerate agent_runs without session_id/runtime");
        assert!(!index_exists(&conn, "idx_agent_runs_session_runtime"));
    }

    #[test]
    fn test_migration_089_adds_usage_estimated() {
        let conn = fixture_086(true);
        conn.execute(
            "INSERT INTO agent_runs (id, status, prompt, started_at) VALUES ('r1','completed','p','t')",
            [],
        )
        .ok();
        run(&conn).unwrap();
        run(&conn).unwrap();
        assert!(conn
            .prepare("SELECT usage_estimated FROM agent_runs LIMIT 0")
            .is_ok());
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_runs WHERE usage_estimated IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn test_migration_089_skips_without_agent_runs() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '88');",
        )
        .unwrap();
        run(&conn).expect("089 must tolerate a missing agent_runs table");
    }
    #[test]
    fn test_migration_090_creates_usage_readings() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        run(&conn).unwrap();
        for col in [
            "id",
            "observed_at",
            "agent_run_id",
            "five_hour_utilization",
            "five_hour_resets_at",
            "seven_day_utilization",
            "seven_day_resets_at",
            "status",
            "raw",
        ] {
            assert!(
                conn.prepare(&format!("SELECT {col} FROM usage_readings LIMIT 0"))
                    .is_ok(),
                "missing column {col}"
            );
        }
        for idx in [
            "idx_usage_readings_observed_at",
            "idx_usage_readings_agent_run",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "missing index {idx}");
        }
        let version: String = conn
            .query_row(
                "SELECT value FROM _conductor_meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION.to_string());
    }

    #[test]
    fn test_migration_090_from_89_without_agent_runs() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '89');",
        )
        .unwrap();
        run(&conn).expect("090 must tolerate a missing agent_runs table");
        assert!(conn
            .prepare("SELECT id FROM usage_readings LIMIT 0")
            .is_ok());
    }

    #[test]
    fn test_migration_091_adds_usage_admission_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        run(&conn).unwrap();
        assert!(conn
            .prepare("SELECT usage_admission FROM workflow_runs LIMIT 0")
            .is_ok());
        // A DB at 90 whose column already exists (a re-run after a crash) migrates.
        conn.execute(
            "UPDATE _conductor_meta SET value = '90' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("091 must tolerate an existing column");
    }

    #[test]
    fn test_migration_092_adds_usage_limit_columns_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        run(&conn).unwrap();
        assert!(conn
            .prepare("SELECT resume_after, resume_waiter_pid, usage_limit_resumes FROM workflow_runs LIMIT 0")
            .is_ok());
        conn.execute(
            "UPDATE _conductor_meta SET value = '91' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("092 must tolerate existing columns");
    }

    #[test]
    fn test_migration_093_creates_queue_items_on_a_fresh_connection() {
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM _conductor_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, "106");
        const { assert!(LATEST_SCHEMA_VERSION >= 93) };
        assert!(conn
            .prepare(
                "SELECT id, repo_id, ticket_id, base_branch, workflow, position, state, \
                 workflow_run_id, worktree_id, pr_number, parked_reason, created_at, updated_at \
                 FROM queue_items LIMIT 0"
            )
            .is_ok());

        conn.execute_batch(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
               VALUES ('r1', 'r', '/tmp/r', 'https://github.com/o/r.git', '/tmp/w', 't');
             INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, \
               url, synced_at, raw_json) \
               VALUES ('t1', 'r1', 'github', '1', 'one', '', 'open', '[]', '', 't', '{}');",
        )
        .unwrap();
        let insert = |id: &str, state: &str| {
            conn.execute(
                "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, state, \
                 created_at, updated_at) VALUES (?1, 'r1', 't1', 'main', 0, ?2, 't', 't')",
                rusqlite::params![id, state],
            )
        };
        assert!(
            insert("q0", "bogus").is_err(),
            "state CHECK must reject a bad value"
        );
        insert("q1", "pending").unwrap();
        assert!(
            insert("q2", "ready").is_err(),
            "a second non-cancelled item for one ticket must be refused"
        );
        conn.execute(
            "UPDATE queue_items SET state = 'cancelled' WHERE id = 'q1'",
            [],
        )
        .unwrap();
        insert("q3", "pending").expect("a cancelled item frees the ticket");

        // A re-run of the migration tolerates the existing table.
        conn.execute(
            "UPDATE _conductor_meta SET value = '92' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("093 must tolerate an existing table");
    }
    #[test]
    fn test_migration_094_adds_ticket_dependency_origin() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 94) };
        conn.execute_batch(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
               VALUES ('r1', 'r', '/tmp/r', 'https://github.com/o/r.git', '/tmp/w', 't');
             INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, \
               url, synced_at, raw_json) \
               VALUES ('t1', 'r1', 'github', '1', 'one', '', 'open', '[]', '', 't', '{}'),
                      ('t2', 'r1', 'github', '2', 'two', '', 'open', '[]', '', 't', '{}');
             INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) \
               VALUES ('t1', 't2', 'blocks');",
        )
        .unwrap();
        let origin: String = conn
            .query_row(
                "SELECT origin FROM ticket_dependencies WHERE from_ticket_id = 't1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(origin, "declared");
        assert!(
            conn.execute(
                "UPDATE ticket_dependencies SET origin = 'bogus' WHERE from_ticket_id = 't1'",
                [],
            )
            .is_err(),
            "origin CHECK must reject an unknown value"
        );
        conn.execute(
            "UPDATE ticket_dependencies SET origin = 'github_body' WHERE from_ticket_id = 't1'",
            [],
        )
        .unwrap();

        // A re-run tolerates the existing column.
        conn.execute(
            "UPDATE _conductor_meta SET value = '93' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("094 must tolerate an existing column");
    }

    #[test]
    fn test_migration_095_creates_queue_runner() {
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 95) };
        assert!(conn
            .prepare(
                "SELECT id, pid, started_at, heartbeat_at, build, stop_requested_at, \
                 admission_hold_until, admission_message, last_error FROM queue_runner LIMIT 0"
            )
            .is_ok());
        conn.execute("INSERT INTO queue_runner (id, pid) VALUES (1, 5)", [])
            .unwrap();
        assert!(
            conn.execute("INSERT INTO queue_runner (id, pid) VALUES (2, 6)", [])
                .is_err(),
            "the runner table holds one row"
        );

        // A re-run tolerates the existing table.
        conn.execute(
            "UPDATE _conductor_meta SET value = '94' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("095 must tolerate an existing table");
    }

    #[test]
    fn test_migration_096_adds_queue_merge_columns() {
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 96) };
        assert!(conn
            .prepare("SELECT merge_run_id, sign_off FROM queue_items LIMIT 0")
            .is_ok());

        crate::test_helpers::insert_test_repo(&conn, "r", "r", "/tmp/r");
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, url, synced_at) \
             VALUES ('t', 'r', 'github', '1', 't', 'u', 'now')",
            [],
        )
        .unwrap();
        let insert = |sign_off: &str| {
            conn.execute(
                "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, \
                 created_at, updated_at, sign_off) \
                 VALUES (?1, 'r', 't', 'main', 0, 'now', 'now', ?2)",
                rusqlite::params![crate::new_id(), sign_off],
            )
        };
        assert!(insert("needed").is_ok());
        assert!(
            insert("maybe").is_err(),
            "sign_off accepts only needed or given"
        );

        // A re-run tolerates the existing columns.
        conn.execute(
            "UPDATE _conductor_meta SET value = '95' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("096 must tolerate existing columns");
    }

    #[test]
    fn test_migration_097_adds_queue_park_columns() {
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 97) };
        assert!(conn
            .prepare("SELECT parked_from, parked_on, resume_from_step FROM queue_items LIMIT 0")
            .is_ok());

        crate::test_helpers::insert_test_repo(&conn, "r", "r", "/tmp/r");
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, url, synced_at) \
             VALUES ('t', 'r', 'github', '1', 't', 'u', 'now')",
            [],
        )
        .unwrap();
        let insert = |parked_from: &str| {
            conn.execute(
                "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, \
                 created_at, updated_at, parked_from) \
                 VALUES (?1, 'r', 't', 'main', 0, 'now', 'now', ?2)",
                rusqlite::params![crate::new_id(), parked_from],
            )
        };
        assert!(insert("dependency").is_ok());
        assert!(
            insert("elsewhere").is_err(),
            "parked_from accepts only run, merge or dependency"
        );

        // A re-run tolerates the existing columns.
        conn.execute(
            "UPDATE _conductor_meta SET value = '96' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("097 must tolerate existing columns");
    }

    /// Turns a database migrated to the latest version back into version 98's shape:
    /// the status CHECKs without 'stopped' and the role CHECK without 'loop'. Reopens
    /// the file so the edited schema is read.
    fn downgrade_to_098(path: &std::path::Path) -> Connection {
        {
            let conn = Connection::open(path).unwrap();
            let cookie: i64 = conn
                .query_row("PRAGMA schema_version", [], |r| r.get(0))
                .unwrap();
            conn.execute_batch(&format!(
                "PRAGMA writable_schema = ON;
                 UPDATE sqlite_master
                   SET sql = replace(replace(sql, ',''stopped''', ''), ',''loop''', '')
                   WHERE type = 'table' AND name IN ('workflow_runs', 'workflow_run_steps');
                 PRAGMA schema_version = {};
                 PRAGMA writable_schema = OFF;
                 UPDATE _conductor_meta SET value = '98' WHERE key = 'schema_version';",
                cookie + 1
            ))
            .unwrap();
        }
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn
    }

    fn table_sql(conn: &Connection, table: &str) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn test_find_check_in_list_tolerates_whitespace_and_matches_whole_column() {
        let sql = "CREATE TABLE t (substatus TEXT CHECK (substatus IN ('x')), \
                   status TEXT CHECK(status   IN(\n'a','b')), \
                   role TEXT NOT NULL CHECK ( role IN ( 'actor' ) ))";
        assert_eq!(find_check_in_list(sql, "status").unwrap().1, "\n'a','b'");
        assert_eq!(find_check_in_list(sql, "role").unwrap().1, " 'actor' ");
        assert!(find_check_in_list(sql, "trigger").is_none());

        let widened = add_to_check_in(sql, "status", "stopped").unwrap();
        assert!(widened.contains("IN(\n'a','b','stopped')"));
        assert!(widened.contains("CHECK (substatus IN ('x'))"));
        assert!(add_to_check_in(&widened, "status", "stopped").is_none());
        assert!(add_to_check_in(sql, "trigger", "x").is_none());
    }

    #[test]
    fn test_migration_099_admits_stopped_runs_and_steps_and_loop_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        {
            let conn = Connection::open(&path).unwrap();
            run(&conn).unwrap();
        }
        let conn = downgrade_to_098(&path);
        assert!(!table_sql(&conn, "workflow_runs").contains("'stopped'"));
        assert!(!table_sql(&conn, "workflow_run_steps").contains("'loop'"));

        crate::test_helpers::insert_test_repo(&conn, "r", "r", "/tmp/r");
        conn.execute_batch(
            "INSERT INTO agent_runs (id, prompt, started_at) VALUES ('ar1', 'p', 'now');
             INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, started_at,
                                        repo_id, pipeline_base_version, usage_admission)
                 VALUES ('w1', 'flow', 'ar1', 'failed', 'now', 'r', '0.27.7', 'admitted');
             INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position, status)
                 VALUES ('s1', 'w1', 'check', 'script', 0, 'failed');",
        )
        .unwrap();
        // At version 98 the CHECKs refuse the new values.
        assert!(conn
            .execute(
                "UPDATE workflow_runs SET status = 'stopped' WHERE id = 'w1'",
                []
            )
            .is_err());
        let index_sql = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
                         AND tbl_name IN ('workflow_runs', 'workflow_run_steps') AND sql IS NOT NULL";
        let trigger_sql = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'";
        let indexes_before = count(&conn, index_sql);
        let triggers_before = count(&conn, trigger_sql);

        run(&conn).unwrap();
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
        const { assert!(LATEST_SCHEMA_VERSION >= 99) };

        // Rows and host columns survive.
        let (base, admission): (String, String) = conn
            .query_row(
                "SELECT pipeline_base_version, usage_admission FROM workflow_runs WHERE id = 'w1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((base.as_str(), admission.as_str()), ("0.27.7", "admitted"));

        conn.execute(
            "UPDATE workflow_runs SET status = 'stopped' WHERE id = 'w1'",
            [],
        )
        .expect("a stopped run must satisfy the CHECK");
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'stopped' WHERE id = 's1'",
            [],
        )
        .expect("a stopped step must satisfy the CHECK");
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position, status)
             VALUES ('s2', 'w1', 'review.over_budget:over_budget', 'loop', 1, 'completed')",
            [],
        )
        .expect("a loop step row must satisfy the role CHECK");
        assert!(conn
            .execute(
                "UPDATE workflow_runs SET status = 'bogus' WHERE id = 'w1'",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "UPDATE workflow_run_steps SET status = 'bogus' WHERE id = 's1'",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "UPDATE workflow_run_steps SET role = 'bogus' WHERE id = 's1'",
                []
            )
            .is_err());

        // Indexes and triggers are kept, and the foreign keys still resolve.
        assert_eq!(count(&conn, index_sql), indexes_before);
        assert_eq!(count(&conn, trigger_sql), triggers_before);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
            0
        );
        assert!(conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position)
                 VALUES ('s3', 'missing', 'x', 'script', 2)",
                [],
            )
            .is_err());

        // A second run is a no-op.
        let sql_before = table_sql(&conn, "workflow_run_steps");
        conn.execute(
            "UPDATE _conductor_meta SET value = '98' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("099 must tolerate already-widened CHECKs");
        assert_eq!(table_sql(&conn, "workflow_run_steps"), sql_before);

        // Deleting the parent agent run still removes the workflow run and its steps.
        conn.execute("DELETE FROM agent_runs WHERE id = 'ar1'", [])
            .unwrap();
        assert_eq!(
            count(
                &conn,
                "SELECT (SELECT COUNT(*) FROM workflow_runs) \
                 + (SELECT COUNT(*) FROM workflow_run_steps)"
            ),
            0
        );
    }

    #[test]
    fn test_migration_099_skips_missing_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '98');",
        )
        .unwrap();
        run(&conn).unwrap();
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
        assert!(!table_exists(&conn, "workflow_runs").unwrap());
    }

    /// Turns a database migrated to the latest version back into version 99's queue_items:
    /// no `already_fixed` column and a state CHECK without 'closed'. Reopens the file so the
    /// edited schema is read.
    fn downgrade_to_099(path: &std::path::Path) -> Connection {
        {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch("ALTER TABLE queue_items DROP COLUMN already_fixed;")
                .unwrap();
            let cookie: i64 = conn
                .query_row("PRAGMA schema_version", [], |r| r.get(0))
                .unwrap();
            conn.execute_batch(&format!(
                "PRAGMA writable_schema = ON;
                 UPDATE sqlite_master SET sql = replace(sql, ',''closed''', '')
                   WHERE type = 'table' AND name = 'queue_items';
                 PRAGMA schema_version = {};
                 PRAGMA writable_schema = OFF;
                 UPDATE _conductor_meta SET value = '99' WHERE key = 'schema_version';",
                cookie + 1
            ))
            .unwrap();
        }
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn
    }

    #[test]
    fn test_migration_100_admits_closed_queue_items_and_adds_already_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        {
            let conn = Connection::open(&path).unwrap();
            run_to_106(&conn).unwrap();
        }
        let conn = downgrade_to_099(&path);
        assert!(!table_sql(&conn, "queue_items").contains("'closed'"));
        assert!(!column_exists(&conn, "queue_items", "already_fixed").unwrap());

        crate::test_helpers::insert_test_repo(&conn, "r", "r", "/tmp/r");
        conn.execute_batch(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, url, synced_at)
                 VALUES ('t1', 'r', 'github', '1', 't', 'u', 'now'),
                        ('t2', 'r', 'github', '2', 't', 'u', 'now');
             INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, state,
                                      parked_reason, parked_from, created_at, updated_at)
                 VALUES ('q1', 'r', 't1', 'main', 0, 'parked', 'failed', 'run', 'now', 'now');
             INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, state,
                                      parked_reason, parked_from, parked_on, created_at,
                                      updated_at)
                 VALUES ('q2', 'r', 't2', 'main', 1, 'parked', 'waiting on #1', 'dependency',
                         'q1', 'now', 'now');",
        )
        .unwrap();
        // At version 99 the CHECK refuses 'closed'.
        assert!(conn
            .execute(
                "UPDATE queue_items SET state = 'closed' WHERE id = 'q1'",
                []
            )
            .is_err());
        let index_sql = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
                         AND tbl_name = 'queue_items' AND sql IS NOT NULL";
        let indexes_before = count(&conn, index_sql);
        assert_eq!(indexes_before, 3);

        run_to_106(&conn).unwrap();
        assert_eq!(read_schema_version(&conn).unwrap(), 106);
        const { assert!(LATEST_SCHEMA_VERSION >= 100) };

        // Rows and the parked_on link survive.
        let (from, on): (String, String) = conn
            .query_row(
                "SELECT parked_from, parked_on FROM queue_items WHERE id = 'q2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((from.as_str(), on.as_str()), ("dependency", "q1"));
        assert_eq!(count(&conn, index_sql), indexes_before);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
            0
        );

        conn.execute(
            "UPDATE queue_items SET state = 'closed', already_fixed = '{}' WHERE id = 'q1'",
            [],
        )
        .expect("a closed item must satisfy the CHECK");
        assert!(conn
            .execute("UPDATE queue_items SET state = 'bogus' WHERE id = 'q1'", [])
            .is_err());
        // A closed item still holds its ticket: the partial unique index counts it.
        assert!(conn
            .execute(
                "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position,
                                          created_at, updated_at)
                 VALUES ('q3', 'r', 't1', 'main', 2, 'now', 'now')",
                [],
            )
            .is_err());

        // Removing the root item still clears the dependency link.
        conn.execute("DELETE FROM queue_items WHERE id = 'q1'", [])
            .unwrap();
        let on: Option<String> = conn
            .query_row(
                "SELECT parked_on FROM queue_items WHERE id = 'q2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(on, None);

        // A second run is a no-op.
        let sql_before = table_sql(&conn, "queue_items");
        conn.execute(
            "UPDATE _conductor_meta SET value = '99' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("100 must tolerate the widened CHECK and the existing column");
        assert_eq!(table_sql(&conn, "queue_items"), sql_before);
    }

    #[test]
    fn test_migration_101_adds_the_retry_after_and_fixing_columns_idempotently() {
        const COLUMNS: [&str; 6] = [
            "after_item_id",
            "after_ticket_id",
            "after_action",
            "fixing_note",
            "fixing_since",
            "fixing_until",
        ];
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 101) };
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A run that stopped half way adds only what is missing.
        conn.execute_batch(
            "ALTER TABLE queue_items DROP COLUMN fixing_until;
             ALTER TABLE queue_items DROP COLUMN after_action;
             UPDATE _conductor_meta SET value = '100' WHERE key = 'schema_version';",
        )
        .unwrap();
        run_to_106(&conn).expect("101 must add the missing columns");
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A second run is a no-op.
        let sql_before = table_sql(&conn, "queue_items");
        conn.execute(
            "UPDATE _conductor_meta SET value = '100' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("101 must tolerate the existing columns");
        assert_eq!(table_sql(&conn, "queue_items"), sql_before);
        assert_eq!(read_schema_version(&conn).unwrap(), 106);
    }

    #[test]
    fn test_migration_102_adds_ticket_checks_and_the_check_columns_idempotently() {
        const COLUMNS: [&str; 4] = [
            "check_state",
            "check_run_id",
            "check_note",
            "check_fingerprint",
        ];
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 102) };
        assert!(table_exists(&conn, "ticket_checks").unwrap());
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A run that stopped half way adds only what is missing.
        conn.execute_batch(
            "ALTER TABLE queue_items DROP COLUMN check_note;
             DROP TABLE ticket_checks;
             UPDATE _conductor_meta SET value = '101' WHERE key = 'schema_version';",
        )
        .unwrap();
        run_to_106(&conn).expect("102 must add what is missing");
        assert!(table_exists(&conn, "ticket_checks").unwrap());
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A second run is a no-op.
        let sql_before = table_sql(&conn, "queue_items");
        conn.execute(
            "UPDATE _conductor_meta SET value = '101' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("102 must tolerate the existing table and columns");
        assert_eq!(table_sql(&conn, "queue_items"), sql_before);
        assert_eq!(read_schema_version(&conn).unwrap(), 106);
    }

    #[test]
    fn test_migration_103_adds_the_hold_columns_idempotently() {
        const COLUMNS: [&str; 3] = ["hold_item_id", "hold_ticket_id", "hold_ended"];
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        const { assert!(LATEST_SCHEMA_VERSION >= 103) };
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A run that stopped half way adds only what is missing.
        conn.execute_batch(
            "ALTER TABLE queue_items DROP COLUMN hold_ended;
             UPDATE _conductor_meta SET value = '102' WHERE key = 'schema_version';",
        )
        .unwrap();
        run_to_106(&conn).expect("103 must add the missing columns");
        for column in COLUMNS {
            assert!(
                column_exists(&conn, "queue_items", column).unwrap(),
                "{column}"
            );
        }

        // A second run is a no-op.
        let sql_before = table_sql(&conn, "queue_items");
        conn.execute(
            "UPDATE _conductor_meta SET value = '102' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run_to_106(&conn).expect("103 must tolerate the existing columns");
        assert_eq!(table_sql(&conn, "queue_items"), sql_before);
        assert_eq!(read_schema_version(&conn).unwrap(), 106);
    }

    #[test]
    fn test_migration_106_finishes_a_half_applied_run_and_is_idempotent() {
        const { assert!(LATEST_SCHEMA_VERSION >= 106) };
        let assert_schema = |conn: &Connection| {
            for column in ["place_pool", "started_by"] {
                assert!(
                    column_exists(conn, "workflow_runs", column).unwrap(),
                    "{column}"
                );
            }
            for table in ["queue_pool_assignments", "queue_pool_sizes"] {
                assert!(table_exists(conn, table).unwrap(), "{table}");
            }
            assert_eq!(
                read_schema_version(conn).unwrap(),
                LATEST_SCHEMA_VERSION as i64
            );
        };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema(&conn);

        // A run that stopped half way adds only what is missing.
        conn.execute_batch(
            "ALTER TABLE workflow_runs DROP COLUMN started_by;
             DROP TABLE queue_pool_sizes;
             UPDATE _conductor_meta SET value = '105' WHERE key = 'schema_version';",
        )
        .unwrap();
        run(&conn).expect("106 must add what is missing");
        assert_schema(&conn);

        let sql_before = table_sql(&conn, "workflow_runs");
        conn.execute(
            "UPDATE _conductor_meta SET value = '105' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("106 must tolerate the existing columns, tables and index");
        assert_eq!(table_sql(&conn, "workflow_runs"), sql_before);
        assert_schema(&conn);
    }

    const FIGURE_COLUMNS: [&str; 5] = [
        "tree_cost_usd",
        "active_duration_ms",
        "cost_percentile",
        "duration_percentile",
        "figures_ended_at",
    ];

    /// A database as version 103 left it.
    fn fixture_103() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_workflow_runs_figures;
             DROP TABLE workflow_run_waits;
             DROP TABLE conductor_usage_waits;
             UPDATE _conductor_meta SET value = '103' WHERE key = 'schema_version';",
        )
        .unwrap();
        for column in FIGURE_COLUMNS {
            conn.execute_batch(&format!("ALTER TABLE workflow_runs DROP COLUMN {column}"))
                .unwrap();
        }
        conn
    }

    fn assert_schema_104(conn: &Connection) {
        for column in FIGURE_COLUMNS {
            assert!(
                column_exists(conn, "workflow_runs", column).unwrap(),
                "{column}"
            );
        }
        assert!(table_exists(conn, "workflow_run_waits").unwrap());
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_104_finishes_a_half_applied_run_and_is_idempotent() {
        const { assert!(LATEST_SCHEMA_VERSION >= 104) };
        let conn = fixture_103();
        conn.execute_batch("ALTER TABLE workflow_runs ADD COLUMN tree_cost_usd REAL;")
            .unwrap();
        run(&conn).expect("104 must add what is missing");
        assert_schema_104(&conn);

        let sql_before = table_sql(&conn, "workflow_runs");
        conn.execute(
            "UPDATE _conductor_meta SET value = '103' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("104 must tolerate the existing columns, table and indexes");
        assert_eq!(table_sql(&conn, "workflow_runs"), sql_before);
        assert_schema_104(&conn);
    }

    #[test]
    fn test_migration_104_fills_in_the_runs_of_the_last_30_days() {
        use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let conn = fixture_103();
        // The real clock (#4448): the migration's backfill reads it to find the last 30 days.
        // The runs are days from that limit, so a clock set back by seconds changes nothing.
        let now = chrono::Utc::now();
        // A run that started `days` ago and took `minutes`.
        let add = |id: &str, days: i64, minutes: i64| {
            let start = now - chrono::Duration::days(days);
            let end = start + chrono::Duration::minutes(minutes);
            insert_test_wf_run(&conn, id, "wf", "completed", None);
            conn.execute(
                "UPDATE workflow_runs SET started_at = ?2, ended_at = ?3, \
                 parent_run_id = 'agent-' || id WHERE id = ?1",
                params![id, start.to_rfc3339(), end.to_rfc3339()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_runs (id, prompt, status, started_at, parent_run_id, \
                 cost_usd) VALUES ('a-' || ?1, 'p', 'completed', ?2, 'agent-' || ?1, ?3)",
                params![id, start.to_rfc3339(), minutes as f64],
            )
            .unwrap();
            start
        };
        // Older than 30 days, but the recent run is compared with them.
        for i in 1..=20 {
            add(&format!("old{i}"), 40, i);
        }
        // 70 minutes, an hour of them at a gate.
        let start = add("recent", 15, 70);
        insert_test_wf_step(
            &conn,
            "gate",
            "recent",
            "human_approval",
            "gate",
            "completed",
            0,
            &start.to_rfc3339(),
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET ended_at = ?1 WHERE id = 'gate'",
            [(start + chrono::Duration::hours(1)).to_rfc3339()],
        )
        .unwrap();
        add("ancient", 200, 5);
        // A row nobody can compute doesn't stop the migration.
        add("broken", 2, 5);
        conn.execute(
            "UPDATE workflow_runs SET ended_at = 'garbage' WHERE id = 'broken'",
            [],
        )
        .unwrap();

        run(&conn).unwrap();
        assert_schema_104(&conn);
        type Figures = (Option<f64>, Option<i64>, Option<f64>, Option<f64>);
        let figures = |id: &str| -> Figures {
            conn.query_row(
                "SELECT tree_cost_usd, active_duration_ms, cost_percentile, \
                        duration_percentile FROM workflow_runs WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        // It cost more than all twenty. Nine of them took less than its 10 working minutes, and
        // the one that took as long counts half: 47.5, rounded.
        assert_eq!(
            figures("recent"),
            (Some(70.0), Some(10 * 60_000), Some(100.0), Some(48.0))
        );
        assert_eq!(figures("old3"), (Some(3.0), Some(3 * 60_000), None, None));
        assert_eq!(figures("ancient"), (None, None, None, None));
        assert_eq!(figures("broken").1, None);
    }

    #[test]
    fn test_migration_105_adds_the_step_delay_reports_idempotently() {
        const { assert!(LATEST_SCHEMA_VERSION >= 105) };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE step_delay_reports;
             UPDATE _conductor_meta SET value = '104' WHERE key = 'schema_version';",
        )
        .unwrap();
        run(&conn).expect("105 must add the table");
        let sql_before = table_sql(&conn, "step_delay_reports");
        for column in [
            "step_id",
            "slow_reported_at",
            "stalled_reported_at",
            "stalled_last_change_at",
        ] {
            assert!(
                column_exists(&conn, "step_delay_reports", column).unwrap(),
                "{column}"
            );
        }

        conn.execute(
            "UPDATE _conductor_meta SET value = '104' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        run(&conn).expect("105 must tolerate the existing table");
        assert_eq!(table_sql(&conn, "step_delay_reports"), sql_before);
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    // ── Migration 107 (the queue tables of 0.34 go) ─────────────────────────

    type Open = fn(&std::path::Path) -> Result<Connection>;
    const OPENS: [(&str, Open); 2] = [
        ("strict", crate::db::open_database),
        ("compat", crate::db::open_database_compat),
    ];

    /// The file of a database that 0.35 left, with rows in each of the old queue tables.
    fn old_queue_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("conductor.db");
        crate::test_helpers::database_of_0_35(&path)
            .execute_batch(
                "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position,
                                          created_at, updated_at)
                     SELECT 'q1', repo_id, id, 'main', 0, 'now', 'now' FROM tickets
                     WHERE source_id = '1';
                 INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, state,
                                          parked_on, created_at, updated_at)
                     SELECT 'q2', repo_id, id, 'main', 1, 'parked', 'q1', 'now', 'now'
                     FROM tickets WHERE source_id = '2';
                 INSERT INTO queue_runner (id, pid) VALUES (1, 5);
                 INSERT INTO ticket_checks (ticket_id, fingerprint, verdict, checked_at)
                     SELECT id, 'f1', 'ready', 'now' FROM tickets WHERE source_id = '1';",
            )
            .unwrap();
        path
    }

    fn set_version(conn: &Connection, version: u32) {
        bump_version(conn, version).unwrap();
    }

    fn forget_the_move(conn: &Connection) {
        let n = conn
            .execute(
                "DELETE FROM _conductor_meta WHERE key = ?1",
                [QUEUE_MOVED_KEY],
            )
            .unwrap();
        assert_eq!(n, 1, "the move was recorded");
    }

    fn is_moved(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM _conductor_meta WHERE key = ?1)",
            [QUEUE_MOVED_KEY],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn assert_schema_107(conn: &Connection) {
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
        for table in OLD_QUEUE_TABLES {
            assert!(!table_exists(conn, table).unwrap(), "{table}");
        }
        assert_eq!(
            count(
                conn,
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'idx_queue_items_%'"
            ),
            0
        );
    }

    /// Every table of the file, the schema too, with every row in it.
    fn content(path: &std::path::Path) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
        let conn = Connection::open(path).unwrap();
        let mut tables: Vec<String> = crate::db::query_collect(
            &conn,
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            [],
            |r| r.get(0),
        )
        .unwrap();
        tables.push("sqlite_master".to_string());
        tables
            .into_iter()
            .map(|table| {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
                let columns = stmt.column_count();
                let rows = stmt
                    .query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                (table, rows)
            })
            .collect()
    }

    fn assert_refused(path: &std::path::Path, how: &str, open: Open) {
        let before = content(path);
        let err = open(path).expect_err(how);
        assert!(
            matches!(&err, ConductorError::Schema(m) if m.contains("Install conductor 0.35.x")),
            "{how}: {err}"
        );
        assert!(content(path) == before, "{how}: the database changed");
    }

    #[test]
    fn test_migration_107_drops_the_old_queue_tables_of_a_moved_queue() {
        const { assert!(LATEST_SCHEMA_VERSION >= 107) };
        for (how, open) in OPENS {
            let dir = tempfile::tempdir().unwrap();
            let path = old_queue_file(&dir);
            let conn = open(&path).unwrap_or_else(|e| panic!("{how}: {e}"));
            assert_schema_107(&conn);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM runkon_queue_items"), 5);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM tickets"), 5);

            // A second run has nothing to drop.
            set_version(&conn, 106);
            run(&conn).expect("107 must tolerate that the tables are gone");
            assert_schema_107(&conn);
        }
    }

    #[test]
    fn a_queue_whose_move_isnt_recorded_is_refused_and_nothing_changes() {
        for (how, open) in OPENS {
            // As 0.34 left it, and with everything before 107 done.
            for version in [103, 106] {
                let dir = tempfile::tempdir().unwrap();
                let path = old_queue_file(&dir);
                let conn = Connection::open(&path).unwrap();
                if version == 106 {
                    run_to_106(&conn).unwrap();
                }
                set_version(&conn, version);
                forget_the_move(&conn);
                drop(conn);
                assert_refused(&path, &format!("{how}, version {version}"), open);
            }
        }
    }

    /// Compat mode skips the check of runkon's schemas, not this one.
    #[test]
    fn a_queue_that_wasnt_moved_is_refused_beside_a_newer_runkon_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_queue_file(&dir);
        let conn = Connection::open(&path).unwrap();
        forget_the_move(&conn);
        conn.execute(
            "INSERT INTO runkon_queue_schema_versions (version, description, applied_at) \
             VALUES (?1, 'newer', '2031-01-01T00:00:00.000000Z')",
            [runkon_queue::QUEUE_SCHEMA_VERSION + 1],
        )
        .unwrap();
        drop(conn);
        assert_refused(&path, "compat", crate::db::open_database_compat);
    }

    /// Migration 107 checks the record again under its lock.
    #[test]
    fn migration_107_itself_refuses_a_queue_that_wasnt_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_queue_file(&dir);
        let conn = Connection::open(&path).unwrap();
        run_to_106(&conn).unwrap();
        forget_the_move(&conn);
        drop_old_queue_tables(&conn).unwrap_err();
        assert_eq!(read_schema_version(&conn).unwrap(), 106);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM queue_items"), 2);
    }

    #[test]
    fn a_database_without_a_queue_to_move_is_not_refused() {
        for (how, open) in OPENS {
            let file = |prepare: &dyn Fn(&Connection)| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("conductor.db");
                prepare(&Connection::open(&path).unwrap());
                let conn = open(&path).unwrap_or_else(|e| panic!("{how}: {e}"));
                assert_schema_107(&conn);
                assert!(is_moved(&conn), "{how}");
            };
            // A new one.
            file(&|_: &Connection| {});
            // A new one whose first start stopped part way.
            file(&|conn: &Connection| {
                run_to_106(conn).unwrap();
                set_version(conn, 100);
            });
            // One from before the queue.
            file(&|conn: &Connection| {
                run_to_106(conn).unwrap();
                forget_the_move(conn);
                conn.execute_batch(
                    "DROP TABLE ticket_checks; DROP TABLE queue_runner; DROP TABLE queue_items;",
                )
                .unwrap();
                set_version(conn, 92);
            });
        }
    }

    #[test]
    fn an_in_memory_database_is_not_refused() {
        let conn = Connection::open_in_memory().unwrap();
        run_to_106(&conn).unwrap();
        forget_the_move(&conn);
        run(&conn).unwrap();
        assert_schema_107(&conn);
    }

    const FLOW_7_STEP_COLUMNS: [&str; 4] =
        ["progress", "last_output_at", "script_file", "script_layer"];
    const FLOW_7_INDEXES: [&str; 3] = [
        "idx_workflow_runs_workflow_name_id",
        "idx_workflow_runs_parent_id",
        "idx_workflow_runs_status_id",
    ];

    /// The columns of `table` now, for [`rows_of`] after a later migration added some.
    fn column_list(conn: &Connection, table: &str) -> String {
        let stmt = conn
            .prepare(&format!("SELECT * FROM {table} LIMIT 0"))
            .unwrap();
        stmt.column_names().join(", ")
    }

    /// Every row of `table` as text, ordered by id, over the columns `columns`.
    fn rows_of(conn: &Connection, table: &str, columns: &str) -> Vec<Vec<Option<String>>> {
        let mut stmt = conn
            .prepare(&format!("SELECT {columns} FROM {table} ORDER BY id"))
            .unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| {
            (0..n)
                .map(|i| {
                    r.get::<_, rusqlite::types::Value>(i).map(|v| match v {
                        rusqlite::types::Value::Null => None,
                        other => Some(format!("{other:?}")),
                    })
                })
                .collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn test_migration_108_adds_runkon_flow_schema_7_and_keeps_the_rows() {
        const { assert!(LATEST_SCHEMA_VERSION >= 108) };
        let assert_schema = |conn: &Connection| {
            for column in FLOW_7_STEP_COLUMNS {
                assert!(
                    column_exists(conn, "workflow_run_steps", column).unwrap(),
                    "{column}"
                );
            }
            for index in FLOW_7_INDEXES {
                assert!(index_exists(conn, index), "{index}");
            }
            assert_eq!(
                count(conn, "SELECT COUNT(*) FROM runkon_wake WHERE id = 1"),
                1
            );
            assert_eq!(
                read_schema_version(conn).unwrap(),
                LATEST_SCHEMA_VERSION as i64
            );
        };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema(&conn);

        // A database as 107 left it: none of what 108 adds, and a run with a step.
        conn.execute_batch(
            "ALTER TABLE workflow_run_steps DROP COLUMN progress;
             ALTER TABLE workflow_run_steps DROP COLUMN last_output_at;
             ALTER TABLE workflow_run_steps DROP COLUMN script_file;
             ALTER TABLE workflow_run_steps DROP COLUMN script_layer;
             DROP INDEX idx_workflow_runs_workflow_name_id;
             DROP INDEX idx_workflow_runs_parent_id;
             DROP INDEX idx_workflow_runs_status_id;
             DROP TABLE runkon_wake;
             UPDATE _conductor_meta SET value = '107' WHERE key = 'schema_version';",
        )
        .unwrap();
        crate::test_helpers::insert_test_repo(&conn, "r", "r", "/tmp/r");
        conn.execute_batch(
            "INSERT INTO agent_runs (id, prompt, started_at) VALUES ('ar1', 'p', 'now');
             INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, started_at,
                                        repo_id, pipeline_base_version, usage_admission)
                 VALUES ('w1', 'flow', 'ar1', 'completed', 'now', 'r', '0.36.0', 'admitted');
             INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, position, status)
                 VALUES ('s1', 'w1', 'check', 'script', 0, 'completed');",
        )
        .unwrap();
        // The step columns of 107, so the rows compare as they were.
        let old_columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('workflow_run_steps')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let old_columns = old_columns.join(", ");
        let runs_before = rows_of(&conn, "workflow_runs", "*");
        let steps_before = rows_of(&conn, "workflow_run_steps", &old_columns);

        run(&conn).expect("108 must add what 107 lacks");
        assert_schema(&conn);
        assert_eq!(rows_of(&conn, "workflow_runs", "*"), runs_before);
        assert_eq!(
            rows_of(&conn, "workflow_run_steps", &old_columns),
            steps_before
        );
        assert_eq!(
            rows_of(&conn, "workflow_run_steps", &FLOW_7_STEP_COLUMNS.join(", ")),
            vec![vec![None, None, None, None]],
            "the new columns are NULL"
        );

        // Half applied, and again on a complete schema: only what is missing is added.
        conn.execute_batch(
            "ALTER TABLE workflow_run_steps DROP COLUMN script_layer;
             DROP INDEX idx_workflow_runs_status_id;",
        )
        .unwrap();
        set_version(&conn, 107);
        run(&conn).expect("108 must finish a half-applied run");
        assert_schema(&conn);
        set_version(&conn, 107);
        run(&conn).expect("108 must tolerate what is there");
        assert_schema(&conn);
        assert_eq!(rows_of(&conn, "workflow_runs", "*"), runs_before);
        assert_eq!(
            rows_of(&conn, "workflow_run_steps", &old_columns),
            steps_before
        );
    }

    /// The columns of runkon-flow's version 8 `workflow_step_usage`, in order.
    const STEP_USAGE_COLUMNS: [&str; 11] = [
        "id",
        "run_id",
        "step_id",
        "attempt",
        "model",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "cost_usd",
        "recorded_at",
    ];

    #[test]
    fn test_migration_109_adds_workflow_step_usage_to_a_database_of_0_40_1() {
        const { assert!(LATEST_SCHEMA_VERSION >= 109) };
        let assert_schema = |conn: &Connection| {
            let columns: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info('workflow_step_usage') ORDER BY cid")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(columns, STEP_USAGE_COLUMNS);
            assert!(index_exists(conn, "idx_workflow_step_usage_run"));
            let foreign_keys: Vec<(String, String, String, String)> = conn
                .prepare(
                    "SELECT \"table\", \"from\", \"to\", on_delete \
                     FROM pragma_foreign_key_list('workflow_step_usage')",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                foreign_keys,
                [(
                    "workflow_runs".to_string(),
                    "run_id".to_string(),
                    "id".to_string(),
                    "CASCADE".to_string()
                )]
            );
            assert_eq!(
                count(conn, "SELECT MAX(version) FROM runkon_flow_schema_versions"),
                runkon_flow::traits::FLOW_SCHEMA_VERSION
            );
            assert_eq!(
                read_schema_version(conn).unwrap(),
                LATEST_SCHEMA_VERSION as i64
            );
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = crate::test_helpers::database_of_0_40_1(&path);
        assert_eq!(read_schema_version(&conn).unwrap(), 108);
        assert!(!table_exists(&conn, "workflow_step_usage").unwrap());
        assert!(!table_exists(&conn, "runkon_flow_schema_versions").unwrap());
        // Migration 115 and runkon-flow's own migration add columns to them.
        let run_columns = column_list(&conn, "workflow_runs");
        let step_columns = column_list(&conn, "workflow_run_steps");
        let runs_before = rows_of(&conn, "workflow_runs", &run_columns);
        let steps_before = rows_of(&conn, "workflow_run_steps", &step_columns);
        assert_eq!((runs_before.len(), steps_before.len()), (1, 1));

        run(&conn).expect("109 must migrate a database of 0.40.1");
        assert_schema(&conn);
        assert_eq!(rows_of(&conn, "workflow_runs", &run_columns), runs_before);
        assert_eq!(
            rows_of(&conn, "workflow_run_steps", &step_columns),
            steps_before
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM workflow_step_usage"), 0);

        // Again on a complete schema, and with a usage row: nothing changes.
        conn.execute(
            "INSERT INTO workflow_step_usage (id, run_id, step_id, attempt, cost_usd, recorded_at) \
             SELECT 'u1', workflow_run_id, id, 0, 0.5, 'now' FROM workflow_run_steps",
            [],
        )
        .unwrap();
        set_version(&conn, 108);
        run(&conn).expect("109 must tolerate what is there");
        assert_schema(&conn);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM runkon_flow_schema_versions WHERE version = 8"
            ),
            1
        );
        assert_eq!(rows_of(&conn, "workflow_runs", &run_columns), runs_before);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM workflow_step_usage"), 1);
    }

    /// The columns of `table` as `(name, type, not null, primary key)`, in order.
    fn columns_of(conn: &Connection, table: &str) -> Vec<(String, String, bool, bool)> {
        crate::db::query_collect(
            conn,
            "SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1) ORDER BY cid",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    /// The foreign keys of `table` as `(table, from, to, on delete)`.
    fn foreign_keys_of(conn: &Connection, table: &str) -> Vec<(String, String, String, String)> {
        crate::db::query_collect(
            conn,
            "SELECT \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list(?1)",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    /// The indexes of `table` as `(name, unique, partial, columns)`, without SQLite's own.
    fn indexes_of(conn: &Connection, table: &str) -> Vec<(String, bool, bool, String)> {
        crate::db::query_collect(
            conn,
            "SELECT l.name, l.\"unique\", l.partial, \
                    (SELECT group_concat(i.name) FROM pragma_index_info(l.name) i) \
             FROM pragma_index_list(?1) l WHERE l.origin = 'c' ORDER BY l.name",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    /// `workflow_run_waits` and the recorded flow schema are what runkon-flow's own schema has,
    /// so a runkon upgrade that changes them fails here.
    fn assert_schema_110(conn: &Connection) {
        const TABLE: &str = "workflow_run_waits";
        const FLOW_VERSION: &str = "SELECT MAX(version) FROM runkon_flow_schema_versions";
        let runkon = Connection::open_in_memory().unwrap();
        runkon_flow::create_canonical_schema(&runkon).unwrap();
        assert_eq!(columns_of(conn, TABLE), columns_of(&runkon, TABLE));
        assert_eq!(
            foreign_keys_of(conn, TABLE),
            foreign_keys_of(&runkon, TABLE)
        );
        assert_eq!(indexes_of(conn, TABLE), indexes_of(&runkon, TABLE));
        assert_eq!(count(conn, FLOW_VERSION), count(&runkon, FLOW_VERSION));
        let recorded = |conn: &Connection| -> String {
            let sql = "SELECT description FROM runkon_flow_schema_versions WHERE version = 9";
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        assert_eq!(recorded(conn), recorded(&runkon));

        assert_eq!(
            foreign_keys_of(conn, "conductor_usage_waits"),
            foreign_keys_of(&runkon, TABLE)
        );
        assert_eq!(
            indexes_of(conn, "conductor_usage_waits"),
            [
                (
                    "idx_conductor_usage_waits_open".to_string(),
                    true,
                    true,
                    "run_id".to_string()
                ),
                (
                    "idx_conductor_usage_waits_run".to_string(),
                    false,
                    false,
                    "run_id".to_string()
                ),
            ]
        );
        assert!(!table_exists(conn, "workflow_run_waits_old").unwrap());
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_110_keeps_the_waits_of_a_database_of_0_41_0() {
        const { assert!(LATEST_SCHEMA_VERSION >= 110) };
        /// `(id, run, kind, detail, start, end)`.
        type Wait = (String, String, String, String, String, Option<String>);
        let read = |conn: &Connection, sql: &str| -> Vec<Wait> {
            crate::db::query_collect(conn, sql, [], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = crate::test_helpers::database_of_0_41_0(&path);
        assert_eq!(read_schema_version(&conn).unwrap(), 109);
        // What the rows must become: a slot wait is a wait for the agent pool.
        let old = |kind: &str| {
            read(
                &conn,
                &format!(
                    "SELECT id, workflow_run_id, iif(kind = 'slot', 'pool', kind), \
                            iif(kind = 'slot', 'agent', ''), started_at, ended_at \
                     FROM workflow_run_waits WHERE kind = '{kind}' ORDER BY id"
                ),
            )
        };
        let (slots, usage) = (old("slot"), old("usage_limit"));
        for waits in [&slots, &usage] {
            let open: Vec<bool> = waits.iter().map(|w| w.5.is_none()).collect();
            assert_eq!(open, [false, true], "a closed wait and an open one");
        }
        // Migration 115 and runkon-flow's own migration add columns to them.
        let run_columns = column_list(&conn, "workflow_runs");
        let step_columns = column_list(&conn, "workflow_run_steps");
        let runs_before = rows_of(&conn, "workflow_runs", &run_columns);
        let steps_before = rows_of(&conn, "workflow_run_steps", &step_columns);
        assert_eq!((runs_before.len(), steps_before.len()), (2, 2));

        let assert_kept = |conn: &Connection| {
            assert_schema_110(conn);
            let waits = "SELECT id, run_id, kind, detail, started_at, ended_at \
                         FROM workflow_run_waits ORDER BY id";
            assert_eq!(read(conn, waits), slots);
            let usage_waits = "SELECT id, run_id, 'usage_limit', '', started_at, ended_at \
                               FROM conductor_usage_waits ORDER BY id";
            assert_eq!(read(conn, usage_waits), usage);
            let with_step = "SELECT COUNT(*) FROM workflow_run_waits WHERE step_id IS NOT NULL";
            assert_eq!(count(conn, with_step), 0);
            assert_eq!(rows_of(conn, "workflow_runs", &run_columns), runs_before);
            assert_eq!(
                rows_of(conn, "workflow_run_steps", &step_columns),
                steps_before
            );
        };
        run(&conn).expect("110 must migrate a database of 0.41.0");
        assert_kept(&conn);

        // Again on a complete schema, and with a part missing.
        set_version(&conn, 109);
        run(&conn).expect("110 must tolerate what is there");
        assert_kept(&conn);
        conn.execute_batch(
            "DROP INDEX idx_workflow_run_waits_run; DROP INDEX idx_conductor_usage_waits_run;",
        )
        .unwrap();
        set_version(&conn, 109);
        run(&conn).expect("110 must add what is missing");
        assert_kept(&conn);
    }

    #[test]
    fn test_migration_110_makes_the_tables_in_a_new_database() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema_110(&conn);
    }

    // ── Migration 111 (transcript index) ────────────────────────────────────

    fn assert_schema_111(conn: &Connection) {
        let index = indexes_of(conn, "agent_runs")
            .into_iter()
            .find(|(name, ..)| name == "idx_agent_runs_transcript");
        assert_eq!(
            index,
            Some((
                "idx_agent_runs_transcript".to_string(),
                false,
                true,
                "runtime,status".to_string()
            ))
        );
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_111_makes_the_index_in_a_new_database() {
        const { assert!(LATEST_SCHEMA_VERSION >= 111) };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema_111(&conn);
    }

    #[test]
    fn test_migration_111_adds_the_index_to_a_database_of_0_41_0() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_41_0(&dir.path().join("conductor.db"));
        assert!(!index_exists(&conn, "idx_agent_runs_transcript"));
        let runs_before = rows_of(&conn, "agent_runs", "*");
        assert!(!runs_before.is_empty());

        run(&conn).expect("111 must migrate a database of 0.41.0");
        assert_schema_111(&conn);
        assert_eq!(rows_of(&conn, "agent_runs", "*"), runs_before);

        // Again with the index there, and with it missing.
        set_version(&conn, 110);
        run(&conn).expect("111 must tolerate what is there");
        assert_schema_111(&conn);
        conn.execute_batch("DROP INDEX idx_agent_runs_transcript;")
            .unwrap();
        set_version(&conn, 110);
        run(&conn).expect("111 must add what is missing");
        assert_schema_111(&conn);
        assert_eq!(rows_of(&conn, "agent_runs", "*"), runs_before);
    }

    #[test]
    fn test_migration_111_skips_when_columns_missing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '110');
             CREATE TABLE agent_runs (id TEXT PRIMARY KEY, status TEXT);",
        )
        .unwrap();
        run(&conn).expect("111 must tolerate agent_runs without runtime/transcript_path");
        assert!(!index_exists(&conn, "idx_agent_runs_transcript"));
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }
    // ── Migration 112 (run list indexes) ────────────────────────────────────

    /// `(table, index, partial, columns)` of the indexes migration 112 adds.
    const INDEXES_112: [(&str, &str, bool, &str); 5] = [
        (
            "agent_runs",
            "idx_agent_runs_active",
            true,
            "status,started_at",
        ),
        ("agent_runs", "idx_agent_runs_cost_ended", true, "ended_at"),
        ("agent_runs", "idx_agent_runs_started", false, "started_at"),
        (
            "agent_runs",
            "idx_agent_runs_takeover",
            true,
            "runtime,started_at",
        ),
        (
            "workflow_runs",
            "idx_workflow_runs_started",
            false,
            "started_at",
        ),
    ];

    fn assert_schema_112(conn: &Connection) {
        for (table, name, partial, columns) in INDEXES_112 {
            let index = indexes_of(conn, table)
                .into_iter()
                .find(|(n, ..)| n == name);
            assert_eq!(
                index,
                Some((name.to_string(), false, partial, columns.to_string()))
            );
        }
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_112_makes_the_indexes_in_a_new_database() {
        const { assert!(LATEST_SCHEMA_VERSION >= 112) };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema_112(&conn);
    }

    #[test]
    fn test_migration_112_adds_the_indexes_to_a_database_of_0_42_0() {
        const TABLES: [&str; 3] = ["agent_runs", "workflow_runs", "workflow_run_steps"];
        let schema = |conn: &Connection| -> Vec<(String, Option<String>)> {
            crate::db::query_collect(
                conn,
                "SELECT name, sql FROM sqlite_master ORDER BY type, name",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert_eq!(read_schema_version(&conn).unwrap(), 110);
        for (_, name, ..) in INDEXES_112 {
            assert!(!index_exists(&conn, name), "{name}");
        }
        // Migration 115 adds columns to `workflow_runs`.
        let columns = TABLES.map(|t| (t, column_list(&conn, t)));
        let rows = |conn: &Connection| columns.each_ref().map(|(t, c)| rows_of(conn, t, c));
        let rows_before = rows(&conn);
        assert_eq!(rows_before.each_ref().map(Vec::len), [4, 2, 2]);
        let schema_before = schema(&conn);

        run(&conn).expect("112 must migrate a database of 0.42.0");
        assert_schema_112(&conn);
        assert_eq!(rows(&conn), rows_before);
        // It drops nothing. runkon's tables have migrations of their own, which may change them.
        let schema_after = schema(&conn);
        for object in &schema_before {
            let kept = if DUPLICATE_INDEXES.contains(&object.0.as_str()) {
                // Migration 117 drops it: runkon-flow's index covers the same columns.
                true
            } else if object.0.starts_with("runkon_") {
                schema_after.iter().any(|(name, _)| *name == object.0)
            } else if object.0 == "tickets" {
                // Migration 125 adds columns to it.
                schema_after.iter().any(|(name, _)| *name == object.0)
            } else if REBUILT_WORKFLOW_TABLES.contains(&object.0.as_str()) {
                // Migration 115 adds columns and migration 117 rebuilds the table.
                schema_after.iter().any(|(name, _)| *name == object.0)
            } else {
                schema_after.contains(object)
            };
            assert!(kept, "{object:?}");
        }

        // Again with the indexes there, and with one missing.
        set_version(&conn, 111);
        run(&conn).expect("112 must tolerate what is there");
        assert_schema_112(&conn);
        // Migration 117 runs again too, and quotes the name of the column it keeps from
        // runkon-flow's own migration.
        let schema_again: Vec<_> = schema_after
            .into_iter()
            .map(|(name, sql)| {
                let sql = if name == "workflow_run_steps" {
                    sql.map(|s| s.replace(", failure_cause TEXT", ", \"failure_cause\" TEXT"))
                } else {
                    sql
                };
                (name, sql)
            })
            .collect();
        assert_eq!(schema(&conn), schema_again);
        conn.execute_batch("DROP INDEX idx_agent_runs_started;")
            .unwrap();
        set_version(&conn, 111);
        run(&conn).expect("112 must add what is missing");
        assert_schema_112(&conn);
        assert_eq!(schema(&conn), schema_again);
        assert_eq!(rows(&conn), rows_before);
    }

    #[test]
    fn test_migration_112_skips_when_columns_missing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO _conductor_meta VALUES ('schema_version', '111');
             CREATE TABLE agent_runs (id TEXT PRIMARY KEY, status TEXT, started_at TEXT);",
        )
        .unwrap();
        run(&conn).expect("112 must tolerate a schema without workflow_runs");
        for (_, name, ..) in INDEXES_112 {
            assert!(!index_exists(&conn, name), "{name}");
        }
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    // ── Migration 113 (ticket_unresolved_blockers) ──────────────────────────

    const TABLE_113: &str = "ticket_unresolved_blockers";

    fn assert_schema_113(conn: &Connection) {
        assert!(table_exists(conn, TABLE_113).unwrap());
        for column in ["ticket_id", "reference", "state_error", "passed_over_at"] {
            assert!(column_exists(conn, TABLE_113, column).unwrap(), "{column}");
        }
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    fn insert_113(conn: &Connection, ticket: &str, origin: &str) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO ticket_unresolved_blockers \
             (ticket_id, reference, origin, cause, state, synced_at) \
             VALUES (?1, 'o/r#1', ?2, 'not_synced', 'open', 't')",
            [ticket, origin],
        )
    }

    #[test]
    fn test_migration_113_makes_the_table_in_a_new_database() {
        const { assert!(LATEST_SCHEMA_VERSION >= 113) };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema_113(&conn);
    }

    #[test]
    fn test_migration_113_adds_the_table_to_a_database_of_0_42_0() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, TABLE_113).unwrap());
        run(&conn).expect("113 must migrate a database of 0.42.0");
        assert_schema_113(&conn);

        // Again with the table there.
        set_version(&conn, 112);
        run(&conn).expect("113 must tolerate what is there");
        assert_schema_113(&conn);
    }

    #[test]
    fn test_migration_113_rows_go_with_their_ticket_and_are_checked() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/migration-113");
        let syncer = crate::tickets::TicketSyncer::new(&conn);
        syncer
            .upsert_tickets("r1", &[crate::test_helpers::make_ticket("1", "one")])
            .unwrap();
        let ticket = syncer.get_by_source_id("r1", "1").unwrap();
        insert_113(&conn, &ticket.id, "github_body").unwrap();
        assert!(insert_113(&conn, &ticket.id, "github_body").is_err(), "key");
        assert!(insert_113(&conn, "no-ticket", "github_body").is_err());
        assert!(insert_113(&conn, &ticket.id, "declared").is_err());

        conn.execute("DELETE FROM tickets WHERE id = ?1", [&ticket.id])
            .unwrap();
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM ticket_unresolved_blockers", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    // ── Migration 114 (milestones) ──────────────────────────────────────────

    const TABLES_114: [&str; 4] = [
        "milestone_syncs",
        "milestones",
        "milestone_tickets",
        "milestone_ticket_blockers",
    ];

    fn assert_schema_114(conn: &Connection) {
        for table in TABLES_114 {
            assert!(table_exists(conn, table).unwrap(), "{table}");
            assert!(column_exists(conn, table, "repo_id").unwrap(), "{table}");
        }
        for (table, column) in [
            ("milestone_syncs", "requested_at"),
            ("milestones", "description"),
            ("milestone_tickets", "part_of"),
            ("milestone_ticket_blockers", "reference"),
        ] {
            assert!(column_exists(conn, table, column).unwrap(), "{column}");
        }
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_114_makes_the_tables_in_a_new_database() {
        const { assert!(LATEST_SCHEMA_VERSION >= 114) };
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        assert_schema_114(&conn);
    }

    #[test]
    fn test_migration_114_adds_the_tables_to_a_database_of_0_42_0() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        for table in TABLES_114 {
            assert!(!table_exists(&conn, table).unwrap(), "{table}");
        }
        run(&conn).expect("114 must migrate a database of 0.42.0");
        assert_schema_114(&conn);

        // Again with the tables there.
        set_version(&conn, 113);
        run(&conn).expect("114 must tolerate what is there");
        assert_schema_114(&conn);
    }

    #[test]
    fn test_migration_114_rows_go_with_their_repo_and_are_checked() {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/tmp/migration-114");
        let ticket = |repo: &str, number: i64, state: &str| {
            conn.execute(
                "INSERT INTO milestone_tickets \
                 (repo_id, number, milestone_number, title, body, url, state, labels, umbrella) \
                 VALUES (?1, ?2, 1, 't', '', 'u', ?3, '[]', 0)",
                rusqlite::params![repo, number, state],
            )
        };
        ticket("r1", 1, "done").unwrap();
        assert!(ticket("r1", 1, "done").is_err(), "key");
        assert!(ticket("no-repo", 2, "done").is_err());
        assert!(ticket("r1", 2, "unknown").is_err());
        conn.execute_batch(
            "INSERT INTO milestone_syncs (repo_id) VALUES ('r1');
             INSERT INTO milestones (repo_id, number, title, url) VALUES ('r1', 1, 'm', 'u');
             INSERT INTO milestone_ticket_blockers \
             (repo_id, ticket_number, reference, position, state) \
             VALUES ('r1', 1, 'part 2', 0, 'unknown');",
        )
        .unwrap();

        conn.execute("DELETE FROM repos WHERE id = 'r1'", [])
            .unwrap();
        for table in TABLES_114 {
            assert_eq!(crate::test_helpers::count_rows(&conn, table), 0, "{table}");
        }
    }

    // ── Migration 115 (runkon-flow schema 10, the run pause) ─────────────────

    const PAUSE_COLUMNS_115: [&str; 3] =
        ["pause_requested_by", "pause_reason", "pause_requested_at"];

    fn assert_schema_115(conn: &Connection) {
        for column in PAUSE_COLUMNS_115 {
            assert!(
                column_exists(conn, "workflow_runs", column).unwrap(),
                "{column}"
            );
        }
        assert!(table_exists(conn, "conductor_queue_pause").unwrap());
        let flow: i64 = conn
            .query_row(
                "SELECT MAX(version) FROM runkon_flow_schema_versions",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(flow, runkon_flow::traits::schema::FLOW_SCHEMA_VERSION);
        assert_eq!(
            read_schema_version(conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_115_adds_the_pause_columns_and_table_to_a_database_of_0_42_0() {
        const { assert!(LATEST_SCHEMA_VERSION >= 115) };
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        for column in PAUSE_COLUMNS_115 {
            assert!(
                !column_exists(&conn, "workflow_runs", column).unwrap(),
                "{column}"
            );
        }
        run(&conn).expect("115 must migrate a database of 0.42.0");
        assert_schema_115(&conn);

        // Again with the columns and the table there, as a database that a newer build of the
        // pause migrated and an older one marked back: a no-op.
        conn.execute(
            "INSERT INTO conductor_queue_pause (id, paused_runs) VALUES (1, '[\"r1\"]')",
            [],
        )
        .unwrap();
        set_version(&conn, 114);
        run(&conn).expect("115 must tolerate what is there");
        assert_schema_115(&conn);
        let kept: String = conn
            .query_row("SELECT paused_runs FROM conductor_queue_pause", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, "[\"r1\"]", "the row is kept");
    }

    #[test]
    fn test_migration_115_keeps_one_queue_pause_row() {
        let conn = crate::test_helpers::create_test_conn();
        conn.execute("INSERT INTO conductor_queue_pause (id) VALUES (1)", [])
            .unwrap();
        assert!(conn
            .execute("INSERT INTO conductor_queue_pause (id) VALUES (2)", [])
            .is_err());
    }

    // ── Migration 116 (queue actions) ───────────────────────────────────────

    #[test]
    fn test_migration_116_adds_the_queue_actions_table_to_a_database_of_0_42_0() {
        const { assert!(LATEST_SCHEMA_VERSION >= 116) };
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, "queue_actions").unwrap());
        run(&conn).expect("116 must migrate a database of 0.42.0");
        assert!(table_exists(&conn, "queue_actions").unwrap());
        for column in ["actor", "kind", "note", "run_id", "step_id"] {
            assert!(
                column_exists(&conn, "queue_actions", column).unwrap(),
                "{column}"
            );
        }
        assert_eq!(
            crate::test_helpers::count_rows(&conn, "queue_actions"),
            0,
            "it starts empty"
        );
        let since: String = conn
            .query_row(
                "SELECT value FROM _conductor_meta WHERE key = 'queue_actions_since'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(&since).is_ok(),
            "{since}"
        );

        // Again with the table there.
        set_version(&conn, 115);
        run(&conn).expect("116 must tolerate what is there");
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn test_migration_116_checks_the_actor() {
        let conn = crate::test_helpers::create_test_conn();
        let insert = |actor: &str| {
            conn.execute(
                "INSERT INTO queue_actions (id, at, actor, kind) VALUES (?1, 't', ?1, 'retry')",
                rusqlite::params![actor],
            )
        };
        insert("person").unwrap();
        insert("agent").unwrap();
        assert!(insert("tui-user").is_err());
    }

    // ── Migration 120 (device suites on a base branch) ──────────────────────

    #[test]
    fn test_migration_120_adds_the_branch_suite_tables_after_runkon_flow() {
        const { assert!(LATEST_SCHEMA_VERSION >= 120) };
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, "queue_branch_suites").unwrap());
        run(&conn).expect("120 must migrate a database of 0.42.0");
        for (table, columns) in [
            (
                "queue_branch_suites",
                &["last_good_sha", "run_id", "attempt", "held_at"][..],
            ),
            (
                "queue_branch_suite_merges",
                &["seq", "item_id", "pr_number"][..],
            ),
        ] {
            assert!(table_exists(&conn, table).unwrap(), "{table}");
            for column in columns {
                assert!(column_exists(&conn, table, column).unwrap(), "{column}");
            }
        }
        // Again with the tables there.
        set_version(&conn, 117);
        run(&conn).expect("120 must tolerate what is there");
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn migration_122_adds_the_turn_limit_tables() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, "step_turn_limits").unwrap());
        run(&conn).expect("122 must migrate a database of 0.42.0");
        for (table, columns) in [
            (
                "step_turn_limits",
                &[
                    "workflow_run_id",
                    "step_name",
                    "max_turns",
                    "set_by",
                    "set_at",
                ][..],
            ),
            (
                "turn_limit_stops",
                &[
                    "step_id",
                    "iteration",
                    "turns",
                    "turn_limit",
                    "tree",
                    "changed_files",
                    "files",
                ][..],
            ),
        ] {
            assert!(table_exists(&conn, table).unwrap(), "{table}");
            for column in columns {
                assert!(column_exists(&conn, table, column).unwrap(), "{column}");
            }
        }
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn migration_123_adds_the_stuck_signs_table() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, "agent_stuck_signs").unwrap());
        run(&conn).expect("123 must migrate a database of 0.42.0");
        assert!(table_exists(&conn, "agent_stuck_signs").unwrap());
        for column in [
            "workflow_run_id",
            "step_name",
            "iteration",
            "sign",
            "step_id",
            "agent_run_id",
            "detail",
            "turn",
            "seen_at",
            "reported_at",
        ] {
            assert!(
                column_exists(&conn, "agent_stuck_signs", column).unwrap(),
                "{column}"
            );
        }
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    // ── Migration 124 (server keys) ─────────────────────────────────────────

    #[test]
    fn migration_124_adds_the_server_keys_table() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        assert!(!table_exists(&conn, "server_keys").unwrap());
        run(&conn).expect("124 must migrate a database of 0.42.0");
        for column in [
            "id",
            "name",
            "role",
            "digest",
            "created_at",
            "last_used_at",
            "revoked_at",
        ] {
            assert!(
                column_exists(&conn, "server_keys", column).unwrap(),
                "{column}"
            );
        }
        for column in ["key_id", "key_name"] {
            assert!(
                column_exists(&conn, "queue_actions", column).unwrap(),
                "{column}"
            );
        }
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
        // Again with the table and the columns there.
        set_version(&conn, 123);
        run(&conn).expect("124 must tolerate what is there");
        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
    }

    #[test]
    fn migration_124_keeps_the_rows_of_queue_actions() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        let before_124 = &LATER_MIGRATIONS[..LATER_MIGRATIONS
            .iter()
            .position(|(version, _)| *version == 124)
            .unwrap()];
        assert_eq!(before_124.last().map(|(version, _)| *version), Some(123));
        run_own_with(&conn, &RUNKON_FLOW, before_124).expect("migrate to 123");
        assert_eq!(read_schema_version(&conn).unwrap(), 123);
        assert!(!column_exists(&conn, "queue_actions", "key_id").unwrap());
        conn.execute_batch(
            "INSERT INTO queue_actions (id, at, actor, kind, repo_id, item_id, ticket, detail, note)
             VALUES ('01A', '2026-12-01T10:00:00Z', 'person', 'retry', 'r1', 'i1', '#1', 'rerun', NULL);
             INSERT INTO queue_actions (id, at, actor, kind, run_id, step_id, step_name, note)
             VALUES ('01B', '2026-12-02T11:00:00Z', 'agent', 'gate_approve', 'run1', 's1', 'gate', 'ok');",
        )
        .unwrap();
        let rows = |conn: &Connection| -> Vec<Vec<Option<String>>> {
            let mut stmt = conn
                .prepare(
                    "SELECT id, at, actor, kind, repo_id, item_id, ticket, run_id, step_id,
                            step_name, detail, note
                     FROM queue_actions ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |row| {
                (0..12).map(|i| row.get::<_, Option<String>>(i)).collect()
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let before = rows(&conn);
        assert_eq!(before.len(), 2);

        run(&conn).expect("124 must migrate a database at 123");

        assert_eq!(
            read_schema_version(&conn).unwrap(),
            LATEST_SCHEMA_VERSION as i64
        );
        assert_eq!(rows(&conn), before, "the rows stay as they were");
        let keys: Vec<(Option<String>, Option<String>)> = conn
            .prepare("SELECT key_id, key_name FROM queue_actions ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(keys, vec![(None, None), (None, None)]);
    }

    // ── Migration 125 (ticket flow) ─────────────────────────────────────────

    #[test]
    fn migration_125_leaves_the_old_tickets_without_dates() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::test_helpers::database_of_0_42_0(&dir.path().join("conductor.db"));
        let before_125 = &LATER_MIGRATIONS[..LATER_MIGRATIONS
            .iter()
            .position(|(version, _)| *version == 125)
            .unwrap()];
        run_own_with(&conn, &RUNKON_FLOW, before_125).expect("migrate to 124");
        assert_eq!(read_schema_version(&conn).unwrap(), 124);
        assert!(!table_exists(&conn, "ticket_closed_reads").unwrap());
        conn.execute_batch(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, state, synced_at)
             VALUES ('t125', '01MAJBC97WK7MXY3DV0E8FTYFZ', 'github', '9125', 'old', 'closed',
                     '2026-01-01T00:00:00Z');",
        )
        .unwrap();

        run(&conn).expect("125 must migrate a database at 124");

        assert_eq!(read_schema_version(&conn).unwrap(), 125);
        assert!(table_exists(&conn, "ticket_closed_reads").unwrap());
        for column in ["repo_id", "counting_from", "read_at"] {
            assert!(
                column_exists(&conn, "ticket_closed_reads", column).unwrap(),
                "{column}"
            );
        }
        let dates: (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT filed_at, closed_at, closed_as FROM tickets WHERE id = 't125'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(dates, (None, None, None));
        let reads: i64 = conn
            .query_row("SELECT COUNT(*) FROM ticket_closed_reads", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reads, 0, "no repo counts as read");
        // Again with the table and the columns there.
        set_version(&conn, 124);
        run(&conn).expect("125 must tolerate what is there");
        assert_eq!(read_schema_version(&conn).unwrap(), 125);
    }
}

#[cfg(test)]
mod workflow_tables_tests;
