//! "Since the last review": how each blocking finding of the previous round ended (#3665).
//!
//! The first that holds, from this round's findings and then from git:
//!
//! - **Resolved**, with the reason of the reviewer that raised it, which ruled so (#4689). It is
//!   first, and only at its exact place: an open finding of the same reviewer nearby is another one.
//! - **Still open**: a reviewer raised it again (the same reviewer and file, within 10 lines, as the
//!   aggregator matches) or it was carried over. "Not blocking" when it is now a warning that
//!   doesn't block (#3722).
//! - **Accepted by a person**: a removed or flipped test a person accepted (#4312). Any other
//!   accepted finding (#4520) comes before "Still open", and only when its message is the same too:
//!   a new finding of its reviewer nearby, or at its line, is another one.
//! - **Fixed** in another file, with the reply check's reason (#3783).
//! - **Answered**, under the aggregator's trusted-author rules.
//! - **Decided at the plan gate**.
//! - **Possibly fixed, not re-raised** (#3749), maybe in another file (#3783).
//! - **Fixed**: a commit since the review changed the finding's own line.
//! - **Resolved**: no longer reported, with whether a commit touched the file.

use serde_json::{Number, Value};

use super::sections::{is_sign_off, text};
use super::{Findings, PrHistory};
use crate::pipeline::review_state::model::{num, objects, tonumber, tostring, Object};
use crate::pipeline::review_state::strip_carry;

/// Two findings this many lines apart or fewer are taken for the same one.
const NEAR: f64 = 10.0;

/// The section, or `None` when `previous` (`fetch-previous-round`'s output) has no findings.
pub(super) fn section(
    previous: &Object,
    findings: &Findings,
    history: &impl PrHistory,
    notes: &mut Vec<String>,
) -> Option<String> {
    if previous.get("previous_available").and_then(Value::as_str) != Some("true")
        || !previous.get("previous_blocking")?.is_array()
    {
        return None;
    }
    let head = previous
        .get("previous_head")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let entries: String = objects(Some(previous), "previous_blocking")
        .into_iter()
        .map(|finding| Value::Object(finding.clone()))
        .filter(|finding| !text(finding, "file").is_empty())
        .map(|finding| entry(&finding, findings, head, history, notes) + "\n")
        .collect();
    (!entries.is_empty()).then(|| format!("\n\n### Since the last review\n{entries}"))
}

/// The line for one finding of the previous review, whose head was `head`.
fn entry(
    finding: &Value,
    findings: &Findings,
    head: &str,
    history: &impl PrHistory,
    notes: &mut Vec<String>,
) -> String {
    let file = text(finding, "file");
    let line = finding
        .get("line")
        .filter(|l| !l.is_null())
        .map_or("0".to_string(), tostring);
    let label = format!("`{file}:{line}` ({})", text(finding, "reviewer"));
    if let Some((outcome, detail)) = from_findings(finding, findings) {
        return format!("- **{outcome}:** {label}{detail}");
    }

    // The review that first raised a carried-over finding is where its line number holds.
    let carried = text(finding, "carried_from");
    let since = if history.knows(&carried) {
        carried.as_str()
    } else {
        head
    };
    if !history.knows(since) {
        // A missing commit (force-push, rebase) is a failed lookup, not "nothing changed".
        let since = if since.is_empty() { "<none>" } else { since };
        notes.push(format!(
            "Warning: could not look up the fixing commit for {label}: {since} is not in this branch's history"
        ));
        return no_lookup(&label);
    }
    match history.line_change(since, &file, &line) {
        Ok(Some(commit)) => return format!("- **Fixed:** {label} — in {commit}"),
        Ok(None) => {}
        Err(_) => notes.push(format!(
            "Warning: could not trace {label} from {since}; checking the file's history instead"
        )),
    }
    match history.file_change(since, &file) {
        Err(_) => {
            notes.push(format!(
                "Warning: could not look up the fixing commit for {label}: git log failed"
            ));
            no_lookup(&label)
        }
        Ok(Some(commit)) => format!(
            "- **Resolved:** {label} — no longer reported; {commit} changed the file, not that line"
        ),
        Ok(None) => format!(
            "- **Resolved:** {label} — no longer reported, and no commit since the last review touched that file"
        ),
    }
}

fn no_lookup(label: &str) -> String {
    format!("- **Resolved:** {label} — no longer reported (could not look up the fixing commit)")
}

/// What this round's findings say of `finding`: the outcome, and the text after the finding.
fn from_findings(finding: &Value, now: &Findings) -> Option<(&'static str, String)> {
    let same_place = |list: &[Value]| {
        list.iter()
            .find(|x| same_file(x, finding) && same_reviewer(x, finding) && near(x, finding))
            .cloned()
    };
    let exact = |list: &[Value]| {
        list.iter()
            .find(|x| {
                same_file(x, finding)
                    && line_of(x) == line_of(finding)
                    && reviewer_key(x.get("reviewer")) == reviewer_key(finding.get("reviewer"))
            })
            .cloned()
    };
    // `<before><value>`, or nothing without a value.
    let with = |before: &str, value: String| {
        if value.is_empty() {
            value
        } else {
            format!("{before}{value}")
        }
    };
    if let Some(ruled) = exact(&now.resolved) {
        let reason = one_space(&text(&ruled, "reason"));
        let detail = if reason.is_empty() {
            " — the reviewer says so".to_string()
        } else {
            format!(" — the reviewer: {reason}")
        };
        return Some(("Resolved", detail));
    }
    let accepted_by = |a: &Value| {
        let (by, at) = (text(a, "accepted_by"), text(a, "accepted_commit"));
        ("Accepted by a person", format!(" — by {by} at {at}"))
    };
    let message = |x: &Value| strip_carry(&text(x, "message")).trim().to_string();
    let held = now
        .accepted
        .iter()
        .find(|a| exact(std::slice::from_ref(*a)).is_some() && message(a) == message(finding));
    if let Some(held) = held {
        return Some(accepted_by(held));
    }
    if same_place(&now.blocking).is_some() {
        return Some(("Still open", String::new()));
    }
    if same_place(&now.warnings).is_some() {
        return Some(("Still open, not blocking (warning)", String::new()));
    }
    if is_sign_off(finding) {
        if let Some(accepted) = same_place(&now.accepted_sign_offs) {
            return Some(accepted_by(&accepted));
        }
    }
    if let Some(fixed) = exact(&now.fixed_elsewhere) {
        let reason = one_space(&text(&fixed, "reason"));
        return Some(("Fixed", format!(" — in another file{}", with(": ", reason))));
    }
    if let Some(answered) = exact(&now.answered) {
        return Some(("Answered", with(" — by ", text(&answered, "answered_by"))));
    }
    if let Some(decided) = exact(&now.decided) {
        let decision = text(&decided, "decision");
        return Some(("Decided at the plan gate", with(" — decision ", decision)));
    }
    let unverified = exact(&now.unverified)?;
    let carried = text(&unverified, "carried_from");
    let detail = if unverified.get("in_other_file") == Some(&Value::Bool(true)) {
        format!(
            " — may be fixed in another file{}",
            with(" since ", carried)
        )
    } else {
        let commit = Some(text(&unverified, "last_change")).filter(|c| !c.is_empty());
        with(" — may be fixed in ", commit.unwrap_or(carried))
    };
    Some(("Possibly fixed, not re-raised", detail))
}

fn same_file(a: &Value, b: &Value) -> bool {
    text(a, "file") == text(b, "file")
}

/// Whether `raised`, by its reviewer or one it was merged with, is from `finding`'s reviewer.
fn same_reviewer(raised: &Value, finding: &Value) -> bool {
    let key = reviewer_key(finding.get("reviewer"));
    let also = raised.get("also_raised_by").and_then(Value::as_array);
    reviewer_key(raised.get("reviewer")) == key
        || also.is_some_and(|names| names.iter().any(|name| reviewer_key(Some(name)) == key))
}

/// A reviewer's name as lower-case letters only ("Error Handling" is "error-handling").
fn reviewer_key(name: Option<&Value>) -> String {
    super::sections::letters(&name.map(tostring).unwrap_or_default())
}

fn near(a: &Value, b: &Value) -> bool {
    (line_of(a) - line_of(b)).abs() <= NEAR
}

/// The line as a number, 0 without one.
fn line_of(finding: &Value) -> f64 {
    let line = finding.get("line").and_then(tonumber);
    num(&line.unwrap_or_else(|| Number::from(0)))
}

/// `text` with each run of whitespace as one space.
fn one_space(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if !c.is_whitespace() {
            out.push(c);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out
}
