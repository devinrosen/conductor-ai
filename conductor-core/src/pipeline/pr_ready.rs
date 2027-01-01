//! What the merge check's rules may answer, and the fixed floor under them (#4126), behind
//! `conductor pipeline pr-ready-check`.
//!
//! The rules, `pr-ready-rules` in the pipeline base or a repo's own, read the facts
//! ([`super::pr_facts`]) and print one [`Decision`]. [`check`] returns the decision that counts:
//!
//! - rules that failed, printed nothing, or printed something that isn't a [`Decision`] refuse, and
//!   the message names the file, its layer and the field;
//! - `ready` becomes `refuse` when a point of the floor holds. No repo can change these. Any other
//!   decision passes, because nothing is merged on it;
//! - a fact that a point needs and that couldn't be read counts against `ready`.
//!
//! It runs no process and reads no file.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::accepted_tests::short;
use super::pr_facts::{Checks, CoversHead, EarlierAcceptance, EndedAcceptance, PrFacts, PrState};
use super::review_state::model::{prefix_chars, to_jq_json};

/// The rule that a refusal of the floor names.
const FLOOR_RULE: &str = "floor";
/// The most characters of a wrong value in a message.
const MAX_VALUE: usize = 100;

// --- the decision ------------------------------------------------------------------------

/// What the merge check's rules print: one decision with every reason for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub decision: DecisionKind,
    /// The first one is what a person reads as the reason; the others are notes.
    #[schemars(length(min = 1))]
    pub reasons: Vec<Reason>,
    /// What the merge gate asks a person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask: Vec<Ask>,
    /// The review that follows. `review_again` needs one. With `bring_in_base`, null means that
    /// accepted findings still cover the merged head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<NextReview>,
    /// The review blocks with findings an agent may fix, and the merge gate asks a person about none
    /// of them: prepare-merge runs its one iterate-pr round (#4655). Left out when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_round: bool,
}

/// When rules disagree, the first of these wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// The PR isn't merged.
    Refuse,
    /// The base is merged into the branch first.
    BringInBase,
    /// The PR is reviewed again first.
    ReviewAgain,
    /// Required checks still run.
    WaitForChecks,
    /// The check passes.
    Ready,
}

impl DecisionKind {
    const ALL: [Self; 5] = [
        Self::Refuse,
        Self::BringInBase,
        Self::ReviewAgain,
        Self::WaitForChecks,
        Self::Ready,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::BringInBase => "bring_in_base",
            Self::ReviewAgain => "review_again",
            Self::WaitForChecks => "wait_for_checks",
            Self::Ready => "ready",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reason {
    /// The name of the rule that gives it.
    pub rule: String,
    pub text: String,
}

/// A question for the person at the merge gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Ask {
    /// The PR changes these files of the review pipeline. Empty when the review couldn't check.
    PipelineChange { files: Vec<String> },
    /// The review blocks because the PR removes or flips a test.
    RemovedTest {
        finding: AskedFinding,
        /// The acceptance of a finding about the same test at an earlier commit, only to show.
        earlier: Option<EarlierAcceptance>,
    },
    /// The review blocks on a finding a person accepted, and a file it is about changed since.
    AcceptedFinding {
        finding: AskedFinding,
        /// That acceptance, and what changed.
        earlier: EndedAcceptance,
    },
}

/// A finding as the merge gate shows and records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskedFinding {
    pub reviewer: String,
    pub file: String,
    /// Null when the finding names no line.
    pub line: Option<u32>,
    pub severity: String,
    pub message: String,
}

/// The review that follows a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NextReview {
    /// The whole PR.
    Full,
    /// The commits since the last review.
    Incremental {
        /// The commit it starts after.
        #[schemars(regex(pattern = r"^[0-9a-f]{40}$"))]
        since: String,
    },
    /// What was changed by hand in merges of the base, and the PR's own files.
    Resolution {
        /// The commit it starts after.
        #[schemars(regex(pattern = r"^[0-9a-f]{40}$"))]
        since: String,
    },
}

impl NextReview {
    const KINDS: [&'static str; 3] = ["full", "incremental", "resolution"];
}

// --- the answer --------------------------------------------------------------------------

/// The answer of `conductor pipeline pr-ready-check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    /// The decision that counts.
    pub decision: Decision,
    /// Why it isn't the rules' own; empty when it is.
    pub floor: Vec<FloorPoint>,
}

impl Checked {
    /// One line of JSON, as `jq -c` prints it.
    pub fn to_json(&self) -> String {
        to_jq_json(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FloorPoint {
    pub code: FloorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FloorCode {
    PrNotOpen,
    HeadNotPushed,
    HeadNotReviewed,
    RequiredCheckFailed,
    PipelineChangeNotApproved,
    FactUnreadable,
    RulesFailed,
    DecisionInvalid,
}

/// How the rules ended.
#[derive(Debug, Clone, Copy)]
pub struct RulesRun<'a> {
    pub stdout: &'a str,
    pub exit: i32,
    /// The file that ran.
    pub file: &'a Path,
    /// The scripts folder of the pipeline base, when the repo pins one.
    pub base_scripts: Option<&'a Path>,
}

impl RulesRun<'_> {
    /// The file and its layer, as messages name them: `pr-ready-rules.py (repo)`.
    fn name(&self) -> String {
        let layer = match self.base_scripts {
            Some(base) if self.file.starts_with(base) => "base",
            _ => "repo",
        };
        let name = self.file.file_name().unwrap_or(self.file.as_os_str());
        format!("{} ({layer})", name.to_string_lossy())
    }
}

/// The decision that counts, given the facts and what the rules made of them.
pub fn check(facts: &PrFacts, rules: &RulesRun) -> Checked {
    let decision = match rules_decision(rules) {
        Ok(decision) => decision,
        Err(point) => return refused(vec![point]),
    };
    if decision.decision != DecisionKind::Ready {
        return Checked {
            decision,
            floor: Vec::new(),
        };
    }
    let points = Floor {
        facts,
        points: Vec::new(),
    }
    .points(&decision.ask);
    if points.is_empty() {
        return Checked {
            decision,
            floor: points,
        };
    }
    refused(points)
}

fn refused(floor: Vec<FloorPoint>) -> Checked {
    let reasons = floor.iter().map(|point| Reason {
        rule: FLOOR_RULE.to_string(),
        text: point.message.clone(),
    });
    Checked {
        decision: Decision {
            decision: DecisionKind::Refuse,
            reasons: reasons.collect(),
            ask: Vec::new(),
            review: None,
            fix_round: false,
        },
        floor,
    }
}

// --- the floor ---------------------------------------------------------------------------

struct Floor<'a> {
    facts: &'a PrFacts,
    points: Vec<FloorPoint>,
}

impl Floor<'_> {
    /// Every point that keeps the PR from being ready.
    fn points(mut self, ask: &[Ask]) -> Vec<FloorPoint> {
        let facts = self.facts;
        // Every other fact is about this PR.
        let Some(pr) = &facts.pr else {
            self.unreadable("pr");
            return self.points;
        };
        if pr.state != PrState::Open {
            self.add(
                FloorCode::PrNotOpen,
                format!("PR #{} is not open", pr.number),
            );
        } else if pr.draft {
            self.add(
                FloorCode::PrNotOpen,
                format!("PR #{} is a draft", pr.number),
            );
        }
        match &facts.local_head {
            None => self.unreadable("local_head"),
            Some(local) if *local != pr.head => self.add(
                FloorCode::HeadNotPushed,
                format!(
                    "local branch ({}) is not the PR head ({}); pull or push first",
                    short(local),
                    short(&pr.head)
                ),
            ),
            Some(_) => {}
        }
        self.head_reviewed(pr.number, &pr.head);
        self.checks_passed();
        self.pipeline_change_approved(ask);
        self.points
    }

    /// A trusted review covers the head, or a person's recorded answer does.
    fn head_reviewed(&mut self, number: u64, head: &str) {
        let facts = self.facts;
        let answers = [
            facts.acceptance.as_ref().map(|a| &a.covers_head),
            facts.sign_off.as_ref().map(|s| &s.covers_head),
            facts.gate_sign_off.as_ref().map(|s| &s.covers_head),
        ];
        let covers =
            |covers: &Option<CoversHead>| covers.as_ref().is_some_and(CoversHead::covers_head);
        if answers.into_iter().flatten().any(covers) {
            return;
        }
        match &facts.review {
            None if self.is_unreadable("review") => self.unreadable("review"),
            None => self.add(
                FloorCode::HeadNotReviewed,
                format!("no conductor review by a trusted author on PR #{number}"),
            ),
            Some(review) if covers(&review.covers_head) => {}
            Some(review) if review.covers_head.is_none() => {
                self.unreadable("review.covers_head");
            }
            Some(review) => self.add(
                FloorCode::HeadNotReviewed,
                format!(
                    "last conductor review ({}) doesn't cover head {}",
                    short(review.commit.as_deref().unwrap_or("no commit")),
                    short(head)
                ),
            ),
        }
    }

    fn checks_passed(&mut self) {
        match &self.facts.checks {
            None => self.unreadable("checks"),
            // Even one that an infrastructure error failed: its rerun must pass first.
            Some(Checks::Reported { failed, .. }) if !failed.is_empty() => {
                let names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
                self.add(
                    FloorCode::RequiredCheckFailed,
                    format!("required check failing: {}", names.join(", ")),
                );
            }
            Some(Checks::Reported { .. } | Checks::NoneExpected) => {}
        }
    }

    /// A person approved the changes to the review pipeline, or is asked about them at the merge
    /// gate that is still to come.
    fn pipeline_change_approved(&mut self, ask: &[Ask]) {
        let facts = self.facts;
        let signed_off = |covers: &Option<CoversHead>| match covers {
            Some(covers) if covers.covers_head() => true,
            Some(CoversHead::HandChangedBaseMerges { pipeline_files, .. }) => {
                pipeline_files.is_empty()
            }
            _ => false,
        };
        let approved = facts.github_approval.is_some()
            || facts.request.signed_off
            || (facts.gate_sign_off.as_ref()).is_some_and(|s| signed_off(&s.covers_head))
            || (facts.sign_off.as_ref()).is_some_and(|s| signed_off(&s.covers_head));
        let request = &facts.request;
        let gate_to_come = (request.confirm || request.ask_sign_off) && !request.after_gate;
        let asked = ask.iter().any(|a| matches!(a, Ask::PipelineChange { .. }));
        if approved || (gate_to_come && asked) {
            return;
        }
        let withheld = facts
            .review
            .as_ref()
            .is_some_and(|r| r.approval_withheld.is_some());
        let what = match &facts.pipeline_files {
            Some(files) if !files.is_empty() => {
                let first: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
                format!("review pipeline changed ({})", first.join(", "))
            }
            _ if withheld => "review pipeline changed".to_string(),
            Some(_) => return,
            None => return self.unreadable("pipeline_files"),
        };
        if self.is_unreadable("github_approval") {
            self.unreadable("github_approval");
        }
        self.add(
            FloorCode::PipelineChangeNotApproved,
            format!("{what}; a person must approve, or re-run with confirm=true"),
        );
    }

    fn is_unreadable(&self, fact: &str) -> bool {
        self.facts.unreadable.iter().any(|u| u.fact == fact)
    }

    fn unreadable(&mut self, fact: &str) {
        let gap = self.facts.unreadable.iter().find(|u| u.fact == fact);
        let why = gap.map_or("the facts don't have it", |u| u.message.as_str());
        self.add(
            FloorCode::FactUnreadable,
            format!("could not read {fact}: {why}"),
        );
    }

    fn add(&mut self, code: FloorCode, message: String) {
        self.points.push(FloorPoint { code, message });
    }
}

// --- reading the rules' answer -----------------------------------------------------------

fn rules_decision(rules: &RulesRun) -> Result<Decision, FloorPoint> {
    let failed = |how: String| FloorPoint {
        code: FloorCode::RulesFailed,
        message: format!("{} {how}", rules.name()),
    };
    if rules.exit != 0 {
        return Err(failed(format!(
            "exited {} and gave no decision",
            rules.exit
        )));
    }
    if rules.stdout.trim().is_empty() {
        return Err(failed("printed nothing and gave no decision".to_string()));
    }
    let invalid = |why: String| FloorPoint {
        code: FloorCode::DecisionInvalid,
        message: format!("{} printed no valid decision: {why}", rules.name()),
    };
    let value: Value =
        serde_json::from_str(rules.stdout).map_err(|e| invalid(format!("it is not JSON: {e}")))?;
    read_decision(&At::root(&value)).map_err(invalid)
}

/// A value in the rules' answer, with its path, which an error names.
struct At<'a> {
    path: String,
    /// `None` when the key is missing.
    value: Option<&'a Value>,
}

impl<'a> At<'a> {
    fn root(value: &'a Value) -> Self {
        Self {
            path: String::new(),
            value: Some(value),
        }
    }

    fn wrong<T>(&self, must: &str) -> Result<T, String> {
        let name = match self.path.as_str() {
            "" => "the answer".to_string(),
            path => format!("`{path}`"),
        };
        Err(match self.value {
            None => format!("{name} is missing"),
            Some(value) => {
                let got = prefix_chars(&value.to_string(), MAX_VALUE);
                format!("{name} must be {must}, got {got}")
            }
        })
    }

    /// The object, which may have only `keys`.
    fn object(&self, keys: &[&str]) -> Result<Object<'a, '_>, String> {
        let Some(Value::Object(map)) = self.value else {
            return self.wrong("an object");
        };
        if let Some(key) = map.keys().find(|k| !keys.contains(&k.as_str())) {
            let path = self.join(&prefix_chars(key, MAX_VALUE));
            return Err(format!("`{path}` is no field of a decision"));
        }
        Ok(Object { at: self, map })
    }

    fn join(&self, key: &str) -> String {
        match self.path.as_str() {
            "" => key.to_string(),
            path => format!("{path}.{key}"),
        }
    }

    fn list(&self) -> Result<Vec<At<'a>>, String> {
        let Some(Value::Array(items)) = self.value else {
            return self.wrong("a list");
        };
        let items = items.iter().enumerate().map(|(i, value)| At {
            path: format!("{}[{i}]", self.path),
            value: Some(value),
        });
        Ok(items.collect())
    }

    fn text(&self) -> Result<String, String> {
        match self.value {
            Some(Value::String(text)) => Ok(text.clone()),
            _ => self.wrong("a string"),
        }
    }

    fn flag(&self) -> Result<bool, String> {
        match self.value {
            Some(Value::Bool(flag)) => Ok(*flag),
            _ => self.wrong("true or false"),
        }
    }

    /// A text that says something.
    fn words(&self) -> Result<String, String> {
        match self.value {
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
            _ => self.wrong("a string that is not empty"),
        }
    }

    fn one_of<T: Copy>(&self, all: &[T], name: fn(T) -> &'static str) -> Result<T, String> {
        let value = self.value.and_then(Value::as_str);
        match all.iter().find(|item| Some(name(**item)) == value) {
            Some(item) => Ok(*item),
            None => {
                let names: Vec<&str> = all.iter().map(|item| name(*item)).collect();
                self.wrong(&format!("one of {}", names.join(", ")))
            }
        }
    }

    fn is_null(&self) -> bool {
        self.value == Some(&Value::Null)
    }
}

struct Object<'a, 'p> {
    at: &'p At<'a>,
    map: &'a Map<String, Value>,
}

impl<'a> Object<'a, '_> {
    fn key(&self, key: &str) -> At<'a> {
        At {
            path: self.at.join(key),
            value: self.map.get(key),
        }
    }

    /// A key that may be left out or null.
    fn optional(&self, key: &str) -> Option<At<'a>> {
        let at = self.key(key);
        (at.value.is_some() && !at.is_null()).then_some(at)
    }
}

fn read_decision(at: &At) -> Result<Decision, String> {
    let object = at.object(&["decision", "reasons", "ask", "review", "fix_round"])?;
    let decision = object
        .key("decision")
        .one_of(&DecisionKind::ALL, DecisionKind::name)?;
    let reasons = object.key("reasons");
    let list = reasons.list()?;
    if list.is_empty() {
        return reasons.wrong("a list with at least one reason");
    }
    let reasons: Result<Vec<Reason>, String> = list.iter().map(read_reason).collect();
    let ask: Result<Vec<Ask>, String> = match object.optional("ask") {
        Some(ask) => ask.list()?.iter().map(read_ask).collect(),
        None => Ok(Vec::new()),
    };
    let decision = Decision {
        decision,
        reasons: reasons?,
        ask: ask?,
        review: object
            .optional("review")
            .map(|r| read_review(&r))
            .transpose()?,
        fix_round: match object.optional("fix_round") {
            Some(flag) => flag.flag()?,
            None => false,
        },
    };
    if decision.decision == DecisionKind::ReviewAgain && decision.review.is_none() {
        return Err("`review` is missing, which `review_again` needs".to_string());
    }
    Ok(decision)
}

fn read_reason(at: &At) -> Result<Reason, String> {
    let object = at.object(&["rule", "text"])?;
    Ok(Reason {
        rule: object.key("rule").words()?,
        text: object.key("text").words()?,
    })
}

fn read_ask(at: &At) -> Result<Ask, String> {
    let object = at.object(&["kind", "files", "finding", "earlier"])?;
    let kinds = ["pipeline_change", "removed_test", "accepted_finding"];
    let kind = object.key("kind").one_of(&kinds, |kind| kind)?;
    if kind == "pipeline_change" {
        let object = at.object(&["kind", "files"])?;
        let files = object.key("files").list()?;
        let files: Result<Vec<String>, String> = files.iter().map(At::text).collect();
        return Ok(Ask::PipelineChange { files: files? });
    }
    let object = at.object(&["kind", "finding", "earlier"])?;
    let finding = read_finding(&object.key("finding"))?;
    let earlier = object.key("earlier");
    if kind == "accepted_finding" {
        let earlier = read_ended(&earlier)?;
        return Ok(Ask::AcceptedFinding { finding, earlier });
    }
    Ok(Ask::RemovedTest {
        finding,
        earlier: if earlier.is_null() {
            None
        } else {
            Some(read_earlier(&earlier)?)
        },
    })
}

fn read_finding(at: &At) -> Result<AskedFinding, String> {
    let object = at.object(&["reviewer", "file", "line", "severity", "message"])?;
    let line = object.key("line");
    Ok(AskedFinding {
        reviewer: object.key("reviewer").text()?,
        file: object.key("file").words()?,
        line: match line.value {
            Some(Value::Null) => None,
            Some(number) => match number.as_u64().map(u32::try_from) {
                Some(Ok(number)) => Some(number),
                _ => return line.wrong("a whole number or null"),
            },
            None => return line.wrong("a whole number or null"),
        },
        severity: object.key("severity").text()?,
        message: object.key("message").text()?,
    })
}

fn read_earlier(at: &At) -> Result<EarlierAcceptance, String> {
    let object = at.object(&["commit", "accepted_by", "accepted_at", "file_changed"])?;
    let changed = object.key("file_changed");
    Ok(EarlierAcceptance {
        commit: object.key("commit").words()?,
        accepted_by: object.key("accepted_by").text()?,
        accepted_at: object.key("accepted_at").text()?,
        file_changed: match changed.value {
            Some(Value::Null) => None,
            Some(Value::Bool(changed)) => Some(*changed),
            _ => return changed.wrong("true, false or null"),
        },
    })
}

fn read_ended(at: &At) -> Result<EndedAcceptance, String> {
    let keys = [
        "commit",
        "accepted_by",
        "accepted_at",
        "changed_files",
        "diff",
    ];
    let object = at.object(&keys)?;
    let changed = object.key("changed_files");
    let files = changed.list()?;
    if files.is_empty() {
        return changed.wrong("a list with at least one file");
    }
    let files: Result<Vec<String>, String> = files.iter().map(At::words).collect();
    Ok(EndedAcceptance {
        commit: object.key("commit").words()?,
        accepted_by: object.key("accepted_by").text()?,
        accepted_at: object.key("accepted_at").text()?,
        changed_files: files?,
        diff: object.key("diff").text()?,
    })
}

fn read_review(at: &At) -> Result<NextReview, String> {
    let object = at.object(&["kind", "since"])?;
    let kind = object.key("kind").one_of(&NextReview::KINDS, |kind| kind)?;
    let since = object.key("since");
    if kind == "full" {
        return if since.value.is_none() || since.is_null() {
            Ok(NextReview::Full)
        } else {
            since.wrong("left out or null with a full review")
        };
    }
    let is_commit = |text: &&str| {
        text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let Some(since) = since.value.and_then(Value::as_str).filter(is_commit) else {
        return since.wrong("a commit of 40 characters");
    };
    let since = since.to_string();
    Ok(if kind == "incremental" {
        NextReview::Incremental { since }
    } else {
        NextReview::Resolution { since }
    })
}

#[cfg(test)]
mod tests;
