//! The reason of a queue item whose run failed because verify reported failing checks (#4513):
//! the first failed check's name, how many more failed, and that check's first error line, not
//! the end of the report.
//!
//! The checks come from verify's structured result (`{passed, checks: [{name, status, summary,
//! seconds}], context}`, `pipeline/verify_run/result.rs`). Its `context` holds one block per
//! failed check, `[<name> (<n> s)] <summary>` and the check's output, cut to `context_chars`
//! characters, then `PASS: <names>.`. When a check's block was cut away, its summary stands in.

use rusqlite::Connection;
use serde_json::Value;

use super::base_check::first_error_line;
use crate::text_util::truncate_str;

/// The longest reason of a failed check, in bytes. It keeps the start.
pub(super) const REASON_MAX: usize = 300;

/// The longest error line in the reason, in bytes, so one line doesn't fill it.
const ERROR_LINE_MAX: usize = 160;

/// The reason for a failed verify result `output`: `<check> failed[ (+N more)]: <its first error
/// line>`, then more lines of that check while there is room, on one line of at most
/// [`REASON_MAX`] bytes. `None` when `output` isn't a failed verify result with a failed check.
pub(super) fn check_failure_reason(output: &Value) -> Option<String> {
    if output.get("passed").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let failed: Vec<&Value> = output
        .get("checks")?
        .as_array()?
        .iter()
        .filter(|c| {
            matches!(
                c.get("status").and_then(Value::as_str),
                Some("fail" | "failed")
            )
        })
        .collect();
    let names: Vec<&str> = failed
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    let first = *names.first()?;
    let summary = failed[0]
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    let context = output.get("context").and_then(Value::as_str).unwrap_or("");

    // The check's lines without its header, or its summary when the block isn't there.
    let lines: Vec<&str> = match check_block(context, &names) {
        Some(block) => {
            let mut lines = block.lines();
            let header = lines.next().unwrap_or("");
            let rest: Vec<&str> = lines.collect();
            if rest.iter().any(|l| !l.trim().is_empty()) {
                rest
            } else {
                vec![header.split_once("] ").map_or(summary, |(_, s)| s)]
            }
        }
        None => summary.lines().collect(),
    };

    let at = lines
        .iter()
        .position(|l| first_error_line(l).is_some())
        .or_else(|| lines.iter().rposition(|l| !l.trim().is_empty()));
    let more = match names.len() - 1 {
        0 => String::new(),
        n => format!(" (+{n} more)"),
    };
    let mut reason = format!("{first} failed{more}");
    if let Some(at) = at {
        let line = truncate_str(lines[at].trim(), ERROR_LINE_MAX);
        reason.push_str(": ");
        reason.push_str(line);
        for next in lines[at + 1..].iter().map(|l| l.trim()) {
            if reason.len() >= REASON_MAX {
                break;
            }
            if !next.is_empty() {
                reason.push_str("; ");
                reason.push_str(next);
            }
        }
    }
    let reason: String = reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    Some(truncate_str(&reason, REASON_MAX).to_string())
}

/// The block of failed check `names[0]` in `context`: from its header line to the header of
/// another failed check, or to the `PASS:` line. Only the failed checks' own headers split it, so a
/// line of its output that starts with `[` doesn't.
fn check_block<'a>(context: &'a str, names: &[&str]) -> Option<&'a str> {
    let start = header_at(context, names[0], 0)?;
    let after = start + 1;
    let end = names[1..]
        .iter()
        .filter_map(|name| header_at(context, name, after))
        .chain(context[after..].rfind("\nPASS: ").map(|i| after + i))
        .min()
        .unwrap_or(context.len());
    Some(&context[start..end])
}

/// Where the header `[<name> (<n> s)]` of check `name` starts in `context`, at or after `from`.
fn header_at(context: &str, name: &str, from: usize) -> Option<usize> {
    let open = format!("[{name} (");
    let mut at = from;
    while let Some(i) = context[at..].find(&open) {
        let start = at + i;
        let at_line_start = start == 0 || context[..start].ends_with('\n');
        let rest = &context[start + open.len()..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if at_line_start && digits > 0 && rest[digits..].starts_with(" s)]") {
            return Some(start);
        }
        at = start + open.len();
    }
    None
}

/// `text` parsed as a verify result: an object with a boolean `passed` and a `checks` array.
fn verify_result(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text).ok()?;
    (value.get("passed")?.is_boolean() && value.get("checks")?.is_array()).then_some(value)
}

/// The failed verify result of failed run `run_id`: the deepest failed step's own structured
/// output when it is one, else the newest verify result of that step's workflow run, when that
/// one failed. `None` when there is none, which leaves the reason as it was.
pub(super) fn verify_output_of_failed_run(conn: &Connection, run_id: &str) -> Option<Value> {
    let failed = |v: &Value| v.get("passed").and_then(Value::as_bool) == Some(false);
    let (step, _) = crate::workflow::deepest_failed_step(conn, run_id, 0)?;
    if let Some(own) = step.structured_output.as_deref().and_then(verify_result) {
        return failed(&own).then_some(own);
    }
    crate::workflow::manager::queries::get_workflow_steps(conn, &step.workflow_run_id)
        .ok()?
        .into_iter()
        .filter_map(|s| {
            let value = s.structured_output.as_deref().and_then(verify_result)?;
            Some(((s.position, s.started_at, s.id), value))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, value)| value)
        .filter(failed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A failed check for [`verify_output`]: name, summary and its output under the header.
    pub(crate) struct Fail<'a> {
        pub name: &'a str,
        pub summary: &'a str,
        pub detail: &'a str,
    }

    /// A verify result as `Recorder::result` prints it, with `fails` failed and `passes` passed.
    pub(crate) fn verify_output(fails: &[Fail], passes: &[&str]) -> Value {
        let mut context = String::from("FAIL:");
        let mut checks = Vec::new();
        for f in fails {
            context.push_str(&format!("\n[{} (98 s)] {}", f.name, f.summary));
            if !f.detail.is_empty() {
                context.push('\n');
                context.push_str(f.detail);
            }
            checks.push(serde_json::json!({
                "name": f.name, "status": "fail", "summary": f.summary, "seconds": 98
            }));
        }
        for p in passes {
            checks.push(serde_json::json!({
                "name": p, "status": "pass", "summary": "ok", "seconds": 1
            }));
        }
        if !passes.is_empty() {
            context.push_str(&format!("\nPASS: {}.", passes.join(", ")));
        }
        serde_json::json!({
            "markers": ["has_failures"],
            "context": context,
            "passed": false,
            "checks": checks,
            "failures": fails.iter().map(|f| f.name).collect::<Vec<_>>(),
            "failure_count": fails.len(),
            "stage": "all",
        })
    }

    pub(crate) const QUERY_PLANS: &str = "test_when: scripts/check-query-plans.sh";

    pub(crate) const PLAN_ERROR: &str =
        "error: query plan: INSERT INTO workflow_run_steps_new (\"id\", \"workflow_run_id\", \
         \"step_name\") uses a full scan";

    /// The ticket's report: the check's command lines, then `noise_before` lines of noise, the
    /// error, and more noise while it is 5,200 characters or less.
    pub(crate) fn query_plans_detail(noise_before: usize) -> String {
        let mut detail = String::from(
            "Command: scripts/check-query-plans.sh\nFailing tests: not recognised in the output\n",
        );
        let noise = |i: usize| format!("  \"trigger\", \"started_at\", \"ended_at\", {i}\n");
        for i in 0..noise_before {
            detail.push_str(&noise(i));
        }
        detail.push_str(PLAN_ERROR);
        detail.push('\n');
        let mut i = noise_before;
        while detail.len() <= 5_200 {
            detail.push_str(&noise(i));
            i += 1;
        }
        detail
    }

    fn reason_of(fails: &[Fail], passes: &[&str]) -> String {
        check_failure_reason(&verify_output(fails, passes)).expect("a failed check")
    }

    #[test]
    fn a_long_report_with_the_error_near_the_start_gives_the_check_and_that_error() {
        let detail = query_plans_detail(0);
        let reason = reason_of(
            &[Fail {
                name: QUERY_PLANS,
                summary: "exited 1",
                detail: &detail,
            }],
            &["fmt", "clippy"],
        );
        assert!(detail.len() > 5_000);
        assert!(
            reason.starts_with(&format!("{QUERY_PLANS} failed: {PLAN_ERROR}")),
            "{reason}"
        );
        assert!(reason.len() <= REASON_MAX, "{}", reason.len());
        assert!(!reason.contains('\n'), "{reason}");
    }

    #[test]
    fn a_long_report_with_the_error_near_the_end_gives_the_check_and_that_error() {
        // More than 5,000 characters before the error, inside verify's 6,000-character context.
        let detail = query_plans_detail(120);
        let error_at = detail.find(PLAN_ERROR).unwrap();
        assert!(error_at > 5_000 && detail.len() < 6_000, "{error_at}");
        let reason = reason_of(
            &[Fail {
                name: QUERY_PLANS,
                summary: "exited 1",
                detail: &detail,
            }],
            &["fmt"],
        );
        assert!(
            reason.starts_with(&format!("{QUERY_PLANS} failed: {PLAN_ERROR}")),
            "{reason}"
        );
        assert!(reason.len() <= REASON_MAX, "{}", reason.len());
    }

    #[test]
    fn a_report_without_an_error_line_gives_the_check_and_its_last_line_that_isnt_blank() {
        let mut detail = String::new();
        for i in 0..200 {
            detail.push_str(&format!("test case_{i} ... ok\n"));
        }
        detail.push_str("test result: FAILED. 199 passed; 1 failed\n\n   \n");
        let reason = reason_of(
            &[Fail {
                name: "test",
                summary: "exited 101",
                detail: &detail,
            }],
            &["fmt"],
        );
        assert_eq!(
            reason,
            "test failed: test result: FAILED. 199 passed; 1 failed"
        );
    }

    #[test]
    fn a_block_with_only_its_header_gives_the_checks_summary() {
        let reason = reason_of(
            &[Fail {
                name: "fmt",
                summary: "exited 1",
                detail: "",
            }],
            &["clippy"],
        );
        assert_eq!(reason, "fmt failed: exited 1");
    }

    #[test]
    fn a_long_error_line_is_cut_to_160_bytes() {
        // `é` straddles byte 160, so the cut falls back to the char boundary before it.
        let long = format!("error: {}é{}", "x".repeat(152), "y".repeat(1_700 - 161));
        assert!(long.len() >= 1_700, "{}", long.len());
        assert!(!long.is_char_boundary(160));
        let detail = query_plans_detail(0).replace(PLAN_ERROR, &long);
        let reason = reason_of(
            &[Fail {
                name: QUERY_PLANS,
                summary: "exited 1",
                detail: &detail,
            }],
            &[],
        );
        let cut = format!("error: {}", "x".repeat(152));
        assert_eq!(cut.len(), 159);
        let head = format!("{QUERY_PLANS} failed: {cut}");
        assert!(reason.starts_with(&head), "{reason}");
        // The error line stops there: what follows is the next line, or nothing.
        let after = &reason[head.len()..];
        assert!(after.is_empty() || after.starts_with("; "), "{after}");
        assert!(!reason.contains('é'), "{reason}");
        assert!(reason.len() <= REASON_MAX, "{}", reason.len());
    }

    #[test]
    fn two_failed_checks_give_the_first_and_one_more() {
        let reason = reason_of(
            &[
                Fail {
                    name: "clippy",
                    summary: "exited 101",
                    detail: "    Checking a\nerror[E0308]: mismatched types\n --> src/lib.rs:3:5",
                },
                Fail {
                    name: "test",
                    summary: "exited 101",
                    detail: "error: test failed, to rerun pass `--lib`",
                },
            ],
            &["fmt"],
        );
        assert!(
            reason.starts_with("clippy failed (+1 more): error[E0308]: mismatched types"),
            "{reason}"
        );
        assert!(
            !reason.contains("rerun"),
            "the next check's block: {reason}"
        );
        assert!(!reason.contains("PASS"), "{reason}");
    }

    #[test]
    fn a_line_of_the_output_that_looks_like_another_header_doesnt_end_the_block() {
        let reason = reason_of(
            &[Fail {
                name: "test",
                summary: "exited 1",
                detail: "[fmt (3 s)] not a header of a failed check\nerror: boom",
            }],
            &["fmt"],
        );
        assert!(reason.starts_with("test failed: error: boom"), "{reason}");
    }

    #[test]
    fn a_check_cut_away_from_the_context_gives_its_summary() {
        let mut output = verify_output(
            &[Fail {
                name: "test",
                summary: "error: 3 tests failed",
                detail: "",
            }],
            &[],
        );
        output["context"] = Value::from("FAIL:\n[clippy (2 s)] cut here");
        assert_eq!(
            check_failure_reason(&output).unwrap(),
            "test failed: error: 3 tests failed"
        );
    }

    #[test]
    fn an_output_that_isnt_a_failed_verify_result_gives_none() {
        let markers = serde_json::json!({"markers": [], "context": "error: something"});
        assert_eq!(check_failure_reason(&markers), None);
        let mut passed = verify_output(&[], &["fmt"]);
        passed["passed"] = Value::from(true);
        assert_eq!(check_failure_reason(&passed), None);
        let no_failed_check = verify_output(&[], &["fmt"]);
        assert_eq!(check_failure_reason(&no_failed_check), None);
    }
}
