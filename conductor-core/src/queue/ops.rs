//! The queue's reads through runkon-ops (#4147): conductor as runkon's [`OpsHost`], and
//! [`read_queue`], the one reader behind `queue status`, the MCP tools and the API server.
//!
//! runkon lists the items and says what each waits for in its own terms. [`ConductorOpsHost`]
//! answers what only conductor knows: how an item is shown ([`StatusEntry`]), whether its
//! ticket's blockers are done, and which pool it would take its place in. [`read_queue`] then
//! words each item's one wait as conductor's ([`item_waits`]).
//!
//! That last step needs every entry at once (a place in line counts the items ahead), which a
//! host asked about one item can't give. So the API server's routes show the items through a
//! second host, [`SettledQueue`], which answers from a finished read.
//!
//! Nothing here asks GitHub, and nothing is written.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use runkon_ops::{ItemText, NoAdd, OpsHost, QueueOps};
use runkon_pool::SqlitePoolStore;
use runkon_queue::{
    BlockerStatus, ItemId, ItemRef, PhaseDef, PoolKey, QueueItem as StoredQueueItem, RunnerStores,
    SqliteQueueStore, Wait as RunkonWait,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

pub use runkon_ops::ItemFilter;

use super::after::waiting_after;
use super::item_wait::{item_waits, ticket_label};
use super::pool_wait::{held_merge, merge_at_gate};
use super::pools::{external_steps, PoolView};
use super::readiness::{
    delayed_steps, evaluate_stored, item_facts, own_run_usage_limit, start_held_by_merge,
    Evaluated, GateLookup, ItemFacts, StatusEntry, WaitingForMerge, WaitingOn,
};
use super::runkon::host::phase_pool;
use super::runkon::item::{phases, run_kind, unassigned_pool, ConductorItem, TICKET_BLOCKERS};
use super::runkon::mapping::RunkonItem;
use super::runner::{runner_status_with, RunnerStatus};
use super::store::{ReadError, Row, Stores};
use super::{QueueItem, QueueState, QueueStatus, QueueStatusItem};
use crate::config::Config;
use crate::db;
use crate::error::{ConductorError, Result};
use crate::workflow::engine_store::ConductorPersistence;
use crate::workflow::step_delay::{StepDelays, StepLimits};

// ---------------------------------------------------------------------------------------
// The payload and the detail
// ---------------------------------------------------------------------------------------

/// A stored item's payload. runkon fails a whole list for one payload it can't decode, so one
/// that isn't conductor's is kept as it is, and its item is shown without a detail.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoredPayload {
    Item(Box<ConductorItem>),
    Unreadable(Value),
}

type OpsItem = StoredQueueItem<StoredPayload>;

/// `item` with conductor's payload; `None` when that can't be read.
fn readable(item: &OpsItem) -> Option<RunkonItem> {
    match &item.payload {
        StoredPayload::Item(payload) => Some(item.with_payload((**payload).clone())),
        StoredPayload::Unreadable(_) => None,
    }
}

/// Conductor's own fields of an item: those of `conductor queue status --json`. `null` for an
/// item whose stored data can't be read.
#[derive(Debug, Clone)]
pub struct ItemDetail(Option<Box<StatusEntry>>);

impl Serialize for ItemDetail {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0
            .as_deref()
            .map(QueueStatusItem::from)
            .serialize(serializer)
    }
}

/// The schema of [`QueueStatusItem`], by its name. The schemas it refers to aren't collected:
/// the API's document has them already, from the routes that answer with a [`QueueStatus`].
#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for ItemDetail {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        <QueueStatusItem as utoipa::PartialSchema>::schema()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for ItemDetail {
    fn name() -> std::borrow::Cow<'static, str> {
        <QueueStatusItem as utoipa::ToSchema>::name()
    }
}

/// How the item `id` is shown: by its ticket, or by its ID when there is no entry of it.
fn item_text(id: &ItemId, entry: Option<StatusEntry>) -> ItemText<ItemDetail> {
    let Some(entry) = entry else {
        return ItemText::new(format!("item {id}"), ItemDetail(None));
    };
    let label = entry.item.label();
    let link = Some(entry.item.ticket_url.clone()).filter(|url| !url.is_empty());
    let text = ItemText::new(label, ItemDetail(Some(Box::new(entry))));
    match link {
        Some(link) => text.with_link(link),
        None => text,
    }
}

/// Whether the blockers of an item's ticket are done, given the ones that aren't.
fn blocker_status(blocker: &ItemRef, waiting_on: Option<&[WaitingOn]>) -> BlockerStatus {
    let is_ticket = matches!(blocker, ItemRef::External { kind, .. } if kind == TICKET_BLOCKERS);
    match waiting_on.filter(|_| is_ticket) {
        None => BlockerStatus::Unknown,
        Some([]) => BlockerStatus::Done,
        Some(open) => {
            let labels: Vec<String> = open
                .iter()
                .map(|w| ticket_label(&w.repo_slug, &w.source_id))
                .collect();
            BlockerStatus::Open {
                label: labels.join(", "),
            }
        }
    }
}

/// The pool `item` would take its place in for `phase`, as the runner's host answers it
/// ([`phase_pool`]). A failed lookup is logged and gives the pool of an item with no assignment.
pub(super) fn shown_pool(
    conn: &Connection,
    config: &Config,
    item: &OpsItem,
    phase: &PhaseDef,
    now: DateTime<Utc>,
) -> PoolKey {
    let Some(item) = readable(item) else {
        return phase.pool.clone();
    };
    phase_pool(conn, &config.queue, &item, phase, now)
        .or_else(|e| {
            tracing::warn!("queue: pool of item {} for {}: {e}", item.id, phase.name);
            unassigned_pool(conn, &item.payload, run_kind(&phase.name))
        })
        .unwrap_or_else(|_| phase.pool.clone())
}

// ---------------------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The stores a [`QueueOps`] reads, all on `conn`.
fn runner_stores(conn: &Arc<Mutex<Connection>>) -> Result<RunnerStores> {
    let queue = Arc::new(SqliteQueueStore::open_checked(Arc::clone(conn))?);
    // No sizes, so that opening the store writes nothing.
    let pools = SqlitePoolStore::open_checked(Arc::clone(conn), Vec::new())?;
    Ok(RunnerStores {
        queue: queue.clone(),
        runner: queue,
        pools: Arc::new(pools),
        runs: Arc::new(ConductorPersistence::new(Arc::clone(conn))),
    })
}

/// Conductor as runkon's [`OpsHost`], for one read of the queue. What the items have in common
/// ([`Shared`]) is read once, at the first question.
///
/// A host can't answer with an error. The first one is kept, and the reader returns it
/// ([`Self::take_failure`]): a part of the queue is never taken for all of it.
#[derive(Clone)]
struct ConductorOpsHost<'a> {
    state: Arc<Mutex<State<'a>>>,
}

struct State<'a> {
    conn: Arc<Mutex<Connection>>,
    config: &'a Config,
    filter: ItemFilter,
    limits: &'a mut StepLimits,
    now: DateTime<Utc>,
    /// The items a caller evaluated already ([`super::readiness::refresh`]).
    evaluated: Option<Evaluated>,
    shared: Option<Shared>,
    failed: Option<ConductorError>,
}

impl<'a> ConductorOpsHost<'a> {
    /// Ask `question` with the database. `None` when it fails, or one before it did.
    fn ask<T>(
        &self,
        question: impl FnOnce(&mut State<'a>, &Connection) -> Result<Option<T>>,
    ) -> Option<T> {
        let mut state = lock(&self.state);
        if state.failed.is_some() {
            return None;
        }
        let conn = Arc::clone(&state.conn);
        // runkon holds no lock of its stores while it asks the host.
        let conn = lock(&conn);
        question(&mut state, &conn).unwrap_or_else(|e| {
            state.failed = Some(e);
            None
        })
    }

    fn take_failure(&self) -> Option<ConductorError> {
        lock(&self.state).failed.take()
    }
}

impl OpsHost<StoredPayload> for ConductorOpsHost<'_> {
    type ItemDetail = ItemDetail;
    type AddRequest = NoAdd;

    fn item(&self, item: &OpsItem) -> ItemText<ItemDetail> {
        item_text(&item.id, self.ask(|state, conn| state.entry(conn, item)))
    }

    fn blocker(&self, item: &OpsItem, blocker: &ItemRef) -> BlockerStatus {
        let waiting_on = self.ask(|state, conn| state.waiting_on(conn, item));
        blocker_status(blocker, waiting_on.as_deref())
    }

    fn pool(&self, item: &OpsItem, phase: &PhaseDef) -> PoolKey {
        self.ask(|state, conn| Ok(Some(shown_pool(conn, state.config, item, phase, state.now))))
            .unwrap_or_else(|| phase.pool.clone())
    }

    // `may` stays the default, which refuses nothing: these operations only read the queue.
    // Conductor's own refusals come with the changes (#4148).
}

/// What the entries of one read have in common.
struct Shared {
    /// The items as stored, in queue order.
    stored: Vec<RunkonItem>,
    /// Each as conductor shows it, its state settled.
    items: Vec<QueueItem>,
    waiting_on: Vec<Vec<WaitingOn>>,
    /// Where each item is in the lists above.
    index: HashMap<ItemId, usize>,
    pools: Vec<PoolView>,
    /// The step of each item that waits on something outside, by item id.
    external: HashMap<String, String>,
    /// The merging items that wait for a person, and hold nothing meanwhile.
    at_gate: HashSet<String>,
    awake: Option<Duration>,
}

impl Shared {
    fn read(
        conn: &Connection,
        config: &Config,
        filter: ItemFilter,
        evaluated: Option<Evaluated>,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let stores = Stores::on(conn)?;
        let Evaluated { rows, waiting_on } = match evaluated {
            Some(evaluated) => evaluated,
            None => {
                let rows = match filter {
                    ItemFilter::Open => stores.open_rows(conn)?,
                    ItemFilter::All => stores.rows(conn)?,
                };
                evaluate_stored(conn, config, &stores, rows)?
            }
        };
        let (stored, items): (Vec<RunkonItem>, Vec<QueueItem>) =
            rows.into_iter().map(|row| (row.item, row.view)).unzip();
        let pools = stores.pool_views(now)?;
        let external = external_steps(conn, &items, &pools);
        let at_gate = items
            .iter()
            .filter(|item| {
                merge_at_gate(conn, item).unwrap_or_else(|e| {
                    tracing::warn!("{e}");
                    false
                })
            })
            .map(|item| item.id.clone())
            .collect();
        Ok(Shared {
            index: stored
                .iter()
                .enumerate()
                .map(|(at, item)| (item.id, at))
                .collect(),
            stored,
            items,
            waiting_on,
            pools,
            external,
            at_gate,
            awake: crate::process_utils::awake_for(),
        })
    }

    /// Put `row`, read on its own, in its item's place.
    fn put(&mut self, row: Row, waiting_on: Vec<WaitingOn>) -> usize {
        let id = row.item.id;
        match self.index.get(&id) {
            Some(&at) => {
                self.stored[at] = row.item;
                self.items[at] = row.view;
                self.waiting_on[at] = waiting_on;
                at
            }
            None => {
                let at = self.stored.len();
                self.stored.push(row.item);
                self.items.push(row.view);
                self.waiting_on.push(waiting_on);
                self.index.insert(id, at);
                at
            }
        }
    }

    /// The merge that `item` waits for, if any.
    fn merge_ahead(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Option<WaitingForMerge> {
        match item.state {
            QueueState::Merging => held_merge(conn, &self.items, &self.pools, item)
                .unwrap_or_else(|e| {
                    tracing::warn!("merge wait lookup failed for {}: {e}", item.label());
                    None
                })
                .map(|(step, ahead)| WaitingForMerge {
                    answered_step: Some(step),
                    ..WaitingForMerge::from(ahead)
                }),
            QueueState::Ready => {
                start_held_by_merge(config, &self.items, item, |id| self.at_gate.contains(id))
                    .map(WaitingForMerge::from)
            }
            _ => None,
        }
    }
}

/// Whether `read` is still the item `listed`. The note that a ticket is unblocked, which
/// [`super::readiness::refresh`] stores before the read, is no change: its rows have that state.
fn is_same(read: &RunkonItem, listed: &RunkonItem) -> bool {
    let mut read = read.clone();
    read.payload.unblocked = listed.payload.unblocked;
    read.revision = listed.revision;
    read.updated_at = listed.updated_at;
    read == *listed
}

impl State<'_> {
    /// Where `item` is in the [`Shared`] lists, which are read at the first question. One that
    /// another process changed since is read again, as runkon listed it. `None` when it can't
    /// be shown.
    fn position(&mut self, conn: &Connection, item: &OpsItem) -> Result<Option<usize>> {
        if self.shared.is_none() {
            let evaluated = self.evaluated.take();
            let read = Shared::read(conn, self.config, self.filter, evaluated, self.now)?;
            self.shared = Some(read);
        }
        let Some((shared, item)) = self.shared.as_mut().zip(readable(item)) else {
            return Ok(None);
        };
        let known = shared.index.get(&item.id).copied();
        if let Some(at) = known.filter(|&at| is_same(&shared.stored[at], &item)) {
            return Ok(Some(at));
        }
        let stores = Stores::on(conn)?;
        let row = match stores.read(conn, item) {
            Ok(row) => row,
            // Logged when the list was read.
            Err(ReadError::Unreadable(_)) => return Ok(None),
            Err(ReadError::Failed(e)) => return Err(e),
        };
        let Evaluated { rows, waiting_on } =
            evaluate_stored(conn, self.config, &stores, vec![row])?;
        // One row in, one out.
        let read = rows.into_iter().zip(waiting_on).next();
        Ok(read.map(|(row, waiting_on)| shared.put(row, waiting_on)))
    }

    fn waiting_on(&mut self, conn: &Connection, item: &OpsItem) -> Result<Option<Vec<WaitingOn>>> {
        let at = self.position(conn, item)?;
        let shared = self.shared.as_ref();
        Ok(at
            .zip(shared)
            .map(|(at, shared)| shared.waiting_on[at].clone()))
    }

    /// `item` with its `waiting_on` and the gate, merge or slot it waits for, what a retry of a
    /// failed one can do and the request a person has to answer. Its one `wait` is worked out
    /// from every entry, once they are all there ([`read_queue`]).
    fn entry(&mut self, conn: &Connection, item: &OpsItem) -> Result<Option<StatusEntry>> {
        let at = self.position(conn, item)?;
        let Some((at, shared)) = at.zip(self.shared.as_ref()) else {
            return Ok(None);
        };
        let now = self.now;
        let item = shared.items[at].clone();
        let ItemFacts {
            waiting_gate,
            waiting_for_slot,
            retry,
            person_request,
            run_status,
        } = item_facts(conn, &item, GateLookup::Lenient, now).unwrap_or_else(|e| {
            // Lenient lookups log their errors and don't return them; kept for safety.
            tracing::warn!("queue item {} lookup failed: {e}", item.label());
            ItemFacts::default()
        });
        let mut delays = StepDelays::new(&self.config.queue, self.limits);
        let delayed_step = delayed_steps(conn, &item, &mut delays, now, shared.awake)
            .into_iter()
            .next();
        // A run that died keeps its place until the lease ends: its item's own state counts.
        let under_way = matches!(
            item.state,
            QueueState::Running | QueueState::Preparing | QueueState::Merging
        );
        Ok(Some(StatusEntry {
            waiting_on: shared.waiting_on[at].clone(),
            waiting_for_merge: shared.merge_ahead(conn, self.config, &item),
            waiting_after: waiting_after(conn, &item),
            waiting_external: shared
                .external
                .get(&item.id)
                .filter(|_| under_way)
                .cloned(),
            waiting_gate,
            waiting_for_slot,
            retry,
            person_request,
            wait: None,
            run_status,
            delayed_step,
            item,
        }))
    }
}

// ---------------------------------------------------------------------------------------
// The reader
// ---------------------------------------------------------------------------------------

/// The queue at one moment.
pub struct QueueRead {
    /// The items in queue order, without those whose stored data can't be read (logged).
    pub entries: Vec<StatusEntry>,
    /// The runner's state, or why it couldn't be read: the entries are there without the waits
    /// that depend on it.
    pub runner: Result<RunnerStatus>,
}

/// The items that `filter` selects, each with what it waits for, and the runner's state, from
/// the database alone. A caller that polls keeps `limits` between calls, so that the history of
/// a long-running step isn't read every time.
///
/// Errors: a failure of the database.
pub fn read_queue(
    conn: &Connection,
    config: &Config,
    filter: ItemFilter,
    limits: &mut StepLimits,
) -> Result<QueueRead> {
    read_with(conn, config, filter, limits, None)
}

/// Every item, given as `evaluated` already.
pub(super) fn read_evaluated(
    conn: &Connection,
    config: &Config,
    evaluated: Evaluated,
) -> Result<QueueRead> {
    let limits = &mut StepLimits::default();
    read_with(conn, config, ItemFilter::All, limits, Some(evaluated))
}

fn read_with(
    conn: &Connection,
    config: &Config,
    filter: ItemFilter,
    limits: &mut StepLimits,
    evaluated: Option<Evaluated>,
) -> Result<QueueRead> {
    let now = Utc::now();
    // Declared before what is made on its connection, so dropped after it.
    let stores = Stores::on(conn)?;
    let shared_conn = stores.shared();
    let host = ConductorOpsHost {
        state: Arc::new(Mutex::new(State {
            conn: Arc::clone(&shared_conn),
            config,
            filter,
            limits,
            now,
            evaluated,
            shared: None,
            failed: None,
        })),
    };
    let runkon_stores = runner_stores(&shared_conn)?;
    let ops = QueueOps::<StoredPayload, _>::new(runkon_stores, phases(), host.clone());
    let listed = ops.list(filter, now);
    if let Some(e) = host.take_failure() {
        return Err(e);
    }
    let (mut entries, runkon_waits): (Vec<StatusEntry>, Vec<Option<RunkonWait>>) = listed?
        .items
        .into_iter()
        .filter_map(|item| Some((*item.detail.0?, item.wait)))
        .unzip();
    let runner = runner_status_with(conn, now, &crate::process_utils::pid_is_alive);
    if let Err(e) = &runner {
        tracing::warn!("queue runner lookup failed: {e}");
    }
    let run_limits: Vec<_> = entries
        .iter()
        .map(|entry| own_run_usage_limit(conn, &entry.item))
        .collect();
    let known_runner = runner.as_ref().ok();
    let waits = item_waits(&entries, &runkon_waits, known_runner, &run_limits, now);
    for (entry, wait) in entries.iter_mut().zip(waits) {
        entry.wait = wait;
    }
    Ok(QueueRead { entries, runner })
}

// ---------------------------------------------------------------------------------------
// For the API server
// ---------------------------------------------------------------------------------------

/// What the API server adds to runkon's list of the queue.
#[derive(Debug, Clone, Serialize)]
pub struct QueueSummary {
    pub runner_status: RunnerStatus,
    pub in_flight: bool,
}

struct SettledRead {
    entries: HashMap<String, StatusEntry>,
    summary: QueueSummary,
}

/// The queue for one request of the API server: runkon's operations on a connection of its own,
/// whose host shows each item as [`read_queue`] gives it, with its `wait`. The queue is read at
/// the first question, so a request that runkon refuses reads nothing.
#[derive(Clone)]
pub struct SettledQueue {
    conn: Arc<Mutex<Connection>>,
    config: Arc<Config>,
    filter: ItemFilter,
    read: Arc<OnceLock<std::result::Result<SettledRead, String>>>,
}

impl SettledQueue {
    /// The queue in the database file `db`. `filter` has to cover the items that are asked for.
    pub fn open(db: &Path, config: Config, filter: ItemFilter) -> Result<Self> {
        Ok(Self::on(db::open_database(db)?, config, filter))
    }

    fn on(conn: Connection, config: Config, filter: ItemFilter) -> Self {
        SettledQueue {
            conn: Arc::new(Mutex::new(conn)),
            config: Arc::new(config),
            filter,
            read: Arc::default(),
        }
    }

    /// runkon's operations on the queue. Only their reads may be used: the host has none of
    /// conductor's refusals of a change yet.
    pub fn ops(&self) -> Result<QueueOps<StoredPayload, Self>> {
        let stores = runner_stores(&self.conn)?;
        Ok(QueueOps::new(stores, phases(), self.clone()))
    }

    /// What goes beside runkon's list, or why the queue couldn't be read. A failure also leaves
    /// every item without its detail, so an answer made of them isn't to be sent.
    pub fn summary(&self) -> std::result::Result<QueueSummary, String> {
        let read = self.settled().as_ref().map_err(Clone::clone)?;
        Ok(read.summary.clone())
    }

    fn settled(&self) -> &std::result::Result<SettledRead, String> {
        self.read.get_or_init(|| {
            let conn = lock(&self.conn);
            settle(&conn, &self.config, self.filter).map_err(|e| e.to_string())
        })
    }

    fn entry(&self, item: &OpsItem) -> Option<&StatusEntry> {
        let read = self.settled().as_ref().ok()?;
        read.entries.get(&item.id.to_string())
    }
}

fn settle(conn: &Connection, config: &Config, filter: ItemFilter) -> Result<SettledRead> {
    let QueueRead { entries, runner } =
        read_queue(conn, config, filter, &mut StepLimits::default())?;
    let QueueStatus {
        runner: runner_status,
        items: _,
        in_flight,
    } = QueueStatus::new(&entries, &runner?);
    Ok(SettledRead {
        entries: entries
            .into_iter()
            .map(|entry| (entry.item.id.clone(), entry))
            .collect(),
        summary: QueueSummary {
            runner_status,
            in_flight,
        },
    })
}

impl OpsHost<StoredPayload> for SettledQueue {
    type ItemDetail = ItemDetail;
    type AddRequest = NoAdd;

    fn item(&self, item: &OpsItem) -> ItemText<ItemDetail> {
        item_text(&item.id, self.entry(item).cloned())
    }

    fn blocker(&self, item: &OpsItem, blocker: &ItemRef) -> BlockerStatus {
        let waiting_on = self.entry(item).map(|entry| entry.waiting_on.as_slice());
        blocker_status(blocker, waiting_on)
    }

    fn pool(&self, item: &OpsItem, phase: &PhaseDef) -> PoolKey {
        let conn = lock(&self.conn);
        shown_pool(&conn, &self.config, item, phase, Utc::now())
    }
}

/// The queue's operations over an empty database in memory, to describe the queue's routes with:
/// runkon's OpenAPI description reads from them only which routes there are.
pub fn queue_to_describe() -> Result<QueueOps<StoredPayload, SettledQueue>> {
    let conn = Connection::open_in_memory()?;
    SettledQueue::on(conn, Config::default(), ItemFilter::Open).ops()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::test_setters::{edit_item, insert_item, seed_runner, set_state};
    use crate::queue::{get_item, snapshot, CheckState};
    use crate::test_helpers::queue_fixture::check;
    use crate::test_helpers::{create_test_conn, insert_blocks_edge};

    /// Items 1 and 2 of the repo `r1`, 2 blocked by 1, and a runner that is this process.
    fn blocked_queue() -> (Connection, String, String) {
        let conn = create_test_conn();
        let first = insert_item(&conn, "r1", "1");
        let second = insert_item(&conn, "r1", "2");
        let ticket = |id: &str| get_item(&conn, id).unwrap().ticket_id;
        insert_blocks_edge(&conn, &ticket(&first), &ticket(&second));
        let lease = chrono::Duration::hours(1);
        seed_runner(&conn, std::process::id(), "test", lease);
        (conn, first, second)
    }

    fn read(conn: &Connection, filter: ItemFilter) -> Result<QueueRead> {
        let limits = &mut StepLimits::default();
        read_queue(conn, &Config::default(), filter, limits)
    }

    fn ids(read: &QueueRead) -> Vec<&str> {
        read.entries.iter().map(|e| e.item.id.as_str()).collect()
    }

    /// The runner checks a ticket before it asks for its blockers. The queue shows them already,
    /// from what the database knows.
    #[test]
    fn an_item_whose_check_is_due_shows_its_blockers() {
        let (conn, _, second) = blocked_queue();
        edit_item(&conn, &second, |item| {
            item.check = Some(check(CheckState::Due));
        })
        .unwrap();

        let entries = snapshot(&conn, &Config::default()).unwrap();
        let blockers: Vec<&str> = entries[1]
            .waiting_on
            .iter()
            .map(|w| w.source_id.as_str())
            .collect();
        assert_eq!(blockers, ["1"]);

        let label = entries[0].item.label();
        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open);
        let view = queue.ops().unwrap().get(&second, Utc::now()).unwrap();
        match view.wait {
            Some(RunkonWait::Blocker { blockers }) => assert_eq!(blockers[0].label, label),
            other => panic!("waits for {other:?}"),
        }
    }

    #[test]
    fn a_finished_item_is_read_only_when_asked_for() {
        let (conn, first, second) = blocked_queue();
        set_state(&conn, &first, QueueState::Merged, None).unwrap();
        let open = read(&conn, ItemFilter::Open).unwrap();
        assert_eq!(ids(&open), [second.as_str()]);
        let all = read(&conn, ItemFilter::All).unwrap();
        assert_eq!(ids(&all), [first.as_str(), second.as_str()]);
        assert!(all.runner.unwrap().running);
    }

    /// One item whose stored data can't be read hides no other: runkon's list has it without a
    /// detail, and the reader leaves it out.
    #[test]
    fn an_unreadable_item_is_listed_without_a_detail_and_left_out_of_the_entries() {
        let (conn, first, second) = blocked_queue();
        conn.execute(
            "UPDATE runkon_queue_items SET payload = '{\"from\": \"elsewhere\"}' WHERE id = ?1",
            [&first],
        )
        .unwrap();
        assert_eq!(
            ids(&read(&conn, ItemFilter::Open).unwrap()),
            [second.as_str()]
        );

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open);
        let list = queue
            .ops()
            .unwrap()
            .list(ItemFilter::Open, Utc::now())
            .unwrap();
        let shown: Vec<(String, bool)> = list
            .items
            .iter()
            .map(|item| (item.id.to_string(), item.detail.0.is_some()))
            .collect();
        assert_eq!(shown, [(first.clone(), false), (second, true)]);
        assert_eq!(list.items[0].label, format!("item {first}"));
        assert!(queue.summary().is_ok());
    }

    /// A part of the queue never passes for all of it.
    #[test]
    fn a_failure_of_the_database_fails_the_read() {
        let (conn, ..) = blocked_queue();
        // Only the host's own lookups need it: runkon lists the items without it.
        conn.execute_batch("ALTER TABLE ticket_dependencies RENAME TO gone")
            .unwrap();
        assert!(read(&conn, ItemFilter::Open).is_err());
        assert!(snapshot(&conn, &Config::default()).is_err());

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open);
        assert!(queue.summary().is_err());
    }

    /// The web shows each item as the reader gives it, its wait included.
    #[test]
    fn a_settled_item_has_the_entry_of_the_read() {
        let (conn, ..) = blocked_queue();
        let entries = snapshot(&conn, &Config::default()).unwrap();
        let expected: Vec<Value> = entries
            .iter()
            .map(|entry| serde_json::to_value(QueueStatusItem::from(entry)).unwrap())
            .collect();
        assert!(expected.iter().all(|item| !item["wait"].is_null()));

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open);
        let list = queue
            .ops()
            .unwrap()
            .list(ItemFilter::Open, Utc::now())
            .unwrap();
        let shown: Vec<Value> = list
            .items
            .iter()
            .map(|item| serde_json::to_value(&item.detail).unwrap())
            .collect();
        assert_eq!(shown, expected);
    }
}
