//! The PR description ticket-to-pr, iterate-pr and quick-fix-pr write (#3148, #3333), behind
//! `conductor pipeline pr-body` (#3708).
//!
//! `.conductor/scripts/pr-body.sh` calls [`pr_body_at`] with the engine's `prior_contexts`, and
//! `update-pr-smokes.sh` calls [`replace_smokes_section`] and [`replace_verification_section`]
//! after a push (#4022). Both reproduce the jq and awk they replaced byte for byte. The body is:
//!
//! - `## Summary`: the plan's summary (implement's when there is no plan), minus sentences
//!   naming a local path ([`super::text_scrub`], #3422).
//! - `## Implementation`: the first implement / implement-ticket context (later ones are
//!   verify-loopback fixes), minus sentences claiming the code wasn't built, tested, compiled
//!   or run (implement writes before verify runs, #3333) and local paths.
//! - `## Decisions`: when the plan has decisions and the plan gate ran, each question, its
//!   default and what it defers, then the gate's answer (the defaults kept, or the feedback
//!   quoted), #3423.
//! - `## Verification`: what the last verify entry ran, when it passed. The last verify entry
//!   **with structured output** counts, so the summary entry `call workflow verify` appends
//!   doesn't hide the checks. The passing checks are listed, then the skipped `test_when: `
//!   checks with their reason (#3785: a `[[test_when]]` suite the PR didn't change); other
//!   skipped checks are not listed. When verify recorded the commit it tested (`tested_sha`,
//!   #4022), the intro names it, a line says so when the head the section is written for
//!   differs ("Commits followed it"), and two HTML comments carry the record for scripts:
//!   `<!-- conductor:verified-sha <sha> -->` and `<!-- conductor:verified-passed [names] -->`
//!   (the JSON names of the passing checks, with `>` and `--` escaped so the comment can't end
//!   early). Without `tested_sha` the section is what it was before #4022. A stage skipped
//!   because its files hadn't changed (#4116) gets a line naming the commit it passed at, and
//!   a device stage left for the end of the review (`deferred`, #4117) one naming the commit it
//!   last passed at. A device stage that ran only its early check (#4470, a `deferred` stage
//!   whose note starts `early:`) gets one naming the early command and saying the full one runs
//!   at approval. A device stage left to the base branch (`on_base`, #4492) gets one with its
//!   note: it didn't run on this head, and when it last passed for the PR.
//!   In a repo with `checks_after_review = "quick"` (#4367) the section comes from the latest of verify,
//!   a passed `quick-check` and passed `approval-checks` (or `wait-for-approval-results`, when it
//!   ended the checks itself, #4617): what the quick check ran and that CI runs
//!   the rest, or the table of what ran where on the approved commit. It carries
//!   `<!-- conductor:quick-check <sha> -->` and never the record above, so that no later step
//!   skips a check because of it.
//! - `## Smokes`: verify's dry-run smokes (#3453), FAIL never dropped, with a closing line when
//!   they ran against a copy of the database (#3469).
//! - `## Risks and open questions`.
//!
//! [`Section::Smokes`] prints only the `## Smokes` section, [`Section::Verification`] only the
//! `## Verification` section (#4022) and [`Section::Decisions`] the Decisions text without its
//! heading (#3484). Nothing is printed when there is neither a plan
//! nor an implement summary, so the caller falls back to the commit bodies.
//!
//! jq's regexes are Unicode-aware (Oniguruma) and `regex_lite` is ASCII-only, so sentences are
//! split by hand and the untested-claim patterns run on a copy of the sentence in which each
//! non-ASCII character stands in for its class (whitespace, a word character or neither),
//! which gives `\s` and `\b` jq's answers. jq errors (a value of a type it can't index or
//! split) are [`PrBodyError::Parse`], as the script exited non-zero with jq's message.

use std::sync::LazyLock;

/// The `## Smokes` heading: `full()`, `Section::Smokes` and the splice in
/// `replace_smokes_section` all match on it.
const SMOKES_HEADING: &str = "## Smokes";
/// The `## Risks and open questions` heading, where a new Smokes section is inserted before.
const RISKS_HEADING: &str = "## Risks and open questions";
/// The `## Verification` heading: `full()`, `Section::Verification` and
/// `replace_verification_section` match on it.
pub const VERIFICATION_HEADING: &str = "## Verification";
/// The HTML comment that records the commit verify tested (#4022): `<!-- conductor:verified-sha
/// <sha> -->`. `verified-sha.sh` reads it from inside `## Verification`.
const VERIFIED_SHA_MARK: &str = "conductor:verified-sha";
/// The HTML comment that lists, as a JSON array, the checks that passed on the recorded commit.
const VERIFIED_PASSED_MARK: &str = "conductor:verified-passed";
/// The HTML comment of a section written from a quick check or from CI at the approval (#4367):
/// `<!-- conductor:quick-check <sha> -->`. It is no record of a verify.
const QUICK_CHECK_MARK: &str = "conductor:quick-check";
/// The `## Removed or changed tests` heading review-pr's detect-removed-tests step keeps in the
/// PR body (#3986), through [`replace_section`].
pub const REMOVED_TESTS_HEADING: &str = "## Removed or changed tests";

use regex_lite::Regex;
use serde_json::Value;

use super::review_state::model::tostring;
use super::text_scrub::{
    input_lines, is_word_char, names_local_path, scrub_lines, split_sentences,
};
use super::verify_plan::TEST_WHEN_CHECK_PREFIX;
use super::verify_run::memo::EARLY_NOTE_PREFIX;

/// Which text to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Section {
    /// The whole description.
    #[default]
    Full,
    /// Only the `## Smokes` section.
    Smokes,
    /// Only the Decisions text, without its heading.
    Decisions,
    /// Only the `## Verification` section (#4022), for the refresh after a push.
    Verification,
    /// The `## Removed or changed tests` section (#3986). Only with `--replace-in`: the text
    /// comes from `--section-file`, and nothing is built from the prior contexts.
    RemovedTests,
}

impl Section {
    /// `PR_BODY_SECTION`'s reading: `smokes`, `decisions`, `verification`, anything else the
    /// whole body.
    pub fn from_env_value(v: &str) -> Self {
        match v {
            "smokes" => Section::Smokes,
            "decisions" => Section::Decisions,
            "verification" => Section::Verification,
            _ => Section::Full,
        }
    }
}

/// Why no description was built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrBodyError {
    /// The prior contexts are empty or a bare `{{...}}` template: exit 1 with nothing on
    /// stderr (#3350).
    Unusable,
    /// The prior contexts can't be read: exit non-zero with this message on stderr.
    Parse(String),
}

impl std::fmt::Display for PrBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrBodyError::Unusable => write!(f, "no usable prior contexts"),
            PrBodyError::Parse(m) => write!(f, "{m}"),
        }
    }
}

type Res<T> = Result<T, PrBodyError>;

fn err<T>(m: impl Into<String>) -> Res<T> {
    Err(PrBodyError::Parse(m.into()))
}

/// Whether the prior contexts are empty or only an unsubstituted template such as
/// `{{prior_contexts}}`. Step outputs inside a real array may mention `{{var}}` freely.
pub fn is_unusable(prior_contexts: &str) -> bool {
    let t = prior_contexts.trim();
    if t.is_empty() {
        return true;
    }
    t.strip_prefix("{{")
        .and_then(|r| r.strip_suffix("}}"))
        .is_some_and(|inner| {
            !inner.is_empty()
                && inner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        })
}

/// The text to print for `section`, `None` when there is nothing to print. `gate_feedback`
/// is `None` when the plan gate never ran (`PLAN_GATE_FEEDBACK` unset or the literal
/// `{{human_review.feedback}}`), else the feedback ("" for the defaults kept). Same as
/// [`pr_body_at`] with no head.
pub fn pr_body(
    prior_contexts: &str,
    gate_feedback: Option<&str>,
    section: Section,
) -> Result<Option<String>, PrBodyError> {
    pr_body_at(prior_contexts, gate_feedback, section, None)
}

/// [`pr_body`] for the commit `head` (the one being pushed or shown, #4022). When the passing
/// verify recorded a `tested_sha` and `head` is set, non-empty and different, `## Verification`
/// says commits followed the verified one. `None` or `""` means no head is known.
pub fn pr_body_at(
    prior_contexts: &str,
    gate_feedback: Option<&str>,
    section: Section,
    head: Option<&str>,
) -> Result<Option<String>, PrBodyError> {
    if is_unusable(prior_contexts) {
        return Err(PrBodyError::Unusable);
    }
    let parsed: Value = serde_json::from_str(prior_contexts)
        .map_err(|e| PrBodyError::Parse(format!("the prior contexts are not JSON: {e}")))?;
    let entries = entries(&parsed)?;
    let ctx = Ctx {
        entries,
        gate: gate_feedback.is_some(),
        feedback: gate_feedback.unwrap_or(""),
        head: head.map(str::trim).filter(|h| !h.is_empty()),
    };
    let text = match section {
        Section::Smokes => {
            let sm = ctx.smokes_section()?;
            (!sm.is_empty()).then(|| format!("{SMOKES_HEADING}\n\n{sm}"))
        }
        Section::Decisions => {
            let d = ctx.decisions(&ctx.plan())?;
            (!d.is_empty()).then_some(d)
        }
        Section::Verification => {
            let vf = ctx.verification()?;
            (!vf.is_empty()).then(|| format!("{VERIFICATION_HEADING}\n\n{vf}"))
        }
        Section::Full => ctx.full()?,
        Section::RemovedTests => None,
    };
    Ok(text)
}

/// The entries of the prior contexts: an array's elements (an object's values), each an
/// object or null; anything else made jq fail.
fn entries(v: &Value) -> Res<Vec<&serde_json::Map<String, Value>>> {
    let items: Vec<&Value> = match v {
        Value::Array(a) => a.iter().collect(),
        Value::Object(o) => o.values().collect(),
        other => return err(format!("Cannot iterate over {}", type_name(other))),
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Object(o) => out.push(o),
            Value::Null => {}
            other => return err(format!("Cannot index {} with \"step\"", type_name(other))),
        }
    }
    Ok(out)
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// jq's `//`: `None` for missing, null or false.
fn alt(v: Option<&Value>) -> Option<&Value> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(v) => Some(v),
    }
}

/// jq's `.key` on a value: null for null, the field of an object, an error otherwise.
fn index<'a>(v: &'a Value, key: &str) -> Res<Option<&'a Value>> {
    match v {
        Value::Null => Ok(None),
        Value::Object(o) => Ok(o.get(key)),
        other => err(format!("Cannot index {} with \"{key}\"", type_name(other))),
    }
}

/// jq's `.[]` for map/select: an array's elements or an object's values.
fn iterate(v: &Value) -> Res<Vec<&Value>> {
    match v {
        Value::Array(a) => Ok(a.iter().collect()),
        Value::Object(o) => Ok(o.values().collect()),
        other => err(format!("Cannot iterate over {}", type_name(other))),
    }
}

/// jq's `length`.
fn length(v: &Value) -> Res<f64> {
    Ok(match v {
        Value::Null => 0.0,
        Value::Bool(_) => return err("boolean has no length"),
        Value::Number(n) => n.as_f64().unwrap_or(0.0).abs(),
        Value::String(s) => s.chars().count() as f64,
        Value::Array(a) => a.len() as f64,
        Value::Object(o) => o.len() as f64,
    })
}

/// `(x // "") | length > 0`.
fn non_empty(v: Option<&Value>) -> Res<bool> {
    match alt(v) {
        None => Ok(false),
        Some(v) => Ok(length(v)? > 0.0),
    }
}

/// A value jq splits or trims: a string; null and false count as "" where the jq had
/// `// ""`.
fn as_text<'a>(v: Option<&'a Value>, what: &str) -> Res<&'a str> {
    match alt(v) {
        None => Ok(""),
        Some(Value::String(s)) => Ok(s),
        Some(other) => err(format!("{what} is a {}, not a string", type_name(other))),
    }
}

/// jq's `a + b` where `a` is a string: null adds nothing, a string is appended.
fn concat(a: &str, b: Option<&Value>, what: &str) -> Res<String> {
    match b {
        None | Some(Value::Null) => Ok(a.to_string()),
        Some(Value::String(s)) => Ok(format!("{a}{s}")),
        Some(other) => err(format!(
            "string and {} ({what}) cannot be added",
            type_name(other)
        )),
    }
}

/// `trim`: `gsub("^\\s+|\\s+$"; "")`, Unicode whitespace at the ends of the whole text.
fn trim(s: &str) -> &str {
    s.trim()
}

/// `gsub("\n{3,}"; "\n\n")`.
fn squeeze_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = 0;
    for c in s.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    out
}

/// jq's `split("\n")`: "" has no pieces.
fn jq_split_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('\n').collect()
    }
}

/// pr-body.sh's `scrub` and `scrubpaths`: per line, drop the sentences `drop` matches (a blank
/// line stays blank, a line with every sentence dropped becomes blank), squeeze blank runs and
/// trim.
fn scrub_sentences(text: &str, drop: impl Fn(&str) -> bool) -> String {
    let lines = scrub_lines(jq_split_lines(text), split_sentences, drop, true);
    trim(&squeeze_newlines(&lines.join("\n"))).to_string()
}

/// `scrubpaths`: drop sentences naming a local path (jq's prefix class includes `'`).
pub fn scrub_paths(text: &str) -> String {
    scrub_sentences(text, |s| names_local_path(s, true))
}

/// `scrub`: drop sentences claiming the code wasn't built, tested or run (#3333).
pub fn scrub_untested(text: &str) -> String {
    scrub_sentences(text, untested)
}

static UNTESTED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)(\bnot|\bnever|n't)\s+(been\s+|yet\s+)?(built|tested|compiled)\b",
        r"(?i)\b(nothing|none of (it|this|these))\b.*\b(built|tested|compiled)\b",
        r"(?i)(\bnot|\bnever|n't)\s+(been\s+|yet\s+)?(run|verified)\b.*\b(cargo|build|tests?|clippy|fmt)\b",
        r"(?i)\b(cargo|build|tests?|clippy|fmt)\s+(((was|were|has|have|had|is|are)n't|((was|were|has|have|had|is|are)\s+)?(not|never))\s+(been\s+|yet\s+)?(run|verified))\b",
        r"(?i)\bdid(n't| not)\s+run\b.*\b(cargo|build|tests?|clippy|fmt)\b",
        r"(?i)^\s*(not run|untested|not tested|not built)\s*:",
        r"(?i)\bleft (it )?to (the )?verify\b",
        r"(?i)\buncompiled\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("untested pattern compiles"))
    .collect()
});

/// A sentence that says the code was not built, tested or run (#3333). Kept narrow.
pub fn untested(sentence: &str) -> bool {
    let ascii = ascii_stand_in(sentence);
    UNTESTED.iter().any(|re| re.is_match(&ascii))
}

/// The sentence with each non-ASCII character replaced by an ASCII one of the same class for
/// `\s` and `\b`: a space for whitespace, `_` for a word character, `#` otherwise. The
/// patterns are all ASCII, so this gives Oniguruma's Unicode answers with an ASCII engine.
fn ascii_stand_in(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii() {
                c
            } else if c.is_whitespace() {
                ' '
            } else if is_word_char(c) {
                '_'
            } else {
                '#'
            }
        })
        .collect()
}

/// A step output's `structured_output` read the way the verify readers do: a string parsed
/// (null when it isn't JSON), null and false as null, anything else as it is.
fn structured(entry: &serde_json::Map<String, Value>) -> Value {
    match alt(entry.get("structured_output")) {
        None => Value::Null,
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(other) => other.clone(),
    }
}

/// `- <name>`, then ` (<n> s)` when a check that ran has its time as `seconds` (#4166), then
/// `: <summary>` when the summary isn't empty. A check without `seconds` (an older verify)
/// and a skipped one show no time.
fn check_line(check: &Value) -> Res<String> {
    let mut line = concat("- ", index(check, "name")?, "a check's name")?;
    let skipped = index(check, "status")?.and_then(Value::as_str) == Some("skipped");
    if !skipped {
        if let Some(secs) = index(check, "seconds")?.and_then(Value::as_u64) {
            line = format!("{line} ({secs} s)");
        }
    }
    let summary = index(check, "summary")?;
    if non_empty(summary)? {
        return concat(&format!("{line}: "), summary, "a check's summary");
    }
    Ok(line)
}

struct Ctx<'a> {
    entries: Vec<&'a serde_json::Map<String, Value>>,
    gate: bool,
    feedback: &'a str,
    /// The commit the body is written for, when known (#4022).
    head: Option<&'a str>,
}

/// A full commit SHA: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
fn is_full_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The JSON array of `names` for the passed-checks comment, with `>` and `--` escaped so the
/// HTML comment can't end early (`cargo clippy --workspace` has `--`). JSON readers see the
/// same strings.
fn passed_names_json(names: &[&str]) -> String {
    let json = serde_json::to_string(names).unwrap_or_else(|_| "[]".to_string());
    json.replace('>', "\\u003e").replace("--", "-\\u002d")
}

fn is_step(e: &serde_json::Map<String, Value>, name: &str) -> bool {
    e.get("step").and_then(Value::as_str) == Some(name)
}

impl<'a> Ctx<'a> {
    /// The last plan entry with output, its JSON string parsed (null when it isn't JSON or
    /// isn't a string).
    fn plan(&self) -> Value {
        let last = self.entries.iter().rev().find(|e| {
            is_step(e, "plan") && !matches!(e.get("structured_output"), None | Some(Value::Null))
        });
        match last {
            Some(e) if matches!(alt(e.get("structured_output")), Some(Value::String(_))) => {
                structured(e)
            }
            _ => Value::Null,
        }
    }

    /// The first implement / implement-ticket context, scrubbed.
    fn implementation(&self) -> Res<String> {
        let first = self
            .entries
            .iter()
            .find(|e| is_step(e, "implement") || is_step(e, "implement-ticket"));
        let ctx = as_text(first.and_then(|e| e.get("context")), "an implement context")?;
        Ok(scrub_paths(&scrub_untested(ctx)))
    }

    /// The last verify entry with structured output, else the last verify entry.
    fn verify(&self) -> Option<&'a serde_json::Map<String, Value>> {
        self.entries
            .iter()
            .rev()
            .find(|e| is_step(e, "verify") && alt(e.get("structured_output")).is_some())
            .or_else(|| self.entries.iter().rev().find(|e| is_step(e, "verify")))
            .copied()
    }

    /// The section after a review fix or at the approval in a repo with `checks_after_review = "quick"`
    /// (#4367), when a passed quick check or passed checks at the approval came after the last
    /// verify; `None` when verify's own result is the latest.
    fn quick_verification(&self) -> Res<Option<String>> {
        for (at, e) in self.entries.iter().enumerate().rev() {
            let o = structured(e);
            if o.is_null() {
                continue;
            }
            if is_step(e, "verify") {
                return Ok(None);
            }
            if is_step(e, "quick-check") && o.get("passed") == Some(&Value::Bool(true)) {
                return self.quick_check_section(&o).map(Some);
            }
            // The checks' result is wait-for-approval-results' when nothing was left for
            // approval-checks (#4617); after a hand-over the wait's entry has no report and the
            // loop goes on to the checks step's.
            if is_step(e, "approval-checks") || is_step(e, "wait-for-approval-results") {
                if let Some(text) = self.approval_section(&o, &self.entries[at + 1..])? {
                    return Ok(Some(text));
                }
            }
        }
        Ok(None)
    }

    fn quick_check_section(&self, o: &Value) -> Res<String> {
        let sha = o.get("head").and_then(Value::as_str);
        let sha = sha.filter(|s| is_full_sha(s));
        let at = sha.map_or(String::new(), |s| format!(" at `{s}`"));
        let checks = match alt(index(o, "checks")?) {
            None => Vec::new(),
            Some(c) => iterate(c)?,
        };
        let mut lines = Vec::new();
        for check in checks {
            if index(check, "status")?.and_then(Value::as_str) == Some("pass") {
                lines.push(check_line(check)?);
            }
        }
        let mut out = if lines.is_empty() {
            format!(
                "The last review fix changed only documents, so no check ran{at}. CI runs the \
                 full tests."
            )
        } else {
            format!(
                "The quick check after the last review fix passed{at}. CI runs the full \
                 tests.\n\n{}",
                lines.join("\n")
            )
        };
        let Some(sha) = sha else {
            return Ok(out);
        };
        if let Some(head) = self.head.filter(|h| *h != sha) {
            out.push_str(&format!(
                "\n\nCommits followed it: `{head}`, the head this section was written for, was not \
                 checked here."
            ));
        }
        out.push_str(&format!("\n\n<!-- {QUICK_CHECK_MARK} {sha} -->"));
        Ok(out)
    }

    /// What ran where on the approved commit, from `approval-checks` (or the wait step that ended
    /// the checks, `wait-for-approval-results`) and the entries `after` it;
    /// `None` when a check failed or nothing was reported.
    fn approval_section(
        &self,
        o: &Value,
        after: &[&serde_json::Map<String, Value>],
    ) -> Res<Option<String>> {
        let failed = alt(o.get("markers"))
            .and_then(Value::as_array)
            .is_some_and(|m| m.iter().any(|m| m.as_str() == Some("suites_failed")));
        let report = trim(as_text(o.get("checks_report"), "the checks' report")?);
        let evidence = as_text(o.get("checks_evidence"), "the checks' evidence")?;
        let evidence: Value = serde_json::from_str(evidence).unwrap_or(Value::Null);
        let head = evidence.get("head").and_then(Value::as_str);
        let Some(sha) = head.filter(|s| is_full_sha(s)) else {
            return Ok(None);
        };
        if failed || report.is_empty() {
            return Ok(None);
        }
        let mut out = format!(
            "CI's required checks passed on the approved commit `{sha}`. What ran where:\n\n{report}"
        );
        let device = after.iter().rev().find(|e| is_step(e, "verify-device"));
        if device.is_some_and(|e| structured(e).get("passed") == Some(&Value::Bool(true))) {
            out.push_str("\n\n`verify-device` passed on it too, on the machine.");
        }
        out.push_str(&format!("\n\n<!-- {QUICK_CHECK_MARK} {sha} -->"));
        Ok(Some(out))
    }

    fn verification(&self) -> Res<String> {
        if let Some(text) = self.quick_verification()? {
            return Ok(text);
        }
        let Some(v) = self.verify() else {
            return Ok(String::new());
        };
        let o = structured(v);
        let c = trim(as_text(v.get("context"), "verify's context")?).to_string();
        if !o.is_null() && index(&o, "passed")? == Some(&Value::Bool(true)) {
            let checks = match alt(index(&o, "checks")?) {
                None => Vec::new(),
                Some(c) => iterate(c)?,
            };
            let mut ok = Vec::new();
            let mut skipped = Vec::new();
            for check in checks {
                match index(check, "status")?.and_then(Value::as_str) {
                    Some("pass") => ok.push(check),
                    Some("skipped")
                        if index(check, "name")?
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.starts_with(TEST_WHEN_CHECK_PREFIX)) =>
                    {
                        skipped.push(check)
                    }
                    _ => {}
                }
            }
            let mut skip_lines = Vec::new();
            for check in skipped {
                skip_lines.push(check_line(check)?);
            }
            // The stages skipped because their files hadn't changed since they passed (#4116),
            // and a device stage left for the end of the review with the commit it last passed
            // on (#4117).
            let stage_lines: Vec<String> = match alt(index(&o, "stages")?) {
                None => Vec::new(),
                Some(st) => iterate(st)?
                    .into_iter()
                    .filter_map(|s| {
                        let stage = s.get("stage").and_then(Value::as_str)?;
                        let on = s
                            .get("passed_on")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|p| !p.is_empty());
                        let note = s.get("note").and_then(Value::as_str).unwrap_or("");
                        let early = note.strip_prefix(EARLY_NOTE_PREFIX);
                        // Left to the base branch's runs (#4492): it didn't run on this head,
                        // and the line says so instead of a pass.
                        if s.get("status").and_then(Value::as_str) == Some("on_base") {
                            return Some(format!(
                                "`verify-{stage}` was left to the base branch: {}.",
                                scrub_paths(note.trim())
                            ));
                        }
                        if s.get("status").and_then(Value::as_str) == Some("deferred") {
                            // The early device check (#4470): only it ran, the full one is
                            // still to run.
                            if let Some(ran) = early {
                                return Some(format!(
                                    "`verify-{stage}` ran only its early check, which isn't a \
                                     pass of the stage: {}.",
                                    scrub_paths(ran.trim())
                                ));
                            }
                            return Some(match on {
                                Some(on) => format!(
                                    "`verify-{stage}` was left for the end of the review: it \
                                     last passed at `{on}`."
                                ),
                                None => format!(
                                    "`verify-{stage}` was left for the end of the review: it \
                                     hasn't passed on this branch yet."
                                ),
                            });
                        }
                        let on = on?;
                        Some(format!(
                            "`verify-{stage}` was skipped: its files haven't changed since it \
                             passed at `{on}`."
                        ))
                    })
                    .collect(),
            };
            // The commit verify tested, when it recorded one (#4022).
            let sha = index(&o, "tested_sha")?
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_full_sha(s));
            let passed: Vec<&str> = ok
                .iter()
                .filter_map(|check| check.get("name").and_then(Value::as_str))
                .collect();
            let text = if !ok.is_empty() {
                let mut lines = Vec::new();
                for check in &ok {
                    lines.push(check_line(check)?);
                }
                lines.extend(skip_lines);
                lines.extend(stage_lines);
                let intro = match sha {
                    Some(sha) => format!("The verify step passed at `{sha}`:"),
                    None => "The verify step passed before this PR was opened:".to_string(),
                };
                format!("{intro}\n\n{}", lines.join("\n"))
            } else if !skip_lines.is_empty() || !stage_lines.is_empty() {
                // Nothing else ran (the plan skipped): verify's own line, then the skips.
                let mut rest = skip_lines;
                rest.extend(stage_lines);
                format!("{c}\n\n{}", rest.join("\n"))
            } else {
                c
            };
            let Some(sha) = sha else {
                return Ok(text);
            };
            let mut out = text;
            if ok.is_empty() {
                out = if out.is_empty() {
                    format!("Verified at `{sha}`.")
                } else {
                    format!("{out}\n\nVerified at `{sha}`.")
                };
            }
            if let Some(head) = self.head.filter(|h| *h != sha) {
                out.push_str(&format!(
                    "\n\nCommits followed it: `{head}`, the head this section was written for, \
                     was not verified."
                ));
            }
            out.push_str(&format!(
                "\n\n<!-- {VERIFIED_SHA_MARK} {sha} -->\n<!-- {VERIFIED_PASSED_MARK} {} -->",
                passed_names_json(&passed)
            ));
            return Ok(out);
        }
        if o.is_null() && c.starts_with("PASS") {
            return Ok(c);
        }
        Ok(String::new())
    }

    fn smokes_section(&self) -> Res<String> {
        let Some(v) = self.verify() else {
            return Ok(String::new());
        };
        let o = structured(v);
        let smokes = match &o {
            Value::Null => None,
            other => alt(index(other, "smokes")?),
        };
        let mut sm = Vec::new();
        if let Some(list) = smokes {
            for s in iterate(list)? {
                if s.is_object() && non_empty(index(s, "workflow")?)? {
                    sm.push(s);
                }
            }
        }
        if sm.is_empty() {
            return Ok(String::new());
        }
        let mut lines = Vec::new();
        for s in &sm {
            let field = |k: &str| s.get(k);
            let text_of = |k: &str| tostring(field(k).unwrap_or(&Value::Null));
            let mut line = format!("- `{}`", text_of("workflow"));
            if non_empty(field("reason"))? {
                line.push_str(&format!(" ({})", text_of("reason")));
            }
            line.push_str(": ");
            let run = if non_empty(field("run_id"))? {
                format!(", run `{}`", text_of("run_id"))
            } else {
                String::new()
            };
            match field("status") {
                Some(Value::String(st)) if st == "pass" => {
                    line.push_str("pass");
                    line.push_str(&run);
                }
                Some(Value::String(st)) if st == "skip" => {
                    let detail = as_text(field("detail"), "a smoke's detail")?;
                    let first = jq_split_lines(detail).first().copied().unwrap_or("");
                    line.push_str("skipped, ");
                    line.push_str(first);
                }
                _ => {
                    line.push_str("FAIL");
                    line.push_str(&run);
                }
            }
            lines.push(line);
        }
        let mut out = format!(
            "`conductor workflow validate --dry-run` from this branch's worktree:\n\n{}",
            lines.join("\n")
        );
        for s in &sm {
            let note = s.get("db_note");
            if non_empty(note)? {
                out = concat(&format!("{out}\n\nRun against "), note, "a smoke's db_note")?;
                out.push('.');
                break;
            }
        }
        Ok(out)
    }

    fn decisions(&self, plan: &Value) -> Res<String> {
        let decisions = match alt(index(plan, "decisions")?) {
            None => Vec::new(),
            Some(d) => iterate(d)?,
        };
        let mut d = Vec::new();
        for x in decisions {
            if x.is_object() && non_empty(index(x, "question")?)? {
                d.push(x);
            }
        }
        if !self.gate || d.is_empty() {
            return Ok(String::new());
        }
        let f = trim(self.feedback);
        let mut deferred = Vec::new();
        for x in &d {
            if non_empty(x.get("defers"))? {
                deferred.push(scrub_paths(as_text(
                    x.get("defers"),
                    "a decision's defers",
                )?));
            }
        }
        let mut items = Vec::new();
        for (i, x) in d.iter().enumerate() {
            let question = scrub_paths(as_text(x.get("question"), "a decision's question")?);
            let default = match alt(x.get("default")) {
                None => "none".to_string(),
                Some(v) => scrub_paths(as_text(Some(v), "a decision's default")?),
            };
            let mut item = format!("{}. {question}\n   - Default: {default}", i + 1);
            if non_empty(x.get("defers"))? {
                let defers = scrub_paths(as_text(x.get("defers"), "a decision's defers")?);
                item.push_str(&format!("\n   - Defers: {defers}"));
            }
            items.push(item);
        }
        let mut out = format!(
            "The plan gate settled these before implementation:\n\n{}",
            items.join("\n\n")
        );
        if f.is_empty() {
            out.push_str("\n\nAnswer at the gate: kept the defaults.");
            if !deferred.is_empty() {
                out.push_str("\n\nDeferred acceptance items: ");
                out.push_str(&deferred.join("; "));
            }
        } else {
            let quoted: Vec<String> = jq_split_lines(&scrub_paths(f))
                .into_iter()
                .map(|l| format!("> {l}"))
                .collect();
            out.push_str("\n\nAnswer at the gate:\n\n");
            out.push_str(&quoted.join("\n"));
            if !deferred.is_empty() {
                out.push_str("\n\nDefers (if the default was kept): ");
                out.push_str(&deferred.join("; "));
            }
        }
        Ok(out)
    }

    fn full(&self) -> Res<Option<String>> {
        let p = self.plan();
        let dc = self.decisions(&p)?;
        let i = self.implementation()?;
        let vf = self.verification()?;
        let sm = self.smokes_section()?;
        let s = scrub_paths(as_text(index(&p, "summary")?, "the plan's summary")?);
        let mut risks = Vec::new();
        if let Some(r) = alt(index(&p, "risks")?) {
            for x in iterate(r)? {
                if let Value::String(s) = x {
                    if !s.is_empty() {
                        risks.push(s.as_str());
                    }
                }
            }
        }
        if s.is_empty() && i.is_empty() {
            return Ok(None);
        }
        let mut out = if !s.is_empty() {
            format!("## Summary\n\n{s}")
        } else {
            format!("## Summary\n\n{i}")
        };
        if !s.is_empty() && !i.is_empty() {
            out.push_str(&format!("\n\n## Implementation\n\n{i}"));
        }
        if !dc.is_empty() {
            out.push_str(&format!("\n\n## Decisions\n\n{dc}"));
        }
        if !vf.is_empty() {
            out.push_str(&format!("\n\n{VERIFICATION_HEADING}\n\n{vf}"));
        }
        if !sm.is_empty() {
            out.push_str(&format!("\n\n{SMOKES_HEADING}\n\n{sm}"));
        }
        if !risks.is_empty() {
            let list: Vec<String> = risks.iter().map(|r| format!("- {r}")).collect();
            out.push_str(&format!("\n\n{RISKS_HEADING}\n\n{}", list.join("\n")));
        }
        Ok(Some(out))
    }
}

/// Put `section` (a rendered `## Smokes` section) in the PR body `body`, as update-pr-smokes.sh
/// did after a push (#3453): an existing `## Smokes` section (its heading to the next `## `
/// heading or `Closes #N` line) is dropped and runs of empty lines are squeezed to one (`cat -s`), then the
/// section goes before `## Risks and open questions`, else before a trailing
/// `Closes|Fixes|Resolves #N` line, else at the end. Every other line is kept as it was.
///
/// `body` is the PR body as gh prints it (trailing newlines don't matter); the result is the
/// body file's contents, ending in one newline.
pub fn replace_smokes_section(body: &str, section: &str) -> String {
    replace_section(body, SMOKES_HEADING, section)
}

/// Put `section` (rendered, starting with `heading`) in the PR body `body`, by the rule
/// [`replace_smokes_section`] gives for `## Smokes`: an existing `heading` section (to the
/// next `## ` heading or `Closes|Fixes|Resolves #N` line) is dropped and runs of empty lines are squeezed to one, then the
/// section goes before `## Risks and open questions`, else before a trailing
/// `Closes|Fixes|Resolves #N` line, else at the end. An empty `section` only removes the
/// existing one (#3986: the `## Removed or changed tests` section goes when the list is
/// empty). The result ends in one newline.
pub fn replace_section(body: &str, heading: &str, section: &str) -> String {
    replace_section_before(body, heading, section, &[RISKS_HEADING])
}

/// Put `section` (a rendered `## Verification` section) in the PR body `body` after a push
/// (#4022): an existing `## Verification` section is dropped as [`replace_section`] drops one,
/// then the section goes before `## Smokes`, else before `## Removed or changed tests`, else
/// before `## Risks and open questions`, else before a trailing `Closes|Fixes|Resolves #N`
/// line, else at the end, which keeps the full body's order. An empty `section` leaves the body
/// as it was: the old record is never removed without a new one. The result ends in one
/// newline.
pub fn replace_verification_section(body: &str, section: &str) -> String {
    if section.trim().is_empty() {
        return format!("{}\n", body.trim_end_matches('\n'));
    }
    replace_section_before(
        body,
        VERIFICATION_HEADING,
        section,
        &[SMOKES_HEADING, REMOVED_TESTS_HEADING, RISKS_HEADING],
    )
}

/// [`replace_section`] with the headings a new section goes before, the first one found in
/// `anchors` order winning, else a trailing Closes line, else the end.
fn replace_section_before(body: &str, heading: &str, section: &str, anchors: &[&str]) -> String {
    let section = section.trim_end_matches('\n');
    let body = body.trim_end_matches('\n');

    // Drop the old section.
    let with = format!("{body}\n");
    let mut kept: Vec<&str> = Vec::new();
    let mut skip = false;
    for line in input_lines(&with) {
        if line
            .strip_prefix(heading)
            .is_some_and(|r| r.chars().all(char::is_whitespace))
        {
            skip = true;
            continue;
        }
        if skip && (line.starts_with("## ") || closes_line(line)) {
            skip = false;
        }
        if !skip {
            kept.push(line);
        }
    }
    let rest = super::text_scrub::capture(&kept);

    // cat -s: squeeze runs of empty lines.
    let with = format!("{rest}\n");
    let mut squeezed: Vec<&str> = Vec::new();
    for line in input_lines(&with) {
        if line.is_empty() && squeezed.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        squeezed.push(line);
    }
    let rest = super::text_scrub::capture(&squeezed);
    if section.is_empty() {
        return format!("{rest}\n");
    }

    // Insert. A here-string adds the newline, so "" is one empty line.
    let lines: Vec<&str> = rest.split('\n').collect();
    let mut at = anchors
        .iter()
        .find_map(|a| lines.iter().position(|l| l.starts_with(a)));
    if at.is_none() {
        if let Some(last) = lines
            .iter()
            .rposition(|l| !l.chars().all(char::is_whitespace))
        {
            if closes_line(lines[last]) {
                at = Some(last);
            }
        }
    }
    let mut out: Vec<&str> = Vec::new();
    match at {
        None => {
            out.extend(&lines);
            out.push("");
            out.push(section);
        }
        Some(at) => {
            out.extend(&lines[..at]);
            out.push(section);
            out.push("");
            out.extend(&lines[at..]);
        }
    }
    format!("{}\n", super::text_scrub::capture(&out))
}

/// `^(Closes|Fixes|Resolves) #[0-9]+`.
fn closes_line(line: &str) -> bool {
    ["Closes #", "Fixes #", "Resolves #"].iter().any(|p| {
        line.strip_prefix(p)
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    })
}

#[cfg(test)]
mod tests;
