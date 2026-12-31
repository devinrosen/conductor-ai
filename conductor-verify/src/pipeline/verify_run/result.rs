//! Verify's result (#4114): the FLOW_OUTPUT fields verify.sh emitted, unchanged, plus `stage`
//! and `stages`, and the [`Recorder`] that builds them the way verify.sh's `record` and `emit`
//! did.
//!
//! - `context`: `FAIL:` and one block per failing check, `\n[<name> (<N> s)] <summary>` and
//!   its detail, cut to `[output] context_chars` characters, then `\nPASS: <names>.`; or
//!   `PASS: <names>.` (`no checks ran`), or `PASS: <the plan's skip message>`.
//! - `failures`: the failure signature (#3486), `<check>: <item>` per item of a failing check
//!   (the check name alone when it has none), sorted, unique, capped at
//!   `[output] max_failures`; `failure_count` counts them all.
//! - `leaky`: `<check>: <test>` per LEAK test (#3535), sorted, unique.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::pipeline::verify_config::{OutputSettings, Stage};

/// The FLOW_OUTPUT markers around the result.
pub const FLOW_OUTPUT_START: &str = "<<<FLOW_OUTPUT>>>";
pub const FLOW_OUTPUT_END: &str = "<<<END_FLOW_OUTPUT>>>";

/// One check: `{name, status, summary, seconds}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub name: String,
    /// `pass`, `fail` or `skipped`.
    pub status: String,
    pub summary: String,
    /// Whole seconds; 0 for a skipped check.
    pub seconds: u64,
}

/// One stage's line in `stages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageStatus {
    pub stage: Stage,
    /// `pass`, `fail`, `not_run`, `deferred` for a device stage left for the end of a review
    /// (#4117), or `on_base` for a device stage left to the base branch's runs (#4492); the
    /// last two count as a pass.
    pub status: String,
    pub seconds: u64,
    /// `nothing to run` for a stage without checks; `skipped: files unchanged since it passed
    /// at <short sha>` for a stage skipped because its files still hold (#4116); `deferred:
    /// left for the end of the review; …` for a deferred stage (#4117); `the device suites
    /// didn't run on this head: …` for an `on_base` stage (#4492).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The commit a skipped stage's checks passed on (#4116), or the commit a deferred or
    /// `on_base` stage last passed on (#4117, #4492); `None` for a stage that ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed_on: Option<String>,
}

/// Verify's result, the FLOW_OUTPUT object. The fields before `stage` are verify.sh's, in its
/// order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub markers: Vec<String>,
    pub context: String,
    pub passed: bool,
    pub checks: Vec<CheckRecord>,
    /// smoke-workflows' entries, as it printed them (key order kept).
    #[serde(default)]
    pub smokes: Vec<Box<RawValue>>,
    pub failures: Vec<String>,
    pub failure_count: usize,
    #[serde(default)]
    pub leaky: Vec<String>,
    #[serde(default)]
    pub fix_checks: String,
    #[serde(default)]
    pub tested_sha: String,
    #[serde(default)]
    pub load_at_start: String,
    /// `lint`, `build`, `test`, `device`, or `all` for a run without `--stage` and a summary.
    pub stage: String,
    #[serde(default)]
    pub stages: Vec<StageStatus>,
}

impl VerifyResult {
    /// The result printed between the FLOW_OUTPUT markers, one line of JSON.
    pub fn flow_output(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|e| {
            format!("{{\"markers\":[\"has_failures\"],\"context\":\"FAIL: verify could not print its result: {e}\",\"passed\":false,\"checks\":[],\"failures\":[\"verify\"],\"failure_count\":1,\"stage\":\"all\"}}")
        });
        format!("{FLOW_OUTPUT_START}\n{json}\n{FLOW_OUTPUT_END}\n")
    }
}

/// A failing check's block of the context.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FailBlock {
    name: String,
    seconds: u64,
    summary: String,
    detail: String,
}

/// The checks of a run or a stage, as verify.sh's `record` collected them.
#[derive(Debug, Clone, Default)]
pub struct Recorder {
    pub checks: Vec<CheckRecord>,
    fails: Vec<FailBlock>,
    sig: Vec<String>,
    pub leaky: Vec<String>,
    pub smokes: Vec<Box<RawValue>>,
}

impl Recorder {
    /// Record check `name`. A failure adds its signature entries: `items` (blank ones dropped),
    /// each as `<name>: <item>`, or `name` alone when `items` is empty; and its context block,
    /// with `detail` under the header when not empty.
    pub fn record(
        &mut self,
        name: &str,
        status: &str,
        summary: &str,
        seconds: u64,
        detail: &str,
        items: &[String],
    ) {
        self.checks.push(CheckRecord {
            name: name.to_string(),
            status: status.to_string(),
            summary: summary.to_string(),
            seconds,
        });
        if status != "fail" {
            return;
        }
        if items.join("\n").is_empty() {
            self.sig.push(name.to_string());
        } else {
            self.sig.extend(
                items
                    .iter()
                    .flat_map(|i| i.lines())
                    .filter(|l| !l.is_empty())
                    .map(|l| format!("{name}: {l}")),
            );
        }
        self.fails.push(FailBlock {
            name: name.to_string(),
            seconds,
            summary: summary.to_string(),
            detail: detail.to_string(),
        });
    }

    /// A pass.
    pub fn pass(&mut self, name: &str, summary: &str, seconds: u64) {
        self.record(name, "pass", summary, seconds, "", &[]);
    }

    /// A skip (0 seconds).
    pub fn skip(&mut self, name: &str, summary: &str) {
        self.record(name, "skipped", summary, 0, "", &[]);
    }

    /// A failure.
    pub fn fail(
        &mut self,
        name: &str,
        summary: &str,
        seconds: u64,
        detail: &str,
        items: &[String],
    ) {
        self.record(name, "fail", summary, seconds, detail, items);
    }

    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.status == "fail")
    }

    /// The status of check `name`, if recorded.
    pub fn status_of(&self, name: &str) -> Option<&str> {
        self.checks
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.status.as_str())
    }

    /// The detail check `name` failed with, if it failed.
    pub fn fail_detail(&self, name: &str) -> Option<&str> {
        self.fails
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.detail.as_str())
    }

    /// Append `other`'s checks after this one's.
    pub fn extend(&mut self, other: Recorder) {
        self.checks.extend(other.checks);
        self.fails.extend(other.fails);
        self.sig.extend(other.sig);
        self.leaky.extend(other.leaky);
        if !other.smokes.is_empty() {
            self.smokes = other.smokes;
        }
    }

    /// `FAIL:` and the failing checks' blocks, uncut.
    pub fn fail_text(&self) -> String {
        let mut s = String::from("FAIL:");
        for f in &self.fails {
            s.push_str(&format!("\n[{} ({} s)] {}", f.name, f.seconds, f.summary));
            if !f.detail.is_empty() {
                s.push('\n');
                s.push_str(&f.detail);
            }
        }
        s
    }

    /// The context: see the module doc. `skip` is the plan's message when it skipped the checks.
    pub fn context(&self, skip: Option<&str>, output: &OutputSettings) -> String {
        context_from(&self.checks, &self.fail_text(), skip, output)
    }

    /// The finished result of these checks.
    pub fn result(
        &self,
        skip: Option<&str>,
        common: &Common,
        stage: &str,
        stages: Vec<StageStatus>,
    ) -> VerifyResult {
        let passed = !self.failed();
        let (failures, failure_count) =
            signature(self.sig.iter().cloned(), common.output.max_failures);
        VerifyResult {
            markers: if passed {
                Vec::new()
            } else {
                vec!["has_failures".to_string()]
            },
            context: self.context(skip, &common.output),
            passed,
            checks: self.checks.clone(),
            smokes: self.smokes.clone(),
            failures,
            failure_count,
            leaky: unique_sorted(self.leaky.iter().cloned()),
            fix_checks: common.fix_checks.clone(),
            tested_sha: common.tested_sha.clone(),
            load_at_start: common.load_at_start.clone(),
            stage: stage.to_string(),
            stages,
        }
    }
}

/// The fields every result of a run shares.
#[derive(Debug, Clone, Default)]
pub struct Common {
    pub fix_checks: String,
    pub tested_sha: String,
    pub load_at_start: String,
    pub output: OutputSettings,
}

/// `name (N s)` of each passing check, comma-separated.
pub fn pass_names(checks: &[CheckRecord]) -> String {
    checks
        .iter()
        .filter(|c| c.status == "pass")
        .map(|c| format!("{} ({} s)", c.name, c.seconds))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The context from the checks and the uncut FAIL text (see the module doc).
pub fn context_from(
    checks: &[CheckRecord],
    fail_text: &str,
    skip: Option<&str>,
    output: &OutputSettings,
) -> String {
    let passes = pass_names(checks);
    if !checks.iter().any(|c| c.status == "fail") {
        return match skip {
            Some(s) => format!("PASS: {s}"),
            None if passes.is_empty() => "PASS: no checks ran.".to_string(),
            None => format!("PASS: {passes}."),
        };
    }
    let mut ctx: String = fail_text.chars().take(output.context_chars).collect();
    if !passes.is_empty() {
        ctx.push_str(&format!("\nPASS: {passes}."));
    }
    ctx
}

/// Sorted, unique.
pub fn unique_sorted(items: impl Iterator<Item = String>) -> Vec<String> {
    items
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The signature entries sorted and unique, the first `max`, and how many there are.
pub fn signature(items: impl Iterator<Item = String>, max: usize) -> (Vec<String>, usize) {
    let all = unique_sorted(items);
    let n = all.len();
    (all.into_iter().take(max).collect(), n)
}

/// `json` with the whitespace outside strings removed, as `jq -c` prints it (key order kept).
pub fn compact_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut in_str = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// The JSON object of a FLOW_OUTPUT block in `text`, else `text` itself, trimmed.
pub fn flow_output_json(text: &str) -> &str {
    if let Some(start) = text.find(FLOW_OUTPUT_START) {
        let rest = &text[start + FLOW_OUTPUT_START.len()..];
        let end = rest.find(FLOW_OUTPUT_END).unwrap_or(rest.len());
        return rest[..end].trim();
    }
    text.trim()
}
