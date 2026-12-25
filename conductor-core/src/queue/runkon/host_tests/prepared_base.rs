//! Keeping `prepared` PRs current (#4218): a merge into their base, or a base change made
//! outside the queue, brings the base into them; a conflict or a failed build sends them back to
//! prepare with no person; and an item whose own `prepare-merge` brings the base in isn't checked
//! or parked by another merge's base check.

use super::*;
use crate::queue::runner::{MERGE_PREPARED_WORKFLOW, PREPARE_WORKFLOW};
use crate::queue::{retry_item, IssueCloser, RetryRequest};

/// The conflict two PRs that add a row to the same table make (as #4206's did).
const README_CONFLICT: &str = "merging origin/main conflicts in .conductor/tests/README.md";

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

impl Fixture {
    /// Alpha with the split and tickets 1 to `n`, all running, items 1 and 2 held behind item 3
    /// (`queue hold --after`) when `n` is 3: once prepared they wait, and stay `prepared`.
    fn held_split(n: usize) -> Self {
        let f = Self::split(n as u32, n);
        for i in 1..n {
            f.hold(i, n);
        }
        f.settle();
        f
    }

    /// Item `n`'s ticket run ends approved, and its `prepare-merge` completes.
    pub(super) fn to_prepared(&self, n: usize) {
        self.to_preparing(n);
        self.finish_prepare(n);
        assert_eq!(self.state(n), QueueState::Prepared, "{:?}", self.item(n));
    }

    /// `origin/main`'s head is `head`, read at the runner's next look a minute on.
    fn remote_main(&self, head: &str) -> DriverReport {
        self.fake().remote_heads.insert("main".into(), head.into());
        self.advance(61);
        self.poll()
    }

    fn remote_reads(&self) -> usize {
        self.fake().remote_head_reads.len()
    }

    pub(super) fn refuse_merge_usage(&self) {
        self.fake().refuse.insert(
            MERGE_WORKFLOW.into(),
            Some(self.now.get() + Duration::hours(1)),
        );
    }

    /// Usage admits the merge workflow again, and the runner starts what waited for it.
    pub(super) fn lift_usage_refusal(&self) {
        self.fake().refuse.clear();
        self.host.clear_usage_holds();
        self.settle();
    }

    fn base_to_prepare(&self, n: usize) -> bool {
        self.raw(n).payload.base_to_prepare
    }

    /// How many of item `n`'s send-backs count towards the limit.
    pub(super) fn counted_send_backs(&self, n: usize) -> usize {
        let item = self.raw(n);
        item.send_backs.iter().filter(|b| b.counted).count()
    }
}

#[test]
fn after_a_merge_prepared_items_get_the_base_in_queue_order_one_at_a_time() {
    let f = Fixture::split(3, 3);
    f.settle();
    for i in 1..=3 {
        f.finish_approved(i);
    }
    f.settle();
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.finish_prepare(2);
    f.finish_prepare(3);
    assert_eq!(f.state(2), QueueState::Prepared);
    assert_eq!(f.state(3), QueueState::Prepared);

    f.set_base_check(None);
    f.finish_merge(1);
    let (two, three) = (f.item(2).id, f.item(3).id);
    // The second waits for the first's outcome.
    assert_eq!(f.fake().base_checks, std::slice::from_ref(&two));
    assert_eq!(f.state(2), QueueState::Prepared);
    assert_eq!(f.state(3), QueueState::Prepared);
    assert_eq!(f.launches_of(MERGE_PREPARED_WORKFLOW).len(), 1);

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.settle();
    assert_eq!(f.fake().base_checks, [two, three]);
    assert_eq!(f.state(2), QueueState::Merging);
    assert_eq!(f.state(3), QueueState::Prepared);
    assert_eq!(
        f.launches_of(PREPARE_WORKFLOW).len(),
        3,
        "none prepared again"
    );
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_base_change_outside_the_queue_is_noticed_within_a_minute_once_per_base() {
    let f = Fixture::held_split(3);
    f.to_prepared(1);
    f.to_prepared(2);
    f.set_base_check(None);
    let reads = f.remote_reads();

    // First seen: the head is only recorded, with one read for the two items on `main`.
    let report = f.remote_main("a");
    assert_eq!(f.remote_reads(), reads + 1);
    assert!(report.base_checks.is_empty());
    f.poll();
    assert_eq!(
        f.remote_reads(),
        reads + 1,
        "not read again within a minute"
    );

    // A direct push: not read before the minute is up, then checked.
    f.fake().remote_heads.insert("main".into(), "b".into());
    f.advance(30);
    let report = f.poll();
    assert_eq!(f.remote_reads(), reads + 1);
    assert!(report.base_checks.is_empty());
    f.advance(30);
    let report = f.poll();
    assert_eq!(f.remote_reads(), reads + 2);
    let (one, two) = (f.item(1).id, f.item(2).id);
    assert_eq!(report.base_checks, std::slice::from_ref(&one));

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.settle();
    assert_eq!(f.fake().base_checks, [one.clone(), two.clone()]);
    assert_eq!(f.state(1), QueueState::Prepared);
    assert_eq!(f.state(2), QueueState::Prepared);

    // An unchanged head checks nothing.
    let report = f.remote_main("b");
    assert!(report.base_checks.is_empty());
    assert_eq!(f.fake().base_checks, [one, two]);
    assert!(f.errors.borrow().is_empty(), "{:?}", f.errors);
}

#[test]
fn a_failed_read_of_the_remote_head_is_reported_and_checks_nothing() {
    let f = Fixture::held_split(2);
    f.to_prepared(1);
    f.fake().remote_head_fails = true;
    let report = f.remote_main("a");
    assert!(report.base_checks.is_empty());
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("reading the head of origin/main")),
        "{:?}",
        report.errors
    );
    assert_eq!(f.state(1), QueueState::Prepared);
}

#[test]
fn a_conflict_sends_a_prepared_item_back_to_prepare_and_it_merges_with_no_person() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.to_prepared(2);
    let first = f.prepare_run_of(2);

    f.set_base_check(Some(CheckOutcome::Failed(README_CONFLICT.into())));
    f.set_run_status(&f.merge_run_of(1), "completed");
    let mut sent_back = Vec::new();
    for _ in 0..10 {
        sent_back.extend(f.poll().sent_back);
    }
    assert_eq!(sent_back, ["alpha#2"]);
    let item = f.item(2);
    assert_eq!(item.state, QueueState::Preparing, "{item:?}");
    assert_ne!(item.prepare_run_id.as_deref(), Some(first.as_str()));
    assert_eq!(item.parked_reason, None);
    assert_eq!(f.park_notices(2), 0);
    assert_eq!(f.notices(PARKED), 0);
    assert!(f.base_to_prepare(2));
    assert_eq!(f.counted_send_backs(2), 1);

    // The new run resolved the conflict.
    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.finish_prepare(2);
    assert!(!f.base_to_prepare(2));
    assert_eq!(f.state(2), QueueState::Merging);
    f.finish_merge(2);
    assert_eq!(f.notices(PARKED), 0);
}

/// [`README_CONFLICT`] as the check reports a conflict (#4143).
fn readme_conflict() -> CheckOutcome {
    CheckOutcome::Conflicted {
        files: vec![".conductor/tests/README.md".into()],
        reason: README_CONFLICT.into(),
    }
}

#[test]
fn a_conflict_reported_as_such_still_sends_a_prepared_item_back_to_prepare() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.to_prepared(2);

    f.set_base_check(Some(readme_conflict()));
    f.set_run_status(&f.merge_run_of(1), "completed");
    let mut sent_back = Vec::new();
    for _ in 0..10 {
        sent_back.extend(f.poll().sent_back);
    }
    assert_eq!(sent_back, ["alpha#2"]);
    let item = f.item(2);
    assert_eq!(item.state, QueueState::Preparing, "{item:?}");
    assert_eq!(item.parked_reason, None);
    assert_eq!(f.raw(2).base_conflict, None, "sent back, not marked");
    assert!(f.base_to_prepare(2));
    assert_eq!(item.send_backs.len(), 1);
    assert_eq!(item.send_backs[0].kind, "conflict");
    assert_eq!(item.send_backs[0].files, [".conductor/tests/README.md"]);
    assert_eq!(item.send_backs[0].run_id, None, "no run sent it back");
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn an_approved_item_not_yet_preparing_is_marked_on_a_conflict_and_its_prepare_resolves_it() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    // Its prepare-merge can't start: usage refuses it.
    f.refuse_merge_usage();
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);

    f.set_base_check(Some(readme_conflict()));
    f.finish_merge(1);
    let item = f.item(2);
    assert_eq!(item.state, QueueState::Approved, "{item:?}");
    assert_eq!(item.parked_reason, None);
    assert_eq!(
        f.raw(2).base_conflict.map(|mark| mark.files),
        Some(vec![".conductor/tests/README.md".to_string()])
    );
    assert_eq!(f.park_notices(2), 0);

    // Its prepare-merge starts at its turn and resolves it; the mark goes when that run ends.
    f.lift_usage_refusal();
    assert_eq!(f.state(2), QueueState::Preparing);
    f.finish_prepare(2);
    assert_eq!(f.raw(2).base_conflict, None);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn an_approved_item_not_yet_preparing_still_parks_on_a_failed_check() {
    let f = Fixture::split(2, 2);
    f.to_preparing(1);
    f.finish_prepare(1);
    // Its prepare-merge can't start: usage refuses it.
    f.refuse_merge_usage();
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);

    f.set_base_check(Some(CheckOutcome::Failed(README_CONFLICT.into())));
    f.finish_merge(1);
    assert_eq!(f.state(2), QueueState::Parked);
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Merge));
    assert!(f.reason(2).contains(".conductor/tests/README.md"));
}

#[test]
fn a_pr_sent_back_by_a_check_is_not_failed_by_another_merge_before_it_is_prepared() {
    let f = Fixture::held_split(3);
    f.settle();
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Prepared);
    assert_eq!(f.state(2), QueueState::Preparing);
    // Item 2 merges as soon as it is prepared.
    f.clear_hold(2);

    // Item 1's new prepare-merge waits for usage, so it is `approved` when item 2 merges.
    f.refuse_merge_usage();
    f.set_base_check(Some(CheckOutcome::Failed(README_CONFLICT.into())));
    f.remote_main("a");
    f.remote_main("b");
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    assert!(f.base_to_prepare(1));
    let checks = f.fake().base_checks.len();

    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Merging);
    f.finish_merge(2);
    // No check, and no park.
    assert_eq!(f.fake().base_checks.len(), checks);
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.park_notices(1), 0);

    // Its prepare-merge runs, and it merges.
    f.lift_usage_refusal();
    assert_eq!(f.state(1), QueueState::Preparing);
    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.finish_prepare(1);
    assert!(!f.base_to_prepare(1));
    f.clear_hold(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
    f.finish_merge(1);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_retried_pr_is_not_failed_by_another_merge_before_it_is_prepared() {
    let f = Fixture::split(2, 2);
    f.settle();
    f.finish_approved(1);
    f.finish_approved(2);
    f.settle();
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    // It waits for the merge lane.
    f.finish_prepare(2);
    assert_eq!(f.state(2), QueueState::Prepared);

    // Item 1's merge fails, and item 2 takes the lane.
    f.refuse_merge_usage();
    let merge = f.merge_run_of(1);
    f.fail_step(&merge, "merge", "the PR has conflicts", 0);
    f.set_base_check(None);
    for _ in 0..10 {
        if f.state(1) == QueueState::Parked {
            break;
        }
        f.poll();
    }
    assert_eq!(f.state(1), QueueState::Parked);
    let notices = f.park_notices(1);

    // A person retries it before item 2 merges; its prepare-merge waits for usage.
    retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(f.state(1), QueueState::Approved);
    assert!(f.base_to_prepare(1));
    f.set_base_check(Some(CheckOutcome::Failed(README_CONFLICT.into())));
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging);
    f.finish_merge(2);
    let one = f.item(1).id;
    assert!(!f.fake().base_checks.contains(&one));
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.park_notices(1), notices);

    f.lift_usage_refusal();
    assert_eq!(f.state(1), QueueState::Preparing);
    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    f.finish_prepare(1);
    assert_eq!(f.state(1), QueueState::Merging);
    f.finish_merge(1);
}

#[test]
fn a_pr_sent_back_by_checks_again_and_again_parks_for_a_person() {
    let f = Fixture::held_split(2);
    f.to_prepared(1);
    f.set_base_check(Some(CheckOutcome::Failed(README_CONFLICT.into())));
    for round in 0..3 {
        // Its lane was forgotten while it prepared: the first look records the head.
        f.remote_main(&format!("seen-{round}"));
        f.remote_main(&format!("moved-{round}"));
        f.settle();
        assert_eq!(f.state(1), QueueState::Preparing, "round {round}");
        assert_eq!(f.counted_send_backs(1), round + 1);
        f.finish_prepare(1);
        assert_eq!(f.state(1), QueueState::Prepared);
    }
    f.remote_main("seen-3");
    f.remote_main("moved-3");
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    let reason = f.reason(1);
    assert!(reason.contains("sent back 3 times"), "{reason}");
    assert!(reason.contains(".conductor/tests/README.md"), "{reason}");
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));
    assert_eq!(f.park_notices(1), 1);
    // The one that parked it is kept too, and all count until a person retries the item.
    assert_eq!(f.counted_send_backs(1), 4);
    retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert_eq!(f.counted_send_backs(1), 0);
    assert_eq!(f.item(1).send_backs.len(), 4);
}
