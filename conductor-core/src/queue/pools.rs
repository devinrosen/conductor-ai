//! The queue's pools as a person sees and sizes them (#4038): who has a place, who waits for one,
//! and how many places there are.
//!
//! What can be done with a pool is runkon's ([`runkon_ops::PoolOps`]), for `conductor queue pool`,
//! the MCP tools and the web routes alike. Conductor adds what runkon can't know: the ticket or
//! workflow a holder stands for, and pools named by the key a person types (`merge:alpha/main`)
//! instead of runkon's id, which the web routes take.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};
use runkon_pool::{Holder, PoolKey, PoolStore as _};
use runkon_queue::{QueueStore as _, HOST_PRIORITY_MIN};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use runkon_ops::{
    CapacityReset, CapacitySet, ChangeWatcher, HolderView, OpError, PoolOps, PoolView, Refusal,
    RefusalCode, SetCapacity, Topic,
};
pub use runkon_pool::{LiveCapacity, PoolCapacity, SpecCapacity};

use super::assignments::{list_assignments, places_of, resolve, Assignment, Runs};
use super::branch_suites::BRANCH_SUITES_PRIORITY;
use super::outside::OUTSIDE_PRIORITY;
use super::pause::parse_length;
use super::pool_commands::{add_commands, commands_in, PoolCommand};
use super::priority::{decode, stage_of, WaiterKey};
use super::runkon::item::{compute_places, ConductorItem, AGENT_POOL, COMPUTE_POOL, EXTERNAL_POOL};
use super::runkon::mapping::RunkonItem;
use super::runkon::pool_store::pool_store_on;
use super::step_pools::{ancestors_of_many, root_of_ancestry, unpooled_steps, UnpooledStep};
use super::store::{list_live_items, Stores};
use super::QueueItem;
use crate::config::{Config, QueueConfig};
use crate::db::{connection_db_path, open_database_read_only};
use crate::error::{ConductorError, Result};
use crate::needs_you::{queue_item_about, run_about, RequestAbout};
use crate::pipeline::verify_run::ComputePlaces;
use crate::waits::root_run_id;

/// Every pool, in the shape `GET /api/pools` answers with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolList {
    /// Every pool in use, and every key and pattern with a size, each once, ordered by key.
    pub pools: Vec<PoolView>,
    /// The running steps in no pool, oldest first (#4189), so that a view by pool accounts for
    /// every running ticket. Empty from [`list_pools`], which has no database to read them from.
    #[serde(default)]
    pub unpooled: Vec<UnpooledStep>,
}

/// Every pool, and which workflows use which: `conductor queue pool list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolOverview {
    #[serde(flatten)]
    pub pools: PoolList,
    /// The assignments in force, as [`list_assignments`] has them.
    pub assignments: Vec<Assignment>,
    /// Where each waiter of each pool stands in line (#4227), in the pools' order and each
    /// pool's waiters' order.
    pub waiter_ranks: Vec<WaiterRank>,
}

/// Where a pool waiter stands in line (#4227): its priority, lower first, with the rank in it and
/// why it has that rank.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaiterRank {
    /// The pool's key.
    pub pool: String,
    pub holder: Holder,
    pub priority: i64,
    /// The rank the priority gives, after any move-up of a long wait. `None` for an outside run
    /// and an answered gate, which go ahead of every rank.
    pub rank: Option<u8>,
    /// The waiter's stage (`merge`, `prepare`, `review` or `implement`), or `outside` or `gate`.
    /// `None` when it can't be told.
    pub key: Option<WaiterKey>,
}

/// A pool whose size was set live, for `queue status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LivePoolSize {
    /// The pool or pattern that was set, such as `agent` or `merge:*`.
    pub pool: String,
    /// How many places it has now. 0 holds it.
    pub capacity: u32,
    /// How many it has after a reset: the size the runner last recorded from the config. `null`
    /// when the config gives it none of its own.
    pub default_capacity: Option<u32>,
    /// When the size ends by itself (RFC 3339); `null` until `queue pool reset`.
    pub until: Option<String>,
}

/// A command started with `conductor queue pool run` (#4153), for `queue status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolProcess {
    /// The pool, such as `simulator`.
    pub pool: String,
    /// The command, with the run and step it was started in, or its process ID outside a run:
    /// `ui-test.sh --fast (alpha#41, ticket-to-pr at implement)`.
    pub label: String,
    /// It has a place in the pool. Otherwise it waits for one.
    pub has_place: bool,
    /// When it got the place, or started to wait (RFC 3339).
    pub since: String,
}

/// The pool operations on the database file `db`, with holders labelled by their ticket or
/// workflow. They see what every other process sees, and need no live runner.
pub fn open_pools(db: &Path) -> Result<PoolOps> {
    // Read-only, and a connection of its own: a label is looked up after the store call returned.
    let labels = open_database_read_only(db)?.ok_or_else(|| {
        ConductorError::InvalidInput(format!("there is no database at {}", db.display()))
    })?;
    // No sizes, so that opening the store records none as the config's.
    let store = pool_store_on(db, Vec::new())?;
    let labels = Mutex::new(labels);
    let config = Config::default();
    Ok(PoolOps::new(Arc::new(store)).with_labels(move |holder| {
        let conn = labels.lock().unwrap_or_else(PoisonError::into_inner);
        holder_label(&conn, &config, holder)
    }))
}

/// Pool operations over an empty store of no database, to describe the pool routes with: runkon's
/// OpenAPI description takes the operations it describes, and reads from them only which routes
/// they mount (runkon 0.22). Pools only, as the API server mounts them.
pub fn pools_to_describe() -> PoolOps {
    let store = runkon_pool::InMemoryPoolStore::new(Vec::new())
        .expect("an empty list of pool sizes is valid");
    PoolOps::new(Arc::new(store))
}

/// [`open_pools`] on the file `conn` is open on.
pub fn open_pools_of(conn: &Connection) -> Result<PoolOps> {
    let db = connection_db_path(conn)
        .ok_or_else(|| ConductorError::InvalidInput("the pools need a database file".into()))?;
    open_pools(&db)
}

/// What `holder` stands for: `alpha#41` for a queue item, `alpha#41 (ticket-to-pr)` for a run,
/// with the workflow at the root of its tree. `None`, which shows runkon's kind and id, when
/// nothing is known about it.
///
/// No times in it: a watcher compares labels, and one that moves would be a change each time.
fn holder_label(conn: &Connection, config: &Config, holder: &Holder) -> Option<String> {
    match holder {
        Holder::QueueItem { item_id, .. } => ticket_of(&queue_item_about(conn, item_id, None)),
        Holder::Run { run_id, .. } => {
            let root = root_run_id(conn, run_id).unwrap_or_else(|e| {
                tracing::warn!("pools: looking up the root of run {run_id} failed: {e}");
                run_id.clone()
            });
            let about = run_about(conn, config, &root);
            run_label(
                about.repo.as_deref(),
                about.ticket.as_deref(),
                about.workflow.as_deref(),
            )
        }
        // It carries its own label, which runkon shows.
        Holder::Process { .. } => None,
    }
}

/// A holder or waiter in words, with since when it is one: `alpha#41 (ticket-to-pr) at implement
/// since <time>`, or a process (`queue pool run`) by its own label.
pub fn describe_holder(view: &HolderView) -> String {
    let since = view.since.to_rfc3339();
    match &view.holder {
        // Its label is also its part.
        Holder::Process { .. } => format!("{} since {since}", view.label),
        holder => format!("{} at {} since {since}", view.label, holder.part()),
    }
}

/// How a run is named: `alpha#41 (ticket-to-pr)`, or `ticket-to-pr in alpha` without a ticket,
/// or the workflow alone. `None` when no workflow is known and there is no ticket.
pub(crate) fn run_label(
    repo: Option<&str>,
    ticket: Option<&str>,
    workflow: Option<&str>,
) -> Option<String> {
    match (ticket_name(repo, ticket), workflow, repo) {
        (Some(ticket), Some(workflow), _) => Some(format!("{ticket} ({workflow})")),
        (Some(ticket), None, _) => Some(ticket),
        (None, Some(workflow), Some(repo)) => Some(format!("{workflow} in {repo}")),
        (None, workflow, _) => workflow.map(str::to_string),
    }
}

fn ticket_of(about: &RequestAbout) -> Option<String> {
    ticket_name(about.repo.as_deref(), about.ticket.as_deref())
}

/// `alpha#41`: the ticket in its repo.
pub(super) fn ticket_name(repo: Option<&str>, ticket: Option<&str>) -> Option<String> {
    Some(format!("{}#{}", repo?, ticket?))
}

/// Every pool at `now`, without the running steps in no pool.
pub fn list_pools(pools: &PoolOps, now: DateTime<Utc>) -> Result<PoolList> {
    Ok(PoolList {
        pools: pools.list(now)?,
        unpooled: Vec::new(),
    })
}

/// Every pool at `now`, and the running steps on `conn`'s database that are in none.
pub fn list_pools_with_steps(
    conn: &Connection,
    pools: &PoolOps,
    now: DateTime<Utc>,
) -> Result<PoolList> {
    let views = pools.list(now)?;
    let unpooled = unpooled_steps(conn, &views)?;
    Ok(PoolList {
        pools: views,
        unpooled,
    })
}

/// Every pool and every assignment at `now`.
pub fn pool_overview(
    conn: &Connection,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<PoolOverview> {
    Ok(PoolOverview {
        pools: list_pools_with_steps(conn, &open_pools_of(conn)?, now)?,
        assignments: list_assignments(conn, config, now)?,
        waiter_ranks: waiter_ranks(conn, now)?,
    })
}

/// [`pool_overview`] as `conductor queue pool list --json` and the MCP tool
/// `conductor_queue_pool_list` give it: with the `command` of each command that holds or waits
/// ([`add_commands`]).
pub fn pool_overview_json(
    conn: &Connection,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<Value> {
    let overview = pool_overview(conn, config, now)?;
    let mut json = serde_json::to_value(&overview)
        .map_err(|e| ConductorError::Workflow(format!("the pools can't be shown: {e}")))?;
    add_commands(conn, &mut json)?;
    Ok(json)
}

/// Where each pool waiter on `conn`'s database stands at `now` ([`WaiterRank`]). A waiter below
/// runkon's lowest host priority is an answered gate when it belongs to a queue item, else an
/// outside run. Any other has the rank its priority gives, and its item's stage.
pub fn waiter_ranks(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<WaiterRank>> {
    let db = connection_db_path(conn)
        .ok_or_else(|| ConductorError::InvalidInput("the pools need a database file".into()))?;
    // No sizes, so that opening the store records none as the config's.
    let statuses = pool_store_on(&db, Vec::new())?.status(now)?;
    if statuses.iter().all(|status| status.waiters.is_empty()) {
        return Ok(Vec::new());
    }
    let runs = queue_items_of_runs(conn)?;
    let stores = Stores::on(conn)?;
    let mut items: HashMap<String, RunkonItem> = HashMap::new();
    for stored in stores.queue.list_open()? {
        match stored.decode::<ConductorItem>() {
            Ok(item) => {
                items.insert(item.id.to_string(), item);
            }
            Err(e) => tracing::warn!("pools: leaving out item {}: {e}", stored.id),
        }
    }
    let mut seen = HashMap::new();
    let mut ranks = Vec::new();
    for status in &statuses {
        for waiter in &status.waiters {
            let item = item_of_holder(conn, &runs, &mut seen, &waiter.holder);
            let (rank, key) = if waiter.priority == BRANCH_SUITES_PRIORITY {
                (None, Some(WaiterKey::BranchSuites))
            } else if waiter.priority < HOST_PRIORITY_MIN {
                let key = match item {
                    Some(_) => Some(WaiterKey::Gate),
                    None if waiter.priority == OUTSIDE_PRIORITY => Some(WaiterKey::Outside),
                    None => None,
                };
                (None, key)
            } else {
                let item = item.as_ref().and_then(|id| items.get(id));
                let stage = item.and_then(|item| {
                    stage_of(conn, item)
                        .inspect_err(|e| {
                            tracing::warn!("pools: reading the stage of item {}: {e}", item.id)
                        })
                        .ok()
                        .flatten()
                });
                (decode(waiter.priority), stage.map(WaiterKey::Rank))
            };
            ranks.push(WaiterRank {
                pool: status.pool.as_str().to_string(),
                holder: waiter.holder.clone(),
                priority: waiter.priority,
                rank,
                key,
            });
        }
    }
    Ok(ranks)
}

/// The most places a pool of this size lets be taken: `None` when it has no limit. This is the one
/// place that maps each kind of size to a limit; the rest of conductor asks it.
pub fn limit_of(size: &PoolCapacity) -> Option<u32> {
    match size {
        PoolCapacity::Limited { places, .. } => Some(*places),
        // Nothing sizes it any more, so it has no places.
        PoolCapacity::NotConfigured => Some(0),
        // A pool with no limit is never full.
        PoolCapacity::Unlimited | PoolCapacity::External => None,
        // A kind this conductor doesn't know: runkon's own limit for it.
        size => size.limit(),
    }
}

/// The size the `compute` pool has at `now` in the database file `db`, for verify's share of the
/// cores: the one `queue pool list` shows, a live size included, and the config's when no size is
/// recorded or there is no database. The config's too, with a note that says why, when the database
/// can't be read. The file is only read: never created and never migrated.
pub fn compute_places_now(db: &Path, config: &Config, now: DateTime<Utc>) -> ComputePlaces {
    let of_config = compute_places(config);
    match recorded_compute_places(db, &config.queue, now) {
        Ok(size) => ComputePlaces::of(size.unwrap_or(of_config)),
        Err(e) => ComputePlaces {
            size: Some(of_config),
            note: Some(unread_size_note(&e, db)),
        },
    }
}

/// The `compute` pool's size as the database has it; `None` without a database, and for a pool that
/// has no number of places.
fn recorded_compute_places(
    db: &Path,
    config: &QueueConfig,
    now: DateTime<Utc>,
) -> Result<Option<u32>> {
    let Some(conn) = open_database_read_only(db)? else {
        return Ok(None);
    };
    let (size, _) = places_of(&conn, config, &PoolKey::new(COMPUTE_POOL), now)?;
    Ok(match size {
        // Not the 0 places of `limit_of`: a pool that nobody sized isn't held.
        PoolCapacity::NotConfigured => None,
        size => limit_of(&size),
    })
}

/// Why the config's size is used. On one line and without the database's path, because verify's
/// summary can end up in a PR.
fn unread_size_note(error: &ConductorError, db: &Path) -> String {
    let reason = error
        .to_string()
        .replace(&*db.to_string_lossy(), "the database");
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("compute pool's live size not read, using the config's: {reason}")
}

/// What to tell a person who starts a run of `workflow` outside the queue at `now` when its pool
/// has no free place: that the run waits, for which pool, and who has the places. `None` when the
/// run has no pool, or a place is free.
pub fn full_pool_note(
    conn: &Connection,
    config: &QueueConfig,
    workflow: &str,
    repo_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let Some(pool) = resolve(conn, config, workflow, repo_id, Runs::Outside, now)?.key() else {
        return Ok(None);
    };
    let (size, holders) = places_of(conn, config, &pool, now)?;
    let Some(places) = limit_of(&size) else {
        return Ok(None);
    };
    if u32::try_from(holders.len()).is_ok_and(|held| held < places) {
        return Ok(None);
    }
    let why = if places == 0 {
        "is held, with no places".to_string()
    } else {
        let labels = Config::default();
        let holders: Vec<String> = holders
            .iter()
            .map(|h| {
                let label = holder_label(conn, &labels, &h.holder);
                let label = label.unwrap_or_else(|| h.label.clone());
                format!("{label} since {}", h.since.to_rfc3339())
            })
            .collect();
        format!("is full ({})", holders.join(", "))
    };
    Ok(Some(format!(
        "The pool {pool} {why}: the run waits for a place before its first agent step, ahead of \
         queued items. `conductor queue pool list` shows the line."
    )))
}

/// Give the pool or pattern `key` `capacity` places from `now`, for as long as `for_` says (`1h`)
/// or until it is reset. The `external` pool has no size to set.
pub fn set_pool_size(
    pools: &PoolOps,
    key: &str,
    capacity: u32,
    for_: Option<&str>,
    now: DateTime<Utc>,
) -> Result<CapacitySet> {
    let key = sizable_key(key)?;
    let until = for_
        .map(|length| Ok::<_, ConductorError>(now + Duration::seconds(parse_size_for(length)?)))
        .transpose()?;
    let request = SetCapacity { capacity, until };
    pools
        .set_capacity(key.id().as_str(), &request, now)
        .map_err(|e| in_words(pools, &key, e, now))
}

/// Give the pool or pattern `key` its size from the config back.
pub fn reset_pool_size(pools: &PoolOps, key: &str, now: DateTime<Utc>) -> Result<CapacityReset> {
    let key = sizable_key(key)?;
    pools
        .reset_capacity(key.id().as_str(), now)
        .map_err(|e| in_words(pools, &key, e, now))
}

/// Whether `key`, as a person types it, is the pool of the queue's agent steps.
pub fn is_agent_pool(key: &str) -> bool {
    pool_key(key).as_str() == AGENT_POOL
}

fn pool_key(key: &str) -> PoolKey {
    PoolKey::new(key.trim())
}

/// The pool `key`, unless it is `external`, which has no limit. Refused here and not only by the
/// store, which doesn't know the pool before a runner or a run recorded it.
fn sizable_key(key: &str) -> Result<PoolKey> {
    let key = pool_key(key);
    if key.as_str() == EXTERNAL_POOL {
        return Err(ConductorError::InvalidInput(format!(
            "the pool {EXTERNAL_POOL} has no limit, so its size can't be set"
        )));
    }
    Ok(key)
}

/// The seconds of a `--for` of a size.
fn parse_size_for(length: &str) -> Result<i64> {
    parse_length(length).map_err(|e| {
        e.in_words(
            length,
            "how long the size lasts",
            "a size with a time limit",
            "keep it until `conductor queue pool reset`",
        )
    })
}

/// `error` about the pool `key`, with the key where runkon names its id.
fn in_words(pools: &PoolOps, key: &PoolKey, error: OpError, now: DateTime<Utc>) -> ConductorError {
    let code = error.refusal().map(|refusal| refusal.code);
    let message = match code {
        Some(RefusalCode::UnknownPool) => {
            let known = match pools.list(now) {
                Ok(known) => known,
                Err(e) => return e.into(),
            };
            unknown_pool(key, &known)
        }
        Some(RefusalCode::InvalidPoolId) => format!(
            "{:?} can't be a pool: give its name, with a `*` only at the end of a pattern such as \
             `merge:*`",
            key.as_str()
        ),
        _ => return error.into(),
    };
    ConductorError::InvalidInput(message)
}

fn unknown_pool(key: &PoolKey, known: &[PoolView]) -> String {
    let key = key.as_str();
    if known.is_empty() {
        return format!(
            "unknown pool {key:?}: no pool has a size yet; start the queue runner once \
             (`conductor queue run`), which records the sizes from the config"
        );
    }
    let known: Vec<&str> = known.iter().map(|pool| pool.key.as_str()).collect();
    format!(
        "unknown pool {key:?}: it is neither in the config nor in use; the pools are {}",
        known.join(", ")
    )
}

/// The sizes set live among `views`, each under the key or pattern it was set on.
pub(super) fn live_sizes(views: &[PoolView]) -> Vec<LivePoolSize> {
    views
        .iter()
        .filter(|view| view.sized_by.as_ref().is_some_and(|by| by.key == view.key))
        .filter_map(|view| match &view.size {
            PoolCapacity::Limited {
                live: Some(live),
                default,
                ..
            } => Some(LivePoolSize {
                pool: view.key.to_string(),
                capacity: live.places,
                default_capacity: *default,
                until: live.until.map(|until| until.to_rfc3339()),
            }),
            PoolCapacity::Limited { live: None, .. }
            | PoolCapacity::Unlimited
            | PoolCapacity::External
            | PoolCapacity::NotConfigured => None,
            // A kind this conductor doesn't know: runkon's own live size for it, if any.
            size => size.live().map(|live| LivePoolSize {
                pool: view.key.to_string(),
                capacity: live.places,
                default_capacity: size.default(),
                until: live.until.map(|until| until.to_rfc3339()),
            }),
        })
        .collect()
}

/// The processes among the holders and waiters of `views`.
pub(super) fn pool_processes(views: &[PoolView]) -> Vec<PoolProcess> {
    let mut found = Vec::new();
    for view in views {
        for (entries, has_place) in [(&view.holders, true), (&view.waiters, false)] {
            let processes = entries.iter().filter(|entry| entry.holder.is_process());
            found.extend(processes.map(|entry| PoolProcess {
                pool: view.key.to_string(),
                label: entry.label.clone(),
                has_place,
                since: entry.since.to_rfc3339(),
            }));
        }
    }
    found
}

/// The queue item each run belongs to (#4264), run id to item id: the ticket, `prepare-merge`
/// and merge runs of each live item ([`super::QueueItem::run_ids`]), and the run of its check
/// that the ticket is ready.
pub fn queue_items_of_runs(conn: &Connection) -> Result<HashMap<String, String>> {
    Ok(runs_of_items(&list_live_items(conn)?))
}

/// [`queue_items_of_runs`] for the items at hand.
fn runs_of_items(items: &[QueueItem]) -> HashMap<String, String> {
    let mut runs = HashMap::new();
    for item in items {
        let check_run = item.check.as_ref().and_then(|c| c.run_id.clone());
        for run in item.run_ids().into_iter().chain(check_run) {
            runs.entry(run).or_insert_with(|| item.id.clone());
        }
    }
    runs
}

/// The step that waits on something outside for each of `items` whose run, or one below it, has a
/// place in an external pool of `views` (#4274), by item id. Looks nothing up while no such pool
/// has a holder.
pub(super) fn external_steps(
    conn: &Connection,
    items: &[QueueItem],
    views: &[PoolView],
) -> HashMap<String, String> {
    let external = views
        .iter()
        .filter(|view| matches!(view.size, PoolCapacity::External));
    let holders: Vec<&Holder> = external
        .flat_map(|view| &view.holders)
        .map(|held| &held.holder)
        .collect();
    let mut steps = HashMap::new();
    if holders.is_empty() {
        return steps;
    }
    let runs = runs_of_items(items);
    let mut seen = HashMap::new();
    for holder in holders {
        if let Some(item) = item_of_holder(conn, &runs, &mut seen, holder) {
            steps
                .entry(item)
                .or_insert_with(|| holder.part().to_string());
        }
    }
    steps
}

/// The queue item `holder` belongs to, given [`queue_items_of_runs`]'s `runs`: a queue item
/// holder's own item, or the item of a run or of the root of its tree (a child run of a ticket
/// run belongs to the ticket's item). `None` when it belongs to none. `seen` remembers the answer
/// for each run id, so a run that holds or waits in several places is looked up once.
pub fn item_of_holder(
    conn: &Connection,
    runs: &HashMap<String, String>,
    seen: &mut HashMap<String, Option<String>>,
    holder: &Holder,
) -> Option<String> {
    item_of_holder_by(runs, holder, None, |run_id| {
        seen.entry(run_id.to_string())
            .or_insert_with(|| {
                root_run_id(conn, run_id)
                    .inspect_err(|e| {
                        tracing::warn!("pools: looking up the root of run {run_id} failed: {e}")
                    })
                    .ok()
            })
            .clone()
    })
}

/// The one holder-to-item mapping, given `root_of`, which finds the root of a run that isn't one
/// of `runs` (`None` when it can't). A process belongs to the item of `command_run`, the run that
/// started it ([`run_id`](super::pool_commands::PoolCommand::run_id)), by the rule a run has, and
/// to none without one.
fn item_of_holder_by(
    runs: &HashMap<String, String>,
    holder: &Holder,
    command_run: Option<&str>,
    mut root_of: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let run_id = match holder {
        Holder::QueueItem { item_id, .. } => return Some(item_id.clone()),
        Holder::Run { run_id, .. } => run_id.as_str(),
        Holder::Process { .. } => command_run?,
    };
    runs.get(run_id)
        .or_else(|| root_of(run_id).and_then(|root| runs.get(&root)))
        .cloned()
}

/// Puts `item_id` on each holder and waiter of the pool list `list` (`GET /api/pools`'s JSON)
/// that belongs to a queue item ([`item_of_holder`]), so a client needs no matching of its own.
/// An entry that belongs to none gets no `item_id`.
pub fn add_item_ids(conn: &Connection, list: &mut Value) -> Result<()> {
    let commands = commands_in(conn, list)?;
    add_item_ids_with(conn, &list_live_items(conn)?, &commands, list)
}

/// [`add_item_ids`] given the live queue `items` and the rows of the `commands` among the holders
/// and waiters ([`commands_in`]). The roots of the runs among the holders and waiters, and of the
/// runs that started the commands, are read in one query.
pub fn add_item_ids_with(
    conn: &Connection,
    items: &[QueueItem],
    commands: &HashMap<String, PoolCommand>,
    list: &mut Value,
) -> Result<()> {
    let runs = runs_of_items(items);
    let Some(pools) = list.get_mut("pools").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    // Each entry's holder, read once, in the order of the list.
    let mut holders: Vec<Option<Holder>> = Vec::new();
    for pool in pools.iter() {
        let key = pool.get("key").cloned().unwrap_or(Value::Null);
        for side in ["holders", "waiters"] {
            let Some(entries) = pool.get(side).and_then(Value::as_array) else {
                continue;
            };
            for entry in entries {
                holders.push(entry.get("holder").and_then(|h| {
                    serde_json::from_value::<Holder>(h.clone())
                        .inspect_err(|e| {
                            tracing::warn!(
                                "pools: pool {key} has a {side} entry whose holder {h} doesn't parse: {e}"
                            )
                        })
                        .ok()
                }));
            }
        }
    }
    let command_run = |holder: &Holder| -> Option<String> {
        match holder {
            Holder::Process { id, .. } => commands.get(id)?.run_id.clone(),
            _ => None,
        }
    };
    let outside: Vec<String> = holders
        .iter()
        .flatten()
        .filter_map(|holder| match holder {
            Holder::Run { run_id, .. } => Some(run_id.clone()),
            Holder::Process { .. } => command_run(holder),
            Holder::QueueItem { .. } => None,
        })
        .filter(|run_id| !runs.contains_key(run_id))
        .collect();
    let outside: Vec<&str> = outside.iter().map(String::as_str).collect();
    let roots: HashMap<String, String> = ancestors_of_many(conn, &outside)?
        .into_iter()
        .map(|(run_id, up)| {
            let root = root_of_ancestry(&run_id, Some(&up));
            (run_id, root)
        })
        .collect();
    let mut holders = holders.into_iter();
    for pool in pools {
        for side in ["holders", "waiters"] {
            let Some(entries) = pool.get_mut(side).and_then(Value::as_array_mut) else {
                continue;
            };
            for entry in entries {
                let holder = holders.next().flatten();
                let item = holder.and_then(|h| {
                    let started_in = command_run(&h);
                    item_of_holder_by(&runs, &h, started_in.as_deref(), |run_id| {
                        roots.get(run_id).cloned()
                    })
                });
                if let (Some(item), Some(fields)) = (item, entry.as_object_mut()) {
                    fields.insert("item_id".to_string(), Value::String(item));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_run_is_named_by_its_ticket_workflow_and_repo() {
        let label = super::run_label;
        assert_eq!(
            label(Some("alpha"), Some("41"), Some("ticket-to-pr")).as_deref(),
            Some("alpha#41 (ticket-to-pr)")
        );
        assert_eq!(
            label(Some("alpha"), Some("41"), None).as_deref(),
            Some("alpha#41")
        );
        assert_eq!(
            label(Some("alpha"), None, Some("review-pr")).as_deref(),
            Some("review-pr in alpha")
        );
        assert_eq!(
            label(None, None, Some("review-pr")).as_deref(),
            Some("review-pr")
        );
        assert_eq!(label(None, None, None), None);
    }

    use runkon_pool::{PoolSpec, SqlitePoolStore};

    use super::*;
    use crate::queue::assignments::{assign, AssignRequest, AssignmentConfig, RunsChoice};
    use crate::queue::{fill_pool, give_step_an_external_place, insert_item, item_id};
    use crate::test_helpers::{insert_test_wf_run, open_test_db_file};
    use crate::tickets::TicketSyncer;

    #[test]
    fn limit_of_gives_each_kind_of_size_its_limit() {
        let limited = PoolCapacity::Limited {
            places: 3,
            default: None,
            live: None,
        };
        assert_eq!(limit_of(&limited), Some(3));
        assert_eq!(limit_of(&PoolCapacity::NotConfigured), Some(0));
        assert_eq!(limit_of(&PoolCapacity::Unlimited), None);
        assert_eq!(limit_of(&PoolCapacity::External), None);
    }

    /// A database file as a runner left it, with the sizes of the queue's own pools.
    struct Db {
        _dir: tempfile::TempDir,
        conn: Connection,
        store: SqlitePoolStore,
        pools: PoolOps,
        now: DateTime<Utc>,
    }

    fn db(sizes: &[(&str, u32)]) -> Db {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        let specs = sizes.iter().map(|(key, n)| PoolSpec::new(*key, *n));
        let store = SqlitePoolStore::open(&path, specs.collect()).unwrap();
        Db {
            pools: open_pools_of(&conn).unwrap(),
            _dir: dir,
            conn,
            store,
            now: "2026-12-01T10:00:00Z".parse().unwrap(),
        }
    }

    fn sized() -> Db {
        db(&[("agent", 1), ("check", 1), ("merge:*", 1)])
    }

    impl Db {
        fn view(&self, key: &str) -> PoolView {
            let list = list_pools(&self.pools, self.now).unwrap();
            let found = list.pools.into_iter().find(|p| p.key.as_str() == key);
            found.unwrap_or_else(|| panic!("no pool {key}"))
        }

        /// The label of `holder`.
        fn label(&self, holder: Holder) -> String {
            let pool = PoolKey::new("check");
            let lease = Duration::minutes(5);
            let place = self.store.acquire(&pool, &holder, 0, lease, self.now);
            let place = place.unwrap().expect("the pool is full");
            let label = self.view("check").holders[0].label.clone();
            assert!(self.store.release(&place).unwrap().is_applied());
            label
        }

        fn refused(&self, key: &str) -> String {
            let set = set_pool_size(&self.pools, key, 2, None, self.now).unwrap_err();
            let reset = reset_pool_size(&self.pools, key, self.now).unwrap_err();
            assert!(matches!(set, ConductorError::InvalidInput(_)), "{set:?}");
            assert_eq!(set.to_string(), reset.to_string());
            set.to_string()
        }
    }

    #[test]
    fn runs_and_holders_map_to_their_queue_item() {
        use crate::queue::{set_merge_run, set_prepare_run, set_run};

        let db = sized();
        let item = insert_item(&db.conn, "r1", "41");
        for run in ["root", "child", "prep", "merge", "other"] {
            insert_test_wf_run(&db.conn, run, "ticket-to-pr", "running", None);
        }
        db.conn
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'child'",
                [],
            )
            .unwrap();
        set_run(&db.conn, &item, "root").unwrap();
        set_prepare_run(&db.conn, &item, Some("prep")).unwrap();
        set_merge_run(&db.conn, &item, Some("merge")).unwrap();

        let runs = queue_items_of_runs(&db.conn).unwrap();
        for run in ["root", "prep", "merge"] {
            assert_eq!(runs.get(run), Some(&item), "{run}");
        }
        let mut seen = HashMap::new();
        let mut of = |holder: Holder| item_of_holder(&db.conn, &runs, &mut seen, &holder);
        assert_eq!(of(Holder::run("child", "implement")), Some(item.clone()));
        assert_eq!(of(Holder::run("prep", "rebase")), Some(item.clone()));
        assert_eq!(of(Holder::run("other", "implement")), None);
        // A second ask for the same run is answered from the memo, not the database.
        db.conn
            .execute("DELETE FROM workflow_runs WHERE id = 'child'", [])
            .unwrap();
        assert_eq!(of(Holder::run("child", "plan")), Some(item.clone()));
        assert_eq!(
            of(Holder::queue_item(item.clone(), "merge")),
            Some(item.clone())
        );

        let mut list = serde_json::json!({
            "pools": [{
                "holders": [{"holder": {"kind": "run", "run_id": "prep", "step": "rebase"}}],
                "waiters": [{"holder": {"kind": "run", "run_id": "other", "step": "plan"}}],
            }]
        });
        add_item_ids(&db.conn, &mut list).unwrap();
        assert_eq!(list["pools"][0]["holders"][0]["item_id"], item.as_str());
        assert!(list["pools"][0]["waiters"][0].get("item_id").is_none());
    }

    /// The item ids put on a pool list, with every run's root read in one query, are those found
    /// by asking for each holder on its own.
    #[test]
    fn item_ids_found_together_are_those_found_one_by_one() {
        use crate::queue::{set_merge_run, set_prepare_run, set_run, set_state, QueueState};

        let db = sized();
        let [first, second, done] = ["41", "42", "43"].map(|n| insert_item(&db.conn, "r1", n));
        let parents = [
            ("root", None),
            ("child", Some("root")),
            ("grandchild", Some("child")),
            ("prep", None),
            ("merge", None),
            ("merge-child", Some("merge")),
            ("root2", None),
            ("root2-child", Some("root2")),
            ("old", None),
            ("old-child", Some("old")),
            ("outside", None),
            ("outside-child", Some("outside")),
            ("orphan", Some("gone")),
        ];
        for (run, parent) in parents {
            insert_test_wf_run(&db.conn, run, "ticket-to-pr", "running", None);
            db.conn
                .execute(
                    "UPDATE workflow_runs SET parent_workflow_run_id = ?2 WHERE id = ?1",
                    rusqlite::params![run, parent],
                )
                .unwrap();
        }
        set_run(&db.conn, &first, "root").unwrap();
        set_prepare_run(&db.conn, &first, Some("prep")).unwrap();
        set_merge_run(&db.conn, &first, Some("merge")).unwrap();
        set_run(&db.conn, &second, "root2").unwrap();
        set_run(&db.conn, &done, "old").unwrap();
        set_state(&db.conn, &done, QueueState::Merged, None).unwrap();

        let holder = |run: &str| {
            let holder = serde_json::json!({"kind": "run", "run_id": run, "step": "s"});
            serde_json::json!({ "holder": holder })
        };
        let item = |id: &str| {
            let holder = serde_json::json!({"kind": "queue_item", "item_id": id, "phase": "run"});
            serde_json::json!({ "holder": holder })
        };
        let list = serde_json::json!({
            "pools": [
                {
                    "key": "agent",
                    "holders": [holder("grandchild"), item(second.as_str()), holder("outside-child")],
                    "waiters": [
                        holder("child"),
                        holder("prep"),
                        holder("old-child"),
                        holder("missing"),
                    ],
                },
                {
                    "key": "compute",
                    "holders": [holder("merge-child"), holder("root2-child"), holder("orphan")],
                    "waiters": [{"holder": {"kind": "bogus"}}, {"no": "holder"}, holder("child")],
                },
                {"key": "empty"},
            ]
        });

        let runs = queue_items_of_runs(&db.conn).unwrap();
        let mut seen = HashMap::new();
        let mut want = list.clone();
        for pool in want["pools"].as_array_mut().unwrap() {
            for side in ["holders", "waiters"] {
                let Some(entries) = pool.get_mut(side).and_then(Value::as_array_mut) else {
                    continue;
                };
                for entry in entries {
                    let holder = entry
                        .get("holder")
                        .and_then(|h| serde_json::from_value::<Holder>(h.clone()).ok());
                    let found = holder.and_then(|h| item_of_holder(&db.conn, &runs, &mut seen, &h));
                    if let Some(found) = found {
                        entry["item_id"] = Value::String(found);
                    }
                }
            }
        }

        let mut got = list.clone();
        add_item_ids(&db.conn, &mut got).unwrap();
        assert_eq!(got, want);
        assert_eq!(got["pools"][0]["holders"][0]["item_id"], first.as_str());
        assert_eq!(got["pools"][1]["holders"][1]["item_id"], second.as_str());
        assert!(got["pools"][0]["waiters"][2].get("item_id").is_none());
        let mut with_items = list.clone();
        let items = list_live_items(&db.conn).unwrap();
        let commands = commands_in(&db.conn, &with_items).unwrap();
        add_item_ids_with(&db.conn, &items, &commands, &mut with_items).unwrap();
        assert_eq!(with_items, want);
    }

    /// An item says what its run, or a run below that, waits on outside (#4274), but only while its
    /// run is under way.
    #[test]
    fn an_item_whose_run_holds_an_external_place_says_what_it_waits_on() {
        use crate::queue::{set_merge_run, set_prepare_run, set_run, set_state};
        use crate::queue::{snapshot, QueueState};

        let db = sized();
        for run in ["prep", "merge", "root", "child", "died"] {
            insert_test_wf_run(&db.conn, run, "w", "running", None);
        }
        db.conn
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'child'",
                [],
            )
            .unwrap();
        let [preparing, merging, running, failed, idle] =
            ["41", "42", "43", "44", "45"].map(|n| insert_item(&db.conn, "r1", n));
        set_prepare_run(&db.conn, &preparing, Some("prep")).unwrap();
        set_state(&db.conn, &preparing, QueueState::Preparing, None).unwrap();
        set_merge_run(&db.conn, &merging, Some("merge")).unwrap();
        set_state(&db.conn, &merging, QueueState::Merging, None).unwrap();
        set_run(&db.conn, &running, "root").unwrap();
        set_state(&db.conn, &running, QueueState::Running, None).unwrap();
        set_run(&db.conn, &failed, "died").unwrap();
        set_state(&db.conn, &failed, QueueState::Parked, Some("it broke")).unwrap();
        for (run, step) in [
            ("prep", "wait-for-pr-checks"),
            ("merge", "wait-for-merged-checks"),
            ("child", "my-deploy-wait"),
            ("died", "wait-for-pr-checks"),
        ] {
            give_step_an_external_place(&db.conn, run, step);
        }

        let entries = snapshot(&db.conn, &Config::default()).unwrap();
        let entry = |id: &str| entries.iter().find(|e| e.item.id == id).unwrap();
        for (item, step, detail) in [
            (
                &preparing,
                "wait-for-pr-checks",
                "waiting on GitHub: wait-for-pr-checks",
            ),
            (
                &merging,
                "wait-for-merged-checks",
                "waiting on GitHub: wait-for-merged-checks",
            ),
            (
                &running,
                "my-deploy-wait",
                "waiting on an outside source: my-deploy-wait",
            ),
        ] {
            let e = entry(item);
            assert_eq!(e.waiting_external.as_deref(), Some(step));
            let shown = crate::queue::display::display(e).detail;
            assert_eq!(shown.as_deref(), Some(detail));
        }
        for item in [&failed, &idle] {
            assert_eq!(entry(item).waiting_external, None);
        }
    }

    #[test]
    fn holders_are_named_by_their_ticket_or_workflow() {
        let db = sized();
        insert_item(&db.conn, "r1", "41");
        let ticket = TicketSyncer::new(&db.conn)
            .get_by_source_id("r1", "41")
            .unwrap();
        for (run, workflow) in [("root", "ticket-to-pr"), ("child", "review-pr")] {
            insert_test_wf_run(&db.conn, run, workflow, "running", None);
        }
        for (run, repo) in [("plain", None), ("repos", Some("r1"))] {
            insert_test_wf_run(&db.conn, run, "quality", "running", None);
            db.conn
                .execute(
                    "UPDATE workflow_runs SET repo_id = ?2 WHERE id = ?1",
                    rusqlite::params![run, repo],
                )
                .unwrap();
        }
        db.conn
            .execute(
                "UPDATE workflow_runs SET ticket_id = ?1 WHERE id = 'root'",
                [&ticket.id],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'child'",
                [],
            )
            .unwrap();

        let item = Holder::queue_item(item_id("41"), "merge");
        assert_eq!(db.label(item), "repo-r1#41");
        for run in ["root", "child"] {
            let label = db.label(Holder::run(run, "implement"));
            assert_eq!(label, "repo-r1#41 (ticket-to-pr)", "{run}");
        }
        assert_eq!(db.label(Holder::run("repos", "lint")), "quality in repo-r1");
        assert_eq!(db.label(Holder::run("plain", "lint")), "quality");
        assert_eq!(db.label(Holder::run("gone", "lint")), "run gone");
        let gone = Holder::queue_item("gone", "merge");
        assert_eq!(db.label(gone), "queue_item gone");
    }

    #[test]
    fn a_run_is_told_of_its_pool_only_when_there_is_no_free_place() {
        let db = sized();
        let config = QueueConfig::default();
        let request = AssignRequest {
            workflow: "review-pr".into(),
            pool: "one".into(),
            repo: None,
            runs: None,
            capacity: Some(1),
            for_: None,
        };
        assign(&db.conn, &config, &request, crate::test_helpers::t0()).unwrap();
        let note = |workflow: &str| {
            full_pool_note(&db.conn, &config, workflow, None, crate::test_helpers::t0()).unwrap()
        };
        assert_eq!(note("review-pr"), None, "the place is free");

        insert_test_wf_run(&db.conn, "plain", "quality", "running", None);
        fill_pool(
            &db.conn,
            &PoolKey::new("one"),
            &Holder::run("plain", "lint"),
        );
        assert_eq!(note("iterate-pr"), None, "it has no pool");
        let full = note("review-pr").expect("the pool is full");
        assert!(
            full.contains("The pool one is full (quality since "),
            "{full}"
        );

        set_pool_size(&db.pools, "one", 0, None, crate::test_helpers::t0()).unwrap();
        let held = note("review-pr").expect("the pool is held");
        assert!(
            held.contains("The pool one is held, with no places"),
            "{held}"
        );
    }

    /// `[queue.pools]` gives a pool at least one place, so one that nothing has used has room.
    #[test]
    fn a_pool_of_the_config_that_nothing_has_used_has_room() {
        let db = db(&[]);
        let config = QueueConfig {
            pools: [("small".to_string(), 0)].into(),
            pool_assignments: vec![AssignmentConfig {
                workflow: "review-pr".into(),
                repo: None,
                runs: RunsChoice::Outside,
                pool: "small".into(),
            }],
            ..QueueConfig::default()
        };
        let note = full_pool_note(&db.conn, &config, "review-pr", None, db.now).unwrap();
        assert_eq!(note, None);
    }

    #[test]
    fn a_pool_is_named_by_its_key() {
        let db = sized();
        let typed = " merge:alpha/release/1.2 ";
        let set = set_pool_size(&db.pools, typed, 3, None, db.now).unwrap();
        assert_eq!(set.pools[0].key.as_str(), "merge:alpha/release/1.2");
        assert_eq!(db.view("merge:alpha/release/1.2").size.limit(), Some(3));
        assert_eq!(db.view("merge:*").size.limit(), Some(1));

        let key = "merge:alpha/release/1.2";
        let reset = reset_pool_size(&db.pools, key, db.now).unwrap();
        assert!(reset.had_override);
        let again = reset_pool_size(&db.pools, key, db.now).unwrap();
        assert!(!again.had_override);
    }

    #[test]
    fn a_size_lasts_as_long_as_it_says() {
        let db = sized();
        set_pool_size(&db.pools, "agent", 2, Some("1h"), db.now).unwrap();
        let view = db.view("agent");
        let until = view.size.live().and_then(|live| live.until).unwrap();
        assert_eq!((until - db.now).num_minutes(), 60);
        assert_eq!(
            view.size,
            PoolCapacity::Limited {
                places: 2,
                default: Some(1),
                live: Some(LiveCapacity {
                    places: 2,
                    until: Some(until)
                }),
            }
        );
        let after = db.pools.get("agent", until).unwrap();
        assert_eq!(
            after.size,
            PoolCapacity::Limited {
                places: 1,
                default: Some(1),
                live: None
            }
        );

        for length in ["0m", "soon", "31d", ""] {
            let refused = set_pool_size(&db.pools, "agent", 3, Some(length), db.now);
            let Err(ConductorError::InvalidInput(message)) = refused else {
                panic!("{length:?}: {refused:?}");
            };
            assert!(message.contains("size"), "{message}");
            assert!(!message.contains("pause"), "{message}");
        }
        assert_eq!(db.view("agent").size.limit(), Some(2));
    }

    #[test]
    fn a_refusal_names_the_key_and_the_pools_there_are() {
        let db = sized();
        assert_eq!(
            db.refused("merg:alpha/main"),
            "invalid input: unknown pool \"merg:alpha/main\": it is neither in the config nor in \
             use; the pools are agent, check, merge:*"
        );
        for key in ["", "a*/b"] {
            let message = db.refused(key);
            assert!(message.contains("can't be a pool"), "{message}");
            assert!(message.contains(&format!("{key:?}")), "{message}");
        }
    }

    #[test]
    fn before_the_first_runner_a_refusal_says_to_start_one() {
        let db = db(&[]);
        let message = db.refused("agent");
        assert!(message.contains("`conductor queue run`"), "{message}");
    }

    /// Also before a runner recorded the pool (#4274).
    #[test]
    fn the_external_pool_lists_its_holders_and_has_no_size_to_set() {
        const REFUSED: &str =
            "invalid input: the pool external has no limit, so its size can't be set";
        let db = sized();
        assert_eq!(db.refused("external"), REFUSED);
        assert_eq!(list_pools(&db.pools, db.now).unwrap().pools.len(), 3);

        for run in ["r1", "r2"] {
            give_step_an_external_place(&db.conn, run, "wait-for-pr-checks");
        }
        assert_eq!(db.refused(" external "), REFUSED);

        assert_eq!(db.view("external").size, PoolCapacity::External);
        let view = serde_json::to_value(db.view("external")).unwrap();
        assert_eq!(view["size"]["kind"], "external", "{view}");
        // The deprecated fields keep their values.
        assert_eq!(view["external"], true, "{view}");
        assert_eq!(view["unlimited"], true, "{view}");
        assert!(view["capacity"].is_null(), "{view}");
        assert!(view["override_capacity"].is_null(), "{view}");
        let holders = view["holders"].as_array().unwrap();
        assert_eq!(holders.len(), 2, "{view}");
        assert_eq!(holders[0]["holder"]["step"], "wait-for-pr-checks");
        assert!(live_sizes(&[db.view("external")]).is_empty());
    }

    #[test]
    fn opening_the_pools_records_no_size() {
        let db = db(&[("agent", 4)]);
        assert_eq!(db.view("agent").size.default(), Some(4));
        assert_eq!(list_pools(&db.pools, db.now).unwrap().pools.len(), 1);
        let missing = db._dir.path().join("none.db");
        assert!(open_pools(&missing).is_err());
        assert!(!missing.exists(), "opening made a database");
    }

    #[test]
    fn a_live_size_is_listed_under_the_key_it_was_set_on() {
        let db = sized();
        let lane = PoolKey::new("merge:alpha/main");
        let holder = Holder::queue_item("i1", "merge");
        let lease = Duration::minutes(5);
        let place = db.store.acquire(&lane, &holder, 0, lease, db.now).unwrap();
        assert!(place.is_some());
        set_pool_size(&db.pools, "merge:*", 2, None, db.now).unwrap();
        // The lane has the pattern's size, and isn't one that was set itself.
        assert_eq!(db.view("merge:alpha/main").size.limit(), Some(2));
        let views = list_pools(&db.pools, db.now).unwrap().pools;
        assert_eq!(
            live_sizes(&views),
            [LivePoolSize {
                pool: "merge:*".into(),
                capacity: 2,
                default_capacity: Some(1),
                until: None,
            }]
        );
    }

    // --- the compute pool's size for verify (#4738) ---

    use crate::pipeline::verify_run::script_select::run_jobs;
    use crate::test_helpers::TestDb;

    impl Db {
        fn path(&self) -> std::path::PathBuf {
            self._dir.path().join("conductor.db")
        }
    }

    /// A config that gives the `compute` pool `places`.
    fn compute_config(places: u32) -> Config {
        let mut config = Config::default();
        config.queue.pools = [("compute".to_string(), places)].into();
        config
    }

    /// `RUN_JOBS` on 12 cores.
    fn jobs(places: &ComputePlaces) -> String {
        run_jobs(None, 12, places.size.unwrap())
    }

    #[test]
    fn verify_shares_the_cores_by_the_compute_pools_live_size() {
        let config = compute_config(2);
        // The live size, for how long, how many minutes later verify starts, and its jobs.
        let cases = [
            (None, None, 0, "6"),
            (Some(1), None, 0, "12"),
            (Some(4), None, 0, "3"),
            (Some(0), None, 0, "12"),
            (Some(1), Some("1h"), 59, "12"),
            (Some(1), Some("1h"), 61, "6"),
        ];
        for (live, for_, later, expected) in cases {
            let case = format!("live {live:?} for {for_:?}, {later} minutes later");
            let db = db(&[("compute", 2)]);
            if let Some(live) = live {
                set_pool_size(&db.pools, "compute", live, for_, db.now).unwrap();
            }
            let now = db.now + Duration::minutes(later);
            let places = compute_places_now(&db.path(), &config, now);
            assert_eq!(places.note, None, "{case}");
            assert_eq!(jobs(&places), expected, "{case}");

            // It is the size the pool list shows.
            let shown = pool_overview(&db.conn, &config.queue, now).unwrap().pools;
            let mut shown = shown.pools.iter().filter(|p| p.key.as_str() == "compute");
            let shown = shown.next().expect("the list has the pool");
            assert_eq!(places.size, limit_of(&shown.size), "{case}");
        }
    }

    #[test]
    fn a_run_jobs_that_is_set_wins_over_a_live_compute_size() {
        let db = db(&[("compute", 2)]);
        set_pool_size(&db.pools, "compute", 1, None, db.now).unwrap();
        let places = compute_places_now(&db.path(), &compute_config(2), db.now);
        assert_eq!(places, ComputePlaces::of(1));
        assert_eq!(run_jobs(Some("5"), 12, places.size.unwrap()), "5");
    }

    #[test]
    fn without_a_recorded_compute_size_the_config_decides() {
        let config = compute_config(3);
        let db = sized();
        let places = compute_places_now(&db.path(), &config, db.now);
        assert_eq!(places, ComputePlaces::of(3));

        let missing = db._dir.path().join("none.db");
        let places = compute_places_now(&missing, &config, db.now);
        assert_eq!(places, ComputePlaces::of(3));
        assert!(!missing.exists(), "reading the size made a database");
    }

    #[test]
    fn a_database_that_cant_be_read_gives_the_configs_size_and_a_note() {
        let config = compute_config(3);
        let noted = |path: &Path, why: &str| {
            let places = compute_places_now(path, &config, Utc::now());
            assert_eq!(jobs(&places), "4", "{why}");
            let note = places.note.expect(why);
            assert!(
                note.starts_with("compute pool's live size not read, using the config's: "),
                "{note}"
            );
            assert!(note.contains(why), "{note}");
        };

        let garbage = TestDb::new();
        std::fs::write(garbage.path(), "not a database ".repeat(100)).unwrap();
        noted(garbage.path(), "not a database");

        let newer = [
            (
                "UPDATE _conductor_meta SET value = '99999' WHERE key = 'schema_version'",
                "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
            ),
            (
                "UPDATE runkon_pool_schema_versions SET version = 99999 \
                 WHERE version = (SELECT MAX(version) FROM runkon_pool_schema_versions)",
                "SELECT MAX(version) FROM runkon_pool_schema_versions",
            ),
        ];
        for (make_newer, version) in newer {
            let db = db(&[("compute", 2)]);
            set_pool_size(&db.pools, "compute", 1, None, db.now).unwrap();
            db.conn.execute(make_newer, []).unwrap();
            noted(&db.path(), "schema version (99999) is newer");
            let after: i64 = db.conn.query_row(version, [], |r| r.get(0)).unwrap();
            assert_eq!(after, 99999, "{version}");
        }
    }

    #[test]
    fn the_note_of_an_unread_size_is_one_line_without_the_path() {
        let error = ConductorError::Schema("can't open /home/me/c.db:\n  locked".into());
        assert_eq!(
            unread_size_note(&error, Path::new("/home/me/c.db")),
            "compute pool's live size not read, using the config's: \
             schema error: can't open the database: locked"
        );
    }
}
