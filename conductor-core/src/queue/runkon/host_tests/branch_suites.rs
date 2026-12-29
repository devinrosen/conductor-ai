//! The device suites on a base branch (#4491): `[queue.branch_suites]` counts the queue's merges
//! into each matching base, runs `branch-suites` after every `merges_between_runs` of them,
//! reruns a failure once and holds the base's merges after a second one.

use super::*;
use crate::queue::branch_suites::{self, SuitesState, NO_GOOD_COMMIT, WORKFLOW};
use crate::queue::{Caller, QueueWaitEvent, QueueWaitOptions, QueueWaitOutcome};

/// `[queue.branch_suites]` with `n` and the glob `glob`.
fn suites(n: u32, glob: &str) -> String {
    format!("[queue.branch_suites]\nmerges_between_runs = {n}\nbase_branch = \"{glob}\"\n")
}

impl Fixture {
    /// Items 1 to `n` of alpha into `main`, with places for every ticket run, and the setting.
    fn with_suites(n: usize, setting: &str) -> Self {
        let f = Self::with_slots(4, n);
        f.pipeline_toml(setting);
        f
    }

    /// Merge items `items` one after another.
    fn merge_each(&self, items: impl IntoIterator<Item = usize>) {
        for n in items {
            self.to_merging(n);
            self.finish_merge(n);
        }
    }

    /// The `branch-suites` runs started, in order.
    fn suite_runs(&self) -> Vec<Launch> {
        self.launches_of(WORKFLOW)
    }

    /// The last `branch-suites` run started.
    fn last_suite_run(&self) -> Launch {
        self.suite_runs()
            .last()
            .cloned()
            .expect("a run of the device suites started")
    }

    /// End the suites run `run` as completed, its `verify-device` step passed or failing
    /// `failures`, and poll so the runner settles it.
    fn end_suites(&self, run: &str, failures: &[&str]) {
        let output = serde_json::json!({
            "markers": [],
            "context": "c",
            "passed": failures.is_empty(),
            "checks": [],
            "failures": failures,
            "failure_count": failures.len(),
            "stage": "device",
        });
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, structured_output) \
                 VALUES (?1, ?2, 'verify-device', 'script', 'completed', 0, \
                 '2026-01-01T00:00:00Z', 0, ?3)",
                rusqlite::params![format!("{run}-device"), run, output.to_string()],
            )
            .unwrap();
        self.set_run_status(run, "completed");
        self.poll();
    }

    /// Fail the current run, twice, so `base` is held.
    fn fail_twice(&self) {
        let first = self.last_suite_run();
        self.end_suites(&first.run, &["device: LoginTests.testSignIn"]);
        let second = self.last_suite_run();
        assert_ne!(second.run, first.run, "the failure ran again");
        self.end_suites(&second.run, &["device: LoginTests.testSignIn"]);
    }

    fn suites_state(&self, base: &str) -> Option<SuitesState> {
        branch_suites::read_state(&self.conn, &self.item(1).repo_id, base).unwrap()
    }

    fn counted(&self, base: &str) -> usize {
        branch_suites::merges_since_good(&self.conn, &self.item(1).repo_id, base)
            .unwrap()
            .len()
    }

    fn held(&self, base: &str) -> bool {
        self.suites_state(base).is_some_and(|s| s.is_held())
    }

    fn alpha(&self) -> Repo {
        find_repo(&self.conn, &self.config, "alpha").unwrap()
    }
}

#[test]
fn the_third_merge_into_a_matching_base_starts_one_run_and_the_first_two_none() {
    let f = Fixture::with_suites(4, &suites(3, "ma*"));
    f.merge_each([1, 2]);
    assert!(f.suite_runs().is_empty(), "{:?}", f.suite_runs());
    assert_eq!(f.counted("main"), 2);

    f.merge_each([3]);
    let runs = f.suite_runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].inputs["base"], "main");
    // One run per branch at a time: another merge starts none while it goes on.
    f.merge_each([4]);
    f.settle();
    assert_eq!(f.suite_runs().len(), 1);
}

#[test]
fn at_the_release_no_number_of_merges_starts_a_run_and_run_starts_one() {
    let f = Fixture::with_suites(
        6,
        "[queue.branch_suites]\nruns_only_at_release = true\nbase_branch = \"main\"\n",
    );
    f.merge_each(1..=6);
    f.settle();
    assert!(f.suite_runs().is_empty(), "{:?}", f.suite_runs());
    // The merges are still counted, for the status and the next run's base.
    assert_eq!(f.counted("main"), 6);
    let status = branch_suites::show(&f.conn, &f.alpha(), "main").unwrap();
    assert!(status.runs_only_at_release);
    assert_eq!(status.merges_between_runs, None);

    let run = branch_suites::request_run(
        &f.conn,
        &f.config,
        &*f.launcher,
        &f.alpha(),
        "main",
        &Caller::person(),
        f.now.get(),
    )
    .unwrap();
    assert_eq!(f.suite_runs().len(), 1);
    assert_eq!(f.last_suite_run().run, run);
    f.end_suites(&run, &[]);
    assert_eq!(f.counted("main"), 0, "a pass forgets the merges it covers");
    f.settle();
    assert_eq!(f.suite_runs().len(), 1, "a pass starts nothing more");
}

#[test]
fn a_smaller_number_starts_a_run_at_the_next_decision_without_a_restart() {
    let f = Fixture::with_suites(2, &suites(5, "main"));
    f.merge_each([1, 2]);
    assert!(f.suite_runs().is_empty());

    // Read from the checkout at each decision: the count so far is kept.
    f.pipeline_toml(&suites(2, "main"));
    f.poll();
    assert_eq!(f.suite_runs().len(), 1);
    assert_eq!(f.counted("main"), 2);
}

#[test]
fn without_the_table_or_for_a_base_it_doesnt_match_no_run_starts() {
    let f = Fixture::with_slots(4, 2);
    f.merge_each([1]);
    assert!(f.suite_runs().is_empty());
    assert!(branch_suites::all_states(&f.conn).unwrap().is_empty());

    f.pipeline_toml(&suites(1, "release/*"));
    f.merge_each([2]);
    f.settle();
    assert!(f.suite_runs().is_empty());
    assert!(branch_suites::all_states(&f.conn).unwrap().is_empty());
}

#[test]
fn merges_into_two_bases_are_counted_separately() {
    let f = Fixture::with_suites(2, &suites(2, "*"));
    f.add("alpha", "3", "release/1", None);
    f.merge_each([1, 3]);
    assert!(f.suite_runs().is_empty(), "one merge into each");
    assert_eq!((f.counted("main"), f.counted("release/1")), (1, 1));

    f.merge_each([2]);
    let runs = f.suite_runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].inputs["base"], "main");
    assert_eq!((f.counted("main"), f.counted("release/1")), (2, 1));
}

#[test]
fn the_run_gets_the_last_good_commit_as_its_base() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.merge_each([1]);
    let first = f.last_suite_run();
    // No good commit on record yet: verify plans every device check.
    assert_eq!(first.inputs["since"], NO_GOOD_COMMIT);
    f.end_suites(&first.run, &[]);
    let state = f.suites_state("main").unwrap();
    assert_eq!(
        state.last_good_sha.as_deref(),
        Some(first.inputs["sha"].as_str())
    );
    assert_eq!(
        f.counted("main"),
        0,
        "the pass forgets the merges it covers"
    );

    f.merge_each([2]);
    let second = f.last_suite_run();
    assert_ne!(second.run, first.run);
    assert_eq!(second.inputs["since"], first.inputs["sha"]);
}

#[test]
fn one_failure_then_a_pass_holds_nothing() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.merge_each([1]);
    let first = f.last_suite_run();
    f.end_suites(&first.run, &["device: LoginTests.testSignIn"]);

    // Run once more, on the same commit.
    let rerun = f.last_suite_run();
    assert_ne!(rerun.run, first.run);
    assert_eq!(rerun.inputs["at"], first.inputs["sha"]);
    assert!(!f.held("main"));

    f.end_suites(&rerun.run, &[]);
    assert!(!f.held("main"));
    f.merge_each([2]);
    assert_eq!(f.state(2), QueueState::Merged);
}

#[test]
fn two_failures_hold_merges_into_that_base_only() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.add("alpha", "3", "release/1", None);
    f.merge_each([1]);
    f.fail_twice();
    assert!(f.held("main"));
    assert_eq!(f.notices("queue.branch_suites_failed"), 1);

    // Preparing and reviewing go on, but the merge into main waits.
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved, "{:?}", f.item(2));
    assert!(!f.merges().contains(&f.item(2).id));

    // A ticket of another base merges.
    f.merge_each([3]);
    assert_eq!(f.state(3), QueueState::Merged);
    assert_eq!(f.state(2), QueueState::Approved);
    // Announced once per hold.
    f.settle();
    assert_eq!(f.notices("queue.branch_suites_failed"), 1);
}

#[test]
fn a_run_that_never_got_to_its_checks_holds_nothing_and_starts_again() {
    let f = Fixture::with_suites(1, &suites(1, "main"));
    f.merge_each([1]);
    // It found no place in the pool, and failed before its step had a result.
    let lost = f.last_suite_run();
    f.set_run_status(&lost.run, "failed");
    f.poll();
    let state = f.suites_state("main").unwrap();
    assert_eq!(state.last_result.as_deref(), Some("not_run"));
    assert!(!state.is_held());
    assert_eq!(f.suite_runs().len(), 1, "not again at once");

    f.wait(branch_suites::NOT_RUN_RETRY_MINUTES * 60 + 5);
    let again = f.last_suite_run();
    assert_ne!(again.run, lost.run);

    // A cancelled run holds nothing either.
    f.set_run_status(&again.run, "cancelled");
    f.poll();
    assert!(!f.held("main"));
    assert_eq!(
        f.suites_state("main").unwrap().last_result.as_deref(),
        Some("not_run")
    );
}

#[test]
fn a_run_that_passes_lifts_the_hold() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.merge_each([1]);
    f.fail_twice();
    f.finish_approved(2);
    f.settle();
    assert_eq!(f.state(2), QueueState::Approved);

    let run = branch_suites::request_run(
        &f.conn,
        &f.config,
        &*f.launcher,
        &f.alpha(),
        "main",
        &Caller::person(),
        f.now.get(),
    )
    .unwrap();
    assert_eq!(f.last_suite_run().run, run);
    assert!(f.held("main"), "the hold stays until it passes");
    f.end_suites(&run, &[]);
    assert!(!f.held("main"));
    f.settle();
    assert_eq!(f.state(2), QueueState::Merging, "{:?}", f.item(2));
}

#[test]
fn accept_lifts_the_hold_and_is_refused_for_an_agent() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.merge_each([1]);
    f.fail_twice();

    let refused = branch_suites::accept(
        &f.conn,
        &f.alpha(),
        "main",
        "abc1234",
        &Caller::agent(&f.config),
        f.now.get(),
    )
    .unwrap_err();
    match refused {
        ConductorError::QueueAgentRefused(r) => {
            assert_eq!(
                r.by,
                crate::queue::watch::RefusedBy::Person,
                "{}",
                r.message
            );
        }
        other => panic!("{other}"),
    }
    assert!(f.held("main"));

    branch_suites::accept(
        &f.conn,
        &f.alpha(),
        "main",
        "abc1234",
        &Caller::person(),
        f.now.get(),
    )
    .unwrap();
    let state = f.suites_state("main").unwrap();
    assert!(!state.is_held());
    assert_eq!(state.last_good_sha.as_deref(), Some("abc1234"));
    assert_eq!(state.last_good_kind.as_deref(), Some("accepted"));
    assert_eq!(f.counted("main"), 0);

    // The fix's PR merges, and the suites run again after it.
    let before = f.suite_runs().len();
    f.merge_each([2]);
    assert_eq!(f.suite_runs().len(), before + 1);
    assert_eq!(f.last_suite_run().inputs["since"], "abc1234");
}

#[test]
fn a_hold_names_the_merged_prs_in_queue_status_json_and_ends_queue_wait() {
    let f = Fixture::with_suites(2, &suites(1, "main"));
    f.merge_each([1]);
    f.fail_twice();
    f.finish_approved(2);
    f.settle();

    let mut json = serde_json::json!({});
    branch_suites::add_to_status_json(&f.conn, &mut json).unwrap();
    let row = &json["branch_suites"][0];
    assert_eq!(row["repo"], "alpha");
    assert_eq!(row["base_branch"], "main");
    let hold = &row["hold"];
    assert_eq!(hold["failing_tests"][0], "device: LoginTests.testSignIn");
    assert_eq!(hold["merged_prs"].as_array().unwrap().len(), 1, "{hold}");
    assert_eq!(hold["merged_prs"][0]["pr_number"], 42);
    assert_eq!(hold["merged_prs"][0]["ticket"], "alpha#1");

    let opts = QueueWaitOptions {
        timeout: Some(std::time::Duration::from_secs(5)),
        poll_interval: std::time::Duration::from_millis(10),
        exit_on: vec![QueueWaitEvent::BranchSuitesFailed],
        ..QueueWaitOptions::default()
    };
    let summary = crate::queue::wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {}).unwrap();
    assert_eq!(summary.outcome, QueueWaitOutcome::BranchSuitesFailed);
    assert_eq!(summary.outcome.exit_code(), 11);
    let json = crate::queue::wait_json(&summary);
    assert_eq!(
        json["branch_suites"][0]["hold"]["merged_prs"][0]["pr_number"],
        42
    );
    let text = crate::queue::format_queue_wait(&summary);
    assert!(text.contains("branch suites failed: alpha main"), "{text}");
    assert!(
        text.contains("merged since the last good commit: #42"),
        "{text}"
    );

    // With the cursor of that result, the same hold doesn't end the next wait (#4517).
    let opts = QueueWaitOptions {
        timeout: Some(std::time::Duration::from_millis(30)),
        since: Some(summary.cursor.clone()),
        ..opts
    };
    let seen = crate::queue::wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {}).unwrap();
    assert_eq!(seen.outcome, QueueWaitOutcome::Timeout);
    assert!(seen.branch_suites.is_empty());
    // And its own cursor still has the hold.
    let opts = QueueWaitOptions {
        since: Some(seen.cursor.clone()),
        ..opts
    };
    let again = crate::queue::wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {}).unwrap();
    assert_eq!(again.outcome, QueueWaitOutcome::Timeout);
}

#[test]
fn needs_you_lists_a_held_base_for_a_person() {
    let f = Fixture::with_suites(1, &suites(1, "main"));
    f.merge_each([1]);
    f.fail_twice();
    let needs = crate::needs_you::needs_you(&f.conn, &f.config).unwrap();
    let entry = needs
        .requests
        .iter()
        .find(|e| e.request.kind == crate::waits::PersonRequestKind::BranchSuitesFailed)
        .expect("the held base is listed");
    assert_eq!(entry.request.who(), crate::waits::Eligible::Person);
    assert_eq!(entry.about.repo.as_deref(), Some("alpha"));
    assert_eq!(entry.subject_label(), "alpha main");
}

#[test]
fn run_is_refused_for_a_base_the_setting_does_not_cover_or_that_is_no_branch_name() {
    let f = Fixture::with_suites(1, &suites(1, "main"));
    for (base, said) in [
        ("release/9", "doesn't cover"),
        ("--upload-pack=x", "not a valid base branch name"),
    ] {
        let err = branch_suites::request_run(
            &f.conn,
            &f.config,
            &*f.launcher,
            &f.alpha(),
            base,
            &Caller::person(),
            f.now.get(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(said), "{base}: {err}");
    }
}
