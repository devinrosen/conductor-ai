//! Copying the queue into runkon-queue's tables, once.

use chrono::Utc;
use runkon_pool::SchemaStore as _;
use runkon_queue::{
    Fenced, NewItem, QueueStore, RunnerStore as _, SchemaStore as _, SqliteQueueStore,
};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::item::CHECK_PHASE;
use super::mapping::{to_remembered, to_runkon, RunkonItem};
use crate::db;
use crate::error::{ConductorError, Result};
use crate::queue::readiness::{item_facts, GateLookup};
use crate::queue::store::Stores;
use crate::queue::{old_tables, QueueState};

/// The `_conductor_meta` key that says the copy is complete. Its value is when it finished.
const MARKER: &str = "queue_copied_to_runkon";

/// What a [`migrate_queue_to_runkon`] call did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueCopyReport {
    /// An earlier call finished the copy, so this one did nothing.
    pub already_ran: bool,
    /// Queue items copied, or finished after an earlier call stopped part way.
    pub items_copied: usize,
    /// Queue items an earlier call had copied.
    pub items_already_there: usize,
    /// Ready-check answers copied.
    pub answers_copied: usize,
    /// Ready-check answers an earlier call had copied.
    pub answers_already_there: usize,
    /// Of the items copied, those that said a run was going but had none recorded: their phase
    /// starts again.
    pub items_restarted: usize,
    /// `cancelled` items, which runkon-queue has no state for. They stay only in `queue_items`.
    pub cancelled_left: usize,
    /// A pause in force was carried over.
    pub pause_copied: bool,
}

/// Bring runkon-queue's and runkon-pool's own tables in `conn`'s database up to date, and copy
/// the queue into them when that wasn't done yet ([`migrate_queue_to_runkon`]). Writes nothing
/// when both were done, so it takes no write lock at every start.
///
/// An in-memory database gets the tables and no copy: it has no queue of an earlier release.
pub(crate) fn prepare(conn: &Connection) -> Result<()> {
    migrate_stores(conn)?;
    if db::connection_db_path(conn).is_some() {
        let report = migrate_queue_to_runkon(conn)?;
        if report.items_copied > 0 {
            tracing::info!("the queue moved to runkon-queue: {report:?}");
        }
    }
    Ok(())
}

fn migrate_stores(conn: &Connection) -> Result<()> {
    if db::migrations::runkon_schemas_are_current(conn)? {
        return Ok(());
    }
    let stores = Stores::on(conn)?;
    stores.queue.migrate()?;
    stores.pools()?.migrate()?;
    Ok(())
}

/// Refuse to go on while a runner of conductor 0.34 still works on the queue that has to be
/// copied. Asked before any migration: that runner, and the `conductor queue stop` that stops
/// it, can't open a database that was migrated. Writes nothing.
pub(crate) fn refuse_while_old_runner_lives(conn: &Connection) -> Result<()> {
    if db::connection_db_path(conn).is_none() || !has_old_queue(conn)? || already_ran(conn)? {
        return Ok(());
    }
    match old_tables::live_runner(conn, Utc::now())? {
        Some(pid) => Err(ConductorError::Schema(format!(
            "the queue runner of an earlier conductor still runs (PID {pid}), and this version \
             moves the queue to new tables. Nothing was changed. Stop that runner with the \
             conductor it was started with (`conductor queue stop`, 0.34 or older), or with \
             `kill {pid}`, and try again"
        ))),
        None => Ok(()),
    }
}

/// Whether the database has the tables of the queue as 0.34 kept it.
fn has_old_queue(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) = 3 FROM sqlite_master WHERE type = 'table' \
         AND name IN ('queue_items', 'queue_runner', '_conductor_meta')",
        [],
        |r| r.get(0),
    )?)
}

/// Copy every `queue_items` row, except `cancelled` ones, every `ticket_checks` row and a pause
/// in force of `conn`'s database into runkon-queue's tables in the same file. The old tables
/// only get read.
///
/// The copy is not one transaction: runkon-queue's store writes each item in its own. A call
/// that stops part way is finished by the next one, which skips what is there, and the marker
/// that the copy ran is written last. After that a call does nothing. No runner may work on the
/// queue from the first call until the copy is complete
/// ([`refuse_while_old_runner_lives`]), because an item that is already copied isn't copied
/// again.
///
/// The sizes of the pools come from the config, so the runner records them when it starts.
///
/// `conn` must be outside a transaction, because runkon's stores open their own on it; anything
/// else is an `InvalidInput` error.
pub fn migrate_queue_to_runkon(conn: &Connection) -> Result<QueueCopyReport> {
    let mut report = QueueCopyReport::default();
    if already_ran(conn)? {
        report.already_ran = true;
        return Ok(report);
    }
    if !conn.is_autocommit() {
        return Err(ConductorError::InvalidInput(
            "the queue can't be copied inside a transaction".into(),
        ));
    }
    migrate_stores(conn)?;
    let stores = Stores::on(conn)?;
    copy_items(conn, &stores.queue, &mut report)?;
    copy_answers(conn, &stores.queue, &mut report)?;
    copy_pause(conn, &stores.queue, &mut report)?;

    conn.execute(
        "INSERT OR IGNORE INTO _conductor_meta (key, value) VALUES (:key, :now)",
        named_params! { ":key": MARKER, ":now": Utc::now().to_rfc3339() },
    )?;
    Ok(report)
}

/// Whether the queue was copied, so that runkon-queue's tables are the queue.
pub(crate) fn already_ran(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": MARKER },
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Carry the pause in force over. Not over one that is set already: a call that stopped part
/// way copied it, or a person set it since.
fn copy_pause(
    conn: &Connection,
    store: &SqliteQueueStore,
    report: &mut QueueCopyReport,
) -> Result<()> {
    let now = Utc::now();
    if store.pause()?.is_some() {
        return Ok(());
    }
    if let Some(pause) = old_tables::read_pause(conn, now)? {
        store.set_paused(Some(pause.to_runkon()?), now)?;
        report.pause_copied = true;
    }
    Ok(())
}

fn copy_items(
    conn: &Connection,
    store: &dyn QueueStore,
    report: &mut QueueCopyReport,
) -> Result<()> {
    let now = Utc::now();
    for item in old_tables::list_items(conn)? {
        // Another process finished the copy, and the queue is in use since.
        if already_ran(conn)? {
            return Ok(());
        }
        if item.state == QueueState::Cancelled {
            report.cancelled_left += 1;
            continue;
        }
        // Strict: a gate that couldn't be read must not be copied as no gate.
        let facts = item_facts(conn, &item, GateLookup::Strict, now)?;
        let mapped = to_runkon(&item, &facts)?;
        if !copy_item(store, &mapped.item)? {
            report.items_already_there += 1;
            continue;
        }
        report.items_copied += 1;
        if mapped.restarted {
            tracing::warn!(
                "queue item {} is {} but has no run recorded; its phase starts again in \
                 runkon-queue",
                item.label(),
                item.state
            );
            report.items_restarted += 1;
        }
    }
    Ok(())
}

/// Copy one mapped item. False when it was already copied.
///
/// runkon enqueues an item as pending, at revision 1, and only an update puts it where it is.
/// So an item still at revision 1 is one whose copy stopped in between, and gets its update now.
fn copy_item(store: &dyn QueueStore, item: &RunkonItem) -> Result<bool> {
    let stored = store.enqueue(new_item(item)?, item.created_at)?;
    if stored.revision != 1 {
        return Ok(false);
    }
    let mut full = item.encode()?;
    full.revision = stored.revision;
    // Stale: another process finished this item meanwhile.
    Ok(match store.update(&full, item.updated_at)? {
        Fenced::Applied(_) => true,
        Fenced::Stale => false,
    })
}

/// The item as runkon enqueues it: with its ID and position, and pending.
pub(super) fn new_item(item: &RunkonItem) -> Result<NewItem<serde_json::Value>> {
    Ok(NewItem::new(item.payload.clone(), item.phases.clone())
        .with_id(item.id)
        .at_position(item.position)
        .depending_on(item.depends_on.clone())
        .with_max_attempts(item.max_attempts)
        .with_unique_key(&item.payload.ticket_id)
        .encode()?)
}

/// Copy the ready check's answers, also of tickets that aren't queued.
fn copy_answers(
    conn: &Connection,
    store: &dyn QueueStore,
    report: &mut QueueCopyReport,
) -> Result<()> {
    let check = CHECK_PHASE.into();
    for (ticket_id, verdict) in old_tables::list_verdicts(conn)? {
        if store.remembered(&ticket_id, &check)?.is_some() {
            report.answers_already_there += 1;
            continue;
        }
        store.remember(&to_remembered(&ticket_id, &verdict)?)?;
        report.answers_copied += 1;
    }
    Ok(())
}
