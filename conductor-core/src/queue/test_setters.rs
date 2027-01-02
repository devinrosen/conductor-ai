//! Putting a queue item in any state, for tests. Nothing else moves an item like this: the runner
//! and the commands go through runkon's transitions.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};

use runkon_pool::{Holder, PoolKey, PoolSpec, PoolStore as _, SqlitePoolStore};
use runkon_queue::{
    Claim, ClaimOutcome, Claimant, NewItem, PhaseState, PhaseStep, QueueStore as _, RunnerLease,
    RunnerRecord, RunnerStore as _, StartHold,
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

/// The runner claims the item `item_id` at `at`, for `lease`, as it does before it starts the
/// item's phase. Returns the claim, for [`renew_claim_at`].
pub fn claim_item_at(
    conn: &Connection,
    item_id: &str,
    lease: Duration,
    at: DateTime<Utc>,
) -> Claim {
    let claimed = Stores::on(conn)
        .unwrap()
        .queue
        .claim(
            &item_id.parse().unwrap(),
            &Claimant::agent("runner"),
            lease,
            at,
        )
        .unwrap();
    match claimed.outcome {
        ClaimOutcome::Granted(claim) => claim,
        other => panic!("the claim of {item_id} was not granted: {other:?}"),
    }
}

/// The runner renews `claim` at `at`, for `lease`, with the store call it makes while the item
/// runs. Returns the renewed claim.
pub fn renew_claim_at(
    conn: &Connection,
    claim: &Claim,
    lease: Duration,
    at: DateTime<Utc>,
) -> Claim {
    Stores::on(conn)
        .unwrap()
        .queue
        .renew_claim(claim, lease, at)
        .unwrap()
        .applied()
        .expect("the claim is live")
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

/// Store `state` as the device-suites state of its repo's base (#4782).
pub fn seed_suites_state(conn: &Connection, state: &super::branch_suites::SuitesState) {
    super::branch_suites::write_state(conn, state).unwrap();
}

/// Store the device-suites state of `repo_id`'s `base` whose last run passed, changed by `change`
/// (#4782).
pub fn seed_passed_base(
    conn: &Connection,
    repo_id: &str,
    base: &str,
    change: impl Fn(&mut super::branch_suites::SuitesState),
) {
    let mut state = super::branch_suites::SuitesState {
        repo_id: repo_id.into(),
        base_branch: base.into(),
        last_good_sha: Some("abc1234".into()),
        last_good_kind: Some("passed".into()),
        last_result: Some("passed".into()),
        ..Default::default()
    };
    change(&mut state);
    seed_suites_state(conn, &state);
}

/// `repo base` of each entry of the `branch_suites` of a status JSON; `None` when the key is left
/// out (#4782).
pub fn suite_bases(json: &serde_json::Value) -> Option<Vec<String>> {
    json.get("branch_suites").map(|rows| {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{} {}",
                    row["repo"].as_str().unwrap(),
                    row["base_branch"].as_str().unwrap()
                )
            })
            .collect()
    })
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

/// Note `release` of the repo `repo_id` as one the runner last found, with the ready key of the
/// issues `members` when it is ready (#4748). It replaces what the notes had of that release.
pub fn seed_ready_release(
    conn: &Connection,
    release: super::release_wait::QueueRelease,
    repo_id: &str,
    members: &[&str],
) {
    let mut notes = read_notes(conn).unwrap();
    let same = |repo: &str, version: &str| repo == release.repo && version == release.version;
    notes.releases.retain(|r| !same(&r.repo, &r.version));
    notes.ready_keys.retain(|k| !same(&k.repo, &k.version));
    if release.ready {
        let members: Vec<String> = members.iter().map(|m| m.to_string()).collect();
        notes.ready_keys.push(super::runner::ReadyKey {
            repo_id: repo_id.to_string(),
            repo: release.repo.clone(),
            version: release.version.clone(),
            key: super::release_wait::ready_key(repo_id, &release.version, &members),
        });
    }
    notes.releases.push(release);
    write_notes(conn, &notes).unwrap();
}

/// The runner's last poll kept the approved item `item_id` from preparing because its PR
/// conflicts with that of the item `ahead_id` (#4587).
pub fn seed_conflict_wait(conn: &Connection, item_id: &str, ahead_id: &str) {
    let mut notes = read_notes(conn).unwrap();
    notes.conflict_waits = vec![super::runner::ConflictWait {
        item_id: item_id.to_string(),
        ahead_id: ahead_id.to_string(),
    }];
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

/// Record `sizes` as the config's, as a runner that starts does: `queue pool set` refuses a pool
/// that nobody recorded.
pub fn record_pool_sizes(conn: &Connection, sizes: &[(&str, u32)]) {
    drop(pool_store(conn, sizes));
}

/// `holder` has a place in `pool`, which has room for one.
pub fn fill_pool(conn: &Connection, pool: &PoolKey, holder: &Holder) {
    fill_pool_at(conn, pool, holder, t0());
}

/// [`fill_pool`], with the place taken at `now` (for four hours).
pub fn fill_pool_at(conn: &Connection, pool: &PoolKey, holder: &Holder, now: DateTime<Utc>) {
    take_place_in(conn, pool, 1, holder, now);
}

/// Places in a pool of [`take_place_at`] and [`join_pool_at`]: more than a test takes.
const MANY_PLACES: u32 = 1000;

/// `holder` has a place in `pool`, which has room for many, taken at `now` (for four hours).
pub fn take_place_at(conn: &Connection, pool: &PoolKey, holder: &Holder, now: DateTime<Utc>) {
    take_place_in(conn, pool, MANY_PLACES, holder, now);
}

/// `holder` has a place in `pool`, which has room for `capacity`, taken at `now` (for four hours).
fn take_place_in(
    conn: &Connection,
    pool: &PoolKey,
    capacity: u32,
    holder: &Holder,
    now: DateTime<Utc>,
) {
    let place = pool_store(conn, &[(pool.as_str(), capacity)])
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

/// A `review-pr` run started outside the queue in the worktree `worktree_id`, whose live engine
/// waits for a place in `pool` in its own process, its lease until `until`. `queue serve-outside`
/// goes on serving while it waits, and never resumes it: the engine takes its place itself.
pub fn seed_outside_run_waiting_in_process(
    conn: &Connection,
    worktree_id: &str,
    pool: &str,
    until: DateTime<Utc>,
) -> String {
    let run = crate::test_helpers::seed_workflow_run_on_worktree(
        conn,
        worktree_id,
        "review-pr",
        crate::workflow::WorkflowRunStatus::Running,
        None,
        None,
    );
    let pool = PoolKey::new(pool);
    crate::workflow::set_run_place(conn, &run, super::assignments::Runs::Outside, Some(&pool))
        .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET owner_token = 'engine', lease_until = ?2 WHERE id = ?1",
        params![run, until.to_rfc3339()],
    )
    .unwrap();
    join_pool_at(
        conn,
        &pool,
        &Holder::run(run.as_str(), "review"),
        Utc::now(),
    );
    run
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

/// `count` unfinished items of `repo_id` on `main`, queued before `now`, by turns: `gated` at a
/// waiting person gate of its run, `parked` as failed after its run failed, and `running` with a
/// running step. Labels `unfinished-0` and up; returns the items' IDs.
pub fn insert_unfinished_items(
    conn: &Connection,
    repo_id: &str,
    count: usize,
    now: DateTime<Utc>,
) -> Vec<String> {
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    (0..count)
        .map(|i| {
            let label = format!("unfinished-{i}");
            let queued = now - Duration::minutes(i as i64 + 1);
            let (item, _) = insert_item_on_base(conn, repo_id, &label, "main", queued);
            let run = format!("run-{label}");
            let step = format!("step-{label}");
            let started = (now - Duration::seconds(i as i64 + 1)).to_rfc3339();
            match i % 3 {
                0 => {
                    insert_test_wf_run(conn, &run, DEFAULT_WORKFLOW, "waiting", None);
                    insert_test_wf_step(
                        conn, &step, &run, "review", "gate", "waiting", 2, &started, None, None,
                    );
                    conn.execute(
                        "UPDATE workflow_run_steps SET gate_type = 'human_approval' WHERE id = ?1",
                        [step.as_str()],
                    )
                    .unwrap();
                    edit_item(conn, &item, |item| {
                        item.state = QueueState::Gated;
                        item.workflow_run_id = Some(run.clone());
                    })
                    .unwrap();
                }
                1 => {
                    insert_test_wf_run(conn, &run, DEFAULT_WORKFLOW, "failed", Some("tests"));
                    edit_item(conn, &item, |item| {
                        item.workflow_run_id = Some(run.clone());
                    })
                    .unwrap();
                    park_item(
                        conn,
                        &item,
                        "tests failed",
                        ParkedFrom::Run,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                }
                _ => {
                    insert_test_wf_run(conn, &run, DEFAULT_WORKFLOW, "running", None);
                    insert_test_wf_step(
                        conn,
                        &step,
                        &run,
                        "implement",
                        "actor",
                        "running",
                        1,
                        &started,
                        None,
                        None,
                    );
                    edit_item(conn, &item, |item| {
                        item.state = QueueState::Running;
                        item.workflow_run_id = Some(run.clone());
                    })
                    .unwrap();
                }
            }
            item
        })
        .collect()
}

/// [`insert_unfinished_items`], with what else `queue status` shows of each item (#4666): each
/// `running` item's step started two hours before `now`, far past the default limit, has a stuck
/// sign and a usage limit on its run, and its merge held after the first item, which is `gated`.
pub fn insert_status_items(
    conn: &Connection,
    repo_id: &str,
    count: usize,
    now: DateTime<Utc>,
) -> Vec<String> {
    let ids = insert_unfinished_items(conn, repo_id, count, now);
    let first = super::get_item(conn, &ids[0]).unwrap();
    let started = (now - Duration::hours(2)).to_rfc3339();
    for (i, id) in ids.iter().enumerate().filter(|(i, _)| i % 3 == 2) {
        let label = format!("unfinished-{i}");
        let run = format!("run-{label}");
        conn.execute(
            "UPDATE workflow_run_steps SET started_at = ?1 WHERE id = ?2",
            params![started, format!("step-{label}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_stuck_signs (workflow_run_id, step_name, iteration, sign, step_id, \
             agent_run_id, detail, turn, seen_at) \
             VALUES (?1, 'implement', 0, 'no_change', ?2, NULL, 'no change in 30 turns', 30, ?3)",
            params![run, format!("step-{label}"), started],
        )
        .unwrap();
        let resets = (now + Duration::hours(1)).to_rfc3339();
        crate::workflow::manager::usage_resume::record_usage_limit(conn, &run, &resets).unwrap();
        edit_item(conn, id, |item| {
            item.hold = Some(super::ItemHold {
                item_id: first.id.clone(),
                ticket_id: first.ticket_id.clone(),
            });
        })
        .unwrap();
    }
    ids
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

/// A child run of `root`'s tree, as `status`, started at `now`. Returns its id.
pub fn add_child_run(conn: &Connection, root: &str, status: &str, now: DateTime<Utc>) -> String {
    let child = crate::new_id();
    conn.execute(
        "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, \
         trigger, started_at, parent_workflow_run_id) \
         SELECT ?1, 'verify', parent_run_id, ?2, 0, 'manual', ?3, id \
         FROM workflow_runs WHERE id = ?4",
        params![child, status, now.to_rfc3339(), root],
    )
    .unwrap();
    child
}

/// The engine `engine` holds the run `run` under a lease that runs out at `until`.
pub fn set_run_lease(conn: &Connection, run: &str, engine: &str, until: DateTime<Utc>) {
    conn.execute(
        "UPDATE workflow_runs SET owner_token = ?2, lease_until = ?3 WHERE id = ?1",
        params![run, engine, until.to_rfc3339()],
    )
    .unwrap();
}

/// The run `run` waits on a child: not ended, and held by no engine.
pub fn set_run_waiting(conn: &Connection, run: &str) {
    conn.execute(
        "UPDATE workflow_runs SET status = 'waiting', ended_at = NULL, owner_token = NULL, \
         lease_until = NULL WHERE id = ?1",
        [run],
    )
    .unwrap();
}

/// The run `run` is a dry run.
pub fn set_run_dry_run(conn: &Connection, run: &str) {
    let changed = conn
        .execute("UPDATE workflow_runs SET dry_run = 1 WHERE id = ?1", [run])
        .unwrap();
    assert_eq!(changed, 1, "no run {run}");
}

/// Record an agent run of `usd` in the workflow run `run`, under an agent parent of its own.
pub fn spend_in_run(conn: &Connection, run: &str, usd: f64) {
    let parent = format!("{run}-agent");
    conn.execute(
        "INSERT OR IGNORE INTO agent_runs (id, worktree_id, prompt, status, started_at) \
         VALUES (?1, NULL, 'p', 'completed', '2026-01-01T00:00:00Z')",
        [&parent],
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_runs SET parent_run_id = ?1 WHERE id = ?2",
        [&parent, run],
    )
    .unwrap();
    crate::test_helpers::insert_test_costed_agent_run(conn, &crate::new_id(), &parent, usd);
}

/// Give the ended run `id` its stored run-tree cost `usd`, current for its end.
pub fn store_run_figure(conn: &Connection, id: &str, usd: f64) {
    conn.execute(
        "UPDATE workflow_runs SET figures_ended_at = ended_at, tree_cost_usd = ?2 WHERE id = ?1",
        params![id, usd],
    )
    .unwrap();
}

/// A run `child` with `status` under the run `parent`.
fn insert_child_run(conn: &Connection, child: &str, parent: &str, status: &str) {
    crate::test_helpers::insert_test_wf_run(conn, child, "iterate-pr", status, None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?1 WHERE id = ?2",
        [parent, child],
    )
    .unwrap();
}

/// A gate step `id` of the run `run_id`, answered by `by` at `answered`; `rejected` fails it.
pub fn insert_answered_gate(
    conn: &Connection,
    id: &str,
    run_id: &str,
    by: &str,
    answered: DateTime<Utc>,
    rejected: bool,
) {
    let answered = answered.to_rfc3339();
    let status = if rejected { "failed" } else { "completed" };
    crate::test_helpers::insert_test_wf_step(
        conn, id, run_id, id, "gate", status, 5, &answered, None, None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET gate_type = 'human_approval', gate_approved_by = ?2, \
         gate_approved_at = ?3, gate_feedback = ?4, ended_at = ?3 WHERE id = ?1",
        params![id, by, answered, format!("feedback on {id}")],
    )
    .unwrap();
}

/// A ticket `label` of `repo_id` that the queue merged at `merged`, as a queue with figures has
/// it: its ticket run (with a child run and an agent's cost), its `prepare-merge` run and its merge
/// run all ended, each with a current stored figure, and a failed start before.
pub fn insert_costed_merge(conn: &Connection, repo_id: &str, label: &str, merged: DateTime<Utc>) {
    let queued = merged - Duration::minutes(60);
    let (item, ticket) = insert_item_on_base(conn, repo_id, label, "main", queued);
    let worktree = format!("wt-{label}");
    let run = format!("run-{label}");
    let prepare = format!("prep-{label}");
    let merge = format!("merge-{label}");
    for (id, workflow, from, to) in [
        (&run, DEFAULT_WORKFLOW, 50, 30),
        (&prepare, "prepare-merge", 30, 20),
        (&merge, "verify-and-merge", 20, 0),
    ] {
        let ago = |min| merged - Duration::minutes(min);
        insert_queue_run(
            conn,
            id,
            &worktree,
            &ticket,
            workflow,
            "completed",
            ago(from),
            Some(ago(to)),
        );
    }
    let child = format!("child-{label}");
    insert_child_run(conn, &child, &run, "completed");
    spend_in_run(conn, &child, 0.25);
    spend_in_run(conn, &run, 1.0);
    store_run_figure(conn, &run, 1.25);
    store_run_figure(conn, &prepare, 0.5);
    store_run_figure(conn, &merge, 0.125);
    edit_item_at(conn, &item, merged, |item| {
        item.state = QueueState::Merged;
        item.pr_number = Some(7);
        item.workflow_run_id = Some(run.clone());
        item.prepare_run_id = Some(prepare.clone());
        item.merge_run_id = Some(merge.clone());
    })
    .unwrap();
    insert_attempt(conn, &item, queued, Some("no worktree"));
}

/// Merged items of `repo_id` in every shape `queue recap` reads, for the 12 hours before `now`,
/// and gate answers from before who answered was recorded, which is from an hour before `now`:
///
/// - `rc-1`: all three runs with current figures, a child run and a grandchild with an old answer;
/// - `rc-2`: no merge run, so its last change is when it merged;
/// - `rc-3`: a merge run that didn't complete; `rc-4`: one that is gone;
/// - `rc-5`: a ticket run whose figure isn't current, live-summed, with an old answer in its child;
/// - `rc-6`: runs of no cost; `rc-7`: merged before the window;
/// - `rc-8` and `rc-9`: merged at the same time, so the item IDs order them.
///
/// Also old answers in a run of no item, before the window and since the recording began.
pub fn insert_recap_history(conn: &Connection, repo_id: &str, now: DateTime<Utc>) {
    let ago = |min: i64| now - Duration::minutes(min);
    conn.execute(
        "UPDATE _conductor_meta SET value = ?1 WHERE key = 'queue_actions_since'",
        [stored_time(ago(60))],
    )
    .unwrap();
    let set = |id: &str| Some(id.to_string());

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-1",
        &[
            ("run-rc-1", "completed", 600, 500),
            ("prep-rc-1", "completed", 500, 490),
            ("merge-rc-1", "completed", 490, 480),
        ],
        470,
        &|item| {
            item.pr_number = Some(101);
            item.workflow_run_id = set("run-rc-1");
            item.prepare_run_id = set("prep-rc-1");
            item.merge_run_id = set("merge-rc-1");
        },
    );
    insert_child_run(conn, "child-rc-1", "run-rc-1", "completed");
    insert_child_run(conn, "grand-rc-1", "child-rc-1", "completed");
    spend_in_run(conn, "child-rc-1", 0.75);
    store_run_figure(conn, "run-rc-1", 3.25);
    store_run_figure(conn, "prep-rc-1", 0.5);
    store_run_figure(conn, "merge-rc-1", 0.0001);
    insert_answered_gate(conn, "old-rc-1", "grand-rc-1", "devin", ago(550), false);

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-2",
        &[("run-rc-2", "completed", 400, 320)],
        300,
        &|item| item.workflow_run_id = set("run-rc-2"),
    );
    store_run_figure(conn, "run-rc-2", 2.0);

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-3",
        &[
            ("run-rc-3", "completed", 400, 300),
            ("merge-rc-3", "failed", 300, 280),
        ],
        250,
        &|item| {
            item.workflow_run_id = set("run-rc-3");
            item.merge_run_id = set("merge-rc-3");
        },
    );
    store_run_figure(conn, "run-rc-3", 1.5);
    store_run_figure(conn, "merge-rc-3", 0.33333);

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-4",
        &[("run-rc-4", "completed", 300, 220)],
        200,
        &|item| {
            item.workflow_run_id = set("run-rc-4");
            item.merge_run_id = set("merge-rc-4-gone");
        },
    );
    store_run_figure(conn, "run-rc-4", 0.7);

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-5",
        &[
            ("run-rc-5", "completed", 300, 200),
            ("merge-rc-5", "completed", 200, 180),
        ],
        170,
        &|item| {
            item.workflow_run_id = set("run-rc-5");
            item.merge_run_id = set("merge-rc-5");
        },
    );
    insert_child_run(conn, "child-rc-5", "run-rc-5", "completed");
    spend_in_run(conn, "run-rc-5", 1.1);
    spend_in_run(conn, "child-rc-5", 0.2);
    spend_in_run(conn, "merge-rc-5", 0.3);
    store_run_figure(conn, "merge-rc-5", 0.3);
    // A figure stored for another end: not current, so the live sum counts.
    conn.execute(
        "UPDATE workflow_runs SET figures_ended_at = '2026-01-01T00:00:00Z', \
         tree_cost_usd = 99.0 WHERE id = 'run-rc-5'",
        [],
    )
    .unwrap();
    insert_answered_gate(conn, "old-rc-5", "child-rc-5", "devin", ago(190), true);

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-6",
        &[
            ("run-rc-6", "completed", 200, 120),
            ("merge-rc-6", "completed", 120, 100),
        ],
        90,
        &|item| {
            item.workflow_run_id = set("run-rc-6");
            item.merge_run_id = set("merge-rc-6");
        },
    );

    insert_recap_merged(
        conn,
        repo_id,
        now,
        "rc-7",
        &[
            ("run-rc-7", "completed", 1000, 950),
            ("merge-rc-7", "completed", 950, 900),
        ],
        890,
        &|item| {
            item.workflow_run_id = set("run-rc-7");
            item.merge_run_id = set("merge-rc-7");
        },
    );
    store_run_figure(conn, "run-rc-7", 5.0);
    store_run_figure(conn, "merge-rc-7", 1.0);

    for label in ["rc-8", "rc-9"] {
        let run = format!("run-{label}");
        let merge = format!("merge-{label}");
        insert_recap_merged(
            conn,
            repo_id,
            now,
            label,
            &[
                (run.as_str(), "completed", 200, 160),
                (merge.as_str(), "completed", 160, 150),
            ],
            140,
            &|item| {
                item.workflow_run_id = Some(run.clone());
                item.merge_run_id = Some(merge.clone());
            },
        );
        store_run_figure(conn, &run, 0.4);
        store_run_figure(conn, &merge, 0.1);
    }

    // Old answers outside any item, before the window, and one since the recording began, which
    // was the runner's own.
    crate::test_helpers::insert_test_wf_run(conn, "lone-run", "wf", "completed", None);
    insert_answered_gate(conn, "old-lone", "lone-run", "devin", ago(100), false);
    insert_answered_gate(conn, "old-before", "run-rc-7", "devin", ago(800), false);
    insert_answered_gate(conn, "auto-rc-6", "run-rc-6", "pr_checks", ago(30), false);
}

/// A merged item `label` of `repo_id`, last changed `changed` minutes before `now`, with the runs
/// `runs` of `(id, status, from, to)`, in minutes before `now`, and `edit` made to it.
fn insert_recap_merged(
    conn: &Connection,
    repo_id: &str,
    now: DateTime<Utc>,
    label: &str,
    runs: &[(&str, &str, i64, i64)],
    changed: i64,
    edit: &dyn Fn(&mut QueueItem),
) {
    let ago = |min: i64| now - Duration::minutes(min);
    let (item, ticket) = insert_item_on_base(conn, repo_id, label, "main", ago(changed + 120));
    let worktree = format!("wt-{label}");
    for (id, status, from, to) in runs {
        insert_queue_run(
            conn,
            id,
            &worktree,
            &ticket,
            DEFAULT_WORKFLOW,
            status,
            ago(*from),
            Some(ago(*to)),
        );
    }
    edit_item_at(conn, &item, ago(changed), |item| {
        item.state = QueueState::Merged;
        edit(item);
    })
    .unwrap();
}

/// A person approved the gate step `step_id` at `at` (#4454): it is completed, and an approval
/// already there stays.
pub fn approve_gate_step(conn: &Connection, step_id: &str, at: DateTime<Utc>) {
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'completed', \
         gate_approved_at = COALESCE(gate_approved_at, ?2), \
         gate_approved_by = COALESCE(gate_approved_by, 'devin') WHERE id = ?1",
        params![step_id, at.to_rfc3339()],
    )
    .unwrap();
}

/// A person rejected the gate step `step_id` with `feedback` at `at` (#4454), as runkon records it.
pub fn reject_gate_step(conn: &Connection, step_id: &str, feedback: &str, at: DateTime<Utc>) {
    conn.execute(
        "UPDATE workflow_run_steps SET status = 'failed', gate_approved_by = 'devin', \
         gate_feedback = ?2, ended_at = ?3 WHERE id = ?1",
        params![step_id, feedback, at.to_rfc3339()],
    )
    .unwrap();
}
