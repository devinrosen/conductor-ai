//! How long an accepted finding holds (#4520), on scratch git repos.

use tempfile::TempDir;

use super::*;
use crate::pipeline::AcceptedVia;
use crate::test_helpers::{git_fixture, git_rev, write_fixture};

const CACHE: &str = "src/cache.rs";
const STORE: &str = "src/store.rs";
const NOTES: &str = "notes.txt";

/// A repo with [`CACHE`], [`STORE`] and [`NOTES`], and the commit a finding is accepted at.
struct Repo {
    dir: TempDir,
    accepted_at: String,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git_fixture(dir.path(), &["init", "-q"]);
        let mut repo = Self {
            dir,
            accepted_at: String::new(),
        };
        for file in [STORE, NOTES] {
            write_fixture(repo.dir.path(), file, "one\n");
        }
        repo.accepted_at = repo.commit(CACHE, "one\n");
        repo
    }

    fn commit(&self, file: &str, text: &str) -> String {
        write_fixture(self.dir.path(), file, text);
        git_fixture(self.dir.path(), &["add", "-A"]);
        git_fixture(self.dir.path(), &["commit", "-q", "-m", "c"]);
        git_rev(self.dir.path(), "HEAD")
    }

    fn state(&self, file: &str, message: &str) -> FindingsState {
        let record = acceptance(&self.accepted_at, file, message);
        state_at(self.dir.path(), "HEAD", &[record])
    }
}

fn finding(file: &str, message: &str) -> AcceptedFinding {
    AcceptedFinding {
        reviewer: "Performance".to_string(),
        file: file.to_string(),
        line: 3,
        severity: "warning".to_string(),
        message: message.to_string(),
    }
}

fn acceptance(commit: &str, file: &str, message: &str) -> FindingAcceptance {
    FindingAcceptance {
        finding: finding(file, message),
        accepted_by: "devin".to_string(),
        accepted_at: "2026-01-01T00:02:30Z".to_string(),
        commit: commit.to_string(),
        via: AcceptedVia::ReviewStop,
    }
}

#[track_caller]
fn is_held(state: &FindingsState) {
    assert_eq!((state.held.len(), state.ended.len()), (1, 0), "{state:?}");
    assert!(state.warnings.is_empty(), "{state:?}");
}

#[track_caller]
fn has_ended(state: &FindingsState, changed: &[&str]) {
    assert_eq!((state.held.len(), state.ended.len()), (0, 1), "{state:?}");
    assert_eq!(state.ended[0].changed_files, changed);
}

#[test]
fn a_finding_holds_until_its_file_changes() {
    let repo = Repo::new();
    is_held(&repo.state(CACHE, "allocates"));
    repo.commit(NOTES, "two\n");
    is_held(&repo.state(CACHE, "allocates"));
    repo.commit(CACHE, "two\n");
    has_ended(&repo.state(CACHE, "allocates"), &[CACHE]);
}

#[test]
fn a_change_of_a_file_its_text_names_ends_it() {
    let repo = Repo::new();
    repo.commit(STORE, "two\n");
    is_held(&repo.state(CACHE, "allocates"));
    for text in ["copies what src/store.rs:4 has", "copies store.rs"] {
        has_ended(&repo.state(CACHE, text), &[STORE]);
    }
    is_held(&repo.state(CACHE, "copies restore.rs"));
}

#[test]
fn a_change_that_was_reverted_ends_nothing() {
    let repo = Repo::new();
    repo.commit(CACHE, "two\n");
    repo.commit(CACHE, "one\n");
    is_held(&repo.state(CACHE, "allocates"));
}

/// A merge of a branch that conflicts with this one in `file`, resolved with a text of its own.
fn merge_resolved_in(repo: &Repo, file: &str) {
    let git = |args: &[&str]| git_fixture(repo.dir.path(), args);
    git(&["branch", "base"]);
    repo.commit(file, "ours\n");
    git(&["checkout", "-q", "base"]);
    let theirs = repo.commit(file, "theirs\n");
    git(&["checkout", "-q", "-"]);
    // Both parents are recorded and the tree is the resolution, whatever git makes of the conflict.
    git(&["merge", "-q", "--no-commit", "-s", "ours", &theirs]);
    repo.commit(file, "both\n");
    git(&["rev-parse", "--verify", "-q", "HEAD^2"]);
}

#[test]
fn a_conflict_resolved_in_another_file_ends_nothing() {
    let repo = Repo::new();
    merge_resolved_in(&repo, NOTES);
    is_held(&repo.state(CACHE, "allocates"));
}

#[test]
fn a_conflict_resolved_in_its_file_ends_it() {
    let repo = Repo::new();
    merge_resolved_in(&repo, CACHE);
    has_ended(&repo.state(CACHE, "allocates"), &[CACHE]);
}

#[test]
fn a_deleted_or_renamed_file_ends_it() {
    let repo = Repo::new();
    git_fixture(repo.dir.path(), &["mv", CACHE, "src/moved.rs"]);
    git_fixture(repo.dir.path(), &["commit", "-q", "-m", "c"]);
    has_ended(&repo.state(CACHE, "allocates"), &[CACHE]);
}

#[test]
fn a_finding_without_a_file_of_the_commit_holds_nowhere_else() {
    let repo = Repo::new();
    repo.commit(NOTES, "two\n");
    for file in ["", "src/gone.rs", "src"] {
        assert_eq!(repo.state(file, "x"), FindingsState::default(), "{file:?}");
    }
}

#[test]
fn a_commit_git_cant_compare_holds_nothing_and_says_so() {
    let repo = Repo::new();
    let records = [
        acceptance(&"c".repeat(40), CACHE, "allocates"),
        acceptance("--output=x", CACHE, "allocates"),
        acceptance(&repo.accepted_at, CACHE, "allocates"),
    ];
    let state = state_at(repo.dir.path(), "HEAD", &records);
    assert_eq!(state.held, records[2..]);
    assert!(state.ended.is_empty());
    assert_eq!(state.warnings.len(), 2, "{:?}", state.warnings);
    assert!(state.warnings[0].contains("accepted at ccccccc can't be checked"));
}

#[test]
fn a_carried_finding_is_the_same_one_and_another_text_or_place_is_not() {
    let raised = finding(CACHE, "allocates");
    let carried = finding(
        CACHE,
        "Still open from the previous review (abc12345): the reviewer says it is still there: \
         see the loop. allocates",
    );
    assert!(same_finding(&raised, &carried));
    assert!(!same_finding(&raised, &finding(CACHE, "allocates twice")));
    assert!(!same_finding(&raised, &finding(STORE, "allocates")));
    let elsewhere = AcceptedFinding {
        line: 4,
        ..raised.clone()
    };
    assert!(!same_finding(&raised, &elsewhere));
}

#[test]
fn the_key_is_trimmed_and_severity_tells_findings_apart() {
    let key = AcceptedFinding::new(" Performance ", " a.rs ", 3.9, " warning ", " text \n");
    assert_eq!(
        key,
        AcceptedFinding {
            reviewer: "Performance".to_string(),
            file: "a.rs".to_string(),
            line: 3,
            severity: "warning".to_string(),
            message: "text".to_string(),
        }
    );
    let critical = AcceptedFinding::new("Performance", "a.rs", 3.0, "critical", "text");
    assert!(same_finding(&key, &key.clone()));
    assert!(!same_finding(&key, &critical));
}
