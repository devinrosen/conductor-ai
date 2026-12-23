//! The caller values passed to a non-review hook (#3620), behind
//! `conductor pipeline hook-context` (#3707).
//!
//! `.conductor/scripts/hook-context.sh` runs right before each non-review hook call in
//! ticket-to-pr, iterate-pr and quick-fix-pr. It resolves the PR number and URL (gh) and the
//! head SHA (git) and calls this for the rest: [`hook_context`] is a pure function of those and
//! the engine's `prior_contexts`. Every field is a string, "" when the value isn't known.
//!
//! Reviews in a called iterate-pr (#3681): the engine passes a child workflow's own steps up to
//! its parent, one level only, followed by the call's summary entry (step = the workflow name,
//! no structured output). review-pr's review-aggregator is two levels below ticket-to-pr, so
//! ticket-to-pr never sees it. iterate-pr's final hook-context, one level down, already holds
//! that call's review values, so for each `iterate-pr` summary entry the last hook-context with
//! structured output since the previous `iterate-pr` entry counts, when its
//! `hook_review_verdict` is non-empty. The verdict, blocking count and summary come from
//! whichever is later in prior_contexts, the last direct review-aggregator or the last such
//! nested result; the rounds are the direct aggregators plus every nested `hook_review_rounds`,
//! so the two iterate-pr calls of auto_merge add up. Without an `iterate-pr` entry (inside
//! iterate-pr or quick-fix-pr themselves) hook-context entries are ignored, so in-loop values
//! are never counted twice.

use serde::Serialize;
use serde_json::Value;

use super::review_state::model::{
    alt, has_marker, iter_values, parse_prior_contexts, to_jq_json, tonumber, tostring, Object,
    PriorContextEntry,
};

/// The ticket run's step that pushes the branch and opens the PR. The queue ranks a ticket run
/// whose step of this name completed as one in review (#4227).
pub const PUSH_AND_PR_STEP: &str = "push-and-pr";

/// The step's output: no markers, a one-line context and the eleven hook_* strings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HookContext {
    pub markers: Vec<String>,
    pub context: String,
    pub hook_pr_number: String,
    pub hook_pr_url: String,
    pub hook_head_sha: String,
    /// `passed` or `failed` (the last verify with structured output).
    pub hook_verify_result: String,
    pub hook_verify_failures: String,
    pub hook_verify_runs: String,
    /// `approved` or `changes_requested`.
    pub hook_review_verdict: String,
    pub hook_review_rounds: String,
    pub hook_review_blocking: String,
    pub hook_review_summary: String,
    /// "true" when the last push-and-pr step created the PR (its pr_created marker), "false"
    /// when it found the PR open or had no changes, "" when no push-and-pr ran (#3629).
    pub hook_pr_created: String,
}

/// The values the shell resolves: gh and git lookups stay in hook-context.sh.
#[derive(Debug, Clone, Default)]
pub struct HookInputs {
    pub pr_number: String,
    pub pr_url: String,
    pub head_sha: String,
}

/// The output of `conductor pipeline hook-context --format json`: one line of JSON. Prior
/// contexts that aren't a JSON array count as `[]`. An error (a value of a type the values
/// can't be read from) is the caller's cue to pass empty values.
pub fn hook_context_json(prior_contexts: &str, inputs: &HookInputs) -> Result<String, String> {
    let entries = parse_prior_contexts(prior_contexts).unwrap_or_default();
    hook_context(&entries, inputs).map(|h| to_jq_json(&h))
}

/// A review result, direct or nested, at its index in prior_contexts.
struct Review {
    idx: usize,
    verdict: String,
    blocking: String,
    summary: String,
}

/// `if . == null then "" else tostring end`.
fn str_of(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => tostring(v),
    }
}

/// jq's `length` as text: an array's or object's size, a string's code points, a number's
/// absolute value, 0 for null.
fn length_text(v: &Value) -> Result<String, String> {
    Ok(match v {
        Value::Null => "0".to_string(),
        Value::Array(a) => a.len().to_string(),
        Value::Object(o) => o.len().to_string(),
        Value::String(s) => s.chars().count().to_string(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.unsigned_abs().to_string(),
            None => format_f64(n.as_f64().unwrap_or(0.0).abs()),
        },
        Value::Bool(_) => return Err("a review's blocking_findings is a boolean".to_string()),
    })
}

/// A computed number as jq prints it: an integral value without a fraction.
fn format_f64(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e17 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// The hook caller values from `entries` (the parsed prior_contexts array) and the shell's
/// lookups.
pub fn hook_context(entries: &[Value], inputs: &HookInputs) -> Result<HookContext, String> {
    // Objects only, at their index in prior_contexts.
    let objs: Vec<(usize, PriorContextEntry)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, v)| PriorContextEntry::from_value(v).map(|e| (i, e)))
        .collect();

    // Only entries with structured output count: the summary entry `call workflow verify`
    // appends shares the name verify and has none.
    let verifies: Vec<Object> = objs
        .iter()
        .filter(|(_, e)| e.is_step("verify"))
        .filter_map(|(_, e)| e.structured_object())
        .collect();

    let mut reviews: Vec<Review> = Vec::new();
    let mut direct = 0usize;
    for (idx, e) in &objs {
        if !e.is_step("review-aggregator") {
            continue;
        }
        let Some(o) = e.structured_object() else {
            continue;
        };
        direct += 1;
        let verdict = match o.get("overall_approved") {
            Some(Value::Bool(true)) => "approved",
            Some(Value::Bool(false)) => "changes_requested",
            _ => "",
        };
        let blocking = match alt(o.get("blocking_findings")) {
            None => "0".to_string(),
            Some(v) => length_text(v)?,
        };
        reviews.push(Review {
            idx: *idx,
            verdict: verdict.to_string(),
            blocking,
            summary: alt(o.get("summary")).map(tostring).unwrap_or_default(),
        });
    }

    // Nested reviews (#3681): the last hook-context with output before each iterate-pr entry.
    let mut nested: Vec<(usize, Object)> = Vec::new();
    let mut last: Option<(usize, Object)> = None;
    for (idx, e) in &objs {
        if e.is_step("hook-context") {
            if let Some(o) = e.structured_object() {
                last = Some((*idx, o));
            }
        } else if e.is_step("iterate-pr") {
            if let Some((i, o)) = last.take() {
                if !str_of(o.get("hook_review_verdict")).is_empty() {
                    nested.push((i, o));
                }
            }
        }
    }
    let mut rounds = direct as f64;
    for (idx, o) in &nested {
        reviews.push(Review {
            idx: *idx,
            verdict: str_of(o.get("hook_review_verdict")),
            blocking: str_of(o.get("hook_review_blocking")),
            summary: str_of(o.get("hook_review_summary")),
        });
        rounds += o
            .get("hook_review_rounds")
            .and_then(tonumber)
            .and_then(|n| n.as_f64())
            .unwrap_or(0.0);
    }
    // sort_by(.idx) | last: stable, so on equal indexes the nested one (added later) wins.
    reviews.sort_by_key(|r| r.idx);
    let review = reviews.pop();

    let verify = verifies.last();
    let hook_verify_result = match verify.and_then(|v| v.get("passed")) {
        Some(Value::Bool(true)) => "passed",
        Some(Value::Bool(false)) => "failed",
        _ => "",
    }
    .to_string();
    let hook_verify_failures = match verify {
        None => String::new(),
        Some(v) => match v.get("failure_count") {
            Some(Value::Number(n)) => n.to_string(),
            _ => {
                let checks = alt(v.get("checks"));
                if let Some(c) = checks {
                    if !matches!(c, Value::Array(_) | Value::Object(_)) {
                        return Err("verify's checks is not a list".to_string());
                    }
                }
                let mut failed = 0usize;
                for c in iter_values(checks) {
                    match c {
                        Value::Object(c) => {
                            if c.get("status") == Some(&Value::String("fail".into())) {
                                failed += 1;
                            }
                        }
                        Value::Null => {}
                        _ => return Err("a verify check is not an object".to_string()),
                    }
                }
                failed.to_string()
            }
        },
    };
    let hook_verify_runs = if verifies.is_empty() {
        String::new()
    } else {
        verifies.len().to_string()
    };

    let push = objs.iter().rev().find(|(_, e)| e.is_step(PUSH_AND_PR_STEP));
    let hook_pr_created = match push {
        None => "",
        Some((_, e)) => {
            // Only an array of markers counts: a string (or any other type) reads as "no
            // marker", as the jq it replaced did (golden case 18).
            if matches!(e.markers, Value::Array(_))
                && has_marker(&e.markers, "pr_created").unwrap_or(false)
            {
                "true"
            } else {
                "false"
            }
        }
    }
    .to_string();

    let (verdict, blocking, summary) = match &review {
        None => (String::new(), String::new(), String::new()),
        Some(r) => (r.verdict.clone(), r.blocking.clone(), r.summary.clone()),
    };
    let hook_review_rounds = if review.is_none() && rounds == 0.0 {
        String::new()
    } else {
        format_f64(rounds)
    };

    let mut h = HookContext {
        markers: Vec::new(),
        context: String::new(),
        hook_pr_number: inputs.pr_number.clone(),
        hook_pr_url: inputs.pr_url.clone(),
        hook_head_sha: inputs.head_sha.clone(),
        hook_verify_result,
        hook_verify_failures,
        hook_verify_runs,
        hook_review_verdict: verdict,
        hook_review_rounds,
        hook_review_blocking: blocking,
        hook_review_summary: summary,
        hook_pr_created,
    };
    let or_none = |s: &str| {
        if s.is_empty() {
            "none".to_string()
        } else {
            s.to_string()
        }
    };
    h.context = format!(
        "Hook caller values: PR {}{}, verify {}, review {}.",
        if h.hook_pr_number.is_empty() {
            "none".to_string()
        } else {
            format!("#{}", h.hook_pr_number)
        },
        if h.hook_pr_created == "true" {
            " (created)"
        } else {
            ""
        },
        or_none(&h.hook_verify_result),
        or_none(&h.hook_review_verdict),
    );
    Ok(h)
}

/// The all-keys output with empty values, for when the values can't be computed.
pub fn unavailable(reason: &str) -> HookContext {
    HookContext {
        context: format!("Hook caller values: unavailable ({reason})."),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
