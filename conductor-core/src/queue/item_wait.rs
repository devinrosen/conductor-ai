//! Queue items as a [`WaitSource`] (#3924, part 2 of #3922).
//!
//! Each unfinished queue item waits on at most one thing. [`person_request`](super::person) works
//! out the request a person has to answer, from the open gate (which always wins) or the item's
//! park ([`park_kind_at`]), and each [`StatusEntry`] carries it. An item with no request may wait
//! on a resource ([`resource_wait`]): a blocker, a merge, a runner slot, the queue pause, the
//! runner itself, the usage hold, the reason the runner holds its start (#4098), or the items
//! ahead of it (#3929). runkon decides what an item waits for in its own terms
//! ([`runkon_queue::wait_for`], #4147); conductor adds the waits only it knows and words the rest.
//!
//! [`item_waits`] works out each entry's one wait when the queue is read
//! ([`read_queue`](super::ops::read_queue)), which stores it in [`StatusEntry::wait`];
//! [`QueueItemSource`] reads it from there, so `queue status` and
//! [`crate::waits::collect_waits`] give the same answer.
//!
//! [`NeedsPerson`](super::NeedsPerson), [`QueueWaitCause`](super::QueueWaitCause) and the colours
//! of `queue status` derive from the person request, so they agree with this source.

use std::cell::RefCell;

use chrono::{DateTime, Utc};
use runkon_queue::Wait as RunkonWait;
use rusqlite::Connection;

use super::check;
use super::parking::{park_kind_at, person_merges, ParkKind};
use super::pause::QueuePause;
use super::readiness::{open_requests, snapshot, StatusEntry, WaitingOn};
use super::runner::RunnerStatus;
use super::store::{Row, Stores};
use super::watch::KnownGateReasons;
use super::{QueueItem, QueueState};
use crate::config::Config;
use crate::error::Result;
use crate::waits::{admission_hold, run_wait, ResourceWait, Subject, Wait, WaitSource};

/// The label of a ticket, `repo#number`.
pub(super) fn ticket_label(repo_slug: &str, source_id: &str) -> String {
    format!("{repo_slug}#{source_id}")
}

/// The runner can't start the item: none is running, or it was asked to stop.
fn runner_stopped(runner: &RunnerStatus) -> bool {
    !runner.running || runner.stop_requested_at.is_some()
}

/// Whether an item in `state` is one a queue pause can hold: it has a run, a preparation or a
/// merge still to start.
fn pausable(state: QueueState) -> bool {
    matches!(
        state,
        QueueState::Pending | QueueState::Ready | QueueState::Approved | QueueState::Prepared
    )
}

/// Whether `pause` keeps an item in `state` from going on: a `pending` or `ready` one always,
/// an `approved` or `prepared` one unless the pause lets merges finish (#4040, #4217).
pub(crate) fn held_by_pause(state: QueueState, pause: &QueuePause) -> bool {
    pausable(state) && (!state.awaits_merge() || pause.holds_merges())
}

/// Whether nothing of `item` goes on while `pause` lasts, so `queue wait` doesn't wait for it.
/// Unlike [`held_by_pause`], a `pending` item whose ticket check is running isn't held, and an
/// `approved` one whose merge is held after another item is, even if the pause lets merges
/// finish.
pub(crate) fn idle_while_paused(item: &QueueItem, pause: &QueuePause) -> bool {
    pausable(item.state) && !pause.excepts(item) && !under_way(item, Some(pause))
}

/// [`held_by_pause`] for `item`: a ticket the pause leaves out (`--except`, #3911) isn't held.
pub(crate) fn item_held_by_pause(item: &QueueItem, pause: &QueuePause) -> bool {
    !pause.excepts(item) && held_by_pause(item.state, pause)
}

/// Whether `item` is under way under `pause`: its ticket check, run, preparation or merge is
/// going, or it is `approved` and its preparation can still start, or `prepared` and its merge
/// can, with nothing new starting first (no merge hold, and the pause, if any, lets merges
/// finish). A merge hold (`queue hold --after`) holds only the merge: an approved item prepares
/// (#4217). [`super::QueueStatus`]'s `in_flight` and `queue wait` both ask this, so they agree on
/// when a paused queue has drained.
pub(crate) fn under_way(item: &QueueItem, pause: Option<&QueuePause>) -> bool {
    under_way_by(
        item.state,
        check::is_checking(item),
        item.may_finish(),
        &item.label(),
        pause,
    )
}

/// The rule of [`under_way`] over plain facts: whether its check runs (`checking`), whether no hold
/// keeps its merge (`may_finish`), and its `label`, by which a pause leaves it out.
pub(super) fn under_way_by(
    state: QueueState,
    checking: bool,
    may_finish: bool,
    label: &str,
    pause: Option<&QueuePause>,
) -> bool {
    // A ticket the pause leaves out (`--except`, #3911) merges as usual.
    let finishes = !pause.is_some_and(|p| p.holds_merges() && !p.excepts_label(label));
    checking
        || match state {
            QueueState::Running | QueueState::Preparing | QueueState::Merging => true,
            QueueState::Approved => finishes,
            QueueState::Prepared => may_finish && finishes,
            _ => false,
        }
}

/// [`under_way`] for an entry of a read, whose `wait` says whether its run is paused (#3911): an
/// item whose run is paused isn't under way, nor is one the pause's `--except` leaves out held.
pub(crate) fn under_way_entry(entry: &StatusEntry, pause: Option<&QueuePause>) -> bool {
    !is_run_paused(entry) && under_way(&entry.item, pause)
}

/// Whether the read gave `entry` the wait of a paused run (#3911).
pub(crate) fn is_run_paused(entry: &StatusEntry) -> bool {
    matches!(
        entry.wait,
        Some(Wait::Resource(ResourceWait::Paused { .. }))
    )
}

/// What `entry`, which has no person request, waits on by conductor's own rules, which runkon
/// doesn't know: a park that isn't a person's, a merge it goes after, and what its run waits on.
/// `entries` is the whole read, to name a dependency park's root and the PR of an item waited
/// for. `run_limit` is the usage limit of the run a `running` or `merging` item is on.
///
/// A held item (#3920) waits on its own PR's merge, and so does a `pending` item whose first
/// blocker is held. An `approved` item whose merge is held after another (#3933) waits on that
/// one's merge.
fn own_wait(
    entry: &StatusEntry,
    entries: &[StatusEntry],
    run_limit: Option<&ResourceWait>,
    now: DateTime<Utc>,
) -> Option<ResourceWait> {
    let item = &entry.item;
    if park_kind_at(item, now) == Some(ParkKind::Waiting) {
        let root = entries
            .iter()
            .find(|e| item.parked_on.as_deref() == Some(e.item.id.as_str()));
        let tickets = match root {
            Some(root) => vec![root.item.label()],
            None => {
                tracing::warn!(
                    "queue item {} is parked on {:?}, which isn't in the queue",
                    item.label(),
                    item.parked_on
                );
                Vec::new()
            }
        };
        return Some(ResourceWait::Blocker { tickets });
    }
    // A person merges its PR (#3920), or it was handed off for one to (#4076): it waits on
    // that merge.
    if person_merges(item) {
        return Some(ResourceWait::merge_of(item.label(), item.pr_number));
    }
    // Its merge failed on a transient GitHub error (#4265): it waits for the runner to run the
    // merge again at its time.
    if park_kind_at(item, now) == Some(ParkKind::TransientRetry) {
        if let Some(at) = &item.transient_retry_at {
            return Some(ResourceWait::TransientRetry { at: at.clone() });
        }
    }
    // Its first blocker is held for a person to merge (#3920), or handed off for one to
    // (#4076): it waits on that PR's merge.
    if let (QueueState::Pending, Some(first)) = (item.state, entry.waiting_on.first()) {
        let held = entries.iter().find(|e| {
            Some(&e.item.ticket_id) == first.ticket_id.as_ref() && person_merges(&e.item)
        });
        if let Some(held) = held {
            return Some(ResourceWait::merge_of(
                held.item.label(),
                held.item.pr_number,
            ));
        }
    }
    // A merge hold (#3933) only holds an `approved` or `prepared` item: before that the item
    // runs, or waits to, as any other does. A `retry --after` is runkon's `After` wait too, which
    // ends as soon as the other item is done. Here it lasts until the runner applies the retry.
    let after = entry
        .waiting_after
        .as_ref()
        .filter(|a| !a.hold || item.state.awaits_merge());
    if let Some(after) = after {
        let pr = entries
            .iter()
            .find(|e| e.item.id == after.item_id)
            .and_then(|e| e.item.pr_number);
        return Some(ResourceWait::merge_of(after.label(), pr));
    }
    if let Some(merge) = &entry.waiting_for_merge {
        return Some(ResourceWait::merge_of(
            ticket_label(&merge.repo_slug, &merge.source_id),
            merge.pr_number,
        ));
    }
    if let Some(slot) = &entry.waiting_for_slot {
        return Some(slot.into());
    }
    match item.state {
        QueueState::Running | QueueState::Preparing | QueueState::Merging => run_limit.cloned(),
        _ => None,
    }
}

/// The blockers of `entry`, by their tickets.
fn blockers_of(entry: &StatusEntry) -> ResourceWait {
    ResourceWait::Blocker {
        tickets: entry.waiting_on.iter().map(WaitingOn::label).collect(),
    }
}

fn paused_by(pause: &QueuePause) -> ResourceWait {
    ResourceWait::QueuePaused {
        reason: pause.reason.clone(),
        until: pause.until.clone(),
    }
}

/// What `entry`, which has no person request, waits on at `now`: its [`own_wait`], else what
/// runkon says it waits for (`runkon`, from the same read), in conductor's words. `position` is
/// the place an `InLine` wait gets. `runner` is `None` when it couldn't be read: the waits that
/// depend on it (the pause, `RunnerStopped`, the usage hold, `StartHeld`, `InLine`) are left out
/// rather than guessed.
///
/// runkon decides about the blockers, a base conflict, the pause and a held start, in that
/// order. Conductor adds what it knows better: whether the runner's process is there at all (a
/// killed runner counts for runkon until its lease ends), the usage hold in the runner's notes
/// (a `ready` item), and the place in line among all the ready items. A stopped runner and the
/// usage hold come before a held start.
///
/// `None` when it waits on nothing: it is running, at a gate conductor decides itself, finished,
/// or a `pending` item whose check can start.
fn resource_wait(
    entry: &StatusEntry,
    entries: &[StatusEntry],
    runkon: Option<&RunkonWait>,
    runner: Option<&RunnerStatus>,
    run_limit: Option<&ResourceWait>,
    position: u32,
    now: DateTime<Utc>,
) -> Option<ResourceWait> {
    let item = &entry.item;
    let own = own_wait(entry, entries, run_limit, now);
    if own.is_some() || !pausable(item.state) {
        return own;
    }
    let pause = runner.and_then(|r| r.pause.as_ref());
    match runkon {
        Some(RunkonWait::Blocker { .. }) => return Some(blockers_of(entry)),
        // A base check found that merging the new base conflicts (#4143): the item waits for its
        // turn, whose merge run resolves the conflict with no person.
        Some(RunkonWait::BaseConflict(mark)) => {
            return Some(ResourceWait::BaseConflict {
                files: mark.files.clone(),
            });
        }
        // Before the stopped runner: resuming is what lets the item go on.
        Some(RunkonWait::Paused { .. }) => {
            if let Some(pause) = pause {
                return Some(paused_by(pause));
            }
        }
        // runkon says nothing about an item it works on, such as one whose ticket check runs.
        // What comes after the check is told already.
        None if !entry.waiting_on.is_empty() => return Some(blockers_of(entry)),
        None => {
            if let Some(pause) = pause.filter(|pause| item_held_by_pause(item, pause)) {
                return Some(paused_by(pause));
            }
        }
        // A pause with `--except` (#3911) is conductor's, which holds the start of every other
        // item through the host's start check.
        Some(RunkonWait::Host { .. }) => {
            if let Some(pause) =
                pause.filter(|pause| !pause.except.is_empty() && item_held_by_pause(item, pause))
            {
                return Some(paused_by(pause));
            }
        }
        _ => {}
    }
    let runner = runner?;
    let left_to_run = matches!(item.state, QueueState::Pending | QueueState::Ready);
    // A stopped runner wins over its usage hold: a new runner's claim clears the hold.
    if left_to_run && runner_stopped(runner) {
        return Some(ResourceWait::RunnerStopped);
    }
    let ready = item.state == QueueState::Ready;
    if ready {
        // Nothing new starts on a nearly full disk (#4449), whatever the usage.
        if let Some(hold) = runner.disk_hold.as_ref().filter(|_| runner.running) {
            return Some(ResourceWait::start_held(&hold.reason()));
        }
        if let Some(hold) = admission_hold(runner.admission_hold_until.as_deref(), now) {
            return Some(hold);
        }
    }
    match runkon {
        // A runner that was killed leaves its reasons behind, until its lease ends.
        Some(RunkonWait::Host { reason }) if runner.running => {
            Some(ResourceWait::start_held(reason))
        }
        _ => ready.then_some(ResourceWait::InLine { position }),
    }
}

/// The wait of every entry, in queue order and one per entry: an entry with a person request
/// waits on a person; any other on the resource [`resource_wait`] gives, if any. `runkon_waits`
/// has what runkon says each entry waits for, and `run_limits` the usage limit of each entry's
/// own run, both by index (a missing one counts as none).
/// `InLine` positions count the items that really wait in line, in run order, 1 = next.
pub(crate) fn item_waits(
    entries: &[StatusEntry],
    runkon_waits: &[Option<RunkonWait>],
    runner: Option<&RunnerStatus>,
    run_limits: &[Option<ResourceWait>],
    now: DateTime<Utc>,
) -> Vec<Option<Wait>> {
    let mut next = 1;
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let resource = if entry.person_request.is_some() {
                None
            } else {
                let runkon = runkon_waits.get(i).and_then(Option::as_ref);
                let run_limit = run_limits.get(i).and_then(Option::as_ref);
                resource_wait(entry, entries, runkon, runner, run_limit, next, now)
            };
            if matches!(resource, Some(ResourceWait::InLine { .. })) {
                next += 1;
            }
            run_wait(entry.person_request.clone(), resource)
        })
        .collect()
}

/// Queue items as a [`WaitSource`]: each entry's [`StatusEntry::wait`]. Reads the database
/// only ([`snapshot`]): it never asks GitHub and writes nothing, so it is cheap to poll.
pub struct QueueItemSource<'a> {
    config: &'a Config,
    read: Read<'a>,
    /// Where a [`Read::Requests`] source leaves the reasons of the requests' gates.
    reasons: Option<&'a RefCell<KnownGateReasons>>,
}

/// What a [`QueueItemSource`] reads.
#[derive(Clone, Copy)]
enum Read<'a> {
    /// Every wait, from the whole `queue status` read.
    Full,
    /// Only the person requests ([`open_requests`]), of these open rows when the caller read
    /// them already.
    Requests(Option<&'a [Row]>),
}

impl<'a> QueueItemSource<'a> {
    pub fn new(config: &'a Config) -> Self {
        Self {
            config,
            read: Read::Full,
            reasons: None,
        }
    }

    /// A source of the person requests only, the same ones [`Self::new`]'s gives, without what
    /// only a resource wait needs (#4494): the read a person's list makes. `rows` are the open
    /// rows, when the caller read them already. The reasons of the requests' gates, as far as
    /// they are read with the gates, are added to `reasons`.
    pub(crate) fn requests_only(
        config: &'a Config,
        rows: Option<&'a [Row]>,
        reasons: &'a RefCell<KnownGateReasons>,
    ) -> Self {
        Self {
            config,
            read: Read::Requests(rows),
            reasons: Some(reasons),
        }
    }
}

impl WaitSource for QueueItemSource<'_> {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let rows = match self.read {
            Read::Full => {
                return Ok(snapshot(conn, self.config)?
                    .into_iter()
                    .filter_map(|entry| {
                        let subject = Subject::QueueItem { id: entry.item.id };
                        entry.wait.map(|wait| (subject, wait))
                    })
                    .collect())
            }
            Read::Requests(rows) => rows,
        };
        let read;
        let rows = match rows {
            Some(rows) => rows,
            None => {
                read = Stores::on(conn)?.open_rows(conn)?;
                &read
            }
        };
        let (requests, reasons) = open_requests(conn, rows, Utc::now());
        if let Some(sink) = self.reasons {
            sink.borrow_mut().extend(reasons);
        }
        Ok(requests
            .into_iter()
            .map(|(id, request)| (Subject::QueueItem { id }, Wait::Person(request)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::person::person_request;
    use crate::queue::readiness::ItemFacts;
    use crate::queue::readiness::{WaitingForMerge, ORIGIN_DECLARED, REASON_NOT_MERGED};
    use crate::queue::runkon::item::{
        phases, ticket_blockers, CHECK_PHASE, MERGE_PHASE, RUN_PHASE,
    };
    use crate::queue::runkon::mapping::{drop_prepare, to_runkon};
    use crate::queue::CheckState;
    use crate::queue::QueueItem;
    use crate::queue::RetryPlan;
    use crate::queue::{
        AlreadyFixed, BeingFixed, ParkedFrom, QueueStatusAfter, RetryAction, RetryOption, SignOff,
        WaitingForSlot,
    };
    use crate::test_helpers::queue_fixture::check;
    use crate::waits::{ActionKind, Claim, Claimant, PersonRequest, PersonRequestKind};
    use crate::workflow::WaitGateSummary;
    use runkon_queue::{wait_for, Blocker, ItemId, PoolLine, RunnerState, StartHold, WaitFacts};

    fn now() -> DateTime<Utc> {
        "2026-12-16T12:00:00Z".parse().unwrap()
    }

    fn item(id: &str, n: &str, state: QueueState) -> QueueItem {
        QueueItem {
            id: id.into(),
            repo_id: "r".into(),
            repo_slug: "alpha".into(),
            ticket_id: format!("t{n}"),
            ticket_source_id: n.into(),
            ticket_title: "a ticket".into(),
            ticket_url: format!("https://github.com/o/alpha/issues/{n}"),
            base_branch: "main".into(),
            workflow: "ticket-to-pr".into(),
            position: 0,
            state,
            workflow_run_id: None,
            worktree_id: None,
            pr_number: None,
            parked_reason: None,
            created_at: "2026-12-16T09:00:00Z".into(),
            updated_at: "2026-12-16T10:00:00Z".into(),
            merge_run_id: None,
            prepare_run_id: None,
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
            hold: None,
            hold_ended: None,
            transient_retry_at: None,
            fix_from_note: None,
            base_conflict: None,
            send_backs: Vec::new(),
            done_blockers: Vec::new(),
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            finished_run: None,
            start_holds: Vec::new(),
        }
    }

    fn parked(id: &str, n: &str, from: ParkedFrom) -> QueueItem {
        QueueItem {
            parked_from: Some(from),
            ..item(id, n, QueueState::Parked)
        }
    }

    fn entry(item: QueueItem) -> StatusEntry {
        StatusEntry {
            item,
            waiting_on: vec![],
            blocker_warnings: vec![],
            waiting_gate: None,
            waiting_for_merge: None,
            waiting_for_slot: None,
            retry: None,
            waiting_after: None,
            person_request: None,
            wait: None,
            run_status: None,
            delayed_step: None,
            running_step: None,
            waiting_external: None,
            stuck_signs: Vec::new(),
            cost_usd: None,
            waiting_for_release: None,
            needs_conductor: None,
        }
    }

    fn gate() -> WaitGateSummary {
        WaitGateSummary {
            run_id: "run1".into(),
            workflow_name: "ticket-to-pr".into(),
            step_id: "step1".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: None,
            timeout: None,
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: Some("2026-12-16T11:00:00Z".into()),
        }
    }

    fn answered_slot() -> WaitingForSlot {
        WaitingForSlot {
            run_id: "run1".into(),
            step_name: "human_review".into(),
            answered_at: "2026-12-16T11:00:00Z".into(),
            pool: "agent".into(),
            step: "implement".into(),
            answered_gate: Some("human_review".into()),
        }
    }

    fn plan() -> RetryPlan {
        RetryPlan {
            options: vec![
                RetryOption {
                    action: RetryAction::Resume,
                    from_step: Some("verify".into()),
                    description: "Resume from verify.".into(),
                    option: None,
                },
                RetryOption {
                    action: RetryAction::StartOver,
                    from_step: None,
                    description: "Start over.".into(),
                    option: None,
                },
            ],
            hand_step: None,
        }
    }

    fn running() -> RunnerStatus {
        RunnerStatus {
            running: true,
            ..RunnerStatus::default()
        }
    }

    fn request(item: &QueueItem) -> Option<PersonRequest> {
        person_request(item, None, None, None, now())
    }

    fn kind(item: &QueueItem) -> Option<PersonRequestKind> {
        request(item).map(|r| r.kind)
    }

    fn action_kinds(r: &PersonRequest) -> Vec<ActionKind> {
        r.actions.iter().map(|a| a.action.clone()).collect()
    }

    #[test]
    fn a_gate_gives_its_classified_kind_and_wins_over_a_park() {
        let g = gate();
        let gated = item("i1", "1", QueueState::Gated);
        for kind in [
            PersonRequestKind::PlanDecisions,
            PersonRequestKind::MergeCheck { criteria_count: 2 },
        ] {
            let r = person_request(&gated, Some(&g), Some(kind.clone()), None, now()).unwrap();
            assert_eq!(r.kind, kind);
            assert_eq!(r.asks, kind.asks());
            assert_eq!(r.subject, Subject::QueueItem { id: "i1".into() });
            assert_eq!(r.asker, Some(Subject::Run { id: "run1".into() }));
            assert_eq!(r.since, "2026-12-16T11:00:00Z");
            assert_eq!(action_kinds(&r), [ActionKind::Approve, ActionKind::Reject]);
            assert!(r.actions[0].does.contains(&g.approve_command()));
            assert!(r.needs_person_at(now()));
        }

        // No kind given: a plain gate.
        let r = person_request(&gated, Some(&g), None, None, now()).unwrap();
        assert_eq!(r.kind, PersonRequestKind::Gate);

        // A gate wins over a park.
        let failed = parked("i2", "2", ParkedFrom::Run);
        let r = person_request(&failed, Some(&g), None, Some(&plan()), now()).unwrap();
        assert_eq!(r.kind, PersonRequestKind::Gate);
    }

    #[test]
    fn a_sign_off_park_is_a_merge_sign_off() {
        let item = QueueItem {
            sign_off: Some(SignOff::Needed),
            ..parked("i1", "1", ParkedFrom::Merge)
        };
        let r = request(&item).unwrap();
        assert_eq!(
            r.kind,
            PersonRequestKind::MergeSignOff { criteria_count: 0 }
        );
        assert_eq!(action_kinds(&r), [ActionKind::Approve]);
        assert!(r.actions[0]
            .does
            .contains("conductor queue approve alpha#1"));
        assert_eq!(r.since, "2026-12-16T10:00:00Z");
        assert_eq!(r.asker, None);
    }

    #[test]
    fn a_failure_is_failed_with_the_retry_options() {
        let legacy = QueueItem {
            parked_from: Some(ParkedFrom::Run),
            ..item("i3", "3", QueueState::Failed)
        };
        for item in [
            parked("i1", "1", ParkedFrom::Run),
            parked("i2", "2", ParkedFrom::Merge),
            legacy,
        ] {
            let r = person_request(&item, None, None, Some(&plan()), now()).unwrap();
            assert_eq!(r.kind, PersonRequestKind::Failed, "{}", item.label());
            assert_eq!(
                action_kinds(&r),
                [ActionKind::Retry {
                    options: vec!["resume".into(), "start_over".into()]
                }]
            );
            assert_eq!(r.actions[0].does, "Resume from verify.");
            assert_eq!(r.claim, None);
            assert!(r.needs_person_at(now()));
            // No retry plan: no actions, still a request.
            assert!(request(&item).unwrap().actions.is_empty());
        }
    }

    fn being_fixed(until: &str) -> QueueItem {
        QueueItem {
            being_fixed: Some(BeingFixed {
                note: "fixing the test".into(),
                since: "2026-12-16T11:00:00Z".into(),
                until: until.into(),
            }),
            ..parked("i1", "1", ParkedFrom::Run)
        }
    }

    #[test]
    fn a_failure_being_fixed_is_failed_with_a_claim_until_the_mark_runs_out() {
        let r = request(&being_fixed("2026-12-16T15:00:00Z")).unwrap();
        assert_eq!(r.kind, PersonRequestKind::Failed);
        assert_eq!(
            r.claim,
            Some(Claim {
                by: Claimant::Person { name: None },
                note: Some("fixing the test".into()),
                since: "2026-12-16T11:00:00Z".into(),
                until: Some("2026-12-16T15:00:00Z".into()),
            })
        );
        assert!(!r.needs_person_at(now()));
        assert!(r.needs_person_at("2026-12-16T15:00:00Z".parse().unwrap()));

        // Run out: a plain failure that needs a person.
        let r = request(&being_fixed("2026-12-16T11:30:00Z")).unwrap();
        assert_eq!(r.kind, PersonRequestKind::Failed);
        assert_eq!(r.claim, None);
        assert!(r.needs_person_at(now()));

        // A mark whose time can't be read never counts.
        let r = request(&being_fixed("soon")).unwrap();
        assert_eq!(r.claim, None);
        assert!(r.needs_person_at(now()));
    }

    #[test]
    fn already_fixed_and_not_ready() {
        let fixed = QueueItem {
            already_fixed: Some(AlreadyFixed {
                run_id: "run1".into(),
                base: "main".into(),
                fixed_by: None,
                comment_url: None,
            }),
            ..parked("i1", "1", ParkedFrom::Run)
        };
        let r = request(&fixed).unwrap();
        assert_eq!(r.kind, PersonRequestKind::AlreadyFixed);
        assert_eq!(
            action_kinds(&r),
            [
                ActionKind::CloseAsFixed,
                ActionKind::Retry {
                    options: vec!["start_over".into()]
                }
            ]
        );
        assert!(r.actions[0].does.contains("--close-as-fixed"));

        let held = QueueItem {
            check: Some(check(crate::queue::CheckState::Held)),
            ..parked("i2", "2", ParkedFrom::Run)
        };
        let r = request(&held).unwrap();
        assert_eq!(r.kind, PersonRequestKind::NotReady);
        assert_eq!(
            action_kinds(&r),
            [
                ActionKind::AnswerOnTicket {
                    url: "https://github.com/o/alpha/issues/2".into()
                },
                ActionKind::StartAnyway
            ]
        );
        assert!(r.actions[1]
            .does
            .contains("conductor queue approve alpha#2"));
    }

    #[test]
    fn no_request_for_items_that_only_wait() {
        assert_eq!(kind(&parked("i1", "1", ParkedFrom::Dependency)), None);
        for state in QueueState::ALL {
            if matches!(state, QueueState::Parked | QueueState::Failed) {
                continue;
            }
            assert_eq!(kind(&item("i1", "1", state)), None, "{state:?}");
        }
    }

    fn waits_with(
        entries: &[StatusEntry],
        runner: Option<&RunnerStatus>,
        run_limits: &[Option<ResourceWait>],
    ) -> Vec<(String, Wait)> {
        waits_held(entries, runner, &[], run_limits)
    }

    /// What runkon says that `e`, made by hand, waits for: the item as runkon has it, with the
    /// facts its `QueueOps` gathers.
    fn runkon_wait(
        e: &StatusEntry,
        runner: Option<&RunnerStatus>,
        start_holds: &[StartHold],
    ) -> Option<RunkonWait> {
        let mut view = e.item.clone();
        if view.id.parse::<ItemId>().is_err() {
            view.id = crate::queue::item_id(&view.id);
        }
        // One that is going has a run, without which it would start again.
        let run = || Some("run1".to_string());
        match view.state {
            QueueState::Running | QueueState::Gated => view.workflow_run_id = run(),
            QueueState::Preparing => view.prepare_run_id = run(),
            QueueState::Merging => view.merge_run_id = run(),
            _ => {}
        }
        if let Some(check) = view.check.as_mut() {
            if check.state == CheckState::Checking {
                check.run_id = run();
            }
        }
        let facts = ItemFacts {
            waiting_gate: e.waiting_gate.clone(),
            waiting_for_slot: e.waiting_for_slot.clone(),
            ..ItemFacts::default()
        };
        // A `cancelled` item has no place in runkon, and waits for nothing.
        let mut item = to_runkon(&view, &facts).ok()?;
        drop_prepare(&mut item);

        let next = item.next_phase().cloned();
        let phases = phases();
        let def = next.as_ref().and_then(|name| phases.get(name));
        let live = runner.is_some_and(|r| r.running);
        let facts = WaitFacts {
            blockers: e
                .waiting_on
                .iter()
                .map(|w| Blocker {
                    item: ticket_blockers(w.ticket_id.as_ref().unwrap()),
                    label: w.label(),
                })
                .collect(),
            runner: if live {
                RunnerState::Running
            } else {
                RunnerState::Stopped
            },
            pause: runner
                .and_then(|r| r.pause.as_ref())
                .map(|pause| pause.to_runkon().unwrap())
                .filter(|pause| def.is_some_and(|def| pause.holds(def))),
            host_hold: start_holds
                .iter()
                .find(|hold| live && hold.item == item.id && Some(&hold.phase) == next.as_ref())
                .map(|hold| hold.reason.clone()),
            pool_line: def.filter(|_| live).map(|def| PoolLine {
                pool: def.pool.clone(),
                place_in_line: None,
            }),
            ..WaitFacts::default()
        };
        wait_for(&item, &facts, now())
    }

    fn runkon_waits(
        entries: &[StatusEntry],
        runner: Option<&RunnerStatus>,
        start_holds: &[StartHold],
    ) -> Vec<Option<RunkonWait>> {
        entries
            .iter()
            .map(|e| runkon_wait(e, runner, start_holds))
            .collect()
    }

    fn waits_held(
        entries: &[StatusEntry],
        runner: Option<&RunnerStatus>,
        start_holds: &[StartHold],
        run_limits: &[Option<ResourceWait>],
    ) -> Vec<(String, Wait)> {
        let runkon = runkon_waits(entries, runner, start_holds);
        let got = item_waits(entries, &runkon, runner, run_limits, now());
        assert_eq!(got.len(), entries.len(), "one wait per entry");
        entries
            .iter()
            .zip(got)
            .filter_map(|(e, w)| w.map(|w| (e.item.id.clone(), w)))
            .collect()
    }

    fn waits(entries: &[StatusEntry], runner: &RunnerStatus) -> Vec<(String, Wait)> {
        waits_with(entries, Some(runner), &[])
    }

    fn resource(entries: &[StatusEntry], runner: &RunnerStatus, id: &str) -> Option<ResourceWait> {
        waits(entries, runner)
            .into_iter()
            .find(|(i, _)| i == id)
            .map(|(_, w)| match w {
                Wait::Resource(r) => r,
                Wait::Person(p) => panic!("{id} waits on a person: {p:?}"),
            })
    }

    #[test]
    fn a_dependency_park_waits_on_its_root() {
        let root = entry(parked("root", "1", ParkedFrom::Run));
        let dep = entry(QueueItem {
            parked_on: Some("root".into()),
            ..parked("dep", "2", ParkedFrom::Dependency)
        });
        let lost = entry(QueueItem {
            parked_on: Some("gone".into()),
            ..parked("lost", "3", ParkedFrom::Dependency)
        });
        let entries = [root, dep, lost];
        assert_eq!(
            resource(&entries, &running(), "dep"),
            Some(ResourceWait::Blocker {
                tickets: vec!["alpha#1".into()]
            })
        );
        assert_eq!(
            resource(&entries, &running(), "lost"),
            Some(ResourceWait::Blocker { tickets: vec![] })
        );
    }

    #[test]
    fn a_pending_item_with_blockers_waits_on_them() {
        let mut e = entry(item("i1", "1", QueueState::Pending));
        e.waiting_on = vec![WaitingOn {
            ticket_id: Some("tb".into()),
            repo_slug: "beta".into(),
            source_id: "5".into(),
            title: "blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        // Blockers win over a stopped runner.
        assert_eq!(
            resource(&[e], &RunnerStatus::default(), "i1"),
            Some(ResourceWait::Blocker {
                tickets: vec!["beta#5".into()]
            })
        );
    }

    #[test]
    fn a_merge_the_runner_retries_waits_for_its_time_and_needs_no_person() {
        let at = "2026-12-16T12:03:00+00:00";
        let retrying = QueueItem {
            parked_reason: Some("verify-and-merge: could not read the comments of PR #7".into()),
            transient_retry_at: Some(at.into()),
            ..parked("r", "1", ParkedFrom::Merge)
        };
        assert_eq!(
            park_kind_at(&retrying, now()),
            Some(ParkKind::TransientRetry)
        );
        assert_eq!(retrying.shown_state(), "retrying");
        assert_eq!(
            request(&retrying),
            None,
            "the runner retries it, not a person"
        );
        assert!(
            crate::queue::parking::is_root(&retrying),
            "its dependents wait"
        );
        assert!(crate::queue::item_left_to_run(&retrying, now()));
        let wait = resource(&[entry(retrying.clone())], &running(), "r");
        assert_eq!(wait, Some(ResourceWait::TransientRetry { at: at.into() }));
        assert_eq!(
            serde_json::to_value(Wait::Resource(wait.unwrap())).unwrap()["resource"],
            serde_json::json!({"kind": "transient_retry", "at": at})
        );
        // Without the time it is a failure a person retries.
        let failed = QueueItem {
            transient_retry_at: None,
            ..retrying
        };
        assert_eq!(park_kind_at(&failed, now()), Some(ParkKind::Failed));
        assert_eq!(kind(&failed), Some(PersonRequestKind::Failed));
    }

    #[test]
    fn an_item_whose_base_conflicts_waits_for_its_turn_and_needs_no_person() {
        let marked = QueueItem {
            base_conflict: Some(crate::queue::ItemBaseConflict {
                files: vec!["a.rs".into(), "b.rs".into()],
                since: "2026-12-16T11:00:00+00:00".into(),
            }),
            ..item("c", "1", QueueState::Approved)
        };
        assert_eq!(park_kind_at(&marked, now()), None);
        assert_eq!(marked.shown_state(), "approved");
        assert_eq!(request(&marked), None, "its merge run resolves it");
        let wait = resource(&[entry(marked.clone())], &running(), "c");
        assert_eq!(
            wait,
            Some(ResourceWait::BaseConflict {
                files: vec!["a.rs".into(), "b.rs".into()]
            })
        );
        assert_eq!(
            serde_json::to_value(Wait::Resource(wait.unwrap())).unwrap()["resource"],
            serde_json::json!({"kind": "base_conflict", "files": ["a.rs", "b.rs"]})
        );
        // Without the mark it waits as any approved item does.
        let clean = QueueItem {
            base_conflict: None,
            ..marked
        };
        assert_ne!(
            resource(&[entry(clean)], &running(), "c"),
            Some(ResourceWait::BaseConflict {
                files: vec!["a.rs".into(), "b.rs".into()]
            })
        );
    }

    #[test]
    fn a_held_item_waits_on_its_own_merge_and_so_do_its_dependents() {
        let held = QueueItem {
            parked_reason: Some(format!(
                "{}QA merges this PR",
                crate::queue::MERGE_HOLD_PREFIX
            )),
            pr_number: Some(42),
            ..parked("h", "1", ParkedFrom::Merge)
        };
        assert_eq!(park_kind_at(&held, now()), Some(ParkKind::Held));
        assert_eq!(held.shown_state(), "held");
        assert_eq!(crate::queue::hold_reason(&held), Some("QA merges this PR"));
        assert_eq!(request(&held), None, "a held item needs no person");
        assert!(!crate::queue::parking::is_root(&held));
        // Any other merge park is still a failure.
        let refused = QueueItem {
            parked_reason: Some("not merged: checks failed".into()),
            ..parked("x", "9", ParkedFrom::Merge)
        };
        assert_eq!(park_kind_at(&refused, now()), Some(ParkKind::Failed));
        // The prefix only counts on a merge park.
        let run = QueueItem {
            parked_reason: held.parked_reason.clone(),
            ..parked("y", "8", ParkedFrom::Run)
        };
        assert_eq!(park_kind_at(&run, now()), Some(ParkKind::Failed));

        let mut dependent = entry(item("d", "2", QueueState::Pending));
        dependent.waiting_on = vec![WaitingOn {
            ticket_id: Some("t1".into()),
            repo_slug: "alpha".into(),
            source_id: "1".into(),
            title: "blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        let entries = [entry(held), dependent];
        let merge = Some(ResourceWait::Merge {
            ticket: "alpha#1".into(),
            pr: Some(42),
        });
        assert_eq!(resource(&entries, &running(), "h"), merge);
        assert_eq!(resource(&entries, &running(), "d"), merge);
    }

    #[test]
    fn waiting_after_and_waiting_for_merge_wait_on_a_merge() {
        let other = entry(QueueItem {
            pr_number: Some(42),
            ..item("other", "3", QueueState::Running)
        });
        let mut after = entry(item("after", "1", QueueState::Pending));
        after.waiting_after = Some(QueueStatusAfter {
            item_id: "other".into(),
            repo: "alpha".into(),
            ticket: "3".into(),
            state: Some(QueueState::Running),
            action: RetryAction::StartOver,
            from_step: None,
            hold: false,
        });
        let merge = |id: &str, n: &str, state| {
            let mut e = entry(item(id, n, state));
            e.waiting_for_merge = Some(WaitingForMerge {
                item_id: "m".into(),
                repo_slug: "alpha".into(),
                source_id: "9".into(),
                base_branch: "main".into(),
                state: QueueState::Merging,
                pr_number: Some(7),
                answered_step: None,
            });
            e
        };
        let entries = [
            other,
            after,
            merge("ready", "4", QueueState::Ready),
            merge("merging", "5", QueueState::Merging),
        ];
        assert_eq!(
            resource(&entries, &running(), "after"),
            Some(ResourceWait::Merge {
                ticket: "alpha#3".into(),
                pr: Some(42)
            })
        );
        for id in ["ready", "merging"] {
            assert_eq!(
                resource(&entries, &running(), id),
                Some(ResourceWait::Merge {
                    ticket: "alpha#9".into(),
                    pr: Some(7)
                }),
                "{id}"
            );
        }
    }

    #[test]
    fn a_merge_hold_waits_on_the_other_merge_only_once_approved() {
        let other = entry(QueueItem {
            pr_number: Some(42),
            ..item("other", "3", QueueState::Running)
        });
        let held = |id: &str, n: &str, state| {
            let mut e = entry(item(id, n, state));
            e.waiting_after = Some(QueueStatusAfter {
                item_id: "other".into(),
                repo: "alpha".into(),
                ticket: "3".into(),
                state: Some(QueueState::Running),
                action: RetryAction::MergeAgain,
                from_step: None,
                hold: true,
            });
            e
        };
        let entries = [
            other,
            held("approved", "1", QueueState::Approved),
            held("running", "2", QueueState::Running),
        ];
        assert_eq!(
            resource(&entries, &running(), "approved"),
            Some(ResourceWait::Merge {
                ticket: "alpha#3".into(),
                pr: Some(42)
            })
        );
        // Its run goes on: it waits on what any running item does.
        assert_eq!(resource(&entries, &running(), "running"), None);
    }

    #[test]
    fn an_answered_gate_waits_for_a_slot() {
        let mut e = entry(item("i1", "1", QueueState::Gated));
        e.waiting_for_slot = Some(answered_slot());
        assert_eq!(
            resource(&[e], &running(), "i1"),
            Some(ResourceWait::Slot {
                after_step: "human_review".into(),
                pool: "agent".into(),
                step: "implement".into(),
                answered_gate: Some("human_review".into()),
            })
        );
    }

    #[test]
    fn items_left_to_run_with_no_runner_wait_for_it() {
        let entries = [
            entry(item("p", "1", QueueState::Pending)),
            entry(item("r", "2", QueueState::Ready)),
        ];
        let stopping = RunnerStatus {
            running: true,
            stop_requested_at: Some("2026-12-16T11:00:00Z".into()),
            ..RunnerStatus::default()
        };
        for runner in [RunnerStatus::default(), stopping] {
            for id in ["p", "r"] {
                assert_eq!(
                    resource(&entries, &runner, id),
                    Some(ResourceWait::RunnerStopped),
                    "{id} {runner:?}"
                );
            }
        }
        // With a runner, a pending item with no blockers (its check is due) waits on nothing.
        assert_eq!(resource(&entries, &running(), "p"), None);
    }

    #[test]
    fn ready_items_wait_in_line_in_queue_order() {
        let mut held = entry(item("held", "3", QueueState::Ready));
        let approved = item("m", "9", QueueState::Approved);
        held.waiting_for_merge = Some(WaitingForMerge::from(&approved));
        let entries = [
            entry(item("first", "1", QueueState::Ready)),
            held,
            entry(item("running", "4", QueueState::Running)),
            entry(item("second", "2", QueueState::Ready)),
        ];
        assert_eq!(
            resource(&entries, &running(), "first"),
            Some(ResourceWait::InLine { position: 1 })
        );
        assert_eq!(
            resource(&entries, &running(), "second"),
            Some(ResourceWait::InLine { position: 2 })
        );
    }

    fn held_runner(until: &str) -> RunnerStatus {
        RunnerStatus {
            admission_hold_until: Some(until.into()),
            ..running()
        }
    }

    #[test]
    fn a_ready_item_behind_the_usage_hold_waits_for_the_reset() {
        let entries = [
            entry(item("r", "1", QueueState::Ready)),
            entry(item("p", "2", QueueState::Pending)),
        ];
        // A hold in the future.
        assert_eq!(
            resource(&entries, &held_runner("2026-12-16T13:00:00Z"), "r"),
            Some(ResourceWait::Usage {
                resets_at: "2026-12-16T13:00:00Z".into()
            })
        );
        // A pending item waiting for its check doesn't wait on the hold.
        assert_eq!(
            resource(&entries, &held_runner("2026-12-16T13:00:00Z"), "p"),
            None
        );
        // A hold that passed: in line.
        assert_eq!(
            resource(&entries, &held_runner("2026-12-16T11:00:00Z"), "r"),
            Some(ResourceWait::InLine { position: 1 })
        );
        // A stopped runner wins over its hold: a new runner's claim clears it.
        let stopped = RunnerStatus {
            running: false,
            ..held_runner("2026-12-16T13:00:00Z")
        };
        assert_eq!(
            resource(&entries, &stopped, "r"),
            Some(ResourceWait::RunnerStopped)
        );
    }

    #[test]
    fn a_ready_item_waits_for_disk_space_while_the_runner_holds_it() {
        let entries = [
            entry(item("r", "1", QueueState::Ready)),
            entry(item("p", "2", QueueState::Pending)),
        ];
        let hold = crate::queue::DiskHold {
            path: "/tmp".into(),
            free_gb: 3.5,
            free_bytes: 3_758_096_384,
            min_free_gb: 20,
            since: "2026-12-16T11:30:00Z".into(),
        };
        let held = RunnerStatus {
            disk_hold: Some(hold),
            ..held_runner("2026-12-16T13:00:00Z")
        };
        // Before the usage hold, with the path and the free space.
        assert_eq!(
            resource(&entries, &held, "r"),
            Some(ResourceWait::StartHeld {
                reason: "waits for disk space: /tmp has 3.5 GB free, below [queue] \
                         min_free_disk_gb = 20"
                    .into()
            })
        );
        assert_eq!(resource(&entries, &held, "p"), None);
        // A stopped runner wins: a new runner reads the disk again.
        let stopped = RunnerStatus {
            running: false,
            ..held
        };
        assert_eq!(
            resource(&entries, &stopped, "r"),
            Some(ResourceWait::RunnerStopped)
        );
    }

    fn paused_runner(let_merges_finish: bool) -> RunnerStatus {
        RunnerStatus {
            pause: Some(QueuePause {
                reason: Some("cutting 0.34.2".into()),
                since: "2026-12-16T11:00:00Z".into(),
                until: Some("2026-12-16T14:00:00Z".into()),
                until_conductor: None,
                let_merges_finish,
                except: Vec::new(),
                paused_runs: Vec::new(),
            }),
            ..running()
        }
    }

    #[test]
    fn the_queue_pause_holds_what_would_start_next() {
        let mut blocked = entry(item("b", "4", QueueState::Pending));
        blocked.waiting_on = vec![WaitingOn {
            repo_slug: "alpha".into(),
            source_id: "9".into(),
            ticket_id: Some("t9".into()),
            title: "a blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        let entries = [
            entry(item("r", "1", QueueState::Ready)),
            entry(item("p", "2", QueueState::Pending)),
            entry(item("a", "3", QueueState::Approved)),
            blocked,
            entry(item("m", "5", QueueState::Merging)),
        ];
        let paused = ResourceWait::QueuePaused {
            reason: Some("cutting 0.34.2".into()),
            until: Some("2026-12-16T14:00:00Z".into()),
        };
        let holding = paused_runner(false);
        for id in ["r", "p", "a"] {
            assert_eq!(
                resource(&entries, &holding, id),
                Some(paused.clone()),
                "{id}"
            );
        }
        // A blocker keeps its own wait, and a merge in flight goes on.
        assert!(matches!(
            resource(&entries, &holding, "b"),
            Some(ResourceWait::Blocker { .. })
        ));
        assert_eq!(resource(&entries, &holding, "m"), None);

        // Merges finish: the approved item isn't held.
        let draining = paused_runner(true);
        assert_eq!(resource(&entries, &draining, "a"), None);
        assert_eq!(resource(&entries, &draining, "r"), Some(paused.clone()));

        // The pause wins over a stopped runner: resuming is what lets the item go on.
        let stopped = RunnerStatus {
            running: false,
            ..paused_runner(false)
        };
        assert_eq!(resource(&entries, &stopped, "r"), Some(paused));
    }

    #[test]
    fn held_items_take_no_place_in_line() {
        let entries = [
            entry(item("a", "1", QueueState::Ready)),
            entry(item("b", "2", QueueState::Ready)),
        ];
        let got = waits(&entries, &held_runner("2026-12-16T13:00:00Z"));
        assert!(got
            .iter()
            .all(|(_, w)| matches!(w, Wait::Resource(ResourceWait::Usage { .. }))));
        assert_eq!(got.len(), 2);
    }

    fn start_hold(label: &str, phase: &str, reason: &str) -> StartHold {
        StartHold {
            item: crate::queue::item_id(label).parse().unwrap(),
            phase: phase.into(),
            reason: reason.into(),
        }
    }

    /// An item that can be matched with a [`start_hold`] for `label`.
    fn held_item(label: &str, state: QueueState) -> QueueItem {
        item(&crate::queue::item_id(label), label, state)
    }

    fn with_check(item: QueueItem, state: crate::queue::CheckState) -> QueueItem {
        QueueItem {
            check: Some(check(state)),
            ..item
        }
    }

    /// The only entry's resource wait while `runner` holds its start in each of the phases, with
    /// the phase as the reason.
    fn held_in_every_phase(e: StatusEntry, runner: &RunnerStatus) -> Option<ResourceWait> {
        let holds = [CHECK_PHASE, RUN_PHASE, MERGE_PHASE]
            .map(|phase| start_hold(&e.item.ticket_source_id, phase, phase));
        let entries = [e];
        let runkon = runkon_waits(&entries, Some(runner), &holds);
        let got = item_waits(&entries, &runkon, Some(runner), &[], now());
        match got.into_iter().next().unwrap() {
            Some(Wait::Resource(wait)) => Some(wait),
            Some(Wait::Person(p)) => panic!("waits on a person: {p:?}"),
            None => None,
        }
    }

    #[test]
    fn a_held_start_counts_only_for_the_phase_the_item_starts_next() {
        let pending = || held_item("1", QueueState::Pending);
        let ready = || held_item("1", QueueState::Ready);
        for (item, next, held) in [
            (with_check(pending(), CheckState::Due), CHECK_PHASE, true),
            (with_check(ready(), CheckState::Due), CHECK_PHASE, true),
            // Its check goes on, so it starts nothing.
            (
                with_check(pending(), CheckState::Checking),
                CHECK_PHASE,
                false,
            ),
            (pending(), RUN_PHASE, true),
            (ready(), RUN_PHASE, true),
            (with_check(ready(), CheckState::Passed), RUN_PHASE, true),
            (held_item("1", QueueState::Approved), MERGE_PHASE, true),
            (held_item("1", QueueState::Running), RUN_PHASE, false),
            (held_item("1", QueueState::Gated), RUN_PHASE, false),
            (held_item("1", QueueState::Merging), MERGE_PHASE, false),
            (held_item("1", QueueState::Merged), MERGE_PHASE, false),
        ] {
            let what = format!("{} {:?}", item.state, item.check_state());
            assert_eq!(
                held_in_every_phase(entry(item), &running()),
                held.then(|| ResourceWait::start_held(next)),
                "{what}"
            );
        }
        // Another item's hold isn't this one's.
        let other = [start_hold("2", RUN_PHASE, "not yet")];
        let e = entry(ready());
        let got = waits_held(&[e], Some(&running()), &other, &[]);
        assert_eq!(
            got[0].1,
            Wait::Resource(ResourceWait::InLine { position: 1 })
        );
    }

    /// The phase a hold is matched by is the one runkon's stored item gives.
    #[test]
    fn a_held_start_is_matched_by_the_stored_items_next_phase() {
        use crate::queue::{insert_item, seed_runner, seed_start_hold, set_state};
        let conn = crate::test_helpers::create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        for (state, phase) in [
            (QueueState::Pending, RUN_PHASE),
            (QueueState::Approved, MERGE_PHASE),
        ] {
            set_state(&conn, &id, state, None).unwrap();
            for held in [CHECK_PHASE, RUN_PHASE, MERGE_PHASE] {
                // A new runner, so that only this hold is recorded.
                let lease = chrono::Duration::minutes(5);
                seed_runner(&conn, std::process::id(), "test", lease);
                seed_start_hold(&conn, &id, held, "not yet");
                let entry =
                    crate::queue::snapshot_at(&conn, &Config::default(), crate::test_helpers::t0())
                        .unwrap()
                        .remove(0);
                assert_eq!(
                    entry.wait == Some(Wait::Resource(ResourceWait::start_held("not yet"))),
                    held == phase,
                    "{state}, held in {held}"
                );
            }
        }
    }

    #[test]
    fn a_held_start_comes_after_every_more_specific_wait() {
        let approved = || entry(held_item("1", QueueState::Approved));
        let ready = || entry(held_item("1", QueueState::Ready));
        let merge = ResourceWait::merge_of("alpha#9".into(), Some(7));

        let mut blocked = entry(held_item("1", QueueState::Pending));
        blocked.waiting_on = vec![WaitingOn {
            ticket_id: Some("t9".into()),
            repo_slug: "alpha".into(),
            source_id: "9".into(),
            title: "blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        assert!(matches!(
            held_in_every_phase(blocked, &running()),
            Some(ResourceWait::Blocker { .. })
        ));

        let mut behind_merge = ready();
        behind_merge.waiting_for_merge = Some(WaitingForMerge::from(&QueueItem {
            pr_number: Some(7),
            ..item("m", "9", QueueState::Merging)
        }));
        assert_eq!(held_in_every_phase(behind_merge, &running()), Some(merge));

        let mut held_after = approved();
        held_after.waiting_after = Some(QueueStatusAfter {
            item_id: "other".into(),
            repo: "alpha".into(),
            ticket: "9".into(),
            state: Some(QueueState::Running),
            action: RetryAction::MergeAgain,
            from_step: None,
            hold: true,
        });
        assert!(matches!(
            held_in_every_phase(held_after, &running()),
            Some(ResourceWait::Merge { .. })
        ));

        for e in [ready(), approved()] {
            assert!(matches!(
                held_in_every_phase(e, &paused_runner(false)),
                Some(ResourceWait::QueuePaused { .. })
            ));
        }
        let stopping = RunnerStatus {
            stop_requested_at: Some("2026-12-16T11:00:00Z".into()),
            ..running()
        };
        assert_eq!(
            held_in_every_phase(ready(), &stopping),
            Some(ResourceWait::RunnerStopped)
        );

        // The usage hold has the time a `ready` item waits for. An approved one shows the reason.
        let usage = held_runner("2026-12-16T13:00:00Z");
        assert!(matches!(
            held_in_every_phase(ready(), &usage),
            Some(ResourceWait::Usage { .. })
        ));
        assert_eq!(
            held_in_every_phase(approved(), &usage),
            Some(ResourceWait::start_held(MERGE_PHASE))
        );
    }

    #[test]
    fn an_item_whose_start_is_held_takes_no_place_in_line() {
        let entries = [
            entry(held_item("1", QueueState::Ready)),
            entry(held_item("2", QueueState::Ready)),
        ];
        let holds = [start_hold("1", RUN_PHASE, "alpha#9's run\njust ended")];
        let got: Vec<_> = waits_held(&entries, Some(&running()), &holds, &[])
            .into_iter()
            .map(|(_, wait)| wait)
            .collect();
        assert_eq!(
            got,
            [
                Wait::Resource(ResourceWait::StartHeld {
                    reason: "alpha#9's run just ended".into()
                }),
                Wait::Resource(ResourceWait::InLine { position: 1 }),
            ]
        );
    }

    #[test]
    fn only_a_running_runner_holds_starts() {
        use crate::queue::{insert_item, seed_runner, seed_start_hold, stop_seeded_runner};
        let conn = crate::test_helpers::create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        let wait = || {
            let entry =
                crate::queue::snapshot_at(&conn, &Config::default(), crate::test_helpers::t0())
                    .unwrap()
                    .remove(0);
            match entry.wait {
                Some(Wait::Resource(wait)) => wait,
                other => panic!("waits on {other:?}"),
            }
        };
        let hold_with = |pid: u32| {
            seed_runner(&conn, pid, "test", chrono::Duration::minutes(5));
            seed_start_hold(&conn, &id, RUN_PHASE, "not yet");
        };
        assert_eq!(wait(), ResourceWait::RunnerStopped, "no runner yet");

        let live = std::process::id();
        seed_runner(&conn, live, "test", chrono::Duration::minutes(5));
        assert_eq!(wait(), ResourceWait::InLine { position: 1 });
        hold_with(live);
        assert_eq!(wait(), ResourceWait::start_held("not yet"));

        // Its lease ran out.
        conn.execute(
            "UPDATE runkon_queue_runner SET lease_until = '2025-12-31T23:59:59.000000Z'",
            [],
        )
        .unwrap();
        assert_eq!(wait(), ResourceWait::RunnerStopped, "its lease ran out");

        hold_with(live);
        assert_eq!(wait(), ResourceWait::start_held("not yet"));
        stop_seeded_runner(&conn);
        assert_eq!(wait(), ResourceWait::RunnerStopped, "it exited");

        // It was killed: its lease goes on for a while, and runkon still counts it as live.
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        hold_with(gone.id());
        assert_eq!(wait(), ResourceWait::RunnerStopped, "its process is gone");
    }

    /// Each wait of runkon's, and what conductor makes of it for a `ready` and an `approved` item
    /// while the runner is live.
    #[test]
    fn every_wait_of_runkon_has_its_words() {
        use runkon_queue::{BaseConflict, ItemRef, PersonRequest as RunkonRequest, UsageHold};
        let at = now();
        let in_line = Some(ResourceWait::InLine { position: 1 });
        let other: ItemId = crate::queue::item_id("9").parse().unwrap();
        let cases = [
            (
                RunkonWait::Person(RunkonRequest::Gate {
                    phase: RUN_PHASE.into(),
                    gate: None,
                }),
                in_line.clone(),
                None,
            ),
            (
                RunkonWait::Blocker {
                    blockers: vec![Blocker {
                        item: ItemRef::external("ticket_blockers", "t1"),
                        label: "beta#5".into(),
                    }],
                },
                Some(ResourceWait::Blocker {
                    tickets: vec!["beta#5".into()],
                }),
                Some(ResourceWait::Blocker {
                    tickets: vec!["beta#5".into()],
                }),
            ),
            // Told by `waiting_after`, which these entries don't have.
            (
                RunkonWait::After {
                    item: other,
                    phase: None,
                },
                in_line.clone(),
                None,
            ),
            (
                RunkonWait::BaseConflict(BaseConflict {
                    files: vec!["a.rs".into()],
                    since: at,
                }),
                Some(ResourceWait::BaseConflict {
                    files: vec!["a.rs".into()],
                }),
                Some(ResourceWait::BaseConflict {
                    files: vec!["a.rs".into()],
                }),
            ),
            (
                RunkonWait::Host {
                    reason: "not yet".into(),
                },
                Some(ResourceWait::start_held("not yet")),
                Some(ResourceWait::start_held("not yet")),
            ),
            (
                RunkonWait::Slot {
                    pool: "agent".into(),
                    place_in_line: Some(3),
                },
                in_line.clone(),
                None,
            ),
            // The runner's process is there, whatever runkon says of its lease.
            (RunkonWait::RunnerStopped, in_line.clone(), None),
            // The time of the usage hold comes from the runner's notes.
            (
                RunkonWait::UsageHold(UsageHold {
                    until: None,
                    reason: "the window is full".into(),
                }),
                in_line,
                None,
            ),
        ];
        for (runkon, ready, approved) in cases {
            for (state, want) in [(QueueState::Ready, ready), (QueueState::Approved, approved)] {
                let mut e = entry(item("i1", "1", state));
                e.waiting_on = vec![WaitingOn {
                    ticket_id: Some("tb".into()),
                    repo_slug: "beta".into(),
                    source_id: "5".into(),
                    title: "blocker".into(),
                    base_branch: "main".into(),
                    reason: REASON_NOT_MERGED.into(),
                    origin: ORIGIN_DECLARED.into(),
                }];
                let waits = [Some(runkon.clone())];
                let got = item_waits(&[e], &waits, Some(&running()), &[], at).remove(0);
                assert_eq!(got, want.map(Wait::Resource), "{state}: {runkon:?}");
            }
        }
        // A pause is told from the runner's state, with its end.
        let paused = RunkonWait::Paused {
            reason: "cutting 0.34.2".into(),
            since: at,
        };
        let entries = [entry(item("i1", "1", QueueState::Ready))];
        let runner = paused_runner(false);
        let got = item_waits(&entries, &[Some(paused)], Some(&runner), &[], at).remove(0);
        assert!(matches!(
            got,
            Some(Wait::Resource(ResourceWait::QueuePaused {
                until: Some(_),
                ..
            }))
        ));
    }

    /// runkon has no wait for an item it works on. One whose ticket check goes on still shows
    /// what holds it after the check.
    #[test]
    fn an_item_in_its_check_shows_what_comes_after_it() {
        let checking = |n: &str| {
            entry(with_check(
                held_item(n, QueueState::Pending),
                CheckState::Checking,
            ))
        };
        assert_eq!(runkon_wait(&checking("1"), Some(&running()), &[]), None);
        let mut blocked = checking("2");
        blocked.waiting_on = vec![WaitingOn {
            ticket_id: Some("tb".into()),
            repo_slug: "beta".into(),
            source_id: "5".into(),
            title: "blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        let waits_of = |e: StatusEntry, runner: &RunnerStatus| {
            waits(&[e], runner).pop().map(|(_, wait)| match wait {
                Wait::Resource(wait) => wait,
                Wait::Person(p) => panic!("waits on a person: {p:?}"),
            })
        };
        assert_eq!(waits_of(checking("1"), &running()), None);
        assert_eq!(
            waits_of(blocked, &paused_runner(false)),
            Some(ResourceWait::Blocker {
                tickets: vec!["beta#5".into()]
            })
        );
        assert!(matches!(
            waits_of(checking("1"), &paused_runner(false)),
            Some(ResourceWait::QueuePaused { .. })
        ));
        assert_eq!(
            waits_of(checking("1"), &RunnerStatus::default()),
            Some(ResourceWait::RunnerStopped)
        );
    }

    #[test]
    fn a_running_item_whose_run_hit_the_usage_limit_waits_for_the_reset() {
        let limit = ResourceWait::Usage {
            resets_at: "2026-12-16T13:00:00Z".into(),
        };
        let entries = [
            entry(item("run", "1", QueueState::Running)),
            entry(item("merge", "2", QueueState::Merging)),
            entry(item("gated", "3", QueueState::Gated)),
        ];
        let limits = [
            Some(limit.clone()),
            Some(limit.clone()),
            Some(limit.clone()),
        ];
        let got = waits_with(&entries, Some(&running()), &limits);
        assert_eq!(
            got,
            [
                ("run".to_string(), Wait::Resource(limit.clone())),
                ("merge".to_string(), Wait::Resource(limit)),
            ]
        );
    }

    #[test]
    fn a_held_merging_item_waits_for_the_merge_ahead_of_it() {
        let ahead = item("ahead", "9", QueueState::Merging);
        let mut held = entry(item("held", "5", QueueState::Merging));
        held.waiting_for_merge = Some(WaitingForMerge {
            answered_step: Some("human_review".into()),
            pr_number: Some(77),
            ..WaitingForMerge::from(&ahead)
        });
        // The merge wins over a usage limit on its own run.
        let limits = [
            None,
            Some(ResourceWait::Usage {
                resets_at: "2026-12-16T13:00:00Z".into(),
            }),
        ];
        let got = waits_with(&[entry(ahead), held], Some(&running()), &limits);
        assert_eq!(
            got,
            [(
                "held".to_string(),
                Wait::Resource(ResourceWait::Merge {
                    ticket: "alpha#9".into(),
                    pr: Some(77)
                })
            )]
        );
    }

    #[test]
    fn a_person_request_wins_over_any_resource_wait() {
        let mut e = entry(item("i1", "1", QueueState::Gated));
        e.waiting_for_slot = Some(answered_slot());
        let request = person_request(&e.item, Some(&gate()), None, None, now()).unwrap();
        e.person_request = Some(request.clone());
        assert_eq!(
            waits(&[e], &RunnerStatus::default()),
            [("i1".to_string(), Wait::Person(request))]
        );
    }

    #[test]
    fn a_failed_runner_lookup_gives_no_runner_wait() {
        let mut blocked = entry(item("b", "3", QueueState::Pending));
        blocked.waiting_on = vec![WaitingOn {
            ticket_id: Some("tb".into()),
            repo_slug: "beta".into(),
            source_id: "5".into(),
            title: "blocker".into(),
            base_branch: "main".into(),
            reason: REASON_NOT_MERGED.into(),
            origin: ORIGIN_DECLARED.into(),
        }];
        let entries = [
            entry(item("r", "1", QueueState::Ready)),
            entry(item("p", "2", QueueState::Pending)),
            blocked,
        ];
        // Only the wait that doesn't depend on the runner is left.
        assert_eq!(
            waits_with(&entries, None, &[]),
            [(
                "b".to_string(),
                Wait::Resource(ResourceWait::Blocker {
                    tickets: vec!["beta#5".into()]
                })
            )]
        );
    }

    #[test]
    fn running_and_finished_items_wait_on_nothing() {
        let entries: Vec<_> = [
            QueueState::Running,
            QueueState::Gated,
            QueueState::Approved,
            QueueState::Merging,
            QueueState::Merged,
            QueueState::Closed,
            QueueState::Cancelled,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, state)| entry(item(&format!("i{i}"), &i.to_string(), state)))
        .collect();
        assert!(waits(&entries, &running()).is_empty());
        assert!(waits(&entries, &RunnerStatus::default()).is_empty());
    }

    #[test]
    fn a_person_request_is_the_wait() {
        let mut e = entry(parked("i1", "1", ParkedFrom::Run));
        e.person_request = request(&e.item);
        let got = waits(&[e.clone()], &running());
        assert_eq!(
            got,
            [("i1".to_string(), Wait::Person(e.person_request.unwrap()))]
        );
    }

    /// A queue of `alpha#1` gated at a plan gate after `show-plan-decisions`, and `alpha#2`
    /// pending with nothing in its way.
    fn plan_gate_db() -> (Connection, Config) {
        use crate::test_helpers::{create_test_conn, insert_test_repo, make_ticket};
        use crate::tickets::TicketSyncer;
        let conn = create_test_conn();
        let config = Config::default();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/item-wait-alpha");
        let syncer = TicketSyncer::new(&conn);
        let tickets: Vec<_> = ["1", "2"]
            .iter()
            .map(|n| {
                syncer.upsert_tickets("r1", &[make_ticket(n, "t")]).unwrap();
                syncer.get_by_source_id("r1", n).unwrap()
            })
            .collect();
        let repo = crate::queue::find_repo(&conn, &config, "alpha").unwrap();
        crate::queue::add_items(&conn, &repo, &tickets, "main", "my-ticket-flow").unwrap();

        crate::test_helpers::insert_test_wf_run(&conn, "run1", "my-ticket-flow", "waiting", None);
        conn.execute_batch(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, ended_at) \
             VALUES ('p', 'run1', 'show-plan-decisions', 'actor', 0, 'completed', \
                     '2026-12-16T10:00:00Z', '2026-12-16T10:01:00Z'); \
             INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
             VALUES ('g', 'run1', 'human_review', 'gate', 1, 'waiting', \
                     '2026-12-16T10:01:00Z', 'human_review');",
        )
        .unwrap();
        let one = crate::queue::resolve_item(&conn, "alpha#1").unwrap();
        crate::queue::set_run(&conn, &one.id, "run1").unwrap();
        crate::queue::set_state(&conn, &one.id, QueueState::Gated, None).unwrap();
        (conn, config)
    }

    fn is_plan(wait: &Wait) -> bool {
        matches!(wait, Wait::Person(p) if p.kind == PersonRequestKind::PlanDecisions)
    }

    #[test]
    fn the_source_classifies_gates_from_the_database() {
        let (conn, config) = plan_gate_db();
        let entries = snapshot(&conn, &config).unwrap();
        let one = &entries[0];
        assert_eq!(one.item.label(), "alpha#1");
        let r = one.person_request.as_ref().unwrap();
        assert_eq!(r.kind, PersonRequestKind::PlanDecisions);
        assert_eq!(r.asker, Some(Subject::Run { id: "run1".into() }));
        assert!(one.needs_person());

        let got = item_waits(&entries, &[], Some(&running()), &[], now());
        let two = crate::queue::resolve_item(&conn, "alpha#2").unwrap();
        assert_eq!(got.len(), 2);
        assert!(is_plan(got[0].as_ref().unwrap()));
        assert_eq!(
            got[1],
            Some(Wait::Resource(ResourceWait::InLine { position: 1 }))
        );

        // With no runner the ready item waits for one. The snapshot's own waits say so, and the
        // source reads them.
        assert!(is_plan(one.wait.as_ref().unwrap()));
        assert_eq!(
            entries[1].wait,
            Some(Wait::Resource(ResourceWait::RunnerStopped))
        );
        let waits = QueueItemSource::new(&config).waits(&conn).unwrap();
        assert_eq!(waits.len(), 2);
        assert_eq!(
            waits[0].0,
            Subject::QueueItem {
                id: one.item.id.clone()
            }
        );
        assert!(is_plan(&waits[0].1));
        assert_eq!(
            waits[1],
            (
                Subject::QueueItem { id: two.id },
                Wait::Resource(ResourceWait::RunnerStopped)
            )
        );
        for (entry, (subject, wait)) in entries.iter().zip(&waits) {
            assert_eq!(
                *subject,
                Subject::QueueItem {
                    id: entry.item.id.clone()
                }
            );
            assert_eq!(entry.wait.as_ref(), Some(wait));
        }
    }

    #[test]
    fn a_status_entry_derives_needs_person_from_its_request() {
        let failed = parked("i1", "1", ParkedFrom::Run);
        let mut e = entry(failed.clone());
        // The entry's own request is the only source: none, no person.
        assert!(!e.needs_person());
        assert_eq!(e.needs_person_reason(), None);
        e.person_request = request(&failed);
        assert!(e.needs_person());
        assert_eq!(
            e.needs_person_reason(),
            Some(crate::queue::NeedsPerson::Failure)
        );
        // A claim holds the request off, as `PersonRequest::needs_person` says.
        let mut fixing = parked("i2", "2", ParkedFrom::Run);
        fixing.being_fixed = Some(BeingFixed {
            note: "on it".into(),
            since: "2026-12-16T11:00:00Z".into(),
            until: "2099-01-01T00:00:00Z".into(),
        });
        let mut e = entry(fixing.clone());
        e.person_request = person_request(&fixing, None, None, None, now());
        assert!(e.person_request.is_some());
        assert!(!e.needs_person());
    }
}
