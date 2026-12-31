//! What the next review covers (#4125): each reason and each kind of answer, then the git part on
//! scratch repos.

use std::collections::BTreeMap;

use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::pipeline::posted_review::read_posted_reviews;
use crate::pipeline::ReviewDelivery;
use crate::test_helpers::{git_fixture, git_rev, write_fixture};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// Three commits before HEAD.
const LAST: &str = "77ab1c02bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// One commit before HEAD.
const LATER: &str = "88cd2e13cccccccccccccccccccccccccccccccc";
/// Not in HEAD's history.
const GONE: &str = "99ef3f24dddddddddddddddddddddddddddddddd";

/// HEAD's history: how many commits HEAD has beyond each one.
struct FakeHistory {
    commits: BTreeMap<&'static str, u64>,
    resolution: Result<Vec<String>, String>,
}

impl FakeHistory {
    fn new() -> Self {
        Self {
            commits: BTreeMap::from([(HEAD, 0), (LATER, 1), (LAST, 3)]),
            resolution: Ok(vec!["src/a.rs".into(), "src/b.rs".into()]),
        }
    }
}

impl History for FakeHistory {
    fn has(&self, commit: &str) -> Result<bool, String> {
        assert!(is_sha(commit), "`{commit}` must not reach git");
        Ok(self.commits.contains_key(commit))
    }

    fn is_head(&self, commit: &str) -> Result<bool, String> {
        Ok(commit == HEAD)
    }

    fn count_since(&self, commit: &str) -> Result<u64, String> {
        Ok(self.commits[commit])
    }

    fn resolution_paths(&self, _since: &str, _base: &str) -> Result<Vec<String>, String> {
        self.resolution.clone()
    }
}

fn request(requested: RequestedScope) -> ScopeRequest {
    ScopeRequest {
        requested,
        since: None,
        paths: None,
        base: Some("main".into()),
        force: false,
        allow_reuse: true,
    }
}

fn content(scope: ReviewScope) -> ReviewData {
    ReviewData::Readable(ReviewContent {
        overall_approved: false,
        incomplete: false,
        scope,
        reviewed_by: vec!["Test Coverage".into()],
        summary: "s".into(),
        blocking_findings: vec![json!({"file": "tests/a.rs", "sign_off": true})],
        answered_findings: vec![],
        decided_findings: vec![],
        nonblocking_warnings: vec![],
        unverified_findings: vec![],
    })
}

fn review(id: u64, commit: Option<&str>, data: ReviewData) -> ConductorReview {
    ConductorReview {
        id,
        url: None,
        commit: commit.map(str::to_string),
        state: PostedState::ChangesRequested,
        author: Some("alice".into()),
        posted_at: Some("2026-01-01T00:00:00Z".into()),
        data,
    }
}

/// The PR's reviews, newest first.
fn posted(reviews: Vec<ConductorReview>) -> PostedReviews {
    PostedReviews {
        newest_id: reviews.first().map(|r| r.id),
        standing_id: None,
        ignored_untrusted: 0,
        reviews,
    }
}

/// The PR's only review, on `commit` with full scope.
fn reviewed_on(commit: &str) -> PostedReviews {
    posted(vec![review(4011, Some(commit), content(ReviewScope::Full))])
}

fn answer(request: &ScopeRequest, reviews: Option<&PostedReviews>) -> ScopeAnswer {
    decide(request, reviews, None, &FakeHistory::new()).unwrap()
}

fn assert_full(answer: &ScopeAnswer, code: ReasonCode, text: &str) {
    assert_eq!(answer.next, NextReview::Full);
    assert_eq!(answer.reason.code, code);
    assert_eq!(answer.reason.text, text);
}

// --- a requested scope -------------------------------------------------------------------

#[test]
fn a_requested_full_review_is_full_whatever_was_reviewed() {
    let got = answer(&request(RequestedScope::Full), Some(&reviewed_on(LAST)));
    assert_full(
        &got,
        ReasonCode::Requested,
        "Scope full requested; reviewing the full PR.",
    );
}

#[test]
fn a_requested_incremental_review_keeps_its_commit_and_paths() {
    let mut asked = request(RequestedScope::Incremental);
    asked.since = Some(LAST.into());
    let got = answer(&asked, None);
    assert_eq!(
        got.next,
        NextReview::Incremental {
            since: LAST.into(),
            paths: None
        }
    );
    assert_eq!(got.reason.code, ReasonCode::Requested);
    assert_eq!(
        got.reason.text,
        "Scope incremental requested; reviewing the commits since 77ab1c02."
    );

    asked.paths = Some(r#"["a.rs","","b.rs"]"#.parse().unwrap());
    let got = answer(&asked, None);
    assert_eq!(
        got.next,
        NextReview::Incremental {
            since: LAST.into(),
            paths: Some(vec!["a.rs".into(), "b.rs".into()])
        }
    );
    assert_eq!(
        got.reason.text,
        "Scope incremental requested; reviewing the commits since 77ab1c02 in 2 file(s)."
    );

    asked.paths = Some("[]".parse().unwrap());
    let json: Value = serde_json::from_str(&answer(&asked, None).to_json()).unwrap();
    assert_eq!(json["next"]["paths"], Value::Null);
}

#[test]
fn incremental_without_a_usable_commit_chooses_as_auto_does() {
    for since in [
        None,
        Some(""),
        Some("--help"),
        Some("HEAD"),
        Some("77AB1C02"),
    ] {
        let mut asked = request(RequestedScope::Incremental);
        asked.since = since.map(str::to_string);
        let got = answer(&asked, Some(&reviewed_on(LAST)));
        assert_eq!(got.reason.code, ReasonCode::NewCommits, "{since:?}");
    }
}

#[test]
fn paths_must_be_a_list_of_strings() {
    for bad in ["", "a.rs", r#"{"a":1}"#, "[1]"] {
        assert!(bad.parse::<ScopePaths>().is_err(), "{bad}");
    }
}

#[test]
fn a_resolution_covers_the_files_git_lists() {
    let mut asked = request(RequestedScope::Resolution);
    asked.since = Some(LAST.into());
    let got = answer(&asked, None);
    assert_eq!(
        got.next,
        NextReview::Incremental {
            since: LAST.into(),
            paths: Some(vec!["src/a.rs".into(), "src/b.rs".into()])
        }
    );
    assert_eq!(got.reason.code, ReasonCode::Resolution);
    assert_eq!(
        got.reason.text,
        "Scope resolution: reviewing the base merge and its resolution since 77ab1c02 in 2 PR file(s): src/a.rs, src/b.rs."
    );
}

#[test]
fn a_doubt_about_a_resolution_gives_a_full_review() {
    let code = ReasonCode::Resolution;
    let mut asked = request(RequestedScope::Resolution);
    for (since, named) in [(None, ""), (Some(GONE), GONE), (Some("-x"), "-x")] {
        asked.since = since.map(str::to_string);
        assert_full(
            &answer(&asked, None),
            code,
            &format!("Scope resolution requested, but '{named}' is not a commit in HEAD's history; reviewing the full PR."),
        );
    }

    asked.since = Some(LAST.into());
    for base in [None, Some(String::new())] {
        asked.base = base;
        assert_full(
            &answer(&asked, None),
            code,
            "Scope resolution requested without a base branch; reviewing the full PR.",
        );
    }

    asked.base = Some("main".into());
    let mut history = FakeHistory::new();
    history.resolution = Err("git diff failed".into());
    let got = decide(&asked, None, None, &history).unwrap();
    assert_full(
        &got,
        code,
        "Scope resolution requested, but the files changed since 77ab1c02 could not be listed; reviewing the full PR.",
    );
    assert_eq!(got.note.as_deref(), Some("git diff failed"));

    history.resolution = Ok(vec![]);
    assert_full(
        &decide(&asked, None, None, &history).unwrap(),
        code,
        "Scope resolution requested, but no PR file changed since 77ab1c02; reviewing the full PR.",
    );
}

// --- from the last review ----------------------------------------------------------------

#[test]
fn unreadable_reviews_give_a_full_review() {
    assert_full(
        &answer(&request(RequestedScope::Auto), None),
        ReasonCode::ReviewsUnreadable,
        "Could not read earlier reviews; reviewing the full PR.",
    );
}

#[test]
fn a_pr_without_a_review_of_a_known_commit_gets_a_first_review() {
    let no_commit = posted(vec![review(1, None, content(ReviewScope::Full))]);
    for reviews in [posted(vec![]), no_commit] {
        assert_full(
            &answer(&request(RequestedScope::Auto), Some(&reviews)),
            ReasonCode::FirstReview,
            "No earlier conductor review; reviewing the full PR.",
        );
    }
}

#[test]
fn a_reviewed_commit_that_left_the_history_gives_a_full_review() {
    for (commit, named) in [(GONE, "99ef3f24"), ("--all", "--all")] {
        assert_full(
            &answer(&request(RequestedScope::Auto), Some(&reviewed_on(commit))),
            ReasonCode::HistoryRewritten,
            &format!("Last reviewed commit {named} is not in HEAD's history (rebase or force-push); reviewing the full PR."),
        );
    }
}

#[test]
fn commits_since_the_last_review_are_reviewed_alone() {
    let mut dismissed = reviewed_on(LAST);
    dismissed.reviews[0].state = PostedState::Dismissed;
    for reviews in [reviewed_on(LAST), dismissed] {
        let got = answer(&request(RequestedScope::Auto), Some(&reviews));
        assert_eq!(
            serde_json::from_str::<Value>(&got.to_json()).unwrap(),
            json!({
                "next": {"kind": "incremental", "since": LAST, "paths": null},
                "reason": {
                    "code": "new_commits",
                    "text": "Reviewing 3 commit(s) since the last review (77ab1c02).",
                },
            })
        );
    }
}

/// An untrusted review that is the newest one, on a commit between the last review and HEAD (or
/// on HEAD), leaves the scope as it is without it.
#[test]
fn an_untrusted_review_never_changes_the_scope() {
    let post = |id: u64, at: &str, commit: &str, association: &str| {
        json!({
            "id": id, "user": {"login": "someone", "type": "User"},
            "author_association": association, "state": "APPROVED", "commit_id": commit,
            "submitted_at": at, "body": "<!-- conductor-review -->",
        })
    };
    let ours = post(1, "2026-01-01", LAST, "MEMBER");
    let scope = |posts: &[&Value]| {
        let input = json!(posts).to_string();
        let reviews = read_posted_reviews(ReviewDelivery::Review, &[], &input).unwrap();
        answer(&request(RequestedScope::Auto), Some(&reviews))
    };
    let alone = scope(&[&ours]);
    assert_eq!(alone.reason.code, ReasonCode::NewCommits);
    for commit in [LATER, HEAD, GONE] {
        let forged = post(2, "2026-01-02", commit, "NONE");
        assert_eq!(scope(&[&ours, &forged]), alone, "{commit}");
        assert_eq!(
            scope(&[&forged]).reason.code,
            ReasonCode::FirstReview,
            "{commit}"
        );
    }
}

// --- HEAD is reviewed already --------------------------------------------------------------

#[test]
fn a_forced_review_of_a_reviewed_head_is_full() {
    let mut asked = request(RequestedScope::Auto);
    asked.force = true;
    assert_full(
        &answer(&asked, Some(&reviewed_on(HEAD))),
        ReasonCode::Forced,
        "No commits since the last review (aaaaaaaa) but force_review is set; reviewing the full PR.",
    );
}

#[test]
fn a_caller_that_cannot_reuse_gets_a_full_review_of_a_reviewed_head() {
    let mut asked = request(RequestedScope::Auto);
    asked.allow_reuse = false;
    assert_full(
        &answer(&asked, Some(&reviewed_on(HEAD))),
        ReasonCode::HeadAlreadyReviewed,
        "No commits since the last review (aaaaaaaa) and a review was requested; reviewing the full PR.",
    );
}

#[test]
fn a_dismissed_review_of_head_is_not_reused() {
    let mut reviews = reviewed_on(HEAD);
    reviews.reviews[0].state = PostedState::Dismissed;
    assert_full(
        &answer(&request(RequestedScope::Auto), Some(&reviews)),
        ReasonCode::ReviewDismissed,
        "The last conductor review (aaaaaaaa) was dismissed; reviewing the full PR.",
    );
}

#[test]
fn a_review_of_head_without_readable_data_is_not_reused() {
    let unreadable = ReviewData::Unreadable {
        message: "not JSON".into(),
    };
    for data in [ReviewData::Missing, unreadable] {
        assert_full(
            &answer(
                &request(RequestedScope::Auto),
                Some(&posted(vec![review(1, Some(HEAD), data)])),
            ),
            ReasonCode::NoReviewData,
            "The last conductor review (aaaaaaaa) has no reusable review data; reviewing the full PR.",
        );
    }
}

#[test]
fn a_review_of_head_is_reused_with_its_own_scope() {
    let limited = |since: &str| ReviewScope::Incremental {
        since: since.into(),
        paths: Some(vec!["a.rs".into()]),
    };
    for (own, reused) in [
        (ReviewScope::Full, ReviewScope::Full),
        (limited(LAST), limited(LAST)),
        (limited(GONE), ReviewScope::Full),
        (limited("--all"), ReviewScope::Full),
    ] {
        let reviews = posted(vec![review(4011, Some(HEAD), content(own))]);
        let got = answer(&request(RequestedScope::Auto), Some(&reviews));
        assert_eq!(
            got.next,
            NextReview::Reuse {
                review_id: 4011,
                scope: reused
            }
        );
        assert_eq!(got.reason.code, ReasonCode::HeadAlreadyReviewed);
        assert_eq!(
            got.reason.text,
            "HEAD is the commit the last conductor review covered (aaaaaaaa); reusing review 4011 instead of re-reviewing (#3307)."
        );
    }
    let json: Value = serde_json::from_str(
        &answer(&request(RequestedScope::Auto), Some(&reviewed_on(HEAD))).to_json(),
    )
    .unwrap();
    assert_eq!(
        json["next"],
        json!({"kind": "reuse", "review_id": 4011, "scope": {"kind": "full"}})
    );
    assert_eq!(json["reason"]["code"], "head_already_reviewed");
}

#[test]
fn a_review_whose_removed_tests_were_accepted_is_not_reused() {
    let asked = request(RequestedScope::Auto);
    let history = FakeHistory::new();
    let with = |reviews: &PostedReviews, accepted: &str| {
        let acceptance: Acceptance = serde_json::from_str(accepted).unwrap();
        decide(&asked, Some(reviews), Some(&acceptance), &history).unwrap()
    };
    let accepted = r#"{"accepted":true,"recorded":true,"accepted_by":"devin"}"#;
    assert_full(
        &with(&reviewed_on(HEAD), accepted),
        ReasonCode::TestsAccepted,
        "A person accepted the removed or flipped tests of the last conductor review (aaaaaaaa); reviewing the full PR, which doesn't ask about them again.",
    );
    // Not accepted, not posted on the PR, or a review with no such finding.
    for answer in [
        r#"{"accepted":false,"reason":"no"}"#,
        r#"{"accepted":true,"recorded":false}"#,
    ] {
        let got = with(&reviewed_on(HEAD), answer);
        assert_eq!(got.reason.code, ReasonCode::HeadAlreadyReviewed, "{answer}");
    }
    let mut other = reviewed_on(HEAD);
    if let ReviewData::Readable(content) = &mut other.reviews[0].data {
        content.blocking_findings = vec![json!({"file": "a.rs"}), json!("text")];
    }
    let got = with(&other, accepted);
    assert_eq!(got.reason.code, ReasonCode::HeadAlreadyReviewed);
}

// --- git ---------------------------------------------------------------------------------

struct Repo(TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        git_fixture(self.0.path(), args);
    }

    fn commit(&self, files: &[(&str, &str)]) -> String {
        for (path, content) in files {
            write_fixture(self.0.path(), path, content);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "c"]);
        git_rev(self.0.path(), "HEAD")
    }

    fn history(&self) -> GitHistory<'_> {
        GitHistory {
            repo: self.0.path(),
        }
    }
}

#[test]
fn git_says_what_is_in_heads_history() {
    let repo = Repo::new();
    let first = repo.commit(&[("a", "1")]);
    repo.commit(&[("a", "2")]);
    let head = repo.commit(&[("a", "3")]);
    repo.git(&["checkout", "-q", "-b", "side", &first]);
    let side = repo.commit(&[("b", "1")]);
    repo.git(&["checkout", "-q", "main"]);

    let history = repo.history();
    assert!(
        history.has(&first).unwrap()
            && history.has(&head).unwrap()
            && history.has(&first[..7]).unwrap()
    );
    assert!(!history.has(&side).unwrap() && !history.has(GONE).unwrap());
    // A path that isn't a repo is an error, not a rewritten history.
    let missing = TempDir::new().unwrap();
    let broken = GitHistory {
        repo: &missing.path().join("nope"),
    };
    assert!(broken.has(&first).is_err());
    assert_eq!(history.is_head(&head), Ok(true));
    assert_eq!(history.is_head(&head[..8]), Ok(true));
    assert_eq!(history.is_head(&first), Ok(false));
    assert_eq!(history.count_since(&first), Ok(2));
}

/// The PR changes A and B; the base then changes A (a conflict) and C. The merge resolves A and
/// also edits D, which neither side touched.
#[test]
fn a_resolution_lists_the_resolved_and_hand_edited_files_only() {
    let repo = Repo::new();
    repo.commit(&[("A", "a"), ("B", "b"), ("C", "c"), ("D é", "d")]);
    repo.git(&["checkout", "-q", "-b", "pr"]);
    let reviewed = repo.commit(&[("A", "a pr"), ("B", "b pr")]);
    repo.git(&["checkout", "-q", "main"]);
    repo.commit(&[("A", "a base"), ("C", "c base")]);
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo.git(&["checkout", "-q", "pr"]);
    repo.git(&["merge", "-q", "--no-commit", "-s", "ours", "origin/main"]);
    // Taking the base's side of A drops the PR's change: still a file to review.
    repo.commit(&[("A", "a base"), ("C", "c base"), ("D é", "by hand")]);

    let history = repo.history();
    assert_eq!(
        history.resolution_paths(&reviewed, "main"),
        Ok(vec!["A".to_string(), "D é".to_string()])
    );
    assert!(history.resolution_paths(&reviewed, "nope").is_err());
}
