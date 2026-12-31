//! Building a review (#4729). The recorded cases are inputs run through `submit-review.sh` as it
//! was before (at 2b9ab2cb), with the event and the body it posted and what git told it.

use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use super::*;
use crate::pipeline::posted_review::tests::{comment, read, review, Random, SHA};
use crate::pipeline::posted_review::{commit_marker, ReviewData, REVIEW_MARKER};

const GOLDEN: &str = include_str!("testdata/review_body_golden.jsonl");
const OLDER: &str = "77ab000000000000000000000000000000000000";
const DATA_START: &str = "<!-- conductor-review-data:v1 ";

/// A git history given as data. What isn't there is a failed lookup.
#[derive(Default, Deserialize)]
struct Told {
    changed_files: Vec<String>,
    changed_lines: ChangedLines,
    /// Git can't compare HEAD with the base branch, and says this.
    #[serde(default)]
    diff_error: Option<String>,
    commits_since: Option<usize>,
    files_since: Option<usize>,
    known: Vec<String>,
    /// By `<commit> <file>:<line>`.
    line_changes: BTreeMap<String, Option<LineChange>>,
    /// By `<commit> <file>`.
    file_changes: BTreeMap<String, Option<String>>,
}

#[derive(Clone, Deserialize)]
struct LineChange {
    commit: Option<String>,
}

impl PrHistory for Told {
    fn changed_files(&self, _: &str) -> Result<Vec<String>, String> {
        self.diff_error
            .clone()
            .map_or(Ok(self.changed_files.clone()), Err)
    }
    fn changed_lines(&self, _: &str) -> Result<ChangedLines, String> {
        self.diff_error
            .clone()
            .map_or(Ok(self.changed_lines.clone()), Err)
    }
    fn commits_since(&self, _: &str) -> Result<usize, String> {
        self.commits_since.ok_or_else(|| "no count".to_string())
    }
    fn files_since(&self, _: &str, _: Option<&[String]>) -> Result<usize, String> {
        self.files_since.ok_or_else(|| "no count".to_string())
    }
    fn knows(&self, commit: &str) -> bool {
        self.known.iter().any(|known| known == commit)
    }
    fn line_change(&self, since: &str, file: &str, line: &str) -> Result<Option<String>, String> {
        let told = self.line_changes.get(&format!("{since} {file}:{line}"));
        let change = told.cloned().flatten();
        change.map(|c| c.commit).ok_or("untraceable".to_string())
    }
    fn file_change(&self, since: &str, file: &str) -> Result<Option<String>, String> {
        let told = self.file_changes.get(&format!("{since} {file}"));
        told.cloned().ok_or("no history".to_string())
    }
}

/// A PR that changes line 1 of src/a.txt.
fn one_file() -> Told {
    Told {
        changed_files: vec!["src/a.txt".to_string()],
        changed_lines: ChangedLines::from([("src/a.txt".to_string(), vec![(1, 1)])]),
        ..Told::default()
    }
}

/// The input for `aggregate`: a full review by everyone, of the PR's head.
fn input(aggregate: Value) -> Value {
    json!({
        "aggregate": aggregate, "delivery": "review", "own_pr": false, "base": "main",
        "reviewed_commit": SHA, "pr_head": SHA, "scope": {"kind": "full"},
        "previous_round": null,
        "detected": {"code": false, "security": false, "workflow": false, "context": null},
        "sections": {"skipped_reviewers": true, "coverage": true, "since_last_review": true},
        "pipeline_notice": null, "repo_sections": null, "file_issues": false, "filed": [],
    })
}

fn approved() -> Value {
    json!({"overall_approved": true, "reviewed_by": "Architecture", "summary": "s"})
}

fn finding(line: u64, message: &str) -> Value {
    json!({
        "file": "src/a.txt", "line": line, "severity": "warning", "reviewer": "Correctness",
        "message": message,
    })
}

fn blocked(findings: Value) -> Value {
    json!({
        "overall_approved": false, "reviewed_by": "Correctness", "summary": "s",
        "blocking_findings": findings,
    })
}

fn built(input: &Value, history: &Told) -> ReviewAnswer {
    let input = ReviewBodyInput::parse(&input.to_string()).unwrap();
    build(&input, history).unwrap()
}

/// The answer to the input for `aggregate` with `changes` to its fields.
fn answer(aggregate: Value, changes: Value) -> ReviewAnswer {
    let mut input = input(aggregate);
    for (key, value) in changes.as_object().unwrap() {
        input[key] = value.clone();
    }
    built(&input, &one_file())
}

fn noted(answer: &ReviewAnswer, text: &str) -> bool {
    answer.notes.iter().any(|note| note.contains(text))
}

// --- recorded cases ----------------------------------------------------------------------

/// A body as its text up to the data marker, and the data as JSON.
fn split(body: &str) -> (&str, Option<Value>) {
    let Some((text, data)) = body.rsplit_once(DATA_START) else {
        return (body, None);
    };
    let data = STANDARD.decode(data.strip_suffix(" -->").unwrap()).unwrap();
    (text, Some(serde_json::from_slice(&data).unwrap()))
}

#[test]
fn recorded_reviews_are_built_as_the_old_script_built_them() {
    let cases: Vec<Value> = GOLDEN
        .lines()
        .map(|line| serde_json::from_str(line).expect("a golden line is JSON"))
        .collect();
    assert_eq!(cases.len(), 26);
    for case in &cases {
        let name = &case["name"];
        let history: Told = serde_json::from_value(case["history"].clone()).unwrap();
        let answer = built(&case["input"], &history);
        assert_eq!(json!(answer.event), case["old"]["event"], "{name}");
        let (text, data) = split(&answer.body);
        let (old_text, old_data) = split(case["old"]["body"].as_str().unwrap());
        assert_eq!(text, old_text, "{name}");
        assert_eq!(data, old_data, "{name}");
        assert_eq!(answer.has_data, old_data.is_some(), "{name}");
    }
}

// --- written and read back ---------------------------------------------------------------

#[test]
fn a_review_of_any_findings_is_read_back_with_its_verdict_findings_and_scope() {
    for seed in 0..500 {
        let mut random = Random::new(seed);
        let content = random.content();
        let mut fields = json!({
            "overall_approved": content.overall_approved,
            "reviewed_by": content.reviewed_by.join(", "), "summary": content.summary,
            "blocking_findings": content.blocking_findings,
            "answered_findings": content.answered_findings,
            "decided_findings": content.decided_findings,
            "nonblocking_warnings": content.nonblocking_warnings,
            "unverified_findings": content.unverified_findings,
            "accepted_findings": content.accepted_findings,
        });
        for key in [
            "accepted_sign_offs",
            "fixed_elsewhere_findings",
            "off_diff_findings",
        ] {
            fields[key] = json!(random.findings());
        }
        // Half of the PRs have a diff, with some of the files the findings name.
        let mut history = one_file();
        if random.flag() {
            history.changed_files.clear();
        } else {
            let named = content.blocking_findings.iter();
            let files = named.filter_map(|f| f.get("file")?.as_str());
            history.changed_files.extend(files.map(str::to_string));
        }
        let mut input = input(fields);
        input["scope"] = json!(content.scope);
        input["pr_head"] = json!([SHA, OLDER][random.below(2)]);
        input["detected"]["code"] = json!([None, Some(true), Some(false)][random.below(3)]);
        input["pipeline_notice"] = json!({"text": random.text(), "withhold_approval": false});
        input["repo_sections"] = json!(random.text());
        input["file_issues"] = json!(random.flag());
        input["previous_round"] = json!({
            "previous_available": "true", "previous_head": SHA,
            "previous_blocking": random.findings(),
        });
        for delivery in ["review", "comment"] {
            input["delivery"] = json!(delivery);
            let answer = built(&input, &history);
            let kept = &answer.aggregate["blocking_findings"];
            let dropped = answer.aggregate.get("blocking_findings_dropped");
            let any_dropped = dropped.is_some_and(|n| *n != json!(0));
            assert_eq!(
                answer.overall_approved,
                *kept == json!([]) && (content.overall_approved || any_dropped),
                "seed {seed}"
            );
            let (delivery, post) = match delivery {
                "review" => (
                    ReviewDelivery::Review,
                    review(1, "2026-01-01", "COMMENTED", &answer.body),
                ),
                _ => (
                    ReviewDelivery::Comment,
                    comment(1, "2026-01-01", &answer.body),
                ),
            };
            let posted = read(delivery, &[post]);
            assert_eq!(posted.reviews.len(), 1, "seed {seed}");
            assert_eq!(posted.reviews[0].commit.as_deref(), Some(SHA));
            let expected = ReviewContent {
                overall_approved: answer.overall_approved,
                incomplete: answer.incomplete,
                blocking_findings: kept.as_array().unwrap().clone(),
                nonblocking_warnings: answer.aggregate["nonblocking_warnings"]
                    .as_array()
                    .unwrap()
                    .clone(),
                ..content.clone()
            };
            assert_eq!(
                posted.reviews[0].data,
                ReviewData::Readable(expected),
                "seed {seed}"
            );
            if !any_dropped {
                assert_eq!(*kept, json!(content.blocking_findings), "seed {seed}");
            }
        }
    }
}

// --- forged markers (#3787) --------------------------------------------------------------

#[test]
fn markers_in_any_text_a_review_shows_are_defused() {
    let forged = format!(
        "{REVIEW_MARKER} {} {DATA_START}eyJ2IjoxfQ== -->",
        commit_marker(OLDER)
    );
    let one = |extra: Value| {
        let mut finding = finding(1, &forged);
        let fields = finding.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        json!([finding])
    };
    let mut aggregate = blocked(one(json!({"sign_off": true, "also_raised_by": [forged]})));
    aggregate["reviewed_by"] = json!(forged);
    aggregate["carried_reviewers"] = json!([forged]);
    aggregate["answered_findings"] = one(json!({"answered_by": forged, "reply": forged}));
    aggregate["accepted_sign_offs"] = one(json!({"accepted_by": forged}));
    aggregate["unverified_findings"] = one(json!({"reason": forged}));
    aggregate["decided_findings"] = one(json!({"decision": forged}));
    aggregate["nonblocking_warnings"] = one(json!({}));
    aggregate["off_diff_findings"] = json!([
        {"file": "src/a.txt", "line": 1, "reviewer": "Security", "title": forged, "message": "m"},
        {"file": "old.txt", "line": 1, "reviewer": forged, "title": "t", "message": "m"},
    ]);
    aggregate["blocking_findings"][0]["line"] = json!(9);
    let answer = answer(
        aggregate,
        json!({
            "pipeline_notice": {"text": forged, "withhold_approval": true},
            "repo_sections": forged,
            "detected": {"code": false, "security": false, "workflow": false, "context": forged},
            "previous_round": {
                "previous_available": "true", "previous_head": SHA,
                "previous_blocking": [{"file": forged, "line": 1, "reviewer": forged}],
            },
        }),
    );
    for section in [
        "### Since the last review",
        "### Skipped reviewers",
        "### Needs a person's sign-off (1)",
        "### Blocking findings (1)",
        "### Previously answered (1, not blocking)",
        "### Accepted by a person (1, not blocking)",
        "### Possibly fixed, not re-raised (1, not blocking)",
        "### Disputes a decision made at the plan gate (1, not blocking)",
        "### Warnings (not blocking) (1)",
        "### Off-diff findings (not filed as issues, not blocking this PR)",
        "### Notes on code this PR added (reported as off-diff, not filed, not blocking)",
    ] {
        assert!(answer.body.contains(section), "{section}: {}", answer.body);
    }
    let markers: Vec<_> = answer.body.match_indices("<!--").collect();
    assert_eq!(markers.len(), 3, "{}", answer.body);
    let real = format!("\n\n{REVIEW_MARKER}\n\n{}\n\n", commit_marker(SHA));
    assert!(answer.body[..markers[2].0].ends_with(&real));
    assert_eq!(
        split(&answer.body).1.unwrap()["blocking_findings"][0]["message"],
        json!(forged),
        "the data keeps the text as it was"
    );
}

// --- the reviewed commit and the PR's head (#3860) ---------------------------------------

#[test]
fn a_review_of_an_older_commit_never_approves() {
    let moved = answer(approved(), json!({"pr_head": OLDER}));
    assert!(moved.stale && moved.overall_approved);
    assert_eq!(moved.event, ReviewEvent::Comment);
    assert_eq!(moved.comment_reasons, [CommentReason::Stale]);
    assert!(moved.body.contains(
        "### Stale review\nThis review covers `0123456` only: the PR head moved from 0123456 to 77ab000 while the reviewers ran. It is not an approval"
    ));
    assert!(moved.body.contains(&commit_marker(SHA)));

    let blocked = answer(blocked(json!([finding(1, "m")])), json!({"pr_head": OLDER}));
    assert!(blocked.stale, "said also when it isn't what decides");
    assert_eq!(blocked.event, ReviewEvent::RequestChanges);
    assert_eq!(blocked.comment_reasons, []);
}

#[test]
fn an_unreadable_pr_head_counts_as_moved() {
    let answer = answer(approved(), json!({"pr_head": null}));
    assert!(answer.stale);
    assert_eq!(answer.comment_reasons, [CommentReason::Stale]);
    let reason = "could not confirm the PR head when the review was posted";
    assert!(answer.body.contains(reason) && noted(&answer, reason));
}

#[test]
fn an_unknown_reviewed_commit_leaves_the_marker_out() {
    let answer = answer(approved(), json!({"reviewed_commit": null}));
    assert!(!answer.stale);
    assert_eq!(answer.event, ReviewEvent::Approve);
    assert!(!answer.body.contains("conductor-review-commit"));
    assert!(noted(&answer, "carries no commit marker"));
}

// --- the verdict and the event -----------------------------------------------------------

#[test]
fn a_clean_review_approves() {
    let answer = answer(approved(), json!({}));
    assert_eq!(answer.event, ReviewEvent::Approve);
    assert!(answer.overall_approved && answer.has_data);
    assert!(!answer.incomplete);
    assert_eq!(answer.comment_reasons, []);
    // Also of one's own PR: GitHub refuses that itself.
    let own = self::answer(approved(), json!({"own_pr": true}));
    assert_eq!(own.event, ReviewEvent::Approve);
}

#[test]
fn a_blocking_finding_requests_changes() {
    // Whatever the aggregator says of the whole.
    let mut aggregate = blocked(json!([finding(1, "m")]));
    aggregate["overall_approved"] = json!(true);
    let answer = answer(aggregate, json!({}));
    assert_eq!(answer.event, ReviewEvent::RequestChanges);
    assert!(!answer.overall_approved);
}

#[test]
fn a_block_without_a_finding_never_approves() {
    let answer = answer(blocked(json!([])), json!({}));
    assert_eq!(answer.event, ReviewEvent::RequestChanges);
    assert!(noted(&answer, "not approving"));
}

#[test]
fn comment_delivery_is_the_first_reason_and_the_others_follow() {
    let clean = answer(approved(), json!({"delivery": "comment"}));
    assert_eq!(clean.event, ReviewEvent::Comment);
    assert_eq!(clean.comment_reasons, [CommentReason::Delivery]);
    let all = answer(
        approved(),
        json!({
            "delivery": "comment", "pr_head": null,
            "pipeline_notice": {"text": "n", "withhold_approval": true},
            "detected": {"code": true, "security": true, "workflow": false},
        }),
    );
    assert_eq!(
        all.comment_reasons,
        [
            CommentReason::Delivery,
            CommentReason::PipelineChanged,
            CommentReason::Stale,
            CommentReason::Incomplete,
        ]
    );
}

#[test]
fn a_changed_pipeline_withholds_the_approval() {
    let notice = |withhold: bool| {
        let notice = json!({"text": "> n", "withhold_approval": withhold});
        json!({ "pipeline_notice": notice })
    };
    let withheld = answer(approved(), notice(true));
    assert_eq!(withheld.event, ReviewEvent::Comment);
    assert_eq!(withheld.comment_reasons, [CommentReason::PipelineChanged]);
    assert!(withheld.overall_approved);
    assert!(withheld.body.contains("\n\n> n\n\n"));
    let allowed = answer(approved(), notice(false));
    assert_eq!(allowed.event, ReviewEvent::Approve);
}

#[test]
fn a_missing_reviewer_makes_the_review_incomplete() {
    let answer = answer(
        approved(),
        json!({"detected": {"code": true, "security": false, "workflow": false}}),
    );
    assert!(answer.incomplete);
    assert_eq!(answer.comment_reasons, [CommentReason::Incomplete]);
    assert!(answer
        .body
        .starts_with("## Conductor Review Swarm — Incomplete\n"));
    assert!(answer
        .body
        .contains("- **Performance** — did not report although the diff has code changes\n"));
    let off = json!({"skipped_reviewers": false, "coverage": true, "since_last_review": true});
    let unchecked = self::answer(
        approved(),
        json!({"sections": off, "detected": {"code": true, "security": true, "workflow": true}}),
    );
    assert!(!unchecked.incomplete);
    assert_eq!(unchecked.event, ReviewEvent::Approve);
}

#[test]
fn a_failed_detector_makes_a_missing_reviewer_count() {
    for field in ["code", "security", "workflow"] {
        let mut detected = json!({"code": false, "security": false, "workflow": false});
        detected[field] = Value::Null;
        let missing = answer(approved(), json!({"detected": detected}));
        assert!(missing.incomplete, "{field}");
        assert!(missing.body.contains("the diff could not be checked for"));
        let mut everyone = approved();
        everyone["reviewed_by"] =
            json!("Security, performance, error-handling, Test Coverage, Workflow Semantics");
        assert!(!answer(everyone, json!({"detected": detected})).incomplete);
    }
}

#[test]
fn only_sign_off_findings_ask_for_a_person() {
    let mut sign_off = finding(1, "removes a test");
    sign_off["sign_off"] = json!(true);
    let only = answer(blocked(json!([sign_off])), json!({"own_pr": true}));
    assert_eq!(only.event, ReviewEvent::Comment);
    assert_eq!(
        only.comment_reasons,
        [CommentReason::NeedsSignOff, CommentReason::OwnPr]
    );
    assert!(only
        .body
        .contains("- `src/a.txt:1`: removes a test\n\nTo clear them"));
    for other in [finding(1, "m"), json!("no object")] {
        let both = answer(blocked(json!([sign_off, other])), json!({}));
        assert_eq!(both.event, ReviewEvent::RequestChanges);
        assert!(both
            .body
            .contains("the other blocking findings are separate"));
    }
}

#[test]
fn changes_on_ones_own_pr_are_a_comment() {
    let answer = answer(blocked(json!([finding(1, "m")])), json!({"own_pr": true}));
    assert_eq!(answer.event, ReviewEvent::Comment);
    assert_eq!(answer.comment_reasons, [CommentReason::OwnPr]);
    assert!(!answer.overall_approved);
}

#[test]
fn an_answered_security_finding_blocks_until_a_person_answers() {
    let mut answered = finding(1, "m");
    answered["reviewer"] = json!("Security");
    answered["answered_by"] = json!("bot");
    answered["reply"] = json!("r");
    let mut aggregate = approved();
    aggregate["answered_findings"] = json!([answered]);
    let by_bot = answer(aggregate.clone(), json!({}));
    assert_eq!(by_bot.event, ReviewEvent::RequestChanges);
    assert_eq!(by_bot.aggregate["answered_findings"], json!([]));
    let blocking = &by_bot.aggregate["blocking_findings"][0];
    assert!(blocking.get("answered_by").is_none());
    assert!(blocking.get("reply").is_none());
    aggregate["answered_findings"][0]["answered_by_person"] = json!(true);
    assert_eq!(answer(aggregate, json!({})).event, ReviewEvent::Approve);
}

// --- dropped findings --------------------------------------------------------------------

#[test]
fn findings_outside_the_diff_are_dropped() {
    let mut elsewhere = finding(3, "not here");
    elsewhere["file"] = json!("src/nope.txt");
    let mut aggregate = blocked(json!([elsewhere]));
    aggregate["nonblocking_warnings"] = json!([elsewhere]);
    let answer = answer(aggregate.clone(), json!({}));
    assert_eq!(answer.event, ReviewEvent::Approve, "nothing else blocked");
    assert_eq!(answer.aggregate["blocking_findings_dropped"], json!(1));
    assert_eq!(answer.dropped.len(), 2);
    assert_eq!(
        json!(answer.dropped[0]),
        json!({
            "file": "src/nope.txt", "line": 3, "reviewer": "Correctness", "why": "outside_diff",
            "severity": "warning", "title": null, "message": "not here",
        })
    );
    assert!(!answer.body.contains("not here"));
}

#[test]
fn nothing_is_dropped_without_a_diff() {
    let mut elsewhere = finding(3, "m");
    elsewhere["file"] = json!("src/nope.txt");
    let aggregate = blocked(json!([elsewhere]));
    for (base, history) in [(Value::Null, one_file()), (json!("main"), Told::default())] {
        let mut input = input(aggregate.clone());
        input["base"] = base;
        let answer = built(&input, &history);
        assert_eq!(answer.event, ReviewEvent::RequestChanges);
        assert_eq!(answer.dropped, []);
        assert!(noted(&answer, "skipping off-diff filter"));
    }
}

#[test]
fn a_failed_git_diff_is_told_apart_from_an_empty_one() {
    let mut aggregate = blocked(json!([finding(3, "m")]));
    aggregate["off_diff_findings"] = json!([finding(1, "m")]);
    let failed = Told {
        diff_error: Some("unknown revision".to_string()),
        ..Told::default()
    };
    let answer = built(&input(aggregate.clone()), &failed);
    for rest in [
        "skipping off-diff filter",
        "off-diff findings are not checked",
    ] {
        let note = answer.notes.iter().find(|n| n.contains(rest)).unwrap();
        let said = "Warning: git diff origin/main...HEAD failed (unknown revision) — ";
        assert!(note.starts_with(said), "{note}");
    }
    let empty = built(&input(aggregate), &Told::default());
    assert!(noted(
        &empty,
        "git diff returned no files for origin/main...HEAD"
    ));
    assert!(!noted(&empty, "failed"));
}

#[test]
fn a_ruled_resolved_finding_shows_the_reviewers_reason() {
    let previous =
        |line: u64| json!({"file": "src/a.txt", "line": line, "reviewer": "Correctness"});
    let mut aggregate = blocked(json!([finding(38, "another one")]));
    aggregate["resolved_findings"] = json!([
        {"file": "src/a.txt", "line": 40, "reviewer": "Correctness", "reason": "one per enum\nstays"},
        {"file": "src/a.txt", "line": 90, "reviewer": "Correctness", "reason": ""},
    ]);
    let answer = answer(
        aggregate,
        json!({"previous_round": {
            "previous_available": "true", "previous_head": SHA,
            "previous_blocking": [previous(38), previous(40), previous(90)],
        }}),
    );
    let expected = "### Since the last review\n\
        - **Still open:** `src/a.txt:38` (Correctness)\n\
        - **Resolved:** `src/a.txt:40` (Correctness) — the reviewer: one per enum stays\n\
        - **Resolved:** `src/a.txt:90` (Correctness) — the reviewer says so\n";
    assert!(answer.body.contains(expected), "{}", answer.body);
}

#[test]
fn an_accepted_finding_is_shown_and_kept_for_the_next_round() {
    let carry = "Still open from the previous review (abcdef01): neither fixed nor answered. ";
    let accepted = json!({
        "file": "src/a.txt", "line": 40, "severity": "warning", "reviewer": "Correctness",
        "message": "loads every row", "carried_from": "abcdef01", "accepted_by": "devin",
        "accepted_commit": "ccccccc",
    });
    // A new finding at the same line is another one.
    let mut aggregate = blocked(json!([finding(40, "another one")]));
    aggregate["accepted_findings"] = json!([accepted]);
    aggregate["accepted_sign_offs"] = json!([{
        "file": "tests/a.txt", "line": 1, "severity": "critical", "reviewer": "Test Coverage",
        "message": "Removed test `gone`", "accepted_by": "devin", "accepted_commit": "ddddddd",
    }]);
    let previous = |message: &str| {
        json!({"file": "src/a.txt", "line": 40, "reviewer": "Correctness", "message": message})
    };
    let answer = answer(
        aggregate,
        json!({"previous_round": {
            "previous_available": "true", "previous_head": SHA,
            "previous_blocking": [
                previous(&format!("{carry}loads every row")), previous("another one"),
            ],
        }}),
    );
    let expected = "### Since the last review\n\
        - **Accepted by a person:** `src/a.txt:40` (Correctness) — by devin at ccccccc\n\
        - **Still open:** `src/a.txt:40` (Correctness)\n";
    assert!(answer.body.contains(expected), "{}", answer.body);
    assert!(
        answer
            .body
            .contains("### Accepted by a person (2, not blocking)"),
        "{}",
        answer.body
    );
    let data = split(&answer.body).1.unwrap();
    assert_eq!(data["accepted_findings"], json!([accepted]));
}

#[test]
fn an_off_diff_finding_on_a_changed_line_is_a_note_or_a_duplicate() {
    let mut aggregate = blocked(json!([finding(1, "m")]));
    aggregate["off_diff_findings"] = json!([
        {"file": "src/a.txt", "line": "1", "reviewer": "Security", "title": "dup", "message": "x"},
        {"file": "src/a.txt", "line": 7, "reviewer": "Security", "title": "old", "message": "x"},
    ]);
    let duplicate = answer(aggregate.clone(), json!({}));
    assert_eq!(duplicate.dropped.len(), 1);
    assert_eq!(duplicate.dropped[0].why, DropReason::AlreadyBlocking);
    assert_eq!(duplicate.dropped[0].title, json!("dup"));
    assert!(!duplicate.body.contains("dup"));
    let off_diff = duplicate.aggregate["off_diff_findings"].as_array().unwrap();
    assert_eq!(off_diff.len(), 1);

    aggregate["blocking_findings"] = json!([]);
    let note = answer(aggregate, json!({}));
    assert_eq!(note.dropped, []);
    assert!(note.body.contains(
        "### Notes on code this PR added (reported as off-diff, not filed, not blocking)\n- **null** `src/a.txt:1` (Security) — dup: x"
    ));
}

// --- issues ------------------------------------------------------------------------------

/// An approved review with two off-diff findings and three warnings.
fn with_issues() -> Value {
    let mut aggregate = approved();
    aggregate["off_diff_findings"] = json!([
        {
            "file": "old.txt", "line": 3, "severity": "critical", "reviewer": "Security",
            "title": "t", "message": "m", "labels": ["bug", "made up"],
        },
        {"file": "old.txt", "line": 4, "severity": "suggestion", "title": "s", "message": "m"},
    ]);
    let mut without_file = finding(0, "nowhere");
    without_file["file"] = json!("");
    aggregate["nonblocking_warnings"] = json!([
        finding(
            1,
            "It is duplicated. It has no test. Suggested fix: reuse it."
        ),
        finding(1, "The same place."),
        without_file,
    ]);
    aggregate
}

#[test]
fn off_diff_findings_and_warnings_become_issues() {
    let answer = answer(with_issues(), json!({"file_issues": true}));
    assert_eq!(
        json!(answer.issues),
        json!([
            {
                "key": "old.txt:3", "title": "t (old.txt:3)",
                "body": "**Severity:** critical\n**Location:** old.txt:3\n**Found by:** Security\n\nm",
                "labels": ["conductor-off-diff", "bug", "made up"],
            },
            {
                "key": "src/a.txt:1", "title": "It is duplicated. (src/a.txt:1)",
                "body": "**Severity:** warning\n**Location:** src/a.txt:1\n**Found by:** Correctness\n\nIt is duplicated. It has no test. Suggested fix: reuse it.",
                "labels": ["conductor-review-warning"],
            },
        ])
    );
    assert!(answer
        .body
        .contains("Not filed as issues (no file location): 1"));
    assert!(!answer.body.contains("Off-diff findings"));
}

#[test]
fn filed_issues_are_linked() {
    let filed = json!([
        {"key": "old.txt:3", "number": 12, "url": "https://example/12"},
        {"key": "src/a.txt:1", "number": 13, "url": "https://example/13"},
        {"key": "gone.txt:1", "number": 14, "url": "https://example/14"},
    ]);
    let answer = answer(with_issues(), json!({"file_issues": true, "filed": filed}));
    for section in [
        "Filed as follow-up issues:\n- [#13 — It is duplicated.](https://example/13) — `src/a.txt:1` (warning)\n",
        "### Off-diff findings (filed as issues, not blocking this PR)\n- [#12 — t](https://example/12) — `old.txt:3` (critical)\n",
    ] {
        assert!(answer.body.contains(section), "{}", answer.body);
    }
    assert!(!answer.body.contains("example/14"));
    assert_eq!(answer.issues.len(), 2, "the caller knows which it filed");
}

#[test]
fn no_issues_when_they_are_switched_off() {
    let answer = answer(with_issues(), json!({}));
    assert_eq!(answer.issues, []);
    assert!(answer.body.contains(
        "### Off-diff findings (not filed as issues, not blocking this PR)\n- **critical** `old.txt:3` (Security) — t: m\n"
    ));
    assert!(!answer.body.contains("Not filed as issues"));
}

#[test]
fn a_warnings_title_is_its_first_sentence() {
    let long = "x".repeat(81);
    let cut = format!("{}…", "x".repeat(79));
    for (message, title) in [
        ("a. b", "a."),
        ("v1.2 ok", "v1.2 ok"),
        ("end.", "end."),
        ("x.\ny", "x."),
        (".. z", ".."),
        ("a\nb. c", "a\nb. c"),
        ("a Suggested fix: x", "a"),
        ("a Suggested fix: x\n", "a"),
        ("a Suggested fix: x\ny", "a Suggested fix: x\ny"),
        ("a Suggested fix: b Suggested fix: c", "a"),
        (" Suggested fix: q", "Review warning"),
        ("", "Review warning"),
        (long.as_str(), cut.as_str()),
    ] {
        assert_eq!(warning_title(message), title, "{message:?}");
    }
}

// --- limits and unreadable input ---------------------------------------------------------

#[test]
fn data_that_does_not_fit_is_left_out() {
    let answer = answer(blocked(json!([finding(1, &"é".repeat(40_000))])), json!({}));
    assert!(!answer.has_data);
    assert!(!answer.body.contains("conductor-review-data"));
    assert!(answer.body.ends_with(&commit_marker(SHA)));
    assert!(noted(&answer, "would exceed GitHub's size cap"));
}

#[test]
fn a_repos_own_sections_are_cut_at_their_limit() {
    let sections = |text: &str| answer(approved(), json!({"repo_sections": text}));
    let long = sections(&"é".repeat(20_001));
    assert_eq!(long.body.matches('é').count(), 20_000);
    assert!(noted(&long, "printed 20001 characters"));
    let blank = sections("\n\n");
    assert_eq!(blank.body, answer(approved(), json!({})).body);
}

#[test]
fn input_that_can_not_be_read_is_an_error() {
    let error = |input: &Value| ReviewBodyInput::parse(&input.to_string()).unwrap_err();
    let good = input(approved());
    for (field, optional) in [
        ("aggregate", false),
        ("delivery", false),
        ("own_pr", false),
        ("base", false),
        ("reviewed_commit", false),
        ("pr_head", false),
        ("scope", false),
        ("previous_round", false),
        ("detected", false),
        ("sections", false),
        ("pipeline_notice", false),
        ("repo_sections", false),
        ("file_issues", false),
        ("filed", true),
    ] {
        let mut input = good.clone();
        input.as_object_mut().unwrap().remove(field);
        let parsed = ReviewBodyInput::parse(&input.to_string());
        assert_eq!(parsed.is_ok(), optional, "{field}");
        if let Err(e) = parsed {
            assert!(e.contains(&format!("missing field `{field}`")), "{e}");
        }
    }
    for field in ["reviewed_commit", "pr_head"] {
        for commit in ["", "0123456", "--output=x", &SHA.to_uppercase()] {
            let mut input = good.clone();
            input[field] = json!(commit);
            assert!(error(&input).contains(&format!("`{field}` is not a 40-character")));
        }
    }
    assert!(ReviewBodyInput::parse("not json").is_err());

    let odd = input(json!({"overall_approved": true, "blocking_findings": "none"}));
    let odd = ReviewBodyInput::parse(&odd.to_string()).unwrap();
    assert_eq!(
        build(&odd, &one_file()).unwrap_err(),
        "the aggregate's `blocking_findings` is not a list"
    );
}

// --- the scope line ----------------------------------------------------------------------

#[test]
fn the_scope_line_leaves_out_what_git_does_not_say() {
    let line = |scope: Value, history: &Told, changed: Option<usize>| {
        let scope: ReviewScope = serde_json::from_value(scope).unwrap();
        sections::scope_line(&scope, changed, history, &mut Vec::new())
    };
    let counts = |commits, files| Told {
        commits_since: commits,
        files_since: files,
        ..Told::default()
    };
    let since = json!({"kind": "incremental", "since": SHA, "paths": null});
    let limited = json!({"kind": "incremental", "since": SHA, "paths": ["a"]});
    for (scope, commits, files, changed, expected) in [
        (
            json!({"kind": "full"}),
            None,
            None,
            Some(1),
            "the full PR (1 file)",
        ),
        (json!({"kind": "full"}), None, None, None, "the full PR"),
        (
            since.clone(),
            Some(1),
            Some(3),
            None,
            "1 commit since the last review (`0123456`, 3 files)",
        ),
        (
            since.clone(),
            None,
            Some(1),
            None,
            "the commits since the last review (`0123456`, 1 file)",
        ),
        (
            since,
            None,
            None,
            None,
            "the commits since the last review (`0123456`)",
        ),
        (
            json!({"kind": "incremental", "since": "", "paths": null}),
            Some(1),
            Some(1),
            None,
            "the commits since the last review",
        ),
        (
            limited.clone(),
            Some(9),
            Some(2),
            None,
            "the base merge and its resolution since `0123456` (2 PR files)",
        ),
        (
            limited,
            None,
            None,
            None,
            "the base merge and its resolution since `0123456`",
        ),
    ] {
        let got = line(scope, &counts(commits, files), changed);
        assert_eq!(got, format!("**Scope:** {expected}"));
    }
}

#[test]
fn an_empty_list_of_paths_is_no_limit() {
    for paths in [json!([]), json!([""]), Value::Null] {
        let scope = json!({"kind": "incremental", "since": SHA, "paths": paths});
        let answer = answer(approved(), json!({"scope": scope}));
        assert!(answer.body.contains("the commits since the last review"));
    }
}

// --- git ---------------------------------------------------------------------------------

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        crate::test_helpers::git_fixture(self.0.path(), args);
    }

    fn commit(&self, file: &str, text: &str) -> String {
        std::fs::write(self.0.path().join(file), text).unwrap();
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", "c"]);
        crate::test_helpers::git_rev(self.0.path(), "HEAD")
    }
}

#[test]
fn git_says_what_the_pr_changes_and_what_happened_to_a_line() {
    let repo = Repo::new();
    let base = repo.commit("a b.txt", "one\ntwo\nthree\n");
    repo.commit("old.txt", "old\n");
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo.commit("a b.txt", "one\ntwo\nthree\nfour\nfive\n");
    std::fs::remove_file(repo.0.path().join("old.txt")).unwrap();
    let reviewed = repo.commit("b.txt", "b1\n");
    let history = GitPrHistory {
        repo: repo.0.path(),
    };
    assert_eq!(
        history.changed_files("main").unwrap(),
        ["a b.txt", "b.txt", "old.txt"]
    );
    assert_eq!(
        history.changed_lines("main").unwrap(),
        ChangedLines::from([
            ("a b.txt".to_string(), vec![(4, 5)]),
            ("b.txt".to_string(), vec![(1, 1)]),
        ])
    );
    assert!(history.changed_files("nope").is_err());
    assert!(history.changed_lines("nope").is_err());

    let edit = repo.commit("a b.txt", "zero\none\nTWO\nthree\nfour\nfive\n");
    let edited = history.line_change(&reviewed, "a b.txt", "2").unwrap();
    assert!(edit.starts_with(&edited.expect("line 2 changed, and moved")));
    assert_eq!(history.line_change(&reviewed, "a b.txt", "3"), Ok(None));
    for line in ["99", "x", ""] {
        assert!(history.line_change(&reviewed, "a b.txt", line).is_err());
    }
    let touched = history.file_change(&reviewed, "a b.txt").unwrap();
    assert!(edit.starts_with(&touched.unwrap()));
    assert_eq!(history.file_change(&reviewed, "b.txt"), Ok(None));

    assert_eq!(history.commits_since(&reviewed), Ok(1));
    assert_eq!(history.files_since(&base, None), Ok(2));
    let only = ["b.txt".to_string()];
    assert_eq!(history.files_since(&base, Some(&only)), Ok(1));
    assert!(history.commits_since(OLDER).is_err());
    assert!(history.knows(&reviewed) && history.knows(&reviewed[..8]));
    assert!(!history.knows(OLDER) && !history.knows("HEAD"));
}
