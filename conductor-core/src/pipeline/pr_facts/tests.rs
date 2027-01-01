use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::Connection;
use serde_json::json;

use super::*;
use crate::pipeline::posted_review::{review_body, ReviewContent, ReviewScope};
use crate::test_helpers::{
    drop_test_wf_run_steps, git_fixture, git_rev, insert_test_acceptance_record,
    insert_test_approval_gate, insert_test_merge_answer, insert_test_merge_gate_stop,
    insert_test_pushback_gate, insert_test_repo, insert_test_review_stop, insert_test_wf_run,
    set_test_wf_run_repo, setup_db, test_review_stop_output, test_withheld_gate_output,
    write_fixture, TestDb,
};

const RECIPE: &str = ".conductor/verify-recipe.md";
const VERIFY_TOML: &str = ".conductor/verify.toml";
const PIPELINE_TOML: &str = ".conductor/pipeline.toml";
/// A file of the review pipeline.
const REVIEWER: &str = ".conductor/agents/review-security.md";
const REVIEWED_AT: &str = "2026-01-02T00:00:00Z";

// --- fixtures ----------------------------------------------------------------------------

/// A repo with the PR's branch `feat` checked out. `origin/main` is where `main` is.
struct Checkout {
    dir: tempfile::TempDir,
}

impl Checkout {
    /// `main` has a file and the recipe; `feat` has one commit on top.
    fn new() -> Self {
        Self::with_base(&[("shared.txt", "one\n"), (RECIPE, "recipe\n")])
    }

    fn with_base(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = Self { dir };
        repo.git(&["init", "-q"]);
        for (file, text) in files {
            write_fixture(repo.path(), file, text);
        }
        repo.save("base");
        repo.git(&["update-ref", "refs/remotes/origin/main", "main"]);
        repo.git(&["checkout", "-q", "-b", "feat"]);
        repo.commit("feature.txt", "feature\n");
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) {
        git_fixture(self.path(), args);
    }

    fn save(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn head(&self) -> String {
        git_rev(self.path(), "HEAD")
    }

    /// Commits `text` as `file`, and returns the new head.
    fn commit(&self, file: &str, text: &str) -> String {
        write_fixture(self.path(), file, text);
        self.save(&format!("change {file}"));
        self.head()
    }

    /// The same on `main` and `origin/main`.
    fn commit_on_base(&self, file: &str, text: &str) {
        self.git(&["checkout", "-q", "main"]);
        self.commit(file, text);
        self.git(&["update-ref", "refs/remotes/origin/main", "main"]);
        self.git(&["checkout", "-q", "feat"]);
    }

    fn merge_base_in(&self) -> String {
        self.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]);
        self.head()
    }

    /// Changes `file` in the commit that is the head.
    fn amend(&self, file: &str, text: &str) -> String {
        write_fixture(self.path(), file, text);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--amend", "--no-edit"]);
        self.head()
    }

    /// Both sides changed `shared.txt`.
    fn conflicting() -> Self {
        let repo = Self::new();
        repo.commit("shared.txt", "ours\n");
        repo.commit_on_base("shared.txt", "theirs\n");
        repo
    }

    fn pr(&self) -> serde_json::Value {
        json!({
            "number": 7, "title": "Add a feature", "url": "https://github.test/o/r/pull/7",
            "body": "", "isDraft": false, "state": "OPEN", "baseRefName": "main",
            "headRefName": "feat", "headRefOid": self.head(), "mergeable": "MERGEABLE",
            "reviewDecision": "", "latestReviews": [],
        })
    }

    /// Everything readable: an All Clear review of the head, one passing check.
    fn input(&self) -> Input {
        self.input_with(&review(&self.head(), &content(true, vec![])))
    }

    fn input_with(&self, review: &serde_json::Value) -> Input {
        Input {
            pr: answer(&self.pr()),
            default_branch: text("main\n"),
            reviews: answer(&json!([review])),
            delivery: ReviewDelivery::Review,
            checks: answer(&json!([{"name": "Test", "bucket": "pass", "link": ""}])),
            replies: None,
            base_fetch: text(""),
            trusted_bots: String::new(),
            recipe_path: RECIPE.to_string(),
            pipeline_file_pattern: pipeline_file_pattern(),
            ticket: None,
            run_id: None,
            signed_off_sha: None,
            request: Request {
                confirm: false,
                ask_sign_off: true,
                after_gate: false,
                signed_off: false,
                auto_rereview: true,
                wait_for_checks: true,
                defer_base: false,
                after_conflict: false,
                dry_run: false,
            },
        }
    }

    fn facts(&self, input: &Input) -> PrFacts {
        collect(self.path(), input, &Database::Missing).facts
    }

    /// What follows a review of `commit`.
    fn since(&self, commit: &str) -> CoversHead {
        let facts = self.facts(&self.input_with(&review(commit, &content(true, vec![]))));
        assert_eq!(facts.unreadable, []);
        facts.review.unwrap().covers_head.unwrap()
    }
}

/// `REVIEW_PIPELINE_RE`, as `check-pr-ready.sh` passes it on.
fn pipeline_file_pattern() -> String {
    let lib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../.conductor/scripts/lib-review-pipeline.sh");
    let lib = std::fs::read_to_string(lib).unwrap();
    lib.lines()
        .find_map(|line| {
            line.strip_prefix("REVIEW_PIPELINE_RE='")?
                .strip_suffix('\'')
        })
        .expect("the script has the pattern on one line")
        .to_string()
}

fn text(stdout: &str) -> Read {
    Read {
        exit: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
    }
}

fn answer(value: &serde_json::Value) -> Read {
    text(&value.to_string())
}

fn failed(stderr: &str) -> Read {
    Read {
        exit: 1,
        stdout: String::new(),
        stderr: stderr.to_string(),
    }
}

/// The ways a GitHub answer can be no answer: an error, nothing at all, and half of `whole`.
fn no_answers(whole: &Read) -> [Read; 3] {
    let half: String = whole.stdout.chars().take(whole.stdout.len() / 2).collect();
    [failed("HTTP 502"), text(""), text(&half)]
}

fn content(approved: bool, blocking: Vec<serde_json::Value>) -> ReviewContent {
    ReviewContent {
        overall_approved: approved,
        incomplete: false,
        scope: ReviewScope::Full,
        reviewed_by: vec!["Security".to_string()],
        summary: String::new(),
        blocking_findings: blocking,
        answered_findings: vec![],
        decided_findings: vec![],
        nonblocking_warnings: vec![],
        unverified_findings: vec![],
        accepted_findings: vec![],
    }
}

fn review_with_body(commit: &str, body: &str) -> serde_json::Value {
    json!({
        "id": 55, "html_url": "https://github.test/r/55", "commit_id": commit,
        "state": "COMMENTED", "author_association": "OWNER", "submitted_at": REVIEWED_AT,
        "user": {"login": "maintainer", "type": "User"}, "body": body,
    })
}

fn review(commit: &str, content: &ReviewContent) -> serde_json::Value {
    let heading = if content.overall_approved {
        ALL_CLEAR
    } else {
        "## Conductor Review Swarm — Changes Requested"
    };
    review_with_body(commit, &review_body(heading, Some(commit), Some(content)))
}

/// The finding [`test_review_stop_output`]'s gate showed.
fn shown_finding() -> serde_json::Value {
    json!({
        "reviewer": "Performance", "file": " src/a.rs", "line": 10, "title": "allocates",
        "evidence": "not part of what is compared",
    })
}

fn message<'a>(facts: &'a PrFacts, fact: &str) -> &'a str {
    let named = facts.unreadable.iter().find(|u| u.fact == fact);
    match named {
        Some(unreadable) => &unreadable.message,
        None => panic!("{fact} is not in {:?}", facts.unreadable),
    }
}

fn names_of(facts: &PrFacts) -> Vec<&str> {
    facts.unreadable.iter().map(|u| u.fact.as_str()).collect()
}

// --- the document ------------------------------------------------------------------------

#[test]
fn the_document_has_the_documented_shape() {
    let repo = Checkout::new();
    let head = repo.head();
    let facts = repo.facts(&repo.input());
    let document: serde_json::Value = serde_json::from_str(&facts.to_json()).unwrap();
    assert_eq!(
        document,
        json!({
            "pr": {
                "number": 7, "url": "https://github.test/o/r/pull/7", "title": "Add a feature",
                "state": "open", "draft": false, "head": head, "base": "main",
                "head_branch": "feat", "mergeable": "mergeable",
                "release_pr": false, "linked_issues": [],
            },
            "local_head": head,
            "local_ahead": null,
            "verify_recipe": "present",
            "verify_recipe_path": RECIPE,
            "review": {
                "id": 55, "commit": head, "overall_approved": true, "incomplete": false,
                "data": "readable", "blocking_findings": [], "approval_withheld": null,
                "covers_head": {"kind": "exact"},
            },
            "acceptance": null,
            "acceptance_gap": null,
            "sign_off": null,
            "gate_sign_off": null,
            "github_approval": null,
            "answered_by": [],
            "earlier_acceptances": [],
            "ended_acceptances": [],
            "checks": {"kind": "reported", "passed": ["Test"], "running": [], "failed": []},
            "pipeline_files": [],
            "base": {"kind": "contained"},
            "request": {
                "confirm": false, "ask_sign_off": true, "after_gate": false,
                "signed_off": false, "auto_rereview": true, "wait_for_checks": true, "defer_base": false,
                "after_conflict": false, "dry_run": false,
            },
            "unreadable": [],
        })
    );
}

// --- the branch checked out ------------------------------------------------------------

/// The commits of a branch that is ahead of the PR head are listed, oldest first (#4766).
#[test]
fn a_branch_ahead_of_the_pr_head_lists_the_commits_the_pr_lacks() {
    let repo = Checkout::new();
    let input = repo.input();
    let first = repo.commit("fix.txt", "fix\n");
    let second = repo.commit("fix.txt", "fix again\n");
    let facts = repo.facts(&input);
    assert_eq!(
        facts.local_ahead,
        Some(LocalAhead {
            commits: vec![
                LocalCommit {
                    sha: first,
                    subject: "change fix.txt".to_string()
                },
                LocalCommit {
                    sha: second,
                    subject: "change fix.txt".to_string()
                },
            ],
            ahead: 2,
            behind: 0,
        })
    );
}

/// A branch that diverged from the PR head counts the PR's commits it lacks too.
#[test]
fn a_diverged_branch_counts_both_sides() {
    let repo = Checkout::new();
    let input = repo.input();
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    let mine = repo.commit("other.txt", "other\n");
    let ahead = repo.facts(&input).local_ahead.unwrap();
    assert_eq!((ahead.ahead, ahead.behind), (1, 1));
    assert_eq!(ahead.commits.len(), 1);
    assert_eq!(ahead.commits[0].sha, mine);
}

/// The same head has nothing to list, and a PR head git doesn't have can't be compared: neither
/// is a gap.
#[test]
fn local_ahead_is_null_on_the_pr_head_and_when_git_cant_tell() {
    let repo = Checkout::new();
    let facts = repo.facts(&repo.input());
    assert_eq!(facts.local_ahead, None);
    assert_eq!(facts.unreadable, []);

    let mut pr = repo.pr();
    pr["headRefOid"] = json!("0123456789abcdef0123456789abcdef01234567");
    let mut input = repo.input();
    input.pr = answer(&pr);
    let facts = repo.facts(&input);
    assert_eq!(facts.local_ahead, None);
    assert!(!names_of(&facts).contains(&"local_ahead"));
}

/// At most [`MAX_LOCAL_COMMITS`] commits are listed, and `ahead` counts them all.
#[test]
fn a_long_run_of_local_commits_is_cut_and_counted() {
    let repo = Checkout::new();
    let input = repo.input();
    for n in 0..MAX_LOCAL_COMMITS + 2 {
        repo.commit("fix.txt", &format!("{n}\n"));
    }
    let ahead = repo.facts(&input).local_ahead.unwrap();
    assert_eq!(ahead.commits.len(), MAX_LOCAL_COMMITS);
    assert_eq!(ahead.ahead as usize, MAX_LOCAL_COMMITS + 2);
}

#[test]
fn every_kind_has_its_documented_name() {
    let files = vec!["a".to_string()];
    let kinds = json!([
        CoversHead::PlainBaseMerges,
        CoversHead::HandChangedBaseMerges {
            files: files.clone(),
            pipeline_files: vec![],
        },
        CoversHead::NewCommits {
            count: 2,
            pipeline_files: files.clone()
        },
        CoversHead::NotAnAncestor,
        Checks::NoneExpected,
        Base::Behind,
        Base::Conflicts { files },
        VerifyRecipe::ArrivesWithBase,
        VerifyRecipe::Missing,
        DataState::Missing,
        DataState::Unreadable,
    ]);
    assert_eq!(
        kinds,
        json!([
            {"kind": "plain_base_merges"},
            {"kind": "hand_changed_base_merges", "files": ["a"], "pipeline_files": []},
            {"kind": "new_commits", "count": 2, "pipeline_files": ["a"]},
            {"kind": "not_an_ancestor"},
            {"kind": "none_expected"},
            {"kind": "behind"},
            {"kind": "conflicts", "files": ["a"]},
            "arrives_with_base",
            "missing",
            "missing",
            "unreadable",
        ])
    );
}

#[test]
fn the_input_needs_every_key_and_no_other() {
    let read = json!({"exit": 0, "stdout": "", "stderr": ""});
    let whole = json!({
        "pr": read, "default_branch": read, "reviews": read, "delivery": "comment",
        "checks": read, "replies": null, "base_fetch": read, "trusted_bots": "",
        "recipe_path": RECIPE, "pipeline_file_pattern": "x", "ticket": null, "run_id": null,
        "signed_off_sha": null,
        "request": {
            "confirm": false, "ask_sign_off": false, "after_gate": false, "auto_rereview": false,
            "signed_off": false,
            "wait_for_checks": false, "defer_base": false, "after_conflict": false,
            "dry_run": false,
        },
    });
    let parse = |input: &serde_json::Value| serde_json::from_value::<Input>(input.clone());
    parse(&whole).unwrap();
    for key in whole.as_object().unwrap().keys() {
        let mut input = whole.clone();
        input.as_object_mut().unwrap().remove(key);
        let error = parse(&input).unwrap_err().to_string();
        assert!(error.contains(&format!("missing field `{key}`")), "{error}");
    }
    let mut input = whole.clone();
    input["extra"] = json!(1);
    assert!(parse(&input).is_err());
}

// --- the PR ------------------------------------------------------------------------------

#[test]
fn githubs_report_of_a_conflict_is_read_and_unknown_without_one() {
    let repo = Checkout::new();
    for (said, expected) in [
        (json!("MERGEABLE"), Mergeable::Mergeable),
        (json!("CONFLICTING"), Mergeable::Conflicting),
        (json!("UNKNOWN"), Mergeable::Unknown),
        (json!(null), Mergeable::Unknown),
    ] {
        let mut input = repo.input();
        let mut pr = repo.pr();
        pr["mergeable"] = said;
        input.pr = answer(&pr);
        assert_eq!(repo.facts(&input).pr.unwrap().mergeable, expected);
    }
}

/// Rules that always say `ready` don't get a PR past an answer of GitHub that is empty, cut off or
/// failed (#3782).
#[test]
fn an_answer_that_is_empty_or_cut_off_is_never_ready() {
    let repo = Checkout::new();
    let rules = crate::pipeline::PrRulesRun {
        stdout: r#"{"decision": "ready", "reasons": [{"rule": "x", "text": "x"}]}"#,
        exit: 0,
        file: Path::new("pr-ready-rules.py"),
        base_scripts: None,
    };
    let checked = |input: &Input| crate::pipeline::check_pr_ready(&repo.facts(input), &rules);
    let whole = repo.input();
    assert_eq!(checked(&whole).floor, []);
    type ReadOf = fn(&mut Input) -> &mut Read;
    let reads: [(&str, ReadOf); 3] = [
        ("pr", |input| &mut input.pr),
        ("reviews", |input| &mut input.reviews),
        ("checks", |input| &mut input.checks),
    ];
    for (name, read) in reads {
        let mut input = whole.clone();
        for unreadable in no_answers(read(&mut input)) {
            let mut input = whole.clone();
            *read(&mut input) = unreadable.clone();
            assert_ne!(checked(&input).floor, [], "{name}: {unreadable:?}");
        }
    }
}

#[test]
fn each_state_of_the_pr_is_read() {
    let repo = Checkout::new();
    let states = [
        ("OPEN", PrState::Open),
        ("CLOSED", PrState::Closed),
        ("MERGED", PrState::Merged),
    ];
    for (github, state) in states {
        let mut pr = repo.pr();
        pr["state"] = json!(github);
        pr["isDraft"] = json!(true);
        let mut input = repo.input();
        input.pr = answer(&pr);
        let pr = repo.facts(&input).pr.unwrap();
        assert_eq!((pr.state, pr.draft), (state, true));
    }
}

#[test]
fn an_unreadable_pr_is_named_with_every_fact_that_needs_it() {
    let repo = Checkout::new();
    std::fs::remove_file(repo.path().join(RECIPE)).unwrap();
    let whole = repo.input();
    let mut no_commit = repo.pr();
    no_commit["headRefOid"] = json!("--all");
    let mut answers = no_answers(&whole.pr).to_vec();
    answers.push(answer(&no_commit));
    for pr in answers {
        let mut input = whole.clone();
        input.pr = pr;
        let facts = repo.facts(&input);
        assert_eq!(facts.pr, None);
        assert_eq!(
            names_of(&facts),
            [
                "pr",
                "verify_recipe",
                "review.covers_head",
                "github_approval",
                "pipeline_files",
                "base"
            ]
        );
        assert_eq!(facts.verify_recipe, None);
        assert_eq!(facts.review.unwrap().covers_head, None);
        assert_eq!((facts.pipeline_files, facts.base), (None, None));
    }
}

#[test]
fn a_release_pr_goes_from_a_release_branch_to_the_default_branch() {
    let repo = Checkout::new();
    let mut input = repo.input();
    let mut pr = repo.pr();
    for (head, default, expected) in [
        ("release/1.2.0", "main", true),
        ("release/1.2.0", "trunk", false),
        ("feat", "main", false),
    ] {
        pr["headRefName"] = json!(head);
        input.pr = answer(&pr);
        input.default_branch = text(default);
        let facts = repo.facts(&input);
        assert_eq!(facts.pr.unwrap().release_pr, Some(expected));
    }
    for default_branch in [failed("HTTP 502"), text("")] {
        input.default_branch = default_branch;
        let facts = repo.facts(&input);
        assert_eq!(names_of(&facts), ["pr.release_pr"]);
        assert_eq!(facts.pr.unwrap().release_pr, None);
    }
}

#[test]
fn linked_issues_are_same_repo_ones_sorted_once_else_the_ticket() {
    let body = "Closes #12\r\nfixes  #3, Resolves\t#12\ncloses o/r#4\ncloses\n#5 refs #6";
    assert_eq!(linked_issues(body, Some("9")), [3, 12]);
    assert_eq!(linked_issues("refs #6", Some("9")), [9]);
    assert_eq!(linked_issues("", Some("ABC-9")), Vec::<u64>::new());
    assert_eq!(linked_issues("", None), Vec::<u64>::new());
}

#[test]
fn githubs_approval_names_the_newest_approver() {
    let repo = Checkout::new();
    let mut input = repo.input();
    let mut pr = repo.pr();
    let by = |login: &str, state: &str, at: &str| json!({"author": {"login": login}, "state": state, "submittedAt": at});
    pr["latestReviews"] = json!([
        by("second", "APPROVED", "2026-01-02T00:00:00Z"),
        by("first", "APPROVED", "2026-01-01T00:00:00Z"),
        by("third", "COMMENTED", "2026-01-03T00:00:00Z"),
    ]);
    pr["reviewDecision"] = json!("REVIEW_REQUIRED");
    input.pr = answer(&pr);
    assert_eq!(repo.facts(&input).github_approval, None);

    pr["reviewDecision"] = json!("APPROVED");
    input.pr = answer(&pr);
    let by = Some("second".to_string());
    assert_eq!(
        repo.facts(&input).github_approval,
        Some(GithubApproval { by })
    );

    pr["latestReviews"] = json!([]);
    input.pr = answer(&pr);
    let facts = repo.facts(&input);
    assert_eq!(facts.github_approval, Some(GithubApproval { by: None }));
}

// --- the review --------------------------------------------------------------------------

#[test]
fn an_unreadable_review_list_is_named_and_an_empty_one_is_no_review() {
    let repo = Checkout::new();
    let mut input = repo.input();
    for reviews in no_answers(&input.reviews.clone()) {
        input.reviews = reviews;
        let facts = repo.facts(&input);
        assert_eq!(facts.review, None);
        assert_eq!(names_of(&facts), ["review", "acceptance", "answered_by"]);
    }
    input.reviews = text("[]");
    let facts = repo.facts(&input);
    assert_eq!((facts.review, facts.unreadable), (None, vec![]));
}

#[test]
fn a_review_without_data_is_judged_by_its_first_line() {
    let repo = Checkout::new();
    let head = repo.head();
    let cases = [
        (ALL_CLEAR.to_string(), true),
        (format!("{ALL_CLEAR}\r\n\r\nFine"), true),
        (format!("{ALL_CLEAR} (partial: 2 of 3)"), true),
        (format!("{ALL_CLEAR}?"), false),
        // An agent's text can quote the heading (#3835).
        (format!("## Something else\n{ALL_CLEAR}"), false),
    ];
    for (visible, approved) in cases {
        let body = review_body(&visible, Some(&head), None);
        let input = repo.input_with(&review_with_body(&head, &body));
        let review = repo.facts(&input).review.unwrap();
        assert_eq!(review.data, DataState::Missing);
        assert_eq!(review.overall_approved, approved, "{visible}");
    }
    let markers = "<!-- conductor-review -->\n<!-- conductor-review-data:v1 e30= -->";
    let body = format!("{ALL_CLEAR}\n{markers}");
    let input = repo.input_with(&review_with_body(&head, &body));
    let review = repo.facts(&input).review.unwrap();
    assert_eq!(
        (review.data, review.overall_approved),
        (DataState::Unreadable, true)
    );
}

#[test]
fn a_reviews_data_wins_over_its_heading() {
    let repo = Checkout::new();
    let head = repo.head();
    let mut content = content(false, vec![shown_finding()]);
    content.incomplete = true;
    let body = review_body(ALL_CLEAR, Some(&head), Some(&content));
    let input = repo.input_with(&review_with_body(&head, &body));
    let review = repo.facts(&input).review.unwrap();
    assert!(!review.overall_approved);
    assert!(review.incomplete);
    assert_eq!(review.blocking_findings, [shown_finding()]);
}

// --- what the review covers --------------------------------------------------------------

#[test]
fn a_review_of_the_head_is_exact_without_a_fetch() {
    let repo = Checkout::new();
    let mut input = repo.input();
    input.base_fetch = failed("no network");
    let review = repo.facts(&input).review.unwrap();
    assert_eq!(review.covers_head, Some(CoversHead::Exact));
}

#[test]
fn merges_of_the_base_as_git_makes_them_are_plain() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    for n in 1..=2 {
        repo.commit_on_base(&format!("base-{n}.txt"), "new\n");
        repo.merge_base_in();
    }
    assert_eq!(repo.since(&reviewed), CoversHead::PlainBaseMerges);
}

#[test]
fn a_file_changed_by_hand_in_a_merge_of_the_base_is_named() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit_on_base("base-1.txt", "new\n");
    repo.merge_base_in();
    repo.amend("by-hand.txt", "added in the merge\n");
    repo.commit_on_base("base-2.txt", "new\n");
    repo.merge_base_in();
    assert_eq!(
        repo.since(&reviewed),
        CoversHead::HandChangedBaseMerges {
            files: vec!["by-hand.txt".to_string()],
            pipeline_files: vec![],
        }
    );
}

#[test]
fn a_conflict_that_was_resolved_is_a_change_by_hand() {
    let repo = Checkout::conflicting();
    let reviewed = repo.head();
    // One side taken whole is a resolution too.
    repo.git(&["merge", "-q", "--no-edit", "-X", "theirs", "main"]);
    assert_eq!(
        repo.since(&reviewed),
        CoversHead::HandChangedBaseMerges {
            files: vec!["shared.txt".to_string()],
            pipeline_files: vec![],
        }
    );
}

#[test]
fn a_pipeline_file_changed_by_hand_in_a_merge_is_named_and_not_the_bases_own() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit_on_base(".conductor/agents/review-performance.md", "base\n");
    repo.merge_base_in();
    repo.amend(REVIEWER, "added in the merge\n");
    assert_eq!(
        repo.since(&reviewed),
        CoversHead::HandChangedBaseMerges {
            files: vec![REVIEWER.to_string()],
            pipeline_files: vec![REVIEWER.to_string()],
        }
    );
}

#[test]
fn new_commits_are_counted_with_the_pipeline_files_of_the_prs_own() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit(REVIEWER, "changed\n");
    // What the base brings in is not the PR's.
    repo.commit_on_base(".conductor/agents/review-performance.md", "base\n");
    repo.merge_base_in();
    repo.commit("feature.txt", "more\n");
    // The two commits, the merge and the base's commit.
    assert_eq!(
        repo.since(&reviewed),
        CoversHead::NewCommits {
            count: 4,
            pipeline_files: vec![REVIEWER.to_string()]
        }
    );
}

#[test]
fn a_merge_of_another_branch_is_a_new_commit() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.git(&["checkout", "-q", "-b", "other", "main"]);
    repo.commit("other.txt", "other\n");
    repo.git(&["checkout", "-q", "feat"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
    assert_eq!(
        repo.since(&reviewed),
        CoversHead::NewCommits {
            count: 2,
            pipeline_files: vec![]
        }
    );
}

#[test]
fn a_rebased_branch_does_not_have_the_reviewed_commit() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.amend("feature.txt", "rewritten\n");
    assert_eq!(repo.since(&reviewed), CoversHead::NotAnAncestor);
}

#[test]
fn what_a_review_covers_is_unknown_without_its_commit() {
    let repo = Checkout::new();
    for (commit, expected) in [
        ("", "the last conductor review has no commit id"),
        (
            "0123456789012345678901234567890123456789",
            "the last conductor review's commit 0123456 is not in this checkout",
        ),
        ("--all", "is not in this checkout"),
    ] {
        let body = review_body(ALL_CLEAR, None, Some(&content(true, vec![])));
        let facts = repo.facts(&repo.input_with(&review_with_body(commit, &body)));
        assert_eq!(names_of(&facts), ["review.covers_head"]);
        assert!(message(&facts, "review.covers_head").contains(expected));
        assert_eq!(facts.review.unwrap().covers_head, None);
    }
}

#[test]
fn a_merge_of_three_commits_cannot_be_checked() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit_on_base("base-1.txt", "new\n");
    let first = git_rev(repo.path(), "main");
    repo.commit_on_base("base-2.txt", "new\n");
    // Neither parent may contain the other, or git would leave one out.
    repo.git(&["checkout", "-q", "-b", "side", &format!("{first}~1")]);
    repo.commit("side.txt", "side\n");
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "side"]);
    repo.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    repo.git(&["checkout", "-q", "feat"]);
    repo.git(&["merge", "-q", "--no-edit", "side", "main~1"]);
    let facts = repo.facts(&repo.input_with(&review(&reviewed, &content(true, vec![]))));
    let why = message(&facts, "review.covers_head");
    assert!(why.contains("is not a merge of two commits"), "{why}");
}

#[test]
fn a_review_says_whether_its_approval_is_withheld() {
    let repo = Checkout::new();
    let withheld = |text: &str| {
        let body = review_body(&format!("{ALL_CLEAR}\n\n{text}"), None, None);
        let facts = repo.facts(&repo.input_with(&review_with_body(&repo.head(), &body)));
        facts.review.unwrap().approval_withheld
    };
    assert_eq!(withheld("Nothing found."), None);
    assert_eq!(
        withheld("This PR changes the review pipeline that reviewed it."),
        Some(ApprovalWithheld::PipelineChanged)
    );
    assert_eq!(
        withheld("Couldn't check whether this PR changes the review pipeline."),
        Some(ApprovalWithheld::Unchecked)
    );
}

// --- failures of git ---------------------------------------------------------------------

#[test]
fn a_failed_fetch_names_every_fact_about_the_base() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit("feature.txt", "more\n");
    std::fs::remove_file(repo.path().join(RECIPE)).unwrap();
    let mut input = repo.input_with(&review(&reviewed, &content(true, vec![])));
    input.base_fetch = failed("fatal: no route\nto host");
    let facts = repo.facts(&input);
    assert_eq!(
        names_of(&facts),
        [
            "verify_recipe",
            "review.covers_head",
            "pipeline_files",
            "base"
        ]
    );
    for unreadable in &facts.unreadable {
        let expected = "could not fetch origin/main: fatal: no route to host";
        assert_eq!(unreadable.message, expected);
    }
    assert_eq!(facts.verify_recipe, None);
    assert_eq!((facts.pipeline_files, facts.base), (None, None));
}

#[test]
fn a_failing_git_command_is_named() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    repo.commit("feature.txt", "more\n");
    let input = repo.input_with(&review(&reviewed, &content(true, vec![])));
    // origin/main is gone, although the fetch reported success.
    repo.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    let facts = repo.facts(&input);
    assert_eq!(
        names_of(&facts),
        ["review.covers_head", "pipeline_files", "base"]
    );
    let why = message(&facts, "review.covers_head");
    assert!(
        why.starts_with("could not list the files changed since the last review"),
        "{why}"
    );
    let why = message(&facts, "pipeline_files");
    assert!(why.contains("git diff exited 128"), "{why}");

    // Not a repo at all.
    let empty = tempfile::tempdir().unwrap();
    let facts = collect(empty.path(), &input, &Database::Missing).facts;
    assert_eq!(facts.local_head, None);
    assert!(message(&facts, "local_head").contains("git rev-parse exited 128"));
}

#[test]
fn a_pattern_that_is_no_regex_names_the_facts_that_need_it() {
    let repo = Checkout::new();
    let mut input = repo.input();
    input.pipeline_file_pattern = "(".to_string();
    let facts = repo.facts(&input);
    assert_eq!(names_of(&facts), ["pipeline_files"]);
}

/// The rules tell these messages apart by how they start, so both must have the same words.
#[test]
fn the_rules_know_how_each_message_starts() {
    let rules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor/scripts/pr-ready-rules.py");
    let rules = std::fs::read_to_string(rules).unwrap();
    let not_checkable = format!("the {LAST_REVIEW}");
    for start in [
        FETCH_FAILED,
        MERGE_NOT_REDONE,
        HAND_CHANGES_UNKNOWN,
        FINDINGS_NOT_COMPARED,
        &not_checkable,
    ] {
        assert!(rules.contains(&format!("\"{start}\"")), "no {start:?}");
    }
}

// --- the base ----------------------------------------------------------------------------

#[test]
fn the_base_is_contained_behind_or_in_conflict() {
    let repo = Checkout::new();
    assert_eq!(repo.facts(&repo.input()).base, Some(Base::Contained));
    repo.commit_on_base("base.txt", "new\n");
    assert_eq!(repo.facts(&repo.input()).base, Some(Base::Behind));
    repo.merge_base_in();
    assert_eq!(repo.facts(&repo.input()).base, Some(Base::Contained));

    let repo = Checkout::conflicting();
    let files = vec!["shared.txt".to_string()];
    assert_eq!(
        repo.facts(&repo.input()).base,
        Some(Base::Conflicts { files })
    );
}

#[test]
fn a_base_with_no_common_commit_is_named() {
    let repo = Checkout::new();
    repo.git(&["checkout", "-q", "--orphan", "unrelated"]);
    repo.save("unrelated");
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo.git(&["checkout", "-q", "feat"]);
    let facts = repo.facts(&repo.input());
    assert_eq!(facts.base, None);
    assert!(message(&facts, "base").contains("git merge-tree exited"));
}

// --- the recipe --------------------------------------------------------------------------

/// #3780: a PR older than the recipe gets it from its base.
#[test]
fn a_recipe_only_the_base_has_arrives_with_it() {
    let repo = Checkout::with_base(&[("shared.txt", "one\n")]);
    let recipe = || repo.facts(&repo.input()).verify_recipe;
    assert_eq!(recipe(), Some(VerifyRecipe::Missing));
    repo.commit_on_base(RECIPE, "recipe\n");
    assert_eq!(recipe(), Some(VerifyRecipe::ArrivesWithBase));
    repo.merge_base_in();
    assert_eq!(recipe(), Some(VerifyRecipe::Present));
}

/// #3780: a merge of the base keeps the deletion.
#[test]
fn a_recipe_the_branch_deleted_is_missing() {
    let repo = Checkout::new();
    repo.git(&["rm", "-q", RECIPE]);
    let facts = repo.facts(&repo.input());
    assert_eq!(facts.verify_recipe, Some(VerifyRecipe::Missing));
    repo.save("delete the recipe");
    let facts = repo.facts(&repo.input());
    assert_eq!(facts.verify_recipe, Some(VerifyRecipe::Missing));
}

// --- the review pipeline's files ---------------------------------------------------------

/// #4075: a file that decides what a review runs is listed, wherever the list is used.
#[test]
fn the_pipeline_files_of_the_whole_pr_are_those_the_script_names() {
    let repo = Checkout::new();
    let hook = ".conductor/workflows/hook-reviewers.wf";
    repo.commit(hook, "workflow\n");
    repo.commit(".conductor/workflows/ticket-to-pr.wf", "workflow\n");
    repo.commit_on_base(REVIEWER, "base\n");
    let facts = repo.facts(&repo.input());
    assert_eq!(facts.pipeline_files, Some(vec![hook.to_string()]));
}

/// #4082: `verify.toml` counts only for its `[review]` table.
#[test]
fn a_change_of_verify_toml_counts_when_it_picks_other_reviewers() {
    let old = "[review]\nperformance = [\"src/**\"]\n[path_tests]\nglobs = []\n";
    let cases = [
        (old.replace("globs = []", "globs = [\"x\"]"), false),
        (format!("# a comment\n{old}"), false),
        (old.replace("src/**", "lib/**"), true),
        ("[path_tests]\nglobs = []\n".to_string(), true),
        ("[review\n".to_string(), true),
    ];
    for (new, counts) in cases {
        let repo = Checkout::with_base(&[(VERIFY_TOML, old), (RECIPE, "recipe\n")]);
        let reviewed = repo.head();
        repo.commit(VERIFY_TOML, &new);
        let expected = if counts {
            vec![VERIFY_TOML.to_string()]
        } else {
            vec![]
        };
        let facts = repo.facts(&repo.input());
        assert_eq!(facts.pipeline_files, Some(expected.clone()), "{new}");
        assert_eq!(
            repo.since(&reviewed),
            CoversHead::NewCommits {
                count: 1,
                pipeline_files: expected
            }
        );
    }
}

// --- the checks --------------------------------------------------------------------------

#[test]
fn reported_checks_are_sorted_by_their_result() {
    let repo = Checkout::new();
    let mut input = repo.input();
    input.checks = answer(&json!([
        {"name": "Lint", "bucket": "skipping", "link": ""},
        {"name": "Test", "bucket": "fail", "link": "", "infrastructure_error": true},
        {"name": "Build", "bucket": "cancel", "link": "", "infrastructure_error": false},
        {"name": "Docs", "bucket": "pending", "link": ""},
        {"name": "Format", "bucket": "pass", "link": ""},
    ]));
    // gh exits 1 for a failing check, and its list still counts.
    input.checks.exit = 1;
    let failed = |name: &str, infrastructure_error| FailedCheck {
        name: name.to_string(),
        infrastructure_error: Some(infrastructure_error),
    };
    let facts = repo.facts(&input);
    assert_eq!(
        facts.checks,
        Some(Checks::Reported {
            passed: vec!["Lint".to_string(), "Format".to_string()],
            running: vec!["Docs".to_string()],
            failed: vec![failed("Test", true), failed("Build", false)],
        })
    );
    assert_eq!(facts.unreadable, []);
}

/// A check gh lists as cancelled counts as its newest run on the head (#4775): lib-pr-checks.sh
/// (`read_required_checks`) puts the newer run's bucket and link in place of the cancelled one,
/// and lib-pr-facts.sh passes that list on. Its newer run passed, is still running, or there is
/// none and the cancelled one stays failed, as before.
#[test]
fn a_cancelled_check_counts_as_its_newest_run_on_the_head() {
    let repo = Checkout::new();
    let older = "https://github.com/o/r/actions/runs/5/job/11";
    let newer = "https://github.com/o/r/actions/runs/6/job/12";
    let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let reported = |passed: &[&str], running: &[&str], failed: &[&str]| Checks::Reported {
        passed: names(passed),
        running: names(running),
        failed: failed
            .iter()
            .map(|n| FailedCheck {
                name: n.to_string(),
                infrastructure_error: Some(false),
            })
            .collect(),
    };
    let cases = [
        (
            json!({"name": "Test", "bucket": "pass", "link": newer}),
            reported(&["Clippy", "Test"], &[], &[]),
        ),
        (
            json!({"name": "Test", "bucket": "pending", "link": newer}),
            reported(&["Clippy"], &["Test"], &[]),
        ),
        (
            json!({"name": "Test", "bucket": "cancel", "link": older, "infrastructure_error": false}),
            reported(&["Clippy"], &[], &["Test"]),
        ),
    ];
    for (test, want) in cases {
        let mut input = repo.input();
        input.checks = answer(&json!([{"name": "Clippy", "bucket": "pass", "link": ""}, test]));
        let facts = repo.facts(&input);
        assert_eq!(facts.checks, Some(want));
        assert_eq!(facts.unreadable, []);
    }
}

#[test]
fn a_failed_check_nobody_judged_is_named() {
    let repo = Checkout::new();
    let mut input = repo.input();
    input.checks = answer(&json!([{"name": "Test", "bucket": "fail", "link": ""}]));
    let facts = repo.facts(&input);
    assert!(message(&facts, "checks.failed.infrastructure_error").contains("Test"));
    let Some(Checks::Reported { failed, .. }) = facts.checks else {
        panic!("{:?}", facts.checks);
    };
    assert_eq!(failed[0].infrastructure_error, None);
}

#[test]
fn unreadable_checks_are_named_and_never_none() {
    let repo = Checkout::with_base(&[
        (PIPELINE_TOML, "[ci]\nruns_on_prs = false\n"),
        (RECIPE, "recipe\n"),
    ]);
    let mut input = repo.input();
    for checks in no_answers(&input.checks.clone()) {
        input.checks = checks;
        let facts = repo.facts(&input);
        assert_eq!(facts.checks, None);
        assert_eq!(names_of(&facts), ["checks"]);
    }
}

/// The facts and notes when gh reports no check and `main` has this `pipeline.toml`.
fn no_checks(pipeline_toml: &str, on_the_branch: Option<&str>) -> Collected {
    let repo = Checkout::with_base(&[(PIPELINE_TOML, pipeline_toml), (RECIPE, "recipe\n")]);
    if let Some(text) = on_the_branch {
        repo.commit(PIPELINE_TOML, text);
    }
    let mut input = repo.input();
    input.checks = failed("no checks reported on the 'feat' branch\n");
    collect(repo.path(), &input, &Database::Missing)
}

fn none_reported() -> Option<Checks> {
    Some(Checks::Reported {
        passed: vec![],
        running: vec![],
        failed: vec![],
    })
}

/// #3782, #3812: a repo whose PRs run no CI.
#[test]
fn no_check_is_expected_in_a_repo_without_ci() {
    for text in [
        "[ci]\nruns_on_prs = false\n",
        "[ci]\npr_checks = false\n",
        "unknown = 1\n[ci]\nruns_on_prs = false\n",
    ] {
        let collected = no_checks(text, None);
        assert_eq!(collected.facts.checks, Some(Checks::NoneExpected), "{text}");
        assert_eq!(collected.notes, Vec::<String>::new());
    }
}

/// #3782: only the base can say that there is no CI, and only clearly.
#[test]
fn checks_are_expected_unless_the_base_clearly_says_otherwise() {
    for text in ["", "[ci]\nruns_on_prs = true\n", "runs_on_prs = false\n"] {
        let collected = no_checks(text, Some("[ci]\nruns_on_prs = false\n"));
        assert_eq!(collected.facts.checks, none_reported(), "{text}");
        assert_eq!(collected.notes, Vec::<String>::new());
    }
    for (text, note) in [
        ("[ci]\nruns_on_prs = \"false\"\n", "must be true or false"),
        (
            "[ci]\nruns_on_prs = false\npr_checks = false\n",
            "has both [ci] pr_checks and [ci] runs_on_prs",
        ),
        ("[ci\n", "can't be read"),
    ] {
        let collected = no_checks(text, None);
        assert_eq!(collected.facts.checks, none_reported(), "{text}");
        assert_eq!(collected.notes.len(), 1);
        assert!(collected.notes[0].contains(note), "{:?}", collected.notes);
    }
}

/// #3782: a check that is reported counts, whatever the setting says.
#[test]
fn a_reported_check_counts_in_a_repo_without_ci() {
    let repo = Checkout::with_base(&[
        (PIPELINE_TOML, "[ci]\nruns_on_prs = false\n"),
        (RECIPE, "recipe\n"),
    ]);
    let checks = repo.facts(&repo.input()).checks;
    let passed = vec!["Test".to_string()];
    let (running, failed) = (vec![], vec![]);
    assert_eq!(
        checks,
        Some(Checks::Reported {
            passed,
            running,
            failed
        })
    );
}

// --- people ------------------------------------------------------------------------------

/// A database in which run `now` of the repo asks.
fn with_run(conn: Connection) -> Connection {
    insert_run(&conn, "now", "prepare-merge");
    conn
}

fn insert_run(conn: &Connection, id: &str, workflow: &str) {
    insert_test_wf_run(conn, id, workflow, "completed", None);
    set_test_wf_run_repo(conn, id, "r1");
}

/// A person approved the review stop of PR 7 at `head`.
fn accept(conn: &Connection, head: &str) {
    let (stop, gate) = ("2026-01-01T00:01:00Z", "2026-01-01T00:02:00Z");
    insert_run(conn, "stopped", "iterate-pr");
    let output = test_review_stop_output(7, head, "false");
    insert_test_review_stop(conn, "stop", "stopped", 1, stop, &output);
    insert_test_approval_gate(
        conn,
        "gate",
        "stopped",
        2,
        gate,
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
}

fn post_acceptance(conn: &Connection) {
    insert_test_acceptance_record(conn, "record", "stopped", 3, "2026-01-01T00:03:00Z");
}

/// A person signed off the withheld review of PR 7 at `head`, in an earlier run.
fn sign_off(conn: &Connection, head: &str) {
    insert_run(conn, "earlier", "prepare-merge");
    let output = test_withheld_gate_output(7, head, true);
    insert_test_merge_gate_stop(conn, "ask", "earlier", 1, "2026-01-01T00:01:00Z", &output);
    insert_test_pushback_gate(
        conn,
        "answer",
        "earlier",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
    insert_test_merge_answer(conn, "posted", "earlier", 3, "2026-01-01T00:03:00Z", head);
}

impl Checkout {
    /// The facts for the run `now`, about a review of `commit`.
    fn asked(&self, db: &Database, commit: &str, content: &ReviewContent) -> PrFacts {
        let mut input = self.input_with(&review(commit, content));
        input.run_id = Some("now".to_string());
        collect(self.path(), &input, db).facts
    }
}

#[test]
fn an_acceptance_counts_once_posted_with_what_it_covers() {
    let repo = Checkout::new();
    let reviewed = repo.head();
    let conn = with_run(setup_db());
    accept(&conn, &reviewed);
    let blocked = content(false, vec![shown_finding()]);
    let facts = repo.asked(&Database::Open(&conn), &reviewed, &blocked);
    assert_eq!((facts.acceptance, facts.unreadable), (None, vec![]));
    let gap =
        "the acceptance at the review stop is not posted on the PR; resume its iterate-pr run";
    assert_eq!(facts.acceptance_gap.as_deref(), Some(gap));

    post_acceptance(&conn);
    repo.commit_on_base("base.txt", "new\n");
    repo.merge_base_in();
    let facts = repo.asked(&Database::Open(&conn), &reviewed, &blocked);
    assert_eq!(
        facts.acceptance,
        Some(Acceptance {
            by: "devin".to_string(),
            at: "2026-01-01T00:02:30Z".to_string(),
            commit: reviewed,
            covers_head: Some(CoversHead::PlainBaseMerges),
        })
    );
    assert_eq!((facts.acceptance_gap, facts.unreadable), (None, vec![]));
}

#[test]
fn an_acceptance_covers_only_the_findings_the_gate_showed() {
    let repo = Checkout::new();
    let head = repo.head();
    let conn = with_run(setup_db());
    accept(&conn, &head);
    post_acceptance(&conn);
    let db = Database::Open(&conn);
    let mut other = shown_finding();
    other["message"] = json!("something else");
    let mut incomplete = content(false, vec![shown_finding()]);
    incomplete.incomplete = true;
    let not_shown = Some("it has a blocking finding that the approved review stop didn't show");
    for (content, gap) in [
        (content(false, vec![shown_finding(), other]), not_shown),
        (content(false, vec![]), not_shown),
        (content(true, vec![shown_finding()]), None),
        (incomplete, None),
    ] {
        let facts = repo.asked(&db, &head, &content);
        assert_eq!((facts.acceptance, facts.unreadable), (None, vec![]));
        assert_eq!(facts.acceptance_gap.as_deref(), gap);
    }
    let facts = repo.asked(&db, &head, &content(false, vec![json!("text")]));
    assert_eq!(facts.acceptance, None);
    assert!(message(&facts, "acceptance").contains("could not compare the review"));
}

#[test]
fn a_review_without_data_must_be_the_one_the_gate_was_about() {
    let repo = Checkout::new();
    let head = repo.head();
    let conn = with_run(setup_db());
    accept(&conn, &head);
    post_acceptance(&conn);
    let changes = "## Conductor Review Swarm — Changes Requested";
    let accepted = |id: u64, heading: &str| {
        let mut review = review_with_body(&head, &review_body(heading, Some(&head), None));
        review["id"] = json!(id);
        let mut input = repo.input_with(&review);
        input.run_id = Some("now".to_string());
        let facts = collect(repo.path(), &input, &Database::Open(&conn)).facts;
        assert_eq!(facts.unreadable, []);
        let gap = "the review has no readable data and is not the one the gate showed";
        let expected = facts.acceptance.is_none().then_some(gap);
        assert_eq!(facts.acceptance_gap.as_deref(), expected);
        facts.acceptance.is_some()
    };
    assert!(accepted(55, changes));
    assert!(!accepted(56, changes));
    assert!(!accepted(55, "## Conductor Review Swarm — Incomplete"));
}

#[test]
fn a_gap_says_why_nobody_can_have_accepted() {
    let repo = Checkout::new();
    let head = repo.head();
    let blocked = content(false, vec![shown_finding()]);
    let conn = with_run(setup_db());
    let gap = |change: &dyn Fn(&mut Input), db: &Database| {
        let mut input = repo.input_with(&review(&head, &blocked));
        input.run_id = Some("now".to_string());
        change(&mut input);
        let facts = collect(repo.path(), &input, db).facts;
        assert_eq!(facts.acceptance, None);
        facts.acceptance_gap.unwrap()
    };
    let open = Database::Open(&conn);
    assert_eq!(
        gap(&|input| input.run_id = None, &open),
        "no acceptance can be looked up without a workflow run ID and the reviewed commit"
    );
    assert_eq!(
        gap(&|_| {}, &open),
        "no review stop was approved for PR #7 at this commit"
    );
    assert!(
        gap(&|input| input.run_id = Some("other".to_string()), &open)
            .starts_with("the run that asks is not in the database")
    );
    assert_eq!(
        gap(&|_| {}, &Database::Missing),
        "there is no conductor database"
    );
    assert_eq!(
        gap(&|_| {}, &Database::Unreadable("broken".to_string())),
        "looking up an acceptance failed: conductor's database can't be read: broken"
    );
}

#[test]
fn a_sign_off_has_what_it_covers_and_the_run_that_asked() {
    let repo = Checkout::new();
    let signed = repo.head();
    let conn = with_run(setup_db());
    let db = Database::Open(&conn);
    let clear = content(true, vec![]);
    let facts = repo.asked(&db, &signed, &clear);
    assert_eq!((facts.sign_off, facts.unreadable), (None, vec![]));

    sign_off(&conn, &signed);
    let head = repo.commit(REVIEWER, "changed\n");
    let facts = repo.asked(&db, &head, &clear);
    assert_eq!(
        facts.sign_off,
        Some(SignOff {
            by: "devin".to_string(),
            at: "2026-01-01T00:02:30Z".to_string(),
            commit: signed,
            covers_head: Some(CoversHead::NewCommits {
                count: 1,
                pipeline_files: vec![REVIEWER.to_string()]
            }),
            run_id: "earlier".to_string(),
        })
    );
}

#[test]
fn after_a_resolved_conflict_an_acceptance_counts_and_an_earlier_sign_off_does_not() {
    let repo = Checkout::new();
    let head = repo.head();
    let conn = with_run(setup_db());
    accept(&conn, &head);
    post_acceptance(&conn);
    sign_off(&conn, &head);
    let db = Database::Open(&conn);
    let blocked = content(false, vec![shown_finding()]);
    let mut input = repo.input_with(&review(&head, &blocked));
    input.run_id = Some("now".to_string());
    for after_conflict in [false, true] {
        input.request.after_conflict = after_conflict;
        let facts = collect(repo.path(), &input, &db).facts;
        assert_eq!((facts.acceptance_gap, facts.unreadable), (None, vec![]));
        assert_eq!(facts.acceptance.unwrap().commit, head);
        assert_eq!(facts.sign_off.is_none(), after_conflict);
    }
    let notes = sign_off_notes(&repo, &db, &|input| input.request.after_conflict = true);
    let why = "one given before an agent resolved the conflict with the base doesn't cover";
    assert!(notes[0].contains(why), "{notes:?}");
}

#[test]
fn a_sign_off_of_a_commit_that_is_gone_is_named() {
    let repo = Checkout::new();
    let conn = with_run(setup_db());
    sign_off(&conn, &"a".repeat(40));
    let clear = content(true, vec![]);
    let facts = repo.asked(&Database::Open(&conn), &repo.head(), &clear);
    assert_eq!(facts.sign_off.as_ref().unwrap().covers_head, None);
    let why = message(&facts, "sign_off.covers_head");
    assert!(why.starts_with("the sign-off's commit aaaaaaa"), "{why}");
}

/// The notes for the run `now` about a review that carries the notice.
fn sign_off_notes(repo: &Checkout, db: &Database, change: &dyn Fn(&mut Input)) -> Vec<String> {
    let text = format!("{ALL_CLEAR}\n\nThis PR {PIPELINE_CHANGED_NOTICE}.");
    let body = review_body(&text, None, None);
    let mut input = repo.input_with(&review_with_body(&repo.head(), &body));
    input.run_id = Some("now".to_string());
    change(&mut input);
    collect(repo.path(), &input, db).notes
}

#[test]
fn a_note_says_whether_the_gate_asks_about_the_pipeline_again() {
    let repo = Checkout::new();
    let signed = repo.head();
    let conn = with_run(setup_db());
    let db = Database::Open(&conn);
    let asks = |why: &str| {
        let head = repo.head();
        let start = "no earlier sign-off of the review-pipeline changes covers head";
        format!(
            "{start} {} ({why}); the gate asks about them.",
            short(&head)
        )
    };
    let not_asked = "no earlier prepare-merge run asked about the withheld review of this PR";
    assert_eq!(sign_off_notes(&repo, &db, &|_| {}), [asks(not_asked)]);

    sign_off(&conn, &signed);
    let notes = sign_off_notes(&repo, &db, &|_| {});
    let covered = "the changes to the review pipeline were signed off at";
    assert!(notes[0].starts_with(covered), "{notes:?}");

    // Nobody asks, or a person has answered.
    let quiet: [&dyn Fn(&mut Input); 5] = [
        &|input| input.request.ask_sign_off = false,
        &|input| input.request.after_gate = true,
        &|input| input.request.dry_run = true,
        &|input| input.request.signed_off = true,
        &|input| input.run_id = None,
    ];
    for change in quiet {
        assert_eq!(sign_off_notes(&repo, &db, change), Vec::<String>::new());
    }

    repo.commit_on_base("base.txt", "new\n");
    repo.merge_base_in();
    let notes = sign_off_notes(&repo, &db, &|_| {});
    assert!(notes[0].starts_with(covered), "{notes:?}");
    let merge = repo.amend(REVIEWER, "added in the merge\n");
    let why = format!(
        "the merge of main ({}) changed review-pipeline files by hand ({REVIEWER}), which the \
         sign-off for {} doesn't cover",
        short(&merge),
        short(&signed)
    );
    assert_eq!(sign_off_notes(&repo, &db, &|_| {}), [asks(&why)]);

    let head = repo.commit("feature.txt", "more\n");
    let why = format!(
        "the sign-off was given for {}, and head {} has more than merges of main since then",
        short(&signed),
        short(&head)
    );
    assert_eq!(sign_off_notes(&repo, &db, &|_| {}), [asks(&why)]);
}

#[test]
fn a_sign_off_at_this_runs_gate_has_what_it_covers() {
    let repo = Checkout::new();
    let signed = repo.head();
    let head = repo.commit("feature.txt", "more\n");
    let mut input = repo.input_with(&review(&head, &content(true, vec![])));
    input.signed_off_sha = Some(signed.clone());
    let facts = repo.facts(&input);
    assert_eq!(
        facts.gate_sign_off,
        Some(GateSignOff {
            commit: signed,
            covers_head: Some(CoversHead::NewCommits {
                count: 1,
                pipeline_files: vec![]
            }),
        })
    );
    input.signed_off_sha = Some("a".repeat(40));
    assert_eq!(names_of(&repo.facts(&input)), ["gate_sign_off.covers_head"]);
}

#[test]
fn no_database_or_no_run_means_nobody_answered() {
    let repo = Checkout::new();
    let head = repo.head();
    let blocked = content(false, vec![shown_finding()]);
    let facts = repo.asked(&Database::Missing, &head, &blocked);
    assert_eq!((facts.acceptance, facts.sign_off), (None, None));
    assert_eq!(facts.unreadable, []);

    // Without a run nothing is looked up, so a broken database doesn't matter.
    let input = repo.input_with(&review(&head, &blocked));
    let db = Database::Unreadable("broken".to_string());
    assert_eq!(collect(repo.path(), &input, &db).facts.unreadable, []);
}

#[test]
fn a_database_that_cannot_be_read_is_named() {
    let repo = Checkout::new();
    let head = repo.head();
    let blocked = content(false, vec![shown_finding()]);
    let broken = with_run(setup_db());
    drop_test_wf_run_steps(&broken);
    for db in [
        Database::Unreadable("file is not a database".to_string()),
        Database::Open(&broken),
    ] {
        let facts = repo.asked(&db, &head, &blocked);
        assert_eq!(names_of(&facts), ["acceptance", "sign_off"]);
        for unreadable in &facts.unreadable {
            let why = &unreadable.message;
            assert!(why.starts_with("conductor's database can't be read: "));
        }
        assert_eq!((facts.acceptance, facts.sign_off), (None, None));
    }
}

/// A finding about a removed test in `file`.
fn removed_test(file: &str) -> serde_json::Value {
    json!({"reviewer": "Test Coverage", "file": file, "line": 0, "message": "m", "sign_off": true})
}

fn reply(author: &str, body: &str) -> serde_json::Value {
    json!({
        "author": author, "author_type": "User", "author_association": "MEMBER",
        "at": "2026-01-03T00:00:00Z", "path": "", "body": body, "url": "",
    })
}

/// The facts and notes for the run `now` about a review of the head, blocked by a removed test, and
/// `also`, an earlier review.
fn with_earlier_review(repo: &Checkout, db: &Database, also: &str, message: &str) -> Collected {
    let mut finding = shown_finding();
    finding["sign_off"] = json!(true);
    finding["message"] = json!(message);
    let blocked = content(false, vec![finding]);
    let mut earlier = review(also, &blocked);
    earlier["id"] = json!(54);
    earlier["submitted_at"] = json!("2026-01-01T00:00:00Z");
    let mut input = repo.input();
    input.reviews = answer(&json!([earlier, review(&repo.head(), &blocked)]));
    input.run_id = Some("now".to_string());
    // Nobody has replied: the replies were fetched and are empty.
    input.replies = Some(answer(&json!({ "replies": [] })));
    collect(repo.path(), &input, db)
}

#[test]
fn an_earlier_acceptance_of_the_same_finding_is_shown_and_accepts_nothing() {
    let repo = Checkout::new();
    let earlier = repo.head();
    // What the gate showed.
    let (file, message) = ("src/a.rs", "allocates");
    let conn = with_run(setup_db());
    accept(&conn, &earlier);
    let db = Database::Open(&conn);
    repo.commit("feature.txt", "more\n");
    // Not posted, so it doesn't count.
    let facts = with_earlier_review(&repo, &db, &earlier, message).facts;
    assert_eq!(facts.earlier_acceptances, [None]);

    post_acceptance(&conn);
    let mut expected = EarlierAcceptance {
        commit: earlier.clone(),
        accepted_by: "devin".to_string(),
        accepted_at: "2026-01-01T00:02:30Z".to_string(),
        file_changed: Some(false),
    };
    let facts = with_earlier_review(&repo, &db, &earlier, message).facts;
    assert_eq!(facts.earlier_acceptances, [Some(expected.clone())]);
    assert_eq!((facts.acceptance, facts.unreadable), (None, vec![]));

    repo.commit(file, "changed\n");
    expected.file_changed = Some(true);
    let facts = with_earlier_review(&repo, &db, &earlier, message).facts;
    assert_eq!(facts.earlier_acceptances, [Some(expected)]);

    let facts = with_earlier_review(&repo, &db, &earlier, "about something else").facts;
    assert_eq!(facts.earlier_acceptances, [None]);
}

#[test]
fn a_failed_lookup_of_earlier_acceptances_is_only_a_note() {
    let repo = Checkout::new();
    let earlier = repo.head();
    repo.commit("feature.txt", "more\n");
    let broken = Database::Unreadable("broken".to_string());
    let collected = with_earlier_review(&repo, &broken, &earlier, "m");
    assert_eq!(collected.facts.earlier_acceptances, [None]);
    assert_eq!(names_of(&collected.facts), ["acceptance", "sign_off"]);
    let note = "could not look up earlier acceptances of the sign-off findings (conductor's \
                database can't be read: broken); the gate won't name one.";
    assert_eq!(collected.notes, [note]);
}

/// The facts and notes for the run `now` about a review of the head, blocked by `findings`.
fn blocked_at_head(repo: &Checkout, db: &Database, findings: Vec<serde_json::Value>) -> Collected {
    let mut input = repo.input_with(&review(&repo.head(), &content(false, findings)));
    input.run_id = Some("now".to_string());
    collect(repo.path(), &input, db)
}

#[test]
fn an_acceptance_that_ended_is_given_with_what_changed() {
    let repo = Checkout::new();
    let file = "src/a.rs";
    repo.commit(file, "one\n");
    let accepted = repo.head();
    let conn = with_run(setup_db());
    accept(&conn, &accepted);
    post_acceptance(&conn);
    let db = Database::Open(&conn);
    let mut other = shown_finding();
    other["title"] = json!("another problem");

    // A commit elsewhere ends nothing.
    repo.commit("feature.txt", "more\n");
    let facts = blocked_at_head(&repo, &db, vec![shown_finding()]).facts;
    assert_eq!(facts.ended_acceptances, [None]);

    repo.commit(file, "two\n");
    let mut carried = shown_finding();
    carried["title"] = json!(
        "Still open from the previous review (aaaaaaaa): neither fixed nor answered. allocates"
    );
    let findings = vec![other, carried, removed_test(file), json!("text")];
    let collected = blocked_at_head(&repo, &db, findings);
    let ended = &collected.facts.ended_acceptances;
    assert_eq!(ended.len(), 4);
    assert_eq!((&ended[0], &ended[2], &ended[3]), (&None, &None, &None));
    let ended = ended[1].as_ref().unwrap();
    assert_eq!(ended.commit, accepted);
    assert_eq!(ended.accepted_by, "devin");
    assert_eq!(ended.changed_files, [file]);
    assert!(ended.diff.contains("-one\n+two"), "{}", ended.diff);
    assert_eq!(collected.facts.acceptance, None);

    repo.commit(file, &"a long line\n".repeat(1000));
    let facts = blocked_at_head(&repo, &db, vec![shown_finding()]).facts;
    let diff = &facts.ended_acceptances[0].as_ref().unwrap().diff;
    assert!(diff.chars().count() < 3100);
    assert!(diff.lines().last().unwrap().starts_with("[cut: "));

    // Nobody can be asked after the gate, or without ask_sign_off.
    for (ask, after) in [(false, false), (true, true)] {
        let blocked = content(false, vec![shown_finding()]);
        let mut input = repo.input_with(&review(&repo.head(), &blocked));
        input.run_id = Some("now".to_string());
        input.request.ask_sign_off = ask;
        input.request.after_gate = after;
        let facts = collect(repo.path(), &input, &db).facts;
        assert_eq!(facts.ended_acceptances, [None]);
    }
}

#[test]
fn a_failed_lookup_of_an_ended_acceptance_is_only_a_note() {
    let repo = Checkout::new();
    let broken = Database::Unreadable("broken".to_string());
    let collected = blocked_at_head(&repo, &broken, vec![shown_finding()]);
    assert_eq!(collected.facts.ended_acceptances, [None]);
    assert_eq!(names_of(&collected.facts), ["acceptance", "sign_off"]);
    let note = "could not look up earlier acceptances of the findings (conductor's database can't \
                be read: broken); the gate won't ask about them.";
    assert!(collected.notes.contains(&note.to_string()));
}

/// Who answered a review whose findings are about removed tests in `src/a.rs` and `src/b.rs`.
fn answered(replies: Vec<serde_json::Value>) -> Vec<String> {
    let repo = Checkout::new();
    let findings = vec![removed_test("src/a.rs"), removed_test("src/b.rs")];
    let blocked = content(false, findings);
    let mut input = repo.input_with(&review(&repo.head(), &blocked));
    input.replies = Some(answer(&json!({ "replies": replies })));
    let facts = repo.facts(&input);
    assert_eq!(facts.unreadable, []);
    facts.answered_by.unwrap()
}

#[test]
fn a_review_is_answered_when_replies_name_every_file() {
    let mut inline = reply("zoe", "Moved.");
    inline["path"] = json!("src/a.rs");
    let both = vec![
        inline.clone(),
        reply("amy", "b.rs: it tested the old name"),
        reply("amy", "and src/b.rs again"),
        reply("ben", "thanks"),
    ];
    assert_eq!(answered(both), ["amy", "zoe"]);
    assert_eq!(answered(vec![inline]), Vec::<String>::new());
    assert_eq!(answered(vec![]), Vec::<String>::new());
}

#[test]
fn only_a_trusted_persons_own_later_reply_counts() {
    let names_both = "src/a.rs and src/b.rs";
    assert_eq!(answered(vec![reply("amy", names_both)]), ["amy"]);
    let changed = |key: &str, value: &str| {
        let mut reply = reply("amy", names_both);
        reply[key] = json!(value);
        reply
    };
    for reply in [
        changed("author_type", "Bot"),
        changed("author", "app[bot]"),
        changed("author_association", "CONTRIBUTOR"),
        changed("at", REVIEWED_AT),
        changed("body", &format!("[Pushback on x] {names_both}")),
        changed("body", &format!("[Clarify on x] {names_both}")),
        changed("body", &format!("[Checked for x] {names_both}")),
        changed("body", &format!("  [Pushback on x] {names_both}")),
        changed("body", &format!("{names_both} <!-- conductor-reply -->")),
    ] {
        assert_eq!(
            answered(vec![reply.clone()]),
            Vec::<String>::new(),
            "{reply}"
        );
    }
}

#[test]
fn replies_matter_only_to_a_review_blocked_by_removed_tests_alone() {
    let repo = Checkout::new();
    let head = repo.head();
    let of = |findings: Vec<serde_json::Value>, replies: Option<Read>| {
        let mut input = repo.input_with(&review(&head, &content(false, findings)));
        input.replies = replies;
        repo.facts(&input)
    };
    for findings in [
        vec![],
        vec![removed_test("src/a.rs"), shown_finding()],
        vec![removed_test(" ")],
    ] {
        let facts = of(findings, None);
        assert_eq!(facts.answered_by, Some(vec![]));
        assert_eq!(facts.unreadable, []);
    }
    let whole = answer(&json!({"replies": [reply("amy", "src/a.rs")]}));
    let mut unread: Vec<Option<Read>> = no_answers(&whole).into_iter().map(Some).collect();
    unread.push(None);
    for replies in unread {
        let facts = of(vec![removed_test("src/a.rs")], replies);
        assert_eq!(facts.answered_by, None);
        assert_eq!(names_of(&facts), ["answered_by"]);
    }
}

// --- nothing changes ---------------------------------------------------------------------

type Files = BTreeMap<PathBuf, Vec<u8>>;

/// Every file under `dir` with its content, without `.git`.
fn files_under(dir: &Path) -> Files {
    let mut files = Files::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if !path.ends_with(".git") {
                    folders.push(path);
                }
            } else {
                files.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
    }
    files
}

/// What git says of the refs and the worktree, and the bytes of HEAD, the index, the database and
/// the worktree's files.
fn everything(repo: &Checkout, db: &Path) -> (Vec<String>, Vec<Vec<u8>>, Files) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let said = vec![git(&["for-each-ref"]), git(&["status", "--porcelain"])];
    let git_dir = repo.path().join(".git");
    let kept = [
        git_dir.join("HEAD"),
        git_dir.join("index"),
        db.to_path_buf(),
    ]
    .iter()
    .map(|file| std::fs::read(file).unwrap())
    .collect();
    (said, kept, files_under(repo.path()))
}

#[test]
fn collecting_the_facts_changes_nothing() {
    let repo = Checkout::conflicting();
    let signed = git_rev(repo.path(), "HEAD~1");
    let reviewed = repo.head();
    // A hand-changed merge and a conflict with the base make git merge both ways.
    repo.git(&["merge", "-q", "--no-edit", "-X", "ours", "main"]);
    repo.commit_on_base("shared.txt", "theirs again\n");
    write_fixture(repo.path(), "feature.txt", "not committed\n");
    write_fixture(repo.path(), "untracked.txt", "untracked\n");

    let (db_file, conn) = TestDb::open();
    insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
    let conn = with_run(conn);
    accept(&conn, &reviewed);
    post_acceptance(&conn);
    sign_off(&conn, &signed);
    drop(conn);

    let before = everything(&repo, db_file.path());
    let conn = crate::db::open_database_read_only(db_file.path())
        .unwrap()
        .unwrap();
    let blocked = content(false, vec![shown_finding()]);
    let facts = repo.asked(&Database::Open(&conn), &reviewed, &blocked);
    drop(conn);
    assert_eq!(everything(&repo, db_file.path()), before);

    // It did read all of it.
    assert_eq!(facts.unreadable, []);
    let files = vec!["shared.txt".to_string()];
    assert_eq!(
        facts.base,
        Some(Base::Conflicts {
            files: files.clone()
        })
    );
    let covers_head = Some(CoversHead::HandChangedBaseMerges {
        files,
        pipeline_files: vec![],
    });
    assert_eq!(facts.acceptance.unwrap().covers_head, covers_head);
    assert!(facts.sign_off.is_some());
}
