//! Preparing approved PRs off the merge lane (#4217): `prepare-merge` in the `prepare` phase,
//! with an agent place per agent step, and `merge-prepared` alone in the merge lane.

use runkon_pool::PoolKey;
use runkon_queue::QueueHost as _;

use super::*;
use crate::queue::runkon::item::RUN_PHASE;
use crate::queue::runner::{
    MERGE_PREPARED_WORKFLOW, PREPARED_OUTCOME_STEP, PREPARE_AGAIN_MARKER, PREPARE_WORKFLOW,
    SENT_BACK_INPUT,
};
use crate::queue::test_support::NoClose;
use crate::queue::{clear_hold, hold_item, needs_person, retry_item, RetryRequest};

/// Why [`Fixture::sends_back`] sends a PR back, as the item keeps it.
const BASE_MOVED: &str =
    "merge-prepared sent it back to prepare-merge: base_moved (files: src/a.rs)";

/// Give the checkout at `checkout` `prepare-merge` and `merge-prepared`.
pub(super) fn write_split(checkout: &Path) {
    write_prepare_merge_in(checkout, "\n    sent_back default = \"\"");
    let dir = checkout.join(".conductor/workflows");
    std::fs::write(
        dir.join("merge-prepared.wf"),
        "workflow merge-prepared {\n  meta {\n    description = \"test\"\n    \
         trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  script \
         prepared-outcome {\n    run = \"true.sh\"\n  }\n}\n",
    )
    .unwrap();
}

/// The `prepare-merge` of the checkout at `checkout`, with `more` inputs after `sign_off`.
fn write_prepare_merge_in(checkout: &Path, more: &str) {
    let dir = checkout.join(".conductor/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("prepare-merge.wf"),
        format!(
            "workflow prepare-merge {{\n  meta {{\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  inputs {{\n    \
             sign_off default = \"false\"{more}\n  }}\n  script check {{\n    \
             run = \"true.sh\"\n  }}\n}}\n"
        ),
    )
    .unwrap();
}

impl Fixture {
    /// Give alpha `prepare-merge` and `merge-prepared`, before anything asks whether it has them.
    fn splits(&self) {
        write_split(self.alpha_dir.path());
    }

    /// Alpha's `prepare-merge`, with `more` inputs after `sign_off`.
    fn write_prepare_merge(&self, more: &str) {
        write_prepare_merge_in(self.alpha_dir.path(), more);
    }

    /// Alpha with the split, tickets 1 to `n` queued, places for `slots` agent runs.
    pub(super) fn split(slots: u32, n: usize) -> Self {
        let mut config = counting_config();
        config.queue.max_concurrent = slots;
        let f = Self::build(config);
        f.splits();
        for i in 1..=n {
            f.add("alpha", &i.to_string(), "main", None);
        }
        f
    }

    pub(super) fn prepare_run_of(&self, n: usize) -> String {
        self.item(n).prepare_run_id.unwrap()
    }

    /// The ids of the runs and items with a place in a pool whose name starts with `prefix`.
    fn holders_in(&self, prefix: &str) -> Vec<String> {
        let pools = self.pools.status(self.now.get()).unwrap();
        pools
            .iter()
            .filter(|pool| pool.pool.as_str().starts_with(prefix))
            .flat_map(|pool| &pool.places)
            .map(|p| p.holder.id().to_string())
            .collect()
    }

    /// Item `n`'s ticket run ends approved and its `prepare-merge` starts.
    pub(super) fn to_preparing(&self, n: usize) -> String {
        self.settle();
        self.finish_approved(n);
        self.settle();
        assert_eq!(self.state(n), QueueState::Preparing, "{:?}", self.item(n));
        self.prepare_run_of(n)
    }

    /// Item `n`'s `prepare-merge` run completes.
    pub(super) fn finish_prepare(&self, n: usize) {
        self.set_run_status(&self.prepare_run_of(n), "completed");
        self.settle();
    }

    /// Item `n`'s `merge-prepared` run completes, sending the PR back to `prepare-merge`.
    pub(super) fn sends_back(&self, n: usize) {
        self.completes_with_outcome(
            n,
            &format!("[\"{PREPARE_AGAIN_MARKER}\"]"),
            r#"{"prepare_again":"true","reason":"base_moved","files":"src/a.rs"}"#,
        );
    }

    /// Item `n`'s `merge-prepared` run completes with `markers` and `output` stored by its outcome
    /// step.
    fn completes_with_outcome(&self, n: usize, markers: &str, output: &str) {
        self.end_with_outcome(n, markers, output);
        self.settle();
    }

    /// [`Self::completes_with_outcome`] before the runner has seen it.
    fn end_with_outcome(&self, n: usize, markers: &str, output: &str) {
        let run = self.merge_run_of(n);
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, markers_out, structured_output) \
                 VALUES (?1, ?2, ?3, 'script', 'completed', 0, '2026-01-01T00:00:00Z', 0, ?4, \
                 ?5)",
                rusqlite::params![
                    format!("{run}-outcome"),
                    run,
                    PREPARED_OUTCOME_STEP,
                    markers,
                    output,
                ],
            )
            .unwrap();
        self.set_run_status(&run, "completed");
    }

    /// The records the `nth` `prepare-merge` run was started with.
    fn sent_back_input(&self, nth: usize) -> Option<Vec<serde_json::Value>> {
        let launches = self.launches_of(PREPARE_WORKFLOW);
        let input = launches[nth].inputs.get(SENT_BACK_INPUT)?;
        Some(serde_json::from_str(input).unwrap())
    }

    /// Log each write of item `n` from now on, by any connection: the phase it is stored in, and
    /// `parked` for a park.
    fn log_writes(&self, n: usize) {
        let id = self.item(n).id;
        self.conn
            .execute_batch(&format!(
                "CREATE TABLE test_writes (what TEXT);
                 CREATE TRIGGER test_item_writes AFTER UPDATE ON runkon_queue_items
                 WHEN NEW.id = '{id}'
                 BEGIN INSERT INTO test_writes VALUES (NEW.phase_name); END;
                 CREATE TRIGGER test_park_writes AFTER INSERT ON runkon_queue_parks
                 WHEN NEW.item_id = '{id}'
                 BEGIN INSERT INTO test_writes VALUES ('parked'); END;"
            ))
            .unwrap();
    }

    /// What [`Self::log_writes`] logged, with repeats left out.
    fn logged_writes(&self) -> Vec<String> {
        let mut stmt = self
            .conn
            .prepare("SELECT what FROM test_writes ORDER BY rowid")
            .unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        let mut writes: Vec<String> = rows.map(|r| r.unwrap()).collect();
        writes.dedup();
        writes
    }

    /// Poll until all is done that follows a run's end, and read item `n` after each poll: it is
    /// never parked and never needs a person.
    fn polls_without_a_person(&self, n: usize) {
        for _ in 0..10 {
            self.poll();
            let item = self.item(n);
            assert_ne!(item.state, QueueState::Parked, "{item:?}");
            assert!(!needs_person(&item, None), "{item:?}");
        }
    }
}

#[test]
fn approved_prs_prepare_at_once_with_agent_places_and_no_merge_lane() {
    let f = Fixture::split(2, 2);
    f.settle();
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_eq!(f.state(2), QueueState::Preparing);
    let prepares = f.launches_of(PREPARE_WORKFLOW);
    assert_eq!(prepares.len(), 2);
    assert_eq!(prepares[0].inputs.get("sign_off"), None);
    // Both hold agent places at once, and neither holds the merge lane.
    let agents = f.holders_in(AGENT_POOL);
    assert_eq!(agents.len(), 2, "{agents:?}");
    assert!(f.holders_in("merge:").is_empty());
    assert!(f.launches_of(MERGE_PREPARED_WORKFLOW).is_empty());
    assert!(f.merges().is_empty());

    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    assert_eq!(f.launches_of(MERGE_PREPARED_WORKFLOW).len(), 1);
    assert_eq!(f.holders_in("merge:alpha/main").len(), 1);
    assert_eq!(f.state(2), QueueState::Preparing);

    // Prepared while the lane is taken: it waits for its turn.
    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Prepared);
    assert_eq!(f.launches_of(MERGE_PREPARED_WORKFLOW).len(), 1);

    f.finish_merge(1);
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging);
    f.finish_merge(2);
    // The one-run merge never ran.
    assert!(f.merges().is_empty());
    assert!(f.item(2).prepare_run_id.is_some());
}

#[test]
fn an_item_gated_in_prepare_waits_while_another_merges() {
    let f = Fixture::split(2, 2);
    let prepare = f.to_preparing(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    let other = f.to_preparing(2);
    f.open_gate(&other);
    f.settle();
    assert_eq!(f.state(2), QueueState::Gated);
    assert_eq!(f.state(1), QueueState::Merging);
    assert_ne!(prepare, other);

    f.answer_gate(&other);
    f.settle();
    assert_eq!(f.state(2), QueueState::Preparing);
    f.finish_merge(1);
}

#[test]
fn merge_prepared_sends_a_pr_back_to_prepare_without_asking_anyone() {
    let f = Fixture::split(2, 2);
    let first = f.to_preparing(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    // Item 2 failed, and a person retries it once item 1 has merged.
    f.run_fails(2, "error[E0308]");
    f.retry_after(2, RetryOption::RunPhaseAgain, 1);
    f.settle();
    assert_eq!(f.state(2), QueueState::Pending);

    f.sends_back(1);
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Preparing, "{item:?}");
    assert_ne!(item.prepare_run_id.as_deref(), Some(first.as_str()));
    assert_eq!(item.merge_run_id, None);
    assert_eq!(item.parked_reason, None);
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 2);
    assert_eq!(f.park_notices(1), 0);
    assert!(f.holders_in("merge:").is_empty());
    // The send-back isn't a park that ends item 2's wait.
    assert_eq!(f.state(2), QueueState::Pending);
    assert!(f.item(2).after.is_some());

    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.finish_merge(1);
    f.settle();
    assert_ne!(f.state(2), QueueState::Parked);
}

#[test]
fn a_pr_sent_back_again_and_again_parks_for_a_person() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    for _ in 0..3 {
        f.finish_prepare(1);
        assert_eq!(f.state(1), QueueState::Merging);
        f.sends_back(1);
        assert_eq!(f.state(1), QueueState::Preparing);
    }
    f.finish_prepare(1);
    f.sends_back(1);
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(f.reason(1).contains("sent back 3 times"), "{}", f.reason(1));
    assert_eq!(f.park_notices(1), 1);
}

/// A `prepare-merge` that a conflict ended completes without a record (#4628), so
/// `merge-prepared`'s read-prepared says `conflict`, with no files. The PR is prepared again
/// without a person, each time counted toward the limit on send-backs, and its `sent_back` entry
/// names the conflict.
#[test]
fn a_pr_that_starts_to_conflict_while_preparing_is_prepared_again_within_the_limit() {
    const CONFLICT: &str = "merge-prepared sent it back to prepare-merge: conflict";
    let conflict = |f: &Fixture| {
        f.completes_with_outcome(
            1,
            &format!("[\"{PREPARE_AGAIN_MARKER}\"]"),
            r#"{"prepare_again":"true","reason":"conflict","files":""}"#,
        );
    };
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    for round in 1..=3 {
        f.finish_prepare(1);
        assert_eq!(f.state(1), QueueState::Merging);
        conflict(&f);
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Preparing, "{item:?}");
        assert_eq!(item.parked_reason, None);
        assert!(!needs_person(&item, None), "{item:?}");
        assert_eq!(item.send_backs.len(), round);
        let sent_back = f.sent_back_input(round).unwrap();
        assert_eq!(sent_back.len(), round);
        let last = &sent_back[round - 1];
        assert_eq!(last["from"], "merge");
        assert_eq!(last["kind"], "conflict");
        assert_eq!(last["text"], CONFLICT);
        assert_eq!(last["files"], serde_json::json!([]));
    }
    assert_eq!(f.park_notices(1), 0);
    f.finish_prepare(1);
    conflict(&f);
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(f.reason(1).contains("sent back 3 times"), "{}", f.reason(1));
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn an_unreadable_outcome_is_not_taken_for_a_merge() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    f.finish_prepare(1);
    f.completes_with_outcome(1, "[\"prepare_again\"", "{not json");
    // Neither merged nor sent back: it is asked again at the next poll.
    assert_eq!(f.state(1), QueueState::Merging);
    assert_ne!(f.state(1), QueueState::Merged);
}

#[test]
fn a_failed_merge_prepared_run_parks_the_item() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    f.finish_prepare(1);
    let merge = f.merge_run_of(1);
    f.fail_step(&merge, "merge", "the PR has conflicts", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));
    assert_eq!(f.park_notices(1), 1);
    assert!(f.holders_in("merge:").is_empty());
}

#[test]
fn a_failed_prepare_merge_run_parks_and_its_retry_prepares_again() {
    let f = Fixture::split(1, 1);
    let first = f.to_preparing(1);
    f.fail_step(&first, "check", "tests failed", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));
    assert!(f.launches_of(MERGE_PREPARED_WORKFLOW).is_empty());

    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_ne!(f.prepare_run_of(1), first);
}

#[test]
fn a_repo_without_merge_prepared_merges_in_one_run() {
    let f = Fixture::new(1);
    f.to_merging(1);
    assert_eq!(f.merges().len(), 1);
    assert!(f.launches_of(PREPARE_WORKFLOW).is_empty());
    assert_eq!(f.item(1).prepare_run_id, None);
    let lane = PoolKey::new("merge:alpha/main");
    assert_eq!(f.holders_in(lane.as_str()).len(), 1);
    f.finish_merge(1);
}

/// Both ways back to prepare (#4351): `merge-prepared` sends it, then the base check of a
/// `prepared` item does. The triggers see every write of the item, so also one that a later write
/// of the same poll undoes.
#[test]
fn a_pr_sent_back_is_never_seen_as_parked_or_as_needing_a_person() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.to_prepared(2);
    f.log_writes(1);

    f.end_with_outcome(
        1,
        &format!("[\"{PREPARE_AGAIN_MARKER}\"]"),
        r#"{"prepare_again":"true","reason":"conflict","files":"src/a.rs"}"#,
    );
    f.polls_without_a_person(1);
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_eq!(f.state(2), QueueState::Merging);
    assert_eq!(f.item(1).send_backs.len(), 1);

    f.set_run_status(&f.prepare_run_of(1), "completed");
    f.polls_without_a_person(1);
    assert_eq!(f.state(1), QueueState::Prepared);
    f.set_base_check(Some(CheckOutcome::Failed("the build fails".into())));
    f.set_run_status(&f.merge_run_of(2), "completed");
    f.polls_without_a_person(1);
    assert_eq!(f.state(1), QueueState::Preparing);
    let sent_back = f.item(1).send_backs;
    assert_eq!(sent_back.len(), 2);
    assert_eq!(sent_back[1].kind, "base_check_failed");

    assert_eq!(f.logged_writes(), ["merge", "prepare", "merge", "prepare"]);
    assert_eq!(f.notices(PARKED), 0);

    // The log does see a park.
    f.fail_step(&f.prepare_run_of(1), "check", "tests failed", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert!(f.logged_writes().contains(&"parked".to_string()));
}

#[test]
fn each_new_prepare_run_is_told_why_the_pr_was_sent_back() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    assert_eq!(f.sent_back_input(0), None, "nothing sent it back yet");
    f.finish_prepare(1);
    f.sends_back(1);
    let second = f.sent_back_input(1).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["from"], "merge");
    assert_eq!(second[0]["kind"], "not_prepared");
    assert_eq!(second[0]["text"], BASE_MOVED);
    assert_eq!(second[0]["files"], serde_json::json!(["src/a.rs"]));
    assert_eq!(second[0]["checks"], serde_json::json!([]));

    f.finish_prepare(1);
    f.completes_with_outcome(
        1,
        &format!("[\"{PREPARE_AGAIN_MARKER}\"]"),
        r#"{"prepare_again":"true","reason":"failed_after_base","checks":"unit, lint"}"#,
    );
    let third = f.sent_back_input(2).unwrap();
    assert_eq!(third.len(), 2);
    assert_eq!(third[0], second[0], "the oldest first");
    assert_eq!(third[1]["kind"], "failed_after_base");
    assert_eq!(
        third[1]["text"],
        "merge-prepared sent it back to prepare-merge: failed_after_base (failing: unit, lint)"
    );
    assert_eq!(third[1]["checks"], serde_json::json!(["unit", "lint"]));
}

#[test]
fn a_prepare_merge_without_the_sent_back_input_still_starts() {
    let f = Fixture::split(1, 0);
    f.write_prepare_merge("");
    f.add("alpha", "1", "main", None);
    f.to_preparing(1);
    f.finish_prepare(1);
    f.sends_back(1);
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 2);
    assert_eq!(f.sent_back_input(1), None);
    assert_eq!(f.item(1).send_backs.len(), 1);
}

#[test]
fn the_send_backs_survive_commands_and_a_persons_retry_starts_the_limit_over() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    f.sends_back(1);
    hold_item(&f.conn, "alpha#1", "alpha#2").unwrap();
    assert_eq!(f.item(1).send_backs.len(), 1);
    assert_eq!(f.counted_send_backs(1), 1, "a hold keeps the count");
    clear_hold(&f.conn, "alpha#1").unwrap();

    for _ in 0..3 {
        f.finish_prepare(1);
        f.sends_back(1);
    }
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked, "{item:?}");
    assert!(needs_person(&item, None));
    let reason = f.reason(1);
    assert!(reason.contains(BASE_MOVED), "{reason}");
    let action = "it was sent back 3 times in a row, so look at the PR, then retry it";
    assert!(reason.contains(action), "{reason}");

    retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(f.item(1).send_backs.len(), 4);
    assert_eq!(f.counted_send_backs(1), 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing);
    let told = f.launches_of(PREPARE_WORKFLOW).len() - 1;
    assert_eq!(f.sent_back_input(told).unwrap().len(), 4);

    f.finish_prepare(1);
    f.sends_back(1);
    assert_eq!(f.state(1), QueueState::Preparing, "the limit starts over");
    assert_eq!(f.counted_send_backs(1), 1);
}

#[test]
fn a_runner_restarted_after_a_send_back_prepares_the_pr_with_its_reason() {
    let mut f = Fixture::split(1, 1);
    f.to_preparing(1);
    f.finish_prepare(1);
    // The next prepare-merge can't start: usage refuses it.
    f.refuse_merge_usage();
    f.sends_back(1);
    assert_eq!(f.state(1), QueueState::Approved);

    f.restart();
    f.lift_usage_refusal();
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_eq!(f.sent_back_input(1).unwrap()[0]["text"], BASE_MOVED);
    assert_eq!(f.notices(PARKED), 0);
}

/// A runner before 0.45.0 parked the item to send it back, and stopped before it moved it on.
#[test]
fn a_prepare_again_park_from_before_the_upgrade_is_prepared_with_its_reason() {
    let mut f = Fixture::split(1, 1);
    f.to_preparing(1);
    f.finish_prepare(1);
    let merge = f.merge_run_of(1);
    f.set_run_status(&merge, "completed");
    let now = f.now.get();
    f.change(1, |item| {
        let reason = ParkReason::NeedsPerson {
            phase: Some("merge".into()),
            run_id: Some(merge.clone()),
            kind: "prepare_again".into(),
            message: BASE_MOVED.into(),
        };
        item.park(reason, now)?;
        Ok(Vec::new())
    });
    assert_eq!(f.state(1), QueueState::Parked);

    f.restart();
    f.settle();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Preparing, "{item:?}");
    assert_eq!(item.merge_run_id, None);
    assert_eq!(item.send_backs.len(), 1);
    assert_eq!(item.send_backs[0].run_id, Some(merge));
    assert_eq!(f.sent_back_input(1).unwrap()[0]["text"], BASE_MOVED);
    assert_eq!(f.notices(PARKED), 0);
}

/// What the host holds item `n`'s ticket run for at the start of a poll now, as the runner records
/// it for `queue status`: `None` when it lets the run start.
pub(super) fn start_hold(f: &Fixture, n: usize) -> Option<String> {
    let now = f.now.get();
    f.host.begin_poll(&f.conn, now).unwrap();
    let phases = f.host.phases();
    let phase = phases.get(&RUN_PHASE.into()).unwrap();
    match f.host.may_start(&f.raw(n), phase, now).unwrap() {
        runkon_queue::StartGate::NotYet { reason } => Some(reason),
        _ => None,
    }
}

/// A merge that waits at its gate in `prepare-merge` doesn't hold a `ready` item on its base:
/// its ticket run ended long ago (#4593).
#[test]
fn a_ready_item_starts_while_a_merge_waits_at_its_gate_in_prepare() {
    let f = Fixture::split(2, 1);
    let prepare = f.to_preparing(1);
    f.open_gate(&prepare);
    f.settle();
    assert_eq!(f.state(1), QueueState::Gated, "{:?}", f.item(1));

    f.add("alpha", "2", "main", None);
    // What `queue status` shows for item 2 is the reason the runner holds its start for.
    let held = start_hold(&f, 2);
    assert!(
        !held.as_deref().unwrap_or("").contains("run just ended"),
        "{held:?}"
    );
    f.settle();
    assert_eq!(f.state(2), QueueState::Running, "{:?}", f.item(2));
    assert_eq!(f.state(1), QueueState::Gated);
}

#[test]
fn a_ready_item_starts_while_two_merges_wait_at_their_gates() {
    let f = Fixture::split(3, 2);
    f.settle();
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    for n in [1, 2] {
        assert_eq!(f.state(n), QueueState::Preparing, "{:?}", f.item(n));
        f.open_gate(&f.prepare_run_of(n));
    }
    f.settle();
    assert_eq!(f.state(1), QueueState::Gated);
    assert_eq!(f.state(2), QueueState::Gated);

    f.add("alpha", "3", "main", None);
    let held = start_hold(&f, 3);
    assert!(
        !held.as_deref().unwrap_or("").contains("run just ended"),
        "{held:?}"
    );
    f.settle();
    assert_eq!(f.state(3), QueueState::Running, "{:?}", f.item(3));
}

/// A ticket run that has just ended, before the runner records it, still holds the next start on
/// its base for that poll.
#[test]
fn a_ready_item_waits_one_poll_for_a_ticket_run_that_just_ended() {
    let f = Fixture::split(2, 1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    f.add("alpha", "2", "main", None);
    f.finish_approved(1);

    let held = start_hold(&f, 2);
    assert!(
        held.as_deref()
            .is_some_and(|reason| reason.contains("alpha#1's run just ended")),
        "{held:?}"
    );
}
