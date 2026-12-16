//! Queue items as a [`WaitSource`] (#3924, part 2 of #3922).
//!
//! Each unfinished queue item waits on at most one thing. [`person_request`] works out the
//! request a person has to answer, from the open gate (which always wins) or the item's park
//! ([`park_kind_at`]). An item with no request may wait on a resource ([`resource_wait`]): a
//! blocker, a merge, a runner slot, the runner itself, or the items ahead of it.
//!
//! [`NeedsPerson`](super::NeedsPerson), [`QueueWaitCause`](super::QueueWaitCause) and the colours
//! of `queue status` derive from the person request, so they agree with this source.

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::parking::{park_kind_at, ParkKind};
use super::readiness::{snapshot, StatusEntry};
use super::retry::RetryPlan;
use super::runner::{runner_status, RunnerStatus};
use super::{QueueItem, QueueState};
use crate::config::Config;
use crate::error::Result;
use crate::waits::{
    ActionKind, Claim, Claimant, PersonRequest, PersonRequestKind, RequestAction, ResourceWait,
    Subject, Wait, WaitSource,
};
use crate::workflow::WaitGateSummary;

/// The request a person has to answer for `item` at `now`, or `None` when it only waits.
///
/// An open person gate (`waiting_gate`) comes first, with the kind `gate_kind` from
/// [`crate::waits::classify_waiting_gate`] (plain [`PersonRequestKind::Gate`] when not given).
/// Then the park: a sign-off, a failure (with the retry options from `retry`), a failure that is
/// being fixed (a `Failed` request with a [`Claim`], which needs no person until the mark runs
/// out), already fixed, or not ready. A dependency park and every other state give `None`.
pub(crate) fn person_request(
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    gate_kind: Option<PersonRequestKind>,
    retry: Option<&RetryPlan>,
    now: DateTime<Utc>,
) -> Option<PersonRequest> {
    let subject = Subject::QueueItem {
        id: item.id.clone(),
    };
    if let Some(gate) = waiting_gate {
        let kind = gate_kind.unwrap_or(PersonRequestKind::Gate);
        return Some(PersonRequest {
            asks: kind.asks(),
            kind,
            subject,
            asker: Some(Subject::Run {
                id: gate.run_id.clone(),
            }),
            since: gate
                .waiting_since
                .clone()
                .unwrap_or_else(|| item.updated_at.clone()),
            actions: gate_actions(gate),
            claim: None,
        });
    }
    let label = item.label();
    let (kind, actions, claim) = match park_kind_at(item, now)? {
        ParkKind::SignOff => (
            PersonRequestKind::MergeSignOff { criteria_count: 0 },
            vec![RequestAction {
                action: ActionKind::Approve,
                does: format!(
                    "Signs off the PR, so the queue merges it: `conductor queue approve {label}`."
                ),
            }],
            None,
        ),
        ParkKind::Failed => (PersonRequestKind::Failed, retry_actions(retry), None),
        ParkKind::BeingFixed => {
            let claim = item.being_fixed.as_ref().map(|bf| Claim {
                // `queue fixing` doesn't record who set the mark.
                by: Claimant::Person { name: None },
                note: Some(bf.note.clone()),
                since: bf.since.clone(),
                until: Some(bf.until.clone()),
            });
            (PersonRequestKind::Failed, retry_actions(retry), claim)
        }
        ParkKind::AlreadyFixed => (
            PersonRequestKind::AlreadyFixed,
            vec![
                RequestAction {
                    action: ActionKind::CloseAsFixed,
                    does: format!(
                        "Closes the ticket as already fixed: \
                         `conductor queue retry {label} --close-as-fixed`."
                    ),
                },
                RequestAction {
                    action: ActionKind::Retry {
                        options: vec![super::RetryAction::StartOver.as_str().to_string()],
                    },
                    does: format!("Starts the ticket over: `conductor queue retry {label}`."),
                },
            ],
            None,
        ),
        ParkKind::NotReady => (
            PersonRequestKind::NotReady,
            vec![
                RequestAction {
                    action: ActionKind::AnswerOnTicket {
                        url: item.ticket_url.clone(),
                    },
                    does: "Answer the check's questions on the ticket; an edit or comment \
                           checks it again."
                        .to_string(),
                },
                RequestAction {
                    action: ActionKind::StartAnyway,
                    does: format!(
                        "Starts the ticket without the check: `conductor queue approve {label}`."
                    ),
                },
            ],
            None,
        ),
        ParkKind::Waiting => return None,
    };
    Some(PersonRequest {
        asks: kind.asks(),
        kind,
        subject,
        asker: None,
        since: item.updated_at.clone(),
        actions,
        claim,
    })
}

/// Approve or reject an open gate.
fn gate_actions(gate: &WaitGateSummary) -> Vec<RequestAction> {
    vec![
        RequestAction {
            action: ActionKind::Approve,
            does: format!(
                "Approves the gate, so the run goes on: `{}`.",
                gate.approve_command()
            ),
        },
        RequestAction {
            action: ActionKind::Reject,
            does: format!(
                "Rejects the gate, which fails the run unless the gate continues on a rejection: \
                 `conductor workflow gate-reject {} --step-id {}`.",
                gate.run_id, gate.step_id
            ),
        },
    ]
}

/// A retry with the plan's options, the recommended one first. No plan, no action.
fn retry_actions(retry: Option<&RetryPlan>) -> Vec<RequestAction> {
    let Some(plan) = retry else {
        return Vec::new();
    };
    let Some(recommended) = plan.recommended() else {
        return Vec::new();
    };
    vec![RequestAction {
        action: ActionKind::Retry {
            options: plan
                .options
                .iter()
                .map(|o| o.action.as_str().to_string())
                .collect(),
        },
        does: recommended.description.clone(),
    }]
}

/// The runner can't start the item: none is running, or it was asked to stop.
fn runner_stopped(runner: &RunnerStatus) -> bool {
    !runner.running || runner.stop_requested_at.is_some()
}

/// What `entry`, which has no person request, waits on at `now`. `entries` is the whole
/// snapshot (to name a dependency park's root and the PR of an item waited for) and `position`
/// the place an `InLine` wait gets. `None` when it waits on nothing: it is running, at a gate
/// conductor decides itself, finished, or a `pending` item waiting for its check.
pub(crate) fn resource_wait(
    entry: &StatusEntry,
    entries: &[StatusEntry],
    runner: &RunnerStatus,
    position: u32,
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
    if item.state == QueueState::Pending && !entry.waiting_on.is_empty() {
        return Some(ResourceWait::Blocker {
            tickets: entry
                .waiting_on
                .iter()
                .map(|w| format!("{}#{}", w.repo_slug, w.source_id))
                .collect(),
        });
    }
    if let Some(after) = &entry.waiting_after {
        let pr = entries
            .iter()
            .find(|e| e.item.id == after.item_id)
            .and_then(|e| e.item.pr_number)
            .and_then(|n| u64::try_from(n).ok());
        return Some(ResourceWait::Merge {
            ticket: after.label(),
            pr,
        });
    }
    if let Some(merge) = &entry.waiting_for_merge {
        return Some(ResourceWait::Merge {
            ticket: format!("{}#{}", merge.repo_slug, merge.source_id),
            pr: merge.pr_number.and_then(|n| u64::try_from(n).ok()),
        });
    }
    if item.state == QueueState::Gated {
        if let Some(slot) = &entry.waiting_for_slot {
            return Some(ResourceWait::Slot {
                after_step: slot.step_name.clone(),
            });
        }
    }
    let left_to_run = matches!(item.state, QueueState::Pending | QueueState::Ready);
    if left_to_run && runner_stopped(runner) {
        return Some(ResourceWait::RunnerStopped);
    }
    if item.state == QueueState::Ready {
        return Some(ResourceWait::InLine { position });
    }
    None
}

/// The wait of every entry, in queue order. An entry with a person request waits on a person;
/// any other on the resource [`resource_wait`] gives, if any. `InLine` positions count the
/// runnable items in run order, 1 = next.
pub(crate) fn item_waits(
    entries: &[StatusEntry],
    runner: &RunnerStatus,
    now: DateTime<Utc>,
) -> Vec<(Subject, Wait)> {
    let mut next = 1;
    let mut out = Vec::new();
    for entry in entries {
        let subject = Subject::QueueItem {
            id: entry.item.id.clone(),
        };
        let wait = match &entry.person_request {
            Some(request) => Wait::Person(request.clone()),
            None => match resource_wait(entry, entries, runner, next, now) {
                Some(wait) => {
                    if matches!(wait, ResourceWait::InLine { .. }) {
                        next += 1;
                    }
                    Wait::Resource(wait)
                }
                None => continue,
            },
        };
        out.push((subject, wait));
    }
    out
}

/// Queue items as a [`WaitSource`]. Reads the database only ([`snapshot`]): it never asks
/// GitHub and writes nothing, so it is cheap to poll.
pub struct QueueItemSource<'a> {
    config: &'a Config,
}

impl<'a> QueueItemSource<'a> {
    pub fn new(config: &'a Config) -> Self {
        Self { config }
    }
}

impl WaitSource for QueueItemSource<'_> {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let entries = snapshot(conn, self.config)?;
        let runner = runner_status(conn, self.config)?;
        Ok(item_waits(&entries, &runner, Utc::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::readiness::{WaitingForMerge, WaitingOn, ORIGIN_DECLARED, REASON_NOT_MERGED};
    use crate::queue::{
        AlreadyFixed, BeingFixed, ItemCheck, ParkedFrom, QueueStatusAfter, RetryAction,
        RetryOption, SignOff, WaitingForSlot,
    };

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
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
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
            waiting_gate: None,
            waiting_for_merge: None,
            waiting_for_slot: None,
            retry: None,
            waiting_after: None,
            person_request: None,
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

    fn plan() -> RetryPlan {
        RetryPlan {
            options: vec![
                RetryOption {
                    action: RetryAction::Resume,
                    from_step: Some("verify".into()),
                    description: "Resume from verify.".into(),
                },
                RetryOption {
                    action: RetryAction::StartOver,
                    from_step: None,
                    description: "Start over.".into(),
                },
            ],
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
            check: Some(held_check()),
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

    fn held_check() -> ItemCheck {
        ItemCheck {
            state: crate::queue::CheckState::Held,
            note: None,
            run_id: None,
            fingerprint: None,
            verdict: None,
            questions: None,
            checked_at: None,
        }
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

    fn waits(entries: &[StatusEntry], runner: &RunnerStatus) -> Vec<(String, Wait)> {
        item_waits(entries, runner, now())
            .into_iter()
            .map(|(s, w)| match s {
                Subject::QueueItem { id } => (id, w),
                other => panic!("not a queue item: {other:?}"),
            })
            .collect()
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
            ticket_id: "tb".into(),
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
    fn an_answered_gate_waits_for_a_slot() {
        let mut e = entry(item("i1", "1", QueueState::Gated));
        e.waiting_for_slot = Some(WaitingForSlot {
            run_id: "run1".into(),
            step_name: "human_review".into(),
            answered_at: "2026-12-16T11:00:00Z".into(),
        });
        assert_eq!(
            resource(&[e], &running(), "i1"),
            Some(ResourceWait::Slot {
                after_step: "human_review".into()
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

        let got = item_waits(&entries, &running(), Utc::now());
        let two = crate::queue::resolve_item(&conn, "alpha#2").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0].0,
            Subject::QueueItem {
                id: one.item.id.clone()
            }
        );
        assert!(is_plan(&got[0].1));
        assert_eq!(
            got[1],
            (
                Subject::QueueItem { id: two.id },
                Wait::Resource(ResourceWait::InLine { position: 1 })
            )
        );

        // With no runner the ready item waits for one.
        let waits = QueueItemSource::new(&config).waits(&conn).unwrap();
        assert_eq!(waits.len(), 2);
        assert!(is_plan(&waits[0].1));
        assert_eq!(waits[1].1, Wait::Resource(ResourceWait::RunnerStopped));
    }
}
