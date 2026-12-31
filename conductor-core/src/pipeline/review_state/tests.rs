//! The aggregate's decisions (#3707). The golden cases are every aggregate-reviews.sh fixture
//! case of `.conductor/tests/test-aggregate-reviews.sh` as of #3706, with the exact output the
//! jq version printed: each must come out byte for byte the same. The cases after them, from
//! #4689 on, were written for the Rust version.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::*;

const GOLDEN: &str = include_str!("testdata/aggregate_golden.jsonl");

#[test]
fn every_recorded_jq_output_is_reproduced_byte_for_byte() {
    let mut failures = Vec::new();
    let mut count = 0;
    for (n, line) in GOLDEN.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let case: Value = serde_json::from_str(line).expect("golden line is JSON");
        let name = case["case"].as_str().unwrap_or("?");
        let prior = case["prior_contexts"].as_str().unwrap_or("");
        let wb = case["warnings_block"].as_bool().expect("warnings_block");
        let want = case["output"].as_str().expect("output");
        let want_exit = case["exit"].as_i64().expect("exit") as i32;
        // The files at HEAD, path to content; none in the cases without the key.
        let head = case["head"]
            .as_object()
            .into_iter()
            .flatten()
            .fold(HeadMap::default(), |h, (path, content)| {
                h.with(path, content.as_str().expect("head content"))
            });
        let (got, exit) = match review_state_json(prior, wb, &head) {
            Ok(json) => (json, 0),
            Err(failure) => (failure.json, 1),
        };
        if got != want || exit != want_exit {
            failures.push(format!(
                "line {} ({name}):\n  want exit {want_exit}: {want}\n  got  exit {exit}: {got}",
                n + 1
            ));
        }
    }
    assert!(count >= 100, "expected the recorded cases, found {count}");
    assert!(
        failures.is_empty(),
        "{} of {count} golden cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// --- builders ----------------------------------------------------------------------------

/// A reviewer's entry, with its output as a JSON string in structured_output.
fn rev(step: &str, approved: bool, findings: Value) -> Value {
    rev_off(step, approved, findings, json!([]))
}

fn rev_off(step: &str, approved: bool, findings: Value, off: Value) -> Value {
    json!({
        "step": step, "iteration": 0, "context": "",
        "markers": if approved { json!([]) } else { json!(["has_review_issues"]) },
        "structured_output": json!({
            "approved": approved, "findings": findings, "off_diff_findings": off, "summary": "s"
        }).to_string(),
    })
}

fn finding(file: &str, line: i64, severity: &str) -> Value {
    json!({"file": file, "line": line, "severity": severity, "message": "m"})
}

fn entry(step: &str, output: Value) -> Value {
    json!({"step": step, "iteration": 0, "context": "", "markers": [],
           "structured_output": output.to_string()})
}

/// Files at HEAD from a map: a missing path isn't in HEAD.
#[derive(Default)]
struct HeadMap {
    files: BTreeMap<String, Result<Option<String>, String>>,
    short: Option<String>,
}

impl HeadMap {
    fn with(mut self, path: &str, content: &str) -> Self {
        self.files
            .insert(path.to_string(), Ok(Some(content.to_string())));
        self
    }

    /// HEAD's short sha (#4289).
    fn at(mut self, short: &str) -> Self {
        self.short = Some(short.to_string());
        self
    }

    fn failing(mut self, path: &str) -> Self {
        self.files
            .insert(path.to_string(), Err("git failed".to_string()));
        self
    }
}

impl HeadFiles for HeadMap {
    fn read(&self, path: &str) -> Result<Option<String>, String> {
        self.files.get(path).cloned().unwrap_or(Ok(None))
    }

    fn short_head(&self) -> Option<String> {
        self.short.clone()
    }
}

fn agg(entries: Vec<Value>) -> Aggregate {
    aggregate(&entries, true, &HeadMap::default()).expect("aggregates")
}

fn reply(author: &str, assoc: &str, kind: &str, path: &str, body: &str) -> Value {
    json!({"author": author, "author_association": assoc, "author_type": kind,
           "path": path, "body": body, "kind": "comment"})
}

fn answered(reviewer: &str, file: &str, line: i64, by: &str) -> Value {
    entry(
        "review-reply-check",
        json!({"answered": [{"reviewer": reviewer, "file": file, "line": line,
                             "answered_by": by, "reply": "r"}], "summary": "s"}),
    )
}

fn replies(list: Value) -> Value {
    entry("fetch-pr-replies", json!({"replies": list}))
}

// --- verdict and counts -------------------------------------------------------------------

#[test]
fn all_clear_approves() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        rev("review-security", true, json!([])),
    ]);
    assert!(a.overall_approved);
    assert_eq!(a.markers, vec!["approved"]);
    assert_eq!(a.reviewed_by, "Architecture, Security");
    assert_eq!(a.summary, "All reviewers approved.");
    assert_eq!(a.context, a.summary);
    assert!(a.blocking_findings.is_empty());
}

#[test]
fn a_warning_blocks_with_every_marker() {
    let a = agg(vec![
        rev(
            "review-architecture",
            false,
            json!([finding("src/a.rs", 10, "warning")]),
        ),
        rev("review-security", true, json!([])),
    ]);
    assert!(!a.overall_approved);
    assert_eq!(
        a.markers,
        vec!["has_review_issues", "has_blocking_findings", "has_warnings"]
    );
    assert_eq!(a.blocking_findings.len(), 1);
    assert_eq!(a.summary, "1 blocking finding(s) from Architecture.");
}

#[test]
fn a_critical_blocks_without_has_warnings() {
    let a = agg(vec![rev(
        "review-architecture",
        false,
        json!([finding("src/a.rs", 10, "critical")]),
    )]);
    assert_eq!(
        a.markers,
        vec!["has_review_issues", "has_blocking_findings"]
    );
}

#[test]
fn a_suggestion_severity_finding_does_not_block() {
    let a = agg(vec![rev(
        "review-architecture",
        true,
        json!([finding("src/a.rs", 10, "suggestion")]),
    )]);
    assert!(a.overall_approved);
}

#[test]
fn unparseable_output_blocks() {
    let a = agg(vec![
        json!({"step": "review-architecture", "context": "not json",
                            "markers": [], "structured_output": null}),
    ]);
    assert!(!a.overall_approved);
    assert!(a.blocking_findings[0]
        .message
        .contains("no parseable output"));
}

#[test]
fn output_without_a_boolean_approved_blocks() {
    let a = agg(vec![
        json!({"step": "review-architecture", "context": "", "markers": [],
        "structured_output": "{\"approved\":\"yes\",\"findings\":[]}"}),
    ]);
    assert!(a.blocking_findings[0]
        .message
        .contains("no parseable output"));
}

#[test]
fn an_object_structured_output_is_not_read_but_the_context_string_is() {
    let a = agg(vec![json!({"step": "review-architecture", "markers": [],
        "structured_output": {"approved": true, "findings": []},
        "context": "{\"approved\":true,\"findings\":[]}"})]);
    assert!(a.overall_approved);
    let a = agg(vec![
        json!({"step": "review-architecture", "markers": [], "context": "",
        "structured_output": {"approved": true, "findings": []}}),
    ]);
    assert!(!a.overall_approved);
}

#[test]
fn not_approving_with_no_finding_blocks() {
    let a = agg(vec![rev("review-architecture", false, json!([]))]);
    assert_eq!(
        a.blocking_findings[0].message,
        "The Architecture reviewer did not approve but listed no finding: s"
    );
}

#[test]
fn a_suggestion_is_appended_to_the_message() {
    let mut f = finding("src/a.rs", 3, "warning");
    f["suggestion"] = json!("use foo_bar");
    let a = agg(vec![rev("review-architecture", false, json!([f]))]);
    assert_eq!(
        a.blocking_findings[0].message,
        "m Suggested fix: use foo_bar"
    );
}

#[test]
fn a_string_line_is_read_as_a_number() {
    let a = agg(vec![rev(
        "review-architecture",
        false,
        json!([{"file": "a.rs", "line": "12", "severity": "warning", "message": "m"}]),
    )]);
    assert_eq!(a.blocking_findings[0].line, serde_json::Number::from(12));
    assert!(serde_json::to_string(&a).unwrap().contains("\"line\":12,"));
}

#[test]
fn strip_carry_undoes_every_carry_prefix() {
    for how in [
        CARRY_OPEN.to_string(),
        CARRY_UNCONFIRMED.to_string(),
        format!("{CARRY_UNCONFIRMED} (cut off)"),
        CARRY_RULED.to_string(),
        format!(
            "{CARRY_RULED}: {}",
            partly_reason("a.rs still has it. So does b.rs.")
        ),
    ] {
        let prefixed = format!("{}old message", carry_prefix("abcdef01", &how));
        assert_eq!(strip_carry(&prefixed), "old message", "how: {how}");
    }
    assert_eq!(strip_carry("old message"), "old message");
}

#[test]
fn severity_ranks_and_person_rule() {
    assert!(Severity::Critical.rank() > Severity::Warning.rank());
    assert_eq!(Severity::parse("critical"), Some(Severity::Critical));
    assert_eq!(Severity::parse("suggestion"), None);
    // A JSON severity value: only the string "critical" is critical.
    assert_eq!(
        Severity::of_value(Some(&json!("critical"))),
        Severity::Critical
    );
    assert_eq!(
        Severity::of_value(Some(&json!("warning"))),
        Severity::Warning
    );
    assert_eq!(
        Severity::of_value(Some(&json!("CRITICAL"))),
        Severity::Warning
    );
    assert_eq!(Severity::of_value(Some(&json!(true))), Severity::Warning);
    assert_eq!(Severity::of_value(None), Severity::Warning);
    assert!(needs_person(SECURITY_REVIEWER, Severity::Warning));
    assert!(needs_person("Architecture", Severity::Critical));
    assert!(!needs_person("Architecture", Severity::Warning));
}

#[test]
fn no_reviewer_is_an_error() {
    let e = aggregate(
        &[entry("detect-file-types", json!({}))],
        true,
        &HeadMap::default(),
    )
    .unwrap_err();
    assert_eq!(e, NO_REVIEWER);
    let failure = review_state_json("[]", true, &HeadMap::default()).unwrap_err();
    assert!(failure.json.contains("\"overall_approved\":false"));
    let failure = review_state_json("not json", true, &HeadMap::default()).unwrap_err();
    assert_eq!(failure.message, NOT_AN_ARRAY);
    assert!(review_state_json("", true, &HeadMap::default()).is_err());
}

#[test]
fn a_non_object_entry_is_an_error() {
    let head = HeadMap::default();
    assert!(aggregate(
        &[json!(1), rev("review-security", true, json!([]))],
        true,
        &head
    )
    .is_err());
    // null entries are skipped.
    assert!(aggregate(
        &[json!(null), rev("review-security", true, json!([]))],
        true,
        &head
    )
    .is_ok());
}

// --- answered -----------------------------------------------------------------------------

fn blocked_then_answered(
    by: &str,
    reply_list: Value,
    reviewer: &str,
    step: &str,
    sev: &str,
) -> Aggregate {
    agg(vec![
        rev(step, false, json!([finding("src/db.rs", 10, sev)])),
        replies(reply_list),
        answered(reviewer, "src/db.rs", 10, by),
    ])
}

#[test]
fn a_trusted_inline_reply_answers_a_finding() {
    let a = blocked_then_answered(
        "owner",
        json!([reply("owner", "OWNER", "User", "src/db.rs", "fixed")]),
        "review-architecture",
        "review-architecture",
        "warning",
    );
    assert!(a.overall_approved);
    assert_eq!(a.answered_findings.len(), 1);
    let f = &a.answered_findings[0];
    assert_eq!(f.answered_by.as_deref(), Some("owner"));
    assert_eq!(f.answered_by_person, Some(true));
    assert_eq!(
        a.summary,
        "All reviewers approved. 1 finding(s) were already answered on the PR."
    );
}

#[test]
fn an_untrusted_reply_does_not_answer() {
    let a = blocked_then_answered(
        "drive-by",
        json!([reply("drive-by", "CONTRIBUTOR", "User", "src/db.rs", "x")]),
        "review-architecture",
        "review-architecture",
        "warning",
    );
    assert!(!a.overall_approved);
    assert!(a.answered_findings.is_empty());
}

#[test]
fn a_bot_answers_a_warning_but_not_a_security_or_critical_finding() {
    let bot = json!([reply(
        "triage[bot]",
        "NONE",
        "Bot",
        "",
        "pushback on src/db.rs:10"
    )]);
    let a = blocked_then_answered(
        "triage[bot]",
        bot.clone(),
        "review-architecture",
        "review-architecture",
        "warning",
    );
    assert!(a.overall_approved);
    assert_eq!(a.answered_findings[0].answered_by_person, Some(false));
    let a = blocked_then_answered(
        "triage[bot]",
        bot.clone(),
        "review-security",
        "review-security",
        "warning",
    );
    assert!(!a.overall_approved);
    let a = blocked_then_answered(
        "triage[bot]",
        bot,
        "review-architecture",
        "review-architecture",
        "critical",
    );
    assert!(!a.overall_approved);
}

#[test]
fn a_reply_naming_the_basename_as_a_token_answers() {
    let a = blocked_then_answered(
        "owner",
        json!([reply("owner", "OWNER", "User", "", "see db.rs:10")]),
        "Architecture",
        "review-architecture",
        "warning",
    );
    assert!(a.overall_approved);
    let a = blocked_then_answered(
        "owner",
        json!([reply("owner", "OWNER", "User", "", "see mydb.rs:10")]),
        "Architecture",
        "review-architecture",
        "warning",
    );
    assert!(!a.overall_approved);
}

#[test]
fn names_basename_checks_both_boundaries() {
    assert!(names_basename("in queries.rs:181", "src/queries.rs"));
    assert!(names_basename("queries.rs", "src/queries.rs"));
    assert!(!names_basename("src2/xqueries.rs", "src/queries.rs"));
    assert!(!names_basename("queries.rsx", "src/queries.rs"));
    assert!(!names_basename("a/queries.rs", "src/queries.rs"));
    assert!(names_basename("é queries.rs é", "src/queries.rs"));
}

// --- decided ------------------------------------------------------------------------------

fn decisions(n: i64) -> Value {
    entry("fetch-plan-decisions", json!({"decision_count": n}))
}

fn tagged(sev: &str, decision: Value) -> Value {
    json!({"file": "a.rs", "line": 4, "severity": sev, "message": "m", "decision": decision})
}

#[test]
fn an_in_range_decision_tag_is_decided_not_blocking() {
    let a = agg(vec![
        decisions(2),
        rev(
            "review-architecture",
            false,
            json!([tagged("warning", json!(2))]),
        ),
    ]);
    assert!(a.overall_approved);
    assert_eq!(a.decided_findings.len(), 1);
    assert_eq!(
        a.decided_findings[0].decision,
        Some(serde_json::Number::from(2))
    );
    assert!(to_jq_json(&a.decided_findings[0])
        .contains("\"severity\":\"warning\",\"decision\":2,\"message\""));
}

#[test]
fn security_critical_and_out_of_range_tags_still_block() {
    let a = agg(vec![
        decisions(2),
        rev(
            "review-security",
            false,
            json!([tagged("warning", json!(1))]),
        ),
    ]);
    assert!(!a.overall_approved);
    let a = agg(vec![
        decisions(2),
        rev(
            "review-architecture",
            false,
            json!([tagged("critical", json!(1))]),
        ),
    ]);
    assert!(!a.overall_approved);
    let a = agg(vec![
        decisions(2),
        rev(
            "review-architecture",
            false,
            json!([tagged("warning", json!(3))]),
        ),
    ]);
    assert!(!a.overall_approved);
    let a = agg(vec![rev(
        "review-architecture",
        false,
        json!([tagged("warning", json!(1))]),
    )]);
    assert!(!a.overall_approved);
    let a = agg(vec![
        decisions(2),
        rev(
            "review-architecture",
            false,
            json!([tagged("warning", json!(1.5))]),
        ),
    ]);
    assert!(!a.overall_approved);
    // A blocking finding never carries its decision tag.
    assert!(a.blocking_findings[0].decision.is_none());
}

// --- off-diff ------------------------------------------------------------------------------

#[test]
fn off_diff_dedupes_by_file_and_line_keeping_the_higher_severity() {
    let w = json!([{"file": "x.rs", "line": 5, "severity": "warning", "title": "t", "body": "b"}]);
    let c = json!([{"file": "x.rs", "line": 5, "severity": "critical", "title": "t", "body": "b"}]);
    let a = agg(vec![
        rev_off("review-architecture", true, json!([]), w),
        rev_off("review-security", true, json!([]), c),
    ]);
    assert!(a.overall_approved);
    assert_eq!(a.off_diff_findings.len(), 1);
    let f = &a.off_diff_findings[0];
    assert_eq!(f.severity, Severity::Critical);
    assert_eq!(f.reviewer, "Security");
    assert_eq!(f.labels, vec!["bug", "security"]);
}

#[test]
fn off_diff_ties_keep_the_later_finding_and_sort_by_file_then_line() {
    let one = json!([{"file": "b.rs", "line": 2, "severity": "warning", "title": "1"},
                     {"file": "a.rs", "line": 9, "severity": "warning", "title": "2"}]);
    let two = json!([{"file": "b.rs", "line": 2, "severity": "warning", "title": "3"}]);
    let a = agg(vec![
        rev_off("review-architecture", true, json!([]), one),
        rev_off("review-performance", true, json!([]), two),
    ]);
    let titles: Vec<&str> = a
        .off_diff_findings
        .iter()
        .map(|f| f.title.as_str())
        .collect();
    assert_eq!(titles, vec!["2", "3"]);
}

// --- warnings_block -------------------------------------------------------------------------

#[test]
fn warnings_block_false_lists_warnings_apart_and_approves() {
    let entries = vec![
        rev(
            "review-architecture",
            false,
            json!([finding("a.rs", 1, "warning")]),
        ),
        rev(
            "review-performance",
            false,
            json!([finding("b.rs", 1, "critical")]),
        ),
        rev("review-error-handling", false, json!([])),
    ];
    let a = aggregate(&entries, false, &HeadMap::default()).unwrap();
    assert!(!a.overall_approved);
    let blocking: Vec<&str> = a
        .blocking_findings
        .iter()
        .map(|f| f.reviewer.as_str())
        .collect();
    assert_eq!(blocking, vec!["Error Handling", "Performance"]);
    assert_eq!(a.nonblocking_warnings.len(), 1);
    assert_eq!(
        a.nonblocking_warnings[0].labels,
        Some(vec!["refactor".to_string()])
    );
    let a = aggregate(&entries[..1], false, &HeadMap::default()).unwrap();
    assert!(a.overall_approved);
    assert!(a
        .summary
        .starts_with("No blocking findings; 1 warning(s) listed as not blocking"));
}

// --- merge ----------------------------------------------------------------------------------

#[test]
fn findings_sharing_a_symbol_nearby_merge_with_security_leading() {
    let mut f1 = finding("src/a.rs", 10, "warning");
    f1["suggestion"] = json!("rename load_config");
    let mut f2 = finding("src/a.rs", 14, "warning");
    f2["suggestion"] = json!("check load_config first");
    let a = agg(vec![
        rev("review-architecture", false, json!([f1])),
        rev("review-security", false, json!([f2])),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    let f = &a.blocking_findings[0];
    assert_eq!(f.reviewer, "Security");
    assert_eq!(f.also_raised_by, Some(vec!["Architecture".to_string()]));
    assert!(f
        .message
        .contains(" Also raised by Architecture at src/a.rs:10: m"));
    assert_eq!(
        a.summary,
        "1 blocking finding(s) from Architecture, Security."
    );
}

#[test]
fn far_apart_or_unrelated_findings_stay_separate() {
    let mut f1 = finding("src/a.rs", 10, "warning");
    f1["suggestion"] = json!("load_config");
    let mut f2 = finding("src/a.rs", 40, "warning");
    f2["suggestion"] = json!("load_config");
    let a = agg(vec![
        rev("review-architecture", false, json!([f1])),
        rev("review-security", false, json!([f2])),
    ]);
    assert_eq!(a.blocking_findings.len(), 2);
}

#[test]
fn code_symbols_keep_identifiers_and_path_tails() {
    let s = code_symbols("Call conductor_core::pipeline::verifyPlan and the HashMap, not words");
    let want: BTreeSet<String> = [
        "HashMap",
        "conductor_core::pipeline::verifyPlan",
        "verifyPlan",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(s, want);
}

// --- previous round -------------------------------------------------------------------------

fn prev_round(file_changed: Value, extra: Value) -> Value {
    let mut p = json!({"reviewer": "Architecture", "file": "src/a.rs", "line": 5,
                       "severity": "warning", "message": "old", "file_changed": file_changed});
    if let (Some(p), Some(extra)) = (p.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            p.insert(k.clone(), v.clone());
        }
    }
    entry(
        "fetch-previous-round",
        json!({"previous_available": "true", "previous_head": "abcdef0123456",
               "previous_blocking": [p]}),
    )
}

fn check(status: &str, reason: &str) -> Value {
    entry(
        "review-reply-check",
        json!({"previous": [{"reviewer": "review-architecture", "file": "src/a.rs", "line": 5,
                             "status": status, "reason": reason}]}),
    )
}

#[test]
fn an_unanswered_previous_finding_is_carried_as_blocking() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(false), json!({})),
    ]);
    assert!(!a.overall_approved);
    let f = &a.blocking_findings[0];
    assert_eq!(f.carried_from.as_deref(), Some("abcdef01"));
    assert_eq!(
        f.message,
        "Still open from the previous review (abcdef01): neither fixed nor answered. old"
    );
    assert!(a
        .summary
        .ends_with(" 1 finding(s) from the previous review are still open."));
}

#[test]
fn a_fixed_previous_finding_needs_a_changed_file() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(true), json!({})),
        check("fixed", ""),
    ]);
    assert!(a.overall_approved);
    assert!(a
        .summary
        .contains("1 finding(s) from the previous review were fixed or answered."));
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(null), json!({})),
        check("fixed", ""),
    ]);
    assert!(!a.overall_approved);
}

#[test]
fn a_previous_finding_raised_again_is_covered() {
    let a = agg(vec![
        rev(
            "review-architecture",
            false,
            json!([finding("src/a.rs", 9, "warning")]),
        ),
        prev_round(json!(false), json!({})),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert!(a.blocking_findings[0].carried_from.is_none());
}

#[test]
fn unverified_is_listed_only_when_the_reviewer_looked_again() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(true), json!({"last_change": "1234567"})),
        check("unverified", "diff (cut off)\n here"),
    ]);
    assert!(a.overall_approved);
    let u = &a.unverified_findings[0];
    assert_eq!(u.reason, "diff [cut off] here");
    assert_eq!(u.last_change.as_deref(), Some("1234567"));
    assert_eq!(
        u.message,
        "May be fixed in 1234567; not re-raised by Architecture. old"
    );

    // The raising reviewer didn't run: not confirmed, blocking.
    let a = agg(vec![
        rev("review-security", true, json!([])),
        prev_round(json!(true), json!({})),
        check("unverified", "cut off"),
    ]);
    assert!(!a.overall_approved);
    assert_eq!(
        a.blocking_findings[0].message,
        "Still open from the previous review (abcdef01): not confirmed fixed (cut off). old"
    );
}

/// The cited file is unchanged, other files changed, plus `extra` fields.
fn elsewhere(extra: Value) -> Value {
    let mut fields = json!({"other_files_changed": true});
    if let (Some(fields), Some(extra)) = (fields.as_object_mut(), extra.as_object()) {
        fields.extend(extra.clone());
    }
    prev_round(json!(false), fields)
}

#[test]
fn a_fix_in_another_file_settles_the_finding_when_the_reviewer_let_it_go() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        elsewhere(json!({})),
        check("fixed", "tests/a.rs\n covers (it)"),
    ]);
    assert!(a.overall_approved);
    assert!(a.blocking_findings.is_empty());
    assert!(a.unverified_findings.is_empty());
    assert!(a
        .summary
        .contains("1 finding(s) from the previous review were fixed or answered."));
    let json: Value = serde_json::from_str(&to_jq_json(&a)).expect("JSON");
    assert_eq!(
        json["fixed_elsewhere_findings"],
        json!([{"reviewer": "Architecture", "file": "src/a.rs", "line": 5, "severity": "warning",
                "carried_from": "abcdef01", "reason": "tests/a.rs covers [it]", "message": "old"}])
    );
}

#[test]
fn a_possible_fix_in_another_file_is_listed_as_unverified() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        elsewhere(json!({})),
        check("unverified", "cut off"),
    ]);
    assert!(a.overall_approved);
    assert!(a.fixed_elsewhere_findings.is_empty());
    let u = &a.unverified_findings[0];
    assert_eq!(u.in_other_file, Some(true));
    assert_eq!(
        u.message,
        "May be fixed in another file since abcdef01; not re-raised by Architecture. old"
    );
}

#[test]
fn a_fix_in_another_file_is_rejected_unless_the_reviewer_looked_again() {
    let approved = || rev("review-architecture", true, json!([]));
    let unreadable = json!({"step": "review-architecture", "iteration": 0, "context": "not json",
                            "markers": [], "structured_output": null});
    let off_diff = rev_off(
        "review-architecture",
        true,
        json!([]),
        json!([{"file": "src/a.rs", "line": 12, "severity": "warning", "title": "t", "body": "b"}]),
    );
    let carried = entry(
        "select-reviewers",
        json!({"carried_reviewers": ["Architecture"], "carried_head": "abcdef0123456",
               "carried_review_id": "1"}),
    );
    let security = || rev("review-security", true, json!([]));
    for status in ["fixed", "unverified"] {
        for (name, entries) in [
            ("didn't run", vec![security(), elsewhere(json!({}))]),
            (
                "carried",
                vec![security(), carried.clone(), elsewhere(json!({}))],
            ),
            ("unreadable", vec![unreadable.clone(), elsewhere(json!({}))]),
            (
                "raised off-diff",
                vec![off_diff.clone(), elsewhere(json!({}))],
            ),
            (
                "critical",
                vec![approved(), elsewhere(json!({"severity": "critical"}))],
            ),
        ] {
            let mut entries = entries;
            entries.push(check(status, "why"));
            let a = agg(entries);
            assert!(!a.overall_approved, "{name}, {status}");
            assert!(a.fixed_elsewhere_findings.is_empty(), "{name}, {status}");
            assert!(a.unverified_findings.is_empty(), "{name}, {status}");
            assert!(
                a.blocking_findings.iter().any(|f| f.message
                    == "Still open from the previous review (abcdef01): not confirmed fixed (why). old"),
                "{name}, {status}: {:?}",
                a.blocking_findings
            );
        }
    }
}

#[test]
fn a_security_finding_fixed_in_another_file_still_blocks() {
    let a = agg(vec![
        rev("review-security", true, json!([])),
        elsewhere(json!({"reviewer": "Security"})),
        entry(
            "review-reply-check",
            json!({"previous": [{"reviewer": "review-security", "file": "src/a.rs", "line": 5,
                                 "status": "fixed", "reason": ""}]}),
        ),
    ]);
    assert!(!a.overall_approved);
    assert!(a.fixed_elsewhere_findings.is_empty());
}

#[test]
fn a_finding_raised_again_blocks_once_despite_a_fix_in_another_file() {
    let a = agg(vec![
        rev(
            "review-architecture",
            false,
            json!([finding("src/a.rs", 9, "warning")]),
        ),
        elsewhere(json!({})),
        check("fixed", ""),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert!(a.blocking_findings[0].carried_from.is_none());
    assert!(a.fixed_elsewhere_findings.is_empty());
}

#[test]
fn a_fix_in_another_file_needs_git_to_show_other_files_changed() {
    for (file_changed, extra) in [
        (json!(false), json!({"other_files_changed": false})),
        (json!(false), json!({})),
        (json!(false), json!({"other_files_changed": "true"})),
        (json!(null), json!({"other_files_changed": true})),
    ] {
        for status in ["fixed", "unverified"] {
            let a = agg(vec![
                rev("review-architecture", true, json!([])),
                prev_round(file_changed.clone(), extra.clone()),
                check(status, ""),
            ]);
            assert!(!a.overall_approved, "{file_changed} {extra} {status}");
            assert_eq!(a.blocking_findings.len(), 1);
        }
    }
}

#[test]
fn a_trusted_reply_still_answers_a_rejected_fix_in_another_file() {
    let a = agg(vec![
        rev("review-security", true, json!([])),
        elsewhere(json!({})),
        replies(json!([reply(
            "owner",
            "OWNER",
            "User",
            "src/a.rs",
            "by design"
        )])),
        entry(
            "review-reply-check",
            json!({"answered": [{"reviewer": "review-architecture", "file": "src/a.rs", "line": 5,
                                 "answered_by": "owner", "reply": "by design"}],
                   "previous": [{"reviewer": "review-architecture", "file": "src/a.rs", "line": 5,
                                 "status": "fixed", "reason": ""}]}),
        ),
    ]);
    assert!(a.overall_approved);
    assert_eq!(a.answered_findings.len(), 1);
}

// --- open with incomplete evidence (#3866) -------------------------------------------------

const A_RS: &str = "fn a() {\n    let x = old_call(1);\n}\n";

/// review-reply-check says open, with optional `quote` and `quote_file`.
fn open_check(quote: Option<&str>, quote_file: Option<&str>) -> Value {
    let mut p = json!({"reviewer": "review-architecture", "file": "src/a.rs", "line": 5,
                       "status": "open", "reason": "no test shown"});
    if let Some(q) = quote {
        p["quote"] = json!(q);
    }
    if let Some(qf) = quote_file {
        p["quote_file"] = json!(qf);
    }
    entry("review-reply-check", json!({"previous": [p]}))
}

/// The cited file changed, and its evidence was cut (plus `extra` fields).
fn cut(extra: Value) -> Value {
    let mut fields = json!({"evidence_complete": false, "related_diff_truncated": true});
    if let (Some(fields), Some(extra)) = (fields.as_object_mut(), extra.as_object()) {
        fields.extend(extra.clone());
    }
    prev_round(json!(true), fields)
}

fn agg_head(entries: Vec<Value>, head: &HeadMap) -> Aggregate {
    aggregate(&entries, true, head).expect("aggregates")
}

fn head_a() -> HeadMap {
    HeadMap::default().with("src/a.rs", A_RS)
}

#[test]
fn an_unquoted_open_finding_with_cut_evidence_is_unverified() {
    let a = agg_head(
        vec![
            rev("review-architecture", true, json!([])),
            cut(json!({"last_change": "1234567"})),
            open_check(None, None),
        ],
        &head_a(),
    );
    assert!(a.overall_approved, "{:?}", a.blocking_findings);
    assert!(a.blocking_findings.is_empty());
    let u = &a.unverified_findings[0];
    assert_eq!(
        u.reason,
        "Reply check said open, but its evidence was cut off and it quoted no line found at HEAD: no test shown"
    );
    assert_eq!(
        u.message,
        "May be fixed in 1234567; not re-raised by Architecture. old"
    );
    assert!(a.summary.contains(
        "1 finding(s) from the previous review may be fixed (not re-raised, not confirmed)."
    ));

    // Fixed in another file: the same, listed as in another file.
    let a = agg_head(
        vec![
            rev("review-architecture", true, json!([])),
            elsewhere(json!({"evidence_complete": false})),
            open_check(Some("   "), None),
        ],
        &head_a(),
    );
    assert!(a.overall_approved);
    assert_eq!(a.unverified_findings[0].in_other_file, Some(true));
}

#[test]
fn a_quote_found_at_head_keeps_an_open_finding_blocking() {
    for (quote, quote_file, head) in [
        // In the cited file.
        ("let x = old_call(1);", None, head_a()),
        // Whitespace differs.
        ("let  x =\told_call(1);", None, head_a()),
        // With the excerpt's line-number prefix left in.
        ("2:     let x = old_call(1);", None, head_a()),
        // With a diff marker left in.
        ("+    let x = old_call(1);", None, head_a()),
        // Several lines, each part of a line of the file.
        ("fn a() {\n    let x = old_call(1);", None, head_a()),
        // Only in the file the agent names.
        (
            "assert!(missing);",
            Some("tests/a.rs"),
            head_a().with("tests/a.rs", "#[test]\nfn t() { assert!(missing); }\n"),
        ),
    ] {
        let a = agg_head(
            vec![
                rev("review-architecture", true, json!([])),
                cut(json!({})),
                open_check(Some(quote), quote_file),
            ],
            &head,
        );
        assert!(!a.overall_approved, "{quote:?}");
        assert!(a.unverified_findings.is_empty(), "{quote:?}");
        assert_eq!(
            a.blocking_findings[0].message,
            "Still open from the previous review (abcdef01): partly fixed in HEAD: no test shown. old"
        );
    }
}

#[test]
fn a_quote_missing_at_head_counts_as_no_quote() {
    for (quote, quote_file, head) in [
        // Not in the file.
        ("let x = new_call(1);", None, head_a()),
        // Only one of its lines is in the file.
        ("let x = old_call(1);\nlet y = gone();", None, head_a()),
        // The cited file isn't in HEAD.
        ("let x = old_call(1);", None, HeadMap::default()),
        // Neither is the named file.
        ("let x = old_call(2);", Some("tests/gone.rs"), head_a()),
        // A path the check won't read.
        ("let x = old_call(2);", Some("../etc/passwd"), head_a()),
    ] {
        let a = agg_head(
            vec![
                rev("review-architecture", true, json!([])),
                cut(json!({})),
                open_check(Some(quote), quote_file),
            ],
            &head,
        );
        assert!(a.overall_approved, "{quote:?}: {:?}", a.blocking_findings);
        assert_eq!(a.unverified_findings.len(), 1, "{quote:?}");
    }
}

#[test]
fn a_read_error_keeps_an_open_finding_blocking() {
    for head in [
        HeadMap::default().failing("src/a.rs"),
        head_a().failing("tests/a.rs"),
    ] {
        let a = agg_head(
            vec![
                rev("review-architecture", true, json!([])),
                cut(json!({})),
                open_check(Some("let x = new_call(1);"), Some("tests/a.rs")),
            ],
            &head,
        );
        assert!(!a.overall_approved);
        assert!(a.unverified_findings.is_empty());
        let msg = &a.blocking_findings[0].message;
        assert!(
            msg.contains("could not check the quote at HEAD: git failed"),
            "{msg}"
        );
    }
}

#[test]
fn an_unquoted_open_finding_still_blocks_unless_every_condition_holds() {
    let approved = || rev("review-architecture", true, json!([]));
    let security = || rev("review-security", true, json!([]));
    let carried = entry(
        "select-reviewers",
        json!({"carried_reviewers": ["Architecture"], "carried_head": "abcdef0123456",
               "carried_review_id": "1"}),
    );
    let unreadable = json!({"step": "review-architecture", "iteration": 0, "context": "not json",
                            "markers": [], "structured_output": null});
    let off_diff = rev_off(
        "review-architecture",
        true,
        json!([]),
        json!([{"file": "src/a.rs", "line": 12, "severity": "warning", "title": "t", "body": "b"}]),
    );
    let cases: Vec<(&str, Vec<Value>)> = vec![
        (
            "evidence complete",
            vec![
                approved(),
                prev_round(json!(true), json!({"evidence_complete": true})),
            ],
        ),
        (
            "evidence absent",
            vec![approved(), prev_round(json!(true), json!({}))],
        ),
        (
            "evidence_complete not a boolean",
            vec![
                approved(),
                prev_round(json!(true), json!({"evidence_complete": "false"})),
            ],
        ),
        (
            "raised again",
            vec![
                rev(
                    "review-architecture",
                    false,
                    json!([finding("src/a.rs", 7, "warning")]),
                ),
                cut(json!({})),
            ],
        ),
        ("didn't run", vec![security(), cut(json!({}))]),
        ("carried", vec![security(), carried, cut(json!({}))]),
        ("unreadable", vec![unreadable, cut(json!({}))]),
        (
            "critical",
            vec![approved(), cut(json!({"severity": "critical"}))],
        ),
        (
            "file_changed null",
            vec![
                approved(),
                prev_round(json!(null), json!({"evidence_complete": false})),
            ],
        ),
        (
            "unchanged file, no other change",
            vec![
                approved(),
                prev_round(
                    json!(false),
                    json!({"evidence_complete": false, "other_files_changed": false}),
                ),
            ],
        ),
        (
            "raised off-diff",
            vec![off_diff, elsewhere(json!({"evidence_complete": false}))],
        ),
    ];
    for (name, mut entries) in cases {
        entries.push(open_check(None, None));
        let a = agg_head(entries, &head_a());
        assert!(!a.overall_approved, "{name}");
        assert!(a.unverified_findings.is_empty(), "{name}");
    }

    // A Security finding.
    let a = agg_head(
        vec![
            security(),
            cut(json!({"reviewer": "Security"})),
            entry(
                "review-reply-check",
                json!({"previous": [{"reviewer": "review-security", "file": "src/a.rs",
                                     "line": 5, "status": "open", "reason": ""}]}),
            ),
        ],
        &head_a(),
    );
    assert!(!a.overall_approved);
    assert!(a.unverified_findings.is_empty());
}

#[test]
fn quote_variants_strip_a_prefix_or_a_marker() {
    assert_eq!(quote_variants("12: let x"), vec!["12: let x", "let x"]);
    assert_eq!(quote_variants("- let x"), vec!["- let x", "let x"]);
    assert_eq!(quote_variants("let x"), vec!["let x"]);
    assert!(readable_path("src/a.rs"));
    for bad in ["", "/etc/passwd", "../x", "a/../../x", "-p", "a\0b"] {
        assert!(!readable_path(bad), "{bad:?}");
    }
}

#[test]
fn a_carried_prefix_is_replaced_not_stacked() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(
            json!(false),
            json!({"carried_from": "11112222",
                   "message": "Still open from the previous review (11112222): neither fixed nor answered. old"}),
        ),
    ]);
    assert_eq!(
        a.blocking_findings[0].message,
        "Still open from the previous review (11112222): neither fixed nor answered. old"
    );
}

// --- partly fixed (#4289) ----------------------------------------------------------------

const PARTLY_REASON: &str = "start and stop moved, but nothing shows no other holder is cut off";

#[test]
fn an_open_finding_on_a_changed_file_with_a_reason_reads_partly_fixed() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(true), json!({"last_change": "1a2b3c4"})),
        check("open", PARTLY_REASON),
    ]);
    assert!(!a.overall_approved);
    let f = &a.blocking_findings[0];
    assert_eq!(f.carried_from.as_deref(), Some("abcdef01"));
    assert_eq!(
        f.message,
        format!("Still open from the previous review (abcdef01): partly fixed in 1a2b3c4: {PARTLY_REASON}. old")
    );
}

#[test]
fn a_partly_fixed_finding_without_a_last_change_names_head() {
    let entries = || {
        vec![
            rev("review-architecture", true, json!([])),
            prev_round(json!(true), json!({})),
            check("open", PARTLY_REASON),
        ]
    };
    let a = agg_head(entries(), &HeadMap::default().at("9f8e7d6"));
    assert!(!a.overall_approved);
    assert_eq!(
        a.blocking_findings[0].message,
        format!("Still open from the previous review (abcdef01): partly fixed in 9f8e7d6: {PARTLY_REASON}. old")
    );
    // git can't tell: the literal HEAD.
    let a = agg_head(entries(), &HeadMap::default());
    assert_eq!(
        a.blocking_findings[0].message,
        format!("Still open from the previous review (abcdef01): partly fixed in HEAD: {PARTLY_REASON}. old")
    );
}

#[test]
fn other_open_findings_keep_neither_fixed_nor_answered() {
    let neither = "Still open from the previous review (abcdef01): neither fixed nor answered. old";
    let cases: Vec<(&str, Vec<Value>)> = vec![
        (
            "empty reason",
            vec![
                prev_round(json!(true), json!({"last_change": "1a2b3c4"})),
                check("open", ""),
            ],
        ),
        (
            "blank reason",
            vec![prev_round(json!(true), json!({})), check("open", "  \n ")],
        ),
        (
            "file unchanged",
            vec![
                prev_round(json!(false), json!({})),
                check("open", PARTLY_REASON),
            ],
        ),
        (
            "file change unknown",
            vec![
                prev_round(json!(null), json!({})),
                check("open", PARTLY_REASON),
            ],
        ),
        (
            "no reply-check entry",
            vec![prev_round(json!(true), json!({}))],
        ),
    ];
    for (name, mut entries) in cases {
        entries.insert(0, rev("review-architecture", true, json!([])));
        let a = agg_head(entries, &HeadMap::default().at("9f8e7d6"));
        assert!(!a.overall_approved, "{name}");
        assert_eq!(a.blocking_findings[0].message, neither, "{name}");
    }
}

#[test]
fn an_unconfirmed_finding_keeps_not_confirmed_fixed() {
    // Unverified, but the raising reviewer didn't run again.
    let a = agg(vec![
        rev("review-security", true, json!([])),
        prev_round(json!(true), json!({"last_change": "1a2b3c4"})),
        check("unverified", "diff cut off"),
    ]);
    assert!(!a.overall_approved);
    assert_eq!(
        a.blocking_findings[0].message,
        "Still open from the previous review (abcdef01): not confirmed fixed (diff cut off). old"
    );
}

#[test]
fn a_partly_fixed_prefix_is_replaced_not_stacked() {
    let reason = "stop() is in the model. No other holder is shown. See src/s.rs.";
    let first = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(true), json!({"last_change": "1a2b3c4"})),
        check("open", reason),
    ]);
    let msg = first.blocking_findings[0].message.clone();
    assert_eq!(
        msg,
        "Still open from the previous review (abcdef01): partly fixed in 1a2b3c4: \
         stop[] is in the model; No other holder is shown; See src/s.rs. old"
    );
    assert_eq!(strip_carry(&msg), "old");
    let second = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(
            json!(true),
            json!({"last_change": "5d6e7f8", "carried_from": "abcdef01", "message": msg}),
        ),
        check("open", reason),
    ]);
    assert_eq!(
        second.blocking_findings[0].message,
        "Still open from the previous review (abcdef01): partly fixed in 5d6e7f8: \
         stop[] is in the model; No other holder is shown; See src/s.rs. old"
    );
    // And back to the old wording, still one prefix.
    let third = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(
            json!(false),
            json!({"carried_from": "abcdef01",
                   "message": second.blocking_findings[0].message.clone()}),
        ),
    ]);
    assert_eq!(
        third.blocking_findings[0].message,
        "Still open from the previous review (abcdef01): neither fixed nor answered. old"
    );
}

#[test]
fn a_quote_read_error_keeps_its_wording_over_partly_fixed() {
    let a = agg_head(
        vec![
            rev("review-architecture", true, json!([])),
            cut(json!({"last_change": "1a2b3c4"})),
            open_check(Some("let x = new_call(1);"), Some("tests/a.rs")),
        ],
        &head_a().failing("tests/a.rs").at("9f8e7d6"),
    );
    assert!(!a.overall_approved);
    let msg = &a.blocking_findings[0].message;
    assert!(
        msg.starts_with(
            "Still open from the previous review (abcdef01): neither fixed nor answered \
             (could not check the quote at HEAD: git failed)"
        ),
        "{msg}"
    );
    assert!(!msg.contains("partly fixed"), "{msg}");
}

#[test]
fn a_checked_for_bot_reply_answers_a_warning_but_not_a_security_or_critical_finding() {
    let run = |reviewer: &str, step: &str, severity: &str| {
        agg(vec![
            rev("review-architecture", true, json!([])),
            rev("review-security", true, json!([])),
            prev_round(
                json!(true),
                json!({"reviewer": reviewer, "severity": severity, "last_change": "1a2b3c4"}),
            ),
            replies(json!([reply(
                "conductor[bot]",
                "NONE",
                "Bot",
                "",
                &format!("[Checked for {step} — src/a.rs:5]: only Session holds it: src/s.rs:12")
            )])),
            entry(
                "review-reply-check",
                json!({"previous": [{"reviewer": step, "file": "src/a.rs", "line": 5,
                                     "status": "answered", "answered_by": "conductor[bot]",
                                     "reply": "[Checked for …]", "reason": "checked"}]}),
            ),
        ])
    };
    let a = run("Architecture", "review-architecture", "warning");
    assert!(a.overall_approved, "{:?}", a.blocking_findings);
    assert_eq!(a.answered_findings.len(), 1);
    assert_eq!(a.answered_findings[0].answered_by_person, Some(false));
    let a = run("Security", "review-security", "warning");
    assert!(!a.overall_approved);
    assert!(a.answered_findings.is_empty());
    let a = run("Architecture", "review-architecture", "critical");
    assert!(!a.overall_approved);
    assert!(a.answered_findings.is_empty());
}

#[test]
fn one_line_reason_caps_at_200_characters() {
    let long = "é".repeat(250);
    let r = one_line_reason(&long);
    assert_eq!(r.chars().count(), 201);
    assert!(r.ends_with('…'));
    assert_eq!(one_line_reason("  a\t(b)  "), "a [b]");
}

// --- carried reviewers ----------------------------------------------------------------------

#[test]
fn carried_reviewers_are_approvals_and_a_fresh_one_wins() {
    let sel = entry(
        "select-reviewers",
        json!({"carried_reviewers": ["Security", "Architecture", "Aggregator"],
               "carried_review_id": "42", "carried_head": "0123456789abcdef"}),
    );
    let a = agg(vec![rev("review-architecture", true, json!([])), sel]);
    assert!(a.overall_approved);
    assert_eq!(a.reviewed_by, "Architecture, Security");
    assert_eq!(a.carried_reviewers, vec!["Security"]);
    assert_eq!(
        a.carried_from,
        Some(CarriedFrom {
            review_id: "42".into(),
            head: "0123456789abcdef".into()
        })
    );
    assert_eq!(
        a.summary,
        "All reviewers approved. 1 reviewer(s) carried from the previous review (01234567)."
    );
    let s = to_jq_json(&a);
    assert!(s.contains("\"summary\":"));
    assert!(s.ends_with(&format!(
        "\"carried_from\":{{\"review_id\":\"42\",\"head\":\"0123456789abcdef\"}},\"context\":{}}}",
        serde_json::to_string(&a.summary).unwrap()
    )));
}

// --- reviewer table -------------------------------------------------------------------------

#[test]
fn reviewer_names_and_steps() {
    assert!(is_reviewer_step("validate-workflows"));
    assert!(is_reviewer_step("review-anything"));
    assert!(!is_reviewer_step("review-reply-check"));
    assert!(!is_reviewer_step("review-aggregator"));
    assert_eq!(derived_name("review-db-migrations"), "DB Migrations");
    assert_eq!(derived_name("review-ux--copy"), "UX Copy");
    assert_eq!(reviewer_step("Workflow Validation"), "validate-workflows");
    assert_eq!(reviewer_step(" Hook  Thing "), "review-hook-thing");
    assert_eq!(reviewer_step("review-reply-check"), "");
    assert_eq!(reviewer_step("Reply Check"), "");
    assert_eq!(reviewer_step(""), "");
}

/// A reviewer a repo declares in `[[review.reviewers]]` (#3899) isn't in the table: its finding
/// still blocks, under the name derived from its step.
#[test]
fn an_unlisted_declared_reviewers_finding_blocks_under_its_derived_name() {
    assert!(REVIEWERS.iter().all(|(s, _, _)| *s != "review-ui-copy"));
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        rev(
            "review-ui-copy",
            false,
            json!([finding("ui/home.ts", 3, "critical")]),
        ),
    ]);
    assert!(!a.overall_approved);
    assert_eq!(a.blocking_findings.len(), 1);
    assert_eq!(a.blocking_findings[0].reviewer, "UI Copy");
    assert!(a.reviewed_by.contains("UI Copy"), "{}", a.reviewed_by);
}

/// The table in lib-reviewers.sh (still used by disputed-reviewers.sh and select-reviewers.sh)
/// must match [`REVIEWERS`].
#[test]
fn reviewer_table_matches_lib_reviewers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../.conductor/scripts/lib-reviewers.sh");
    let script = std::fs::read_to_string(&path).expect("lib-reviewers.sh is readable");
    let row =
        Regex::new(r#""([a-z-]+)":\s*\{name:\s*"([^"]+)",\s*labels:\s*\[([^\]]*)\]\}"#).unwrap();
    let mut shell: Vec<(String, String, Vec<String>)> = row
        .captures_iter(&script)
        .map(|c| {
            let labels = c[3]
                .split(',')
                .map(|l| l.trim().trim_matches('"').to_string())
                .filter(|l| !l.is_empty())
                .collect();
            (c[1].to_string(), c[2].to_string(), labels)
        })
        .collect();
    let mut rust: Vec<(String, String, Vec<String>)> = REVIEWERS
        .iter()
        .map(|(s, n, l)| {
            (
                s.to_string(),
                n.to_string(),
                l.iter().map(|x| x.to_string()).collect(),
            )
        })
        .collect();
    shell.sort();
    rust.sort();
    assert_eq!(shell, rust);
}

#[test]
fn del_is_escaped_as_jq_does() {
    assert_eq!(to_jq_json(&"a\u{7f}b"), "\"a\\u007fb\"");
}

// --- sign_off (#3986) ----------------------------------------------------------------------

fn sign_off_finding(file: &str, line: i64) -> Value {
    json!({"file": file, "line": line, "severity": "critical", "sign_off": true,
           "message": "Removed test `gone` has no cited decision."})
}

fn prev_sign_off() -> Value {
    entry(
        "fetch-previous-round",
        json!({"previous_available": "true", "previous_head": "abcdef0123456",
               "previous_blocking": [{"reviewer": "Test Coverage", "file": "src/t.rs", "line": 4,
                                      "severity": "critical", "sign_off": true,
                                      "message": "Removed test `gone` has no cited decision.",
                                      "file_changed": false}]}),
    )
}

#[test]
fn a_reviewers_sign_off_flag_is_kept_and_only_true_counts() {
    let a = agg(vec![rev(
        "review-test-coverage",
        false,
        json!([
            sign_off_finding("src/t.rs", 4),
            {"file": "src/u.rs", "line": 1, "severity": "critical", "sign_off": "yes", "message": "m"},
            finding("src/v.rs", 1, "warning"),
        ]),
    )]);
    let flags: Vec<Option<bool>> = a.blocking_findings.iter().map(|f| f.sign_off).collect();
    assert_eq!(flags, vec![Some(true), None, None]);
    let json = to_jq_json(&a);
    assert_eq!(json.matches("\"sign_off\":true").count(), 1, "{json}");
    // A finding without the flag serializes as before.
    assert!(!to_jq_json(&a.blocking_findings[2]).contains("sign_off"));
}

fn listed(value: &str) -> Value {
    entry(
        "detect-removed-tests",
        json!({"removed_tests_listed": value}),
    )
}

#[test]
fn a_sign_off_finding_never_merges_with_an_ordinary_one() {
    for other in [
        "review-architecture",
        "review-security",
        "review-test-coverage",
    ] {
        let ordinary =
            json!({"file": "src/t.rs", "line": 4, "severity": "warning", "message": "a"});
        let reviewers = if other == "review-test-coverage" {
            vec![rev(
                other,
                false,
                json!([ordinary, sign_off_finding("src/t.rs", 4)]),
            )]
        } else {
            vec![
                rev(other, false, json!([ordinary])),
                rev(
                    "review-test-coverage",
                    false,
                    json!([sign_off_finding("src/t.rs", 4)]),
                ),
            ]
        };
        let a = agg(reviewers);
        let flags: Vec<Option<bool>> = a.blocking_findings.iter().map(|f| f.sign_off).collect();
        assert_eq!(flags, vec![None, Some(true)], "{other}");
        assert!(a
            .blocking_findings
            .iter()
            .all(|f| f.also_raised_by.is_none()));
    }
}

#[test]
fn only_test_coverage_can_flag_a_sign_off_finding() {
    let a = agg(vec![rev(
        "review-security",
        false,
        json!([sign_off_finding("src/t.rs", 4)]),
    )]);
    assert_eq!(a.blocking_findings[0].sign_off, None);
}

#[test]
fn a_security_finding_beside_a_previous_sign_off_finding_is_carried_next_round() {
    let security = json!({"reviewer": "Security", "file": "src/t.rs", "line": 4,
                          "severity": "critical", "sign_off": true, "message": "unquoted",
                          "file_changed": false});
    let a = agg(vec![
        rev("review-security", true, json!([])),
        rev("review-test-coverage", true, json!([])),
        listed("true"),
        entry(
            "fetch-previous-round",
            json!({"previous_available": "true", "previous_head": "abcdef0123456",
                   "previous_blocking": [security]}),
        ),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert_eq!(a.blocking_findings[0].reviewer, "Security");
    assert_eq!(a.blocking_findings[0].sign_off, None);
}

#[test]
fn a_previous_sign_off_finding_is_carried_without_a_removed_test_list() {
    for list in [None, Some(listed("false"))] {
        let mut entries = vec![
            rev("review-test-coverage", true, json!([])),
            prev_sign_off(),
        ];
        entries.extend(list);
        let a = agg(entries);
        assert!(!a.overall_approved, "{a:?}");
        assert_eq!(a.blocking_findings[0].sign_off, Some(true));
    }
}

#[test]
fn an_ordinary_finding_at_the_same_place_does_not_replace_a_sign_off_one() {
    let a = agg(vec![
        rev(
            "review-test-coverage",
            false,
            json!([finding("src/t.rs", 4, "warning")]),
        ),
        prev_sign_off(),
    ]);
    assert_eq!(a.blocking_findings.len(), 2, "{a:?}");
    assert!(a.blocking_findings.iter().any(|f| f.sign_off == Some(true)));
}

#[test]
fn a_sign_off_finding_is_never_a_plan_decision() {
    let mut f = sign_off_finding("src/t.rs", 4);
    f["decision"] = json!(1);
    let a = agg(vec![
        rev("review-test-coverage", false, json!([f])),
        entry("fetch-plan-decisions", json!({"decision_count": 2})),
    ]);
    assert!(a.decided_findings.is_empty());
    assert_eq!(a.blocking_findings[0].sign_off, Some(true));
}

#[test]
fn a_previous_sign_off_finding_is_carried_with_its_flag_when_test_coverage_did_not_run() {
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_sign_off(),
    ]);
    assert!(!a.overall_approved);
    let f = &a.blocking_findings[0];
    assert_eq!(f.sign_off, Some(true));
    assert_eq!(f.carried_from.as_deref(), Some("abcdef01"));
}

#[test]
fn a_previous_sign_off_finding_is_carried_when_test_coverage_output_is_unreadable() {
    let a = agg(vec![
        json!({"step": "review-test-coverage", "iteration": 0, "context": "not json",
               "markers": [], "structured_output": "not json"}),
        prev_sign_off(),
    ]);
    assert!(a
        .blocking_findings
        .iter()
        .any(|f| f.sign_off == Some(true) && f.carried_from.is_some()));
}

#[test]
fn a_previous_sign_off_finding_is_set_aside_when_test_coverage_ran_and_did_not_raise_it() {
    let a = agg(vec![
        rev("review-test-coverage", true, json!([])),
        listed("true"),
        prev_sign_off(),
    ]);
    assert!(a.overall_approved, "{a:?}");
    assert!(a.blocking_findings.is_empty());
    assert!(a
        .summary
        .contains("1 finding(s) from the previous review were fixed or answered."));
}

#[test]
fn a_previous_sign_off_finding_raised_again_off_the_diff_is_carried() {
    let a = agg(vec![
        rev_off(
            "review-test-coverage",
            true,
            json!([]),
            json!([{"file": "src/t.rs", "line": 4, "severity": "critical", "title": "t", "body": "b"}]),
        ),
        listed("true"),
        prev_sign_off(),
    ]);
    assert!(!a.overall_approved);
    assert_eq!(a.blocking_findings[0].sign_off, Some(true));
}

#[test]
fn a_previous_sign_off_finding_raised_again_is_covered_by_the_fresh_one() {
    let a = agg(vec![
        rev(
            "review-test-coverage",
            false,
            json!([sign_off_finding("src/t.rs", 4)]),
        ),
        prev_sign_off(),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert!(a.blocking_findings[0].carried_from.is_none());
    assert_eq!(a.blocking_findings[0].sign_off, Some(true));
}

#[test]
fn a_fixed_reply_check_does_not_settle_a_previous_sign_off_finding() {
    let mut previous = prev_sign_off();
    let mut output: Value =
        serde_json::from_str(previous["structured_output"].as_str().unwrap()).unwrap();
    output["previous_blocking"][0]["file_changed"] = json!(true);
    previous["structured_output"] = json!(output.to_string());
    let a = agg(vec![
        rev("review-test-coverage", true, json!([])),
        previous,
        entry(
            "review-reply-check",
            json!({"previous": [{"reviewer": "Test Coverage", "file": "src/t.rs", "line": 4,
                                 "status": "fixed"}]}),
        ),
    ]);
    assert!(!a.overall_approved, "{a:?}");
    assert_eq!(a.blocking_findings.len(), 1);
    assert_eq!(a.blocking_findings[0].sign_off, Some(true));
}

#[test]
fn only_a_persons_reply_answers_a_previous_sign_off_finding() {
    for (author, assoc, kind, answers) in [
        ("owner", "OWNER", "User", true),
        ("triage[bot]", "NONE", "Bot", false),
    ] {
        let a = agg(vec![
            rev("review-test-coverage", true, json!([])),
            prev_sign_off(),
            replies(json!([reply(author, assoc, kind, "src/t.rs", "accepted")])),
            answered("Test Coverage", "src/t.rs", 4, author),
        ]);
        assert_eq!(a.overall_approved, answers, "{author}: {a:?}");
        assert_eq!(a.answered_findings.len(), usize::from(answers), "{author}");
        assert_eq!(a.blocking_findings.len(), usize::from(!answers), "{author}");
    }
}

// --- the reviewer's ruling (#4689) ---------------------------------------------------------

/// A reviewer's entry with its rulings: `(file, line, status, reason)`.
fn ruling(
    step: &str,
    approved: bool,
    findings: Value,
    previous: &[(&str, i64, &str, &str)],
) -> Value {
    let previous: Vec<Value> = previous
        .iter()
        .map(|(file, line, status, reason)| {
            json!({"file": file, "line": line, "status": status, "reason": reason})
        })
        .collect();
    let mut e = rev(step, approved, json!([]));
    e["structured_output"] = json!(json!({
        "approved": approved, "findings": findings, "previous": previous, "summary": "s"
    })
    .to_string());
    e
}

const RULED_OPEN: &str =
    "Still open from the previous review (abcdef01): the reviewer says it is still there";

#[test]
fn an_open_ruling_blocks_once() {
    let open = [("src/a.rs", 5, "open", "x() still panics. See y().")];
    // Reply-check's fixed or unverified doesn't matter.
    for status in ["fixed", "unverified", "open"] {
        let a = agg(vec![
            ruling("review-architecture", false, json!([]), &open),
            prev_round(json!(true), json!({"last_change": "1a2b3c4"})),
            check(status, "why"),
        ]);
        assert!(!a.overall_approved, "{status}");
        assert_eq!(a.blocking_findings.len(), 1, "{:?}", a.blocking_findings);
        assert_eq!(
            a.blocking_findings[0].message,
            format!("{RULED_OPEN}: x[] still panics; See y[]. old"),
            "{status}"
        );
    }
    // Without a reason, and by a reviewer that approves.
    let a = agg(vec![
        ruling(
            "review-architecture",
            true,
            json!([]),
            &[("src/a.rs", 5, "open", " ")],
        ),
        prev_round(json!(true), json!({})),
    ]);
    assert_eq!(a.blocking_findings[0].message, format!("{RULED_OPEN}. old"));
    // Also listed in findings: the fresh finding covers it.
    let a = agg(vec![
        ruling(
            "review-architecture",
            false,
            json!([finding("src/a.rs", 5, "warning")]),
            &open,
        ),
        prev_round(json!(true), json!({})),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert!(a.blocking_findings[0].carried_from.is_none());
}

#[test]
fn an_open_ruling_on_no_previous_finding_keeps_the_no_finding_blocker() {
    for entries in [
        // Another line, another file, and no previous round at all.
        vec![
            ruling(
                "review-architecture",
                false,
                json!([]),
                &[("src/a.rs", 6, "open", "r"), ("src/b.rs", 5, "open", "r")],
            ),
            prev_round(json!(true), json!({})),
            check("fixed", ""),
        ],
        vec![ruling(
            "review-architecture",
            false,
            json!([]),
            &[("src/a.rs", 5, "open", "r")],
        )],
        // Another reviewer's finding.
        vec![
            ruling(
                "review-performance",
                false,
                json!([]),
                &[("src/a.rs", 5, "open", "r")],
            ),
            prev_round(json!(true), json!({})),
            check("fixed", ""),
        ],
    ] {
        let a = agg(entries);
        assert_eq!(a.blocking_findings.len(), 1, "{:?}", a.blocking_findings);
        assert!(a.blocking_findings[0]
            .message
            .contains("did not approve but listed no finding"));
    }
}

#[test]
fn a_trusted_reply_answers_an_open_ruling_under_the_same_trust_rules() {
    let run = |severity: &str, author: &str, assoc: &str, kind: &str| {
        agg(vec![
            ruling(
                "review-architecture",
                false,
                json!([]),
                &[("src/a.rs", 5, "open", "r")],
            ),
            prev_round(json!(true), json!({"severity": severity})),
            replies(json!([reply(author, assoc, kind, "src/a.rs", "by design")])),
            answered("review-architecture", "src/a.rs", 5, author),
        ])
    };
    for (severity, author, assoc, kind, answers) in [
        ("warning", "owner", "OWNER", "User", true),
        ("warning", "triage[bot]", "NONE", "Bot", true),
        ("warning", "stranger", "NONE", "User", false),
        ("critical", "owner", "OWNER", "User", true),
        ("critical", "triage[bot]", "NONE", "Bot", false),
    ] {
        let a = run(severity, author, assoc, kind);
        assert_eq!(a.overall_approved, answers, "{severity} {author}: {a:?}");
        assert_eq!(a.answered_findings.len(), usize::from(answers));
    }
}

#[test]
fn a_resolved_ruling_needs_a_change_since_the_review_that_raised_it() {
    for (file_changed, other_files_changed, counts) in [
        (json!(true), json!(false), true),
        (json!(false), json!(true), true),
        (json!(false), json!(false), false),
        (json!(null), json!(true), false),
    ] {
        let a = agg(vec![
            ruling(
                "review-architecture",
                true,
                json!([]),
                &[("src/a.rs", 5, "resolved", "gone (see b.rs)")],
            ),
            prev_round(
                file_changed.clone(),
                json!({"other_files_changed": other_files_changed}),
            ),
            check("open", "still there"),
        ]);
        assert_eq!(a.overall_approved, counts, "{file_changed}: {a:?}");
        assert_eq!(a.resolved_findings.len(), usize::from(counts));
        if counts {
            let f = &a.resolved_findings[0];
            assert_eq!(f.reason, "gone [see b.rs]");
            assert_eq!(f.message, "old");
            assert_eq!(f.carried_from, "abcdef01");
            assert!(a
                .summary
                .contains("1 finding(s) from the previous review were fixed or answered."));
        }
    }
}

#[test]
fn a_ruling_with_an_unknown_status_or_at_another_place_is_no_ruling() {
    for (file, line, status) in [
        ("src/a.rs", 5, "fixed"),
        ("src/a.rs", 5, ""),
        ("src/a.rs", 6, "resolved"),
        ("a.rs", 5, "resolved"),
    ] {
        let a = agg(vec![
            ruling(
                "review-architecture",
                true,
                json!([]),
                &[(file, line, status, "r")],
            ),
            prev_round(json!(true), json!({})),
            check("open", ""),
        ]);
        assert!(!a.overall_approved, "{file}:{line} {status}");
        assert!(a.resolved_findings.is_empty(), "{file}:{line} {status}");
    }
    // Another reviewer can't resolve it.
    let a = agg(vec![
        ruling(
            "review-performance",
            true,
            json!([]),
            &[("src/a.rs", 5, "resolved", "r")],
        ),
        prev_round(json!(true), json!({})),
    ]);
    assert!(!a.overall_approved);
}

#[test]
fn an_open_ruling_wins_over_a_resolved_one_at_the_same_place() {
    let a = agg(vec![
        ruling(
            "review-architecture",
            false,
            json!([]),
            &[
                ("src/a.rs", 5, "resolved", "one is gone"),
                ("src/a.rs", 5, "open", "one is left"),
            ],
        ),
        prev_round(json!(true), json!({})),
        check("fixed", ""),
    ]);
    assert_eq!(a.blocking_findings.len(), 1);
    assert_eq!(
        a.blocking_findings[0].message,
        format!("{RULED_OPEN}: one is left. old")
    );
    assert!(a.resolved_findings.is_empty());
}

#[test]
fn a_merged_finding_is_resolved_only_when_no_reviewer_that_raised_it_says_open() {
    let run = |second: Value| {
        agg(vec![
            ruling(
                "review-architecture",
                true,
                json!([]),
                &[("src/a.rs", 5, "resolved", "mine is gone")],
            ),
            second,
            prev_round(json!(true), json!({"also_raised_by": ["DRY Abstraction"]})),
            check("fixed", ""),
        ])
    };
    let a = run(ruling(
        "review-dry-abstraction",
        false,
        json!([]),
        &[("src/a.rs", 5, "open", "the copy is still there")],
    ));
    assert_eq!(a.blocking_findings.len(), 1, "{:?}", a.blocking_findings);
    assert_eq!(
        a.blocking_findings[0].message,
        format!("{RULED_OPEN}: the copy is still there. old")
    );
    // The second reviewer gives no ruling: the lead's counts.
    let a = run(rev("review-dry-abstraction", true, json!([])));
    assert!(a.overall_approved);
    assert_eq!(a.resolved_findings.len(), 1);
}

#[test]
fn a_ruling_never_settles_a_sign_off_finding_and_an_open_one_keeps_it() {
    for (status, list, approved) in [
        ("resolved", "true", true),
        ("resolved", "false", false),
        ("open", "true", false),
        ("open", "false", false),
    ] {
        let a = agg(vec![
            ruling(
                "review-test-coverage",
                status != "open",
                json!([]),
                &[("src/t.rs", 4, status, "r")],
            ),
            listed(list),
            prev_sign_off(),
        ]);
        assert_eq!(a.overall_approved, approved, "{status} {list}: {a:?}");
        // The list settles it when it does, never the ruling.
        assert!(a.resolved_findings.is_empty(), "{status} {list}");
        assert_eq!(a.blocking_findings.len(), usize::from(!approved));
        if !approved {
            assert_eq!(a.blocking_findings[0].sign_off, Some(true));
        }
    }
}

#[test]
fn a_finding_repeated_off_diff_is_not_let_go_even_when_its_file_changed() {
    let off_diff = |file: &str| {
        rev_off(
            "review-architecture",
            true,
            json!([]),
            json!([{"file": file, "line": 12, "severity": "warning", "title": "t", "body": "b"}]),
        )
    };
    let a = agg(vec![
        off_diff("src/a.rs"),
        prev_round(json!(true), json!({})),
        check("unverified", "cut off"),
    ]);
    assert!(!a.overall_approved);
    assert!(a.unverified_findings.is_empty());
    let a = agg(vec![
        off_diff("src/b.rs"),
        prev_round(json!(true), json!({})),
        check("unverified", "cut off"),
    ]);
    assert!(a.overall_approved);
    assert_eq!(a.unverified_findings.len(), 1);
}

#[test]
fn a_ruled_open_prefix_is_replaced_not_stacked() {
    let round = |message: &str, reason: &str| {
        agg(vec![
            ruling(
                "review-architecture",
                false,
                json!([]),
                &[("src/a.rs", 5, "open", reason)],
            ),
            prev_round(
                json!(true),
                json!({"carried_from": "abcdef01", "message": message}),
            ),
        ])
        .blocking_findings[0]
            .message
            .clone()
    };
    let first = round("old", "Still there. Twice.");
    let second = round(&first, "");
    assert_eq!(second, format!("{RULED_OPEN}. old"));
    assert_eq!(round(&second, "once"), format!("{RULED_OPEN}: once. old"));
}

// --- accepted tests (#4312) ---------------------------------------------------------------

const REVIEWED: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// The `accepted-tests` step's output for removed tests of `src/t.rs`, as (name, line).
fn accepted_step(accepted: &[(&str, i64)], open: &[(&str, i64)]) -> Value {
    let test = |(name, line): &(&str, i64)| json!({"file": "src/t.rs", "name": name, "kind": "removed", "line": line});
    let held = |(name, line): &(&str, i64)| {
        json!({"file": "src/t.rs", "name": name, "kind": "removed", "count": 1, "lines": [line],
               "accepted_by": "devin", "accepted_at": "2026-01-02T01:00:00Z",
               "via": "review_stop", "commit": REVIEWED})
    };
    entry(
        "accepted-tests",
        json!({"accepted_tests_listed": "true",
               "accepted_tests": accepted.iter().map(held).collect::<Vec<_>>(),
               "open_tests": open.iter().map(test).collect::<Vec<_>>()}),
    )
}

fn removed_finding(name: &str, line: i64) -> Value {
    json!({"file": "src/t.rs", "line": line, "severity": "critical", "sign_off": true,
           "message": format!("Removed test `{name}` has no cited decision.")})
}

/// fetch-pr-replies with the commit of the last review.
fn replies_at_review(list: Value) -> Value {
    entry(
        "fetch-pr-replies",
        json!({"replies": list, "replies_review_commit": REVIEWED}),
    )
}

#[test]
fn a_sign_off_finding_about_an_accepted_test_does_not_block() {
    let a = agg(vec![
        rev(
            "review-test-coverage",
            false,
            json!([removed_finding("gone", 4)]),
        ),
        accepted_step(&[("gone", 4)], &[]),
    ]);
    assert!(a.overall_approved, "{a:?}");
    assert_eq!(a.accepted_sign_offs.len(), 1);
    let s = &a.accepted_sign_offs[0];
    assert_eq!(
        (s.accepted_by.as_str(), s.accepted_commit.as_str()),
        ("devin", "ccccccc")
    );
    assert!(a
        .summary
        .contains("1 sign-off finding(s) about tests a person accepted"));
    // Absent when empty.
    let a = agg(vec![rev("review-test-coverage", true, json!([]))]);
    assert!(!to_jq_json(&a).contains("accepted_sign_offs"));
}

#[test]
fn only_a_test_nobody_accepted_is_raised() {
    let a = agg(vec![
        rev(
            "review-test-coverage",
            false,
            json!([removed_finding("gone", 4), removed_finding("eighth", 5)]),
        ),
        accepted_step(&[("gone", 4)], &[("eighth", 5)]),
    ]);
    assert_eq!(a.blocking_findings.len(), 1, "{a:?}");
    assert!(a.blocking_findings[0].message.contains("eighth"));
    assert_eq!(a.accepted_sign_offs.len(), 1);

    // One finding about both, or about no listed test, still blocks.
    for message in [
        "`gone` and `eighth` have no cited decision",
        "a test was removed",
    ] {
        let line = if message.contains("gone") { 4 } else { 99 };
        let mut f = removed_finding("gone", line);
        f["message"] = json!(message);
        let a = agg(vec![
            rev("review-test-coverage", false, json!([f])),
            accepted_step(&[("gone", 4)], &[("eighth", 5)]),
        ]);
        assert_eq!(a.blocking_findings.len(), 1, "{message}: {a:?}");
        assert!(a.accepted_sign_offs.is_empty(), "{message}");
    }
}

#[test]
fn a_previous_sign_off_finding_about_an_accepted_test_is_not_carried() {
    // Test Coverage didn't run this round, and its line has moved since.
    let a = agg(vec![
        rev("review-security", true, json!([])),
        prev_sign_off(),
        accepted_step(&[("gone", 40)], &[("other", 4)]),
    ]);
    assert!(a.overall_approved, "{a:?}");
    assert_eq!(a.accepted_sign_offs.len(), 1);
    // Raised again as well, it is listed once.
    let a = agg(vec![
        rev(
            "review-test-coverage",
            false,
            json!([removed_finding("gone", 4)]),
        ),
        prev_sign_off(),
        accepted_step(&[("gone", 4)], &[]),
    ]);
    assert!(a.overall_approved, "{a:?}");
    assert_eq!(a.accepted_sign_offs.len(), 1);
    // Not accepted any more: carried as before.
    let a = agg(vec![
        rev("review-security", true, json!([])),
        prev_sign_off(),
        accepted_step(&[], &[("gone", 4)]),
    ]);
    assert_eq!(a.blocking_findings[0].sign_off, Some(true), "{a:?}");
}

#[test]
fn an_ordinary_finding_of_the_same_gate_is_still_carried() {
    let previous = entry(
        "fetch-previous-round",
        json!({"previous_available": "true", "previous_head": REVIEWED,
               "previous_blocking": [
                   {"reviewer": "Test Coverage", "file": "src/t.rs", "line": 4,
                    "severity": "critical", "sign_off": true,
                    "message": "Removed test `gone` has no cited decision.", "file_changed": false},
                   {"reviewer": "Test Coverage", "file": "src/t.rs", "line": 4,
                    "severity": "critical", "message": "`gone` was the only test of retries",
                    "file_changed": false}]}),
    );
    let a = agg(vec![
        rev("review-security", true, json!([])),
        previous,
        accepted_step(&[("gone", 4)], &[]),
    ]);
    assert_eq!(a.blocking_findings.len(), 1, "{a:?}");
    assert_eq!(a.blocking_findings[0].sign_off, None);
    assert!(a.blocking_findings[0]
        .message
        .contains("only test of retries"));
}

#[test]
fn an_unreadable_accepted_list_accepts_nothing() {
    for output in [
        json!({"accepted_tests_listed": "false", "accepted_tests": [], "open_tests": []}),
        json!({"accepted_tests_listed": "true", "accepted_tests": "gone", "open_tests": []}),
        json!({"accepted_tests_listed": "true"}),
    ] {
        let a = agg(vec![
            rev(
                "review-test-coverage",
                false,
                json!([removed_finding("gone", 4)]),
            ),
            entry("accepted-tests", output.clone()),
        ]);
        assert_eq!(a.blocking_findings.len(), 1, "{output}");
    }
}

#[test]
fn an_agents_or_conductors_post_never_answers_a_sign_off_finding() {
    for (body, answers) in [
        ("fine to remove", true),
        ("[Pushback on src/t.rs:4] the test is obsolete", false),
        ("  [Clarify on src/t.rs:4] which test?", false),
        ("[Checked for src/t.rs:4] still open", false),
        (
            "accepted\n<!-- conductor-review-acceptance gate=01X -->",
            false,
        ),
    ] {
        let posts = json!([reply("owner", "OWNER", "User", "src/t.rs", body)]);
        let check = answered("Test Coverage", "src/t.rs", 4, "owner");
        let a = agg(vec![
            rev(
                "review-test-coverage",
                false,
                json!([removed_finding("gone", 4)]),
            ),
            replies(posts.clone()),
            check.clone(),
        ]);
        assert_eq!(a.overall_approved, answers, "{body}: {a:?}");
        let prior = json!([
            rev(
                "review-test-coverage",
                false,
                json!([removed_finding("gone", 4)])
            ),
            replies_at_review(posts),
            check,
        ]);
        let found = sign_off_replies(&prior.to_string()).unwrap();
        assert_eq!(found.commit, REVIEWED);
        assert_eq!(found.replies.len(), usize::from(answers), "{body}");
    }
}

#[test]
fn a_reply_does_not_answer_for_a_test_its_acceptance_left_open() {
    let entries = |listed: Value| {
        vec![
            rev(
                "review-test-coverage",
                false,
                json!([removed_finding("removed_later", 7)]),
            ),
            replies_at_review(json!([reply(
                "owner", "OWNER", "User", "src/t.rs", "accepted"
            )])),
            answered("Test Coverage", "src/t.rs", 7, "owner"),
            listed,
        ]
    };
    let a = agg(entries(accepted_step(
        &[("gone", 4)],
        &[("removed_later", 7)],
    )));
    assert_eq!(a.blocking_findings.len(), 1, "{a:?}");
    // Without a list the reply answers it, as before #4312.
    let none = json!({"accepted_tests_listed": "false", "accepted_tests": [], "open_tests": []});
    let a = agg(entries(entry("accepted-tests", none)));
    assert_eq!(a.answered_findings.len(), 1, "{a:?}");
}

#[test]
fn only_an_answer_to_a_sign_off_finding_accepts_the_files_tests() {
    let ordinary = finding("src/t.rs", 9, "warning");
    let by_owner = reply("owner", "OWNER", "User", "src/t.rs", "accepted");
    let found = |reviewer: &str, line: i64, post: &Value, by: &str| {
        let prior = json!([
            rev(
                "review-test-coverage",
                false,
                json!([removed_finding("gone", 4), ordinary])
            ),
            rev(
                "review-security",
                false,
                json!([finding("src/t.rs", 4, "warning")])
            ),
            replies_at_review(json!([post])),
            answered(reviewer, "src/t.rs", line, by),
        ]);
        sign_off_replies(&prior.to_string()).unwrap().replies.len()
    };
    assert_eq!(found("Test Coverage", 4, &by_owner, "owner"), 1);
    assert_eq!(
        found("Test Coverage", 9, &by_owner, "owner"),
        0,
        "an ordinary finding"
    );
    assert_eq!(
        found("Security", 4, &by_owner, "owner"),
        0,
        "another reviewer's"
    );
    assert_eq!(
        found("Test Coverage", 4, &by_owner, "someone"),
        0,
        "not their reply"
    );
    let outsider = reply("x", "NONE", "User", "src/t.rs", "accepted");
    assert_eq!(
        found("Test Coverage", 4, &outsider, "x"),
        0,
        "no write access"
    );
    let elsewhere = reply("owner", "OWNER", "User", "", "accepted");
    assert_eq!(
        found("Test Coverage", 4, &elsewhere, "owner"),
        0,
        "names no file"
    );
}

#[test]
fn a_reply_to_a_previous_sign_off_finding_accepts_the_files_tests() {
    for (status, count) in [("answered", 1), ("open", 0), ("fixed", 0)] {
        let prior = json!([
            rev("review-security", true, json!([])),
            prev_sign_off(),
            replies_at_review(json!([reply(
                "owner", "OWNER", "User", "src/t.rs", "accepted"
            )])),
            entry(
                "review-reply-check",
                json!({"answered": [], "previous": [{"reviewer": "Test Coverage",
                    "file": "src/t.rs", "line": 4, "status": status, "answered_by": "owner"}]})
            ),
        ]);
        let found = sign_off_replies(&prior.to_string()).unwrap();
        assert_eq!(found.replies.len(), count, "{status}");
    }
    assert!(sign_off_replies("not json").is_err());
}

// --- accepted findings (#4520) --------------------------------------------------------------

/// The `accepted-tests` step's output with the findings that hold, as (reviewer, file, line,
/// message).
fn held_step(held: &[(&str, &str, i64, &str)]) -> Value {
    let list: Vec<Value> = held
        .iter()
        .map(|(reviewer, file, line, message)| {
            json!({"reviewer": reviewer, "file": file, "line": line, "severity": "warning",
                   "message": message, "accepted_by": "devin",
                   "accepted_at": "2026-01-02T01:00:00Z", "commit": REVIEWED,
                   "via": "review_stop"})
        })
        .collect();
    entry(
        "accepted-tests",
        json!({"accepted_tests_listed": "false", "accepted_findings": list}),
    )
}

const HELD: (&str, &str, i64, &str) = ("Architecture", "src/a.rs", 5, "old");

fn a_warning(line: i64, message: &str) -> Value {
    json!({"file": "src/a.rs", "line": line, "severity": "warning", "message": message})
}

#[test]
fn an_accepted_previous_finding_does_not_block_whatever_is_said_of_it() {
    let carried = "Still open from the previous review (12345678): neither fixed nor answered. old";
    for (step, message) in [
        (rev("review-security", true, json!([])), "old"),
        (rev("review-architecture", true, json!([])), carried),
        (
            ruling(
                "review-architecture",
                false,
                json!([]),
                &[("src/a.rs", 5, "open", "still there")],
            ),
            "old",
        ),
    ] {
        let a = agg(vec![
            step,
            prev_round(json!(false), json!({"message": message})),
            check("open", "nothing changed"),
            held_step(&[HELD]),
        ]);
        assert!(a.overall_approved, "{a:?}");
        assert!(a.blocking_findings.is_empty(), "{a:?}");
        assert_eq!(a.accepted_findings.len(), 1, "{a:?}");
        let f = &a.accepted_findings[0];
        assert_eq!(f.message, "old");
        assert_eq!(f.carried_from.as_deref(), Some("abcdef01"));
        assert_eq!(
            (f.accepted_by.as_str(), f.accepted_commit.as_str()),
            ("devin", "ccccccc")
        );
        assert!(a.summary.contains("1 finding(s) a person accepted"));
    }
    // Absent when empty.
    let a = agg(vec![rev("review-architecture", true, json!([]))]);
    assert!(!to_jq_json(&a).contains("accepted_findings"));
}

#[test]
fn an_accepted_finding_raised_again_word_for_word_is_listed_once() {
    let raised = || rev("review-architecture", false, json!([a_warning(5, "old")]));
    let a = agg(vec![raised(), held_step(&[HELD])]);
    assert!(a.overall_approved, "{a:?}");
    assert_eq!(a.accepted_findings.len(), 1);
    assert_eq!(a.accepted_findings[0].carried_from, None);
    let a = agg(vec![
        raised(),
        prev_round(json!(false), json!({})),
        held_step(&[HELD]),
    ]);
    assert!(a.overall_approved, "{a:?}");
    assert_eq!(a.accepted_findings.len(), 1);
    assert!(a.accepted_findings[0].carried_from.is_some());
}

#[test]
fn a_new_finding_beside_an_accepted_one_blocks_and_does_not_take_its_place() {
    for line in [5, 9] {
        let a = agg(vec![
            rev(
                "review-architecture",
                false,
                json!([a_warning(line, "new problem")]),
            ),
            prev_round(json!(false), json!({})),
            held_step(&[HELD]),
        ]);
        assert!(!a.overall_approved, "{a:?}");
        assert_eq!(a.blocking_findings.len(), 1, "{a:?}");
        assert_eq!(a.blocking_findings[0].message, "new problem");
        assert_eq!(a.accepted_findings.len(), 1, "{a:?}");
    }
}

#[test]
fn only_the_accepted_finding_itself_is_set_aside() {
    for held in [
        ("Security", "src/a.rs", 5, "old"),
        ("Architecture", "src/b.rs", 5, "old"),
        ("Architecture", "src/a.rs", 6, "old"),
        ("Architecture", "src/a.rs", 5, "older"),
    ] {
        let a = agg(vec![
            rev("review-architecture", true, json!([])),
            prev_round(json!(false), json!({})),
            held_step(&[held]),
        ]);
        assert_eq!(a.blocking_findings.len(), 1, "{held:?}: {a:?}");
        assert!(a.accepted_findings.is_empty(), "{held:?}");
    }
    // A list that can't be read accepts nothing.
    let a = agg(vec![
        rev("review-architecture", true, json!([])),
        prev_round(json!(false), json!({})),
        entry("accepted-tests", json!({"accepted_findings": "old"})),
    ]);
    assert_eq!(a.blocking_findings.len(), 1, "{a:?}");
}
