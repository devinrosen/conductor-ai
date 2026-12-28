use std::path::Path;

use runkon_flow::dsl::parse_workflow_str;

use super::*;
use crate::test_helpers::{create_test_conn, insert_test_wf_run, insert_test_wf_step, t0};

const WF: &str = r#"
workflow ship {
  meta {
    description = "ship"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  call implement {
    retries = 2
    max_turns = 40
  }
  script verify {
    run = "verify.sh"
  }
  call workflow review-pr
  gate human_review {
    prompt = "ok?"
  }
  parallel {
    call reviewer-a
    call reviewer-b
  }
}
"#;

fn def() -> WorkflowDef {
    parse_workflow_str(WF, "ship.wf").expect("the test workflow parses")
}

fn git(dir: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

/// A repository with one commit of `a.txt`.
fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    git(p, &["init", "-q"]);
    std::fs::write(p.join("a.txt"), "one\n").unwrap();
    git(p, &["add", "a.txt"]);
    git(p, &["commit", "-q", "-m", "init"]);
    dir
}

#[test]
fn the_snapshot_sees_a_change_and_no_change() {
    let dir = repo();
    let p = dir.path();
    let first = worktree_tree(p).expect("a tree");
    assert_eq!(
        worktree_tree(p).as_deref(),
        Some(first.as_str()),
        "no change"
    );

    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let second = worktree_tree(p).expect("a tree");
    assert_ne!(first, second);
    let diff = tree_diff(p, &first, &second).expect("a diff");
    assert_eq!(diff.files, 1);
    assert_eq!((diff.insertions, diff.deletions), (2, 0));
    assert_eq!(diff.paths, vec!["a.txt".to_string()]);
    assert!(tree_diff(p, &second, &second).unwrap().is_empty());

    // The real index is untouched: the change isn't staged.
    let out = std::process::Command::new("git")
        .args(["diff", "--cached", "--name-only"])
        .current_dir(p)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
}

#[test]
fn the_snapshot_counts_an_untracked_file() {
    let dir = repo();
    let p = dir.path();
    let before = worktree_tree(p).unwrap();
    std::fs::write(p.join("new.rs"), "fn main() {}\n").unwrap();
    let after = worktree_tree(p).unwrap();
    let diff = tree_diff(p, &before, &after).unwrap();
    assert_eq!(diff.files, 1);
    assert_eq!(diff.paths, vec!["new.rs".to_string()]);
}

#[test]
fn outside_a_repository_there_is_no_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(worktree_tree(dir.path()), None);
}

#[test]
fn numstat_counts_files_lines_and_binaries() {
    let diff = parse_numstat("10\t2\tsrc/a.rs\n-\t-\timg.png\n3\t0\tsrc/b.rs\n");
    assert_eq!(diff.files, 3);
    assert_eq!((diff.insertions, diff.deletions), (13, 2));
    assert_eq!(
        diff.describe(),
        "3 files, +13 -2 (src/a.rs, img.png, src/b.rs)"
    );
    let one = parse_numstat("1\t1\tx\n");
    assert_eq!(one.describe(), "1 file, +1 -1 (x)");
}

fn stop(follows: bool, diff: Option<TreeDiff>) -> TurnLimitStop {
    TurnLimitStop {
        id: "s".into(),
        workflow_run_id: "r".into(),
        step_id: "st".into(),
        step_name: "implement".into(),
        iteration: 0,
        turns: 100,
        limit: 100,
        tree: None,
        follows_stop: follows,
        diff,
        stopped_at: t0().to_rfc3339(),
    }
}

#[test]
fn the_reason_names_step_turns_limit_and_what_changed() {
    let changed = TreeDiff {
        files: 3,
        insertions: 120,
        deletions: 14,
        paths: vec!["src/a.rs".into(), "src/b.rs".into(), "src/c.rs".into()],
    };
    let text = stop_text("implement", 100, 100, Some(&stop(true, Some(changed))));
    assert_eq!(
        text,
        "stopped at its turn limit twice in a row at step implement (100 turns, limit 100); \
         since the last stop: 3 files, +120 -14 (src/a.rs, src/b.rs, src/c.rs)"
    );

    let text = stop_text(
        "implement",
        100,
        100,
        Some(&stop(true, Some(TreeDiff::default()))),
    );
    assert!(text.ends_with(NOTHING_CHANGED), "{text}");
    assert!(text.contains("twice in a row"), "{text}");

    let text = stop_text("implement", 100, 100, Some(&stop(true, None)));
    assert!(text.contains("unknown"), "{text}");

    let once = stop_text("implement", 100, 100, None);
    assert_eq!(
        once,
        "stopped at its turn limit at step implement (100 turns, limit 100)"
    );

    assert_eq!(
        queue_retry_command("alpha#7", "implement", 100),
        "conductor queue retry alpha#7 --from-step implement --max-turns 200"
    );
    assert_eq!(
        workflow_resume_command("R1", "implement", 100),
        "conductor workflow resume R1 --from-step implement --max-turns 200"
    );
}

#[test]
fn the_given_limit_comes_before_the_wf_file_and_the_config() {
    let agents = AgentsConfig::default();
    assert_eq!(effective_max_turns(Some(500), Some(40), &agents), Some(500));
    assert_eq!(effective_max_turns(None, Some(40), &agents), Some(40));
    assert_eq!(
        effective_max_turns(None, None, &agents),
        agents.workflow_max_turns(None)
    );
    let off = AgentsConfig {
        enforce_turn_limit: false,
        ..AgentsConfig::default()
    };
    assert_eq!(effective_max_turns(Some(500), None, &off), Some(500));
    // With nothing given, the resolution is the one there was before.
    assert_eq!(effective_max_turns(None, None, &off), None);
    assert_eq!(effective_max_turns(None, Some(40), &off), Some(40));
}

#[test]
fn a_limit_is_given_to_one_step_of_one_run_and_replaced() {
    let conn = create_test_conn();
    assert_eq!(step_turn_limit(&conn, "r1", "implement").unwrap(), None);
    set_step_turn_limit(&conn, "r1", "implement", 500, SET_BY_PERSON, t0()).unwrap();
    assert_eq!(
        step_turn_limit(&conn, "r1", "implement").unwrap(),
        Some(500)
    );
    assert_eq!(step_turn_limit(&conn, "r1", "review").unwrap(), None);
    assert_eq!(step_turn_limit(&conn, "r2", "implement").unwrap(), None);

    // Another step replaces it.
    set_step_turn_limit(&conn, "r1", "review", 50, SET_BY_AGENT, t0()).unwrap();
    assert_eq!(step_turn_limit(&conn, "r1", "implement").unwrap(), None);
    assert_eq!(step_turn_limit(&conn, "r1", "review").unwrap(), Some(50));

    replace_step_turn_limit(&conn, "r1", None, SET_BY_PERSON, t0()).unwrap();
    assert_eq!(step_turn_limit(&conn, "r1", "review").unwrap(), None);
}

#[test]
fn limits_replaced_by_a_refused_change_are_put_back() {
    let conn = create_test_conn();
    set_step_turn_limit(&conn, "r1", "implement", 500, SET_BY_AGENT, t0()).unwrap();
    let before = step_turn_limits(&conn, "r1").unwrap();
    assert_eq!(before.len(), 1);
    set_step_turn_limit(&conn, "r1", "review", 50, SET_BY_PERSON, t0()).unwrap();
    restore_step_turn_limits(&conn, "r1", &before).unwrap();
    assert_eq!(step_turn_limits(&conn, "r1").unwrap(), before);
    assert_eq!(
        step_turn_limit(&conn, "r1", "implement").unwrap(),
        Some(500)
    );
    assert_eq!(step_turn_limit(&conn, "r1", "review").unwrap(), None);
    restore_step_turn_limits(&conn, "r1", &[]).unwrap();
    assert!(step_turn_limits(&conn, "r1").unwrap().is_empty());
}

#[test]
fn a_retrys_limit_is_written_and_the_replaced_ones_returned() {
    let conn = create_test_conn();
    set_step_turn_limit(&conn, "r1", "implement", 500, SET_BY_AGENT, t0()).unwrap();
    let before = step_turn_limits(&conn, "r1").unwrap();

    // No limit: the run's limits are cleared, and the old ones come back to put back.
    let previous = give_retry_turns(&conn, "r1", None, SET_BY_PERSON, t0())
        .unwrap()
        .unwrap();
    assert_eq!(previous, before);
    assert!(step_turn_limits(&conn, "r1").unwrap().is_empty());
    restore_step_turn_limits(&conn, "r1", &previous).unwrap();
    assert_eq!(step_turn_limits(&conn, "r1").unwrap(), before);
}

#[test]
fn every_surface_reads_max_turns_the_same_way() {
    use serde_json::json;

    for none in [None, Some(&json!(null))] {
        assert_eq!(parse_max_turns(none), Ok(None));
    }
    assert_eq!(parse_max_turns(Some(&json!(500))), Ok(Some(500)));
    assert_eq!(parse_max_turns(Some(&json!("500"))), Ok(Some(500)));
    assert_eq!(
        parse_max_turns(Some(&json!(0))),
        Err(MAX_TURNS_AT_LEAST_ONE.to_string())
    );
    for bad in [
        json!("many"),
        json!(-3),
        json!(2.5),
        json!(5_000_000_000u64),
    ] {
        assert_eq!(
            parse_max_turns(Some(&bad)),
            Err(MAX_TURNS_WHOLE_NUMBER.to_string()),
            "{bad}"
        );
    }
}

#[test]
fn max_turns_needs_an_agent_step_and_one_or_more() {
    let def = def();
    assert_eq!(check_max_turns(Some(&def), Some("implement"), 500), Ok(()));
    assert_eq!(check_max_turns(Some(&def), Some("reviewer-b"), 5), Ok(()));
    assert_eq!(
        check_max_turns(Some(&def), Some("implement"), 0),
        Err(MAX_TURNS_AT_LEAST_ONE.to_string())
    );
    assert_eq!(
        check_max_turns(Some(&def), None, 500),
        Err(MAX_TURNS_NEEDS_STEP.to_string())
    );
    for (step, words) in [
        ("verify", "a script step"),
        ("workflow:review-pr", "a child workflow"),
        ("human_review", "a gate"),
    ] {
        let err = check_max_turns(Some(&def), Some(step), 500).unwrap_err();
        assert!(err.contains(words), "{step}: {err}");
        assert!(
            err.contains("--max-turns applies to an agent step"),
            "{err}"
        );
    }
    let err = check_max_turns(Some(&def), Some("nope"), 500).unwrap_err();
    assert!(err.contains("no step nope"), "{err}");
}

#[test]
fn the_check_reads_the_runs_definition() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "r1", "ship", "failed", None);
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?1 WHERE id = 'r1'",
        [serde_json::to_string(&def()).unwrap()],
    )
    .unwrap();
    assert_eq!(
        check_max_turns_for_run(&conn, "r1", Some("implement"), 500).unwrap(),
        Ok(())
    );
    assert!(check_max_turns_for_run(&conn, "r1", Some("verify"), 500)
        .unwrap()
        .is_err());
}

fn turn_limit_cause_json(turns: u32) -> String {
    StepFailureCause::TurnLimit {
        turns,
        limit: turns,
    }
    .to_json()
}

/// An attempt of `implement` at retry `retry`, failed at its turn limit.
fn stopped_attempt(conn: &Connection, id: &str, retry: i64, started: &str) {
    insert_test_wf_step(
        conn,
        id,
        "r1",
        "implement",
        "actor",
        "failed",
        0,
        started,
        None,
        Some("turn_cap_reached: 100 turns"),
    );
    conn.execute(
        "UPDATE workflow_run_steps SET retry_count = ?1, failure_cause = ?2 WHERE id = ?3",
        rusqlite::params![retry, turn_limit_cause_json(100), id],
    )
    .unwrap();
}

#[test]
fn a_second_stop_in_a_row_records_what_changed_since_the_first() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "r1", "ship", "running", None);
    let dir = repo();
    let p = dir.path();

    stopped_attempt(&conn, "a0", 0, "2026-01-01T00:00:01Z");
    let first = note_stop(&conn, "a0", p, worktree_tree(p), 100, 100, t0())
        .unwrap()
        .unwrap();
    assert!(!first.follows_stop, "nothing stopped before it");
    assert!(first.tree.is_some());
    assert_eq!(first.diff, None);

    std::fs::write(p.join("a.txt"), "one\ntwo\n").unwrap();
    stopped_attempt(&conn, "a1", 1, "2026-01-01T00:00:02Z");
    let second = note_stop(&conn, "a1", p, worktree_tree(p), 100, 100, t0())
        .unwrap()
        .unwrap();
    assert!(second.follows_stop);
    let diff = second.diff.clone().expect("a diff");
    assert_eq!((diff.files, diff.insertions), (1, 1));
    assert_eq!(stop_for_step(&conn, "a1").unwrap(), Some(second));

    // A third, with no change since the second.
    stopped_attempt(&conn, "a2", 2, "2026-01-01T00:00:03Z");
    let third = note_stop(&conn, "a2", p, worktree_tree(p), 100, 100, t0())
        .unwrap()
        .unwrap();
    assert_eq!(third.diff, Some(TreeDiff::default()));
    let step = crate::workflow::get_step_by_id(&conn, "a2")
        .unwrap()
        .unwrap();
    let text = describe_step(&conn, &step).unwrap();
    assert!(text.contains("twice in a row"), "{text}");
    assert!(text.ends_with(NOTHING_CHANGED), "{text}");
}

#[test]
fn the_reason_of_a_stop_names_the_stuck_sign_seen_on_the_step() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "r1", "ship", "failed", None);
    stopped_attempt(&conn, "a0", 0, "2026-01-01T00:00:01Z");
    let step = crate::workflow::get_step_by_id(&conn, "a0")
        .unwrap()
        .unwrap();
    let plain = describe_step(&conn, &step).unwrap();
    assert!(!plain.contains("seen:"), "{plain}");

    let seen = crate::workflow::stuck_signs::StuckSignSeen {
        sign: crate::workflow::stuck_signs::StuckSign::NoChange,
        run_id: "r1".to_string(),
        step_name: "implement".to_string(),
        iteration: 0,
        step_id: "a0".to_string(),
        agent_run_id: None,
        detail: "no change to the worktree in 20 turns (turns 61\u{2013}80)".to_string(),
        turn: 80,
        seen_at: "2026-01-01T00:00:05Z".to_string(),
    };
    assert!(crate::workflow::stuck_signs::record(&conn, &seen).unwrap());
    let text = describe_step(&conn, &step).unwrap();
    assert_eq!(
        text,
        format!("{plain}; seen: no change to the worktree in 20 turns (turns 61\u{2013}80)")
    );
}

#[test]
fn an_attempt_that_went_on_is_continued_not_failed() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "r1", "ship", "completed", None);
    stopped_attempt(&conn, "a0", 0, "2026-01-01T00:00:01Z");
    insert_test_wf_step(
        &conn,
        "a1",
        "r1",
        "implement",
        "actor",
        "completed",
        0,
        "2026-01-01T00:00:02Z",
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET retry_count = 1 WHERE id = 'a1'",
        [],
    )
    .unwrap();
    let steps = crate::workflow::get_workflow_steps(&conn, "r1").unwrap();
    let a0 = steps.iter().find(|s| s.id == "a0").unwrap();
    let a1 = steps.iter().find(|s| s.id == "a1").unwrap();
    assert_eq!(continued_after(a0, &steps), Some(100));
    assert_eq!(continued_label(100), "continued after 100 turns");
    assert_eq!(continued_after(a1, &steps), None, "the success is itself");

    // Alone, the stop is the failure it is.
    let only: Vec<_> = steps.iter().filter(|s| s.id == "a0").cloned().collect();
    assert_eq!(continued_after(&only[0], &only), None);
}

#[test]
fn the_snapshot_seeded_from_the_real_index_matches_one_from_head() {
    let dir = repo();
    let p = dir.path();
    // A staged change, an unstaged one and an untracked file: the tree is the worktree either way.
    std::fs::write(p.join("a.txt"), "one\ntwo\n").unwrap();
    git(p, &["add", "a.txt"]);
    std::fs::write(p.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(p.join("new.rs"), "fn main() {}\n").unwrap();
    let seeded = worktree_tree(p).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let index = tmp.path().join("index");
    git_in(p, Some(&index), &["read-tree", "HEAD"]).unwrap();
    git_in(p, Some(&index), &["add", "-A"]).unwrap();
    let from_head = git_in(p, Some(&index), &["write-tree"]).unwrap();
    assert_eq!(seeded, from_head.trim());
}

#[test]
fn a_repository_without_a_commit_still_has_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    git(p, &["init", "-q"]);
    std::fs::write(p.join("a.txt"), "one\n").unwrap();
    assert!(worktree_tree(p).is_some());
}
