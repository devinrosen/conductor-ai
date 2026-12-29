//! The PR description and the `## Smokes` splice (#3708). The golden cases are every
//! pr-body.sh call of `.conductor/tests/test-pr-body.sh` as of #3707 plus new ones (non-ASCII
//! text, a no-break space after a period, CRLF, object outputs, smoke and decision edge
//! cases, path and untested-claim variants), with the exact stdout and exit status the jq
//! version gave; and the update-pr-smokes.sh cases of `test-smoke-workflows.sh` plus new ones,
//! with the exact body file the awk version wrote.

use serde_json::{json, Value};

use super::*;

const GOLDEN: &str = include_str!("testdata/pr_body_golden.jsonl");
const SPLICE_GOLDEN: &str = include_str!("testdata/smokes_splice_golden.jsonl");
const VERIFICATION_SPLICE_GOLDEN: &str = include_str!("testdata/verification_splice_golden.jsonl");

#[test]
fn every_recorded_pr_body_output_is_reproduced_byte_for_byte() {
    let mut failures = Vec::new();
    let mut count = 0;
    for (n, line) in GOLDEN.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let case: Value = serde_json::from_str(line).expect("golden line is JSON");
        let name = case["case"].as_str().unwrap_or("?");
        let prior = case["prior_contexts"].as_str().expect("prior_contexts");
        let feedback = case["gate_feedback"]
            .as_str()
            .filter(|f| *f != "{{human_review.feedback}}");
        let section = Section::from_env_value(case["section"].as_str().unwrap_or(""));
        let want_exit = case["exit"].as_i64().expect("exit");
        let want_stderr = case["stderr_nonempty"].as_bool().expect("stderr_nonempty");
        let want = case["stdout"].as_str().expect("stdout");
        // The head the body is written for (#4022); absent means none.
        let head = case["head"].as_str();
        let got = pr_body_at(prior, feedback, section, head);
        let ok = match (&got, want_exit) {
            (Ok(Some(text)), 0) => format!("{text}\n") == want,
            (Ok(None), 0) => want.is_empty(),
            (Err(PrBodyError::Unusable), 1) => !want_stderr && want.is_empty(),
            (Err(PrBodyError::Parse(_)), code) => code != 0 && want_stderr && want.is_empty(),
            _ => false,
        };
        if !ok {
            failures.push(format!(
                "line {} ({name}):\n  want exit {want_exit} {want:?}\n  got  {got:?}",
                n + 1
            ));
        }
    }
    assert!(count >= 70, "expected the recorded cases, found {count}");
    assert!(
        failures.is_empty(),
        "{} of {count} golden cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn every_recorded_smokes_splice_is_reproduced_byte_for_byte() {
    let mut failures = Vec::new();
    let mut count = 0;
    for (n, line) in SPLICE_GOLDEN.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let case: Value = serde_json::from_str(line).expect("golden line is JSON");
        let name = case["case"].as_str().unwrap_or("?");
        let prior = case["prior_contexts"].as_str().expect("prior_contexts");
        let body = case["body"].as_str().expect("body");
        let want_section = case["section"].as_str().expect("section");
        let want = case["output"].as_str().expect("output");
        let section = pr_body(prior, None, Section::Smokes)
            .ok()
            .flatten()
            .unwrap_or_default();
        if section != want_section {
            failures.push(format!(
                "line {} ({name}): section\n  want {want_section:?}\n  got  {section:?}",
                n + 1
            ));
            continue;
        }
        let got = replace_smokes_section(body, &section);
        if got != want {
            failures.push(format!(
                "line {} ({name}):\n  want {want:?}\n  got  {got:?}",
                n + 1
            ));
        }
    }
    assert!(count >= 10, "expected the recorded cases, found {count}");
    assert!(
        failures.is_empty(),
        "{} of {count} golden cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// One prior_contexts entry, with `so` as its JSON-string structured output.
fn entry(step: &str, context: &str, so: Option<Value>) -> Value {
    let mut e = json!({"step": step, "iteration": 0, "context": context, "markers": []});
    if let Some(so) = so {
        e["structured_output"] = Value::String(so.to_string());
    }
    e
}

fn contexts(entries: &[Value]) -> String {
    Value::Array(entries.to_vec()).to_string()
}

fn plan(so: Value) -> Value {
    entry("plan", "x", Some(so))
}

fn verify_pass() -> Value {
    entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "cargo nextest -p conductor-core", "status": "pass", "summary": "12 tests run: 12 passed"},
            {"name": "cargo clippy", "status": "pass", "summary": ""},
            {"name": "cargo fmt", "status": "fail", "summary": "diff"}
        ]})),
    )
}

fn smokes_verify(run: &str) -> Value {
    entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [], "smokes": [
            {"workflow": "child", "reason": "changed", "status": "pass", "run_id": run},
            {"workflow": "parent", "reason": "calls child", "status": "fail", "run_id": "01BAD"},
            {"workflow": "ticket-to-pr", "reason": "calls parent", "status": "skip",
             "detail": "no value for required input ticket_id\nmore"}
        ]})),
    )
}

fn full(entries: &[Value], feedback: Option<&str>) -> String {
    pr_body(&contexts(entries), feedback, Section::Full)
        .expect("builds")
        .expect("has a body")
}

#[test]
fn a_full_body_has_every_section_in_order() {
    let p = plan(
        json!({"summary": "Plan summary.", "risks": ["A risk", "", 3],
        "decisions": [{"question": "Q?", "default": "D", "defers": "item"}]}),
    );
    let body = full(
        &[
            p,
            entry("implement", "Changed it.", None),
            verify_pass(),
            smokes_verify("01R"),
        ],
        Some(""),
    );
    assert_eq!(
        body,
        "## Summary\n\nPlan summary.\n\n## Implementation\n\nChanged it.\n\n## Decisions\n\n\
         The plan gate settled these before implementation:\n\n1. Q?\n   - Default: D\n   - Defers: item\n\n\
         Answer at the gate: kept the defaults.\n\nDeferred acceptance items: item\n\n\
         ## Verification\n\nPASS\n\n\
         ## Smokes\n\n`conductor workflow validate --dry-run` from this branch's worktree:\n\n\
         - `child` (changed): pass, run `01R`\n- `parent` (calls child): FAIL, run `01BAD`\n\
         - `ticket-to-pr` (calls parent): skipped, no value for required input ticket_id\n\n\
         ## Risks and open questions\n\n- A risk"
    );
}

#[test]
fn verification_lists_the_passing_checks_of_the_last_verify_with_output() {
    let body = full(&[plan(json!({"summary": "S."})), verify_pass()], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - cargo nextest -p conductor-core: 12 tests run: 12 passed\n- cargo clippy"
    );
}

#[test]
fn verification_lists_skipped_test_when_checks_after_the_passing_ones() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"},
            {"name": "test_when: ./ui.sh", "status": "skipped", "summary": "skipped: no change under ui/**"},
            {"name": "flaky tests", "status": "skipped", "summary": "not run: 60 tests changed (limit 50)"},
            {"name": "test_when: ./slow.sh", "status": "pass", "summary": "passed 3 of 3 runs"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - build: ok\n- test_when: ./slow.sh: passed 3 of 3 runs\n\
         - test_when: ./ui.sh: skipped: no change under ui/**"
    );
}

#[test]
fn verification_names_a_stage_skipped_because_its_files_still_hold() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"},
            {"name": "device: ./sim.sh", "status": "pass", "summary": "passed at 0123456789ab, files unchanged; ok"}
        ], "stages": [
            {"stage": "build", "status": "pass", "seconds": 3},
            {"stage": "device", "status": "pass", "seconds": 0,
             "note": "skipped: files unchanged since it passed at 0123456789ab",
             "passed_on": "0123456789abcdef0123456789abcdef01234567"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - build: ok\n- device: ./sim.sh: passed at 0123456789ab, files unchanged; ok\n\
         `verify-device` was skipped: its files haven't changed since it passed at \
         `0123456789abcdef0123456789abcdef01234567`."
    );
}

#[test]
fn verification_names_the_commit_a_deferred_device_stage_last_passed_at() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"},
            {"name": "device: ./sim.sh", "status": "skipped", "summary": "deferred: left for the end of the review; last passed at 0123456789ab"}
        ], "stages": [
            {"stage": "build", "status": "pass", "seconds": 3},
            {"stage": "device", "status": "deferred", "seconds": 0,
             "note": "deferred: left for the end of the review; last passed at 0123456789ab",
             "passed_on": "0123456789abcdef0123456789abcdef01234567"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - build: ok\n\
         `verify-device` was left for the end of the review: it last passed at \
         `0123456789abcdef0123456789abcdef01234567`."
    );
}

#[test]
fn verification_says_a_device_stage_left_to_the_base_branch_didnt_run_on_this_head() {
    let note = "the device suites didn't run on this head: they run on the base branch \
                release/x every 3 merges ([queue.branch_suites]), and they last passed for this \
                PR at 0123456789ab";
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"},
            {"name": "device: ./sim.sh", "status": "skipped", "summary": note}
        ], "stages": [
            {"stage": "build", "status": "pass", "seconds": 3},
            {"stage": "device", "status": "on_base", "seconds": 0, "note": note,
             "passed_on": "0123456789abcdef0123456789abcdef01234567"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        format!(
            "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was \
             opened:\n\n- build: ok\n`verify-device` was left to the base branch: {note}."
        )
    );
}

#[test]
fn verification_names_the_early_device_check_and_that_the_full_one_is_still_to_run() {
    let note = "early: ran the early check `./ui-test.sh --only-touched`; the full one \
                (`./ui-test.sh`) runs at approval";
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"},
            {"name": "test_when (early): ./ui-test.sh --only-touched", "status": "pass", "summary": "ok"}
        ], "stages": [
            {"stage": "build", "status": "pass", "seconds": 3},
            {"stage": "device", "status": "deferred", "seconds": 40, "note": note,
             "passed_on": "0123456789abcdef0123456789abcdef01234567"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - build: ok\n- test_when (early): ./ui-test.sh --only-touched: ok\n\
         `verify-device` ran only its early check, which isn't a pass of the stage: ran the \
         early check `./ui-test.sh --only-touched`; the full one (`./ui-test.sh`) runs at \
         approval."
    );
}

#[test]
fn verification_says_a_deferred_device_stage_has_not_passed_yet() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "checks": [
            {"name": "build", "status": "pass", "summary": "ok"}
        ], "stages": [
            {"stage": "build", "status": "pass", "seconds": 3},
            {"stage": "device", "status": "deferred", "seconds": 0,
             "note": "deferred: left for the end of the review; not passed yet on this branch"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - build: ok\n\
         `verify-device` was left for the end of the review: it hasn't passed on this branch yet."
    );
}

#[test]
fn verification_with_only_test_when_skips_prints_the_context_then_the_skips() {
    let v = entry(
        "verify",
        "PASS: no code or pipeline changes; checks skipped.",
        Some(json!({"passed": true, "checks": [
            {"name": "test_when: ./ui.sh", "status": "skipped", "summary": "skipped: no change under ui/**, a.sh"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(
        body,
        "## Summary\n\nS.\n\n## Verification\n\nPASS: no code or pipeline changes; checks skipped.\n\n\
         - test_when: ./ui.sh: skipped: no change under ui/**, a.sh"
    );

    // Other skipped checks alone leave the context as it was.
    let v = entry(
        "verify",
        "PASS: x.",
        Some(json!({"passed": true, "checks": [
            {"name": "flaky tests", "status": "skipped", "summary": "not run"}
        ]})),
    );
    let body = full(&[plan(json!({"summary": "S."})), v], None);
    assert_eq!(body, "## Summary\n\nS.\n\n## Verification\n\nPASS: x.");
}

#[test]
fn without_a_plan_the_implement_summary_is_the_summary() {
    let body = full(
        &[
            entry(
                "implement-ticket",
                "Fixed the crash. Nothing was built or tested here.",
                None,
            ),
            verify_pass(),
        ],
        None,
    );
    assert!(
        body.starts_with("## Summary\n\nFixed the crash.\n\n## Verification"),
        "{body}"
    );
    assert!(!body.contains("## Implementation"));
}

#[test]
fn nothing_to_write_is_empty_output_and_unusable_contexts_are_an_error() {
    assert_eq!(pr_body("[]", None, Section::Full), Ok(None));
    assert_eq!(
        pr_body(&contexts(&[verify_pass()]), None, Section::Full),
        Ok(None)
    );
    assert_eq!(
        pr_body(
            &contexts(&[entry(
                "implement",
                "Nothing was built or tested here.",
                None
            )]),
            None,
            Section::Full
        ),
        Ok(None)
    );
    assert_eq!(pr_body("", None, Section::Full), Err(PrBodyError::Unusable));
    assert_eq!(
        pr_body("  {{prior_contexts}}\n", None, Section::Full),
        Err(PrBodyError::Unusable)
    );
    assert!(matches!(
        pr_body("not json", None, Section::Full),
        Err(PrBodyError::Parse(_))
    ));
    assert!(matches!(
        pr_body("[1]", None, Section::Smokes),
        Err(PrBodyError::Parse(_))
    ));
}

#[test]
fn each_section_alone() {
    let ctx = contexts(&[
        plan(json!({"summary": "S.", "decisions": [{"question": "Q?"}]})),
        smokes_verify("01R"),
    ]);
    let smokes = pr_body(&ctx, None, Section::Smokes).unwrap().unwrap();
    assert!(
        smokes.starts_with("## Smokes\n\n`conductor workflow validate"),
        "{smokes}"
    );
    assert!(!smokes.contains("## Summary"));
    let decisions = pr_body(&ctx, Some(""), Section::Decisions)
        .unwrap()
        .unwrap();
    assert_eq!(
        decisions,
        "The plan gate settled these before implementation:\n\n1. Q?\n   - Default: none\n\n\
         Answer at the gate: kept the defaults."
    );
    assert_eq!(pr_body(&ctx, None, Section::Decisions), Ok(None));
    let no_smokes = contexts(&[verify_pass()]);
    assert_eq!(pr_body(&no_smokes, None, Section::Smokes), Ok(None));
}

#[test]
fn decisions_follow_the_gate() {
    let p = plan(json!({"summary": "S.", "decisions": [
        {"question": "Fix it here?", "default": "No", "defers": "x -> #9"},
        {"question": "Rename?", "default": "Keep"}
    ]}));
    let entries = [p, entry("implement", "Did.", None)];
    // The gate never ran.
    assert!(!full(&entries, None).contains("## Decisions"));
    // Defaults kept.
    let kept = full(&entries, Some("  "));
    assert!(kept
        .contains("Answer at the gate: kept the defaults.\n\nDeferred acceptance items: x -> #9"));
    // Feedback quoted, paths scrubbed.
    let fb = full(
        &entries,
        Some("Fix them here. See /Users/me/x/y.\nKeep {braces}."),
    );
    assert!(fb.contains("Answer at the gate:\n\n> Fix them here.\n> Keep {braces}.\n\nDefers (if the default was kept): x -> #9"), "{fb}");
    assert!(!fb.contains("kept the defaults"));
}

#[test]
fn smokes_list_pass_skip_fail_and_the_database_note() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "smokes": [
            {"workflow": "a", "status": "skip"},
            {"workflow": "b", "status": "weird"},
            {"workflow": "", "status": "pass"},
            "junk",
            {"workflow": "c", "status": "pass", "run_id": "R", "db_note": "a copy of the conductor database"}
        ]})),
    );
    assert_eq!(
        pr_body(&contexts(&[v]), None, Section::Smokes)
            .unwrap()
            .unwrap(),
        "## Smokes\n\n`conductor workflow validate --dry-run` from this branch's worktree:\n\n\
         - `a`: skipped, \n- `b`: FAIL\n- `c`: pass, run `R`\n\n\
         Run against a copy of the conductor database."
    );
}

#[test]
fn a_call_workflow_summary_entry_does_not_hide_verify() {
    let summary_entry = entry("verify", "Child workflow verify completed.", None);
    let body = full(
        &[
            plan(json!({"summary": "S."})),
            smokes_verify("01R"),
            summary_entry,
        ],
        None,
    );
    assert!(body.contains("## Smokes"), "{body}");
}

#[test]
fn untested_claims_are_dropped_and_behaviour_sentences_kept() {
    for s in [
        "Nothing was built or tested here.",
        "The tests were not run.",
        "Clippy hasn't been run.",
        "I didn't run any cargo commands.",
        "Not run: cargo build.",
        "Left it to the verify step.",
        "The new tests are uncompiled.",
        "NEVER BUILT.",
        "The café was not tested.",
        "It was not\u{a0}tested.",
    ] {
        assert!(untested(s), "{s}");
    }
    for s in [
        "The hook does not run on dry runs.",
        "The build step does not run on dry runs.",
        "Tests were added for the parser.",
        "It has not yet been compiled.",
        "The snot tested.",
        "Énot tested.",
        "notbuilt fine.",
    ] {
        assert!(!untested(s), "{s}");
    }
}

#[test]
fn local_paths_are_scrubbed_from_summary_and_implementation() {
    let body = full(
        &[
            plan(
                json!({"summary": "Adds X. Plan written to /Users/me/r/.git/worktrees/w/PLAN.md."}),
            ),
            entry(
                "implement",
                "Changed Y. Plan at '/home/me/r/x/'. See ~/.conductor/config.toml.",
                None,
            ),
        ],
        None,
    );
    assert_eq!(
        body,
        "## Summary\n\nAdds X.\n\n## Implementation\n\nChanged Y. See ~/.conductor/config.toml."
    );
}

#[test]
fn non_ascii_text_is_kept_intact() {
    let body = full(
        &[
            plan(
                json!({"summary": "Café — naïve 🚀.\u{a0}Plan at /Users/me/r/PLAN.md. Größe.", "risks": ["Ünïcode — ok"]}),
            ),
            entry(
                "implement",
                "\u{a0}Émoji 🎉 stays.\u{a0}Tests were not run.",
                None,
            ),
        ],
        None,
    );
    assert_eq!(
        body,
        "## Summary\n\nCafé — naïve 🚀. Größe.\n\n## Implementation\n\nÉmoji 🎉 stays.\n\n\
         ## Risks and open questions\n\n- Ünïcode — ok"
    );
}

const SECTION: &str = "## Smokes\n\n`conductor workflow validate --dry-run` from this branch's worktree:\n\n- `child` (changed): pass, run `01NEW`";

#[test]
fn replacing_smokes_leaves_the_other_sections_byte_identical() {
    let before = "## Summary\n\nCafé — s.\n\n## Smokes\n\n- `child` (changed): pass, run `01OLD`\n\n## Risks and open questions\n\n- r\n\nCloses #1";
    let after = replace_smokes_section(before, SECTION);
    assert_eq!(
        after,
        format!("## Summary\n\nCafé — s.\n\n{SECTION}\n\n## Risks and open questions\n\n- r\n\nCloses #1\n")
    );
    assert!(!after.contains("01OLD"));
}

#[test]
fn smokes_go_before_risks_else_before_a_trailing_closes_line_else_at_the_end() {
    assert_eq!(
        replace_smokes_section(
            "## Summary\n\ns\n\n## Risks and open questions\n\n- r\n\nFixes #2\n",
            SECTION
        ),
        format!("## Summary\n\ns\n\n{SECTION}\n\n## Risks and open questions\n\n- r\n\nFixes #2\n")
    );
    assert_eq!(
        replace_smokes_section("## Summary\n\ns\n\nCloses #3453", SECTION),
        format!("## Summary\n\ns\n\n{SECTION}\n\nCloses #3453\n")
    );
    assert_eq!(
        replace_smokes_section("## Summary\n\ns", SECTION),
        format!("## Summary\n\ns\n\n{SECTION}\n")
    );
    // A Closes line that isn't the last line doesn't count, nor does a lowercase one.
    assert_eq!(
        replace_smokes_section("## Summary\n\ncloses #1", SECTION),
        format!("## Summary\n\ncloses #1\n\n{SECTION}\n")
    );
}

#[test]
fn an_update_after_a_push_swaps_the_old_smokes_for_the_new() {
    let first = pr_body(
        &contexts(&[smokes_verify("01FIRST")]),
        None,
        Section::Smokes,
    )
    .unwrap()
    .unwrap();
    let body = replace_smokes_section(
        "## Summary\n\ns\n\n## Risks and open questions\n\n- r\n\nCloses #1",
        &first,
    );
    let second = pr_body(
        &contexts(&[smokes_verify("01SECOND")]),
        None,
        Section::Smokes,
    )
    .unwrap()
    .unwrap();
    let updated = replace_smokes_section(&body, &second);
    assert!(updated.contains("run `01SECOND`"));
    assert!(!updated.contains("01FIRST"));
    assert_eq!(updated.matches("## Smokes").count(), 1);
    assert!(updated.ends_with("\n\nCloses #1\n"), "{updated}");
    // Running it again changes nothing.
    assert_eq!(replace_smokes_section(&updated, &second), updated);
}

// --- replace_section: the `## Removed or changed tests` section (#3986) ------------------

const REMOVED: &str = "## Removed or changed tests\n\nlead\n\n- Removed: `a.rs`: `old_test`";

#[test]
fn a_removed_tests_section_is_inserted_before_risks_else_before_closes_else_at_the_end() {
    assert_eq!(
        replace_section(
            "## Summary\n\ns\n\n## Risks and open questions\n\n- r\n\nCloses #2\n",
            REMOVED_TESTS_HEADING,
            REMOVED
        ),
        format!(
            "## Summary\n\ns\n\n{REMOVED}\n\n## Risks and open questions\n\n- r\n\nCloses #2\n"
        )
    );
    assert_eq!(
        replace_section(
            "## Summary\n\ns\n\nCloses #7",
            REMOVED_TESTS_HEADING,
            REMOVED
        ),
        format!("## Summary\n\ns\n\n{REMOVED}\n\nCloses #7\n")
    );
    assert_eq!(
        replace_section("## Summary\n\ns", REMOVED_TESTS_HEADING, REMOVED),
        format!("## Summary\n\ns\n\n{REMOVED}\n")
    );
}

#[test]
fn a_removed_tests_section_is_replaced_in_place_and_leaves_smokes_alone() {
    let before = format!(
        "## Summary\n\ns\n\n## Removed or changed tests\n\nold lead\n\n- Removed: `x.rs`: `gone`\n\n\
         {SECTION}\n\n## Risks and open questions\n\n- r"
    );
    let after = replace_section(&before, REMOVED_TESTS_HEADING, REMOVED);
    assert!(!after.contains("`gone`"), "{after}");
    assert_eq!(after.matches(REMOVED_TESTS_HEADING).count(), 1);
    assert!(after.contains(SECTION), "{after}");
    // Running it again changes nothing.
    assert_eq!(
        replace_section(&after, REMOVED_TESTS_HEADING, REMOVED),
        after
    );
}

#[test]
fn an_empty_removed_tests_section_removes_the_old_one() {
    assert_eq!(
        replace_section(
            &format!("## Summary\n\ns\n\n{REMOVED}\n\n## Risks and open questions\n\n- r\n"),
            REMOVED_TESTS_HEADING,
            ""
        ),
        "## Summary\n\ns\n\n## Risks and open questions\n\n- r\n"
    );
    assert_eq!(
        replace_section(
            &format!("## Summary\n\ns\n\n{REMOVED}\n"),
            REMOVED_TESTS_HEADING,
            "\n"
        ),
        "## Summary\n\ns\n"
    );
    // Without a section, an empty one leaves the body as it was.
    assert_eq!(
        replace_section("## Summary\n\ns\n\nCloses #1", REMOVED_TESTS_HEADING, ""),
        "## Summary\n\ns\n\nCloses #1\n"
    );
}

#[test]
fn replacing_or_removing_the_section_keeps_a_trailing_closes_line() {
    let before = format!("## Summary\n\ns\n\n{REMOVED}\n\nCloses #7\n");
    assert_eq!(
        replace_section(&before, REMOVED_TESTS_HEADING, REMOVED),
        before
    );
    assert_eq!(
        replace_section(&before, REMOVED_TESTS_HEADING, ""),
        "## Summary\n\ns\n\nCloses #7\n"
    );
}

#[test]
fn the_removed_tests_section_is_never_built_from_prior_contexts() {
    assert_eq!(
        pr_body(
            &contexts(&[smokes_verify("01X")]),
            None,
            Section::RemovedTests
        )
        .unwrap(),
        None
    );
}

// --- The commit verify tested (#4022) ----------------------------------------------------

const TESTED: &str = "0123456789abcdef0123456789abcdef01234567";
const LATER: &str = "89abcdef0123456789abcdef0123456789abcdef";

#[test]
fn every_recorded_verification_splice_is_reproduced_byte_for_byte() {
    let mut failures = Vec::new();
    let mut count = 0;
    for (n, line) in VERIFICATION_SPLICE_GOLDEN.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        count += 1;
        let case: Value = serde_json::from_str(line).expect("golden line is JSON");
        let name = case["case"].as_str().unwrap_or("?");
        let body = case["body"].as_str().expect("body");
        let section = case["section"].as_str().expect("section");
        let want = case["output"].as_str().expect("output");
        let got = replace_verification_section(body, section);
        if got != want {
            failures.push(format!(
                "line {} ({name}):\n  want {want:?}\n  got  {got:?}",
                n + 1
            ));
        }
    }
    assert!(count >= 9, "expected the recorded cases, found {count}");
    assert!(
        failures.is_empty(),
        "{} of {count} golden cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn verify_tested(sha: &str) -> Value {
    entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "tested_sha": sha, "checks": [
            {"name": "cargo nextest -p conductor-core", "status": "pass", "summary": "3 passed"},
            {"name": "cargo clippy --workspace", "status": "pass", "summary": ""},
            {"name": "test_when: odd>name", "status": "pass", "summary": ""},
            {"name": "test_when: ui-tests", "status": "skipped", "summary": "skipped: no change"}
        ]})),
    )
}

fn verification_at(entries: &[Value], head: Option<&str>) -> String {
    pr_body_at(&contexts(entries), None, Section::Verification, head)
        .expect("builds")
        .expect("has a section")
}

#[test]
fn the_tested_commit_is_named_and_recorded_in_comments() {
    let v = verification_at(&[verify_tested(TESTED)], None);
    assert!(
        v.starts_with(&format!(
            "{VERIFICATION_HEADING}\n\nThe verify step passed at `{TESTED}`:\n\n"
        )),
        "{v}"
    );
    assert!(
        v.contains(&format!("<!-- conductor:verified-sha {TESTED} -->")),
        "{v}"
    );
    assert!(!v.contains("Commits followed it"), "{v}");
    // Only the passing checks, with `>` and `--` escaped so the comment can't end early.
    let passed = v
        .lines()
        .find_map(|l| l.strip_prefix("<!-- conductor:verified-passed "))
        .and_then(|l| l.strip_suffix(" -->"))
        .expect("passed comment");
    assert!(!passed.contains("--") && !passed.contains('>'), "{passed}");
    let names: Vec<String> = serde_json::from_str(passed).expect("passed list is JSON");
    assert_eq!(
        names,
        [
            "cargo nextest -p conductor-core",
            "cargo clippy --workspace",
            "test_when: odd>name"
        ]
    );
}

#[test]
fn passed_checks_show_their_time_and_the_passed_names_stay_bare() {
    let v = entry(
        "verify",
        "PASS",
        Some(json!({"passed": true, "tested_sha": TESTED, "checks": [
            {"name": "cargo build", "status": "pass", "summary": "ok", "seconds": 82},
            {"name": "cargo fmt", "status": "pass", "summary": "", "seconds": 2},
            {"name": "cargo clippy -p x", "status": "pass", "summary": "no warnings"},
            {"name": "test_when: ui-tests", "status": "skipped", "summary": "skipped: no change", "seconds": 0}
        ]})),
    );
    let out = verification_at(&[v], None);
    assert!(
        out.contains(
            "- cargo build (82 s): ok\n- cargo fmt (2 s)\n- cargo clippy -p x: no warnings\n\
             - test_when: ui-tests: skipped: no change"
        ),
        "{out}"
    );
    let passed = out
        .lines()
        .find_map(|l| l.strip_prefix("<!-- conductor:verified-passed "))
        .and_then(|l| l.strip_suffix(" -->"))
        .expect("passed comment");
    let names: Vec<String> = serde_json::from_str(passed).expect("passed list is JSON");
    assert_eq!(names, ["cargo build", "cargo fmt", "cargo clippy -p x"]);
}

#[test]
fn a_head_other_than_the_tested_commit_is_flagged() {
    let same = verification_at(&[verify_tested(TESTED)], Some(TESTED));
    assert!(!same.contains("Commits followed it"), "{same}");
    let later = verification_at(&[verify_tested(TESTED)], Some(LATER));
    assert!(
        later.contains(&format!(
            "Commits followed it: `{LATER}`, the head this section was written for, was not \
             verified."
        )),
        "{later}"
    );
    // The record still names the tested commit.
    assert!(later.contains(&format!("<!-- conductor:verified-sha {TESTED} -->")));
    assert_eq!(
        verification_at(&[verify_tested(TESTED)], Some("")),
        verification_at(&[verify_tested(TESTED)], None)
    );
}

#[test]
fn the_latest_verify_wins_after_a_review_round() {
    let v = verification_at(&[verify_tested(LATER), verify_tested(TESTED)], Some(TESTED));
    assert!(v.contains(&format!("passed at `{TESTED}`")), "{v}");
    assert!(!v.contains(LATER), "{v}");
}

#[test]
fn without_a_tested_commit_the_section_is_what_it_was() {
    let without = pr_body_at(
        &contexts(&[verify_pass()]),
        None,
        Section::Verification,
        Some(LATER),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        without,
        "## Verification\n\nThe verify step passed before this PR was opened:\n\n\
         - cargo nextest -p conductor-core: 12 tests run: 12 passed\n- cargo clippy"
    );
    let full_with_head = pr_body_at(
        &contexts(&[plan(json!({"summary": "S."})), verify_pass()]),
        None,
        Section::Full,
        Some(LATER),
    )
    .unwrap();
    let full_without = pr_body(
        &contexts(&[plan(json!({"summary": "S."})), verify_pass()]),
        None,
        Section::Full,
    )
    .unwrap();
    assert_eq!(full_with_head, full_without);
}

#[test]
fn the_verification_section_is_read_from_the_env_value() {
    assert_eq!(
        Section::from_env_value("verification"),
        Section::Verification
    );
}

#[test]
fn a_refresh_swaps_the_old_record_and_leaves_smokes_alone() {
    let first = verification_at(&[verify_tested(LATER)], None);
    let body = format!(
        "## Summary\n\ns\n\n{first}\n\n{SECTION}\n\n## Risks and open questions\n\n- r\n\nCloses #1"
    );
    let second = verification_at(&[verify_tested(TESTED)], Some(TESTED));
    let updated = replace_verification_section(&body, &second);
    assert!(updated.contains(&second), "{updated}");
    assert!(!updated.contains(LATER), "{updated}");
    assert_eq!(updated.matches(VERIFICATION_HEADING).count(), 1);
    assert!(
        updated.contains(&format!("{second}\n\n{SECTION}")),
        "{updated}"
    );
    assert!(updated.ends_with("\n\nCloses #1\n"), "{updated}");
    assert_eq!(replace_verification_section(&updated, &second), updated);
    // An empty section never removes the record.
    assert_eq!(replace_verification_section(&updated, ""), updated);
}

/// verify.wf's stage loop (#4115): the stage entries before the `verify` summary don't change
/// `## Verification`, which reads the summary as it read the single verify.
#[test]
fn a_staged_verify_gives_the_verification_of_one_verify_with_the_same_result() {
    let p = plan(json!({"summary": "S."}));
    let stage = |name: &str| {
        entry(
            &format!("verify-{name}"),
            "PASS: stage",
            Some(json!({"passed": true, "stage": name, "checks": [
                {"name": format!("{name} check"), "status": "pass", "summary": "ok"}
            ]})),
        )
    };
    let legacy = full(&[p.clone(), verify_pass()], None);
    let staged = full(
        &[
            p,
            stage("build"),
            stage("lint"),
            stage("test"),
            stage("device"),
            verify_pass(),
            entry("verify", "Sub-workflow 'verify' completed", None),
        ],
        None,
    );
    assert_eq!(staged, legacy);
}

// --- A quick check and CI at the approval (#4367) ------------------------------------------

fn quick_check(sha: &str, passed: bool, checks: Value) -> Value {
    entry(
        "quick-check",
        "x",
        Some(json!({"mode": "quick", "passed": passed, "head": sha, "checks": checks})),
    )
}

fn clippy_passed() -> Value {
    json!([{"name": "cargo clippy", "status": "pass", "summary": ""}])
}

/// `approval-checks`, whose evidence is a JSON string in its output, as the script emits it.
fn approval(sha: &str, markers: Value) -> Value {
    entry(
        "approval-checks",
        "x",
        Some(json!({
            "markers": markers,
            "checks_report": "| check | result |",
            "checks_evidence": json!({"head": sha}).to_string(),
        })),
    )
}

#[test]
fn a_quick_check_after_verify_gives_the_section_and_no_verify_record() {
    let entries = [
        verify_tested(LATER),
        quick_check(TESTED, true, clippy_passed()),
    ];
    assert_eq!(
        verification_at(&entries, Some(TESTED)),
        format!(
            "{VERIFICATION_HEADING}\n\nThe quick check after the last review fix passed at \
             `{TESTED}`. CI runs the full tests.\n\n- cargo clippy\n\n\
             <!-- conductor:quick-check {TESTED} -->"
        )
    );
    let later = verification_at(&entries, Some(LATER));
    assert!(
        later.contains(&format!("Commits followed it: `{LATER}`")),
        "{later}"
    );
    assert!(!later.contains("conductor:verified-"), "{later}");
}

#[test]
fn a_quick_check_of_documents_says_that_no_check_ran() {
    let v = verification_at(&[quick_check(TESTED, true, json!([]))], None);
    assert!(
        v.contains(&format!(
            "changed only documents, so no check ran at `{TESTED}`"
        )),
        "{v}"
    );
}

#[test]
fn a_verify_after_a_quick_check_or_a_failed_quick_check_leaves_verify_s_record() {
    let verify = verify_tested(TESTED);
    let alone = verification_at(std::slice::from_ref(&verify), Some(TESTED));
    let quick = quick_check(LATER, true, clippy_passed());
    assert_eq!(
        verification_at(&[quick, verify.clone()], Some(TESTED)),
        alone
    );
    let failed = quick_check(LATER, false, clippy_passed());
    assert_eq!(verification_at(&[verify, failed], Some(TESTED)), alone);
}

#[test]
fn the_approval_shows_what_ran_where_and_the_device_stage() {
    let quick = quick_check(TESTED, true, clippy_passed());
    let approved = approval(TESTED, json!([]));
    let v = verification_at(&[quick.clone(), approved.clone()], Some(TESTED));
    assert_eq!(
        v,
        format!(
            "{VERIFICATION_HEADING}\n\nCI's required checks passed on the approved commit \
             `{TESTED}`. What ran where:\n\n| check | result |\n\n\
             <!-- conductor:quick-check {TESTED} -->"
        )
    );
    let device = entry("verify-device", "PASS", Some(json!({"passed": true})));
    let v = verification_at(&[quick.clone(), approved, device], Some(TESTED));
    assert!(v.contains("`verify-device` passed on it too"), "{v}");
    // Failed checks say nothing about the commit: the quick check stays.
    let failed = approval(TESTED, json!(["suites_failed"]));
    let v = verification_at(&[quick, failed], Some(TESTED));
    assert!(v.contains("The quick check after"), "{v}");
}

/// The split checks at the approval (#4617): when CI left nothing to run, the wait step
/// `wait-for-approval-results` ends the checks with the same report, and the section is written
/// from its entry as it was from the unsplit `approval-checks`.
#[test]
fn the_approval_section_comes_from_the_wait_step_when_nothing_was_left() {
    let quick = quick_check(TESTED, true, clippy_passed());
    let unsplit = verification_at(&[quick.clone(), approval(TESTED, json!([]))], Some(TESTED));
    let mut waited = approval(TESTED, json!([]));
    waited["step"] = json!("wait-for-approval-results");
    let device = entry("verify-device", "PASS", Some(json!({"passed": true})));
    assert_eq!(
        verification_at(&[quick.clone(), waited.clone()], Some(TESTED)),
        unsplit
    );
    let v = verification_at(&[quick, waited, device], Some(TESTED));
    assert!(v.contains("`verify-device` passed on it too"), "{v}");
}

/// After a hand-over (`checks_left`) the wait step's entry has no report, and the section is the
/// checks step's, the same as the unsplit step's.
#[test]
fn the_approval_section_comes_from_the_checks_step_after_a_hand_over() {
    let quick = quick_check(TESTED, true, clippy_passed());
    let unsplit = verification_at(&[quick.clone(), approval(TESTED, json!([]))], Some(TESTED));
    let hand_over = entry(
        "wait-for-approval-results",
        "x",
        Some(json!({
            "markers": ["checks_left"],
            "checks_report": "",
            "checks_evidence": "",
            "ci_evidence": json!({"head": TESTED}).to_string(),
        })),
    );
    let split = [
        quick.clone(),
        hand_over.clone(),
        approval(TESTED, json!([])),
    ];
    assert_eq!(verification_at(&split, Some(TESTED)), unsplit);
    // A hand-over whose checks failed says nothing about the commit: the quick check stays.
    let failed = [quick, hand_over, approval(TESTED, json!(["suites_failed"]))];
    let v = verification_at(&failed, Some(TESTED));
    assert!(v.contains("The quick check after"), "{v}");
}
