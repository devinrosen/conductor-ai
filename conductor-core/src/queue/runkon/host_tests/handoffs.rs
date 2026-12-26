//! Approved items handed off to a person to merge their PR (`[[queue.finish_on_approve]]`,
//! #4076): with or without a workflow first, what still merges, what their dependents wait for,
//! and the rules that are refused. Also items whose `prepare-merge` run a verify recipe refused
//! (#4077), which are handed off the same way.

use super::*;
use crate::queue::display::display;
use crate::queue::runner::{MERGE_PREPARED_WORKFLOW, PREPARE_WORKFLOW};
use crate::queue::{
    approve_item, get_item, remove_item, retry_item, snapshot, status_json, IssueCloser,
    QueueStage, RetryRequest, RunnerStatus,
};
use crate::waits::{ResourceWait, Wait};

/// Every Jira ticket's PR into a release branch is QA's to merge, as in the ticket.
const HAND_OFF_RELEASE: &str = "[[queue.finish_on_approve]]\nsource_type = \"jira\"\n\
                                base = \"release/*\"\n\
                                reason = \"QA merges MOB ticket PRs after TestFlight testing\"\n";

/// Every PR into `main` is a person's to merge.
const HAND_OFF_MAIN: &str = "[[queue.finish_on_approve]]\nbase = \"main\"\n\
                             reason = \"QA merges it\"\n";

/// [`HAND_OFF_MAIN`], after the `qa-handoff` workflow.
const HAND_OFF_MAIN_AFTER_QA: &str = "[[queue.finish_on_approve]]\nbase = \"main\"\n\
                                      reason = \"QA merges it\"\nworkflow = \"qa-handoff\"\n";

const QA_HANDOFF: &str = "qa-handoff";

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// Queue ticket `source` of `alpha` into `base`, as a Jira ticket.
fn add_jira(f: &Fixture, source: &str, base: &str) {
    f.add("alpha", source, base, None);
    let ticket = f.item_of(&format!("alpha#{source}")).ticket_id;
    f.conn
        .execute(
            "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
            [ticket],
        )
        .unwrap();
}

/// Write alpha's `qa-handoff` workflow, which takes the PR number.
fn write_qa_handoff(f: &Fixture) {
    let dir = f.alpha_dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("qa-handoff.wf"),
        "workflow qa-handoff {\n  meta {\n    description = \"test\"\n    \
         trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  inputs {\n    \
         pr_number default = \"0\"\n  }\n  script notify-qa {\n    run = \"true.sh\"\n  }\n}\n",
    )
    .unwrap();
}

/// Item `n` is handed off with `reason`: no `prepare-merge` or `verify-and-merge` run was
/// launched for it, and no base was merged into its worktree, so nothing was pushed to its branch.
fn assert_handed_off(f: &Fixture, n: usize, reason: &str) {
    let item = f.item(n);
    assert_eq!(item.state, QueueState::HandedOff, "{item:?}");
    assert_eq!(item.shown_state(), "handed_off");
    assert_eq!(item.handed_off.as_deref(), Some(reason));
    assert_eq!(park_kind(&item), None);
    assert_eq!((item.prepare_run_id, item.merge_run_id), (None, None));
    assert!(!f.merges().contains(&item.id), "verify-and-merge started");
    assert!(
        f.launches_of(PREPARE_WORKFLOW).is_empty(),
        "prepare-merge started"
    );
    assert!(!f.fake().base_merges.contains(&item.id));
    assert!(!f.has_merge_place(n));
}

/// The worktree that run `run_id` runs on.
fn run_worktree(f: &Fixture, run_id: &str) -> Option<String> {
    f.conn
        .query_row(
            "SELECT worktree_id FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn an_approved_item_a_rule_matches_is_handed_off_without_a_merge_or_a_push() {
    let f = Fixture::new(0);
    add_jira(&f, "1", "release/2.9");
    f.pipeline_toml(HAND_OFF_RELEASE);
    f.settle();
    f.finish_approved(1);
    f.settle();
    let reason = "QA merges MOB ticket PRs after TestFlight testing";
    assert_handed_off(&f, 1, reason);
    assert_eq!(f.item(1).pr_number, Some(42), "the PR stays open");
    // It stays so, and nobody is asked for anything.
    f.wait(70);
    assert_handed_off(&f, 1, reason);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn queue_status_lists_a_handed_off_item_with_the_finished_ones_and_its_reason() {
    let f = Fixture::new(1);
    f.pipeline_toml(HAND_OFF_MAIN);
    f.settle();
    f.finish_approved(1);
    f.settle();
    assert_handed_off(&f, 1, "QA merges it");
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let entry = entries
        .iter()
        .find(|e| e.item.label() == "alpha#1")
        .unwrap();
    assert!(entry.item.state.is_finished());
    assert!(
        !entry.item.state.is_done(),
        "its dependents wait for the PR"
    );
    assert!(!entry.item.state.is_left_to_run());
    assert!(!entry.needs_person());
    let shown = display(entry);
    assert_eq!(shown.label, "Handed off: QA merges it");
    assert_eq!(crate::queue::display::stage(entry), QueueStage::Done);
    let json = status_json(&entries, &RunnerStatus::default());
    let item = &json["items"][0];
    assert_eq!(item["state"], "handed_off");
    assert_eq!(item["handed_off"], "QA merges it");
}

#[test]
fn with_a_workflow_it_runs_on_the_worktree_first_then_the_item_is_handed_off() {
    let f = Fixture::new(1);
    f.pipeline_toml(HAND_OFF_MAIN_AFTER_QA);
    write_qa_handoff(&f);
    f.settle();
    let ticket_run = f.run_of(1);
    f.finish_approved(1);
    f.settle();
    let launches = f.launches_of(QA_HANDOFF);
    assert_eq!(launches.len(), 1);
    let launch = &launches[0];
    let item = f.item(1);
    assert_eq!(launch.item, item.id);
    assert_eq!(run_worktree(&f, &launch.run), item.worktree_id);
    assert_eq!(
        launch.inputs.get("pr_number").map(String::as_str),
        Some("42")
    );
    assert_eq!(
        launch.inputs.get("ticket_id").map(String::as_str),
        Some(item.ticket_id.as_str())
    );
    // Admitted as a ticket run is.
    assert!(f.asked_about(QA_HANDOFF) >= 1);
    assert_eq!(item.state, QueueState::Running);
    assert_eq!(item.workflow_run_id.as_deref(), Some(launch.run.as_str()));
    assert!(f.merges().is_empty());

    f.set_run_status(&launch.run, "completed");
    f.settle();
    assert_handed_off(&f, 1, "QA merges it");
    assert_eq!(f.item(1).workflow_run_id, Some(ticket_run));
    assert_eq!(f.launches_of(QA_HANDOFF).len(), 1);
}

#[test]
fn a_failed_handoff_workflow_parks_a_failed_run_that_a_retry_resumes() {
    let f = Fixture::new(1);
    f.pipeline_toml(HAND_OFF_MAIN_AFTER_QA);
    write_qa_handoff(&f);
    f.settle();
    let ticket_run = f.run_of(1);
    f.finish_approved(1);
    f.settle();
    let handoff_run = f.launches_of(QA_HANDOFF)[0].run.clone();
    f.fail_step(&handoff_run, "notify-qa", "the QA board is down", 0);
    f.settle();
    let reason = f.reason(1);
    assert!(
        reason.contains("qa-handoff failed at notify-qa"),
        "{reason}"
    );
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    assert_eq!(one.workflow_run_id.as_deref(), Some(handoff_run.as_str()));
    assert_eq!(f.park_notices(1), 1);
    assert!(f.merges().is_empty());

    // `queue retry --from-step` resumes the hand-off's run, not the ticket run.
    let request = RetryRequest::new(None, Some("notify-qa".into())).unwrap();
    retry_item(
        &f.conn,
        "alpha#1",
        &request,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap();
    f.settle();
    assert_eq!(f.resumed(), std::slice::from_ref(&handoff_run));
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.launches_of(QA_HANDOFF).len(), 1, "no new run");
    assert_eq!(f.runs(), 1, "no new ticket run");

    f.set_run_status(&handoff_run, "completed");
    f.settle();
    assert_handed_off(&f, 1, "QA merges it");
    assert_eq!(f.item(1).workflow_run_id, Some(ticket_run));
}

#[test]
fn a_retry_of_a_failed_handoff_without_a_step_runs_the_workflow_again() {
    let f = Fixture::new(1);
    f.pipeline_toml(HAND_OFF_MAIN_AFTER_QA);
    write_qa_handoff(&f);
    f.settle();
    f.finish_approved(1);
    f.settle();
    let handoff_run = f.launches_of(QA_HANDOFF)[0].run.clone();
    f.end_run(&handoff_run, "failed", "boom", 0);
    f.settle();
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Run));
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    let launches = f.launches_of(QA_HANDOFF);
    assert_eq!(launches.len(), 2);
    assert_eq!(f.runs(), 1, "the ticket run isn't started over");
    f.set_run_status(&launches[1].run, "completed");
    f.settle();
    assert_handed_off(&f, 1, "QA merges it");
}

#[test]
fn an_item_no_handoff_rule_matches_still_merges_through_verify_and_merge() {
    // A GitHub-issue item into the same base.
    let f = Fixture::new(0);
    f.add("alpha", "1", "release/2.9", None);
    f.pipeline_toml(HAND_OFF_RELEASE);
    let merge = f.to_merging(1);
    assert_eq!(f.merges(), [f.item(1).id]);
    assert_eq!(f.item(1).handed_off, None);
    f.set_run_status(&merge, "completed");
    f.settle();
    assert_eq!(f.state(1), QueueState::Merged);

    // A Jira item into a base the glob doesn't match.
    let f = Fixture::new(0);
    add_jira(&f, "1", "feat/x");
    f.pipeline_toml(HAND_OFF_RELEASE);
    f.to_merging(1);
    assert_eq!(f.merges(), [f.item(1).id]);
}

#[test]
fn the_dependent_of_a_handed_off_item_starts_only_after_its_pr_merged() {
    let f = Fixture::new(2);
    f.pipeline_toml(HAND_OFF_MAIN);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.finish_approved(1);
    f.settle();
    assert_handed_off(&f, 1, "QA merges it");
    f.wait(70);
    // The state a reader shows: the bare stored one doesn't know the item is blocked.
    let two = get_item(&f.conn, &f.item(2).id).unwrap();
    assert_eq!(two.state, QueueState::Pending);
    assert_eq!(two.parked_from, None, "it waits, but not behind a failure");
    assert_eq!(f.runs(), 1);
    // `queue status` names the PR it waits for.
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let entry = entries
        .iter()
        .find(|e| e.item.label() == "alpha#2")
        .unwrap();
    match &entry.wait {
        Some(Wait::Resource(ResourceWait::Merge { ticket, pr })) => {
            assert_eq!((ticket.as_str(), *pr), ("alpha#1", Some(42)));
        }
        other => panic!("not a wait on the PR: {other:?}"),
    }

    f.github().merged_prs.insert(42);
    f.advance(61);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.item(1).handed_off, None);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.runs(), 2);
    assert!(f.merges().is_empty(), "a person merged it");
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_handed_off_pr_closed_without_merging_fails_the_item() {
    let f = Fixture::new(2);
    f.pipeline_toml(HAND_OFF_MAIN);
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
    assert_eq!(one.handed_off, None);
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Dependency));
}

#[test]
fn an_item_a_hold_and_a_handoff_rule_both_match_is_parked_naming_both() {
    let f = Fixture::new(1);
    f.pipeline_toml(&format!("{HOLD_MAIN}\n{HAND_OFF_MAIN}"));
    f.settle();
    f.finish_approved(1);
    f.settle();
    let reason = f.reason(1);
    assert!(reason.contains("`[[queue.hold_merge]]` rule 1"), "{reason}");
    assert!(
        reason.contains("`[[queue.finish_on_approve]]` rule 1"),
        "{reason}"
    );
    assert!(reason.contains("QA merges this PR"), "{reason}");
    assert!(reason.contains("QA merges it"), "{reason}");
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(one.handed_off, None);
    assert!(f.merges().is_empty());
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn an_invalid_handoff_rule_parks_the_item_as_a_failed_merge() {
    for (text, says) in [
        (
            "[[queue.finish_on_approve]]\nbase = \"\"\nreason = \"QA\"\n",
            "`base`",
        ),
        (
            "[[queue.finish_on_approve]]\nbase = \"main\"\nreason = \" \"\n",
            "`reason`",
        ),
        (
            "[[queue.finish_on_approve]]\nbase = \"main\"\nreason = \"QA\"\nmerge = \"never\"\n",
            "merge",
        ),
        (
            "[[queue.finish_on_approve]]\nsource_type = \"\"\nbase = \"main\"\nreason = \"QA\"\n",
            "`source_type`",
        ),
        // No such workflow in the repo or its pipeline base.
        (HAND_OFF_MAIN_AFTER_QA, "\"qa-handoff\" doesn't exist"),
    ] {
        let f = Fixture::new(1);
        f.settle();
        f.pipeline_toml(text);
        f.finish_approved(1);
        f.settle();
        let reason = f.reason(1);
        assert!(reason.contains(says), "{text}: {reason}");
        let one = f.item(1);
        assert_eq!(park_kind(&one), Some(ParkKind::Failed), "{text}");
        assert_eq!(one.parked_from, Some(ParkedFrom::Merge), "{text}");
        assert!(f.merges().is_empty(), "{text}");
        assert!(f.launches_of(QA_HANDOFF).is_empty(), "{text}");
        assert_eq!(f.park_notices(1), 1, "{text}");
    }
}

#[test]
fn a_handed_off_item_is_neither_retried_nor_approved_but_can_be_removed() {
    let f = Fixture::new(1);
    f.pipeline_toml(HAND_OFF_MAIN);
    f.settle();
    f.finish_approved(1);
    f.settle();
    let err = retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("handed off"), "{err}");
    let lookup = FakeLookup(f.github.clone());
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &lookup,
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("handed off"), "{err}");
    assert_handed_off(&f, 1, "QA merges it");
    remove_item(&f.conn, &f.item(1).id).unwrap();
    assert!(f.find("alpha#1").is_none());
}

/// The reason a verify recipe gives in the refusal tests (#4077).
const REFUSED: &str = "QA merges release PRs after TestFlight testing";

/// Item `n`'s `prepare-merge` run stops with `reason`, as post-verification.sh stops it, and the
/// runner sees it.
fn stop_prepare(f: &Fixture, n: usize, reason: &str) {
    let run = f.prepare_run_of(n);
    f.conn
        .execute(
            "UPDATE workflow_runs SET error = ?2 WHERE id = ?1",
            rusqlite::params![run, reason],
        )
        .unwrap();
    f.set_run_status(&run, "stopped");
    f.settle();
}

/// Item `n` was handed off by a refusal with [`REFUSED`]: not parked, nobody asked or notified,
/// and its merge never started.
fn assert_refused_hand_off(f: &Fixture, n: usize) {
    let item = f.item(n);
    assert_eq!(item.state, QueueState::HandedOff, "{item:?}");
    assert_eq!(item.handed_off.as_deref(), Some(REFUSED));
    assert_eq!(park_kind(&item), None);
    assert_eq!(item.parked_from, None);
    assert!(
        f.launches_of(MERGE_PREPARED_WORKFLOW).is_empty(),
        "merge-prepared started"
    );
    assert!(f.merges().is_empty(), "verify-and-merge started");
    assert!(!f.has_merge_place(n));
    assert_eq!(f.park_notices(n), 0);
    assert_eq!(f.notices(PARKED), 0);
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let label = item.label();
    let entry = entries.iter().find(|e| e.item.label() == label).unwrap();
    assert!(!entry.needs_person());
}

#[test]
fn a_prepare_merge_run_a_recipe_refused_hands_the_item_off_without_parking_it() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    stop_prepare(&f, 1, &format!("refused: {REFUSED}"));
    assert_refused_hand_off(&f, 1);
    assert_eq!(f.item(1).pr_number, Some(42), "the PR stays open");
    // It stays so.
    f.wait(70);
    assert_refused_hand_off(&f, 1);
}

#[test]
fn the_dependent_of_a_refused_item_waits_for_its_pr_to_merge() {
    let f = Fixture::split(2, 2);
    f.block("alpha#1", "alpha#2");
    f.to_preparing(1);
    stop_prepare(&f, 1, &format!("refused: {REFUSED}"));
    assert_refused_hand_off(&f, 1);
    f.wait(70);
    let two = get_item(&f.conn, &f.item(2).id).unwrap();
    assert_eq!(two.state, QueueState::Pending);
    assert_eq!(two.parked_from, None, "it waits, but not behind a failure");

    f.github().merged_prs.insert(42);
    f.advance(61);
    f.settle();
    assert_eq!(f.state(1), QueueState::Merged);
    assert_eq!(f.item(1).handed_off, None);
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.notices(PARKED), 0);
}

#[test]
fn a_refused_item_is_neither_retried_nor_approved() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    stop_prepare(&f, 1, &format!("refused: {REFUSED}"));
    let err = retry_item(
        &f.conn,
        "alpha#1",
        &RetryRequest::Default,
        &NoClose,
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("handed off"), "{err}");
    let lookup = FakeLookup(f.github.clone());
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &lookup,
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("handed off"), "{err}");
    assert_refused_hand_off(&f, 1);
}

#[test]
fn a_prepare_merge_run_stopped_for_another_reason_still_parks() {
    let f = Fixture::split(1, 1);
    f.to_preparing(1);
    stop_prepare(&f, 1, "not merged: verification failed: tests failed");
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked, "{item:?}");
    assert_eq!(item.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(item.handed_off, None);
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn a_one_run_verify_and_merge_a_recipe_refused_still_parks() {
    // A repo without merge-prepared merges in one run in the merge phase, whose end finishes the
    // phase: the item can't wait there handed off, so it parks as before.
    let f = Fixture::new(1);
    let merge = f.to_merging(1);
    f.conn
        .execute(
            "UPDATE workflow_runs SET error = ?2 WHERE id = ?1",
            rusqlite::params![merge, format!("refused: {REFUSED}")],
        )
        .unwrap();
    f.set_run_status(&merge, "stopped");
    f.settle();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked, "{item:?}");
    assert_eq!(item.handed_off, None);
}
