//! Unit tests of the pieces of [`super`]: the runner's decisions over the fixture are in
//! `queue/runkon/host_tests/branch_suites.rs`.

use super::*;
use crate::test_helpers::{assert_steps_looked_up_by_run, seed_workflow_run_on_worktree, setup_db};
use crate::workflow::WorkflowRunStatus;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn merge<'a>(item: &'a str, base: &'a str) -> Merge<'a> {
    Merge {
        repo_id: "r1",
        base,
        item_id: item,
        ticket: "test-repo#1",
        pr_number: Some(10),
    }
}

#[test]
fn the_worktree_name_keeps_only_the_characters_a_worktree_name_may_have() {
    assert_eq!(worktree_name("main"), "test-branch-suites-main");
    assert_eq!(
        worktree_name("release/0.47.0"),
        "test-branch-suites-release-0.47.0"
    );
    assert_eq!(worktree_name("a b:c"), "test-branch-suites-a-b-c");
}

#[test]
fn a_merge_is_counted_once_and_only_into_a_matching_base() {
    let conn = setup_db();
    let setting = BranchSuitesConfig::new(3, "release/*");
    assert!(!record_merge(&conn, None, &merge("i1", "release/1.0"), now()).unwrap());
    assert!(!record_merge(&conn, Some(&setting), &merge("i1", "main"), now()).unwrap());
    assert!(read_state(&conn, "r1", "main").unwrap().is_none());

    assert!(record_merge(&conn, Some(&setting), &merge("i1", "release/1.0"), now()).unwrap());
    assert!(!record_merge(&conn, Some(&setting), &merge("i1", "release/1.0"), now()).unwrap());
    assert!(record_merge(&conn, Some(&setting), &merge("i2", "release/1.0"), now()).unwrap());
    let merges = merges_since_good(&conn, "r1", "release/1.0").unwrap();
    assert_eq!(merges.len(), 2);
    assert_eq!(merges[0].label(), "#10");
    assert!(read_state(&conn, "r1", "release/1.0").unwrap().is_some());
}

#[test]
fn a_merged_pr_is_labelled_by_its_pr_then_its_ticket_then_its_item() {
    let pr = |pr_number, ticket: Option<&str>| MergedPr {
        seq: 1,
        item_id: "item".to_string(),
        ticket: ticket.map(str::to_string),
        pr_number,
        merged_at: String::new(),
    };
    assert_eq!(pr(Some(7), Some("r#1")).label(), "#7");
    assert_eq!(pr(None, Some("r#1")).label(), "r#1");
    assert_eq!(pr(None, None).label(), "item");
}

#[test]
fn should_start_waits_for_the_count_and_never_while_paused_running_or_held() {
    let setting = BranchSuitesConfig::new(3, "main");
    let state = SuitesState::new("r1", "main");
    assert!(!should_start(&setting, &state, 2, false, now()));
    assert!(should_start(&setting, &state, 3, false, now()));
    assert!(!should_start(&setting, &state, 3, true, now()), "paused");

    let running = SuitesState {
        run_id: Some("run".to_string()),
        ..state.clone()
    };
    assert!(!should_start(&setting, &running, 3, false, now()));
    let held = SuitesState {
        held_at: Some(stored(now())),
        ..state.clone()
    };
    assert!(!should_start(&setting, &held, 3, false, now()));

    // After --accept, the next merge starts a run.
    let accepted = SuitesState {
        run_after_next_merge: true,
        ..state.clone()
    };
    assert!(!should_start(&setting, &accepted, 0, false, now()));
    assert!(should_start(&setting, &accepted, 1, false, now()));

    // A run that is wanted again starts whatever the count, but not before retry_after.
    let again = SuitesState {
        attempt: 1,
        retry_after: Some(stored(now() + Duration::minutes(NOT_RUN_RETRY_MINUTES))),
        ..state
    };
    assert!(!should_start(&setting, &again, 0, false, now()));
    let later = now() + Duration::minutes(NOT_RUN_RETRY_MINUTES + 1);
    assert!(should_start(&setting, &again, 0, false, later));
}

#[test]
fn at_the_release_no_number_of_merges_starts_a_run_and_neither_does_accept() {
    let setting = BranchSuitesConfig::at_release("main");
    let state = SuitesState::new("r1", "main");
    for count in [0, 1, 3, 5, 1000] {
        assert!(
            !should_start(&setting, &state, count, false, now()),
            "{count} merges"
        );
    }
    // After --accept, the next merge doesn't start one either.
    let accepted = SuitesState {
        run_after_next_merge: true,
        ..state.clone()
    };
    for count in [1, 1000] {
        assert!(!should_start(&setting, &accepted, count, false, now()));
    }
    // A --run that never got to its checks starts again, as with a number.
    let again = SuitesState {
        attempt: 2,
        ..state
    };
    assert!(should_start(&setting, &again, 0, false, now()));
}

fn status_row(merges_between_runs: Option<u32>, runs_only_at_release: bool) -> BranchSuitesStatus {
    BranchSuitesStatus {
        repo: "alpha".to_string(),
        base_branch: "release/1.0".to_string(),
        merges_between_runs,
        runs_only_at_release,
        base_glob: Some("release/*".to_string()),
        setting_error: None,
        merges_counted: 7,
        last_good_sha: None,
        last_good_kind: None,
        run_id: None,
        run_sha: None,
        attempt: 0,
        last_run_id: None,
        last_result: None,
        last_failures: Vec::new(),
        retry_after: None,
        run_after_next_merge: false,
        merged_prs: Vec::new(),
        hold: None,
    }
}

#[test]
fn the_status_says_the_suites_run_only_at_the_release() {
    let text = format_status(&status_row(None, true));
    assert!(
        text.starts_with("alpha release/1.0: only at the release (base_branch = \"release/*\")\n"),
        "{text}"
    );
    assert!(!text.contains("every"), "{text}");
    // The merges are still counted.
    assert!(text.contains("merges counted: 7"), "{text}");
    let text = format_status(&status_row(Some(4), false));
    assert!(text.contains("every 4 merges"), "{text}");
}

fn run_with(conn: &Connection, status: WorkflowRunStatus, output: Option<&str>) -> String {
    let run = seed_workflow_run_on_worktree(conn, "w1", WORKFLOW, status, None, None);
    if let Some(output) = output {
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration, structured_output) \
             VALUES (?1, ?2, ?3, 'script', 'completed', 0, '2026-01-01T00:00:00Z', 0, ?4)",
            rusqlite::params![format!("{run}-step"), run, STEP, output],
        )
        .unwrap();
    }
    run
}

#[test]
fn classify_run_reads_the_device_steps_result() {
    let conn = setup_db();
    let going = run_with(&conn, WorkflowRunStatus::Running, None);
    assert_eq!(classify_run(&conn, &going).unwrap(), RunEnd::Going);

    let passed = run_with(
        &conn,
        WorkflowRunStatus::Completed,
        Some(r#"{"passed":true}"#),
    );
    assert_eq!(classify_run(&conn, &passed).unwrap(), RunEnd::Passed);

    let failed = run_with(
        &conn,
        WorkflowRunStatus::Failed,
        Some(r#"{"passed":false,"failures":["device: A.testB"]}"#),
    );
    assert_eq!(
        classify_run(&conn, &failed).unwrap(),
        RunEnd::Failed(vec!["device: A.testB".to_string()])
    );
    // A failure that names nothing names the step.
    let bare = run_with(
        &conn,
        WorkflowRunStatus::Failed,
        Some(r#"{"passed":false}"#),
    );
    assert_eq!(
        classify_run(&conn, &bare).unwrap(),
        RunEnd::Failed(vec![STEP.to_string()])
    );

    let cancelled = run_with(&conn, WorkflowRunStatus::Cancelled, None);
    assert!(matches!(
        classify_run(&conn, &cancelled).unwrap(),
        RunEnd::NotRun(_)
    ));
    assert!(matches!(
        classify_run(&conn, "no-such-run").unwrap(),
        RunEnd::NotRun(_)
    ));
}

#[test]
fn the_step_output_lookup_goes_by_run() {
    let conn = setup_db();
    assert_steps_looked_up_by_run(&conn, STEP_OUTPUT_SQL);
}

#[test]
fn the_retry_command_has_one_form_with_and_without_run() {
    assert_eq!(
        retry_command("repo", "release/1", false),
        "conductor queue branch-suites repo --base release/1"
    );
    assert_eq!(
        retry_command("repo", "release/1", true),
        "conductor queue branch-suites repo --base release/1 --run"
    );
}

#[test]
fn a_base_name_that_git_would_read_as_an_option_or_that_is_no_ref_is_refused() {
    for bad in ["", "--upload-pack=x", "-b", "a b", "a..b", "x~1"] {
        let err = check_base_name(bad).unwrap_err().to_string();
        assert!(err.contains("not a valid base branch name"), "{bad}: {err}");
    }
    check_base_name("release/0.47.0").unwrap();
}

#[test]
fn the_workflow_defaults_since_to_the_ref_that_plans_every_device_check() {
    let wf = include_str!("../../../../.conductor/workflows/branch-suites.wf");
    assert!(
        wf.contains(&format!("since default = \"{NO_GOOD_COMMIT}\"")),
        "branch-suites.wf must default `since` to NO_GOOD_COMMIT"
    );
}

/// The stored state of `r1`'s `base` after a run that passed: nothing left to do.
fn passed_state(base: &str) -> SuitesState {
    SuitesState {
        last_good_sha: Some("abc1234".to_string()),
        last_good_kind: Some("passed".to_string()),
        last_run_id: Some("old-run".to_string()),
        last_result: Some("passed".to_string()),
        ..SuitesState::new("r1", base)
    }
}

fn unfinished_on(bases: &[(&str, &str)]) -> HashSet<(String, String)> {
    bases
        .iter()
        .map(|(repo, base)| (repo.to_string(), base.to_string()))
        .collect()
}

#[test]
fn a_base_with_an_unfinished_item_is_current() {
    let state = passed_state("release/1.0");
    assert!(state.is_current(&unfinished_on(&[("r1", "release/1.0")])));
    // An unfinished item of another repo or onto another base doesn't make it current.
    assert!(!state.is_current(&unfinished_on(&[("r2", "release/1.0"), ("r1", "main")])));
}

#[test]
fn a_base_with_a_run_going_on_is_current() {
    let state = SuitesState {
        run_id: Some("run".to_string()),
        ..passed_state("release/1.0")
    };
    assert!(state.is_current(&HashSet::new()));
}

#[test]
fn a_base_whose_run_starts_again_later_is_current() {
    let state = SuitesState {
        retry_after: Some(stored(now())),
        last_result: Some("not_run".to_string()),
        ..passed_state("release/1.0")
    };
    assert!(state.is_current(&HashSet::new()));
}

#[test]
fn a_held_base_with_no_item_left_is_current() {
    let state = SuitesState {
        held_at: Some(stored(now())),
        held_sha: Some("def5678".to_string()),
        last_result: Some("failed".to_string()),
        ..passed_state("release/1.0")
    };
    assert!(state.is_current(&HashSet::new()));
}

#[test]
fn a_base_with_only_finished_items_is_not_current() {
    let conn = setup_db();
    crate::queue::insert_merged_ticket(&conn, "r1", "1", "release/1.0", now());
    let unfinished = crate::queue::store::unfinished_bases(&conn).unwrap();
    assert!(unfinished.is_empty(), "{unfinished:?}");
    assert!(!passed_state("release/1.0").is_current(&unfinished));
}

#[test]
fn status_rows_shown_lists_the_current_bases_and_counts_the_others_in_scope() {
    let conn = setup_db();
    crate::queue::insert_item_on_base(&conn, "r1", "1", "release/2.0", now());
    crate::queue::insert_merged_ticket(&conn, "r1", "2", "release/1.0", now());
    for base in ["release/1.0", "release/2.0"] {
        write_state(&conn, &passed_state(base)).unwrap();
    }
    let bases = |rows: &SuitesRows| -> Vec<String> {
        rows.rows.iter().map(|r| r.base_branch.clone()).collect()
    };

    let current = status_rows_shown(&conn, SuitesShown::Current, |_, _| true).unwrap();
    assert_eq!(bases(&current), ["release/2.0"]);
    assert_eq!(current.left_out, 1);

    let all = status_rows_shown(&conn, SuitesShown::All, |_, _| true).unwrap();
    assert_eq!(bases(&all), ["release/1.0", "release/2.0"]);
    assert_eq!(all.left_out, 0);
    // The same rows, field for field, as every base on record.
    assert_eq!(all.rows, status_rows(&conn).unwrap());

    // The scope narrows the list and the count alike.
    let only_old = |repo: &str, base: &str| repo == "test-repo" && base == "release/1.0";
    let current = status_rows_shown(&conn, SuitesShown::Current, only_old).unwrap();
    assert!(current.rows.is_empty());
    assert_eq!(current.left_out, 1);
    let current =
        status_rows_shown(&conn, SuitesShown::Current, |_, b| b == "release/2.0").unwrap();
    assert_eq!(bases(&current), ["release/2.0"]);
    assert_eq!(current.left_out, 0);
    let all = status_rows_shown(&conn, SuitesShown::All, only_old).unwrap();
    assert_eq!(bases(&all), ["release/1.0"]);
    let other_repo = status_rows_shown(&conn, SuitesShown::Current, |r, _| r == "beta").unwrap();
    assert_eq!(other_repo, SuitesRows::default());
}
