//! Typed models for the review data the pipeline passes around (#3707): a `prior_contexts`
//! entry, a reviewer's output, and the aggregate `aggregate-reviews.sh` emits.
//!
//! The input side stays lenient on purpose. A reviewer's output is model output and the
//! engine's entries come from every step of a workflow, so the readers below follow the jq
//! they replaced: `(.x // "") | tostring` for a text field, `(.x // 0) | tonumber? // 0` for a
//! line, and an iteration (`[]?`) that yields an array's elements or an object's values and
//! nothing for anything else.
//!
//! The output side is derive structs in jq's key order: serde_json is built without
//! `preserve_order` here, so a `Map` would sort the keys and change the bytes the callers see.

use serde::Serialize;
use serde_json::{Map, Number, Value};

/// A JSON object, as parsed.
pub type Object = Map<String, Value>;

/// Parse the engine's `prior_contexts` JSON. `None` when it isn't a JSON array.
pub fn parse_prior_contexts(text: &str) -> Option<Vec<Value>> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(entries)) => Some(entries),
        _ => None,
    }
}

/// One `prior_contexts` entry: `{step, iteration, context, markers, structured_output}`.
///
/// Entries from a called workflow look the same: the engine passes a child workflow's own
/// steps up to its parent, one level only, followed by the call's summary entry, whose step
/// is the workflow's name and which has no structured output (#3681).
#[derive(Debug, Clone, Default)]
pub struct PriorContextEntry {
    /// The step name, when it is a string.
    pub step: Option<String>,
    pub context: Value,
    pub markers: Value,
    pub structured_output: Value,
}

impl PriorContextEntry {
    /// The entry an object holds; `None` for anything else.
    pub fn from_value(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        Some(Self {
            step: o.get("step").and_then(Value::as_str).map(str::to_string),
            context: o.get("context").cloned().unwrap_or(Value::Null),
            markers: o.get("markers").cloned().unwrap_or(Value::Null),
            structured_output: o.get("structured_output").cloned().unwrap_or(Value::Null),
        })
    }

    pub fn is_step(&self, name: &str) -> bool {
        self.step.as_deref() == Some(name)
    }

    /// The aggregator's reading: a **string** `structured_output` that parses to an object,
    /// else a `context` string that does (an object `structured_output` is not read).
    pub fn parsed(&self) -> Option<Object> {
        string_json_obj(&self.structured_output).or_else(|| string_json_obj(&self.context))
    }

    /// Both aggregator candidates in order, for the reviewer output rule.
    pub fn parsed_candidates(&self) -> Vec<Object> {
        [
            string_json_obj(&self.structured_output),
            string_json_obj(&self.context),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// hook-context's reading: `structured_output` as a JSON string that parses to an object,
    /// or an object as it is.
    pub fn structured_object(&self) -> Option<Object> {
        match &self.structured_output {
            Value::Object(o) => Some(o.clone()),
            other => string_json_obj(other),
        }
    }
}

/// jq's `(.markers // []) | index(m) != null`: an array holding `m`, or a string containing
/// it. Any other type made the jq fail. The one reading of a markers value, for the
/// aggregator and hook-context.
pub fn has_marker(markers: &Value, m: &str) -> Result<bool, String> {
    match alt(Some(markers)) {
        None => Ok(false),
        Some(Value::Array(a)) => Ok(a.iter().any(|x| x.as_str() == Some(m))),
        Some(Value::String(s)) => Ok(s.contains(m)),
        Some(Value::Object(o)) if !o.contains_key(m) => Ok(false),
        Some(_) => Err("a reviewer entry's markers are neither an array nor a string".to_string()),
    }
}

/// A finding's severity. Anything a reviewer writes that is neither is dropped on input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    Warning,
}

impl Severity {
    pub fn is_critical(self) -> bool {
        self == Severity::Critical
    }

    /// As it is written in JSON.
    pub fn name(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
        }
    }

    /// Critical is the higher one.
    pub fn rank(self) -> u8 {
        match self {
            Severity::Critical => 2,
            Severity::Warning => 1,
        }
    }

    /// `critical` for true, else `warning`.
    pub fn from_critical(critical: bool) -> Self {
        if critical {
            Severity::Critical
        } else {
            Severity::Warning
        }
    }

    /// A JSON `severity` value: `critical` when it is the string `"critical"`, otherwise
    /// `warning` (missing, another string or another type), as the jq read it.
    pub fn of_value(value: Option<&Value>) -> Self {
        Self::from_critical(
            value.and_then(Value::as_str).and_then(Self::parse) == Some(Severity::Critical),
        )
    }

    /// `critical` and `warning` read; anything else is `None`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "critical" => Some(Severity::Critical),
            "warning" => Some(Severity::Warning),
            _ => None,
        }
    }
}

/// The reviewer whose findings only a person can set aside.
pub const SECURITY_REVIEWER: &str = "Security";

/// The only reviewer whose findings can be sign-off ones (#3986): it judges the citations.
pub const TEST_COVERAGE_REVIEWER: &str = "Test Coverage";

/// Whether a finding of this reviewer and severity can be set aside only by a person's
/// reply, and never by a plan decision: Security's and critical ones.
pub fn needs_person(reviewer: &str, severity: Severity) -> bool {
    reviewer == SECURITY_REVIEWER || severity.is_critical()
}

fn string_json_obj(v: &Value) -> Option<Object> {
    match v {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(o)) => Some(o),
            _ => None,
        },
        _ => None,
    }
}

/// A reviewer's output (the review-findings schema): it counts only with a boolean
/// `approved`; anything else is unreadable and blocks. The finding lists stay raw values and
/// are read leniently by the aggregator.
#[derive(Debug, Clone)]
pub struct ReviewerOutput {
    pub approved: bool,
    pub findings: Value,
    pub off_diff_findings: Value,
    /// Its rulings on its own findings of the previous round (#4689); null when it gave none.
    pub previous: Value,
    pub summary: Value,
}

impl ReviewerOutput {
    /// The first candidate with a boolean `approved`.
    pub fn from_entry(entry: &PriorContextEntry) -> Option<Self> {
        entry
            .parsed_candidates()
            .into_iter()
            .find_map(|o| Self::from_object(&o))
    }

    pub fn from_object(o: &Object) -> Option<Self> {
        let approved = o.get("approved")?.as_bool()?;
        Some(Self {
            approved,
            findings: o.get("findings").cloned().unwrap_or(Value::Null),
            off_diff_findings: o.get("off_diff_findings").cloned().unwrap_or(Value::Null),
            previous: o.get("previous").cloned().unwrap_or(Value::Null),
            summary: o.get("summary").cloned().unwrap_or(Value::Null),
        })
    }

    /// An approval with no findings: a reviewer carried from the disputed review.
    pub fn carried_approval() -> Self {
        Self {
            approved: true,
            findings: Value::Array(Vec::new()),
            off_diff_findings: Value::Array(Vec::new()),
            previous: Value::Array(Vec::new()),
            summary: Value::Null,
        }
    }
}

// --- jq-compatible readers ------------------------------------------------------------------

/// jq's `//`: the value unless it is missing, `null` or `false`.
pub fn alt(v: Option<&Value>) -> Option<&Value> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(v) => Some(v),
    }
}

/// `.key // empty` on an object.
pub fn field<'a>(o: &'a Object, key: &str) -> Option<&'a Value> {
    alt(o.get(key))
}

/// jq's `tostring`: a string as is, anything else as compact JSON.
pub fn tostring(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `(.key // "") | tostring`.
pub fn text(o: &Object, key: &str) -> String {
    field(o, key).map(tostring).unwrap_or_default()
}

/// `(.key // 0) | tonumber? // 0`.
pub fn number(o: &Object, key: &str) -> Number {
    field(o, key)
        .and_then(tonumber)
        .unwrap_or_else(|| Number::from(0))
}

/// jq's `tonumber?`: a number as is, a numeric string parsed, `None` otherwise.
pub fn tonumber(v: &Value) -> Option<Number> {
    match v {
        Value::Number(n) => Some(n.clone()),
        Value::String(s) => parse_number(s),
        _ => None,
    }
}

fn parse_number(s: &str) -> Option<Number> {
    if let Ok(i) = s.parse::<i64>() {
        return Some(Number::from(i));
    }
    // A JSON number literal keeps the literal's form ("12.0" stays a float).
    if let Ok(Value::Number(n)) = serde_json::from_str::<Value>(s) {
        return Some(n);
    }
    s.parse::<f64>().ok().and_then(Number::from_f64)
}

/// A number as a double, for comparisons and arithmetic.
pub fn num(n: &Number) -> f64 {
    n.as_f64().unwrap_or(0.0)
}

/// jq's `.[]?`: an array's elements or an object's values; nothing for anything else.
pub fn iter_values(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Object(o)) => o.values().collect(),
        _ => Vec::new(),
    }
}

/// `(.key // []) | .[]? | objects`.
pub fn objects<'a>(o: Option<&'a Object>, key: &str) -> Vec<&'a Object> {
    iter_values(o.and_then(|o| field(o, key)))
        .into_iter()
        .filter_map(Value::as_object)
        .collect()
}

/// jq's `.[0:n]` on a string: the first `n` code points.
pub fn prefix_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Compact JSON as `jq -c` prints it: serde_json's output with U+007F escaped, the one
/// character jq escapes and serde_json doesn't. It can only occur inside a string.
pub fn to_jq_json<T: Serialize>(value: &T) -> String {
    let s = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    if s.contains('\u{7f}') {
        s.replace('\u{7f}', "\\u007f")
    } else {
        s
    }
}

// --- output ------------------------------------------------------------------------------

/// A finding in `blocking_findings`, `answered_findings`, `decided_findings` or
/// `nonblocking_warnings`. The optional fields appear in this order, as jq's `+` appended them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub reviewer: String,
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    /// The plan decision the finding disputes (decided findings only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<Number>,
    pub message: String,
    /// The short SHA of the review a previous-round finding came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also_raised_by: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by_person: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Only a person can clear it (#3986): an uncited removed or flipped test. submit-review
    /// posts the review as a COMMENT and iterate-pr's review-stop stops for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_off: Option<bool>,
}

impl Finding {
    pub fn new(
        reviewer: &str,
        file: &str,
        line: Number,
        severity: Severity,
        message: String,
    ) -> Self {
        Self {
            reviewer: reviewer.to_string(),
            file: file.to_string(),
            line,
            severity,
            decision: None,
            message,
            carried_from: None,
            also_raised_by: None,
            answered_by: None,
            reply: None,
            answered_by_person: None,
            labels: None,
            sign_off: None,
        }
    }

    /// Whether it needs a person's sign-off (#3986).
    pub fn is_sign_off(&self) -> bool {
        self.sign_off == Some(true)
    }
}

/// A finding object's `sign_off`: `Some(true)` only for the JSON `true`.
pub fn sign_off_of(o: &Object) -> Option<bool> {
    (o.get("sign_off") == Some(&Value::Bool(true))).then_some(true)
}

/// A previous-round finding that may be fixed (#3749): listed, not blocking. `in_other_file`
/// is set when its cited file didn't change, so the fix would be in another file (#3783).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnverifiedFinding {
    pub reviewer: String,
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    pub carried_from: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_change: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_other_file: Option<bool>,
    pub message: String,
}

/// A settled previous-round finding, listed with the reason: fixed in another file than the one
/// it cites (#3783), or ruled resolved by the reviewer that raised it (#4689).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettledFinding {
    pub reviewer: String,
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    pub carried_from: String,
    pub reason: String,
    pub message: String,
}

/// A sign-off finding whose tests a person already accepted (#4312): listed, not blocking.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AcceptedSignOff {
    pub reviewer: String,
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    pub message: String,
    /// Who accepted the tests, comma separated.
    pub accepted_by: String,
    /// The short SHAs of the commits they were accepted at, comma separated.
    pub accepted_commit: String,
}

/// Any other finding a person accepted, which still holds (#4520): listed, not blocking.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AcceptedReviewFinding {
    pub reviewer: String,
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    pub message: String,
    /// The review a previous-round finding came from, which the next round compares its file with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also_raised_by: Option<Vec<String>>,
    pub accepted_by: String,
    /// The short SHA of the commit it was accepted at.
    pub accepted_commit: String,
}

/// A finding about code outside the diff, deduplicated by (file, line).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OffDiffFinding {
    pub file: String,
    pub line: Number,
    pub severity: Severity,
    pub title: String,
    pub message: String,
    pub reviewer: String,
    pub labels: Vec<String>,
}

/// The disputed review the carried reviewers come from (#3720).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CarriedFrom {
    pub review_id: String,
    pub head: String,
}

/// The review-aggregator output (its schema fields plus the markers a script step can't
/// derive), in the key order of the jq it replaced.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Aggregate {
    pub markers: Vec<String>,
    pub reviewed_by: String,
    pub carried_reviewers: Vec<String>,
    pub blocking_findings: Vec<Finding>,
    pub answered_findings: Vec<Finding>,
    pub decided_findings: Vec<Finding>,
    pub off_diff_findings: Vec<OffDiffFinding>,
    pub nonblocking_warnings: Vec<Finding>,
    pub unverified_findings: Vec<UnverifiedFinding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixed_elsewhere_findings: Vec<SettledFinding>,
    /// Ruled resolved by the reviewer that raised them, with its reason (#4689). Absent when
    /// empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_findings: Vec<SettledFinding>,
    /// Absent when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub accepted_sign_offs: Vec<AcceptedSignOff>,
    /// Absent when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub accepted_findings: Vec<AcceptedReviewFinding>,
    pub overall_approved: bool,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<CarriedFrom>,
    pub context: String,
}

/// The fail-closed aggregate for an aggregation error: one blocking finding, never approval.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AggregateError {
    pub markers: Vec<String>,
    pub context: String,
    pub reviewed_by: String,
    pub blocking_findings: Vec<Finding>,
    pub answered_findings: Vec<Finding>,
    pub decided_findings: Vec<Finding>,
    pub off_diff_findings: Vec<OffDiffFinding>,
    pub nonblocking_warnings: Vec<Finding>,
    pub unverified_findings: Vec<UnverifiedFinding>,
    pub overall_approved: bool,
    pub summary: String,
}

impl AggregateError {
    pub fn new(msg: &str) -> Self {
        Self {
            markers: vec![
                "has_review_issues".into(),
                "has_blocking_findings".into(),
                "has_warnings".into(),
            ],
            context: format!("Review aggregation failed: {msg}"),
            reviewed_by: String::new(),
            blocking_findings: vec![Finding::new(
                "Aggregator",
                "",
                Number::from(0),
                Severity::Warning,
                format!("The review could not be aggregated: {msg}"),
            )],
            answered_findings: Vec::new(),
            decided_findings: Vec::new(),
            off_diff_findings: Vec::new(),
            nonblocking_warnings: Vec::new(),
            unverified_findings: Vec::new(),
            overall_approved: false,
            summary: format!("Review aggregation failed: {msg}"),
        }
    }
}
