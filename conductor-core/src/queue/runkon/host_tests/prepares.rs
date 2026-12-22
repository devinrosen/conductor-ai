//! Preparing approved PRs off the merge lane (#4217): `prepare-merge` in the `prepare` phase,
//! with an agent place per agent step, and `merge-prepared` alone in the merge lane.

use runkon_pool::PoolKey;

use super::*;
use crate::queue::runner::{
    MERGE_PREPARED_WORKFLOW, PREPARED_OUTCOME_STEP, PREPARE_AGAIN_MARKER, PREPARE_WORKFLOW,
};

impl Fixture {
    /// Give alpha `prepare-merge` and `merge-prepared`, before anything asks whether it has them.
    fn splits(&self) {
        let dir = self.alpha_dir.path().join(".conductor/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("prepare-merge.wf"),
            "workflow prepare-merge {\n  meta {\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  inputs {\n    \
             sign_off default = \"false\"\n  }\n  script check {\n    run = \"true.sh\"\n  \
             }\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("merge-prepared.wf"),
            "workflow merge-prepared {\n  meta {\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  script \
             prepared-outcome {\n    run = \"true.sh\"\n  }\n}\n",
        )
        .unwrap();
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
    fn sends_back(&self, n: usize) {
        self.completes_with_outcome(
            n,
            &format!("[\"{PREPARE_AGAIN_MARKER}\"]"),
            r#"{"prepare_again":"true","reason":"base_moved","files":"src/a.rs"}"#,
        );
    }

    /// Item `n`'s `merge-prepared` run completes with `markers` and `output` stored by its outcome
    /// step.
    fn completes_with_outcome(&self, n: usize, markers: &str, output: &str) {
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
        self.settle();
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
