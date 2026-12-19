//! PRs a person merges (`[[queue.hold_merge]]`, #3920) and `queue hold --after` (#3933).

use super::*;

// ---------------------------------------------------------------------------------------
// `[[queue.hold_merge]]`
// ---------------------------------------------------------------------------------------

fn assert_held(f: &Fixture, n: usize) {
    let item = f.item(n);
    assert_eq!(item.shown_state(), "held");
    assert_eq!(park_kind(&item), Some(ParkKind::Held));
    assert_eq!(item.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(item.merge_run_id, None);
}

#[test]
fn a_finished_item_whose_pr_a_person_merges_is_held_and_never_merged() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    f.settle();
    f.finish_approved(1);
    f.settle();
    assert_held(&f, 1);
    assert_eq!(f.item(1).pr_number, Some(42));
    assert_eq!(f.state(2), QueueState::Running, "it holds nobody up");
    f.wait(70);
    assert_held(&f, 1);
    assert!(f.merges().is_empty());
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn an_item_no_hold_rule_matches_merges() {
    for rules in [
        // Another base.
        "[[queue.hold_merge]]\nbase = \"release/*\"\nreason = \"QA merges this PR\"\n",
        // Another tracker.
        "[[queue.hold_merge]]\nsource_type = \"jira\"\nbase = \"*\"\nreason = \"QA\"\n",
        "[queue]\n",
    ] {
        let f = Fixture::new(1);
        f.pipeline_toml(rules);
        f.to_merging(1);
    }
}

#[test]
fn an_unreadable_hold_rule_parks_the_item_as_failed_without_a_merge() {
    for text in [
        "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"\"\n",
        "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"QA\"\nmerge = \"never\"\n",
        "not toml [",
    ] {
        let f = Fixture::new(1);
        f.settle();
        f.pipeline_toml(text);
        f.finish_approved(1);
        f.settle();
        let reason = f.reason(1);
        assert!(reason.contains("merge holds"), "{reason}");
        let one = f.item(1);
        assert_eq!(park_kind(&one), Some(ParkKind::Failed), "{text}");
        assert_eq!(one.parked_from, Some(ParkedFrom::Merge), "{text}");
        assert!(f.merges().is_empty(), "{text}");
        assert_eq!(f.park_notices(1), 1, "{text}");
    }
}

#[test]
fn the_dependent_of_a_held_item_is_released_by_its_merge() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.finish_approved(1);
    f.settle();
    assert_held(&f, 1);
    let two = f.item(2);
    assert_eq!(two.parked_from, None, "it waits, but not behind a failure");
    assert_eq!(f.runs(), 1);

    f.github().merged_prs.insert(42);
    f.advance(61);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_held_pr_closed_without_merging_fails_the_item_and_parks_its_dependent() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.finish_approved(1);
    f.settle();
    f.github().closed_prs.insert(42);
    f.advance(61);
    f.settle();
    assert_eq!(f.reason(1), "PR #42 was closed without merging");
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(f.park_notices(1), 1);
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Dependency));
}

// ---------------------------------------------------------------------------------------
// `queue hold --after`
// ---------------------------------------------------------------------------------------

/// alpha#1 is approved with its merge held until alpha#2, which runs, is done.
fn held_after_the_second() -> Fixture {
    let f = Fixture::new(2);
    f.settle();
    f.hold(1, 2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running, "its run goes on");
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.state(2), QueueState::Running, "the hold frees the base");
    f
}

#[test]
fn a_held_item_merges_only_after_the_item_it_waits_for_merged() {
    let f = held_after_the_second();
    f.to_merging(2);
    assert_eq!(f.state(1), QueueState::Approved);
    assert_eq!(f.merges(), [f.item(2).id]);
    f.finish_merge(2);
    let one = f.item(1);
    assert_eq!(one.hold, None);
    assert_eq!(one.state, QueueState::Merging);
    assert_eq!(f.merges(), [f.item(2).id, one.id]);
}

#[test]
fn a_hold_ends_as_a_failed_merge_when_the_other_item_will_not_merge() {
    type End = fn(&Fixture);
    let cases: [(End, &str); 3] = [
        (
            |f| f.run_fails(2, "tests failed"),
            "alpha#2, which its merge waited on, failed: failed at verify: tests failed",
        ),
        (
            |f| {
                let merge = f.to_merging(2);
                let text = "not merged: review pipeline changed; a person must approve the PR";
                f.stop_run(&merge, "check-pr-ready", text);
            },
            "alpha#2, which its merge waited on, needs a sign-off",
        ),
        (
            |f| {
                f.finish_already_fixed(2, true);
            },
            "alpha#2, which its merge waited on, was found already fixed",
        ),
    ];
    for (end, want) in cases {
        let f = held_after_the_second();
        end(&f);
        f.settle();
        assert_eq!(f.reason(1), want);
        let one = f.item(1);
        assert_eq!(one.parked_from, Some(ParkedFrom::Merge), "{want}");
        assert_eq!(park_kind(&one), Some(ParkKind::Failed), "{want}");
        assert_eq!((one.hold, one.hold_ended), (None, None), "{want}");
        assert!(!f.merges().contains(&one.id), "{want}");
        assert_eq!(f.park_notices(1), 1, "{want}");

        f.retry(1, RetryOption::RunPhaseAgain);
        f.settle();
        assert_eq!(f.state(1), QueueState::Merging, "{want}");
    }
}

#[test]
fn a_hold_ends_when_the_other_item_leaves_or_is_not_ready() {
    let f = Fixture::new(3);
    f.settle();
    f.hold(1, 3);
    f.finish_approved(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Approved);
    f.remove(3);
    f.settle();
    assert_eq!(
        f.reason(1),
        "alpha#3, which its merge waited on, left the queue before it merged; retry alpha#1 to \
         merge it anyway"
    );

    let f = Fixture::new(1);
    f.add_checked(&["2"]);
    f.settle();
    f.hold(1, 2);
    f.finish_approved(1);
    f.settle();
    f.fails_check("Which API?");
    assert_eq!(
        f.reason(1),
        "alpha#2, which its merge waited on, isn't ready"
    );
}

#[test]
fn a_running_item_whose_hold_ended_parks_once_it_is_approved() {
    let f = Fixture::with_slots(2, 2);
    f.settle();
    f.hold(1, 2);
    f.run_fails(2, "tests failed");
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.hold, None);
    let ended = one.hold_ended.unwrap();
    assert!(
        ended.starts_with("alpha#2, which its merge waited on, failed: "),
        "{ended}"
    );
    assert_eq!(f.park_notices(1), 0);

    f.finish_approved(1);
    f.settle();
    assert_eq!(f.reason(1), ended);
    let one = f.item(1);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(one.hold_ended, None);
    assert!(f.merges().is_empty());
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn a_hold_keeps_waiting_while_the_other_item_is_still_on_its_way() {
    let waits = |f: &Fixture| {
        f.hold(1, 2);
        f.settle();
        let one = f.item(1);
        assert_eq!(one.hold.map(|h| h.item_id), Some(f.item(2).id));
        assert_eq!(one.hold_ended, None);
    };
    let failed = || {
        let f = Fixture::with_slots(2, 3);
        f.settle();
        f.run_fails(2, "boom");
        f
    };

    // It is being fixed.
    let f = failed();
    f.mark_fixing(2, "on it");
    waits(&f);

    // It is retried after another.
    let f = failed();
    f.retry_after(2, RetryOption::RunPhaseAgain, 3);
    waits(&f);

    // It waits behind a failed one.
    let f = Fixture::with_slots(2, 3);
    f.block("alpha#3", "alpha#2");
    f.settle();
    f.run_fails(3, "boom");
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Dependency));
    waits(&f);

    // A person merges its PR.
    let f = Fixture::with_slots(2, 2);
    f.settle();
    f.pipeline_toml(HOLD_MAIN);
    f.finish_approved(2);
    f.settle();
    assert_held(&f, 2);
    waits(&f);
}

#[test]
fn a_cleared_hold_lets_the_merge_start() {
    let f = held_after_the_second();
    f.edit(1, |p| p.hold = None);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merging);
}

#[test]
fn a_hold_after_an_item_that_already_merged_is_released() {
    let f = Fixture::new(2);
    f.to_merging(1);
    f.finish_merge(1);
    f.hold(2, 1);
    f.settle();
    assert_eq!(f.item(2).hold, None);
    f.to_merging(2);
}

#[test]
fn a_held_item_that_fails_shows_its_failure_and_keeps_the_hold() {
    let f = Fixture::new(2);
    f.settle();
    f.hold(1, 2);
    f.run_fails(1, "boom");
    assert_eq!(f.reason(1), "failed at verify: boom");
    assert!(f.item(1).hold.is_some());
}
