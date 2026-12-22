//! The hook caller values (#3707). The golden cases are every hook-context.sh fixture case of
//! `.conductor/tests/test-hook-context.sh` as of #3706 (except the jq-failure fallback, which
//! stays a wrapper case), with the PR number, URL and head SHA the script resolved and the
//! exact output the jq version printed.

use serde_json::{json, Value};

use super::*;

const GOLDEN: &str = include_str!("testdata/hook_context_golden.jsonl");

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
        let inputs = HookInputs {
            pr_number: case["pr_number"].as_str().unwrap_or("").to_string(),
            pr_url: case["pr_url"].as_str().unwrap_or("").to_string(),
            head_sha: case["head_sha"].as_str().unwrap_or("").to_string(),
        };
        let prior = case["prior_contexts"].as_str().unwrap_or("");
        let want = case["output"].as_str().expect("output");
        match hook_context_json(prior, &inputs) {
            Ok(got) if got == want => {}
            Ok(got) => failures.push(format!(
                "line {} ({name}):\n  want {want}\n  got  {got}",
                n + 1
            )),
            Err(e) => failures.push(format!("line {} ({name}): error {e}", n + 1)),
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

fn inputs() -> HookInputs {
    HookInputs {
        pr_number: "7".into(),
        pr_url: "https://github.com/o/r/pull/7".into(),
        head_sha: "abc".into(),
    }
}

fn entry(step: &str, so: Option<Value>) -> Value {
    json!({"step": step, "iteration": 0, "context": "x", "markers": [],
           "structured_output": so.map(|v| Value::String(v.to_string()))})
}

fn nested(verdict: &str, rounds: &str, blocking: &str, summary: &str) -> Value {
    entry(
        "hook-context",
        Some(
            json!({"hook_pr_number": "7", "hook_review_verdict": verdict,
                    "hook_review_rounds": rounds, "hook_review_blocking": blocking,
                    "hook_review_summary": summary}),
        ),
    )
}

fn aggregator(approved: bool, blocking: usize, summary: &str) -> Value {
    let findings: Vec<Value> = (0..blocking).map(|_| json!({})).collect();
    entry(
        "review-aggregator",
        Some(
            json!({"overall_approved": approved, "blocking_findings": findings,
                    "summary": summary}),
        ),
    )
}

fn run(entries: Vec<Value>) -> HookContext {
    hook_context(&entries, &inputs()).expect("hook context")
}

#[test]
fn empty_prior_contexts_give_every_field_empty() {
    let h = run(vec![]);
    assert_eq!(h.hook_pr_number, "7");
    assert_eq!(h.hook_verify_result, "");
    assert_eq!(h.hook_review_verdict, "");
    assert_eq!(h.hook_review_rounds, "");
    assert_eq!(h.hook_pr_created, "");
    assert_eq!(
        h.context,
        "Hook caller values: PR #7, verify none, review none."
    );
}

#[test]
fn invalid_prior_contexts_count_as_empty() {
    let out = hook_context_json("not json", &inputs()).unwrap();
    assert!(out.contains("\"hook_review_verdict\":\"\""));
    let out = hook_context_json("{\"step\":\"verify\"}", &inputs()).unwrap();
    assert!(out.contains("\"hook_verify_runs\":\"\""));
}

#[test]
fn the_key_order_is_the_contract() {
    let out = hook_context_json("[]", &HookInputs::default()).unwrap();
    assert_eq!(
        out,
        "{\"markers\":[],\"context\":\"Hook caller values: PR none, verify none, review none.\",\
         \"hook_pr_number\":\"\",\"hook_pr_url\":\"\",\"hook_head_sha\":\"\",\"hook_verify_result\":\"\",\
         \"hook_verify_failures\":\"\",\"hook_verify_runs\":\"\",\"hook_review_verdict\":\"\",\
         \"hook_review_rounds\":\"\",\"hook_review_blocking\":\"\",\"hook_review_summary\":\"\",\
         \"hook_pr_created\":\"\"}"
    );
}

#[test]
fn verify_counts_only_entries_with_output() {
    let h = run(vec![
        entry(
            "verify",
            Some(json!({"passed": false, "checks": [
            {"status": "fail"}, {"status": "pass"}, {"status": "fail"}]})),
        ),
        entry("verify", None),
        entry("verify", Some(json!({"passed": false, "failure_count": 1}))),
    ]);
    assert_eq!(h.hook_verify_result, "failed");
    assert_eq!(h.hook_verify_failures, "1");
    assert_eq!(h.hook_verify_runs, "2");
    let h = run(vec![entry(
        "verify",
        Some(json!({"passed": false, "checks": [
        {"status": "fail"}, {"status": "pass"}, {"status": "fail"}]})),
    )]);
    assert_eq!(h.hook_verify_failures, "2");
}

#[test]
fn direct_reviews_count_rounds_and_the_last_wins() {
    let h = run(vec![
        aggregator(true, 0, "ok"),
        aggregator(false, 2, "Two."),
    ]);
    assert_eq!(h.hook_review_verdict, "changes_requested");
    assert_eq!(h.hook_review_blocking, "2");
    assert_eq!(h.hook_review_summary, "Two.");
    assert_eq!(h.hook_review_rounds, "2");
}

/// #3681: ticket-to-pr ⟶ iterate-pr ⟶ review-pr. ticket-to-pr sees iterate-pr's own steps
/// (its hook-context entries) and then the iterate-pr summary entry, never review-pr's
/// aggregator, which is two levels down.
#[test]
fn a_review_two_levels_down_reaches_the_caller() {
    let h = run(vec![
        entry("verify", Some(json!({"passed": true, "failure_count": 0}))),
        nested("", "", "", ""),
        nested("changes_requested", "1", "2", "Two blocking findings."),
        nested("approved", "2", "0", "Looks good."),
        entry("iterate-pr", None),
    ]);
    assert_eq!(h.hook_review_verdict, "approved");
    assert_eq!(h.hook_review_rounds, "2");
    assert_eq!(h.hook_review_blocking, "0");
    assert_eq!(h.hook_review_summary, "Looks good.");
    assert_eq!(h.hook_verify_result, "passed");
}

#[test]
fn two_iterate_pr_calls_add_up_and_the_later_verdict_wins() {
    let h = run(vec![
        nested("approved", "2", "0", "First."),
        entry("iterate-pr", None),
        nested("changes_requested", "1", "3", "Second."),
        entry("iterate-pr", None),
    ]);
    assert_eq!(h.hook_review_verdict, "changes_requested");
    assert_eq!(h.hook_review_rounds, "3");
    assert_eq!(h.hook_review_blocking, "3");
    assert_eq!(h.hook_review_summary, "Second.");
}

#[test]
fn a_direct_review_after_a_nested_one_wins_and_rounds_add() {
    let h = run(vec![
        nested("approved", "1", "0", "Nested."),
        entry("iterate-pr", None),
        aggregator(false, 1, "Direct."),
    ]);
    assert_eq!(h.hook_review_verdict, "changes_requested");
    assert_eq!(h.hook_review_summary, "Direct.");
    assert_eq!(h.hook_review_rounds, "2");
}

#[test]
fn hook_context_entries_without_an_iterate_pr_after_them_are_ignored() {
    let h = run(vec![
        aggregator(true, 0, "ok"),
        nested("changes_requested", "5", "1", "x"),
    ]);
    assert_eq!(h.hook_review_verdict, "approved");
    assert_eq!(h.hook_review_rounds, "1");
}

#[test]
fn a_non_numeric_nested_round_count_counts_as_zero() {
    let h = run(vec![
        nested("approved", "many", "0", "x"),
        entry("iterate-pr", None),
    ]);
    assert_eq!(h.hook_review_verdict, "approved");
    assert_eq!(h.hook_review_rounds, "0");
}

#[test]
fn pr_created_follows_the_last_push_and_pr() {
    let push = |markers: Value| json!({"step": "push-and-pr", "markers": markers});
    assert_eq!(
        run(vec![push(json!(["pr_created"]))]).hook_pr_created,
        "true"
    );
    assert_eq!(run(vec![push(json!([]))]).hook_pr_created, "false");
    // A string markers value reads as no marker, as in the recorded jq output.
    assert_eq!(
        run(vec![push(json!("pr_created"))]).hook_pr_created,
        "false"
    );
    // A markers value of any other type reads as no marker.
    assert_eq!(run(vec![push(json!(5))]).hook_pr_created, "false");
    assert_eq!(
        run(vec![push(json!(["pr_created"])), push(json!([]))]).hook_pr_created,
        "false"
    );
    let h = run(vec![push(json!(["pr_created"]))]);
    assert_eq!(
        h.context,
        "Hook caller values: PR #7 (created), verify none, review none."
    );
}

#[test]
fn an_object_structured_output_is_read() {
    let h = run(vec![
        json!({"step": "verify", "structured_output": {"passed": false, "failure_count": 3}}),
    ]);
    assert_eq!(h.hook_verify_result, "failed");
    assert_eq!(h.hook_verify_failures, "3");
}

#[test]
fn unreadable_values_are_an_error() {
    let entries = vec![entry(
        "verify",
        Some(json!({"passed": true, "checks": "all"})),
    )];
    assert!(hook_context(&entries, &inputs()).is_err());
    let u = unavailable("x");
    assert_eq!(u.context, "Hook caller values: unavailable (x).");
    assert_eq!(u.hook_pr_number, "");
}

/// verify.wf's stage loop (#4115) adds `verify-<stage>` and `verify-next` entries, and its
/// `verify` summary keeps the shape of the old single `verify`. For the same results the
/// caller values are the same: the stage entries don't count, and each round's summary counts
/// as one verify.
#[test]
fn a_staged_verify_gives_the_values_of_one_verify_with_the_same_results() {
    let failing = json!({"passed": false, "failure_count": 2, "failures": ["t1", "t2"],
                         "checks": [{"name": "nextest", "status": "fail"}]});
    let passing = json!({"passed": true, "failure_count": 0, "failures": [],
                         "checks": [{"name": "nextest", "status": "pass"}]});
    let stage = |name: &str, passed: bool| {
        entry(
            &format!("verify-{name}"),
            Some(json!({"passed": passed, "stage": name,
                        "failure_count": if passed { 0 } else { 2 }})),
        )
    };
    let legacy = vec![
        entry("verify", Some(failing.clone())),
        entry("fix-verify", None),
        entry("verify", Some(passing.clone())),
        // The entry `call workflow verify` appends, without output.
        entry("verify", None),
    ];
    let staged = vec![
        stage("build", true),
        stage("lint", true),
        stage("test", false),
        entry("verify", Some(failing)),
        entry("verify-next", Some(json!({"markers": ["check_failed"]}))),
        entry("fix-verify", None),
        entry("fmt-fix-pre-reverify", None),
        stage("build", true),
        stage("lint", true),
        stage("test", true),
        stage("device", true),
        entry("verify", Some(passing)),
        entry("verify", None),
    ];
    let a = hook_context(&legacy, &inputs()).unwrap();
    let b = hook_context(&staged, &inputs()).unwrap();
    assert_eq!(a, b);
    assert_eq!(b.hook_verify_result, "passed");
    assert_eq!(b.hook_verify_failures, "0");
    assert_eq!(b.hook_verify_runs, "2");
}
