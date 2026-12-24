//! What a person's acceptance covers and how long it holds (#4312), on scratch git repos.

use tempfile::TempDir;

use super::*;
use crate::pipeline::review_state::SignOffReply;
use crate::test_helpers::{git_fixture, git_rev, write_fixture};

const GATES: &str = "src/gates.rs";
const NOTES: &str = "notes.txt";
const SEVEN: [&str; 7] = [
    "asks_at_the_gate",
    "caches_the_token",
    "folds_old_comments",
    "groups_by_owner",
    "keeps_the_order",
    "logs_each_retry",
    "reads_the_config",
];

/// A PR branch `pr` in a repo whose base is `main`.
struct Pr {
    dir: TempDir,
}

impl Pr {
    /// `files` are the base's.
    fn new(files: &[(&str, &str)]) -> Self {
        let pr = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        pr.git(&["init", "-q"]);
        pr.commit(files);
        pr.git(&["checkout", "-q", "-b", "pr"]);
        pr
    }

    fn git(&self, args: &[&str]) {
        git_fixture(self.dir.path(), args);
    }

    /// Commit `files` on the current branch and return the commit.
    fn commit(&self, files: &[(&str, &str)]) -> String {
        for (path, content) in files {
            write_fixture(self.dir.path(), path, content);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "c"]);
        self.head()
    }

    fn head(&self) -> String {
        git_rev(self.dir.path(), "HEAD")
    }

    fn history(&self) -> TestHistory<'_> {
        TestHistory::new(self.dir.path(), "main", None)
    }

    fn state(&self, records: &[AcceptedTest]) -> AcceptedState {
        self.history().state_at("HEAD", records).unwrap()
    }
}

/// A Rust file with these tests, three lines each.
fn rust(names: &[&str]) -> String {
    names
        .iter()
        .map(|n| format!("#[test]\nfn {n}() {{}}\n\n"))
        .collect()
}

fn js(names: &[&str]) -> String {
    names
        .iter()
        .map(|n| format!("it('{n}', () => {{}});\n"))
        .collect()
}

const DEVIN: AcceptedBy = AcceptedBy {
    who: "devin",
    at: "2026-01-02T01:00:00Z",
    via: AcceptedVia::ReviewStop,
    url: None,
};

/// What a gate accepts at `commit` that shows a sign-off finding for each of `names` in `file`.
fn accept(pr: &Pr, commit: &str, file: &str, names: &[&str]) -> Vec<AcceptedTest> {
    let messages: Vec<String> = names
        .iter()
        .map(|n| format!("Removed test `{n}` has no cited decision."))
        .collect();
    let shown: Vec<AboutTest> = messages
        .iter()
        .map(|message| AboutTest {
            file,
            line: 0,
            message,
        })
        .collect();
    pr.history().gate_covers(commit, &shown, &DEVIN).unwrap()
}

fn accepted_names(state: &AcceptedState) -> Vec<&str> {
    let tests = state.accepted_tests.iter();
    tests.map(|a| a.test.name.as_str()).collect()
}

fn open_names(state: &AcceptedState) -> Vec<&str> {
    state.open_tests.iter().map(|t| t.name.as_str()).collect()
}

#[test]
fn accepted_tests_stay_accepted_over_a_conflict_merge_and_a_new_removal_is_open() {
    let mut all = SEVEN.to_vec();
    all.extend(["stops_on_error", "stays"]);
    let pr = Pr::new(&[(GATES, &rust(&all)), (NOTES, "base\n")]);
    let accepted_at = pr.commit(&[
        (GATES, &rust(&["stops_on_error", "stays"])),
        (NOTES, "pr\n"),
    ]);
    let records = accept(&pr, &accepted_at, GATES, &SEVEN);
    assert_eq!(records.len(), 7);
    assert!(records.iter().all(|r| r.count == 1
        && r.commit == accepted_at
        && r.accepted_by == "devin"
        && r.via == AcceptedVia::ReviewStop));

    // The base changes the other file too, and the merge resolves the conflict there.
    pr.git(&["checkout", "-q", "main"]);
    pr.commit(&[(NOTES, "main\n")]);
    pr.git(&["checkout", "-q", "pr"]);
    pr.git(&["merge", "-q", "--no-commit", "-s", "ours", "main"]);
    pr.commit(&[(NOTES, "main and pr\n")]);
    let state = pr.state(&records);
    assert_eq!(accepted_names(&state), SEVEN);
    assert!(state.open_tests.is_empty(), "{state:?}");
    assert!(state.warnings.is_empty(), "{state:?}");
    assert_eq!(state.head, pr.head());
    let note = format!(
        "(accepted by `devin` at `{}`, review stop)",
        &accepted_at[..7]
    );
    assert_eq!(state.section.matches(&note).count(), 7, "{}", state.section);

    // An eighth removal in the same file: only it needs a decision.
    pr.commit(&[(GATES, &rust(&["stays"]))]);
    let state = pr.state(&records);
    assert_eq!(accepted_names(&state), SEVEN);
    assert_eq!(open_names(&state), ["stops_on_error"]);
    assert_eq!(state.section.matches(&note).count(), 7, "{}", state.section);
}

#[test]
fn a_second_test_of_the_same_name_is_not_covered() {
    let file = "a.test.js";
    let pr = Pr::new(&[(file, &js(&["works", "works", "stays"]))]);
    let one = pr.commit(&[(file, &js(&["works", "stays"]))]);
    let records = accept(&pr, &one, file, &["works"]);
    assert_eq!(records[0].count, 1);
    assert_eq!(accepted_names(&pr.state(&records)), ["works"]);

    let both = pr.commit(&[(file, &js(&["stays"]))]);
    let state = pr.state(&records);
    assert_eq!(open_names(&state), ["works", "works"]);
    assert!(state.accepted_tests.is_empty());

    // Both accepted: one entry, with both lines.
    let state = pr.state(&accept(&pr, &both, file, &["works"]));
    assert_eq!(state.accepted_tests.len(), 1);
    assert_eq!(state.accepted_tests[0].test.count, 2);
    assert_eq!(state.accepted_tests[0].lines, [1, 2]);
}

#[test]
fn a_test_restored_and_removed_again_needs_a_new_decision() {
    let all = rust(&["caches_the_token", "stays"]);
    let without = rust(&["stays"]);
    let pr = Pr::new(&[(GATES, &all)]);
    let first = pr.commit(&[(GATES, &without)]);
    let records = accept(&pr, &first, GATES, &["caches_the_token"]);
    assert_eq!(accepted_names(&pr.state(&records)), ["caches_the_token"]);

    pr.commit(&[(GATES, &all)]);
    assert_eq!(pr.state(&records).section, "");
    let again = pr.commit(&[(GATES, &without)]);
    let state = pr.state(&records);
    assert_eq!(open_names(&state), ["caches_the_token"]);
    assert!(state.warnings.is_empty(), "{state:?}");

    // Accepted again, it holds from there.
    let mut records = records;
    records.extend(accept(&pr, &again, GATES, &["caches_the_token"]));
    pr.commit(&[(NOTES, "later\n")]);
    assert_eq!(pr.state(&records).accepted_tests[0].test.commit, again);
}

#[test]
fn an_acceptance_survives_a_rebase_but_not_a_restore_on_the_rebased_branch() {
    let all = rust(&["caches_the_token", "stays"]);
    let without = rust(&["stays"]);
    let pr = Pr::new(&[(GATES, &all)]);
    let accepted_at = pr.commit(&[(GATES, &without)]);
    let records = accept(&pr, &accepted_at, GATES, &["caches_the_token"]);

    // The branch is made again on a newer base: first a commit without the removal, then it.
    pr.git(&["checkout", "-q", "main"]);
    pr.commit(&[(NOTES, "main\n")]);
    pr.git(&["checkout", "-q", "-B", "pr", "main"]);
    pr.commit(&[(GATES, &format!("{all}// a comment\n"))]);
    pr.commit(&[(GATES, &without)]);
    let state = pr.state(&records);
    assert_eq!(accepted_names(&state), ["caches_the_token"], "{state:?}");

    pr.commit(&[(GATES, &all)]);
    pr.commit(&[(GATES, &without)]);
    let state = pr.state(&records);
    assert_eq!(open_names(&state), ["caches_the_token"], "{state:?}");
}

#[test]
fn a_removed_test_that_comes_back_flipped_needs_a_new_decision() {
    let pr = Pr::new(&[(GATES, &rust(&["allows_access_for_admins", "stays"]))]);
    let removed = pr.commit(&[(GATES, &rust(&["stays"]))]);
    let mut records = accept(&pr, &removed, GATES, &["allows_access_for_admins"]);

    let flipped = pr.commit(&[(GATES, &rust(&["denies_access_for_admins", "stays"]))]);
    let state = pr.state(&records);
    assert!(state.accepted_tests.is_empty(), "{state:?}");
    assert_eq!(state.open_tests.len(), 1);
    assert_eq!(state.open_tests[0].kind, TestChange::Flipped);
    assert_eq!(
        state.open_tests[0].new_name.as_deref(),
        Some("denies_access_for_admins")
    );

    // A flipped test is accepted with its new name.
    records.extend(accept(&pr, &flipped, GATES, &["denies_access_for_admins"]));
    let state = pr.state(&records);
    assert!(state.open_tests.is_empty(), "{state:?}");
    assert_eq!(state.accepted_tests[0].test.kind, TestChange::Flipped);
}

#[test]
fn an_acceptance_at_a_commit_git_does_not_have_is_not_used_and_says_so() {
    let pr = Pr::new(&[(GATES, &rust(&["caches_the_token", "stays"]))]);
    let head = pr.commit(&[(GATES, &rust(&["stays"]))]);
    let good = accept(&pr, &head, GATES, &["caches_the_token"]);
    for commit in ["d".repeat(40), "HEAD".to_string(), "--all".to_string()] {
        let mut records = good.clone();
        records[0].commit = commit.clone();
        let state = pr.state(&records);
        assert_eq!(open_names(&state), ["caches_the_token"], "{commit}");
        assert_eq!(state.warnings.len(), 1, "{commit}: {state:?}");
        assert!(pr
            .history()
            .gate_covers(&commit, &[], &DEVIN)
            .unwrap()
            .is_empty());

        // Another acceptance of the same test still counts.
        records.extend(good.clone());
        assert_eq!(accepted_names(&pr.state(&records)), ["caches_the_token"]);
    }
}

#[test]
fn a_gate_covers_only_the_listed_tests_its_findings_are_about() {
    let names = ["asks_at_the_gate", "caches_the_token", "groups_by_owner"];
    let pr = Pr::new(&[
        (GATES, &rust(&names)),
        ("src/other.rs", &rust(&["groups_by_owner"])),
    ]);
    let head = pr.commit(&[(GATES, ""), ("src/other.rs", "")]);
    let covers = |file: &str, line: i64, message: &str| {
        let shown = [AboutTest {
            file,
            line,
            message,
        }];
        let tests = pr.history().gate_covers(&head, &shown, &DEVIN).unwrap();
        let names = tests.into_iter().map(|t| format!("{}:{}", t.file, t.name));
        names.collect::<Vec<_>>()
    };
    // By line alone; the second test is at line 5 in the base.
    assert_eq!(
        covers(GATES, 5, "no decision"),
        ["src/gates.rs:caches_the_token"]
    );
    // The name decides when the line is an old one, and only in the finding's own file.
    assert_eq!(
        covers(GATES, 5, "`groups_by_owner` has no cited decision"),
        ["src/gates.rs:groups_by_owner"]
    );
    // A name the message invents, or another file's, covers nothing.
    assert!(covers(GATES, 1, "`no_such_test` was removed").is_empty());
    assert!(covers("src/none.rs", 5, "`groups_by_owner`").is_empty());
    assert!(pr
        .history()
        .gate_covers(
            "main",
            &[AboutTest {
                file: GATES,
                line: 5,
                message: ""
            }],
            &DEVIN
        )
        .is_err());
}

#[test]
fn a_name_counts_as_a_whole_token_and_the_longest_wins() {
    let test = |name: &str| ListedTest {
        file: "a.test.js".into(),
        name: name.into(),
        kind: TestChange::Removed,
        new_name: None,
        line: 1,
    };
    let tests = [
        test("works"),
        test("allows access"),
        test("allows access for admins"),
        test("reads_a"),
    ];
    let named = |message: &str| named_tests(message, &tests);
    assert_eq!(named("`allows access for admins` is gone"), [2]);
    assert_eq!(named("allows access for admins, and allows access"), [1, 2]);
    assert_eq!(named("nothing says why this works"), [] as [usize; 0]);
    assert_eq!(named("`works` is gone"), [0]);
    assert_eq!(named("reads_a_file and xreads_a"), [] as [usize; 0]);
}

#[test]
fn a_reply_covers_the_files_tests_listed_at_the_reviewed_commit() {
    let pr = Pr::new(&[
        (
            GATES,
            &rust(&["asks_at_the_gate", "caches_the_token", "groups_by_owner"]),
        ),
        ("src/other.rs", &rust(&["logs_each_retry"])),
    ]);
    let reviewed = pr.commit(&[(GATES, &rust(&["groups_by_owner"])), ("src/other.rs", "")]);
    pr.commit(&[(GATES, "")]);
    let mut answers = SignOffReplies {
        commit: reviewed.clone(),
        replies: vec![SignOffReply {
            file: GATES.into(),
            author: "devin".into(),
            at: "2026-01-02T01:00:00Z".into(),
            url: "https://github.com/o/r/pull/7#issuecomment-1".into(),
        }],
    };
    let records = pr.history().replies_cover(&answers).unwrap();
    assert!(records.iter().all(|r| r.via == AcceptedVia::Reply
        && r.commit == reviewed
        && r.url.as_deref() == Some("https://github.com/o/r/pull/7#issuecomment-1")));
    let state = pr.state(&records);
    assert_eq!(
        accepted_names(&state),
        ["asks_at_the_gate", "caches_the_token"]
    );
    assert_eq!(open_names(&state), ["groups_by_owner", "logs_each_retry"]);

    answers.commit.clear();
    assert!(pr.history().replies_cover(&answers).is_err());
    answers.replies.clear();
    assert!(pr.history().replies_cover(&answers).unwrap().is_empty());
}

#[test]
fn a_record_has_the_fields_the_step_output_stores() {
    let pr = Pr::new(&[(GATES, &rust(&["caches_the_token"]))]);
    let head = pr.commit(&[(GATES, "")]);
    let records = accept(&pr, &head, GATES, &["caches_the_token"]);
    let json = serde_json::to_value(&records[0]).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "file": GATES, "name": "caches_the_token", "kind": "removed", "count": 1,
            "accepted_by": "devin", "accepted_at": "2026-01-02T01:00:00Z",
            "via": "review_stop", "commit": head,
        })
    );
    // #4301 records the merge gate's with the same fields.
    let mut merge = json;
    merge["via"] = "merge_gate".into();
    let merge: AcceptedTest = serde_json::from_value(merge).unwrap();
    assert_eq!(merge.via, AcceptedVia::MergeGate);
}
