//! The squash commit message verify-and-merge writes (#3407), behind
//! `conductor pipeline commit-message` (#3708).
//!
//! `.conductor/scripts/squash-merge.sh` reads the PR with gh, checks its head and state, and
//! calls this for the message; the merge, the required-checks gate and the issue closing stay
//! in the script. [`commit_message`] is a pure function of the PR's title, body and commit
//! bodies, its number and the linked issues, and reproduces the script's awk and sed
//! pipeline byte for byte:
//!
//! - **Subject:** `<title> (#<number>)`, the title's trailing newlines dropped.
//! - **Summary:** the body (carriage returns removed) from the line after `## Summary` up to
//!   the next `## ` heading, leading empty lines dropped; when that is empty, the first
//!   paragraph (from the first line with a field to the next line without one; a line of
//!   spaces and tabs has none). Then, per line, everything from the first `<!--` to the last
//!   `-->` (the `conductor-summary-head` marker, #3471), and every sentence naming a local path
//!   ([`super::text_scrub`], #3422); a line left with no sentence is dropped.
//! - **Known quirk, kept for the same output:** the last stage reads the Summary in awk's
//!   paragraph mode and prints each paragraph with one newline, so a multi-paragraph Summary
//!   loses its blank lines in the commit. Each paragraph's trailing whitespace is dropped.
//! - **Body:** the Summary and a blank line (when there is one), a `Closes #N` line per linked
//!   issue and a blank line (when the issue list isn't empty), then the commits'
//!   `Co-Authored-By:` lines and then their `Claude-Session:` lines, each matched without
//!   regard to case at the start of a line and deduplicated on the lowercased line, keeping
//!   the first spelling.

use serde::Serialize;
use serde_json::Value;

use super::review_state::model::tostring;
use super::text_scrub::{
    awk_sentences, capture, drop_leading_empty, input_lines, names_local_path,
};

/// The commit's subject and body. `body` is exactly the bytes squash-merge.sh passes to
/// `gh pr merge --body-file`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommitMessage {
    pub subject: String,
    pub body: String,
}

/// What the message is built from: the fields of `gh pr view --json title,body,commits`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrSnapshot {
    /// The title as `jq -r .title` prints it.
    pub title: String,
    /// The body as `jq -r '.body // ""'` prints it (without the newline jq adds).
    pub body: String,
    /// Each commit's message body, in order; commits without one are left out.
    pub commit_bodies: Vec<String>,
}

impl PrSnapshot {
    /// Read the PR JSON gh printed. An error when it isn't a JSON object or its `commits`
    /// can't be read, where the script's jq failed too.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(text)
            .map_err(|e| format!("the PR JSON could not be parsed: {e}"))?;
        let o = v
            .as_object()
            .ok_or_else(|| "the PR JSON is not an object".to_string())?;
        let title = o
            .get("title")
            .map(tostring)
            .unwrap_or_else(|| "null".into());
        let body = match o.get("body") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
            Some(b) => tostring(b),
        };
        let commits: Vec<&Value> = match o.get("commits") {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(Value::Object(m)) => m.values().collect(),
            _ => return Err("the PR JSON has no commits list".to_string()),
        };
        let mut commit_bodies = Vec::new();
        for c in commits {
            let mb = match c {
                Value::Object(m) => m.get("messageBody"),
                Value::Null => None,
                _ => return Err("a commit in the PR JSON is not an object".to_string()),
            };
            match mb {
                None | Some(Value::Null) | Some(Value::Bool(false)) => {}
                Some(Value::String(s)) => commit_bodies.push(s.clone()),
                Some(other) => commit_bodies.push(tostring(other)),
            }
        }
        Ok(Self {
            title,
            body,
            commit_bodies,
        })
    }
}

/// The squash commit message for PR `pr_number` (digits), with a `Closes` line for each
/// whitespace-separated number in `linked_issues`.
pub fn commit_message(pr: &PrSnapshot, pr_number: &str, linked_issues: &str) -> CommitMessage {
    let subject = format!("{} (#{pr_number})", pr.title.trim_end_matches('\n'));
    let summary = summary(&pr.body);

    let mut body = String::new();
    if !summary.is_empty() {
        body.push_str(&summary);
        body.push_str("\n\n");
    }
    for n in linked_issues
        .split([' ', '\t', '\n'])
        .filter(|n| !n.is_empty())
    {
        body.push_str("Closes #");
        body.push_str(n);
        body.push('\n');
    }
    if !linked_issues.is_empty() {
        body.push('\n');
    }
    let trailer_src = format!("{}\n", pr.commit_bodies.join("\n")).replace('\r', "");
    let lines = input_lines(&trailer_src);
    for prefix in ["co-authored-by:", "claude-session:"] {
        for line in dedupe_trailers(&lines, prefix) {
            body.push_str(line);
            body.push('\n');
        }
    }
    CommitMessage { subject, body }
}

/// `grep -iE '^<prefix>' | awk '!seen[tolower($0)]++'`.
fn dedupe_trailers<'a>(lines: &[&'a str], prefix: &str) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .copied()
        .filter(|l| {
            l.len() >= prefix.len()
                && l.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        })
        .filter(|l| seen.insert(l.to_lowercase()))
        .collect()
}

/// The Summary text of the commit body (see the module docs), without a trailing newline.
pub fn summary(body: &str) -> String {
    let text = format!("{body}\n").replace('\r', "");
    let lines = input_lines(&text);

    let mut s = capture(drop_leading_empty(&summary_section(&lines)));
    if s.is_empty() {
        s = capture(&first_paragraph(&lines));
    }

    // Single-line HTML comments.
    let with = format!("{s}\n");
    let stripped: Vec<String> = input_lines(&with)
        .into_iter()
        .map(strip_html_comments)
        .collect();
    let s = capture(drop_leading_empty(&stripped));

    // Sentences naming a local path.
    let with = format!("{s}\n");
    let mut scrubbed: Vec<String> = Vec::new();
    for line in input_lines(&with) {
        if line.chars().all(char::is_whitespace) {
            scrubbed.push(String::new());
            continue;
        }
        let kept: Vec<&str> = awk_sentences(line)
            .into_iter()
            .filter(|seg| !names_local_path(seg, false))
            .collect();
        let out = kept.join(" ");
        if !out.is_empty() {
            scrubbed.push(out);
        }
    }
    let scrubbed = drop_leading_empty(&scrubbed);

    // awk paragraph mode: one record per run of non-empty lines, its trailing whitespace
    // dropped, each printed with a single newline.
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in scrubbed
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(""))
    {
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n").trim_end().to_string());
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    capture(&paragraphs)
}

/// The lines after `## Summary` (trailing whitespace allowed) up to the next `## ` heading.
fn summary_section<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut inside = false;
    for &line in lines {
        if line
            .strip_prefix("## Summary")
            .is_some_and(|rest| rest.chars().all(char::is_whitespace))
        {
            inside = true;
            continue;
        }
        if inside && line.starts_with("## ") {
            break;
        }
        if inside {
            out.push(line);
        }
    }
    out
}

/// `awk 'NF { p = 1 } p && !NF { exit } p { print }'`: awk's default field splitting sees
/// only spaces and tabs (and newlines) as separators.
fn first_paragraph<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let has_field = |l: &str| l.chars().any(|c| c != ' ' && c != '\t');
    let mut out = Vec::new();
    let mut started = false;
    for &line in lines {
        let nf = has_field(line);
        if nf {
            started = true;
        }
        if started && !nf {
            break;
        }
        if started {
            out.push(line);
        }
    }
    out
}

/// `sed -e 's/<!--.*-->//g'` on one line: from the first `<!--` to the last `-->` after it.
fn strip_html_comments(line: &str) -> String {
    if let Some(open) = line.find("<!--") {
        if let Some(close) = line.rfind("-->") {
            if close >= open + 4 {
                return format!("{}{}", &line[..open], &line[close + 3..]);
            }
        }
    }
    line.to_string()
}

#[cfg(test)]
mod tests;
