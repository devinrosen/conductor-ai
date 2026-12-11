//! The squash commit message (#3708). The golden cases are the squash-merge cases of
//! `.conductor/tests/test-verify-and-merge.sh` as of #3707 plus new ones (a multi-paragraph
//! Summary, non-ASCII text with a no-break space after a period, CRLF, no Summary, no
//! issues, mixed-case trailers, comment and path variants), each with the subject and the
//! exact body file squash-merge.sh wrote before it became a wrapper (recorded with
//! `DRY_RUN=true` and a stub gh).

use serde_json::{json, Value};

use super::*;

const GOLDEN: &str = include_str!("testdata/commit_message_golden.jsonl");

#[test]
fn every_recorded_squash_merge_message_is_reproduced_byte_for_byte() {
    let mut failures = Vec::new();
    let mut count = 0;
    for (n, line) in GOLDEN.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let case: Value = serde_json::from_str(line).expect("golden line is JSON");
        let name = case["case"].as_str().unwrap_or("?");
        let pr = PrSnapshot::from_json(case["pr_json"].as_str().expect("pr_json"))
            .expect("golden PR JSON reads");
        let number = case["pr_number"].to_string();
        let issues = case["linked_issues"].as_str().unwrap_or("");
        let got = commit_message(&pr, &number, issues);
        let want_subject = case["subject"].as_str().expect("subject");
        let want_body = case["body"].as_str().expect("body");
        if got.subject != want_subject || got.body != want_body {
            failures.push(format!(
                "line {} ({name}):\n  want subject {want_subject:?}\n  got  subject {:?}\n  want body {want_body:?}\n  got  body {:?}",
                n + 1,
                got.subject,
                got.body
            ));
        }
    }
    assert!(count >= 20, "expected the recorded cases, found {count}");
    assert!(
        failures.is_empty(),
        "{} of {count} golden cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn pr(body: &str, commits: &[&str]) -> PrSnapshot {
    PrSnapshot {
        title: "fix: a thing".into(),
        body: body.into(),
        commit_bodies: commits.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn subject_is_the_title_and_pr_number() {
    let mut p = pr("", &[]);
    p.title = "feat: x — é\n\n".into();
    assert_eq!(commit_message(&p, "42", "").subject, "feat: x — é (#42)");
}

#[test]
fn co_authored_by_and_session_trailers_are_deduplicated_ignoring_case() {
    let p = pr(
        "## Summary\n\nS.",
        &[
            "Co-Authored-By: Claude <c@x>\nco-authored-by: Claude <c@x>\nClaude-Session: A",
            "CO-AUTHORED-BY: claude <C@X>\nCo-Authored-By: Pat <p@x>\nclaude-session: a\nClaude-Session: B",
            "  Co-Authored-By: indented\nSigned-off-by: s",
        ],
    );
    let body = commit_message(&p, "7", "").body;
    assert_eq!(
        body,
        "S.\n\nCo-Authored-By: Claude <c@x>\nCo-Authored-By: Pat <p@x>\nClaude-Session: A\nClaude-Session: B\n"
    );
}

#[test]
fn trailers_dedupe_non_ascii_names_by_unicode_lowercase() {
    let p = pr(
        "",
        &["Co-Authored-By: Ödön <o@x>\nco-authored-by: ÖDÖN <o@x>"],
    );
    assert_eq!(
        commit_message(&p, "7", "").body,
        "Co-Authored-By: Ödön <o@x>\n"
    );
}

#[test]
fn local_paths_are_scrubbed_and_other_paths_kept() {
    let p = pr(
        "## Summary\n\nDoes a thing. Plan at /Users/me/r/.git/worktrees/w/PLAN.md. See ~/.conductor/config.toml and docs/guide.md.\nPlan written to /home/u/r/PLAN.md.\nKept '/Users/q/r/' in quotes.",
        &[],
    );
    assert_eq!(
        summary(&p.body),
        "Does a thing. See ~/.conductor/config.toml and docs/guide.md.\nKept '/Users/q/r/' in quotes."
    );
}

#[test]
fn closes_lines_follow_the_summary() {
    let p = pr("## Summary\n\nS.", &[]);
    assert_eq!(commit_message(&p, "7", "").body, "S.\n\n");
    assert_eq!(commit_message(&p, "7", "12").body, "S.\n\nCloses #12\n\n");
    assert_eq!(
        commit_message(&p, "7", " 1\t2  3 ").body,
        "S.\n\nCloses #1\nCloses #2\nCloses #3\n\n"
    );
}

#[test]
fn a_missing_summary_falls_back_to_the_first_paragraph() {
    assert_eq!(
        summary("\n \nFirst line.\nSecond line.\n\t\nLater."),
        "First line.\nSecond line."
    );
    // No Summary and no text at all: no summary block, the body starts with the Closes lines.
    let p = pr("", &["Co-Authored-By: Pat <p@x>"]);
    assert_eq!(
        commit_message(&p, "7", "1").body,
        "Closes #1\n\nCo-Authored-By: Pat <p@x>\n"
    );
    // A Summary of whitespace is a Summary: no fallback, and nothing is left of it.
    assert_eq!(summary("## Summary\n\n  \n## Next\n\nOther."), "");
}

#[test]
fn the_summary_head_marker_and_other_single_line_comments_are_dropped() {
    assert_eq!(
        summary("## Summary\n\nDoes a thing. <!-- conductor-summary-head: abc -->\n\n<!-- conductor-summary-head: abc -->"),
        "Does a thing."
    );
    assert_eq!(summary("## Summary\n\na <!-- x --> b <!-- y --> c"), "a  c");
    assert_eq!(summary("## Summary\n\nd <!-- open"), "d <!-- open");
}

#[test]
fn a_multi_paragraph_summary_keeps_its_known_single_newline_quirk() {
    assert_eq!(
        summary("## Summary\n\nOne.  \n\n\nTwo.\t\n\n- a\n- b\n\n## Risks\n\nr"),
        "One.\nTwo.\n- a\n- b"
    );
}

#[test]
fn non_ascii_text_is_kept_intact() {
    let p = pr(
        "## Summary\r\n\r\nCafé — naïve résumé 🚀.\u{a0}Plan at /Users/me/r/PLAN.md. Größe stays 🎉\r\n",
        &["Co-Authored-By: Zoë <z@x>\r\n"],
    );
    let m = commit_message(&p, "7", "");
    assert_eq!(
        m.body,
        "Café — naïve résumé 🚀. Größe stays 🎉\n\nCo-Authored-By: Zoë <z@x>\n"
    );
}

#[test]
fn the_pr_json_reader_follows_jq() {
    let v = json!({"title": "t", "body": null, "commits": [{"messageBody": null}, {"messageBody": "x"}, {}]});
    let p = PrSnapshot::from_json(&v.to_string()).unwrap();
    assert_eq!(p.body, "");
    assert_eq!(p.commit_bodies, vec!["x".to_string()]);
    let p = PrSnapshot::from_json(r#"{"commits": []}"#).unwrap();
    assert_eq!(p.title, "null");
    assert!(PrSnapshot::from_json(r#"{"title": "t"}"#).is_err());
    assert!(PrSnapshot::from_json("not json").is_err());
    assert!(PrSnapshot::from_json(r#"{"commits": [5]}"#).is_err());
}
