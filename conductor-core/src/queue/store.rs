//! The queue's storage: runkon's queue and pool stores on the caller's connection, and the items
//! in them as conductor shows them ([`QueueItem`]).
//!
//! Every read and write of the queue outside the runner's host goes through [`Stores`]. The
//! stores open their own transactions, so none of this may be called while the caller has one
//! open on the same connection.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runkon_ops::{PoolOps, PoolView};
use runkon_pool::{PoolSpec, SchemaStore as _, SqlitePoolStore};
use runkon_queue::{
    Fenced, ItemId, ItemRevision, ParkReason, QueueStore, RemoveOutcome, SchemaStore as _,
    SqliteQueueStore, StoredItem,
};
use rusqlite::Connection;

use super::check::StoredVerdict;
use super::readiness::{item_facts, GateLookup};
use super::runkon::item::{ConductorItem, CHECK_PHASE};
use super::runkon::mapping::{
    drop_prepare, from_remembered, has_prepare, keep_edited_during_check, keep_handoff,
    retried_into_prepare, stored_state, to_runkon, to_view, uses_answer, RowFacts, RunkonItem,
    TicketNames,
};
use super::{LiveItem, QueueItem, QueueState};
use crate::error::{ConductorError, Result};

/// Bring runkon-queue's and runkon-pool's own tables in `conn`'s database up to date. Writes
/// nothing when they are, so it takes no write lock at every start.
pub(crate) fn prepare(conn: &Connection) -> Result<()> {
    if crate::db::migrations::runkon_schemas_are_current(conn)? {
        return Ok(());
    }
    let stores = Stores::on(conn)?;
    stores.queue.migrate()?;
    stores.pools()?.migrate()?;
    Ok(())
}

/// The answers the ready check remembered for the tickets of a list of items, read together.
pub(super) struct Answers(HashMap<String, std::result::Result<StoredVerdict, String>>);

impl Answers {
    /// The answers of those `items` that use one ([`uses_answer`]), in one read, or in none when
    /// no item does.
    pub(super) fn read_all<'i>(
        store: &dyn QueueStore,
        items: impl Iterator<Item = &'i RunkonItem>,
    ) -> Result<Self> {
        let tickets: Vec<&str> = items
            .filter(|item| uses_answer(item))
            .map(|item| item.payload.ticket_id.as_str())
            .collect();
        if tickets.is_empty() {
            return Ok(Answers(HashMap::new()));
        }
        let remembered = store.remembered_many(&tickets, &CHECK_PHASE.into())?;
        let answers = remembered.into_iter().map(|(ticket, result)| {
            let answer = result
                .map_err(ConductorError::from)
                .and_then(|result| from_remembered(&result));
            (ticket, answer.map_err(|e| e.to_string()))
        });
        Ok(Answers(answers.collect()))
    }

    /// The answer for `ticket_id`. One that can't be read is an error for its own item only.
    fn get(&self, ticket_id: &str) -> std::result::Result<Option<StoredVerdict>, ReadError> {
        match self.0.get(ticket_id) {
            None => Ok(None),
            Some(Ok(answer)) => Ok(Some(answer.clone())),
            Some(Err(e)) => Err(ReadError::Unreadable(ConductorError::Workflow(e.clone()))),
        }
    }
}

/// Where an item's facts get the remembered answer of its check from.
#[derive(Clone, Copy)]
pub(super) enum AnswerFrom<'a> {
    /// The store, for this item alone.
    Store,
    /// A list's answers, which include the item's.
    List(&'a Answers),
    /// Nowhere: the caller uses nothing that depends on it.
    Unused,
}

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
    pub(crate) queue: Arc<SqliteQueueStore>,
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
            queue: Arc::new(SqliteQueueStore::open_checked(Arc::clone(&shared))?),
            shared,
            _conn: PhantomData,
        })
    }

    /// The connection the stores use, for another store on it. What is made with it must not
    /// outlive these stores, nor leave this thread.
    pub(crate) fn shared(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.shared)
    }

    /// The pools, to read them. They get no sizes, so the stored ones stay and opening them writes
    /// nothing.
    pub(crate) fn pools(&self) -> Result<SqlitePoolStore> {
        Ok(SqlitePoolStore::open_checked(
            Arc::clone(&self.shared),
            Vec::new(),
        )?)
    }

    /// Record `specs` as the sizes their pools have when none is set live.
    pub(crate) fn record_sizes(&self, specs: Vec<PoolSpec>) -> Result<()> {
        SqlitePoolStore::open_checked(Arc::clone(&self.shared), specs)?;
        Ok(())
    }

    /// The items of the tickets `ticket_ids`, in queue order, finished ones included. Every stored
    /// item is listed and its payload decoded, but only these are read in full: no ticket names
    /// or answers are read for the others. An item whose payload can't be decoded stays in, so
    /// that `read_rows` logs it and leaves it out, as for the other reads.
    pub(crate) fn rows_of_tickets(
        &self,
        conn: &Connection,
        ticket_ids: &std::collections::HashSet<String>,
    ) -> Result<Vec<Row>> {
        let stored: Vec<_> = self
            .queue
            .list()?
            .into_iter()
            .filter(|s| decode(s).map_or(true, |i| ticket_ids.contains(&i.payload.ticket_id)))
            .collect();
        read_rows(conn, &*self.queue, stored)
    }

    /// The stored items whose payload `keep` holds for, in queue order, finished ones included,
    /// as they are stored: nothing beyond the queue's own table is read. An item whose data
    /// can't be read is logged and left out.
    pub(crate) fn items_where(
        &self,
        keep: impl Fn(&ConductorItem) -> bool,
    ) -> Result<Vec<RunkonItem>> {
        let mut items = Vec::new();
        for stored in self.queue.list()? {
            match decode(&stored) {
                Ok(item) if keep(&item.payload) => items.push(item),
                Ok(_) => {}
                Err(ReadError::Unreadable(e)) | Err(ReadError::Failed(e)) => {
                    tracing::warn!("queue: leaving out item {}: {e}", stored.id);
                }
            }
        }
        Ok(items)
    }

    /// Every item, in queue order.
    pub(crate) fn rows(&self, conn: &Connection) -> Result<Vec<Row>> {
        read_rows(conn, &*self.queue, self.queue.list()?)
    }

    /// The items that aren't done, in queue order.
    pub(crate) fn open_rows(&self, conn: &Connection) -> Result<Vec<Row>> {
        read_rows(conn, &*self.queue, self.queue.list_open()?)
    }

    /// The done items last updated at or after `since`, in queue order, read as one batch.
    pub(crate) fn done_rows_since(
        &self,
        conn: &Connection,
        since: DateTime<Utc>,
    ) -> Result<Vec<Row>> {
        // runkon stores times at a fixed width, so the text compares as time does.
        let from = since.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM runkon_queue_items \
                 WHERE phase_state = 'done' AND updated_at >= ?1 ORDER BY position, id",
            )?;
            let rows = stmt.query_map([from], |r| r.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut stored = Vec::with_capacity(ids.len());
        for id in ids {
            let Ok(id) = id.parse::<ItemId>() else {
                continue;
            };
            if let Some(item) = self.queue.get(&id)? {
                stored.push(item);
            }
        }
        read_rows(conn, &*self.queue, stored)
    }

    /// The item `id`; `None` when it isn't queued, or can't be an item's ID.
    pub(crate) fn row(&self, conn: &Connection, id: &str) -> Result<Option<Row>> {
        self.row_with(conn, id, AnswerFrom::Store)
    }

    fn row_with(&self, conn: &Connection, id: &str, answer: AnswerFrom<'_>) -> Result<Option<Row>> {
        let Ok(id) = id.parse::<ItemId>() else {
            return Ok(None);
        };
        let Some(stored) = self.queue.get(&id)? else {
            return Ok(None);
        };
        let item = decode(&stored)?;
        Ok(Some(read_row(conn, &*self.queue, item, None, answer)?))
    }

    /// The row of `item`, which the caller has read already.
    pub(super) fn read(
        &self,
        conn: &Connection,
        item: RunkonItem,
    ) -> std::result::Result<Row, ReadError> {
        read_row(conn, &*self.queue, item, None, AnswerFrom::Store)
    }

    /// Every pool at `now`, for the queue's own rules: the holders have no names of their tickets
    /// ([`open_pools`](super::pools::open_pools) gives them).
    pub(crate) fn pool_views(&self, now: DateTime<Utc>) -> Result<Vec<PoolView>> {
        Ok(PoolOps::new(Arc::new(self.pools()?)).list(now)?)
    }

    /// Change the item `id` with `change`, again on its newer state when the runner wrote it
    /// meanwhile. An error of `change` writes nothing, and so does one that changes nothing.
    pub(crate) fn update<T>(
        &self,
        id: &str,
        now: DateTime<Utc>,
        change: impl FnMut(&mut RunkonItem) -> Result<T>,
    ) -> Result<T> {
        self.try_update(id, now, change)?
            .ok_or_else(|| kept_changing(id))
    }

    /// [`update`](Self::update), with `None` when the item kept changing while it was written.
    fn try_update<T>(
        &self,
        id: &str,
        now: DateTime<Utc>,
        mut change: impl FnMut(&mut RunkonItem) -> Result<T>,
    ) -> Result<Option<T>> {
        let item_id: ItemId = id.parse().map_err(|_| not_found(id))?;
        for _ in 0..UPDATE_TRIES {
            let stored = self.queue.get(&item_id)?.ok_or_else(|| not_found(id))?;
            let before: RunkonItem = stored.decode()?;
            let mut item = before.clone();
            let answer = change(&mut item)?;
            if item == before {
                return Ok(Some(answer));
            }
            if let Fenced::Applied(_) = self.queue.update(&item.encode()?, now)? {
                return Ok(Some(answer));
            }
        }
        Ok(None)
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
        change: impl FnMut(&mut RunkonItem, &QueueItem) -> Result<T>,
    ) -> Result<T> {
        self.try_update_row(conn, id, now, change)?
            .ok_or_else(|| kept_changing(id))
    }

    /// [`update_row`](Self::update_row), with `None` when the item kept changing while it was
    /// written.
    pub(super) fn try_update_row<T>(
        &self,
        conn: &Connection,
        id: &str,
        now: DateTime<Utc>,
        mut change: impl FnMut(&mut RunkonItem, &QueueItem) -> Result<T>,
    ) -> Result<Option<T>> {
        self.try_update(id, now, |item| {
            let view = to_view(
                item,
                facts(conn, &*self.queue, item, None, AnswerFrom::Store)?,
            )?;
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
pub(super) fn remap(
    conn: &Connection,
    item: &RunkonItem,
    view: &QueueItem,
    now: DateTime<Utc>,
) -> Result<RunkonItem> {
    let facts = item_facts(conn, view, GateLookup::Strict, now)?;
    let mut mapped = to_runkon(view, &facts)?;
    keep_edited_during_check(item, &mut mapped);
    // What the view doesn't say of a hand-off (#4076).
    keep_handoff(item, &mut mapped);
    // The view shows only the start holds (#4600): a command keeps them and a person's approval,
    // which the runner reads again before the item starts.
    mapped.payload.start_hold = item.payload.start_hold.clone();
    // An item without the `prepare` phase (stored before it, or in a repo without
    // `merge-prepared`) keeps merging with `verify-and-merge` (#4217).
    if !has_prepare(item) {
        drop_prepare(&mut mapped);
    }
    // Why it was sent back to prepare is history that a command keeps. As runkon's own retry, a
    // person's command that took it out of its park stops counting it, so the limit starts over.
    mapped.send_backs = item.send_backs.clone();
    if item.park.is_some() && mapped.park.is_none() {
        for record in &mut mapped.send_backs {
            record.counted = false;
        }
    }
    // A hold that stays keeps the time it was set, which the view doesn't show.
    if let (Some(hold), Some(stored)) = (mapped.after.as_mut(), item.after.as_ref()) {
        if hold.item == stored.item && hold.phase == stored.phase {
            hold.since = stored.since;
        }
    }
    // A person's command that took it out of its park (a retry or an approve) starts the
    // runner's own retries after a transient GitHub error over, and drops a retry still waiting:
    // the person's runs now (#4265). Any other command keeps both.
    if item.park.is_some() && mapped.park.is_none() {
        mapped.payload.transient_retries = 0;
        mapped.payload.transient_retry_at = None;
    } else {
        mapped.payload.transient_retries = item.payload.transient_retries;
        mapped.payload.transient_retry_at = item.payload.transient_retry_at.clone();
    }
    // What the runner found of a run that completed after the park (#4524) is about that park:
    // a command that takes the item out of it forgets it.
    if item.park.is_some() && mapped.park.is_none() {
        mapped.payload.finished_run = None;
    }
    // The cost cap that parked it (#3999) holds for its run: a retry that starts over, which
    // forgets the run, forgets it too.
    mapped.payload.cost_capped_cents = item
        .payload
        .cost_capped_cents
        .filter(|_| view.workflow_run_id.is_some());
    // Nor whose the conflict with its base is (#4218). A retry from a park in the merge lane
    // into `prepare` makes it the new `prepare-merge` run's, so no base check parks it again
    // before that run completes.
    mapped.payload.base_to_prepare =
        item.payload.base_to_prepare || retried_into_prepare(item, &mapped);
    // runkon's base-conflict mark is the host's (#4143): a command keeps it, as it was, unless
    // it took the item out of its park, which a person's retry does once the conflict's merge
    // run failed; that run's reason names the files already.
    mapped.base_conflict = if item.park.is_some() && mapped.park.is_none() {
        None
    } else {
        item.base_conflict.clone()
    };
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

fn kept_changing(id: &str) -> ConductorError {
    ConductorError::Workflow(format!(
        "queue item {id} kept changing while it was written; try again"
    ))
}

pub(crate) fn not_found(id: &str) -> ConductorError {
    ConductorError::InvalidInput(format!("queue item {id} not found"))
}

/// Why a stored item can't be shown as conductor's.
#[derive(Debug)]
pub(super) enum ReadError {
    /// Its stored data can't be read, now or later.
    Unreadable(ConductorError),
    /// The database or the queue store failed, which may pass.
    Failed(ConductorError),
}

/// The error of a database lookup: only a missing or malformed row says that the data itself
/// can't be read. Any other error is taken for a failure, so that no item is left out for it.
/// Errors of decoding and of the mapping are made [`ReadError::Unreadable`] where they happen.
impl From<ConductorError> for ReadError {
    fn from(e: ConductorError) -> Self {
        use rusqlite::Error as Sql;
        match e {
            ConductorError::Database(
                Sql::QueryReturnedNoRows
                | Sql::FromSqlConversionFailure(..)
                | Sql::InvalidColumnType(..),
            ) => Self::Unreadable(e),
            _ => Self::Failed(e),
        }
    }
}

impl From<ReadError> for ConductorError {
    fn from(e: ReadError) -> Self {
        match e {
            ReadError::Unreadable(e) | ReadError::Failed(e) => e,
        }
    }
}

/// `stored`, with an item whose data can't be read logged and left out. A failure of the
/// database or the store is an error: a part of the queue is never taken for all of it.
fn read_rows(
    conn: &Connection,
    store: &dyn QueueStore,
    stored: Vec<StoredItem>,
) -> Result<Vec<Row>> {
    let items: Vec<_> = stored.iter().map(|s| (&s.id, decode(s))).collect();
    // What the rows share is read once for all of them.
    let names = if items.len() > 1 {
        let payloads = items
            .iter()
            .filter_map(|(_, item)| item.as_ref().ok())
            .map(|item| &item.payload);
        TicketNames::read_all(conn, payloads)?
    } else {
        HashMap::new()
    };
    let readable = items.iter().filter_map(|(_, item)| item.as_ref().ok());
    let answers = Answers::read_all(store, readable)?;
    let mut rows = Vec::with_capacity(items.len());
    for (id, item) in items {
        let row = item.and_then(|item| {
            let key = (item.payload.ticket_id.clone(), item.payload.repo_id.clone());
            read_row(
                conn,
                store,
                item,
                names.get(&key),
                AnswerFrom::List(&answers),
            )
        });
        match row {
            Ok(row) => rows.push(row),
            Err(ReadError::Unreadable(e)) => {
                tracing::warn!("queue: leaving out item {id}: {e}");
            }
            Err(ReadError::Failed(e)) => return Err(e),
        }
    }
    Ok(rows)
}

fn decode(stored: &StoredItem) -> std::result::Result<RunkonItem, ReadError> {
    stored
        .decode::<ConductorItem>()
        .map_err(|e| ReadError::Unreadable(e.into()))
}

/// `item` as a row, with its `names` when they are read already and its `answer` from where that
/// says.
fn read_row(
    conn: &Connection,
    store: &dyn QueueStore,
    item: RunkonItem,
    names: Option<&TicketNames>,
    answer: AnswerFrom<'_>,
) -> std::result::Result<Row, ReadError> {
    let facts = facts(conn, store, &item, names, answer)?;
    let view = show(&item, facts)?;
    Ok(Row { item, view })
}

/// [`to_view`], whose error is one of the stored data.
pub(super) fn show(
    item: &RunkonItem,
    facts: RowFacts,
) -> std::result::Result<QueueItem, ReadError> {
    to_view(item, facts).map_err(ReadError::Unreadable)
}

/// The facts of `item` that are read the same for every reader: it is neither blocked nor
/// waiting for a slot. Its `names` are read here unless the caller has them.
pub(super) fn ticket_facts(
    conn: &Connection,
    store: &dyn QueueStore,
    item: &RunkonItem,
    names: Option<&TicketNames>,
    answer: AnswerFrom<'_>,
) -> std::result::Result<RowFacts, ReadError> {
    let names = match names {
        Some(names) => names.clone(),
        None => TicketNames::read(conn, &item.payload)?,
    };
    let ticket = &item.payload.ticket_id;
    let answer = match answer {
        _ if !uses_answer(item) => None,
        AnswerFrom::Unused => None,
        AnswerFrom::List(answers) => answers.get(ticket)?,
        // Read as a list of one, so that an answer that can't be read is the item's own error
        // and not a failure of the store.
        AnswerFrom::Store => Answers::read_all(store, std::iter::once(item))
            .map_err(ReadError::Failed)?
            .get(ticket)?,
    };
    Ok(RowFacts {
        names,
        blocked: false,
        after_label: after_label(conn, item)?,
        answer,
    })
}

/// What the views need of `item` that it doesn't hold.
fn facts(
    conn: &Connection,
    store: &dyn QueueStore,
    item: &RunkonItem,
    names: Option<&TicketNames>,
    answer: AnswerFrom<'_>,
) -> std::result::Result<RowFacts, ReadError> {
    Ok(RowFacts {
        blocked: !item.payload.unblocked,
        ..ticket_facts(conn, store, item, names, answer)?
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
    live_items_on(&Stores::on(conn)?, conn)
}

/// `(repo ID, what `project` picks)` of each queue item that isn't finished.
fn unfinished_pairs(
    conn: &Connection,
    project: impl Fn(QueueItem) -> (String, String),
) -> Result<std::collections::HashSet<(String, String)>> {
    Ok(list_live_items(conn)?
        .into_iter()
        .filter(|item| !item.state.is_finished())
        .map(project)
        .collect())
}

/// `(repo ID, ticket number)` of each ticket with a queue item that isn't finished, for
/// `conductor plan` (#4581). The number is the ticket's source ID, as the item has it.
pub(crate) fn unfinished_ticket_numbers(
    conn: &Connection,
) -> Result<std::collections::HashSet<(String, String)>> {
    unfinished_pairs(conn, |item| (item.repo_id, item.ticket_source_id))
}

/// `(repo ID, base branch)` of each queue item that isn't finished: a base with one is current
/// in `queue status` (#4782).
pub(crate) fn unfinished_bases(
    conn: &Connection,
) -> Result<std::collections::HashSet<(String, String)>> {
    unfinished_pairs(conn, |item| (item.repo_id, item.base_branch))
}

/// `(repo ID, ticket number)` of each ticket with a queue item that has started
/// ([`QueueItem::has_started`]), finished items included, for a milestone's `worked_here`
/// (#4716). A ticket whose source ID isn't a number is left out. Only the items of the tickets
/// `ticket_ids` (ticket row IDs) are read in full, and none when there are none. Every stored
/// item is still read and decoded, so the cost follows the queue's history; only the ticket
/// names and answers are limited to the milestones' tickets.
pub(crate) fn started_tickets(
    conn: &Connection,
    ticket_ids: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<(String, u64)>> {
    if ticket_ids.is_empty() {
        return Ok(Default::default());
    }
    Ok(views(Stores::on(conn)?.rows_of_tickets(conn, ticket_ids)?)
        .into_iter()
        .filter(QueueItem::has_started)
        .filter_map(|item| {
            let number = item.ticket_source_id.parse::<u64>().ok()?;
            Some((item.repo_id, number))
        })
        .collect())
}

/// [`list_live_items`] through `stores`, for a caller that reads the pools through them too.
pub(crate) fn live_items_on(stores: &Stores<'_>, conn: &Connection) -> Result<Vec<QueueItem>> {
    Ok(views(stores.open_rows(conn)?))
}

/// `items` by ID.
pub(crate) fn items_by_id(
    items: impl IntoIterator<Item = QueueItem>,
) -> HashMap<String, QueueItem> {
    items
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect()
}

/// The live items by ID: [`list_live_items`] as a map.
pub(crate) fn live_items_by_id(conn: &Connection) -> Result<HashMap<String, QueueItem>> {
    Ok(items_by_id(list_live_items(conn)?))
}

/// The done items that were last updated at or after `since`, in queue order: the history is
/// filtered in SQL, so the read is bounded by `since` and not by the whole history.
pub(crate) fn list_done_since(
    conn: &Connection,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<QueueItem>> {
    Ok(views(Stores::on(conn)?.done_rows_since(conn, since)?))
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
///
/// Best effort, as the deletion it follows is committed already: a failure is logged with
/// `after`, what was done, and the runner tries again when it starts.
pub(crate) fn forget_deleted_tickets(conn: &Connection, after: &str) {
    if let Err(e) = try_forget_deleted_tickets(conn) {
        tracing::warn!("queue: removing the items of deleted tickets after {after}: {e}");
    }
}

fn try_forget_deleted_tickets(conn: &Connection) -> Result<()> {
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

/// The state of each of the items `item_ids` as stored, by the ID as given; an item that isn't
/// queued isn't in the map. A listing asks it about other items, so it reads neither the
/// remembered answer nor the ticket. One item is read by its ID, more from one list of the queue,
/// so that asking about many reads the store once (#4666). An item whose stored data can't be read
/// is an error.
pub(super) fn find_states(
    conn: &Connection,
    item_ids: &[&str],
) -> Result<HashMap<String, QueueState>> {
    let wanted: Vec<(&str, ItemId)> = item_ids
        .iter()
        .filter_map(|id| Some((*id, id.parse::<ItemId>().ok()?)))
        .collect();
    let stores = match wanted.as_slice() {
        [] => return Ok(HashMap::new()),
        _ => Stores::on(conn)?,
    };
    let stored: Vec<StoredItem> = match wanted.as_slice() {
        [(_, id)] => stores.queue.get(id)?.into_iter().collect(),
        _ => stores.queue.list()?,
    };
    let mut states: HashMap<ItemId, QueueState> = HashMap::new();
    for item in &stored {
        if wanted.iter().any(|(_, id)| *id == item.id) {
            let item = decode(item)?;
            states.insert(item.id, stored_state(&item)?);
        }
    }
    Ok(wanted
        .into_iter()
        .filter_map(|(given, id)| Some((given.to_string(), *states.get(&id)?)))
        .collect())
}

/// The ticket's live queue item.
pub(crate) fn live_item_for_ticket(conn: &Connection, ticket_id: &str) -> Result<Option<LiveItem>> {
    TicketItems::new(conn, &Stores::on(conn)?).get(ticket_id)
}

/// The live queue items by ticket, for a caller that asks about many: the queue is listed once,
/// at the first question, and only the items asked for are read in full. The one place that
/// decides which item counts as the ticket's own.
pub(super) struct TicketItems<'a> {
    conn: &'a Connection,
    stores: &'a Stores<'a>,
    stored: OnceCell<HashMap<String, StoredItem>>,
}

impl<'a> TicketItems<'a> {
    pub(super) fn new(conn: &'a Connection, stores: &'a Stores<'a>) -> Self {
        TicketItems {
            conn,
            stores,
            stored: OnceCell::new(),
        }
    }

    pub(super) fn get(&self, ticket_id: &str) -> Result<Option<LiveItem>> {
        let stored = match self.stored.get() {
            Some(stored) => stored,
            None => {
                let mut by_ticket = HashMap::new();
                for item in self.stores.queue.list()? {
                    if let Some(ticket) = item.payload["ticket_id"].as_str() {
                        // The first one in queue order.
                        by_ticket.entry(ticket.to_string()).or_insert(item);
                    }
                }
                self.stored.get_or_init(|| by_ticket)
            }
        };
        let Some(item) = stored.get(ticket_id) else {
            return Ok(None);
        };
        // A `LiveItem` has nothing of the remembered answer.
        let row = read_row(
            self.conn,
            &*self.stores.queue,
            decode(item)?,
            None,
            AnswerFrom::Unused,
        )?;
        Ok(Some(LiveItem::from(&row.view)))
    }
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

    #[test]
    fn a_failed_store_read_is_an_error_and_leaves_no_item_out() {
        let conn = crate::test_helpers::create_test_conn();
        let id = crate::queue::insert_item(&conn, "r1", "1");
        // An item with a check has a remembered answer to read.
        crate::queue::edit_item(&conn, &id, |item| {
            item.check = Some(crate::test_helpers::queue_fixture::check(
                crate::queue::CheckState::Due,
            ));
        })
        .unwrap();
        lose_the_answers(&conn);
        assert!(list_items(&conn).is_err());
        assert!(list_live_items(&conn).is_err());
    }

    /// Rename the table of remembered answers, so that reading one fails.
    fn lose_the_answers(conn: &Connection) {
        conn.execute_batch("ALTER TABLE runkon_queue_results RENAME TO gone")
            .unwrap();
    }

    #[test]
    fn a_park_with_no_check_reads_no_remembered_answer() {
        let conn = crate::test_helpers::create_test_conn();
        let id = crate::queue::insert_item(&conn, "r1", "1");
        crate::queue::set_state(&conn, &id, crate::queue::QueueState::Failed, Some("boom"))
            .unwrap();
        lose_the_answers(&conn);
        let items = list_items(&conn).unwrap();
        assert_eq!(items[0].parked_reason.as_deref(), Some("boom"));
    }

    #[test]
    fn the_park_of_a_ticket_that_isnt_ready_reads_the_remembered_answer() {
        let conn = crate::test_helpers::create_test_conn();
        let id = crate::queue::insert_item(&conn, "r1", "1");
        crate::queue::edit_item(&conn, &id, |item| {
            item.state = crate::queue::QueueState::Parked;
            item.parked_from = Some(crate::queue::ParkedFrom::Run);
            item.check = Some(crate::test_helpers::queue_fixture::check(
                crate::queue::CheckState::Held,
            ));
        })
        .unwrap();
        lose_the_answers(&conn);
        assert!(list_items(&conn).is_err());
    }

    thread_local! {
        static ANSWER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The reads of remembered answers that `ask` makes on `conn`.
    fn answer_reads<T>(conn: &mut Connection, ask: impl FnOnce(&Connection) -> T) -> (T, usize) {
        ANSWER_READS.set(0);
        conn.trace(Some(|sql| {
            if sql.contains("FROM runkon_queue_results") {
                ANSWER_READS.set(ANSWER_READS.get() + 1);
            }
        }));
        let answer = ask(conn);
        conn.trace(None);
        (answer, ANSWER_READS.get())
    }

    /// Remember that the ticket of the item `id` is ready.
    fn remember_ready(conn: &Connection, id: &str) -> String {
        use crate::queue::runkon::mapping::to_remembered;
        let ticket = get_item(conn, id).unwrap().ticket_id;
        let verdict = StoredVerdict {
            fingerprint: "f1".into(),
            verdict: crate::queue::Verdict::Ready,
            questions: None,
            run_id: None,
            checked_at: "2026-12-16T10:00:00Z".into(),
        };
        let result = to_remembered(&ticket, &verdict).unwrap();
        Stores::on(conn).unwrap().queue.remember(&result).unwrap();
        ticket
    }

    /// `n` items whose checks are due, with an answer each from before, every one blocked by the
    /// one ahead of it, and an approved item whose merge is held after the first. Returns their
    /// tickets.
    fn checked_queue(conn: &Connection, n: usize) -> Vec<String> {
        use crate::queue::{edit_item, insert_item, CheckState, ItemHold};
        let mut tickets: Vec<String> = Vec::new();
        for i in 1..=n {
            let id = insert_item(conn, "r1", &i.to_string());
            edit_item(conn, &id, |item| {
                item.check = Some(crate::test_helpers::queue_fixture::check(CheckState::Due));
            })
            .unwrap();
            let ticket = remember_ready(conn, &id);
            if let Some(blocker) = tickets.last() {
                crate::test_helpers::insert_blocks_edge(conn, blocker, &ticket);
            }
            tickets.push(ticket);
        }
        let held = insert_item(conn, "r1", "held");
        edit_item(conn, &held, |item| {
            item.state = QueueState::Approved;
            item.hold = Some(ItemHold {
                item_id: crate::queue::item_id("1"),
                ticket_id: tickets[0].clone(),
            });
        })
        .unwrap();
        tickets
    }

    #[test]
    fn a_listing_reads_the_remembered_answers_once() {
        use crate::queue::readiness::{refresh, snapshot, StatusEntry, StoredLookup};
        let config = crate::config::Config::default();
        let complete = |entries: Vec<StatusEntry>, n: usize| {
            assert_eq!(entries.len(), n + 1);
            for e in &entries[..n] {
                let verdict = e.item.check.as_ref().unwrap().verdict;
                assert_eq!(verdict, Some(crate::queue::Verdict::Ready));
            }
            assert!(entries[1..n].iter().all(|e| e.waiting_on.len() == 1));
            assert!(entries[n].waiting_after.as_ref().unwrap().state.is_some());
        };
        for n in [2, 12] {
            let mut conn = crate::test_helpers::create_test_conn();
            checked_queue(&conn, n);
            let (entries, reads) = answer_reads(&mut conn, |conn| snapshot(conn, &config));
            complete(entries.unwrap(), n);
            assert_eq!(reads, 1, "snapshot of {n} items");
            let (entries, reads) =
                answer_reads(&mut conn, |conn| refresh(conn, &config, &StoredLookup));
            complete(entries.unwrap(), n);
            assert_eq!(reads, 1, "refresh of {n} items");
        }
    }

    #[test]
    fn an_answer_that_cant_be_read_leaves_out_only_its_own_item() {
        let conn = crate::test_helpers::create_test_conn();
        let tickets = checked_queue(&conn, 3);
        conn.execute(
            "UPDATE runkon_queue_results SET outcome = 'not JSON' WHERE subject = ?1",
            [&tickets[0]],
        )
        .unwrap();
        let shown: Vec<_> = list_items(&conn)
            .unwrap()
            .into_iter()
            .map(|item| item.ticket_source_id)
            .collect();
        assert_eq!(shown, ["2", "3", "held"]);
        // The others still show what they wait for of it.
        let entries =
            crate::queue::readiness::snapshot(&conn, &crate::config::Config::default()).unwrap();
        assert_eq!(entries[0].waiting_on[0].source_id, "1");
        assert!(entries[2].waiting_after.as_ref().unwrap().state.is_some());
    }

    #[test]
    fn rows_read_together_leave_out_only_the_items_that_cant_be_read() {
        let conn = crate::test_helpers::create_test_conn();
        let kept = crate::queue::insert_item(&conn, "r1", "1");
        let missing = crate::queue::insert_item(&conn, "r1", "2");
        let malformed = crate::queue::insert_item(&conn, "r1", "3");
        let other_repo = crate::queue::insert_item(&conn, "r2", "4");
        let ticket = |id: &str| get_item(&conn, id).unwrap().ticket_id;
        let (missing, malformed) = (ticket(&missing), ticket(&malformed));
        conn.execute("DELETE FROM tickets WHERE id = ?1", [missing])
            .unwrap();
        conn.execute(
            "UPDATE tickets SET title = X'00' WHERE id = ?1",
            [malformed],
        )
        .unwrap();

        let items = list_items(&conn).unwrap();

        let shown: Vec<_> = items
            .iter()
            .map(|i| {
                (
                    i.id.as_str(),
                    i.repo_slug.as_str(),
                    i.ticket_source_id.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (kept.as_str(), "repo-r1", "1"),
                (other_repo.as_str(), "repo-r2", "4")
            ]
        );
        conn.execute_batch("ALTER TABLE tickets RENAME TO gone")
            .unwrap();
        assert!(list_items(&conn).is_err());
    }

    #[test]
    fn reading_the_pools_needs_no_write_lock() {
        let (_dir, conn, _writer) = held_by_a_writer();
        Stores::on(&conn)
            .unwrap()
            .pool_views(crate::test_helpers::t0())
            .unwrap();
    }
}
