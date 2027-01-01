//! An approved PR doesn't prepare while it conflicts with a PR ahead of it (#4587): who is ahead,
//! who never is, the wait in `queue status`, and the trial merges the runner remembers.

use super::prepares::write_split;
use super::*;
use crate::queue::display::waits_on;
use crate::queue::runner::PREPARE_WORKFLOW;
use crate::queue::{park_item, set_state, snapshot, status_json, RunnerStatus};
use crate::test_helpers::write_merge_def;
use crate::waits::{ResourceWait, Wait};

/// Every Jira ticket's PR into `main` is QA's to merge.
const HOLD_JIRA: &str = "[[queue.hold_merge]]\nsource_type = \"jira\"\nbase = \"main\"\n\
                         reason = \"QA merges it\"\n";

/// Every Jira ticket's PR into `main` is handed off to QA.
const HAND_OFF_JIRA: &str = "[[queue.finish_on_approve]]\nsource_type = \"jira\"\n\
                             base = \"main\"\nreason = \"QA merges it\"\n";

impl Fixture {
    /// Alpha with the split and tickets 1 to `n`, whose ticket runs all run, each PR with its own
    /// head `h<n>`. Nothing conflicts yet.
    fn with_heads(n: usize) -> Self {
        let f = Self::split(n as u32, n);
        f.settle();
        for i in 1..=n {
            f.set_head_of(&format!("alpha#{i}"), &format!("h{i}"));
        }
        f
    }

    /// The PR head of the item `label` is `sha`: its worktree is on a branch of its own, whose
    /// commit is `sha`.
    fn set_head_of(&self, label: &str, sha: &str) {
        let item = self.item_of(label);
        let worktree = item.worktree_id.expect("it has a worktree");
        let branch = format!("feat/{}", label.replace('#', "-"));
        self.conn
            .execute(
                "UPDATE worktrees SET branch = ?2 WHERE id = ?1",
                [&worktree, &branch],
            )
            .unwrap();
        let key = (item.repo_slug.clone(), branch);
        self.fake().heads.insert(key, sha.to_string());
    }

    /// The PR heads `a` and `b` conflict.
    fn conflicts(&self, a: &str, b: &str) {
        self.fake().conflicts.insert((a.to_string(), b.to_string()));
    }

    /// How many trial merges ran.
    fn trials(&self) -> usize {
        self.fake().trial_calls.len()
    }

    /// The ticket run of the item `label` ends approved.
    fn finish_approved_of(&self, label: &str) {
        let run = self.item_of(label).workflow_run_id.unwrap();
        self.set_run_status(&run, "completed");
        self.review(&run, true);
    }

    /// The ticket of item `n` is a Jira ticket.
    fn make_jira(&self, n: usize) {
        self.conn
            .execute(
                "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
                [self.item(n).ticket_id],
            )
            .unwrap();
    }

    /// The `queue status` entries, and where item `n` is among them.
    fn status_at(&self, n: usize) -> (Vec<crate::queue::StatusEntry>, usize) {
        let entries = snapshot(&self.conn, &self.config).unwrap();
        let id = self.item(n).id;
        let at = entries.iter().position(|e| e.item.id == id).unwrap();
        (entries, at)
    }

    /// Item `n` is `approved` and waits for item `ahead`, which is `state`, because their PRs
    /// conflict: in the status text, in `--json` (which `conductor_queue_status` and
    /// `GET /api/queue` give too) and in its wait.
    #[track_caller]
    fn assert_waits_for(&self, n: usize, ahead: usize, state: QueueState) {
        let (entries, at) = self.status_at(n);
        let entry = &entries[at];
        assert_eq!(entry.item.state, QueueState::Approved, "{entry:?}");
        let wait = entry.waiting_for_merge.as_ref();
        let wait = wait.unwrap_or_else(|| panic!("it waits for no merge: {entry:?}"));
        assert_eq!(wait.item_id, self.item(ahead).id);
        assert_eq!(wait.state, state);
        let text = format!("waiting for #{ahead} to merge (conflicts with it)");
        assert_eq!(waits_on(entry).as_deref(), Some(text.as_str()));
        assert!(
            matches!(&entry.wait, Some(Wait::Resource(ResourceWait::Merge { ticket, .. }))
                if *ticket == format!("alpha#{ahead}")),
            "{:?}",
            entry.wait
        );
        let json = status_json(&entries, &RunnerStatus::default());
        let shown = &json["items"][at];
        assert_eq!(shown["state"], "approved");
        assert_eq!(shown["waiting_for_merge"]["repo"], "alpha");
        assert_eq!(shown["waiting_for_merge"]["ticket"], ahead.to_string());
        assert_eq!(shown["waiting_for_merge"]["base_branch"], "main");
        assert_eq!(shown["waiting_for_merge"]["state"], state.to_string());
        assert_eq!(shown["waiting_for_merge"]["pr_number"], 42);
    }

    /// Item `n` waits for no merge in `queue status`.
    #[track_caller]
    fn assert_waits_for_none(&self, n: usize) {
        let (entries, at) = self.status_at(n);
        assert_eq!(entries[at].waiting_for_merge, None, "{:?}", entries[at]);
    }

    /// Alpha's tickets 1 to `n` whose PRs 1 and 2 conflict, with 1 and 2 approved: 1 prepares
    /// and 2 waits for it.
    fn second_waits_for_first(n: usize) -> Self {
        let f = Self::with_heads(n);
        f.conflicts("h1", "h2");
        f.finish_approved(1);
        f.finish_approved(2);
        f.settle();
        assert_eq!(f.state(1), QueueState::Preparing, "{:?}", f.item(1));
        f.assert_waits_for(2, 1, QueueState::Preparing);
        f
    }

    /// Item 2 started `prepare-merge`.
    #[track_caller]
    fn second_prepares(&self) {
        self.settle();
        assert_eq!(self.state(2), QueueState::Preparing, "{:?}", self.item(2));
        let prepares = self.launches_of(PREPARE_WORKFLOW);
        assert!(prepares.iter().any(|l| l.item == self.item(2).id));
        self.assert_waits_for_none(2);
    }
}

#[test]
fn of_two_conflicting_approved_items_the_first_prepares_and_the_other_after_its_merge() {
    let f = Fixture::second_waits_for_first(2);
    let prepares = f.launches_of(PREPARE_WORKFLOW);
    assert_eq!(prepares.len(), 1);
    assert_eq!(prepares[0].item, f.item(1).id);

    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.assert_waits_for(2, 1, QueueState::Merging);
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 1);

    f.finish_merge(1);
    f.second_prepares();
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 2);
}

/// A continued item whose PR conflicts with that of an item ahead goes on during that item's
/// merge (#4792), and once approved waits for it to merge before it prepares (#4587).
#[test]
fn a_continued_item_whose_pr_conflicts_starts_and_once_approved_waits_for_the_merge_ahead() {
    let f = Fixture::with_heads(2);
    f.conflicts("h1", "h2");
    let run = f.run_of(2);
    f.run_fails(2, "checks failed");
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing, "{:?}", f.item(1));

    f.retry(2, f.resume_from(2, "verify"));
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("verify".into()))]);
    assert_eq!(f.state(2), QueueState::Running);
    f.assert_waits_for_none(2);

    f.finish_approved(2);
    f.settle();
    f.assert_waits_for(2, 1, QueueState::Preparing);
    let prepares = f.launches_of(PREPARE_WORKFLOW);
    assert!(
        prepares.iter().all(|l| l.item != f.item(2).id),
        "{prepares:?}"
    );

    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.assert_waits_for(2, 1, QueueState::Merging);

    f.finish_merge(1);
    f.second_prepares();
    assert_eq!(f.run_of(2), run, "the same run all along");
}

/// The fake's trial says they merge cleanly, as git does for two PRs that change the same file
/// in different places (`conflict_wait`'s
/// `heads_that_change_the_same_file_apart_merge_cleanly`).
#[test]
fn two_approved_items_that_merge_cleanly_prepare_in_the_same_poll() {
    let f = Fixture::with_heads(2);
    f.finish_approved(1);
    f.finish_approved(2);
    let preparing = |f: &Fixture| (1..=2).any(|n| f.state(n) == QueueState::Preparing);
    for _ in 0..10 {
        if preparing(&f) {
            break;
        }
        f.poll();
    }
    assert_eq!(f.state(1), QueueState::Preparing, "{:?}", f.item(1));
    assert_eq!(f.state(2), QueueState::Preparing, "{:?}", f.item(2));
    // Item 2 was tried against item 1, which was ahead of it.
    assert_eq!(f.trials(), 1);
    f.assert_waits_for_none(2);
}

#[test]
fn an_approved_item_waits_for_a_conflicting_item_that_is_preparing() {
    let f = Fixture::with_heads(2);
    f.conflicts("h1", "h2");
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Preparing);
    // Item 1 is first in the queue, but item 2 prepares already.
    f.finish_approved(1);
    f.settle();
    f.assert_waits_for(1, 2, QueueState::Preparing);
    assert_eq!(f.launches_of(PREPARE_WORKFLOW).len(), 1);
}

#[test]
fn an_approved_item_waits_for_a_conflicting_item_that_is_prepared() {
    let f = Fixture::with_heads(3);
    f.conflicts("h1", "h2");
    // Item 3, which conflicts with nobody, takes the merge lane, so item 2 stays prepared.
    f.finish_approved(3);
    f.settle();
    f.finish_prepare(3);
    assert_eq!(f.state(3), QueueState::Merging);
    f.finish_approved(2);
    f.settle();
    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Prepared);

    f.finish_approved(1);
    f.settle();
    f.assert_waits_for(1, 2, QueueState::Prepared);
}

#[test]
fn an_approved_item_waits_for_a_conflicting_item_that_is_merging() {
    let f = Fixture::with_heads(2);
    f.conflicts("h1", "h2");
    f.finish_approved(2);
    f.settle();
    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Merging);

    f.finish_approved(1);
    f.settle();
    f.assert_waits_for(1, 2, QueueState::Merging);
    f.finish_merge(2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing, "{:?}", f.item(1));
}

#[test]
fn an_item_stops_waiting_when_the_item_ahead_is_gated() {
    let f = Fixture::second_waits_for_first(2);
    f.open_gate(&f.prepare_run_of(1));
    f.settle();
    assert_eq!(f.state(1), QueueState::Gated);
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_the_merge_ahead_is_held_after_another() {
    let f = Fixture::second_waits_for_first(3);
    // `queue hold alpha#1 --after alpha#3`, whose ticket run goes on.
    f.hold(1, 3);
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_a_hold_merge_rule_holds_the_merge_ahead() {
    let f = Fixture::with_heads(2);
    f.make_jira(1);
    f.conflicts("h1", "h2");
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    f.assert_waits_for(2, 1, QueueState::Preparing);

    f.pipeline_toml(HOLD_JIRA);
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_a_finish_on_approve_rule_hands_the_merge_ahead_off() {
    let f = Fixture::with_heads(2);
    f.make_jira(1);
    f.conflicts("h1", "h2");
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    f.assert_waits_for(2, 1, QueueState::Preparing);

    f.pipeline_toml(HAND_OFF_JIRA);
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_the_item_ahead_fails() {
    let f = Fixture::second_waits_for_first(2);
    f.fail_step(&f.prepare_run_of(1), "check", "boom", 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked, "{:?}", f.item(1));
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_the_item_ahead_is_parked() {
    let f = Fixture::second_waits_for_first(2);
    // Parked for a person's sign-off, not for a failure.
    park_item(
        &f.conn,
        &f.item(1).id,
        "the PR changes the pipeline",
        ParkedFrom::Merge,
        None,
        Some(SignOff::Needed),
        None,
    )
    .unwrap();
    assert_eq!(f.state(1), QueueState::Parked);
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_the_item_ahead_is_cancelled() {
    let f = Fixture::second_waits_for_first(2);
    // Cancelling an item ends its run and takes it out of the queue.
    let id = f.item(1).id;
    let run = f
        .launches_of(PREPARE_WORKFLOW)
        .into_iter()
        .find(|l| l.item == id)
        .unwrap()
        .run;
    f.set_run_status(&run, "cancelled");
    crate::queue::remove_item(&f.conn, &f.item(1).id).unwrap();
    f.second_prepares();
}

#[test]
fn an_item_stops_waiting_when_the_item_ahead_is_closed() {
    let f = Fixture::second_waits_for_first(2);
    set_state(&f.conn, &f.item(1).id, QueueState::Closed, None).unwrap();
    f.second_prepares();
}

#[test]
fn three_items_that_all_conflict_prepare_one_after_another_in_queue_order() {
    let f = Fixture::with_heads(3);
    for (a, b) in [("h1", "h2"), ("h1", "h3"), ("h2", "h3")] {
        f.conflicts(a, b);
    }
    for n in 1..=3 {
        f.finish_approved(n);
    }
    f.settle();
    let active = |f: &Fixture| {
        (1..=3)
            .filter(|&n| {
                matches!(
                    f.state(n),
                    QueueState::Preparing | QueueState::Prepared | QueueState::Merging
                )
            })
            .count()
    };
    for n in 1..=3 {
        assert_eq!(f.state(n), QueueState::Preparing, "{n}: {:?}", f.item(n));
        assert_eq!(active(&f), 1);
        for later in n + 1..=3 {
            f.assert_waits_for(later, n, QueueState::Preparing);
        }
        f.finish_prepare(n);
        assert_eq!(f.state(n), QueueState::Merging);
        assert_eq!(active(&f), 1);
        f.finish_merge(n);
        f.settle();
    }
    for n in 1..=3 {
        assert_eq!(f.state(n), QueueState::Merged);
    }
    let prepares = f.launches_of(PREPARE_WORKFLOW);
    let order: Vec<String> = prepares.into_iter().map(|l| l.item).collect();
    assert_eq!(order, [f.item(1).id, f.item(2).id, f.item(3).id]);
}

#[test]
fn items_on_another_repo_or_base_never_wait_for_each_other() {
    let f = Fixture::split(3, 1);
    let beta = tempfile::tempdir().unwrap();
    write_merge_def(beta.path(), true);
    write_split(beta.path());
    insert_test_repo(&f.conn, "r2", "beta", beta.path().to_str().unwrap());
    f.add("beta", "7", "main", None);
    f.add("alpha", "8", "release/1.0", None);
    f.settle();
    let labels = ["alpha#1", "beta#7", "alpha#8"];
    for (n, label) in labels.iter().enumerate() {
        f.set_head_of(label, &format!("h{n}"));
    }
    for (a, b) in [("h0", "h1"), ("h0", "h2"), ("h1", "h2")] {
        f.conflicts(a, b);
    }
    for label in labels {
        f.finish_approved_of(label);
    }
    f.settle();
    for label in labels {
        let item = f.item_of(label);
        assert_eq!(item.state, QueueState::Preparing, "{item:?}");
    }
    assert_eq!(f.trials(), 0);
}

#[test]
fn a_failing_trial_merge_warns_once_and_the_item_prepares() {
    let f = Fixture::with_heads(2);
    f.conflicts("h1", "h2");
    f.fake().trial_fails = true;
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Preparing);
    assert_eq!(f.state(2), QueueState::Preparing, "{:?}", f.item(2));
    assert_eq!(f.trials(), 1);
    assert_eq!(f.host.trial_warnings(), 1);
    f.assert_waits_for_none(2);
}

#[test]
fn unchanged_heads_are_tried_once_and_a_new_head_again() {
    let f = Fixture::second_waits_for_first(2);
    assert_eq!(f.trials(), 1);
    for _ in 0..5 {
        f.poll();
    }
    assert_eq!(f.trials(), 1);
    f.assert_waits_for(2, 1, QueueState::Preparing);
    // Polls with unchanged heads read no head from git either.
    let reads = f.fake().head_reads;
    for _ in 0..3 {
        f.poll();
    }
    assert_eq!(f.fake().head_reads, reads);

    // Item 1's PR got a new commit on the same branch, which conflicts too. The old head is
    // used until it is old enough to be read again.
    f.set_head_of("alpha#1", "h1b");
    f.conflicts("h1b", "h2");
    f.poll();
    assert_eq!(f.trials(), 1);
    f.advance(super::super::host::HEAD_REFRESH_EVERY.as_secs() as i64);
    f.poll();
    assert_eq!(f.trials(), 2);
    let last = f.fake().trial_calls.last().cloned().unwrap();
    assert_eq!(last, ("h2".to_string(), "h1b".to_string()));
    for _ in 0..3 {
        f.poll();
    }
    assert_eq!(f.trials(), 2);
    f.assert_waits_for(2, 1, QueueState::Preparing);
}
