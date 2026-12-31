//! The visible text of a review: one function per section, and [`visible`], which puts them in
//! order.
//!
//! The text is what `submit-review.sh` built in jq and bash before #4729, to the byte: a section's
//! trailing newlines are dropped unless its list ends with one. Findings are raw values in any
//! shape. A field a finding lacks reads `null` where jq's `\(.field)` was used ([`shown`]), and as
//! nothing where it had a default ([`text`]).

use std::collections::BTreeMap;

use serde_json::{Number, Value};

use super::{Detected, Findings, PlannedIssue, PrHistory, ReviewBodyInput};
use crate::pipeline::accepted_tests::short;
use crate::pipeline::posted_review::{is_sha, ReviewScope};
use crate::pipeline::review_state::model::{self, num, prefix_chars, tonumber, tostring, Object};

/// The most characters of a repo's own sections a review shows.
const REPO_SECTIONS_MAX: usize = 20_000;
/// The most characters of a finding's message in a list a person acts on.
const SHORT_MESSAGE: usize = 200;
/// The reviewers a full review has: those that always run and those the diff decides on.
const REVIEWERS: usize = 6;

/// What the sections are built from, after the filters and the verdict.
pub(super) struct Review<'a> {
    pub input: &'a ReviewBodyInput,
    pub findings: &'a Findings,
    pub approved: bool,
    /// Only sign-off findings block.
    pub only_sign_offs: bool,
    /// `None` when `sections.skipped_reviewers` is off.
    pub roster: Option<&'a Roster>,
    pub scope_line: Option<String>,
    pub since_last: Option<String>,
    /// Why the review is stale, `None` when it isn't.
    pub stale: Option<&'a str>,
    pub planned: &'a [PlannedIssue],
}

pub(super) fn visible(review: &Review, notes: &mut Vec<String>) -> String {
    let Review {
        input, findings, ..
    } = review;
    let mut out = heading(review.approved, review.roster);
    out += "\n\n";
    out += &reviewed_by(&input.aggregate);
    if let Some(line) = &review.scope_line {
        out += &format!("\n{line}");
    }
    out += review.since_last.as_deref().unwrap_or_default();
    if let Some(roster) = review.roster {
        out += &roster.section();
    }
    if let Some(notice) = &input.pipeline_notice {
        if !notice.text.is_empty() {
            out += &format!("\n\n{}", notice.text);
        }
    }
    if let Some(reason) = review.stale {
        let commit = short(input.reviewed_commit.as_deref().unwrap_or_default());
        out += &format!(
            "\n\n### Stale review\nThis review covers `{commit}` only: {reason}. It is not an approval; the commits after it need a review."
        );
    }
    if let Some(own) = repo_sections(input.repo_sections.as_deref(), notes) {
        out += &format!("\n\n{own}");
    }
    let lists = [
        (!review.approved)
            .then(|| sign_off(&findings.blocking, review.only_sign_offs))
            .flatten(),
        blocking(&findings.blocking),
        answered(&findings.answered),
        accepted(&findings.accepted_sign_offs, &findings.accepted),
        unverified(&findings.unverified),
        decided(&findings.decided),
    ];
    for section in lists.into_iter().flatten() {
        out += &format!("\n{}", section.trim_end_matches('\n'));
    }
    out += &warnings(review).unwrap_or_default();
    let filed = filed_lines(review, false);
    if !filed.is_empty() {
        out +=
            &format!("\n\n### Off-diff findings (filed as issues, not blocking this PR)\n{filed}");
    }
    if !input.file_issues && !findings.off_diff.is_empty() {
        let list = off_diff_lines(&findings.off_diff, |f| {
            format!("{}: {}", shown(f, "title"), shown(f, "message"))
        });
        out += &format!(
            "\n\n### Off-diff findings (not filed as issues, not blocking this PR)\n{list}"
        );
    }
    if !findings.in_pr_off_diff.is_empty() {
        let list = off_diff_lines(&findings.in_pr_off_diff, |f| {
            let message = Some(text(f, "message")).filter(|m| !m.is_empty());
            let message = message.unwrap_or_else(|| text(f, "body"));
            format!("{}: {message}", text(f, "title"))
        });
        out += &format!(
            "\n\n### Notes on code this PR added (reported as off-diff, not filed, not blocking)\n{list}"
        );
    }
    out
}

// --- the head of the review --------------------------------------------------------------

/// Blocking findings outrank a missing reviewer: the PR needs changes either way. Reviewers the
/// diff didn't need leave the review partial, and the heading says so, so that an All Clear from
/// two of six doesn't read like one from all. `check-pr-ready.sh` reads the verdict of a review
/// without data from this line, so it stays the first and keeps these forms (#3835).
fn heading(approved: bool, roster: Option<&Roster>) -> String {
    const NAME: &str = "## Conductor Review Swarm —";
    match roster {
        _ if !approved => format!("{NAME} Changes Requested"),
        Some(r) if r.incomplete => format!("{NAME} Incomplete"),
        Some(r) if r.skipped > 0 => format!(
            "{NAME} All Clear (partial: {} of {REVIEWERS} reviewers skipped)",
            r.skipped
        ),
        _ => format!("{NAME} All Clear"),
    }
}

/// Who reviewed, and which of them a disputed-only re-review carried from the previous review
/// (#3720).
fn reviewed_by(aggregate: &Object) -> String {
    let names = model::text(aggregate, "reviewed_by");
    let carried: Vec<&str> = model::iter_values(aggregate.get("carried_reviewers"))
        .into_iter()
        .filter_map(Value::as_str)
        .collect();
    if carried.is_empty() {
        return format!("**Reviewed by:** {}", names.trim_end_matches('\n'));
    }
    let marked: Vec<String> = names
        .split(", ")
        .map(|name| match carried.contains(&name) {
            true => format!("{name} (carried)"),
            false => name.to_string(),
        })
        .collect();
    let head = aggregate
        .get("carried_from")
        .and_then(Value::as_object)
        .map(|from| prefix_chars(&model::text(from, "head"), 8))
        .unwrap_or_default();
    format!(
        "**Reviewed by:** {}\n**Carried from the previous review** ({head}, same commit, not re-run): {}",
        marked.join(", ").trim_end_matches('\n'),
        carried.join(", ").trim_end_matches('\n')
    )
}

/// What the review covers, with the counts git gives. `changed_files` is how many files the PR
/// changes, `None` without a base. A review limited to some files (#4211) counts only those, so
/// that the base's own files don't swell the count.
pub(super) fn scope_line(
    scope: &ReviewScope,
    changed_files: Option<usize>,
    history: &impl PrHistory,
    notes: &mut Vec<String>,
) -> String {
    let (since, paths) = match scope {
        ReviewScope::Full => {
            let files = changed_files.map(|n| format!(" ({})", count(n, "file")));
            return format!("**Scope:** the full PR{}", files.unwrap_or_default());
        }
        ReviewScope::Incremental { since, paths } => (since, paths.as_deref()),
    };
    // A failed git call leaves its count out, never "0".
    let mut counted = |what: &str, result: Result<usize, String>| match result {
        Ok(n) => Some(n),
        Err(_) => {
            notes.push(format!("Warning: could not count the {what} since {since}"));
            None
        }
    };
    let (mut commits, mut files) = (None, None);
    if is_sha(&since.to_ascii_lowercase()) {
        commits = counted("commits", history.commits_since(since));
        files = counted("files", history.files_since(since, paths));
    }
    let at = (!since.is_empty()).then(|| format!("`{}`", prefix_chars(since, 7)));
    if paths.is_some() {
        let at = at.map(|at| format!(" since {at}")).unwrap_or_default();
        let files = files.map(|n| format!(" ({n} PR {})", if n == 1 { "file" } else { "files" }));
        return format!(
            "**Scope:** the base merge and its resolution{at}{}",
            files.unwrap_or_default()
        );
    }
    let start = match commits.filter(|_| at.is_some()) {
        Some(n) => format!("**Scope:** {} since the last review", count(n, "commit")),
        None => "**Scope:** the commits since the last review".to_string(),
    };
    let parts: Vec<String> = [at, files.map(|n| count(n, "file"))]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        start
    } else {
        format!("{start} ({})", parts.join(", "))
    }
}

/// `1 file`, `3 files`.
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

// --- the reviewers that didn't run -------------------------------------------------------

/// The conditional reviewers that didn't report (#3665). review-pr starts them on the `detect-*`
/// steps' markers; when a marker is lost on the way they are skipped as if the diff didn't need
/// them, and the review would read as a pass.
pub(super) struct Roster {
    lines: String,
    skipped: usize,
    /// A reviewer is missing although the diff needs it, or nobody could tell.
    pub incomplete: bool,
}

impl Roster {
    /// Architecture and DRY Abstraction always run. Workflow Semantics isn't in the total and its
    /// normal skip isn't listed, so that a PR without workflow changes doesn't read as partial.
    /// Reviewers a repo's hooks add aren't on the roster.
    pub fn new(aggregate: &Object, detected: &Detected) -> Self {
        let reported = letters(&model::text(aggregate, "reviewed_by"));
        let code = (detected.code, "code changes", true);
        let roster = [
            ("Security", (detected.security, "code or CI changes", true)),
            ("Performance", code),
            ("Error Handling", code),
            ("Test Coverage", code),
            (
                "Workflow Semantics",
                (detected.workflow, "workflow changes", false),
            ),
        ];
        let (mut lines, mut skipped, mut incomplete, mut unneeded) =
            (String::new(), 0, false, false);
        for (name, (needed, changes, counts)) in roster {
            if reported.contains(&letters(name)) {
                continue;
            }
            let why = match needed {
                Some(true) => format!("did not report although the diff has {changes}"),
                Some(false) if !counts => continue,
                Some(false) => format!("skipped: the diff has no {changes}"),
                None => {
                    format!("did not report, and the diff could not be checked for {changes}")
                }
            };
            lines += &format!("- **{name}** — {why}\n");
            incomplete |= needed != Some(false);
            unneeded |= needed == Some(false);
            skipped += usize::from(counts);
        }
        // The files that decided it, so that a reader can tell whether the detector was right.
        let context = detected.context.as_deref().unwrap_or_default();
        let context = context.trim_end_matches('\n');
        if unneeded && !context.is_empty() {
            lines += &format!("\nDecided by `detect-file-types.sh`: {context}\n");
        }
        Self {
            lines,
            skipped,
            incomplete,
        }
    }

    fn section(&self) -> String {
        if self.lines.is_empty() {
            return String::new();
        }
        let note = if self.incomplete {
            "\nThis review is incomplete: do not treat it as approval. Fix the cause and re-run review-pr.\n"
        } else {
            ""
        };
        format!("\n\n### Skipped reviewers\n{}{note}", self.lines)
    }
}

/// What the repo's `review-body-sections` hook printed (#3665), cut when it is too long.
fn repo_sections(own: Option<&str>, notes: &mut Vec<String>) -> Option<String> {
    let own = own?.trim_end_matches('\n');
    let length = own.chars().count();
    if length > REPO_SECTIONS_MAX {
        notes.push(format!(
            "Warning: review-body-sections.sh printed {length} characters; keeping the first {REPO_SECTIONS_MAX}."
        ));
    }
    (!own.is_empty()).then(|| prefix_chars(own, REPO_SECTIONS_MAX))
}

// --- findings ----------------------------------------------------------------------------

/// The findings only a person can clear (#3986), an uncited removed or flipped test each, and how
/// to clear them. `only` when nothing else blocks.
fn sign_off(blocking: &[Value], only: bool) -> Option<String> {
    let findings: Vec<&Value> = blocking.iter().filter(|f| is_sign_off(f)).collect();
    if findings.is_empty() {
        return None;
    }
    let note = if only {
        "This is a decision for a person, not a defect, so the review is a comment, not a change request."
    } else {
        "This is a decision for a person; the other blocking findings are separate and still need fixing."
    };
    let list: String = findings
        .iter()
        .map(|f| {
            let place = place(text(f, "file").trim(), f);
            format!("- {place}: {}\n", short_message(f))
        })
        .collect();
    Some(format!(
        "\n### Needs a person's sign-off ({})\n\n\
         This PR removes or flips these tests, and nothing cites the decision that the behaviour they pinned goes. {note} Agents do not add citations.\n\n\
         {list}\n\
         To clear them, a person either:\n\
         - cites, in the PR description, the issue or commit that decided each behaviour goes, then re-runs review-pr;\n\
         - replies on the PR naming the test file, to accept the removal;\n\
         - or approves at iterate-pr's review gate, which accepts these findings at this commit.\n\n\
         A test accepted by a reply or at the gate is not asked about again on this PR while it stays removed or flipped.",
        findings.len()
    ))
}

/// Whether only a person can clear the finding (#3986).
pub(super) fn is_sign_off(finding: &Value) -> bool {
    finding.get("sign_off") == Some(&Value::Bool(true))
}

/// The blocking findings, by reviewer.
fn blocking(findings: &[Value]) -> Option<String> {
    // Without a reviewer first, as jq's group_by sorts null.
    let mut groups: BTreeMap<Option<String>, Vec<&Value>> = BTreeMap::new();
    for finding in findings {
        let reviewer = finding.get("reviewer").filter(|r| !r.is_null());
        groups
            .entry(reviewer.map(tostring))
            .or_default()
            .push(finding);
    }
    let mut out = format!("\n### Blocking findings ({})\n\n", findings.len());
    for group in groups.values() {
        out += &format!(
            "<details>\n<summary><b>{}</b> — {}</summary>\n\n",
            shown(group[0], "reviewer"),
            count(group.len(), "issue")
        );
        for f in group {
            out += &format!(
                "- **{}** {}{}{}\n",
                shown(f, "severity"),
                place_prefix(f, " — "),
                shown(f, "message"),
                also_raised_by(f)
            );
        }
        out += "</details>\n";
    }
    (!findings.is_empty()).then_some(out)
}

/// The findings a PR reply already answered.
fn answered(findings: &[Value]) -> Option<String> {
    let title = "Previously answered";
    titled(title, findings, |f| {
        finding_line(
            f,
            &format!(
                "{}\n  - Answered by {}: {}",
                shown(f, "message"),
                shown(f, "answered_by"),
                shown(f, "reply")
            ),
        )
    })
}

/// What a person accepted earlier on this PR: sign-off findings about their tests (#4312), and the
/// other findings that still hold (#4520).
fn accepted(sign_offs: &[Value], others: &[Value]) -> Option<String> {
    let title = "Accepted by a person";
    titled(title, &[sign_offs, others].concat(), |f| {
        format!(
            "- {}: {}\n  - Accepted by {} at {}",
            place(&shown(f, "file"), f),
            short_message(f),
            shown(f, "accepted_by"),
            shown(f, "accepted_commit")
        )
    })
}

/// The previous round's findings whose fix the reply check couldn't confirm and that their
/// reviewer didn't raise again (#3749).
fn unverified(findings: &[Value]) -> Option<String> {
    let title = "Possibly fixed, not re-raised";
    titled(title, findings, |f| {
        let reason = Some(text(f, "reason")).filter(|r| !r.is_empty());
        finding_line(
            f,
            &format!(
                "{}{}",
                shown(f, "message"),
                reason.map_or(String::new(), |r| format!("\n  - Reply check: {r}"))
            ),
        )
    })
}

/// Findings that only dispute a decision the user made at the plan gate (#3484).
fn decided(findings: &[Value]) -> Option<String> {
    let title = "Disputes a decision made at the plan gate";
    titled(title, findings, |f| {
        format!(
            "- **{}** {} ({}, decision {}) — {}",
            shown(f, "severity"),
            location(f),
            shown(f, "reviewer"),
            shown(f, "decision"),
            shown(f, "message")
        )
    })
}

/// A heading with the number of findings, which don't block, and an entry for each; `None` without
/// findings.
fn titled(title: &str, findings: &[Value], line: impl Fn(&Value) -> String) -> Option<String> {
    let lines: Vec<String> = findings.iter().map(line).collect();
    (!lines.is_empty()).then(|| {
        format!(
            "\n### {title} ({}, not blocking)\n\n{}",
            lines.len(),
            lines.join("\n")
        )
    })
}

/// The warnings that don't block under `[review] warnings_block = false` (#3722), with the issues
/// filed for them.
fn warnings(review: &Review) -> Option<String> {
    let warnings = &review.findings.warnings;
    if warnings.is_empty() {
        return None;
    }
    let lines: Vec<String> = warnings
        .iter()
        .map(|f| {
            format!(
                "- **warning** {}({}) — {}{}",
                place_prefix(f, " "),
                shown(f, "reviewer"),
                shown(f, "message"),
                also_raised_by(f)
            )
        })
        .collect();
    let mut out = format!(
        "\n\n### Warnings (not blocking) ({})\n`[review] warnings_block = false` in this repo: these do not block approval.\n{}",
        warnings.len(),
        lines.join("\n").trim_end_matches('\n')
    );
    let filed = filed_lines(review, true);
    if !filed.is_empty() {
        out += &format!("\n\nFiled as follow-up issues:\n{filed}");
    }
    let without_file = warnings.iter().filter(|f| text(f, "file").is_empty());
    let unfiled = without_file.count();
    if review.input.file_issues && unfiled > 0 {
        out += &format!("\n\nNot filed as issues (no file location): {unfiled}");
    }
    Some(out)
}

/// A line with the link for each planned issue that was filed: the warnings' or the off-diff
/// findings'.
fn filed_lines(review: &Review, warnings: bool) -> String {
    review
        .planned
        .iter()
        .filter(|planned| planned.is_warning == warnings)
        .filter_map(|planned| {
            let key = &planned.issue.key;
            let filed = review.input.filed.iter().find(|f| f.key == *key)?;
            let number = filed.number.map(|n| n.to_string()).unwrap_or_default();
            Some(format!(
                "- [#{number} — {}]({}) — `{key}` ({})\n",
                planned.finding_title, filed.url, planned.severity
            ))
        })
        .collect()
}

fn off_diff_lines(findings: &[Value], said: impl Fn(&Value) -> String) -> String {
    let lines: Vec<String> = findings.iter().map(|f| finding_line(f, &said(f))).collect();
    lines.join("\n").trim_end_matches('\n').to_string()
}

// --- a finding's fields ------------------------------------------------------------------

/// `(.key // "") | tostring`, for a finding of any shape.
pub(super) fn text(finding: &Value, key: &str) -> String {
    finding
        .as_object()
        .map(|o| model::text(o, key))
        .unwrap_or_default()
}

/// jq's `\(.key)`: `null` for a field the finding lacks. A finding that is no object has only a
/// message, itself.
pub(super) fn shown(finding: &Value, key: &str) -> String {
    match finding.as_object() {
        None if key == "message" => tostring(finding),
        _ => finding.get(key).map_or("null".to_string(), tostring),
    }
}

/// `` `file:line` ``, as the finding gives them.
fn location(finding: &Value) -> String {
    format!("`{}`", key(finding))
}

/// `` - **severity** `file:line` (reviewer) — {tail} ``, the line of a finding in a list.
fn finding_line(finding: &Value, tail: &str) -> String {
    format!(
        "- **{}** {} ({}) — {tail}",
        shown(finding, "severity"),
        location(finding),
        shown(finding, "reviewer"),
    )
}

/// The location followed by `sep`, or nothing for a finding without a file.
fn place_prefix(finding: &Value, sep: &str) -> String {
    if text(finding, "file").is_empty() {
        String::new()
    } else {
        format!("{}{sep}", location(finding))
    }
}

/// `file:line`, what an issue's title ends with and is found by.
pub(super) fn key(finding: &Value) -> String {
    format!("{}:{}", shown(finding, "file"), shown(finding, "line"))
}

/// `` `file:line` ``, or `` `file` `` without a usable line.
fn place(file: &str, finding: &Value) -> String {
    let line = finding.get("line").and_then(tonumber);
    let line = line.unwrap_or_else(|| Number::from(0));
    if num(&line) > 0.0 {
        format!("`{file}:{line}`")
    } else {
        format!("`{file}`")
    }
}

/// The message on one line, cut to [`SHORT_MESSAGE`] characters.
fn short_message(finding: &Value) -> String {
    let message = text(finding, "message");
    let line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > SHORT_MESSAGE {
        format!("{}…", prefix_chars(&line, SHORT_MESSAGE))
    } else {
        line
    }
}

fn also_raised_by(finding: &Value) -> String {
    let names: Vec<String> = finding
        .get("also_raised_by")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(tostring)
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!(" (also raised by {})", names.join(", "))
}

/// The lower-case letters of a name: "Error Handling" and "error-handling" are the same reviewer.
pub(super) fn letters(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(char::is_ascii_lowercase)
        .collect()
}
