//! The queue's storage: runkon's queue and pool stores on the caller's connection, and the items
//! in them as conductor shows them ([`QueueItem`]).
//!
//! Every read and write of the queue outside the runner's host goes through [`Stores`]. The
//! stores open their own transactions, so none of this may be called while the caller has one
//! open on the same connection.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runkon_pool::{PoolStatus, PoolStore as _, SqlitePoolStore};
use runkon_queue::{
    Fenced, ItemId, ItemRevision, ParkReason, PhaseState, PhaseStep, QueueStore, RemoveOutcome,
    SqliteQueueStore, StoredItem,
};
use rusqlite::Connection;

use super::check::StoredVerdict;
use super::pool_wait::slot_wait;
use super::readiness::{item_facts, GateLookup};
use super::runkon::item::{ConductorItem, CHECK_PHASE, RUN_PHASE};
use super::runkon::mapping::{
    from_remembered, to_runkon, to_view, RowFacts, RunkonItem, TicketNames,
};
use super::{LiveItem, QueueItem};
use crate::error::{ConductorError, Result};

/// How often a change is tried again when the runner wrote the item meanwhile.
const UPDATE_TRIES: usize = 20;

/// A queue item as runkon stores it and as conductor shows it.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) item: RunkonItem,
    pub(crate) view: QueueItem,
}

/// runkon's queue store on a borrowed connection, and its pool store when it is asked for.
pub(crate) struct Stores<'c> {
    pub(crate) queue: SqliteQueueStore,
    shared: Arc<Mutex<Connection>>,
    /// The connection the stores use, which must outlive them.
    _conn: PhantomData<&'c Connection>,
}

impl<'c> Stores<'c> {
    /// The stores on `conn`'s own handle, so that they work on an in-memory database too. The
    /// pools are opened when they are asked for ([`Self::pools`]).
    pub(crate) fn on(conn: &'c Connection) -> Result<Self> {
        // SAFETY: `from_handle` doesn't take ownership, so dropping the new connection doesn't
        // close the handle, and `'c` keeps `conn` open for as long as the stores live. Both are
        // used on this thread only, as `Stores` holds a `&Connection`, which isn't `Send`.
        let shared = unsafe { Connection::from_handle(conn.handle()) }?;
        let shared = Arc::new(Mutex::new(shared));
        Ok(Stores {
            queue: SqliteQueueStore::open_checked(Arc::clone(&shared))?,
            shared,
            _conn: PhantomData,
        })
    }

    /// The pools, to read them. They get no sizes, so the stored ones stay. runkon-pool takes the
    /// database's write lock for a moment to open them, so only for what asks about a pool.
    pub(crate) fn pools(&self) -> Result<SqlitePoolStore> {
        Ok(SqlitePoolStore::open_checked(
            Arc::clone(&self.shared),
            Vec::new(),
        )?)
    }

    /// Every item, in queue order.
    pub(crate) fn rows(&self, conn: &Connection) -> Result<Vec<Row>> {
        read_rows(conn, &self.queue, self.queue.list()?)
    }

    /// The items that aren't done, in queue order.
    pub(crate) fn open_rows(&self, conn: &Connection) -> Result<Vec<Row>> {
        read_rows(conn, &self.queue, self.queue.list_open()?)
    }

    /// The item `id`; `None` when it isn't queued, or can't be an item's ID.
    pub(crate) fn row(&self, conn: &Connection, id: &str) -> Result<Option<Row>> {
        let Ok(id) = id.parse::<ItemId>() else {
            return Ok(None);
        };
        let Some(stored) = self.queue.get(&id)? else {
            return Ok(None);
        };
        read_row(conn, &self.queue, &stored).map(Some)
    }

    /// The state of every pool that has a size.
    pub(crate) fn pool_status(&self) -> Result<Vec<PoolStatus>> {
        Ok(self.pools()?.status()?)
    }

    /// Change the item `id` with `change`, again on its newer state when the runner wrote it
    /// meanwhile. An error of `change` writes nothing, and so does one that changes nothing.
    pub(crate) fn update<T>(
        &self,
        id: &str,
        now: DateTime<Utc>,
        mut change: impl FnMut(&mut RunkonItem) -> Result<T>,
    ) -> Result<T> {
        let item_id: ItemId = id.parse().map_err(|_| not_found(id))?;
        for _ in 0..UPDATE_TRIES {
            let stored = self.queue.get(&item_id)?.ok_or_else(|| not_found(id))?;
            let before: RunkonItem = stored.decode()?;
            let mut item = before.clone();
            let answer = change(&mut item)?;
            if item == before {
                return Ok(answer);
            }
            if let Fenced::Applied(_) = self.queue.update(&item.encode()?, now)? {
                return Ok(answer);
            }
        }
        Err(ConductorError::Workflow(format!(
            "queue item {id} kept changing while it was written; try again"
        )))
    }
}

impl Stores<'_> {
    /// [`update`](Self::update) with the item as conductor shows it, for a `change` that depends
    /// on its state.
    pub(crate) fn update_row<T>(
        &self,
        conn: &Connection,
        id: &str,
        now: DateTime<Utc>,
        mut change: impl FnMut(&mut RunkonItem, &QueueItem) -> Result<T>,
    ) -> Result<T> {
        self.update(id, now, |item| {
            let view = to_view(item, facts(conn, &self.queue, item)?)?;
            change(item, &view)
        })
    }

    /// [`update`](Self::update) the item `id` as conductor shows it: `change` edits the
    /// [`QueueItem`], and the item goes to the phase, park and wait that its new state maps to.
    /// This is how a command moves an item that isn't in flight. A `change` that leaves the view
    /// as it was writes nothing.
    ///
    /// Not for an edit of a running item's payload: the mapping doesn't know what the item's
    /// phase remembers of its run.
    pub(crate) fn update_view<T>(
        &self,
        conn: &Connection,
        id: &str,
        now: DateTime<Utc>,
        mut change: impl FnMut(&mut QueueItem) -> Result<T>,
    ) -> Result<T> {
        self.update_row(conn, id, now, |item, before| {
            let mut view = before.clone();
            let answer = change(&mut view)?;
            if view != *before {
                view.updated_at = now.to_rfc3339();
                *item = remap(conn, item, &view, now)?;
            }
            Ok(answer)
        })
    }
}

/// `item` moved to where `view` says it is. What belongs to the store, its order and its history
/// stay.
fn remap(
    conn: &Connection,
    item: &RunkonItem,
    view: &QueueItem,
    now: DateTime<Utc>,
) -> Result<RunkonItem> {
    let facts = item_facts(conn, view, GateLookup::Strict, now)?;
    let mapped = to_runkon(view, &facts)?.item;
    Ok(RunkonItem {
        position: item.position,
        claim: item.claim.clone(),
        claim_generation: item.claim_generation,
        revision: item.revision,
        created_at: item.created_at,
        updated_at: item.updated_at,
        max_attempts: item.max_attempts,
        // A person moved it on, so the failed starts before that no longer count.
        attempts: Vec::new(),
        ..mapped
    })
}

pub(crate) fn not_found(id: &str) -> ConductorError {
    ConductorError::InvalidInput(format!("queue item {id} not found"))
}

/// Whether the stored data that failed with `e` can't be read, now or later. Any other failure
/// is the database's and may pass.
pub(super) fn is_unreadable(e: &ConductorError) -> bool {
    use rusqlite::Error as Sql;
    match e {
        // A missing or malformed row stays so.
        ConductorError::Database(e) => matches!(
            e,
            Sql::QueryReturnedNoRows
                | Sql::FromSqlConversionFailure(..)
                | Sql::InvalidColumnType(..)
        ),
        _ => true,
    }
}

/// `stored`, with an item whose data can't be read logged and left out. A failure of the
/// database is an error: a part of the queue is never taken for all of it.
fn read_rows(
    conn: &Connection,
    store: &dyn QueueStore,
    stored: Vec<StoredItem>,
) -> Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(stored.len());
    for item in &stored {
        match read_row(conn, store, item) {
            Ok(row) => rows.push(row),
            Err(e) if is_unreadable(&e) => {
                tracing::warn!("queue: leaving out item {}: {e}", item.id);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(rows)
}

fn read_row(conn: &Connection, store: &dyn QueueStore, stored: &StoredItem) -> Result<Row> {
    let item = stored.decode::<ConductorItem>()?;
    let facts = facts(conn, store, &item)?;
    let view = to_view(&item, facts)?;
    Ok(Row { item, view })
}

/// What the views need of `item` that it doesn't hold.
fn facts(conn: &Connection, store: &dyn QueueStore, item: &RunkonItem) -> Result<RowFacts> {
    let payload = &item.payload;
    let names = TicketNames::read(conn, payload)?;
    let waiting_for_slot = match &item.phase {
        PhaseState::InPhase {
            name,
            step: PhaseStep::Running,
            run_id: Some(run_id),
            ..
        } if name.as_str() == RUN_PHASE && !item.is_parked() => slot_wait(conn, run_id)?.is_some(),
        _ => false,
    };
    Ok(RowFacts {
        names,
        blocked: !payload.unblocked,
        waiting_for_slot,
        after_label: after_label(conn, item)?,
        answer: remembered_verdict(store, &payload.ticket_id)?,
    })
}

/// `<repo>#<n>` of the ticket whose end parked `item`, when a `queue retry --after` ended so.
pub(super) fn after_label(conn: &Connection, item: &RunkonItem) -> Result<Option<String>> {
    let ended = matches!(
        item.park.as_ref().map(|p| &p.reason),
        Some(ParkReason::AfterEnded { .. })
    );
    match &item.payload.after_ticket_id {
        Some(ticket) if ended => super::after::ticket_label(conn, ticket).map(Some),
        _ => Ok(None),
    }
}

/// The answer the ready check remembered for a ticket.
pub(super) fn remembered_verdict(
    store: &dyn QueueStore,
    ticket_id: &str,
) -> Result<Option<StoredVerdict>> {
    store
        .remembered(ticket_id, &CHECK_PHASE.into())?
        .map(|r| from_remembered(&r))
        .transpose()
}

/// Every queue item, in queue order.
pub fn list_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    Ok(views(Stores::on(conn)?.rows(conn)?))
}

/// The items that aren't finished, in queue order: the live queue, bounded by what is in flight
/// and not by the history.
pub(crate) fn list_live_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    Ok(views(Stores::on(conn)?.open_rows(conn)?))
}

/// The ticket run and the merge run of each live item.
pub(crate) fn live_run_ids(conn: &Connection) -> Result<Vec<String>> {
    Ok(list_live_items(conn)?
        .into_iter()
        .flat_map(|item| [item.workflow_run_id, item.merge_run_id])
        .flatten()
        .collect())
}

/// Take the tickets that were deleted out of the queue: their items and what the ready check
/// remembered of them. An item the runner still has a claim on stays until it is removed.
pub(crate) fn forget_deleted_tickets(conn: &Connection) -> Result<()> {
    let stores = Stores::on(conn)?;
    let mut exists = conn.prepare("SELECT EXISTS (SELECT 1 FROM tickets WHERE id = ?1)")?;
    for stored in stores.queue.list()? {
        let Some(ticket) = stored.payload["ticket_id"].as_str() else {
            continue;
        };
        if exists.query_row([ticket], |r| r.get(0))? {
            continue;
        }
        stores.queue.forget(ticket)?;
        let revision = ItemRevision::of(&stored);
        if let RemoveOutcome::Blocked(_) = stores.queue.remove_unchanged(&[revision], Utc::now())? {
            tracing::warn!("queue item {} of a deleted ticket is in flight", stored.id);
        }
    }
    Ok(())
}

fn views(rows: Vec<Row>) -> Vec<QueueItem> {
    rows.into_iter().map(|row| row.view).collect()
}

/// One queue item by its id.
pub fn get_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    find_item(conn, item_id)?.ok_or_else(|| not_found(item_id))
}

/// [`get_item`], with `None` for an unknown id.
pub(crate) fn find_item(conn: &Connection, item_id: &str) -> Result<Option<QueueItem>> {
    Ok(Stores::on(conn)?.row(conn, item_id)?.map(|row| row.view))
}

/// The ticket's live queue item. The one place that decides which item counts as the ticket's
/// own.
pub(crate) fn live_item_for_ticket(conn: &Connection, ticket_id: &str) -> Result<Option<LiveItem>> {
    let stores = Stores::on(conn)?;
    for stored in stores.queue.list()? {
        // Only the ticket's own item is read in full.
        if stored.payload["ticket_id"] == ticket_id {
            let row = read_row(conn, &stores.queue, &stored)?;
            return Ok(Some(LiveItem::from(&row.view)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::open_test_db_file;

    fn held_by_a_writer() -> (tempfile::TempDir, Connection, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        (dir, conn, writer)
    }

    #[test]
    fn reading_the_items_needs_no_write_lock() {
        let (_dir, conn, _writer) = held_by_a_writer();
        assert_eq!(list_items(&conn).unwrap(), []);
        assert!(super::super::read_pause(&conn).unwrap().is_none());
    }

    /// runkon-pool records the sizes it is opened with, also when it is given none.
    #[test]
    fn gap_reading_the_pools_waits_for_a_writer() {
        let (_dir, conn, _writer) = held_by_a_writer();
        assert!(Stores::on(&conn).unwrap().pool_status().is_err());
    }
}
