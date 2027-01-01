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
//! The reads ask GitHub nothing and write nothing.
//!
//! The changes (#4148) go through the same operations, over runkon's own store. What conductor
//! refuses beyond runkon is in [`may_change`], the item an add makes in [`queue_item`], and its
//! part of a change in [`Changes`]: its own edit of a retry, the retries a park offers, the limits
//! of a pause and its notes about a stop. [`SettledQueue`] serves the changes to the API server,
//! and [`command`] to the CLI and MCP ([`super::change`]). What a person does with a run is in
//! [`super::run_ops`].

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use runkon_ops::{
    IdKind, ItemAction, ItemText, NoAdd, OpError, OpsHost, QueueAction, QueueOps, Refusal,
    RefusalCode,
};
use runkon_pool::SqlitePoolStore;
use runkon_queue::{
    BlockerStatus, ItemId, ItemRef, NewItem, PhaseDef, PhaseState, PoolKey,
    QueueItem as StoredQueueItem, QueueStore as _, RetryOption, RunnerStores, SqliteQueueStore,
    Wait as RunkonWait,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

pub use runkon_ops::ItemFilter;

use super::actor::{record_on_item_id, Caller as ActionCaller, QueueActionKind};
use super::after::{check_action, check_mark, check_target, waiting_after, waitings_after};
use super::check::{self, CheckState};
use super::commands::check_removal;
use super::conflict_wait::{is_ahead, never_ahead_by_state};
use super::hold::check_hold;
use super::item_wait::item_waits;
use super::pool_wait::{
    can_yield_of, held_merge, held_merge_with, merge_at_gate, merge_at_gate_with,
};
use super::pools::{external_steps, PoolView};
use super::readiness::{
    delayed_steps, evaluate_stored, item_facts, items_delayed_steps, items_facts,
    items_running_steps, items_stuck_signs, own_run_usage_limit, own_running_steps, running_step,
    start_held_by_merge, stuck_signs, Evaluated, GateLookup, ItemFacts, ItemRuns, Readiness,
    StatusEntry, WaitingForMerge, WaitingOn,
};
use super::release_wait::{waiting_text, NeedsConductor};
use super::retry::{
    apply_action, check_resumable, finished_run_offered, resume_step, retry_plan, unparked_labels,
    ResumePoint, RetryAction, RetryOutcome,
};
use super::runkon::host::{PoolFacts, PoolLookup};
use super::runkon::item::{
    phases, plan, run_kind, ticket_blockers, unassigned_pool, AfterRelease, CheckRecord,
    ConductorItem, MAX_ATTEMPTS, MERGE_PHASE, TICKET_BLOCKERS,
};
use super::runkon::mapping::{
    in_handoff, is_merge_after, retry_action, runkon_option, set_merge_hold, stored_state,
    RunkonItem,
};
use super::runner::{read_notes, runner_status_with, RunnerNotes, RunnerStatus};
use super::store::{remap, ReadError, Row, Stores};
use super::{
    after, cost, find_repo, get_item, merged_reason, milestone_base_on_origin, pause,
    refuse_umbrellas, resolve_ticket, runner, GhMergeLookup, MergeLookup, QueueItem, QueueState,
    QueueStatus, QueueStatusAfter, QueueStatusItem, DEFAULT_WORKFLOW,
};
use crate::config::Config;
use crate::db;
use crate::error::{ConductorError, Result};
use crate::tickets::{umbrella_parts, TicketSyncer};
use crate::waits::{ResourceWait, Wait};
use crate::workflow::engine_store::ConductorPersistence;
use crate::workflow::step_delay::{RunningStep, StepDelay, StepDelays, StepLimits};
use crate::workflow::stuck_signs::StuckSignSeen;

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

/// The [`OpsHost`] hooks every host of conductor's queue forwards to [`Changes`] and the queue's
/// own rules, in one place: a host with a `conn` and a `changes` field expands it in its impl, so a
/// hook can't be left to the trait's default in one host only.
macro_rules! changes_hooks {
    ($host:ident) => {
        fn change(
            &$host,
            action: &ItemAction,
            before: &OpsItem,
            after: &mut OpsItem,
        ) -> std::result::Result<(), OpError> {
            $host.changes.change(action, before, after)
        }

        fn retry_options(&$host, item: &OpsItem) -> Option<Vec<RetryOption>> {
            $host.changes.retry_options(item)
        }

        fn may_change_queue(&$host, action: &QueueAction) -> std::result::Result<(), Refusal> {
            may_change_queue(action, $host.clock())
        }

        fn queue_changed(&$host, action: &QueueAction) {
            queue_changed(&$host.conn, action);
        }
    };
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
/// the API's document lists [`QueueStatusItem`] itself, and has them from there.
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
            let labels: Vec<String> = open.iter().map(WaitingOn::label).collect();
            BlockerStatus::Open {
                label: labels.join(", "),
            }
        }
    }
}

/// The pool `item` would take its place in for `phase`, as the runner's host answers it
/// ([`super::runkon::host::phase_pool`]), with what that reads kept in `facts`. A failed lookup is
/// logged and gives the pool of an item with no assignment.
pub(super) fn shown_pool(
    conn: &Connection,
    config: &Config,
    facts: &mut PoolFacts,
    item: &OpsItem,
    phase: &PhaseDef,
    now: DateTime<Utc>,
) -> PoolKey {
    let Some(item) = readable(item) else {
        return phase.pool.clone();
    };
    PoolLookup::new(conn, &config.queue, now, facts)
        .phase_pool(&item, phase)
        .or_else(|e| {
            tracing::warn!("queue: pool of item {} for {}: {e}", item.id, phase.name);
            unassigned_pool(conn, &item.payload, run_kind(&phase.name))
        })
        .unwrap_or_else(|_| phase.pool.clone())
}

// ---------------------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------------------

/// The stores a [`QueueOps`] reads and changes, all on `conn`.
pub(super) fn runner_stores(conn: &Arc<Mutex<Connection>>) -> Result<RunnerStores> {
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

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------
// Conductor's part of a change
// ---------------------------------------------------------------------------------------

/// A person's retry that a host made, for the caller to finish ([`super::retry::after_retried`])
/// and to say.
#[derive(Debug, Clone)]
pub(super) struct RetryMade {
    /// The retried item's ticket.
    pub(super) ticket_id: String,
    /// The item's ticket run when it was retried: a retry replaces the turn limits given to its
    /// steps (#4089).
    pub(super) run_id: Option<String>,
    /// The caller wrote the run's turn limits before the retry (#4089), so that the step never
    /// runs with the old ones: finishing the retry leaves them as they are.
    pub(super) turn_limit_kept: bool,
    pub(super) action: RetryAction,
    /// What it did, or `None` for a retry that waits for another item first: nothing of it is
    /// made yet.
    pub(super) outcome: Option<RetryOutcome>,
}

/// Where a host notes the last retry it made. Each try of an operation notes it again, so it is
/// read only once the operation succeeded.
pub(super) type MadeRetry = Arc<Mutex<Option<RetryMade>>>;

/// A change of an item that is recorded as an action (#4004): a retry or a fixing mark that one
/// of runkon's routes made. Noted on each try, as [`MadeRetry`] is, and recorded once the
/// operation succeeded ([`SettledQueue::finish_retry`]). The CLI and MCP record their own.
#[derive(Debug, Clone)]
pub(super) struct ChangeMade {
    kind: QueueActionKind,
    item_id: String,
    detail: Option<String>,
    note: Option<String>,
}

impl ChangeMade {
    /// Record it as the action of `by`. A failure is logged.
    fn record(&self, conn: &Connection, by: impl Into<ActionCaller>, now: DateTime<Utc>) {
        record_on_item_id(
            conn,
            by,
            self.kind,
            &self.item_id,
            self.detail.clone(),
            self.note.as_deref(),
            now,
        );
    }
}

/// What conductor adds to a person's change through runkon's hooks, for both hosts that change
/// the queue: the retries a parked item offers, its own edit of a retry in runkon's write, the
/// limits of a pause and its notes about a stop.
#[derive(Clone)]
pub(super) struct Changes {
    conn: Arc<Mutex<Connection>>,
    /// The retry that runs a merge again has an agent fix the PR from the gate's note first, which
    /// runkon has no option for.
    fix_from_note: bool,
    made: MadeRetry,
    /// The last change that is recorded as an action, if it was one.
    noted: Arc<Mutex<Option<ChangeMade>>>,
    /// Set by a caller that wrote the run's turn limits before the retry ([`RetryMade`]).
    turn_limit_kept: Arc<AtomicBool>,
}

impl Changes {
    pub(super) fn new(conn: Arc<Mutex<Connection>>, fix_from_note: bool) -> Self {
        Changes {
            conn,
            fix_from_note,
            made: MadeRetry::default(),
            noted: Arc::default(),
            turn_limit_kept: Arc::default(),
        }
    }

    /// The caller wrote the run's turn limits before the retry (#4089): finishing the retry must
    /// not replace them.
    pub(super) fn keep_turn_limit(&self) {
        self.turn_limit_kept.store(true, Ordering::SeqCst);
    }

    /// The retry the last change made, if it was one.
    pub(super) fn made(&self) -> Option<RetryMade> {
        lock(&self.made).clone()
    }

    /// The last change that is recorded as an action, if it was one.
    fn noted(&self) -> Option<ChangeMade> {
        lock(&self.noted).clone()
    }

    /// [`OpsHost::retry_options`]: those of conductor's plan, none for an item that waits for a
    /// sign-off. `None`, the stored options, for an item whose data can't be read.
    fn retry_options(&self, item: &OpsItem) -> Option<Vec<RetryOption>> {
        let item = readable(item)?;
        let id = item.id;
        retries_of(&lock(&self.conn), item).unwrap_or_else(|e| {
            tracing::warn!("queue: the retries of item {id}: {e}");
            None
        })
    }

    /// [`OpsHost::change`]: conductor's own edit of a retry, for a change that takes the item out
    /// of its park, and the ticket of a merge hold's other item, which still names it once that
    /// one left the queue.
    fn change(
        &self,
        action: &ItemAction,
        before: &OpsItem,
        after: &mut OpsItem,
    ) -> std::result::Result<(), OpError> {
        let noted = |kind, note: Option<&String>| ChangeMade {
            kind,
            item_id: before.id.to_string(),
            detail: None,
            note: note.cloned(),
        };
        *lock(&self.noted) = match action {
            ItemAction::MarkBeingFixed { note, .. } => {
                Some(noted(QueueActionKind::Fixing, Some(note)))
            }
            ItemAction::ClearBeingFixed => Some(noted(QueueActionKind::FixingClear, None)),
            _ => None,
        };
        let StoredPayload::Item(payload) = &mut after.payload else {
            return Ok(());
        };
        match action {
            ItemAction::SetAfter {
                other,
                then: None,
                phase: Some(_),
                ..
            } => {
                let target = get_item(&lock(&self.conn), &other.to_string());
                set_merge_hold(payload, target.map_err(OpError::failed)?.ticket_id);
                // Any reason a hold ended with is no more.
                payload.hold_ended = None;
            }
            // Any other change that leaves no phase hold (a release, a retry, a retry's wait)
            // leaves no merge hold: the park of a later wait is not worded as one.
            _ if !is_merge_after(after.after.as_ref()) => {
                payload.merge_hold = false;
            }
            _ => {}
        }
        if before.park.is_none() || after.park.is_some() {
            return Ok(());
        }
        // Refused by `may` already.
        let (Some(parked), Some(changed)) = (readable(before), readable(after)) else {
            return Ok(());
        };
        let conn = lock(&self.conn);
        let (item, mut made) = retried(&conn, &parked, &changed, self.fix_from_note, Utc::now())
            .map_err(OpError::failed)?;
        made.turn_limit_kept = self.turn_limit_kept.load(Ordering::SeqCst);
        // A mark that a retry ends is the retry's.
        *lock(&self.noted) = Some(ChangeMade {
            detail: Some(made.action.as_str().to_string()),
            ..noted(QueueActionKind::Retry, None)
        });
        *lock(&self.made) = Some(made);
        let payload = StoredPayload::Item(Box::new(item.payload.clone()));
        *after = item.with_payload(payload);
        Ok(())
    }
}

/// [`OpsHost::may_change_queue`]: a pause has conductor's limits, checked at `now`, the time of
/// the change. runkon doesn't pass that time to the hook, so the host carries it: a pause of
/// exactly 30 days, whose `until` was computed from that `now`, isn't refused when the clock went
/// back since (#4448).
fn may_change_queue(action: &QueueAction, now: DateTime<Utc>) -> std::result::Result<(), Refusal> {
    match action {
        QueueAction::Pause { request } => {
            match pause::over_limit(&request.reason, request.until, now) {
                Some(why) => Err(Refusal::new(RefusalCode::InvalidPause, why)),
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// [`OpsHost::queue_changed`]: conductor keeps that the queue is stopped, and wakes the runner,
/// which would otherwise exit only after the longest wait between polls (#4130). A runner that
/// drops its holds forgets the noted usage hold. A failure is logged: the change stands.
fn queue_changed(conn: &Mutex<Connection>, action: &QueueAction) {
    let conn = lock(conn);
    let noted = match action {
        QueueAction::StopRunner => {
            runner::note_stopped(&conn, Utc::now()).and_then(|()| db::raise_wake(&conn))
        }
        QueueAction::CancelStop => runner::clear_stopped(&conn),
        QueueAction::DropHolds => runner::clear_noted_hold(&conn).map(|_| ()),
        _ => Ok(()),
    };
    if let Err(e) = noted {
        tracing::warn!("queue: noting {action:?}: {e}");
    }
}

/// What a retry of the parked `item` can do, the recommended first, as runkon's options. Empty
/// for one that needs a sign-off. `None` for one whose data can't be read.
fn retries_of(conn: &Connection, item: RunkonItem) -> Result<Option<Vec<RetryOption>>> {
    let view = match Stores::on(conn)?.read(conn, item) {
        Ok(row) => row.view,
        Err(ReadError::Unreadable(_)) => return Ok(None),
        Err(ReadError::Failed(e)) => return Err(e),
    };
    let Some(plan) = retry_plan(conn, &view)? else {
        return Ok(Some(Vec::new()));
    };
    let run = view.workflow_run_id.as_deref();
    let mut options: Vec<_> = plan
        .options
        .iter()
        .map(|o| runkon_option(o.action, o.from_step.as_deref(), run))
        .collect();
    // `fix_from_note` and `merge_again` both run the phase again.
    options.dedup();
    Ok(Some(options))
}

/// The retry that turned the parked item in `parked` into `changed`, which runkon made: what it is
/// to conductor, and the step a resume resumes from.
fn retry_made(
    parked: &PhaseState,
    changed: &RunkonItem,
    fix_from_note: bool,
) -> (RetryAction, Option<String>) {
    let waits_for = changed
        .after
        .as_ref()
        .filter(|after| after.phase.is_none())
        .and_then(|after| after.then.as_ref());
    if let Some(option) = waits_for {
        return retry_action(option, parked);
    }
    match &changed.phase {
        PhaseState::Done { .. } => (RetryAction::CloseAsFixed, None),
        PhaseState::InPhase {
            resume: Some(resume),
            ..
        } => (RetryAction::Resume, resume.step.clone()),
        _ if fix_from_note => (RetryAction::FixFromNote, None),
        _ => retry_action(&RetryOption::RunPhaseAgain, parked),
    }
}

/// `action`, or [`RetryAction::UseFinishedRun`] for runkon's resume without a step of the parked
/// `view` when that is offered (#4524): runkon has no option of its own for it.
fn taken_on(
    conn: &Connection,
    view: &QueueItem,
    action: RetryAction,
    step: Option<&str>,
) -> Result<RetryAction> {
    if action == RetryAction::Resume
        && step.is_none()
        && finished_run_offered(conn, view)?.is_some()
    {
        return Ok(RetryAction::UseFinishedRun);
    }
    Ok(action)
}

/// What to store for `changed`, which is the parked `stored` after runkon's retry: the item as
/// conductor's own retry leaves it, and what the retry does. It writes nothing: the caller
/// finishes the retry once it is stored ([`super::retry::after_retried`]).
fn retried(
    conn: &Connection,
    stored: &RunkonItem,
    changed: &RunkonItem,
    fix_from_note: bool,
    now: DateTime<Utc>,
) -> Result<(RunkonItem, RetryMade)> {
    let row = Stores::on(conn)?.read(conn, stored.clone())?;
    let mut view = row.view;
    let run_id = view.workflow_run_id.clone();
    let (action, mut step) = retry_made(&stored.phase, changed, fix_from_note);
    let action = taken_on(conn, &view, action, step.as_deref())?;
    // A paused run keeps no step: it goes on where it paused (#4561).
    if action == RetryAction::Resume && step.is_none() {
        step = resume_step(conn, &view)?.and_then(ResumePoint::into_step);
    }
    let outcome = match changed.after.as_ref().filter(|after| after.phase.is_none()) {
        Some(waits_for) => {
            let target = get_item(conn, &waits_for.item.to_string())?;
            after::wait_for(&mut view, &target, action, step);
            None
        }
        None => {
            apply_action(&mut view, action, step.as_deref());
            Some(RetryOutcome {
                item: view.clone(),
                action,
                // Read before the write: the items are released right after it.
                unparked: unparked_labels(conn, &view)?,
                resume_from_step: step,
                issue_closed: false,
                after: None,
                after_done: false,
                run_was_live: false,
                max_turns: None,
            })
        }
    };
    view.updated_at = now.to_rfc3339();
    let made = RetryMade {
        ticket_id: view.ticket_id.clone(),
        run_id,
        turn_limit_kept: false,
        action,
        outcome,
    };
    // A retry in the `handoff` phase (#4076) resumes or runs again the hand-off's workflow, where
    // runkon's own retry put it. The view knows no such phase: mapped from it, the retry would
    // start the ticket run instead.
    if in_handoff(stored) && !matches!(changed.phase, PhaseState::Done { .. }) {
        let mut item = changed.clone();
        item.payload.resume_from_step = None;
        item.payload.transient_retries = 0;
        item.payload.transient_retry_at = None;
        return Ok((item, made));
    }
    Ok((remap(conn, &row.item, &view, now)?, made))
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

    /// What the entries had in common, once the list is read.
    fn take_shared(&self) -> Option<Shared> {
        lock(&self.state).shared.take()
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
        self.ask(|state, conn| state.pool(conn, item, phase))
            .unwrap_or_else(|| phase.pool.clone())
    }

    // `may` stays the default, which refuses nothing: these operations only read the queue.
}

/// What the entries of one read have in common.
struct Shared {
    /// The items as stored, in queue order.
    stored: Vec<RunkonItem>,
    /// Each as conductor shows it, its state settled.
    items: Vec<QueueItem>,
    /// What each waits on, and the warnings about its blockers.
    readiness: Vec<Readiness>,
    /// Where each item is in the lists above.
    index: HashMap<ItemId, usize>,
    pools: Vec<PoolView>,
    /// The step of each item that waits on something outside, by item id.
    external: HashMap<String, String>,
    /// The merging items that wait for a person, and hold nothing meanwhile.
    at_gate: HashSet<String>,
    /// The facts of each item as read with the list, by item id ([`status_facts`]). An item read
    /// again on its own has none here.
    facts: HashMap<String, ItemFacts>,
    /// The own runs of the items, as read with the list ([`status_facts`]).
    runs: ItemRuns,
    /// The ids of the items whose facts in [`ListFacts`] and [`Self::runs`] are of the item as
    /// listed: an item read again on its own isn't here.
    listed: HashSet<String>,
    /// What else the entries show, read for all items at once.
    list_facts: ListFacts,
    /// What the pools shown read, for all items at once.
    pool_facts: PoolFacts,
    awake: Option<Duration>,
    /// What the runner last noted: the releases it watches and the conductor that pipeline
    /// bases need (#3819).
    notes: RunnerNotes,
}

/// The [`ItemFacts`] of each of `items` at `now`, by item id, read in a fixed number of queries
/// however many items there are (#4562). A failed lookup is logged: the items it covers are read
/// on their own when shown.
fn status_facts(
    conn: &Connection,
    items: &[QueueItem],
    now: DateTime<Utc>,
) -> (HashMap<String, ItemFacts>, ItemRuns) {
    let items: Vec<&QueueItem> = items.iter().collect();
    items_facts(conn, &items, GateLookup::Lenient, GateLookup::Lenient, now).unwrap_or_else(|e| {
        // Lenient lookups log their errors and don't return them; kept for safety.
        tracing::warn!("queue items lookup failed: {e}");
        Default::default()
    })
}

/// What the entries of a status read show besides their [`ItemFacts`], read for all its items in
/// a fixed number of queries however many there are (#4666), by item id: the delayed and the
/// running steps of their runs, their stuck signs and cost, and what they wait for after another
/// item. An entry takes its own out ([`State::entry`]). A failed lookup is logged and gives none,
/// as it does for one item.
#[derive(Default)]
struct ListFacts {
    delayed: HashMap<String, Vec<StepDelay>>,
    running: HashMap<String, RunningStep>,
    signs: HashMap<String, Vec<StuckSignSeen>>,
    /// `None` when the costs couldn't be read: no item has one then.
    costs: Option<HashMap<String, Option<f64>>>,
    afters: HashMap<String, QueueStatusAfter>,
}

impl ListFacts {
    /// The facts of `items`, whose stored rows are `stored`.
    fn read(
        conn: &Connection,
        items: &[QueueItem],
        stored: &[RunkonItem],
        delays: &mut StepDelays<'_>,
        now: DateTime<Utc>,
        awake: Option<Duration>,
    ) -> Self {
        let items: Vec<&QueueItem> = items.iter().collect();
        let steps = own_running_steps(conn, &items);
        // The states of the items waited for that are listed, as they are stored.
        let states: HashMap<String, QueueState> = stored
            .iter()
            .filter_map(|item| Some((item.id.to_string(), stored_state(item).ok()?)))
            .collect();
        ListFacts {
            delayed: items_delayed_steps(conn, &items, &steps, delays, now, awake),
            running: items_running_steps(&items, &steps),
            signs: items_stuck_signs(conn, &items),
            costs: cost::item_costs(conn, &items)
                .map_err(|e| tracing::warn!("cost lookup failed for the queue's items: {e}"))
                .ok(),
            afters: waitings_after(conn, &items, &states),
        }
    }
}

/// What [`ListFacts`] holds of one item, as an entry shows it.
struct ItemListFacts {
    delayed_step: Option<StepDelay>,
    stuck: Vec<StuckSignSeen>,
    running: Option<RunningStep>,
    after: Option<QueueStatusAfter>,
    cost_usd: Option<f64>,
}

impl ListFacts {
    /// The facts of `item`, taken out of those read with the list.
    fn take(&mut self, id: &str) -> ItemListFacts {
        ItemListFacts {
            delayed_step: self
                .delayed
                .remove(id)
                .unwrap_or_default()
                .into_iter()
                .next(),
            stuck: self.signs.remove(id).unwrap_or_default(),
            running: self.running.remove(id),
            after: self.afters.remove(id),
            cost_usd: self
                .costs
                .as_mut()
                .and_then(|costs| costs.remove(id).flatten()),
        }
    }
}

impl ItemListFacts {
    /// The facts of `item` read on their own, for one that isn't as it was listed.
    fn read_own(
        conn: &Connection,
        item: &QueueItem,
        delays: &mut StepDelays<'_>,
        now: DateTime<Utc>,
        awake: Option<Duration>,
    ) -> Self {
        ItemListFacts {
            delayed_step: delayed_steps(conn, item, delays, now, awake)
                .into_iter()
                .next(),
            stuck: stuck_signs(conn, item),
            running: running_step(conn, item),
            after: waiting_after(conn, item),
            cost_usd: cost::item_cost(conn, item).unwrap_or_else(|e| {
                tracing::warn!("queue item {} cost lookup failed: {e}", item.label());
                None
            }),
        }
    }
}

/// [`merge_at_gate`] of `item`, from its `facts` and `runs` as read with the list (#4666); read
/// on its own when they don't have its gate or its merge run.
fn listed_merge_at_gate(
    conn: &Connection,
    item: &QueueItem,
    facts: &HashMap<String, ItemFacts>,
    runs: &ItemRuns,
) -> Result<bool> {
    let merge_run = item.merge_run_id.as_deref().and_then(|id| runs.row(id));
    match (facts.get(&item.id), merge_run) {
        (Some(facts), Some(row)) => merge_at_gate_with(
            item,
            || Ok(facts.waiting_gate.is_some()),
            |_| Ok(can_yield_of(row.run.definition_snapshot.as_deref())),
        ),
        _ => merge_at_gate(conn, item),
    }
}

impl Shared {
    fn read(
        conn: &Connection,
        config: &Config,
        filter: ItemFilter,
        evaluated: Option<Evaluated>,
        limits: &mut StepLimits,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let stores = Stores::on(conn)?;
        let Evaluated { rows, readiness } = match evaluated {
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
        let (facts, runs) = status_facts(conn, &items, now);
        let at_gate = items
            .iter()
            .filter(|item| {
                listed_merge_at_gate(conn, item, &facts, &runs).unwrap_or_else(|e| {
                    tracing::warn!("{e}");
                    false
                })
            })
            .map(|item| item.id.clone())
            .collect();
        let awake = crate::process_utils::awake_for();
        let mut delays = StepDelays::new(&config.queue, limits);
        let list_facts = ListFacts::read(conn, &items, &stored, &mut delays, now, awake);
        let pool_facts =
            PoolFacts::read(conn, &stored.iter().collect::<Vec<_>>()).unwrap_or_else(|e| {
                tracing::warn!("queue: the pools of the items: {e}");
                PoolFacts::default()
            });
        let listed = items.iter().map(|item| item.id.clone()).collect();
        Ok(Shared {
            index: stored
                .iter()
                .enumerate()
                .map(|(at, item)| (item.id, at))
                .collect(),
            stored,
            items,
            readiness,
            pools,
            external,
            at_gate,
            facts,
            listed,
            runs,
            list_facts,
            pool_facts,
            awake,
            notes: read_notes(conn).unwrap_or_else(|e| {
                tracing::warn!("reading the queue runner's notes: {e}");
                RunnerNotes::default()
            }),
        })
    }

    /// What `item` waits for, if it was added `--after-release` and that release hasn't shipped:
    /// the release, with what the runner last found of it (#3819).
    fn release_wait(&self, item: &QueueItem) -> Option<String> {
        let wait = item
            .after_release
            .as_ref()
            .filter(|w| w.waiting(item.state.is_finished()))?;
        let found = self
            .notes
            .releases
            .iter()
            .find(|r| r.repo == item.repo_slug && r.version == wait.version)
            .map(|r| r.state.as_str());
        Some(waiting_text(&wait.version, found))
    }

    /// What to install before `item` starts, when its base's pipeline needs a newer conductor
    /// than the runner (#3819). Only for an item not started yet.
    fn needs_conductor(&self, item: &QueueItem) -> Option<String> {
        if !matches!(item.state, QueueState::Pending | QueueState::Ready)
            || item.workflow_run_id.is_some()
        {
            return None;
        }
        self.notes
            .needs_conductor
            .iter()
            .find(|n| n.repo_id == item.repo_id && n.base_branch == item.base_branch)
            .map(NeedsConductor::text)
    }

    /// Put `row`, read on its own, in its item's place.
    fn put(&mut self, row: Row, readiness: Readiness) -> usize {
        let id = row.item.id;
        // The facts read with the list are of the item as it was then.
        self.facts.remove(&row.view.id);
        self.listed.remove(&row.view.id);
        match self.index.get(&id) {
            Some(&at) => {
                self.stored[at] = row.item;
                self.items[at] = row.view;
                self.readiness[at] = readiness;
                at
            }
            None => {
                let at = self.stored.len();
                self.stored.push(row.item);
                self.items.push(row.view);
                self.readiness.push(readiness);
                self.index.insert(id, at);
                at
            }
        }
    }

    /// The merge that `item` waits for, if any. `listed` says whether the item is as it was
    /// listed, so that its run read with the list is its own.
    fn merge_ahead(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        listed: bool,
    ) -> Option<WaitingForMerge> {
        let held = || match listed {
            true => held_merge_with(&mut self.runs.known(), &self.items, &self.pools, item)
                .map_err(ConductorError::Workflow),
            false => held_merge(conn, &self.items, &self.pools, item),
        };
        match item.state {
            QueueState::Merging => held()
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
            QueueState::Approved => self.conflict_ahead(item).map(WaitingForMerge::from),
            _ => None,
        }
    }

    /// The item ahead whose PR conflicts with the `approved` `item`'s, which the runner noted
    /// that it waits for before it prepares (#4587). A note that no longer holds, because that
    /// item is no longer ahead, isn't shown. The runner left out the items held by a rule when it
    /// made the note, and makes it again every poll, so a hold shows from the next poll.
    fn conflict_ahead(&self, item: &QueueItem) -> Option<&QueueItem> {
        let wait = self
            .notes
            .conflict_waits
            .iter()
            .find(|w| w.item_id == item.id)?;
        let ahead = self.items.iter().find(|i| i.id == wait.ahead_id)?;
        let held = never_ahead_by_state(ahead, self.at_gate.contains(&ahead.id));
        (is_ahead(ahead, item) && !held).then_some(ahead)
    }
}

/// Whether `read` is still the item `listed`. The notes that a ticket is unblocked and which of its
/// blockers are done (#4399), which [`super::readiness::refresh`] stores before the read, are no
/// change: its rows have that state, and their readiness GitHub's answer.
fn is_same(read: &RunkonItem, listed: &RunkonItem) -> bool {
    let mut read = read.clone();
    read.payload.unblocked = listed.payload.unblocked;
    read.payload.done_blockers = listed.payload.done_blockers.clone();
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
            let read = Shared::read(
                conn,
                self.config,
                self.filter,
                evaluated,
                self.limits,
                self.now,
            )?;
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
        let Evaluated { rows, readiness } = evaluate_stored(conn, self.config, &stores, vec![row])?;
        // One row in, one out.
        let read = rows.into_iter().zip(readiness).next();
        Ok(read.map(|(row, readiness)| shared.put(row, readiness)))
    }

    /// [`shown_pool`] of `item`, with what it reads of all items kept in the [`Shared`] read.
    fn pool(
        &mut self,
        conn: &Connection,
        item: &OpsItem,
        phase: &PhaseDef,
    ) -> Result<Option<PoolKey>> {
        // runkon asks the pool of an item before it asks the item.
        self.position(conn, item)?;
        let Some(shared) = self.shared.as_mut() else {
            return Ok(None);
        };
        let facts = &mut shared.pool_facts;
        Ok(Some(shown_pool(
            conn,
            self.config,
            facts,
            item,
            phase,
            self.now,
        )))
    }

    fn waiting_on(&mut self, conn: &Connection, item: &OpsItem) -> Result<Option<Vec<WaitingOn>>> {
        let at = self.position(conn, item)?;
        let shared = self.shared.as_ref();
        Ok(at
            .zip(shared)
            .map(|(at, shared)| shared.readiness[at].waiting_on.clone()))
    }

    /// `item` with its `waiting_on` and the gate, merge or slot it waits for, what a retry of a
    /// failed one can do and the request a person has to answer. Its one `wait` is worked out
    /// from every entry, once they are all there ([`read_queue`]).
    fn entry(&mut self, conn: &Connection, item: &OpsItem) -> Result<Option<StatusEntry>> {
        let at = self.position(conn, item)?;
        let Some((at, shared)) = at.zip(self.shared.as_mut()) else {
            return Ok(None);
        };
        let now = self.now;
        let mut item = shared.items[at].clone();
        // An item that waits for a release to ship stays `pending`, whatever its blockers (#3819).
        let waiting_for_release = shared.release_wait(&item);
        let shown_pending = waiting_for_release.is_some() && item.state == QueueState::Ready;
        if shown_pending {
            item.state = QueueState::Pending;
        }
        // The facts read with the list are of the item as listed: one shown in another state, or
        // read again on its own, reads its own.
        let is_listed = shared.listed.contains(&item.id) && !shown_pending;
        let listed = shared.facts.remove(&item.id).filter(|_| !shown_pending);
        let ItemFacts {
            waiting_gate,
            waiting_for_slot,
            retry,
            person_request,
            gate_reasons: _,
            run_status,
            script_wait: _,
        } = match listed {
            Some(facts) => facts,
            None => item_facts(conn, &item, GateLookup::Lenient, now).unwrap_or_else(|e| {
                // Lenient lookups log their errors and don't return them; kept for safety.
                tracing::warn!("queue item {} lookup failed: {e}", item.label());
                ItemFacts::default()
            }),
        };
        let ItemListFacts {
            delayed_step,
            stuck,
            running,
            after,
            cost_usd,
        } = match is_listed {
            true => shared.list_facts.take(&item.id),
            false => {
                let mut delays = StepDelays::new(&self.config.queue, self.limits);
                ItemListFacts::read_own(conn, &item, &mut delays, now, shared.awake)
            }
        };
        // A run that died keeps its place until the lease ends: its item's own state counts.
        let under_way = matches!(
            item.state,
            QueueState::Running | QueueState::Preparing | QueueState::Merging
        );
        Ok(Some(StatusEntry {
            waiting_on: shared.readiness[at].waiting_on.clone(),
            blocker_warnings: shared.readiness[at].warnings.clone(),
            waiting_for_merge: shared.merge_ahead(conn, self.config, &item, is_listed),
            waiting_after: after,
            waiting_external: shared.external.get(&item.id).filter(|_| under_way).cloned(),
            waiting_gate,
            waiting_for_slot,
            retry,
            person_request,
            wait: None,
            run_status,
            delayed_step,
            stuck_signs: stuck,
            running_step: running,
            cost_usd,
            waiting_for_release,
            needs_conductor: shared.needs_conductor(&item),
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
    read_queue_at(conn, config, filter, limits, Utc::now())
}

/// [`read_queue`] at `now`.
pub fn read_queue_at(
    conn: &Connection,
    config: &Config,
    filter: ItemFilter,
    limits: &mut StepLimits,
    now: DateTime<Utc>,
) -> Result<QueueRead> {
    read_with(conn, config, filter, limits, None, now)
}

/// Every item, given as `evaluated` already.
pub(super) fn read_evaluated(
    conn: &Connection,
    config: &Config,
    evaluated: Evaluated,
) -> Result<QueueRead> {
    let limits = &mut StepLimits::default();
    read_with(
        conn,
        config,
        ItemFilter::All,
        limits,
        Some(evaluated),
        Utc::now(),
    )
}

fn read_with(
    conn: &Connection,
    config: &Config,
    filter: ItemFilter,
    limits: &mut StepLimits,
    evaluated: Option<Evaluated>,
    now: DateTime<Utc>,
) -> Result<QueueRead> {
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
    // The usage limits of the items' runs, as read with the list (#4666); an item read again on
    // its own reads its own.
    let shared = host.take_shared();
    let run_limits: Vec<_> = entries
        .iter()
        .map(|entry| {
            match shared
                .as_ref()
                .filter(|s| s.listed.contains(&entry.item.id))
            {
                Some(shared) => shared.runs.usage_limit(&entry.item),
                None => own_run_usage_limit(conn, &entry.item),
            }
        })
        .collect();
    let known_runner = runner.as_ref().ok();
    let waits = item_waits(&entries, &runkon_waits, known_runner, &run_limits, now);
    let paused = paused_runs(conn, &runkon_waits);
    for ((entry, wait), runkon) in entries.iter_mut().zip(waits).zip(&runkon_waits) {
        entry.wait = wait;
        // The item's run is paused (#3911): it waits for the resume, not for a person, and a
        // gate it waits at asks nobody until then.
        if let Some(RunkonWait::RunPaused(pause)) = runkon {
            entry.person_request = None;
            let run = paused.get(&pause.run_id);
            entry.wait = Some(Wait::Resource(paused_item_wait(pause, run)));
        }
    }
    Ok(QueueRead { entries, runner })
}

/// The runs that paused the items whose runkon wait is [`RunkonWait::RunPaused`], by run id, in
/// one query however many there are (#4666). A failed read is logged and gives none.
fn paused_runs(
    conn: &Connection,
    waits: &[Option<RunkonWait>],
) -> HashMap<String, crate::workflow::ConductorWorkflowRun> {
    let ids = crate::db::unique_ids(waits.iter().filter_map(|wait| match wait {
        Some(RunkonWait::RunPaused(pause)) => Some(pause.run_id.as_str()),
        _ => None,
    }));
    crate::workflow::get_workflow_runs_unenriched(conn, &ids).unwrap_or_else(|e| {
        tracing::warn!("reading the paused runs {}: {e}", ids.join(", "));
        HashMap::new()
    })
}

/// The wait of an item whose run is paused, from runkon's `pause`, with the step the run goes on
/// with read from `run`, the run that paused (runkon's wait doesn't have it).
fn paused_item_wait(
    pause: &runkon_queue::RunPause,
    run: Option<&crate::workflow::ConductorWorkflowRun>,
) -> ResourceWait {
    let step = run
        .and_then(|run| match crate::queue::paused_wait(run) {
            Some(ResourceWait::Paused { step, .. }) => Some(step),
            _ => None,
        })
        .unwrap_or_else(|| "(unknown)".to_string());
    ResourceWait::Paused {
        by: pause.by.clone(),
        reason: pause.reason.clone(),
        since: pause.since.clone(),
        step,
    }
}

// ---------------------------------------------------------------------------------------
// For the API server
// ---------------------------------------------------------------------------------------

/// What the API server adds to runkon's list of the queue.
#[derive(Debug, Clone, Serialize)]
pub struct QueueSummary {
    pub runner_status: RunnerStatus,
    pub in_flight: bool,
    /// The watch mode in force (#3999).
    pub watch_mode: super::watch::WatchModeStatus,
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
    /// Conductor's part of this request's change, and the retry it made.
    changes: Changes,
    /// Set once that retry is finished ([`SettledQueue::finish_retry`]).
    finished: Arc<OnceLock<()>>,
    /// Who made the change: a person, with the server key they came with (#4536).
    caller: ActionCaller,
    /// Set when [`SettledQueue::finish_retry`] recorded the change as an action.
    recorded: Arc<AtomicBool>,
    /// The time the host reads the queue and checks changes at. `None` reads the clock; only a
    /// test sets it.
    now: Option<DateTime<Utc>>,
}

impl SettledQueue {
    /// The queue in the database file `db`. `filter` has to cover the items that are asked for.
    pub fn open(db: &Path, config: Config, filter: ItemFilter) -> Result<Self> {
        Ok(Self::on(db::open_database(db)?, config, filter))
    }

    fn on(conn: Connection, config: Config, filter: ItemFilter) -> Self {
        let conn = Arc::new(Mutex::new(conn));
        SettledQueue {
            changes: Changes::new(Arc::clone(&conn), false),
            conn,
            config: Arc::new(config),
            filter,
            read: Arc::default(),
            finished: Arc::default(),
            caller: ActionCaller::person(),
            recorded: Arc::default(),
            now: None,
        }
    }

    /// This queue for a change made by `caller`, whose action is recorded with its key (#4536).
    pub fn with_caller(self, caller: ActionCaller) -> Self {
        SettledQueue { caller, ..self }
    }

    /// Whether this request's change was recorded as an action already: a retry or a fixing mark,
    /// once [`SettledQueue::finish_retry`] ran. The API server records any other change itself.
    pub fn recorded(&self) -> bool {
        self.recorded.load(Ordering::SeqCst)
    }

    /// This queue for a retry whose run's turn limits were written before it (#4089): finishing
    /// the retry leaves them as they are.
    pub fn keeping_turn_limit(self) -> Self {
        self.changes.keep_turn_limit();
        self
    }

    /// This queue with the host reading it and checking changes at `now`, for a test.
    #[cfg(test)]
    pub(in crate::queue) fn at(self, now: DateTime<Utc>) -> Self {
        SettledQueue {
            now: Some(now),
            ..self
        }
    }

    /// The time the host reads the queue and checks changes at.
    fn clock(&self) -> DateTime<Utc> {
        clock_or_now(self.now)
    }

    /// runkon's operations on the queue.
    pub fn ops(&self) -> Result<QueueOps<StoredPayload, Self>> {
        let stores = runner_stores(&self.conn)?;
        Ok(QueueOps::new(stores, phases(), self.clone()))
    }

    /// Finish the retry this request made, once runkon stored it: release the items that waited
    /// behind it, and forget a verdict it checks again. A failure is logged: the retry stands, and
    /// the runner releases the items at its next poll. Done once a request, and before the queue is
    /// read for the answer, which shows the item without the forgotten verdict.
    ///
    /// A retry or fixing mark is also recorded here, as the caller's (#4004), with its key
    /// (#4536): runkon's routes are the apps'.
    pub fn finish_retry(&self) {
        let noted = self.changes.noted();
        let made = self.changes.made();
        if noted.is_none() && made.is_none() {
            return;
        }
        self.finished.get_or_init(|| {
            let conn = lock(&self.conn);
            if let Some(noted) = &noted {
                noted.record(&conn, &self.caller, self.clock());
                self.recorded.store(true, Ordering::SeqCst);
            }
            let Some(made) = made else {
                return;
            };
            if let Err(e) = super::retry::after_retried(&conn, &made) {
                tracing::warn!(
                    "queue: finishing the retry of ticket {}: {e}",
                    made.ticket_id
                );
            }
        });
    }

    /// What goes beside runkon's list, or why the queue couldn't be read. A failure also leaves
    /// every item without its detail, so an answer made of them isn't to be sent.
    pub fn summary(&self) -> std::result::Result<QueueSummary, String> {
        let read = self.settled().as_ref().map_err(Clone::clone)?;
        Ok(read.summary.clone())
    }

    /// Whether this request retried an item. False for a retry that waits for another item first.
    pub fn has_retried(&self) -> bool {
        self.made().is_some()
    }

    fn made(&self) -> Option<RetryOutcome> {
        self.changes.made().and_then(|made| made.outcome)
    }

    /// What the retry of this request does and when the ticket starts, in the words of
    /// [`RetryOutcome::message`](super::RetryOutcome::message). `None` when it retried nothing.
    ///
    /// Like the CLI, it checks the runner's process. `runner_live`, runkon's answer, counts only
    /// when the queue couldn't be read.
    pub fn retry_message(&self, runner_live: bool) -> Option<String> {
        let made = self.made()?;
        let running = match self.summary() {
            Ok(summary) => summary.runner_status.running,
            Err(e) => {
                tracing::warn!("queue: reading the runner after a retry: {e}");
                runner_live
            }
        };
        Some(made.message(running))
    }

    fn settled(&self) -> &std::result::Result<SettledRead, String> {
        self.read.get_or_init(|| {
            self.finish_retry();
            let conn = lock(&self.conn);
            settle(&conn, &self.config, self.filter, self.clock()).map_err(|e| e.to_string())
        })
    }

    fn entry(&self, item: &OpsItem) -> Option<&StatusEntry> {
        let read = self.settled().as_ref().ok()?;
        read.entries.get(&item.id.to_string())
    }
}

/// `now` when a caller or test fixed the time, else the clock. The one place the hosts read it.
fn clock_or_now(now: Option<DateTime<Utc>>) -> DateTime<Utc> {
    now.unwrap_or_else(Utc::now)
}

fn settle(
    conn: &Connection,
    config: &Config,
    filter: ItemFilter,
    now: DateTime<Utc>,
) -> Result<SettledRead> {
    let QueueRead { entries, runner } =
        read_queue_at(conn, config, filter, &mut StepLimits::default(), now)?;
    let watch_mode = config.current_watch_mode(conn, now)?;
    let QueueStatus {
        runner: runner_status,
        items: _,
        in_flight,
        watch_mode,
    } = QueueStatus::new(&entries, &runner?).with_watch_mode(watch_mode);
    Ok(SettledRead {
        entries: entries
            .into_iter()
            .map(|entry| (entry.item.id.clone(), entry))
            .collect(),
        summary: QueueSummary {
            runner_status,
            in_flight,
            watch_mode,
        },
    })
}

impl OpsHost<StoredPayload> for SettledQueue {
    type ItemDetail = ItemDetail;
    type AddRequest = AddRequest;

    fn item(&self, item: &OpsItem) -> ItemText<ItemDetail> {
        item_text(&item.id, self.entry(item).cloned())
    }

    fn blocker(&self, item: &OpsItem, blocker: &ItemRef) -> BlockerStatus {
        let waiting_on = self.entry(item).map(|entry| entry.waiting_on.as_slice());
        blocker_status(blocker, waiting_on)
    }

    fn pool(&self, item: &OpsItem, phase: &PhaseDef) -> PoolKey {
        let conn = lock(&self.conn);
        let facts = &mut PoolFacts::default();
        shown_pool(&conn, &self.config, facts, item, phase, self.clock())
    }

    fn new_item(
        &self,
        request: AddRequest,
    ) -> std::result::Result<NewItem<StoredPayload>, Refusal> {
        let conn = lock(&self.conn);
        let add = resolve_add(&conn, &self.config, request, &GhMergeLookup::new())?;
        queue_item(&conn, &add).map_err(|e| Refusal::new(RefusalCode::NotAllowed, in_words(e)))
    }

    fn may(&self, item: &OpsItem, action: &ItemAction) -> std::result::Result<(), Refusal> {
        if matches!(action, ItemAction::Remove) {
            // Read now: the answer shows the item as it was, and it is gone by then.
            let _ = self.settled();
        }
        may_change(
            &lock(&self.conn),
            item,
            action,
            &Caller::Unchecked,
            self.clock(),
        )
    }

    changes_hooks!(self);
}

// ---------------------------------------------------------------------------------------
// Changes
// ---------------------------------------------------------------------------------------

/// Who asks for a change.
enum Caller {
    /// A caller that checked nothing yet: the API server's queue routes, and a person's resume of
    /// a queued run ([`super::run_ops`]).
    Unchecked,
    /// [`super::change`], which checked the item itself and says in its own words what it refuses.
    /// With the `updated_at` of the item it checked, a change of any newer state is refused.
    Command { seen: Option<String> },
}

/// The words of `error` for a person, without the kind of error.
fn in_words(error: ConductorError) -> String {
    match error {
        ConductorError::QueueRetryRefused(refusal) => refusal.message,
        ConductorError::InvalidInput(message) => message,
        error => error.to_string(),
    }
}

/// Refuse `action` on `item` for conductor's own reasons, which runkon doesn't know.
fn may_change(
    conn: &Connection,
    item: &OpsItem,
    action: &ItemAction,
    caller: &Caller,
    now: DateTime<Utc>,
) -> std::result::Result<(), Refusal> {
    let refused =
        |code, why: String| Refusal::new(code, why).about(IdKind::Item, item.id.to_string());
    if let Caller::Command { seen: Some(seen) } = caller {
        if item.updated_at.to_rfc3339() != *seen {
            let why = format!("item {} changed since it was read", item.id);
            return Err(refused(RefusalCode::ChangedMeanwhile, why));
        }
    }
    check_change(conn, item, action, caller, now)
        .map_err(|e| refused(RefusalCode::NotAllowed, in_words(e)))
}

fn check_change(
    conn: &Connection,
    item: &OpsItem,
    action: &ItemAction,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<()> {
    let removes = matches!(action, ItemAction::Remove);
    // Order is no matter of the item's own.
    if matches!(action, ItemAction::Move) {
        return Ok(());
    }
    // A retry or a mark that a command makes was checked there.
    if !removes && matches!(caller, Caller::Command { .. }) {
        return Ok(());
    }
    let row = match readable(item) {
        None => None,
        Some(item) => match Stores::on(conn)?.read(conn, item) {
            Ok(row) => Some(row),
            Err(ReadError::Unreadable(_)) => None,
            Err(ReadError::Failed(e)) => return Err(e),
        },
    };
    let refuse = |why: &str| Err(ConductorError::InvalidInput(why.to_string()));
    let Some(Row { item, view }) = row else {
        if removes {
            return Ok(());
        }
        return refuse("the item's stored data can't be read, so it can only be moved or removed");
    };
    match action {
        ItemAction::Remove => check_removal(conn, &view, now),
        ItemAction::Retry { option } => {
            let (action, step) = retry_action(option, &item.phase);
            check_retry(conn, &view, action, step.as_deref())
        }
        // A merge hold (`queue hold --after`), which a done item may be the target of.
        ItemAction::SetAfter {
            other,
            then: None,
            phase: Some(phase),
            ..
        } if phase.as_str() == MERGE_PHASE => {
            check_hold(conn, &view, &get_item(conn, &other.to_string())?, now)
        }
        // Conductor shows no other hold of one phase.
        ItemAction::SetAfter { phase: Some(_), .. } => refuse(
            "conductor holds one phase of an item only for its merge, with no retry option, as \
             `conductor queue hold` does",
        ),
        ItemAction::SetAfter {
            other,
            then: Some(option),
            ..
        } => {
            let (action, step) = retry_action(option, &item.phase);
            check_action(&view, taken_on(conn, &view, action, step.as_deref())?)?;
            check_retry(conn, &view, action, step.as_deref())?;
            check_target(conn, &view, &get_item(conn, &other.to_string())?, now)
        }
        ItemAction::SetAfter { then: None, .. } => refuse(
            "only a retry of a failed item can wait for another item; hold an item's merge with \
             the merge phase, as `conductor queue hold` does",
        ),
        // A merge hold is released; a retry that waits is made at its time, or retried by hand.
        ItemAction::ReleaseAfter if is_merge_after(item.after.as_ref()) => Ok(()),
        ItemAction::ReleaseAfter => refuse(
            "only a merge hold is released this way; retry a failed item that waits for another \
             with `conductor queue retry`",
        ),
        ItemAction::MarkBeingFixed { note, until, .. } => {
            check_mark(conn, &view, note, *until, now)
        }
        ItemAction::ClearBeingFixed => Ok(()),
        _ => refuse("conductor doesn't know this change"),
    }
}

/// Refuse the retry of `item` with `action`, which its park offers: a close has a route of its own,
/// and a resume needs a run that has `step`.
fn check_retry(
    conn: &Connection,
    item: &QueueItem,
    action: RetryAction,
    step: Option<&str>,
) -> Result<()> {
    match (action, step) {
        (RetryAction::CloseAsFixed, _) => Err(ConductorError::InvalidInput(format!(
            "closing {} as already fixed also closes its issue: use POST \
             /api/queue/{{item_id}}/close-as-fixed",
            item.label()
        ))),
        (RetryAction::Resume, Some(step)) => check_resumable(conn, item, step),
        _ => Ok(()),
    }
}

/// A ticket to add to the queue: what `POST /api/queue` takes for each item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AddRequest {
    /// The slug of the ticket's repo.
    pub repo: String,
    /// The ticket's number, or its ID in conductor.
    pub ticket: String,
    /// The branch the PR targets. Without it, the milestone's release branch when `milestone` is
    /// given, else the repo's default branch.
    #[serde(default)]
    pub base: Option<String>,
    /// The workflow that works on the ticket. Without it, `ticket-to-pr`.
    #[serde(default)]
    pub workflow: Option<String>,
    /// The ticket's milestone (`X.Y.Z`), which chooses the base: its branch `release/X.Y.Z`. The
    /// ticket is refused when origin has no such branch and no `base` is given, and when `base` is
    /// the default branch although it has one.
    #[serde(default)]
    pub milestone: Option<String>,
    /// Queue the ticket even if other tickets name it as their umbrella.
    #[serde(default)]
    pub force: bool,
    /// Target the default branch even if the milestone has a release branch.
    #[serde(default)]
    pub force_base: bool,
    /// Check that the ticket is ready before it starts: `true` when left out. A repo whose
    /// `queue_check` setting is off never checks.
    #[serde(default)]
    pub check: Option<bool>,
}

/// A ticket to add, found and allowed. The API server gets one from an [`AddRequest`]
/// ([`resolve_add`]); [`enqueue`](super::enqueue) resolves its tickets itself, and skips one where
/// the server refuses.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ResolvedAdd {
    pub(super) repo_id: String,
    pub(super) ticket_id: String,
    pub(super) base_branch: String,
    pub(super) workflow: String,
    pub(super) check: bool,
    /// The release the item waits for (`--after-release`, #3819).
    #[serde(default)]
    pub(super) after_release: Option<String>,
}

/// The ticket that `request` names and what to run it with, by the rules of `queue add`: an umbrella
/// is refused, and so is a ticket whose PR already merged, or whose finished item is still queued.
fn resolve_add(
    conn: &Connection,
    config: &Config,
    request: AddRequest,
    lookup: &dyn MergeLookup,
) -> std::result::Result<ResolvedAdd, Refusal> {
    let invalid = |e| Refusal::new(RefusalCode::InvalidRequest, in_words(e));
    let refused = |e| Refusal::new(RefusalCode::NotAllowed, in_words(e));
    let repo = find_repo(conn, config, &request.repo).map_err(invalid)?;
    let ticket =
        resolve_ticket(&TicketSyncer::new(conn), &repo, &request.ticket).map_err(invalid)?;
    let label = format!("{}#{}", repo.slug, ticket.source_id);
    let one = std::slice::from_ref(&ticket);
    if !request.force {
        let umbrellas = umbrella_parts(conn, &repo, one).map_err(refused)?;
        refuse_umbrellas(&repo, one, &umbrellas).map_err(refused)?;
    }
    let base = request.base.as_deref();
    let base = match request.milestone.as_deref() {
        Some(milestone) => {
            milestone_base_on_origin(&repo, milestone, base, request.force_base)
                .map_err(refused)?
                .branch
        }
        None => base.unwrap_or(&repo.default_branch).to_string(),
    };
    // Its key keeps only an unfinished item from being added twice.
    if finished_item(conn, &ticket.id).map_err(refused)? {
        return Err(Refusal::new(
            RefusalCode::NotAllowed,
            format!(
                "{label} has a finished item in the queue; remove it to queue the ticket again"
            ),
        ));
    }
    // A failed lookup is logged and doesn't block the add: the item is only queued, not run.
    if let Ok(Some(reason)) = merged_reason(&repo, &ticket, &base, lookup) {
        let why = format!("{label} isn't queued: {reason}");
        return Err(Refusal::new(RefusalCode::NotAllowed, why));
    }
    Ok(ResolvedAdd {
        check: request.check.unwrap_or(true) && config.queue_check_enabled(&repo.slug),
        repo_id: repo.id,
        ticket_id: ticket.id,
        base_branch: base,
        workflow: request
            .workflow
            .unwrap_or_else(|| DEFAULT_WORKFLOW.to_string()),
        after_release: None,
    })
}

/// Whether the ticket has an item in the queue that is done.
fn finished_item(conn: &Connection, ticket_id: &str) -> Result<bool> {
    let items = Stores::on(conn)?.queue.list()?;
    Ok(items
        .iter()
        .any(|item| item.is_done() && item.payload["ticket_id"].as_str() == Some(ticket_id)))
}

/// The queue item for `add`. The ticket is its key, so it has one unfinished item at most.
fn queue_item(conn: &Connection, add: &ResolvedAdd) -> Result<NewItem<StoredPayload>> {
    let check_state = check::initial_state(conn, &add.ticket_id, add.check)?;
    let mut payload = ConductorItem::new(
        &add.repo_id,
        &add.ticket_id,
        &add.base_branch,
        &add.workflow,
    );
    payload.after_release = add.after_release.as_ref().map(|version| AfterRelease {
        version: version.clone(),
        shipped: false,
        open_at_ship: Vec::new(),
        shipped_at: None,
    });
    // `due` follows from the item's first phase.
    payload.check = check_state
        .filter(|state| *state != CheckState::Due)
        .map(|state| CheckRecord {
            state: Some(state),
            ..CheckRecord::default()
        });
    let payload = StoredPayload::Item(Box::new(payload));
    Ok(NewItem::new(payload, plan(check_state))
        .depending_on(vec![ticket_blockers(&add.ticket_id)])
        .with_max_attempts(MAX_ATTEMPTS)
        .with_unique_key(&add.ticket_id))
}

/// Conductor as the host of the CLI's and MCP's changes, and of a person's actions on runs. They
/// read the queue again to show it, so the items have no detail here.
pub(super) struct CommandHost {
    conn: Arc<Mutex<Connection>>,
    caller: Caller,
    changes: Changes,
    /// The time of the change this host was made for, which its checks use. `None` reads the
    /// clock when a check asks.
    now: Option<DateTime<Utc>>,
}

impl CommandHost {
    /// The host for a caller that checked nothing about the item itself. `changes` notes the retry
    /// it makes.
    pub(super) fn unchecked(conn: Arc<Mutex<Connection>>, changes: Changes) -> Self {
        CommandHost {
            conn,
            caller: Caller::Unchecked,
            changes,
            now: None,
        }
    }

    /// The time the queue's checks of this change use: the change's own time, or the clock.
    /// (runkon-http reads its own clock for a change and doesn't pass it on, and an API client
    /// sends a pause's `until` from its own clock, so a request reads the clock here.)
    fn clock(&self) -> DateTime<Utc> {
        clock_or_now(self.now)
    }
}

impl OpsHost<StoredPayload> for CommandHost {
    type ItemDetail = ();
    type AddRequest = ResolvedAdd;

    fn item(&self, item: &OpsItem) -> ItemText<()> {
        ItemText::new(format!("item {}", item.id), ())
    }

    fn new_item(&self, add: ResolvedAdd) -> std::result::Result<NewItem<StoredPayload>, Refusal> {
        queue_item(&lock(&self.conn), &add)
            .map_err(|e| Refusal::new(RefusalCode::NotAllowed, in_words(e)))
    }

    fn may(&self, item: &OpsItem, action: &ItemAction) -> std::result::Result<(), Refusal> {
        may_change(&lock(&self.conn), item, action, &self.caller, self.clock())
    }

    changes_hooks!(self);
}

/// runkon's operations for a command, on the caller's connection.
pub(super) struct CommandOps<'c> {
    // Dropped before the stores, whose connection it uses.
    ops: QueueOps<StoredPayload, CommandHost>,
    changes: Changes,
    _stores: Stores<'c>,
}

impl CommandOps<'_> {
    /// The retry the last change made, if it was one.
    pub(super) fn made(&self) -> Option<RetryMade> {
        self.changes.made()
    }

    /// The run's turn limits were written before this retry: finishing it leaves them (#4089).
    pub(super) fn keep_turn_limit(&self) {
        self.changes.keep_turn_limit();
    }
}

impl Deref for CommandOps<'_> {
    type Target = QueueOps<StoredPayload, CommandHost>;

    fn deref(&self) -> &Self::Target {
        &self.ops
    }
}

/// The operations for one change on `conn`. A change of the item `seen` is refused as
/// `changed_meanwhile` when it isn't any more as it was read. `retry` is the action of a retry.
pub(super) fn command<'c>(
    conn: &'c Connection,
    seen: Option<&QueueItem>,
    retry: Option<RetryAction>,
) -> Result<CommandOps<'c>> {
    command_with(conn, seen, retry, None)
}

/// [`command`] for a change made at `now`: the host's checks of it (a pause's limit) use that
/// time, not a second reading of the clock (#4448).
pub(super) fn command_at<'c>(
    conn: &'c Connection,
    seen: Option<&QueueItem>,
    retry: Option<RetryAction>,
    now: DateTime<Utc>,
) -> Result<CommandOps<'c>> {
    command_with(conn, seen, retry, Some(now))
}

fn command_with<'c>(
    conn: &'c Connection,
    seen: Option<&QueueItem>,
    retry: Option<RetryAction>,
    now: Option<DateTime<Utc>>,
) -> Result<CommandOps<'c>> {
    let stores = Stores::on(conn)?;
    let shared = stores.shared();
    let changes = Changes::new(Arc::clone(&shared), retry == Some(RetryAction::FixFromNote));
    let host = CommandHost {
        conn: Arc::clone(&shared),
        caller: Caller::Command {
            seen: seen.map(|item| item.updated_at.clone()),
        },
        changes: changes.clone(),
        now,
    };
    Ok(CommandOps {
        ops: QueueOps::new(runner_stores(&shared)?, phases(), host),
        changes,
        _stores: stores,
    })
}

/// The queue's operations over an empty database in memory, to describe the queue's routes with:
/// runkon's OpenAPI description reads from them only which routes there are.
pub fn queue_to_describe() -> Result<QueueOps<StoredPayload, SettledQueue>> {
    let conn = Connection::open_in_memory()?;
    SettledQueue::on(conn, Config::default(), ItemFilter::Open).ops()
}

#[cfg(test)]
mod change_tests;

#[cfg(test)]
mod tests {
    use runkon_ops::SetAfter;

    use super::*;
    use crate::queue::runkon::item::MERGE_PHASE;
    use crate::queue::test_setters::{edit_item, insert_item, park_item, seed_runner, set_state};
    use crate::queue::{snapshot_at, AlreadyFixed, ItemHold, ParkedFrom, SignOff};
    use crate::repo::Repo;
    use crate::test_helpers::queue_fixture::check;
    use crate::test_helpers::{create_test_conn, insert_blocks_edge, t0};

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
        read_queue_at(conn, &Config::default(), filter, limits, t0())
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

        let entries = snapshot_at(&conn, &Config::default(), t0()).unwrap();
        let blockers: Vec<&str> = entries[1]
            .waiting_on
            .iter()
            .map(|w| w.source_id.as_str())
            .collect();
        assert_eq!(blockers, ["1"]);

        let label = entries[0].item.label();
        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open).at(t0());
        let view = queue.ops().unwrap().get(&second, t0()).unwrap();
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

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open).at(t0());
        let list = queue.ops().unwrap().list(ItemFilter::Open, t0()).unwrap();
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
        assert!(snapshot_at(&conn, &Config::default(), t0()).is_err());

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open).at(t0());
        assert!(queue.summary().is_err());
    }

    /// The web shows each item as the reader gives it, its wait included.
    #[test]
    fn a_settled_item_has_the_entry_of_the_read() {
        let (conn, ..) = blocked_queue();
        let entries = snapshot_at(&conn, &Config::default(), t0()).unwrap();
        let expected: Vec<Value> = entries
            .iter()
            .map(|entry| serde_json::to_value(QueueStatusItem::from(entry)).unwrap())
            .collect();
        assert!(expected.iter().all(|item| !item["wait"].is_null()));

        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::Open).at(t0());
        let list = queue.ops().unwrap().list(ItemFilter::Open, t0()).unwrap();
        let shown: Vec<Value> = list
            .items
            .iter()
            .map(|item| serde_json::to_value(&item.detail).unwrap())
            .collect();
        assert_eq!(shown, expected);
    }

    // -----------------------------------------------------------------------------------
    // Changes
    // -----------------------------------------------------------------------------------

    /// The queue's operations as the API server has them, on `conn`.
    fn served(conn: Connection) -> (SettledQueue, QueueOps<StoredPayload, SettledQueue>) {
        let queue = SettledQueue::on(conn, Config::default(), ItemFilter::All).at(t0());
        let ops = queue.ops().unwrap();
        (queue, ops)
    }

    #[track_caller]
    fn refused<T: std::fmt::Debug>(
        result: std::result::Result<T, runkon_ops::OpError>,
        code: RefusalCode,
        why: &str,
    ) {
        let error = result.unwrap_err();
        let refusal = error.refusal().unwrap_or_else(|| panic!("{error}"));
        assert_eq!(refusal.code, code, "{refusal}");
        assert!(refusal.message.contains(why), "{refusal}");
    }

    fn fail(conn: &Connection, id: &str, sign_off: Option<SignOff>) {
        let from = ParkedFrom::Run;
        park_item(conn, id, "boom", from, None, sign_off, None).unwrap();
    }

    #[test]
    fn only_a_retry_that_was_made_has_a_message() {
        let now = t0();
        let conn = create_test_conn();
        let failed = insert_item(&conn, "r1", "1");
        fail(&conn, &failed, None);
        let other = insert_item(&conn, "r1", "2");
        let label = get_item(&conn, &failed).unwrap().label();
        let (queue, ops) = served(conn);
        assert!(!queue.has_retried());

        ops.retry(&other, None, now).unwrap_err();
        assert_eq!(queue.retry_message(false), None);

        ops.retry(&failed, None, now).unwrap();
        assert!(queue.has_retried());
        // The runner's own state counts, and none is running.
        let message = queue.retry_message(true).unwrap();
        let says = format!("Retrying {label}: it starts a new run");
        assert!(message.starts_with(&says), "{message}");
        let runner = "The queue runner isn't running";
        assert!(message.contains(runner), "{message}");
    }

    #[test]
    fn a_retry_that_waits_for_another_item_has_no_message() {
        let conn = create_test_conn();
        let failed = insert_item(&conn, "r1", "1");
        fail(&conn, &failed, None);
        let other = insert_item(&conn, "r1", "2");
        let (queue, ops) = served(conn);
        ops.set_after(&failed, &SetAfter::on(&other), t0()).unwrap();
        assert_eq!(queue.retry_message(true), None);
    }

    #[test]
    fn a_removal_is_refused_while_the_merge_may_start_or_a_resume_is_due() {
        let now = t0();
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        set_state(&conn, &id, QueueState::Approved, None).unwrap();
        let (queue, ops) = served(conn);
        let why = "is approved; cancel its run";
        refused(ops.remove(&[&id], now), RefusalCode::NotAllowed, why);

        edit_item(&lock(&queue.conn), &id, |item| {
            item.hold = Some(ItemHold {
                item_id: "other".into(),
                ticket_id: "other".into(),
            });
        })
        .unwrap();
        let removed = ops.remove(&[&id], now).unwrap();
        assert!(removed.items[0].detail.0.is_some(), "shown as it was");

        // The run ended, but the runner resumes it once the usage limit resets.
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        crate::test_helpers::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
        let resets = "2099-01-01T00:00:00Z";
        crate::workflow::manager::usage_resume::record_usage_limit(&conn, "run1", resets).unwrap();
        edit_item(&conn, &id, |item| {
            item.state = QueueState::Running;
            item.workflow_run_id = Some("run1".into());
        })
        .unwrap();
        let (_queue, ops) = served(conn);
        refused(
            ops.remove(&[&id], now),
            RefusalCode::NotAllowed,
            "is running",
        );
    }

    #[test]
    fn the_web_marks_and_holds_with_conductors_limits() {
        let now = t0();
        let (conn, first, second) = blocked_queue();
        let third = insert_item(&conn, "r1", "3");
        fail(&conn, &first, None);
        let (queue, ops) = served(conn);
        let not_allowed = RefusalCode::NotAllowed;

        let mark = |note: &str, hours: i64| runkon_ops::MarkBeingFixed {
            note: note.into(),
            until: now + chrono::Duration::hours(hours),
        };
        let marked =
            |note: &str, hours: i64| ops.mark_being_fixed(&first, &mark(note, hours), None, now);
        refused(marked(" ", 1), not_allowed, "the note is empty");
        refused(marked(&"x".repeat(201), 1), not_allowed, "200 characters");
        refused(marked("on it", 25), not_allowed, "at most 24 hours");
        let held = ops.mark_being_fixed(&third, &mark("on it", 1), None, now);
        refused(held, RefusalCode::ItemNotParked, "");
        marked("on it", 2).unwrap();
        let item = get_item(&lock(&queue.conn), &first).unwrap();
        assert_eq!(item.being_fixed.unwrap().note, "on it");
        assert!(ops.clear_being_fixed(&first, now).unwrap().cleared);

        // A merge hold, which conductor shows, is set and released.
        let hold = SetAfter::on(&second).at_phase(MERGE_PHASE);
        ops.set_after(&third, &hold, now).unwrap();
        let held = get_item(&lock(&queue.conn), &third).unwrap().hold.unwrap();
        assert_eq!(held.item_id, second);
        let ticket = get_item(&lock(&queue.conn), &second).unwrap().ticket_id;
        assert_eq!(held.ticket_id, ticket);
        ops.release_after(&third, now).unwrap();
        assert_eq!(get_item(&lock(&queue.conn), &third).unwrap().hold, None);

        // A hold on another phase, or on whichever starts next, has no place in conductor's view.
        let run = SetAfter::on(&second).at_phase(crate::queue::runkon::item::RUN_PHASE);
        refused(
            ops.set_after(&third, &run, now),
            not_allowed,
            "only for its merge",
        );
        let why = "conductor queue hold";
        refused(
            ops.set_after(&third, &SetAfter::on(&second), now),
            not_allowed,
            why,
        );
        refused(ops.release_after(&third, now), RefusalCode::NoAfterHold, "");
        ops.move_items(&[&second], runkon_queue::Placement::First, now)
            .unwrap();
    }

    #[test]
    fn a_retry_that_waits_keeps_the_rules_of_the_command() {
        let now = t0();
        let (conn, first, second) = blocked_queue();
        let third = insert_item(&conn, "r1", "3");
        let done = insert_item(&conn, "r1", "4");
        let fifth = insert_item(&conn, "r1", "5");
        fail(&conn, &first, None);
        fail(&conn, &third, Some(SignOff::Needed));
        fail(&conn, &fifth, None);
        set_state(&conn, &done, QueueState::Merged, None).unwrap();
        let (queue, ops) = served(conn);
        let again = || runkon_queue::RetryOption::RunPhaseAgain;
        let not_allowed = RefusalCode::NotAllowed;

        let retry_after = |other: &str| SetAfter::on(other).with_option(again());
        let to = |other: &str| ops.set_after(&first, &retry_after(other), now);
        // `second` is blocked by `first`, which runkon doesn't know.
        refused(to(&second), not_allowed, "can't merge before");
        refused(to(&third), not_allowed, "needs a sign-off");
        refused(to(&done), RefusalCode::InvalidAfter, "");
        // A retry that holds one phase has no place in conductor's view.
        let one_phase = retry_after(&third).at_phase(MERGE_PHASE);
        let why = "conductor queue hold";
        refused(ops.set_after(&first, &one_phase, now), not_allowed, why);
        assert!(get_item(&lock(&queue.conn), &first)
            .unwrap()
            .after
            .is_none());

        edit_item(&lock(&queue.conn), &first, |item| {
            item.check = Some(check(CheckState::Held));
        })
        .unwrap();
        refused(to(&third), not_allowed, "found not ready");
        ops.retry(&first, None, now).unwrap();
        let first = get_item(&lock(&queue.conn), &first).unwrap();
        assert_eq!(first.check_state(), Some(CheckState::Due));

        // After an item that is done already, the retry waits for the runner's next poll.
        let accepting = retry_after(&done).accepting_done();
        ops.set_after(&fifth, &accepting, now).unwrap();
        let fifth = get_item(&lock(&queue.conn), &fifth).unwrap();
        assert_eq!(fifth.state, QueueState::Pending);
        assert_eq!(fifth.after.map(|after| after.item_id), Some(done));
    }

    #[test]
    fn a_retry_waits_for_an_item_and_remembers_its_ticket() {
        let now = t0();
        let (conn, first, _) = blocked_queue();
        let other = insert_item(&conn, "r1", "3");
        fail(&conn, &first, None);
        let (queue, ops) = served(conn);
        ops.set_after(&first, &SetAfter::on(&other), now).unwrap();
        let conn = lock(&queue.conn);
        let after = get_item(&conn, &first).unwrap().after.unwrap();
        assert_eq!(after.item_id, other);
        assert_eq!(after.ticket_id, get_item(&conn, &other).unwrap().ticket_id);
        assert_eq!(after.action, RetryAction::StartOver);
    }

    #[test]
    fn a_resume_needs_a_step_of_the_run_and_a_close_has_its_own_route() {
        let now = t0();
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        let found = AlreadyFixed {
            run_id: "run1".into(),
            base: "main".into(),
            fixed_by: None,
            comment_url: None,
        };
        let from = ParkedFrom::Run;
        park_item(&conn, &id, "fixed", from, None, None, Some(&found)).unwrap();
        let (queue, ops) = served(conn);
        let close = Some(runkon_queue::RetryOption::CloseAsDone);
        let why = "/close-as-fixed";
        refused(ops.retry(&id, close, now), RefusalCode::NotAllowed, why);

        {
            let conn = lock(&queue.conn);
            crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "one", "/tmp/one");
            crate::test_helpers::insert_test_wf_run(&conn, "run1", "wf", "failed", None);
            let at = "2026-01-01T00:00:01Z";
            crate::test_helpers::insert_test_wf_step(
                &conn, "s1", "run1", "verify", "actor", "failed", 0, at, None, None,
            );
            edit_item(&conn, &id, |item| {
                item.already_fixed = None;
                item.workflow_run_id = Some("run1".into());
                item.worktree_id = Some("w1".into());
            })
            .unwrap();
        }
        let resume = |step: &str| {
            Some(runkon_queue::RetryOption::ResumeFrom {
                run_id: "run1".into(),
                step: Some(step.into()),
            })
        };
        let why = "step 'nope' not found";
        refused(
            ops.retry(&id, resume("nope"), now),
            RefusalCode::NotAllowed,
            why,
        );
        ops.retry(&id, resume("verify"), now).unwrap();
        let item = get_item(&lock(&queue.conn), &id).unwrap();
        assert_eq!(item.resume_from_step.as_deref(), Some("verify"));
    }

    #[test]
    fn an_unreadable_item_can_only_be_moved_and_removed() {
        let now = t0();
        let (conn, first, _) = blocked_queue();
        fail(&conn, &first, None);
        conn.execute(
            "UPDATE runkon_queue_items SET payload = '{\"from\": \"elsewhere\"}' WHERE id = ?1",
            [&first],
        )
        .unwrap();
        let (_queue, ops) = served(conn);
        let cleared = ops.clear_being_fixed(&first, now);
        refused(cleared, RefusalCode::NotAllowed, "can't be read");
        ops.move_items(&[&first], runkon_queue::Placement::Last, now)
            .unwrap();
        ops.remove(&[&first], now).unwrap();
    }

    /// Answers that a PR of ticket 9 merged, and no other.
    struct NineMerged;

    impl MergeLookup for NineMerged {
        fn merged_pr_into(&self, _: &Repo, ticket: &str, _: &str) -> Result<Option<i64>> {
            Ok((ticket == "9").then_some(90))
        }

        fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
            Ok(false)
        }

        fn merged_pr_of(
            &self,
            _: &Repo,
            _: Option<i64>,
            _: Option<&str>,
            _: &str,
        ) -> Result<Option<i64>> {
            Ok(None)
        }
    }

    /// A repo `alpha` with tickets 1, 2 and 9, cloned from an origin that has `release/1.0.0`.
    fn repo_with_a_release(dir: &Path) -> Connection {
        use crate::test_helpers::{bare_remote_with_commit, git_fixture};
        let bare = bare_remote_with_commit(dir, "origin");
        git_fixture(dir, &["clone", "-q", &bare, "work"]);
        let work = dir.join("work");
        git_fixture(
            &work,
            &["push", "-q", "origin", "HEAD:refs/heads/release/1.0.0"],
        );
        let conn = create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", &work.to_string_lossy());
        let tickets = ["1", "2", "9"].map(|n| crate::test_helpers::make_ticket(n, n));
        TicketSyncer::new(&conn)
            .upsert_tickets("r1", &tickets)
            .unwrap();
        conn
    }

    fn request(ticket: &str) -> AddRequest {
        AddRequest {
            repo: "alpha".into(),
            ticket: ticket.into(),
            ..AddRequest::default()
        }
    }

    #[test]
    fn a_milestone_chooses_the_base_of_an_added_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let conn = repo_with_a_release(dir.path());
        let base = |milestone: Option<&str>, base: Option<&str>, force_base: bool| {
            let request = AddRequest {
                milestone: milestone.map(str::to_string),
                base: base.map(str::to_string),
                force_base,
                ..request("1")
            };
            resolve_add(&conn, &Config::default(), request, &NineMerged)
                .map(|add| add.base_branch)
                .map_err(|refusal| {
                    assert_eq!(refusal.code, RefusalCode::NotAllowed);
                    refusal.message
                })
        };
        assert_eq!(base(None, None, false).unwrap(), "main");
        assert_eq!(base(Some("1.0.0"), None, false).unwrap(), "release/1.0.0");
        let why = base(Some("2.0.0"), None, false).unwrap_err();
        assert!(why.contains("has no release branch"), "{why}");
        let why = base(Some("1.0.0"), Some("main"), false).unwrap_err();
        assert!(why.contains("release/1.0.0 exists"), "{why}");
        assert_eq!(base(Some("1.0.0"), Some("main"), true).unwrap(), "main");
        assert_eq!(base(Some("2.0.0"), Some("dev"), false).unwrap(), "dev");
    }

    #[test]
    fn an_added_ticket_gets_the_defaults_and_a_merged_or_finished_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let conn = repo_with_a_release(dir.path());
        let config = Config::default();
        let add = |request| resolve_add(&conn, &config, request, &NineMerged);

        let resolved = add(request("1")).unwrap();
        assert!(resolved.check);
        assert_eq!(resolved.workflow, DEFAULT_WORKFLOW);
        let unchecked = AddRequest {
            check: Some(false),
            ..request("1")
        };
        assert!(!add(unchecked).unwrap().check);

        let merged = add(request("9")).unwrap_err();
        assert_eq!(merged.code, RefusalCode::NotAllowed);
        assert!(merged.message.contains("merged PR #90"), "{merged}");

        let done = insert_item(&conn, "r1", "2");
        // An unfinished one is the add's own to report, as already queued.
        add(request("2")).unwrap();
        set_state(&conn, &done, QueueState::Merged, None).unwrap();
        let finished = add(request("2")).unwrap_err();
        assert!(finished.message.contains("remove it"), "{finished}");

        for unknown in [
            request("77"),
            AddRequest {
                repo: "nope".into(),
                ..request("1")
            },
        ] {
            let refusal = add(unknown).unwrap_err();
            assert_eq!(refusal.code, RefusalCode::InvalidRequest);
        }
    }

    #[test]
    fn an_add_request_refuses_a_field_it_does_not_know() {
        let read = |json: &str| serde_json::from_str::<AddRequest>(json);
        assert_eq!(
            read(r#"{"repo": "alpha", "ticket": "1"}"#).unwrap(),
            request("1")
        );
        assert!(read(r#"{"repo": "alpha", "ticket": "1", "ticket_id": "x"}"#).is_err());
        assert!(read(r#"{"ticket": "1"}"#).is_err());
    }

    /// The facts that the status read reads with the list of a queue with `count` unfinished
    /// items, a third each at a person gate, failed and running ([`status_facts`]): the facts,
    /// how many statements reading them ran, and those statements grouped.
    fn counted_status_facts(count: usize) -> (HashMap<String, ItemFacts>, u64, String) {
        let conn = create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/nonexistent/status");
        crate::queue::test_setters::insert_unfinished_items(&conn, "r1", count, t0());
        let stores = Stores::on(&conn).unwrap();
        let items: Vec<QueueItem> = stores
            .open_rows(&conn)
            .unwrap()
            .into_iter()
            .map(|row| row.view)
            .collect();
        assert_eq!(items.len(), count);
        let sink = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (facts, log) = crate::db::with_statement_log(|| {
            crate::db::with_statement_sink(&sink, || status_facts(&conn, &items, t0()).0)
        });
        let statements = sink.load(std::sync::atomic::Ordering::Relaxed);
        (facts, statements, crate::db::statement_report(&log))
    }

    /// `queue status` reads the gate, retry, slot wait and run status of all its items at once
    /// (#4562): as many statements with 50 unfinished items as with 5.
    #[test]
    fn the_status_read_of_item_facts_runs_the_same_statements_for_any_number_of_items() {
        let (few, few_count, few_report) = counted_status_facts(5);
        let (many, many_count, many_report) = counted_status_facts(50);
        // The facts are there: each gated item's gate and each running item's run status.
        let gates = |facts: &HashMap<String, ItemFacts>| {
            facts.values().filter(|f| f.waiting_gate.is_some()).count()
        };
        let running = |facts: &HashMap<String, ItemFacts>| {
            facts
                .values()
                .filter(|f| f.run_status == Some(crate::workflow::WorkflowRunStatus::Running))
                .count()
        };
        let requests = |facts: &HashMap<String, ItemFacts>| {
            facts
                .values()
                .filter(|f| f.person_request.is_some())
                .count()
        };
        assert_eq!((gates(&few), running(&few)), (2, 1), "{few_report}");
        assert_eq!((gates(&many), running(&many)), (17, 16), "{many_report}");
        assert_eq!(requests(&few), 4, "the gated and the failed items");
        assert_eq!(requests(&many), 34, "the gated and the failed items");
        assert_eq!(
            few_count, many_count,
            "with 5 unfinished items:\n{few_report}\nwith 50:\n{many_report}"
        );
    }

    /// The whole read behind `queue status` of a queue with `count` unfinished items, a third each
    /// at a person gate, failed and running with a running step far past its limit, a stuck sign,
    /// a usage limit and a merge hold ([`insert_status_items`]): its entries, how many statements
    /// it ran, and those statements grouped.
    ///
    /// [`insert_status_items`]: crate::queue::test_setters::insert_status_items
    fn counted_status_read(count: usize) -> (Vec<StatusEntry>, u64, String) {
        let conn = create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "alpha", "/nonexistent/status");
        crate::queue::test_setters::insert_status_items(&conn, "r1", count, t0());
        let config = Config::default();
        let sink = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (entries, log) = crate::db::with_statement_log(|| {
            crate::db::with_statement_sink(&sink, || snapshot_at(&conn, &config, t0()).unwrap())
        });
        assert_eq!(entries.len(), count);
        let statements = sink.load(std::sync::atomic::Ordering::Relaxed);
        (entries, statements, crate::db::statement_report(&log))
    }

    /// `queue status` reads what it shows of all its unfinished items at once (#4666): the gates,
    /// the running and the delayed steps, the stuck signs, the costs, what an item waits for after
    /// another, the usage limits and the pools. As many statements with 50 items as with 5.
    #[test]
    fn the_whole_status_read_runs_the_same_statements_for_any_number_of_items() {
        let (few, few_count, few_report) = counted_status_read(5);
        let (many, many_count, many_report) = counted_status_read(50);
        // The facts are there, so the counts aren't equal because nothing was read.
        fn shown(entries: &[StatusEntry]) -> [usize; 6] {
            let count = |f: fn(&StatusEntry) -> bool| entries.iter().filter(|e| f(e)).count();
            [
                count(|e| e.waiting_gate.is_some()),
                count(|e| e.running_step.is_some()),
                count(|e| e.delayed_step.is_some()),
                count(|e| !e.stuck_signs.is_empty()),
                count(|e| e.waiting_after.is_some()),
                count(|e| e.cost_usd.is_some()),
            ]
        }
        // Gated, running (with a step, a delay, a sign and a hold), and both with a cost.
        assert_eq!(shown(&few), [2, 1, 1, 1, 1, 3], "{few_report}");
        assert_eq!(shown(&many), [17, 16, 16, 16, 16, 33], "{many_report}");
        assert_eq!(
            few_count, many_count,
            "with 5 unfinished items:\n{few_report}\nwith 50:\n{many_report}"
        );
    }

    /// Each entry of `queue status` that is read for all items at once (#4666) is what reading
    /// its item on its own gives, for a queue with an item in every state, a stuck sign and a
    /// usage limit: the delayed and the running step, the stuck signs, the cost, what it waits
    /// for after another item and the merge it lets go first.
    #[test]
    fn the_status_read_gives_the_entries_of_the_one_by_one_reading() {
        use crate::test_helpers::queue_fixture::{self, RUNNING};
        fn debug(value: &dyn std::fmt::Debug) -> String {
            format!("{value:?}")
        }
        // A delay without the age of its last change, which is clamped to the machine's time
        // awake when it is read.
        fn delay(delay: &Option<crate::workflow::step_delay::StepDelay>) -> String {
            debug(&delay.as_ref().map(|d| {
                let change = d.last_change.as_ref().map(|c| (c.kind, c.at));
                (d.level, &d.step_id, d.elapsed_ms, d.limit.limit_ms, change)
            }))
        }
        let conn = create_test_conn();
        let fixture = queue_fixture::seed(&conn);
        let running = get_item(&conn, fixture.item(RUNNING)).unwrap();
        let run = running.workflow_run_id.clone().unwrap();
        conn.execute(
            "INSERT INTO agent_stuck_signs (workflow_run_id, step_name, iteration, sign, step_id, \
             agent_run_id, detail, turn, seen_at) \
             VALUES (?1, 'implement', 0, 'no_change', 'step-sign', NULL, 'no change', 30, ?2)",
            rusqlite::params![run, t0().to_rfc3339()],
        )
        .unwrap();
        let resets = (t0() + chrono::Duration::hours(1)).to_rfc3339();
        crate::workflow::manager::usage_resume::record_usage_limit(&conn, &run, &resets).unwrap();

        let config = Config::default();
        let read = read(&conn, ItemFilter::All).unwrap();
        assert!(read.entries.len() >= 20, "{}", read.entries.len());
        let items: Vec<QueueItem> = read.entries.iter().map(|e| e.item.clone()).collect();
        let pools = Stores::on(&conn).unwrap().pool_views(t0()).unwrap();
        let awake = crate::process_utils::awake_for();
        let listed = ItemRuns::read(&conn, &items.iter().collect::<Vec<_>>()).unwrap();
        let (facts, runs) = status_facts(&conn, &items, t0());
        for entry in &read.entries {
            let item = &entry.item;
            let label = item.label();
            let limits = &mut StepLimits::default();
            let delays = &mut StepDelays::new(&config.queue, limits);
            let one = delayed_steps(&conn, item, delays, t0(), awake)
                .into_iter()
                .next();
            assert_eq!(delay(&entry.delayed_step), delay(&one), "{label}");
            assert_eq!(entry.running_step, running_step(&conn, item), "{label}");
            assert_eq!(entry.stuck_signs, stuck_signs(&conn, item), "{label}");
            let cost = cost::item_cost(&conn, item).unwrap();
            assert_eq!(entry.cost_usd, cost, "{label}");
            let after = waiting_after(&conn, item);
            assert_eq!(debug(&entry.waiting_after), debug(&after), "{label}");
            if item.state == QueueState::Merging {
                let held = held_merge(&conn, &items, &pools, item).unwrap();
                let held = held.map(|(step, ahead)| (step, ahead.id.clone()));
                let shown = entry.waiting_for_merge.as_ref();
                let shown = shown.map(|w| (w.answered_step.clone().unwrap(), w.item_id.clone()));
                assert_eq!(shown, held, "{label}");
            }
            // The usage limit of its run, as read with the list and on its own.
            assert_eq!(
                debug(&listed.usage_limit(item)),
                debug(&own_run_usage_limit(&conn, item)),
                "{label}"
            );
            // A merge at a gate, as read with the list and on its own.
            assert_eq!(
                listed_merge_at_gate(&conn, item, &facts, &runs).unwrap(),
                merge_at_gate(&conn, item).unwrap(),
                "{label}"
            );
        }
        // The comparison covers each fact.
        let entries = &read.entries;
        assert!(entries.iter().any(|e| e.delayed_step.is_some()), "a delay");
        assert!(entries.iter().any(|e| e.running_step.is_some()), "a step");
        assert!(entries.iter().any(|e| !e.stuck_signs.is_empty()), "a sign");
        assert!(entries.iter().any(|e| e.cost_usd.is_some()), "a cost");
        assert!(entries.iter().any(|e| e.waiting_after.is_some()), "a wait");
        assert!(
            items
                .iter()
                .any(|i| own_run_usage_limit(&conn, i).is_some()),
            "a usage limit"
        );
    }

    /// The facts of each entry of `queue status`, read for all items at once (#4562), are those
    /// that reading each item on its own gives, for a queue with an item in every state.
    #[test]
    fn the_status_read_gives_the_facts_of_the_one_by_one_reading() {
        use crate::queue::readiness::item_facts_one_by_one;
        fn debug(value: &dyn std::fmt::Debug) -> String {
            format!("{value:?}")
        }
        let conn = create_test_conn();
        crate::test_helpers::queue_fixture::seed(&conn);
        let read = read(&conn, ItemFilter::All).unwrap();
        assert!(read.entries.len() >= 20, "{}", read.entries.len());
        for entry in &read.entries {
            let label = entry.item.label();
            let one = item_facts_one_by_one(&conn, &entry.item, GateLookup::Lenient, t0()).unwrap();
            assert_eq!(
                debug(&entry.waiting_gate),
                debug(&one.waiting_gate),
                "{label}"
            );
            assert_eq!(
                debug(&entry.waiting_for_slot),
                debug(&one.waiting_for_slot),
                "{label}"
            );
            assert_eq!(debug(&entry.retry), debug(&one.retry), "{label}");
            assert_eq!(entry.run_status, one.run_status, "{label}");
            // The read drops the request of an item whose run is paused.
            let paused = matches!(
                entry.wait,
                Some(Wait::Resource(ResourceWait::Paused { .. }))
            );
            if !paused {
                assert_eq!(
                    debug(&entry.person_request),
                    debug(&one.person_request),
                    "{label}"
                );
            }
        }
        // The comparison covers each fact.
        let entries = &read.entries;
        assert!(entries.iter().any(|e| e.waiting_gate.is_some()), "a gate");
        assert!(
            entries.iter().any(|e| e.waiting_for_slot.is_some()),
            "a slot"
        );
        assert!(entries.iter().any(|e| e.retry.is_some()), "a retry");
        assert!(
            entries.iter().any(|e| e.person_request.is_some()),
            "a request"
        );
        assert!(entries.iter().any(|e| e.run_status.is_some()), "a status");
    }
}
