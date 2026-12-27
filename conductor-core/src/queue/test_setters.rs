//! Putting a queue item in any state, for tests. Nothing else moves an item like this: the runner
//! and the commands go through runkon's transitions.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};

use runkon_pool::{Holder, PoolKey, PoolSpec, PoolStore as _, SqlitePoolStore};
use runkon_queue::{
    NewItem, PhaseState, PhaseStep, QueueStore as _, RunnerLease, RunnerRecord, RunnerStore as _,
    StartHold,
};

use super::runkon::item::{
    plan, ticket_blockers, ConductorItem, EXTERNAL_POOL, MAX_ATTEMPTS, MERGE_PHASE, PREPARE_PHASE,
    RUN_PHASE,
};
use super::runkon::mapping::{add_prepare, has_prepare};
use super::runner::{read_notes, runner_info, write_notes};
use super::store::Stores;
use super::{
    clear_park, AlreadyFixed, ParkedFrom, QueueItem, QueueState, SignOff, DEFAULT_WORKFLOW,
};
use crate::error::Result;
use crate::test_helpers::{insert_test_repo, make_ticket, t0};
use crate::tickets::TicketSyncer;
use crate::workflow::{set_waiting_on, WaitingOn};

/// The ID of the item that [`insert_item`] makes for `label`.
pub fn item_id(label: &str) -> String {
    let n = label.bytes().fold(0u128, |n, b| {
        n.wrapping_mul(257).wrapping_add(u128::from(b))
    });
    ulid::Ulid::from(n).to_string()
}

/// Queue a `pending` item for ticket number `label` of the repo `repo_id`, which are made when
/// they don't exist, at the end of the queue. Returns its ID, [`item_id`]`(label)`.
pub fn insert_item(conn: &Connection, repo_id: &str, label: &str) -> String {
    let known: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM repos WHERE id = ?1)",
            [repo_id],
            |r| r.get(0),
        )
        .unwrap();
    if !known {
        insert_test_repo(conn, repo_id, &format!("repo-{repo_id}"), "/nonexistent");
    }
    let syncer = TicketSyncer::new(conn);
    let ticket = syncer.get_by_source_id(repo_id, label).unwrap_or_else(|_| {
        syncer
            .upsert_tickets(repo_id, &[make_ticket(label, label)])
            .unwrap();
        syncer.get_by_source_id(repo_id, label).unwrap()
    });
    let id = item_id(label);
    insert_ticket_item(conn, &id, repo_id, &ticket.id, "main");
    id
}

/// Queue a `pending` item `id` for the existing ticket `ticket_id` of `repo_id` onto `base`, at
/// the end of the queue. Its plan has no `prepare` phase: once approved it merges with
/// `verify-and-merge` in one run, as in a repo without `merge-prepared` (#4217). Putting it in
/// `preparing` or `prepared` ([`edit_item`]), or [`use_prepare_phase`], gives it the phase.
pub fn insert_ticket_item(conn: &Connection, id: &str, repo_id: &str, ticket_id: &str, base: &str) {
    insert_ticket_item_at(conn, id, repo_id, ticket_id, base, t0());
}

/// [`insert_ticket_item`], queued at `now`.
pub fn insert_ticket_item_at(
    conn: &Connection,
    id: &str,
    repo_id: &str,
    ticket_id: &str,
    base: &str,
    now: DateTime<Utc>,
) {
    let payload = ConductorItem::new(repo_id, ticket_id, base, DEFAULT_WORKFLOW);
    let mut phases = plan(None);
    phases.retain(|p| p.as_str() != PREPARE_PHASE);
    let item = NewItem::new(payload, phases)
        .with_id(id.parse().unwrap())
        .depending_on(vec![ticket_blockers(ticket_id)])
        .with_max_attempts(MAX_ATTEMPTS)
        .with_unique_key(ticket_id)
        .encode()
        .unwrap();
    Stores::on(conn).unwrap().queue.enqueue(item, now).unwrap();
}

/// [`insert_ticket_item`], then make the item what `change` says.
pub fn insert_item_in_state(
    conn: &Connection,
    id: &str,
    repo_id: &str,
    ticket_id: &str,
    base: &str,
    change: impl Fn(&mut QueueItem),
) -> Result<()> {
    insert_item_in_state_at(conn, id, repo_id, ticket_id, base, t0(), change)
}

/// [`insert_item_in_state`], queued and changed at `now`.
pub fn insert_item_in_state_at(
    conn: &Connection,
    id: &str,
    repo_id: &str,
    ticket_id: &str,
    base: &str,
    now: DateTime<Utc>,
    change: impl Fn(&mut QueueItem),
) -> Result<()> {
    insert_ticket_item_at(conn, id, repo_id, ticket_id, base, now);
    edit_item_at(conn, id, now, change)
}

/// Change the item `item_id` as it is shown, and store it where its new state is kept.
pub fn edit_item(conn: &Connection, item_id: &str, change: impl Fn(&mut QueueItem)) -> Result<()> {
    edit_item_at(conn, item_id, t0(), change)
}

/// [`edit_item`], as a change made at `now`.
pub fn edit_item_at(
    conn: &Connection,
    item_id: &str,
    now: DateTime<Utc>,
    change: impl Fn(&mut QueueItem),
) -> Result<()> {
    let stores = Stores::on(conn)?;
    let edited = stores.update_view(conn, item_id, now, |item| {
        change(item);
        Ok(item.clone())
    })?;
    // An item put where only the `prepare` phase leads gets that phase in its plan (#4217).
    let prepares = matches!(edited.state, QueueState::Preparing | QueueState::Prepared)
        || edited.prepare_run_id.is_some();
    // The mapping starts the phase of an item with no run again. A test may want it as it is in
    // the moment before its run is recorded.
    let phase = match edited.state {
        QueueState::Running | QueueState::Gated
            if edited.workflow_run_id.is_none() && edited.prepare_run_id.is_none() =>
        {
            Some(RUN_PHASE)
        }
        QueueState::Preparing if edited.prepare_run_id.is_none() => Some(PREPARE_PHASE),
        QueueState::Merging if edited.merge_run_id.is_none() => Some(MERGE_PHASE),
        _ => None,
    };
    if !prepares && phase.is_none() {
        return Ok(());
    }
    let step = match edited.state {
        QueueState::Gated => PhaseStep::Gated { gate: None },
        _ => PhaseStep::Running,
    };
    stores.update(item_id, now, |item| {
        if prepares {
            add_prepare(item);
        }
        if let Some(phase) = phase {
            item.phase = PhaseState::in_phase(phase, step.clone());
        }
        Ok(())
    })
}

/// Give the item `item_id` the `prepare` phase (#4217), as an item queued in a repo with
/// `merge-prepared` has: once approved it prepares with `prepare-merge`, then merges with
/// `merge-prepared`. An `approved` item waits to prepare.
pub fn use_prepare_phase(conn: &Connection, item_id: &str) -> Result<()> {
    use_prepare_phase_at(conn, item_id, t0())
}

/// [`use_prepare_phase`], as a change made at `now`.
pub fn use_prepare_phase_at(conn: &Connection, item_id: &str, now: DateTime<Utc>) -> Result<()> {
    Stores::on(conn)?.update(item_id, now, |item| {
        if has_prepare(item) {
            return Ok(());
        }
        add_prepare(item);
        if let PhaseState::InPhase {
            name,
            step: PhaseStep::Waiting,
            run_id: None,
            ..
        } = &mut item.phase
        {
            if name.as_str() == MERGE_PHASE {
                *name = PREPARE_PHASE.into();
            }
        }
        Ok(())
    })
}

/// Set an item's state (and its parked reason: cleared when `None`). Any state but `parked`
/// also clears the rest of the park.
pub fn set_state(
    conn: &Connection,
    item_id: &str,
    state: QueueState,
    parked_reason: Option<&str>,
) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.state = state;
        if state != QueueState::Parked {
            clear_park(item);
        }
        item.parked_reason = parked_reason.map(str::to_string);
    })
}

/// Park an item: its reason, the lane that parked it, the root a dependency park waits on,
/// whether it waits for a sign-off and what its run found when it found the ticket already fixed.
pub fn park_item(
    conn: &Connection,
    item_id: &str,
    reason: &str,
    from: ParkedFrom,
    parked_on: Option<&str>,
    sign_off: Option<SignOff>,
    already_fixed: Option<&AlreadyFixed>,
) -> Result<()> {
    edit_item(conn, item_id, |item| {
        clear_park(item);
        item.state = QueueState::Parked;
        item.parked_reason = Some(reason.to_string());
        item.parked_from = Some(from);
        item.parked_on = parked_on.map(str::to_string);
        item.sign_off = sign_off;
        item.already_fixed = already_fixed.cloned();
        item.after = None;
    })
}

/// Record (or, with `None`, clear) the step a retry resumes the item's run from.
pub fn set_resume_from_step(conn: &Connection, item_id: &str, step: Option<&str>) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.resume_from_step = step.map(str::to_string);
    })
}

/// Record the worktree an item's run executes in.
pub fn set_worktree(conn: &Connection, item_id: &str, worktree_id: &str) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.worktree_id = Some(worktree_id.to_string());
    })
}

/// Record the workflow run an item started.
pub fn set_run(conn: &Connection, item_id: &str, run_id: &str) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.workflow_run_id = Some(run_id.to_string());
    })
}

/// Record the `verify-and-merge` run an item's merge started (`None` clears it).
pub fn set_merge_run(conn: &Connection, item_id: &str, run_id: Option<&str>) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.merge_run_id = run_id.map(str::to_string);
    })
}

/// Record the `prepare-merge` run an item's preparation started (`None` clears it).
pub fn set_prepare_run(conn: &Connection, item_id: &str, run_id: Option<&str>) -> Result<()> {
    edit_item(conn, item_id, |item| {
        item.prepare_run_id = run_id.map(str::to_string);
    })
}

/// Record that an item waits for a person's sign-off (`None` clears it).
pub fn set_sign_off(conn: &Connection, item_id: &str, sign_off: Option<SignOff>) -> Result<()> {
    edit_item(conn, item_id, |item| item.sign_off = sign_off)
}

/// Record the PR number of an item whose run opened one.
pub fn set_pr_number(conn: &Connection, item_id: &str, pr_number: i64) -> Result<()> {
    edit_item(conn, item_id, |item| item.pr_number = Some(pr_number))
}

/// The process `pid` of conductor `build` is the live queue runner from [`t0`], for `lease`. A
/// live one before it ends.
pub fn seed_runner(conn: &Connection, pid: u32, build: &str, lease: Duration) {
    seed_runner_at(conn, pid, build, lease, t0());
}

/// [`seed_runner`], with its start and only heartbeat at `at`. Its lease may have run out since.
pub fn seed_runner_at(
    conn: &Connection,
    pid: u32,
    build: &str,
    lease: Duration,
    at: DateTime<Utc>,
) {
    stop_seeded_runner_at(conn, at);
    Stores::on(conn)
        .unwrap()
        .queue
        .acquire_runner(&runner_info(pid, build), lease, at)
        .unwrap();
}

/// The lease of `record`, as its runner has it.
fn lease_of(conn: &Connection, record: &RunnerRecord) -> RunnerLease {
    // Only the runner itself has its token, and the store doesn't give it.
    let token = conn
        .query_row("SELECT token FROM runkon_queue_runner", [], |r| r.get(0))
        .unwrap();
    RunnerLease {
        runner_id: record.runner_id.clone(),
        token,
        generation: record.generation,
        lease_until: record.lease_until,
    }
}

/// The live runner holds the start of the item `item_id`'s `phase` for `reason`, besides the
/// starts it holds already.
pub fn seed_start_hold(conn: &Connection, item_id: &str, phase: &str, reason: &str) {
    seed_start_hold_at(conn, item_id, phase, reason, t0());
}

/// [`seed_start_hold`], with the runner's heartbeat at `now`.
pub fn seed_start_hold_at(
    conn: &Connection,
    item_id: &str,
    phase: &str,
    reason: &str,
    now: DateTime<Utc>,
) {
    let stores = Stores::on(conn).unwrap();
    let record = stores.queue.runner().unwrap().expect("no runner is seeded");
    let mut held = record.start_holds.clone();
    held.push(StartHold {
        item: item_id.parse().unwrap(),
        phase: phase.into(),
        reason: reason.to_string(),
    });
    let beat = stores
        .queue
        .heartbeat(
            &lease_of(conn, &record),
            record.lease_until - now,
            &record.holds,
            &held,
            now,
        )
        .unwrap();
    assert!(beat.is_applied(), "the seeded runner has exited");
}

/// The queue runner exits, if one is live.
pub fn stop_seeded_runner(conn: &Connection) {
    stop_seeded_runner_at(conn, t0());
}

/// [`stop_seeded_runner`], with the runner exiting at `now`.
pub fn stop_seeded_runner_at(conn: &Connection, now: DateTime<Utc>) {
    let stores = Stores::on(conn).unwrap();
    let Some(record) = stores.queue.runner().unwrap() else {
        return;
    };
    let lease = lease_of(conn, &record);
    let _stale_when_it_exited_before = stores.queue.release_runner(&lease, now).unwrap();
}

/// The process `pid` of conductor `build` serves the runs started outside the queue, for `lease`
/// from [`t0`].
pub fn seed_outside_server(conn: &Connection, pid: u32, build: &str, lease: Duration) {
    seed_outside_server_at(conn, pid, build, lease, t0());
}

/// [`seed_outside_server`], for `lease` from `now`.
pub fn seed_outside_server_at(
    conn: &Connection,
    pid: u32,
    build: &str,
    lease: Duration,
    now: DateTime<Utc>,
) {
    super::outside::record_server(conn, pid, build, now, lease, now).unwrap();
}

/// The runner holds new runs for the usage limit until `until`, with `message`.
pub fn seed_usage_hold(conn: &Connection, until: DateTime<Utc>, message: &str) {
    let mut notes = read_notes(conn).unwrap();
    notes.hold_until = Some(until.to_rfc3339());
    notes.hold_message = Some(message.to_string());
    write_notes(conn, &notes).unwrap();
}

/// The runner holds new work for disk space (#4449), as `hold` says.
pub fn seed_disk_hold(conn: &Connection, hold: Option<super::DiskHold>) {
    let mut notes = read_notes(conn).unwrap();
    notes.disk_hold = hold;
    write_notes(conn, &notes).unwrap();
}

/// Note `releases` as the ones the runner last found (#3819).
pub fn seed_releases(conn: &Connection, releases: Vec<super::release_wait::QueueRelease>) {
    let mut notes = read_notes(conn).unwrap();
    notes.releases = releases;
    write_notes(conn, &notes).unwrap();
}

/// The runner's last poll failed with `error`.
pub fn seed_runner_error(conn: &Connection, error: &str) {
    let mut notes = read_notes(conn).unwrap();
    notes.last_error = Some(error.to_string());
    write_notes(conn, &notes).unwrap();
}

/// The pools on `conn`, as a runner opens them that has `sizes` in its config. Not to be used
/// after `conn` is closed.
pub(crate) fn pool_store(conn: &Connection, sizes: &[(&str, u32)]) -> SqlitePoolStore {
    // SAFETY: as in `Stores::on`.
    let shared = unsafe { Connection::from_handle(conn.handle()) }.unwrap();
    let specs = sizes.iter().map(|(key, n)| PoolSpec::new(*key, *n));
    SqlitePoolStore::open_checked(Arc::new(Mutex::new(shared)), specs.collect()).unwrap()
}

/// `holder` has a place in `pool`, which has room for one.
pub fn fill_pool(conn: &Connection, pool: &PoolKey, holder: &Holder) {
    fill_pool_at(conn, pool, holder, t0());
}

/// [`fill_pool`], with the place taken at `now` (for four hours).
pub fn fill_pool_at(conn: &Connection, pool: &PoolKey, holder: &Holder, now: DateTime<Utc>) {
    let place = pool_store(conn, &[(pool.as_str(), 1)])
        .acquire(pool, holder, 0, Duration::hours(4), now)
        .unwrap();
    assert!(place.is_some(), "the pool {pool} is full");
}

/// Places in a pool of [`take_place_at`] and [`join_pool_at`]: more than a test takes.
const MANY_PLACES: u32 = 1000;

/// `holder` has a place in `pool`, which has room for many, taken at `now` (for four hours).
pub fn take_place_at(conn: &Connection, pool: &PoolKey, holder: &Holder, now: DateTime<Utc>) {
    let place = pool_store(conn, &[(pool.as_str(), MANY_PLACES)])
        .acquire(pool, holder, 0, Duration::hours(4), now)
        .unwrap();
    assert!(place.is_some(), "the pool {pool} is full");
}

/// `holder` stands in the line of `pool` since `now`.
pub fn join_pool_at(conn: &Connection, pool: &PoolKey, holder: &Holder, now: DateTime<Utc>) {
    let joined = pool_store(conn, &[(pool.as_str(), MANY_PLACES)])
        .join(pool, holder, 0, None, now)
        .unwrap();
    assert!(joined, "{holder:?} didn't join the line of {pool}");
}

/// The step `step` of the run `run_id` has a place in the pool `pool`, which has room for one.
pub fn give_step_a_place(conn: &Connection, pool: &str, run_id: &str, step: &str) {
    give_step_a_place_at(conn, pool, run_id, step, t0());
}

/// [`give_step_a_place`], with the place taken at `now` (for four hours).
pub fn give_step_a_place_at(
    conn: &Connection,
    pool: &str,
    run_id: &str,
    step: &str,
    now: DateTime<Utc>,
) {
    fill_pool_at(conn, &PoolKey::new(pool), &Holder::run(run_id, step), now);
}

/// The step `step` of the run `run_id` has a place in the `external` pool (#4274), which has no
/// limit.
pub fn give_step_an_external_place(conn: &Connection, run_id: &str, step: &str) {
    give_step_an_external_place_at(conn, run_id, step, t0());
}

/// [`give_step_an_external_place`], with the place taken at `now` (for four hours).
pub fn give_step_an_external_place_at(
    conn: &Connection,
    run_id: &str,
    step: &str,
    now: DateTime<Utc>,
) {
    // SAFETY: as in `Stores::on`.
    let shared = unsafe { Connection::from_handle(conn.handle()) }.unwrap();
    let spec = PoolSpec::new(EXTERNAL_POOL, 0).external();
    let store = SqlitePoolStore::open_checked(Arc::new(Mutex::new(shared)), vec![spec]).unwrap();
    let holder = Holder::run(run_id, step);
    let pool = PoolKey::new(EXTERNAL_POOL);
    let place = store.acquire(&pool, &holder, 0, Duration::hours(4), now);
    assert!(place.unwrap().is_some(), "an unlimited pool has a place");
}

/// The run `run_id` is suspended before `step` until `pool` has a free place, and stands in its
/// line.
pub fn suspend_for_place(conn: &Connection, run_id: &str, pool: &PoolKey, step: &str) {
    suspend_for_place_at(conn, run_id, pool, step, t0());
}

/// [`suspend_for_place`], waiting since `now`.
pub fn suspend_for_place_at(
    conn: &Connection,
    run_id: &str,
    pool: &PoolKey,
    step: &str,
    now: DateTime<Utc>,
) {
    let wait = WaitingOn::Resource {
        run_id: run_id.to_string(),
        pool: pool.clone(),
        step: step.to_string(),
        since: now.to_rfc3339(),
    };
    set_waiting_on(conn, run_id, &wait).unwrap();
    conn.execute(
        "UPDATE workflow_runs SET status = 'waiting' WHERE id = ?1",
        [run_id],
    )
    .unwrap();
}

/// The run `parent` shows the wait of its child run `child`, as the engine makes it.
pub fn inherit_wait(conn: &Connection, parent: &str, child: &str) {
    conn.execute(
        "UPDATE workflow_runs SET status = 'waiting', \
         blocked_on = (SELECT blocked_on FROM workflow_runs WHERE id = ?2) WHERE id = ?1",
        [parent, child],
    )
    .unwrap();
}

/// The step `step` of the run `run_id` has a place in the pool named `pool` from `now`, for
/// crates without `runkon-pool`.
pub fn give_step_a_place_in(
    conn: &Connection,
    pool: &str,
    run_id: &str,
    step: &str,
    now: DateTime<Utc>,
) {
    fill_pool_at(conn, &PoolKey::new(pool), &Holder::run(run_id, step), now);
}

/// The queue item `item_id` has a place in the pool named `pool` for its phase `phase` (`run`,
/// `merge`, …) from `now`, for crates without `runkon-pool`.
pub fn give_item_a_place_in(
    conn: &Connection,
    pool: &str,
    item_id: &str,
    phase: &str,
    now: DateTime<Utc>,
) {
    fill_pool_at(
        conn,
        &PoolKey::new(pool),
        &Holder::queue_item(item_id, phase),
        now,
    );
}

/// [`suspend_for_place`] in the line of the pool named `pool`, for crates without
/// `runkon-pool`.
pub fn suspend_for_named_place(conn: &Connection, run_id: &str, pool: &str, step: &str) {
    suspend_for_place(conn, run_id, &PoolKey::new(pool), step);
}

/// The name of the merge pool of `repo_slug`'s base `base`, for crates without `runkon-pool`.
pub fn merge_pool_name(repo_slug: &str, base: &str) -> String {
    super::runkon::item::merge_pool(repo_slug, base).to_string()
}

/// [`suspend_for_place`] in the line of the `agent` pool, for crates without `runkon-pool`.
pub fn suspend_for_slot(conn: &Connection, run_id: &str, step: &str) {
    suspend_for_slot_at(conn, run_id, step, t0());
}

/// [`suspend_for_slot`], waiting since `now`.
pub fn suspend_for_slot_at(conn: &Connection, run_id: &str, step: &str, now: DateTime<Utc>) {
    let pool = PoolKey::new(super::runkon::item::AGENT_POOL);
    suspend_for_place_at(conn, run_id, &pool, step, now);
}

/// `at` as runkon-queue stores a time.
fn stored_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// The item `item_id` was queued at `at`.
pub fn set_queued_at(conn: &Connection, item_id: &str, at: DateTime<Utc>) {
    let changed = conn
        .execute(
            "UPDATE runkon_queue_items SET created_at = ?2 WHERE id = ?1",
            params![item_id, stored_time(at)],
        )
        .unwrap();
    assert_eq!(changed, 1, "no item {item_id}");
}

/// A start of the item `item_id` ended at `ended`: failed for the reason `why`, or expired without
/// one. A later [`edit_item`] of the item clears it.
pub fn insert_attempt(conn: &Connection, item_id: &str, ended: DateTime<Utc>, why: Option<&str>) {
    let end_kind = if why.is_some() { "failed" } else { "expired" };
    conn.execute(
        "INSERT INTO runkon_queue_attempts \
         (item_id, ordinal, claimant_kind, claimant_id, started, ended, end_kind, why) \
         SELECT ?1, COUNT(*), 'agent', 'runner', ?2, ?2, ?3, ?4 \
         FROM runkon_queue_attempts WHERE item_id = ?1",
        params![item_id, stored_time(ended), end_kind, why],
    )
    .unwrap();
}

/// The runner held the `agent` pool for a usage limit from `since` until `ended`.
pub fn insert_hold_log(conn: &Connection, since: DateTime<Utc>, ended: DateTime<Utc>) {
    conn.execute(
        "INSERT INTO runkon_queue_hold_log (id, pool, reason, since, ended_at) \
         VALUES (?1, ?2, 'usage limit', ?3, ?4)",
        params![
            crate::new_id(),
            super::runkon::item::AGENT_POOL,
            stored_time(since),
            stored_time(ended)
        ],
    )
    .unwrap();
}

/// A top-level run `id` of `workflow` that the queue started for the ticket `ticket_id` on the
/// worktree `worktree_id`, from `from` until `to`.
#[allow(clippy::too_many_arguments)]
pub fn insert_queue_run(
    conn: &Connection,
    id: &str,
    worktree_id: &str,
    ticket_id: &str,
    workflow: &str,
    status: &str,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
) {
    crate::test_helpers::insert_test_wf_run(conn, id, workflow, status, None);
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = ?2, ticket_id = ?3, started_by = 'queue', \
         started_at = ?4, ended_at = ?5 WHERE id = ?1",
        params![
            id,
            worktree_id,
            ticket_id,
            from.to_rfc3339(),
            to.map(|to| to.to_rfc3339())
        ],
    )
    .unwrap();
}

/// Queue the ticket number `label` of `repo_id` onto `base` at `queued`, with its own worktree
/// `wt-<label>` on that base. Returns the item's and the ticket's ID.
pub fn insert_item_on_base(
    conn: &Connection,
    repo_id: &str,
    label: &str,
    base: &str,
    queued: DateTime<Utc>,
) -> (String, String) {
    let syncer = TicketSyncer::new(conn);
    syncer
        .upsert_tickets(repo_id, &[make_ticket(label, label)])
        .unwrap();
    let ticket = syncer.get_by_source_id(repo_id, label).unwrap().id;
    let item = item_id(label);
    insert_ticket_item(conn, &item, repo_id, &ticket, base);
    set_queued_at(conn, &item, queued);
    let worktree = format!("wt-{label}");
    let path = format!("/nonexistent/{worktree}");
    crate::test_helpers::insert_test_worktree(conn, &worktree, repo_id, &worktree, &path);
    conn.execute(
        "UPDATE worktrees SET base_branch = ?2 WHERE id = ?1",
        [worktree.as_str(), base],
    )
    .unwrap();
    (item, ticket)
}

/// A ticket `label` of `repo_id` that the queue merged into `base`: queued at `queued`, its ticket
/// run going from 10 to 30 minutes later and its merge run from 40 to 50 minutes later.
pub fn insert_merged_ticket(
    conn: &Connection,
    repo_id: &str,
    label: &str,
    base: &str,
    queued: DateTime<Utc>,
) {
    let (item, ticket) = insert_item_on_base(conn, repo_id, label, base, queued);
    let worktree = format!("wt-{label}");
    let (run, merge) = (format!("run-{label}"), format!("merge-{label}"));
    for (id, workflow, from, to) in [
        (&run, DEFAULT_WORKFLOW, 10, 30),
        (&merge, "verify-and-merge", 40, 50),
    ] {
        let at = |min| queued + Duration::minutes(min);
        let (from, to) = (at(from), Some(at(to)));
        insert_queue_run(
            conn,
            id,
            &worktree,
            &ticket,
            workflow,
            "completed",
            from,
            to,
        );
    }
    edit_item(conn, &item, |item| {
        item.state = QueueState::Merged;
        item.workflow_run_id = Some(run.clone());
        item.merge_run_id = Some(merge.clone());
    })
    .unwrap();
}

/// A step row `id` of the run `run`, named `name`, with `role` and `status`, from `from` until
/// `to` (open when `None`). Its position is the number of rows the run had.
#[allow(clippy::too_many_arguments)]
pub fn insert_timed_step(
    conn: &Connection,
    id: &str,
    run: &str,
    name: &str,
    role: &str,
    status: &str,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
) {
    let position: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_run_steps WHERE workflow_run_id = ?1",
            [run],
            |r| r.get(0),
        )
        .unwrap();
    crate::test_helpers::insert_test_wf_step(
        conn,
        id,
        run,
        name,
        role,
        status,
        position,
        &from.to_rfc3339(),
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET ended_at = ?2 WHERE id = ?1",
        params![id, to.map(|to| to.to_rfc3339())],
    )
    .unwrap();
}

/// The step row `step_id` is a gate of the type `gate_type`.
pub fn set_step_gate_type(conn: &Connection, step_id: &str, gate_type: &str) {
    let changed = conn
        .execute(
            "UPDATE workflow_run_steps SET gate_type = ?2 WHERE id = ?1",
            [step_id, gate_type],
        )
        .unwrap();
    assert_eq!(changed, 1, "no step {step_id}");
}

/// The step row `step_id` ended with `step_error` and `result_text`.
pub fn set_step_error(
    conn: &Connection,
    step_id: &str,
    step_error: Option<&str>,
    result_text: Option<&str>,
) {
    let changed = conn
        .execute(
            "UPDATE workflow_run_steps SET step_error = ?2, result_text = ?3 WHERE id = ?1",
            params![step_id, step_error, result_text],
        )
        .unwrap();
    assert_eq!(changed, 1, "no step {step_id}");
}

/// The step row `step_id` started the run `child`, which is a child run of the step's run.
pub fn set_step_child_run(conn: &Connection, step_id: &str, child: &str) {
    let changed = conn
        .execute(
            "UPDATE workflow_run_steps SET child_run_id = ?2 WHERE id = ?1",
            [step_id, child],
        )
        .unwrap();
    assert_eq!(changed, 1, "no step {step_id}");
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = \
         (SELECT workflow_run_id FROM workflow_run_steps WHERE id = ?1) WHERE id = ?2",
        [step_id, child],
    )
    .unwrap();
}

/// A recorded wait of the run `run` of the kind `kind` (`pool`, `external`, `person_gate`,
/// `stopped`), for the step row `step_id` or for the run itself, from `from` until `to`.
#[allow(clippy::too_many_arguments)]
pub fn insert_run_wait(
    conn: &Connection,
    run: &str,
    step_id: Option<&str>,
    kind: &str,
    detail: &str,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
) {
    conn.execute(
        "INSERT INTO workflow_run_waits (id, run_id, step_id, kind, detail, started_at, ended_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            crate::new_id(),
            run,
            step_id,
            kind,
            detail,
            from.to_rfc3339(),
            to.map(|to| to.to_rfc3339())
        ],
    )
    .unwrap();
}

/// The run `run` targets the repo `repo_id`, and ended `status` at `ended`.
pub fn set_run_end(
    conn: &Connection,
    run: &str,
    repo_id: &str,
    status: &str,
    ended: DateTime<Utc>,
) {
    let changed = conn
        .execute(
            "UPDATE workflow_runs SET repo_id = ?2, status = ?3, ended_at = ?4 WHERE id = ?1",
            params![run, repo_id, status, ended.to_rfc3339()],
        )
        .unwrap();
    assert_eq!(changed, 1, "no run {run}");
}

/// The run `run` is a dry run.
pub fn set_run_dry_run(conn: &Connection, run: &str) {
    let changed = conn
        .execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1", [run])
        .unwrap();
    assert_eq!(changed, 1, "no run {run}");
}
