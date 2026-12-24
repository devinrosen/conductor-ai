//! The queue store that runkon-ops changes the queue through (#4148): runkon's SQLite store, with
//! what conductor adds to a change that runkon has no hook for.
//!
//! - A parked item offers the retries of [`retry_plan`](super::retry::retry_plan), and none when it
//!   waits for a sign-off.
//! - A write that takes an item out of its park also makes conductor's own edits of a retry, in the
//!   same fenced write: the runs it forgets, the step it resumes from, the phase a merge goes back
//!   to. The items that waited behind it are released right after.
//! - What such a retry did is noted ([`MadeRetry`]), for the answer to say it: the written item
//!   doesn't show it any more.
//! - Asking the runner to stop, or to drop its holds, keeps conductor's notes about them.
//! - A pause has conductor's limits.
//!
//! Only [`QueueOps`](runkon_ops::QueueOps) gets this store. The runner writes to the plain one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Duration, Utc};
use runkon_queue::{
    Claim, ClaimEnd, ClaimEnded, Claimant, Claimed, Fenced, GateDeath, HoldLogEntry, ItemId,
    ItemRevision, NewItem, Pause, PhaseName, PhaseState, Placement, PoolHold, PoolKey, QueueError,
    QueueStore, RememberedResult, RemoveOutcome, RunnerBeat, RunnerClaim, RunnerInfo, RunnerLease,
    RunnerRecord, RunnerStore, SqliteQueueStore, StartHold, StoredItem,
};
use rusqlite::Connection;
use serde_json::Value;

use super::retry::{
    apply_action, resume_step, retry_plan, unparked_labels, RetryAction, RetryOutcome,
};
use super::runkon::mapping::{retry_action, runkon_option, RunkonItem};
use super::store::{remap, ReadError, Stores};
use super::{after, check, get_item, parking, pause, runner};
use crate::error::Result;

type QueueResult<T> = std::result::Result<T, QueueError>;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where an [`OpsStore`] notes the last retry it wrote. A retry that waits for another item isn't
/// noted: nothing of it is made yet.
pub(super) type MadeRetry = Arc<Mutex<Option<RetryOutcome>>>;

/// runkon's store on `conn`, with conductor's part of a change.
///
/// The inner store locks the same connection, so the lock is never held while it is called.
pub(super) struct OpsStore {
    inner: Arc<SqliteQueueStore>,
    conn: Arc<Mutex<Connection>>,
    /// The retry that runs a merge again has an agent fix the PR from the gate's note first, which
    /// runkon has no option for.
    fix_from_note: bool,
    made: MadeRetry,
}

impl OpsStore {
    pub(super) fn new(
        inner: Arc<SqliteQueueStore>,
        conn: Arc<Mutex<Connection>>,
        fix_from_note: bool,
        made: MadeRetry,
    ) -> Self {
        OpsStore {
            inner,
            conn,
            fix_from_note,
            made,
        }
    }

    /// Ask conductor's own code, which works on the connection.
    fn ask<T>(&self, question: impl FnOnce(&Connection) -> Result<T>) -> QueueResult<T> {
        question(&lock(&self.conn)).map_err(|e| QueueError::host_source(e.to_string(), e))
    }

    /// `item` with the retries conductor offers for it, when it is parked.
    fn offered(&self, mut item: StoredItem) -> QueueResult<StoredItem> {
        if item.park.is_some() {
            let options = self.ask(|conn| retries_of(conn, &item))?;
            if let Some(park) = &mut item.park {
                park.options = options;
            }
        }
        Ok(item)
    }

    fn all_offered(&self, items: Vec<StoredItem>) -> QueueResult<Vec<StoredItem>> {
        items.into_iter().map(|item| self.offered(item)).collect()
    }
}

/// What a retry of the parked `stored` can do, the recommended first, as runkon's options. Empty
/// for one that needs a sign-off, or whose data can't be read.
fn retries_of(conn: &Connection, stored: &StoredItem) -> Result<Vec<runkon_queue::RetryOption>> {
    let Ok(item) = stored.decode() else {
        return Ok(Vec::new());
    };
    let view = match Stores::on(conn)?.read(conn, item) {
        Ok(row) => row.view,
        Err(ReadError::Unreadable(_)) => return Ok(Vec::new()),
        Err(ReadError::Failed(e)) => return Err(e),
    };
    let Some(plan) = retry_plan(conn, &view)? else {
        return Ok(Vec::new());
    };
    let run = view.workflow_run_id.as_deref();
    let mut options: Vec<_> = plan
        .options
        .iter()
        .map(|o| runkon_option(o.action, o.from_step.as_deref(), run))
        .collect();
    // `fix_from_note` and `merge_again` both run the phase again.
    options.dedup();
    Ok(options)
}

/// The retry that turned the parked item in `parked` into `changed`, which runkon made: what it is
/// to conductor, and the step a resume resumes from.
fn retry_made(
    parked: &PhaseState,
    changed: &StoredItem,
    fix_from_note: bool,
) -> (RetryAction, Option<String>) {
    let waits_for = changed.after.as_ref().and_then(|after| after.then.as_ref());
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
        _ => retry_action(&runkon_queue::RetryOption::RunPhaseAgain, parked),
    }
}

/// What to store for `changed`, which is the parked `stored` after a retry: the item as conductor's
/// own retry leaves it. With what the retry does, unless it waits for another item first.
fn retried(
    conn: &Connection,
    stored: &StoredItem,
    changed: &StoredItem,
    fix_from_note: bool,
    now: DateTime<Utc>,
) -> Result<(StoredItem, Option<RetryOutcome>)> {
    let item: RunkonItem = stored.decode()?;
    let row = Stores::on(conn)?.read(conn, item)?;
    let mut view = row.view;
    let (action, mut step) = retry_made(&stored.phase, changed, fix_from_note);
    if action == RetryAction::Resume && step.is_none() {
        step = resume_step(conn, &view)?;
    }
    let made = match &changed.after {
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
            })
        }
    };
    // Forgotten first: a verdict that still matched would only hold the ticket again.
    if action == RetryAction::CheckAgain {
        check::delete_verdict(conn, &view.ticket_id)?;
    }
    view.updated_at = now.to_rfc3339();
    Ok((remap(conn, &row.item, &view, now)?.encode()?, made))
}

impl QueueStore for OpsStore {
    fn enqueue(&self, item: NewItem<Value>, now: DateTime<Utc>) -> QueueResult<StoredItem> {
        self.inner.enqueue(item, now)
    }

    fn enqueue_at(
        &self,
        items: Vec<NewItem<Value>>,
        place: Placement,
        now: DateTime<Utc>,
    ) -> QueueResult<Vec<StoredItem>> {
        self.inner.enqueue_at(items, place, now)
    }

    fn reposition(
        &self,
        items: &[ItemId],
        place: Placement,
        now: DateTime<Utc>,
    ) -> QueueResult<Vec<StoredItem>> {
        self.inner.reposition(items, place, now)
    }

    fn get(&self, id: &ItemId) -> QueueResult<Option<StoredItem>> {
        let item = self.inner.get(id)?;
        item.map(|item| self.offered(item)).transpose()
    }

    fn list(&self) -> QueueResult<Vec<StoredItem>> {
        self.all_offered(self.inner.list()?)
    }

    fn list_open(&self) -> QueueResult<Vec<StoredItem>> {
        self.all_offered(self.inner.list_open()?)
    }

    fn update(&self, item: &StoredItem, now: DateTime<Utc>) -> QueueResult<Fenced<StoredItem>> {
        let Some(stored) = self.inner.get(&item.id)? else {
            return Err(QueueError::NotFound(item.id));
        };
        if stored.revision != item.revision {
            return Ok(Fenced::Stale);
        }
        let mut item = item.clone();
        let leaves_park = stored.park.is_some() && item.park.is_none();
        let mut made = None;
        if leaves_park {
            let fix = self.fix_from_note;
            (item, made) = self.ask(|conn| retried(conn, &stored, &item, fix, now))?;
        } else if let (Some(before), Some(park)) = (&stored.park, &mut item.park) {
            // The offered options are worked out at each read, and not stored.
            park.options = before.options.clone();
        }
        let Fenced::Applied(written) = self.inner.update(&item, now)? else {
            return Ok(Fenced::Stale);
        };
        if leaves_park {
            *lock(&self.made) = made;
            // The retry is recorded. The runner reconciles on every poll too, so a busy database
            // here must not report it as failed.
            if let Err(e) = parking::reconcile_parked(&lock(&self.conn)) {
                tracing::warn!("queue: releasing the items behind {}: {e}", item.id);
            }
        }
        Ok(Fenced::Applied(self.offered(written)?))
    }

    fn remove(&self, id: &ItemId) -> QueueResult<bool> {
        self.inner.remove(id)
    }

    fn remove_unchanged(
        &self,
        items: &[ItemRevision],
        now: DateTime<Utc>,
    ) -> QueueResult<RemoveOutcome> {
        self.inner.remove_unchanged(items, now)
    }

    fn claim(
        &self,
        id: &ItemId,
        claimant: &Claimant,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> QueueResult<Claimed> {
        self.inner.claim(id, claimant, lease, now)
    }

    fn renew_claim(
        &self,
        claim: &Claim,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> QueueResult<Fenced<Claim>> {
        self.inner.renew_claim(claim, lease, now)
    }

    fn attach_run(
        &self,
        claim: &Claim,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> QueueResult<Fenced<Claim>> {
        self.inner.attach_run(claim, run_id, now)
    }

    fn end_claim(
        &self,
        claim: &Claim,
        end: ClaimEnd,
        now: DateTime<Utc>,
    ) -> QueueResult<Fenced<ClaimEnded>> {
        self.inner.end_claim(claim, end, now)
    }

    fn reap_expired_claims(&self, now: DateTime<Utc>) -> QueueResult<Vec<ClaimEnded>> {
        self.inner.reap_expired_claims(now)
    }

    fn remembered(
        &self,
        subject: &str,
        phase: &PhaseName,
    ) -> QueueResult<Option<RememberedResult>> {
        self.inner.remembered(subject, phase)
    }

    fn remembered_many(
        &self,
        subjects: &[&str],
        phase: &PhaseName,
    ) -> QueueResult<BTreeMap<String, QueueResult<RememberedResult>>> {
        self.inner.remembered_many(subjects, phase)
    }

    fn remember(&self, result: &RememberedResult) -> QueueResult<()> {
        self.inner.remember(result)
    }

    fn forget(&self, subject: &str) -> QueueResult<usize> {
        self.inner.forget(subject)
    }
}

impl RunnerStore for OpsStore {
    fn acquire_runner(
        &self,
        info: &RunnerInfo,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> QueueResult<RunnerClaim> {
        self.inner.acquire_runner(info, lease, now)
    }

    fn heartbeat(
        &self,
        lease: &RunnerLease,
        ttl: Duration,
        holds: &[PoolHold],
        start_holds: &[StartHold],
        now: DateTime<Utc>,
    ) -> QueueResult<Fenced<RunnerBeat>> {
        self.inner.heartbeat(lease, ttl, holds, start_holds, now)
    }

    /// Also keeps that the queue is stopped, and wakes the runner: runkon's store doesn't, so it
    /// would exit only after the longest wait between polls (#4130).
    fn request_stop(&self, now: DateTime<Utc>) -> QueueResult<bool> {
        self.ask(|conn| runner::note_stopped(conn, now))?;
        let asked = self.inner.request_stop(now)?;
        if asked {
            // The stop is stored already, so a failed raise is no error: the next poll sees it.
            if let Err(e) = crate::db::raise_wake(&lock(&self.conn)) {
                tracing::warn!("queue: waking the runner to stop: {e}");
            }
        }
        Ok(asked)
    }

    fn cancel_stop(&self, now: DateTime<Utc>) -> QueueResult<bool> {
        self.ask(runner::clear_stopped)?;
        self.inner.cancel_stop(now)
    }

    /// Also clears the noted usage hold: a live runner forgets its own holds when it sees that gone.
    fn drop_holds(&self, now: DateTime<Utc>) -> QueueResult<bool> {
        self.ask(runner::clear_noted_hold)?;
        self.inner.drop_holds(now)
    }

    fn release_runner(&self, lease: &RunnerLease, now: DateTime<Utc>) -> QueueResult<Fenced<()>> {
        self.inner.release_runner(lease, now)
    }

    fn runner(&self) -> QueueResult<Option<RunnerRecord>> {
        self.inner.runner()
    }

    fn set_paused(&self, paused: Option<Pause>, now: DateTime<Utc>) -> QueueResult<Option<Pause>> {
        if let Some(why) = paused.as_ref().and_then(|p| pause::over_limit(p, now)) {
            return Err(QueueError::InvalidPause(why));
        }
        self.inner.set_paused(paused, now)
    }

    fn pause(&self) -> QueueResult<Option<Pause>> {
        self.inner.pause()
    }

    fn run_resumes(&self, run_id: &str) -> QueueResult<u32> {
        self.inner.run_resumes(run_id)
    }

    fn record_resume(&self, run_id: &str, now: DateTime<Utc>) -> QueueResult<u32> {
        self.inner.record_resume(run_id, now)
    }

    fn clear_resumes(&self, run_id: &str) -> QueueResult<bool> {
        self.inner.clear_resumes(run_id)
    }

    fn gate_death(&self, run_id: &str) -> QueueResult<Option<GateDeath>> {
        self.inner.gate_death(run_id)
    }

    fn set_gate_death(
        &self,
        run_id: &str,
        death: Option<GateDeath>,
        now: DateTime<Utc>,
    ) -> QueueResult<()> {
        self.inner.set_gate_death(run_id, death, now)
    }

    fn records_hold_log(&self) -> bool {
        self.inner.records_hold_log()
    }

    fn hold_log(
        &self,
        pool: &PoolKey,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> QueueResult<Vec<HoldLogEntry>> {
        self.inner.hold_log(pool, since, until)
    }
}

#[cfg(test)]
mod tests;
