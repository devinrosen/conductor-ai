use std::path::Path;

use rusqlite::Connection;

use super::*;
use crate::test_helpers::{
    git_fixture, git_rev, insert_test_step_output, insert_test_wf_run, insert_test_wf_step,
    setup_db, write_fixture,
};

/// A worktree whose PR head (`head`) has the fix agent's one commit on top (`fix`).
struct Worktree {
    dir: tempfile::TempDir,
    head: String,
    fix: String,
}

impl Worktree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git_fixture(dir.path(), &["init", "-q"]);
        let tree = Self {
            dir,
            head: String::new(),
            fix: String::new(),
        };
        tree.commit("a.txt", "base\n", "base");
        let head = tree.commit("a.txt", "feature\n", "feature");
        let fix = tree.commit("a.txt", "fixed\n", "fix: the failed criterion");
        Self { head, fix, ..tree }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn commit(&self, file: &str, text: &str, message: &str) -> String {
        write_fixture(self.path(), file, text);
        git_fixture(self.path(), &["add", "-A"]);
        git_fixture(self.path(), &["commit", "-q", "-m", message]);
        git_rev(self.path(), "HEAD")
    }

    fn git(&self, args: &[&str]) {
        git_fixture(self.path(), args);
    }
}

/// A `prepare-merge` run `root` that failed in its `fix-failed-verification` child `fix`, whose
/// `check-acceptance-fix` recorded `fix_head` on top of `head_sha`, and whose verify failed
/// before the push: the interruption between the fix commit and the push.
fn interrupted(conn: &Connection, root: &str, fix: &str, head_sha: &str, fix_head: &str) {
    insert_test_wf_run(conn, root, "prepare-merge", "failed", Some("Step failed"));
    insert_test_wf_run(conn, fix, FIX_WORKFLOW, "failed", Some("Step failed"));
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2, inputs = ?3 WHERE id = ?1",
        rusqlite::params![
            fix,
            root,
            serde_json::json!({
                "head_sha": head_sha, "pr_number": "7", "base_branch": "main",
                "first_verification": "{\"failed_criteria\":[]}", "linked_issues": "3",
                "person_note": "", "sent_back": "",
            })
            .to_string()
        ],
    )
    .unwrap();
    let output = serde_json::json!({
        "markers": [], "context": "safe",
        "fix_report": "{\"fixes\":[],\"test_changes\":[],\"summary\":\"s\"}",
        "fix_head": fix_head,
        "fix_commits": serde_json::json!([{"sha": fix_head, "subject": "fix: the failed criterion"}]).to_string(),
    });
    insert_test_step_output(
        conn,
        &format!("{fix}-check"),
        fix,
        CHECK_STEP,
        "script",
        1,
        "2026-01-01T00:00:01Z",
        "[]",
        &output.to_string(),
    );
    insert_test_wf_step(
        conn,
        &format!("{fix}-verify"),
        fix,
        "workflow:verify",
        "workflow",
        "failed",
        2,
        "2026-01-01T00:00:02Z",
        None,
        Some("interrupted"),
    );
}

fn step(conn: &Connection, run: &str, name: &str, status: &str, output: &str) {
    let id = format!("{run}-{name}");
    insert_test_wf_step(
        conn,
        &id,
        run,
        name,
        "script",
        status,
        3,
        "2026-01-01T00:00:03Z",
        None,
        None,
    );
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?2 WHERE id = ?1",
        [id.as_str(), output],
    )
    .unwrap();
}

fn recorded(conn: &Connection, tree: &Worktree) -> InterruptedFix {
    interrupted(conn, "p1", "f1", &tree.head, &tree.fix);
    recorded_fix(conn, "p1").unwrap().expect("a recorded fix")
}

#[test]
fn a_fix_committed_and_not_pushed_is_found_and_can_be_continued() {
    let conn = setup_db();
    let tree = Worktree::new();
    let fix = recorded(&conn, &tree);
    assert_eq!(fix.run_id, "f1");
    assert_eq!(fix.head_sha, tree.head);
    assert_eq!(fix.fix_head, tree.fix);
    assert_eq!(fix.pr_number, "7");
    assert_eq!(fix.linked_issues, "3");
    assert_eq!(
        fix_state(tree.path(), &fix),
        Some(FixState::Continuable {
            commits: vec![LocalCommit {
                sha: tree.fix.clone(),
                subject: "fix: the failed criterion".to_string(),
            }],
        })
    );
    // The input continue-fix.sh reads has every recorded value.
    let input: serde_json::Value = serde_json::from_str(&continue_fix_input(&fix)).unwrap();
    assert_eq!(input["run_id"], "f1");
    assert_eq!(input["head_sha"], tree.head.as_str());
    assert_eq!(input["fix_head"], tree.fix.as_str());
    assert_eq!(input["pr_number"], "7");
    assert_eq!(input["base_branch"], "main");
    let commits: serde_json::Value =
        serde_json::from_str(input["fix_commits"].as_str().unwrap()).unwrap();
    assert_eq!(commits[0]["sha"], tree.fix.as_str());
    let report: serde_json::Value =
        serde_json::from_str(input["fix_report"].as_str().unwrap()).unwrap();
    assert_eq!(report["summary"], "s");
}

#[test]
fn a_commit_the_fix_didnt_make_is_refused_and_named() {
    let conn = setup_db();
    let tree = Worktree::new();
    let fix = recorded(&conn, &tree);
    let mine = tree.commit("b.txt", "b\n", "a hand commit");
    let Some(FixState::NotContinuable { reason, commits }) = fix_state(tree.path(), &fix) else {
        panic!("not refused");
    };
    assert!(reason.contains("commits the fix didn't make"), "{reason}");
    let shas: Vec<&str> = commits.iter().map(|c| c.sha.as_str()).collect();
    assert_eq!(shas, [tree.fix.as_str(), mine.as_str()]);
    assert!(named_commits(&commits).contains(&format!("`{}` a hand commit", short(&mine))));
}

#[test]
fn a_diverged_branch_is_refused() {
    let conn = setup_db();
    let tree = Worktree::new();
    let fix = recorded(&conn, &tree);
    tree.git(&["reset", "-q", "--hard", "HEAD~2"]);
    tree.commit("c.txt", "c\n", "diverged");
    let Some(FixState::NotContinuable { reason, .. }) = fix_state(tree.path(), &fix) else {
        panic!("not refused");
    };
    assert!(reason.contains("diverged from the PR head"), "{reason}");
}

#[test]
fn uncommitted_changes_are_refused() {
    let conn = setup_db();
    let tree = Worktree::new();
    let fix = recorded(&conn, &tree);
    write_fixture(tree.path(), "a.txt", "changed\n");
    let Some(FixState::NotContinuable { reason, commits }) = fix_state(tree.path(), &fix) else {
        panic!("not refused");
    };
    assert!(reason.contains("uncommitted changes"), "{reason}");
    assert_eq!(commits.len(), 1);
}

#[test]
fn a_checkout_back_on_the_pr_head_has_nothing_to_continue() {
    let conn = setup_db();
    let tree = Worktree::new();
    let fix = recorded(&conn, &tree);
    tree.git(&["reset", "-q", "--hard", &tree.head]);
    assert_eq!(fix_state(tree.path(), &fix), None);
}

#[test]
fn a_pushed_fix_is_no_interrupted_fix() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    step(&conn, "f1", PUSH_STEP, "completed", "{}");
    assert_eq!(recorded_fix(&conn, "p1").unwrap(), None);
}

#[test]
fn a_push_that_failed_leaves_the_fix_interrupted() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    step(&conn, "f1", PUSH_STEP, "failed", "");
    assert!(recorded_fix(&conn, "p1").unwrap().is_some());
}

#[test]
fn a_criterion_sent_to_a_person_records_no_fix() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    // accept_unverified: the checkout went back to the PR head, and nothing is recorded.
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?2 WHERE id = ?1",
        [
            "f1-check",
            r#"{"markers":["accept_unverified"],"context":"c","fix_report":"","unverified_criterion":"{}"}"#,
        ],
    )
    .unwrap();
    assert_eq!(recorded_fix(&conn, "p1").unwrap(), None);
}

#[test]
fn a_fix_from_before_the_record_is_not_found() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?2 WHERE id = ?1",
        [
            "f1-check",
            r#"{"markers":[],"context":"c","fix_report":"{}"}"#,
        ],
    )
    .unwrap();
    assert_eq!(recorded_fix(&conn, "p1").unwrap(), None);
}

#[test]
fn a_fix_in_an_older_merge_run_is_not_the_items() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    // The item's last merge run is another, with no fix.
    insert_test_wf_run(&conn, "p2", "prepare-merge", "failed", Some("Step failed"));
    assert_eq!(recorded_fix(&conn, "p2").unwrap(), None);
    let found = recorded_fixes(&conn, &["p1", "p2"]).unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["p1"]);
}

#[test]
fn a_continued_fix_that_was_interrupted_again_is_found() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    // The continued run has no check-acceptance-fix, only continued-fix with the same record.
    conn.execute(
        "UPDATE workflow_run_steps SET step_name = ?2 WHERE id = ?1",
        ["f1-check", CONTINUED_STEP],
    )
    .unwrap();
    let fix = recorded_fix(&conn, "p1").unwrap().expect("a recorded fix");
    assert_eq!(fix.fix_head, tree.fix);
}

#[test]
fn the_newest_fix_run_of_the_tree_decides() {
    let conn = setup_db();
    let tree = Worktree::new();
    interrupted(&conn, "p1", "f1", &tree.head, &tree.fix);
    // A later fix run in the same tree, which pushed.
    insert_test_wf_run(&conn, "f2", FIX_WORKFLOW, "completed", None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = 'p1', started_at = '2026-01-01T01:00:00Z' \
         WHERE id = 'f2'",
        [],
    )
    .unwrap();
    assert_eq!(recorded_fix(&conn, "p1").unwrap(), None);
}

#[test]
fn the_fix_runs_steps_are_looked_up_by_run() {
    let conn = setup_db();
    crate::test_helpers::assert_steps_looked_up_by_run(&conn, &fixes_sql());
}

#[test]
fn a_branch_that_origin_has_matches_it() {
    let tree = Worktree::new();
    assert!(!branch_matches_origin(tree.path(), "feat"));
    tree.git(&["update-ref", "refs/remotes/origin/feat", "HEAD"]);
    assert!(branch_matches_origin(tree.path(), "feat"));
    tree.commit("b.txt", "b\n", "more");
    assert!(!branch_matches_origin(tree.path(), "feat"));
}

/// The queue finds the refusal of a branch that isn't the PR head in a parked reason by its
/// words, so every text of it keeps them.
#[test]
fn every_refusal_of_a_branch_that_isnt_the_pr_head_has_the_words_the_queue_reads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for file in [
        ".conductor/scripts/pr-ready-rules.py",
        ".conductor/scripts/continue-fix.sh",
        "conductor-core/src/pipeline/pr_ready.rs",
    ] {
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        assert!(text.contains(HEAD_NOT_PUSHED), "{file}");
    }
}
