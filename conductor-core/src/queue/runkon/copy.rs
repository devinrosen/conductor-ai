//! Copying the queue into runkon-queue's tables, once.

use chrono::Utc;
use runkon_pool::{SchemaStore as _, SqlitePoolStore};
use runkon_queue::{Fenced, NewItem, QueueStore, SchemaStore as _, SqliteQueueStore};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::item::CHECK_PHASE;
use super::mapping::{to_remembered, to_runkon, RunkonItem};
use crate::db;
use crate::error::{ConductorError, Result};
use crate::queue::check::list_verdicts;
use crate::queue::readiness::{item_facts, GateLookup};
use crate::queue::{list_items, QueueState};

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
}

/// Copy every `queue_items` row, except `cancelled` ones, and every `ticket_checks` row of
/// `conn`'s database into runkon-queue's tables in the same file, creating those and
/// runkon-pool's first. The old tables only get read.
///
/// The copy is not one transaction: runkon-queue's store writes each item in its own. A call
/// that stops part way is finished by the next one, which skips what is there, and the marker
/// that the copy ran is written last. After that a call does nothing. Nothing may change the
/// queue from the first call until the copy is complete, because an item that is already copied
/// isn't copied again.
///
/// `conn` must be on a file and outside a transaction, because runkon's stores open their own
/// connections to it; anything else is an `InvalidInput` error.
///
/// Nothing calls this yet (#4019).
pub fn migrate_queue_to_runkon(conn: &Connection) -> Result<QueueCopyReport> {
    let mut report = QueueCopyReport::default();
    if already_ran(conn)? {
        report.already_ran = true;
        return Ok(report);
    }
    let path = db::connection_db_path(conn).ok_or_else(|| {
        ConductorError::InvalidInput("the queue of an in-memory database can't be copied".into())
    })?;
    if !conn.is_autocommit() {
        return Err(ConductorError::InvalidInput(
            "the queue can't be copied inside a transaction".into(),
        ));
    }
    let store = SqliteQueueStore::open(&path)?;
    store.migrate()?;
    // No pool specs: the copy takes no places, and the runner records the capacities.
    SqlitePoolStore::open(&path, Vec::new())?.migrate()?;

    copy_items(conn, &store, &mut report)?;
    copy_answers(conn, &store, &mut report)?;

    conn.execute(
        "INSERT OR IGNORE INTO _conductor_meta (key, value) VALUES (:key, :now)",
        named_params! { ":key": MARKER, ":now": Utc::now().to_rfc3339() },
    )?;
    Ok(report)
}

fn already_ran(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": MARKER },
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn copy_items(
    conn: &Connection,
    store: &dyn QueueStore,
    report: &mut QueueCopyReport,
) -> Result<()> {
    let now = Utc::now();
    for item in list_items(conn)? {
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
        .encode()?)
}

/// Copy the ready check's answers, also of tickets that aren't queued.
fn copy_answers(
    conn: &Connection,
    store: &dyn QueueStore,
    report: &mut QueueCopyReport,
) -> Result<()> {
    let check = CHECK_PHASE.into();
    for (ticket_id, verdict) in list_verdicts(conn)? {
        if store.remembered(&ticket_id, &check)?.is_some() {
            report.answers_already_there += 1;
            continue;
        }
        store.remember(&to_remembered(&ticket_id, &verdict)?)?;
        report.answers_copied += 1;
    }
    Ok(())
}
