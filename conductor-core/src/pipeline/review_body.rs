//! What `submit-review` posts (#4729), behind `conductor pipeline review-body`: the text of the
//! review, the event to post it with, and the off-diff findings and warnings to file as issues.
//! The format of the hidden part is in [`posted_review`](super::posted_review).
//!
//! It asks GitHub nothing. What only GitHub knows comes in with [`ReviewBodyInput`], and what the
//! local git knows through [`PrHistory`].
//!
//! [`build`] works in this order, and each step sees the findings the one before left:
//!
//! 1. An answered Security finding that no person answered blocks again.
//! 2. A blocking finding or a warning in a file the PR doesn't change is dropped: reviewers
//!    sometimes report code that isn't there. One without a file stays.
//! 3. An off-diff finding on a line the PR changed becomes a note, or is dropped when a blocking
//!    finding covers it. An incremental review takes code of an earlier commit for unchanged.
//! 4. The verdict, then the text, the event and the issues.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use super::accepted_tests::short;
use super::pin::ReviewDelivery;
use super::posted_review::{self, data_marker, ReviewContent, ReviewScope};
use super::review_state::model::{
    self, iter_values, num, prefix_chars, to_jq_json, tonumber, tostring, Object, SECURITY_REVIEWER,
};
use history::{pr_range, ChangedLines};
pub use history::{GitPrHistory, PrHistory};
use sections::{key, shown, text, Review, Roster};

mod history;
mod sections;
mod since_last;

/// The most characters a body with its data has. GitHub's own limit is 65,536.
const BODY_MAX: usize = 60_000;
/// The most characters of an issue's title before the location.
const TITLE_MAX: usize = 80;

const OFF_DIFF_LABEL: &str = "conductor-off-diff";
const WARNING_LABEL: &str = "conductor-review-warning";

// --- input -------------------------------------------------------------------------------

/// The input of `review-body`. A field that can be null has to be there all the same, so that a
/// caller that forgets the reviewed commit or the notice is told, and doesn't get an approval.
#[derive(Debug, Clone, Deserialize)]
pub struct ReviewBodyInput {
    /// `review-aggregator`'s output.
    pub aggregate: Object,
    pub delivery: ReviewDelivery,
    /// Whether the account that posts the review opened the PR.
    pub own_pr: bool,
    /// The PR's base branch; null when it isn't known, and then nothing is filtered.
    #[serde(deserialize_with = "nullable")]
    pub base: Option<String>,
    /// The commit the reviewers read.
    #[serde(deserialize_with = "nullable")]
    pub reviewed_commit: Option<String>,
    /// The PR's head now; null when it couldn't be read.
    #[serde(deserialize_with = "nullable")]
    pub pr_head: Option<String>,
    pub scope: ReviewScope,
    /// `fetch-previous-round`'s output.
    #[serde(deserialize_with = "nullable")]
    pub previous_round: Option<Object>,
    pub detected: Detected,
    pub sections: SectionSwitches,
    #[serde(deserialize_with = "nullable")]
    pub pipeline_notice: Option<PipelineNotice>,
    /// What the repo's `review-body-sections` hook printed.
    #[serde(deserialize_with = "nullable")]
    pub repo_sections: Option<String>,
    /// Whether the off-diff findings and warnings are filed as issues.
    pub file_issues: bool,
    /// The issues filed so far, to link.
    #[serde(default)]
    pub filed: Vec<FiledIssue>,
}

/// What the PR changes, from the `detect-*` scripts; null when the script failed.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Detected {
    #[serde(deserialize_with = "nullable")]
    pub code: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub security: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub workflow: Option<bool>,
    /// `detect-file-types`' own words on the files that decided it.
    #[serde(default)]
    pub context: Option<String>,
}

/// The sections a repo can switch off in `[review]` of `pipeline.toml`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct SectionSwitches {
    pub skipped_reviewers: bool,
    pub coverage: bool,
    pub since_last_review: bool,
}

/// The notice on a PR that changes the pipeline that reviews it.
#[derive(Debug, Clone, Deserialize)]
pub struct PipelineNotice {
    pub text: String,
    pub withhold_approval: bool,
}

/// An issue that was filed for one of the answer's `issues`.
#[derive(Debug, Clone, Deserialize)]
pub struct FiledIssue {
    pub key: String,
    #[serde(default)]
    pub number: Option<u64>,
    pub url: String,
}

/// A field that has to be there and can be null.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

impl ReviewBodyInput {
    /// The input as JSON. An error names what is missing or wrong.
    pub fn parse(json: &str) -> Result<Self, String> {
        let mut input: Self =
            serde_json::from_str(json).map_err(|e| format!("the input can't be read: {e}"))?;
        if let ReviewScope::Incremental { paths, .. } = &mut input.scope {
            *paths = paths.take().and_then(posted_review::limited_paths);
        }
        for (name, commit) in [
            ("reviewed_commit", &input.reviewed_commit),
            ("pr_head", &input.pr_head),
        ] {
            if let Some(commit) = commit {
                if commit.len() != 40 || !posted_review::is_sha(commit) {
                    return Err(format!(
                        "the input can't be read: `{name}` is not a 40-character lowercase commit: {}",
                        json!(commit)
                    ));
                }
            }
        }
        Ok(input)
    }
}

// --- answer ------------------------------------------------------------------------------

/// The answer of `review-body`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReviewAnswer {
    pub body: String,
    pub event: ReviewEvent,
    /// The verdict, whatever the event.
    pub overall_approved: bool,
    /// Every reason the review is a comment; the first says it best. Empty for the other events.
    pub comment_reasons: Vec<CommentReason>,
    pub issues: Vec<IssueToFile>,
    pub dropped: Vec<DroppedFinding>,
    /// False when the body has no room for the data; the next `iterate-pr` then reviews in full.
    pub has_data: bool,
    /// The input's aggregate after the filters.
    pub aggregate: Object,
    /// A reviewer that should have run didn't.
    pub incomplete: bool,
    /// The PR has commits the reviewers didn't read, or that couldn't be ruled out.
    pub stale: bool,
    /// Messages for the step's log.
    #[serde(skip)]
    pub notes: Vec<String>,
}

impl ReviewAnswer {
    /// One line of JSON, as `jq -c` prints it.
    pub fn to_json(&self) -> String {
        to_jq_json(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

/// Why a review is posted as a comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentReason {
    /// The repo's delivery is `comment`.
    Delivery,
    /// Approved, but the PR changes the pipeline that reviewed it (#3293).
    PipelineChanged,
    /// Approved, but not at the PR's head (#3860).
    Stale,
    /// Approved, but a reviewer is missing (#3665).
    Incomplete,
    /// Only findings that a person has to decide block (#3986).
    NeedsSignOff,
    /// GitHub refuses to request changes on one's own PR.
    OwnPr,
}

/// An issue the caller files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueToFile {
    /// `file:line`. The title ends with `(<key>)`, by which an open issue is found again.
    pub key: String,
    pub title: String,
    pub body: String,
    /// The label for the kind of issue, then the finding's own, which come from a reviewer that
    /// read the PR: apply only those you know.
    pub labels: Vec<String>,
}

/// A finding the review leaves out, with its fields as the reviewer gave them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DroppedFinding {
    pub file: Value,
    pub line: Value,
    pub reviewer: Value,
    pub why: DropReason,
    pub severity: Value,
    pub title: Value,
    pub message: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// Its file isn't in the PR's diff.
    OutsideDiff,
    /// An off-diff finding on a line the PR changed that a blocking finding covers.
    AlreadyBlocking,
}

impl DroppedFinding {
    fn new(finding: &Value, why: DropReason) -> Self {
        let field = |key: &str| finding.get(key).cloned().unwrap_or_default();
        Self {
            file: field("file"),
            line: field("line"),
            reviewer: field("reviewer"),
            why,
            severity: field("severity"),
            title: field("title"),
            message: field("message"),
        }
    }
}

// --- building ----------------------------------------------------------------------------

/// The review of `input`. An error is an aggregate whose findings aren't lists.
pub fn build(input: &ReviewBodyInput, history: &impl PrHistory) -> Result<ReviewAnswer, String> {
    let mut notes = Vec::new();
    let mut dropped = Vec::new();
    let mut aggregate = input.aggregate.clone();
    let mut findings = Findings::read(&aggregate)?;
    findings.block_unanswered_security();

    let base = input.base.as_deref().filter(|b| !b.is_empty());
    let changed_files = changed_files(base, history);
    let mut every_finding_dropped = false;
    match &changed_files {
        Ok(files) => {
            let blocking_dropped = findings.drop_outside_diff(files, &mut dropped);
            aggregate.insert(
                "blocking_findings_dropped".to_string(),
                json!(blocking_dropped),
            );
            every_finding_dropped = blocking_dropped > 0;
        }
        Err(problem) => notes.push(format!(
            "Warning: {problem} — skipping off-diff filter, so that no legitimate finding is dropped silently."
        )),
    }
    if !findings.off_diff.is_empty() {
        if let Some(lines) = changed_lines(base, history, &mut notes) {
            findings.split_off_diff(&lines, &mut dropped);
        }
    }
    findings.write(&mut aggregate);

    let overall_approved = if !findings.blocking.is_empty() {
        false
    } else if aggregate.get("overall_approved") == Some(&Value::Bool(true)) || every_finding_dropped
    {
        true
    } else {
        // It blocked for a reason no finding shows, so the review can't approve (#3299).
        notes.push(
            "Warning: the aggregator reported overall_approved=false with no blocking findings; not approving."
                .to_string(),
        );
        false
    };
    let roster = input
        .sections
        .skipped_reviewers
        .then(|| Roster::new(&aggregate, &input.detected));
    let incomplete = roster.as_ref().is_some_and(|r| r.incomplete);
    let stale = stale_reason(input);
    if let (Some(reason), Some(commit)) = (&stale, &input.reviewed_commit) {
        notes.push(format!(
            "Stale review: {reason}. Posting it anchored to {}, never as an approval.",
            short(commit)
        ));
    }
    if input.reviewed_commit.is_none() {
        notes.push(
            "Warning: could not resolve the reviewed commit; the review carries no commit marker."
                .to_string(),
        );
    }
    let only_sign_offs =
        !findings.blocking.is_empty() && findings.blocking.iter().all(sections::is_sign_off);
    let comment_reasons = comment_reasons(
        input,
        overall_approved,
        stale.is_some(),
        incomplete,
        only_sign_offs,
    );
    let planned = if input.file_issues {
        plan_issues(&findings, &mut notes)
    } else {
        Vec::new()
    };

    let scope_line = input.sections.coverage.then(|| {
        let changed = changed_files.as_ref().ok().map(Vec::len);
        sections::scope_line(&input.scope, changed, history, &mut notes)
    });
    let previous = input.previous_round.as_ref();
    let since_last = previous
        .filter(|_| input.sections.since_last_review)
        .and_then(|previous| since_last::section(previous, &findings, history, &mut notes));
    let review = Review {
        input,
        findings: &findings,
        approved: overall_approved,
        only_sign_offs,
        roster: roster.as_ref(),
        scope_line,
        since_last,
        stale: stale.as_deref(),
        planned: &planned,
    };
    // GitHub refuses a NUL, which only a finding could bring in.
    let visible = sections::visible(&review, &mut notes).replace('\0', "");
    let content = findings.content(&aggregate, &input.scope, overall_approved, incomplete);
    let (body, has_data) = with_markers(
        &visible,
        input.reviewed_commit.as_deref(),
        &content,
        &mut notes,
    );

    Ok(ReviewAnswer {
        body,
        event: match (comment_reasons.is_empty(), overall_approved) {
            (false, _) => ReviewEvent::Comment,
            (true, true) => ReviewEvent::Approve,
            (true, false) => ReviewEvent::RequestChanges,
        },
        overall_approved,
        comment_reasons,
        issues: planned.into_iter().map(|p| p.issue).collect(),
        dropped,
        has_data,
        aggregate,
        incomplete,
        stale: stale.is_some(),
        notes,
    })
}

/// The files the PR changes, never none of them, or why they can't be told.
fn changed_files(base: Option<&str>, history: &impl PrHistory) -> Result<Vec<String>, String> {
    let base = base.ok_or("could not resolve the PR's base branch")?;
    match history.changed_files(base) {
        Ok(files) if !files.is_empty() => Ok(files),
        Ok(_) => Err(format!("git diff returned no files for {}", pr_range(base))),
        Err(e) => Err(format!("git diff {} failed ({e})", pr_range(base))),
    }
}

/// The lines the PR changes, `None` with a note when they can't be told.
fn changed_lines(
    base: Option<&str>,
    history: &impl PrHistory,
    notes: &mut Vec<String>,
) -> Option<ChangedLines> {
    let problem = match base {
        None => "PR base branch unresolved".to_string(),
        Some(base) => match history.changed_lines(base) {
            Ok(lines) if !lines.is_empty() => return Some(lines),
            Ok(_) => format!("{} adds or changes no lines", pr_range(base)),
            Err(e) => format!("git diff {} failed ({e})", pr_range(base)),
        },
    };
    notes.push(format!(
        "Warning: {problem} — off-diff findings are not checked against the PR's own lines."
    ));
    None
}

/// Why the review doesn't cover the PR's head (#3860). A head that can't be read counts: an
/// unconfirmed one never gets an approval.
fn stale_reason(input: &ReviewBodyInput) -> Option<String> {
    let reviewed = input.reviewed_commit.as_deref()?;
    match input.pr_head.as_deref() {
        None => Some("could not confirm the PR head when the review was posted".to_string()),
        Some(head) if head != reviewed => Some(format!(
            "the PR head moved from {} to {} while the reviewers ran",
            short(reviewed),
            short(head)
        )),
        Some(_) => None,
    }
}

fn comment_reasons(
    input: &ReviewBodyInput,
    approved: bool,
    stale: bool,
    incomplete: bool,
    only_sign_offs: bool,
) -> Vec<CommentReason> {
    let withheld = input
        .pipeline_notice
        .as_ref()
        .is_some_and(|notice| notice.withhold_approval);
    let by_comment = input.delivery == ReviewDelivery::Comment;
    [
        (by_comment, CommentReason::Delivery),
        (approved && withheld, CommentReason::PipelineChanged),
        (approved && stale, CommentReason::Stale),
        (approved && incomplete, CommentReason::Incomplete),
        (!approved && only_sign_offs, CommentReason::NeedsSignOff),
        (!approved && input.own_pr, CommentReason::OwnPr),
    ]
    .into_iter()
    .filter_map(|(holds, reason)| holds.then_some(reason))
    .collect()
}

/// The body with its markers, and whether the data had room in it.
fn with_markers(
    visible: &str,
    commit: Option<&str>,
    content: &ReviewContent,
    notes: &mut Vec<String>,
) -> (String, bool) {
    let without_data = posted_review::review_body(visible, commit, None);
    let length = without_data.chars().count() + data_marker(content).chars().count();
    if length <= BODY_MAX {
        let body = posted_review::review_body(visible, commit, Some(content));
        return (body, true);
    }
    notes.push(
        "Warning: review body plus review data would exceed GitHub's size cap; leaving the data out, so the next iterate-pr does a full review."
            .to_string(),
    );
    (without_data, false)
}

// --- findings ----------------------------------------------------------------------------

/// The aggregate's finding lists. The findings stay raw values, in any shape a reviewer gave them.
struct Findings {
    blocking: Vec<Value>,
    answered: Vec<Value>,
    decided: Vec<Value>,
    /// The warnings that don't block.
    warnings: Vec<Value>,
    unverified: Vec<Value>,
    fixed_elsewhere: Vec<Value>,
    /// Ruled resolved by the reviewer that raised them (#4689).
    resolved: Vec<Value>,
    /// Sign-off findings about tests a person accepted (#4312).
    accepted_sign_offs: Vec<Value>,
    /// Other findings a person accepted, which still hold (#4520).
    accepted: Vec<Value>,
    off_diff: Vec<Value>,
    /// Off-diff findings on lines the PR changed.
    in_pr_off_diff: Vec<Value>,
    /// Those of them that a blocking finding covers.
    off_diff_duplicates: Vec<Value>,
}

impl Findings {
    fn read(aggregate: &Object) -> Result<Self, String> {
        let list = |key: &str| match model::field(aggregate, key) {
            None => Ok(Vec::new()),
            Some(Value::Array(findings)) => Ok(findings.clone()),
            Some(_) => Err(format!("the aggregate's `{key}` is not a list")),
        };
        Ok(Self {
            blocking: list("blocking_findings")?,
            answered: list("answered_findings")?,
            decided: list("decided_findings")?,
            warnings: list("nonblocking_warnings")?,
            unverified: list("unverified_findings")?,
            fixed_elsewhere: list("fixed_elsewhere_findings")?,
            resolved: list("resolved_findings")?,
            accepted_sign_offs: list("accepted_sign_offs")?,
            accepted: list("accepted_findings")?,
            off_diff: list("off_diff_findings")?,
            in_pr_off_diff: Vec::new(),
            off_diff_duplicates: Vec::new(),
        })
    }

    /// Put the lists the filters change back into the aggregate.
    fn write(&self, aggregate: &mut Object) {
        for (key, list) in [
            ("blocking_findings", &self.blocking),
            ("answered_findings", &self.answered),
            ("nonblocking_warnings", &self.warnings),
            ("off_diff_findings", &self.off_diff),
            ("in_pr_off_diff_findings", &self.in_pr_off_diff),
            ("off_diff_duplicates", &self.off_diff_duplicates),
        ] {
            aggregate.insert(key.to_string(), json!(list));
        }
    }

    /// A bot's reply never clears a Security finding; only a person's does (#3624). `reblocks` in
    /// `lib-findings.sh` is the same rule for the review stop.
    fn block_unanswered_security(&mut self) {
        let (reblocked, answered) = std::mem::take(&mut self.answered)
            .into_iter()
            .partition::<Vec<_>, _>(|finding| {
                finding.get("reviewer").and_then(Value::as_str) == Some(SECURITY_REVIEWER)
                    && finding.get("answered_by_person") != Some(&Value::Bool(true))
            });
        self.answered = answered;
        self.blocking
            .extend(reblocked.into_iter().map(|mut finding| {
                if let Some(finding) = finding.as_object_mut() {
                    for key in ["answered_by", "reply", "answered_by_person"] {
                        finding.remove(key);
                    }
                }
                finding
            }));
    }

    /// Drop the blocking findings and warnings in files that aren't in `files`, and say how many
    /// of them blocked. One without a file name stays.
    fn drop_outside_diff(&mut self, files: &[String], dropped: &mut Vec<DroppedFinding>) -> usize {
        let mut filter = |findings: &mut Vec<Value>| {
            let before = findings.len();
            findings.retain(|finding| {
                let file = finding.get("file").and_then(Value::as_str);
                let stays = file.is_none_or(|f| f.is_empty() || files.iter().any(|x| x == f));
                if !stays {
                    dropped.push(DroppedFinding::new(finding, DropReason::OutsideDiff));
                }
                stays
            });
            before - findings.len()
        };
        let blocking = filter(&mut self.blocking);
        filter(&mut self.warnings);
        blocking
    }

    /// Take the off-diff findings on lines the PR changed out of the list.
    fn split_off_diff(&mut self, changed: &ChangedLines, dropped: &mut Vec<DroppedFinding>) {
        for finding in std::mem::take(&mut self.off_diff) {
            if !on_changed_line(&finding, changed) {
                self.off_diff.push(finding);
            } else if self.blocking.iter().any(|b| covers(b, &finding)) {
                dropped.push(DroppedFinding::new(&finding, DropReason::AlreadyBlocking));
                self.off_diff_duplicates.push(finding);
            } else {
                self.in_pr_off_diff.push(finding);
            }
        }
    }

    /// What the review's data holds.
    fn content(
        &self,
        aggregate: &Object,
        scope: &ReviewScope,
        overall_approved: bool,
        incomplete: bool,
    ) -> ReviewContent {
        ReviewContent {
            overall_approved,
            incomplete,
            scope: scope.clone(),
            reviewed_by: model::text(aggregate, "reviewed_by")
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect(),
            summary: model::text(aggregate, "summary"),
            blocking_findings: self.blocking.clone(),
            answered_findings: self.answered.clone(),
            decided_findings: self.decided.clone(),
            nonblocking_warnings: self.warnings.clone(),
            unverified_findings: self.unverified.clone(),
            accepted_findings: self.accepted.clone(),
        }
    }
}

fn on_changed_line(finding: &Value, changed: &ChangedLines) -> bool {
    let line = finding.get("line").and_then(tonumber).map(|n| num(&n));
    let ranges = changed.get(&text(finding, "file"));
    line.zip(ranges).is_some_and(|(line, ranges)| {
        ranges
            .iter()
            .any(|(first, last)| *first as f64 <= line && line <= *last as f64)
    })
}

/// Whether a blocking finding says what an off-diff one does: the same file, and the same line or
/// the same reviewer.
fn covers(blocking: &Value, off_diff: &Value) -> bool {
    let same = |key: &str| {
        let field = |finding: &Value| finding.get(key).map(tostring).unwrap_or("null".to_string());
        field(blocking) == field(off_diff)
    };
    same("file") && (same("line") || same("reviewer"))
}

// --- issues ------------------------------------------------------------------------------

/// An issue to file, with what its line in the review says.
struct PlannedIssue {
    issue: IssueToFile,
    /// The issue's title without the location.
    finding_title: String,
    severity: String,
    is_warning: bool,
}

/// The issues to file: the off-diff findings, then the warnings, one for each location. A
/// suggestion isn't worth one, and a warning without a file has no location to find it by again
/// (#3722).
fn plan_issues(findings: &Findings, notes: &mut Vec<String>) -> Vec<PlannedIssue> {
    let mut planned: Vec<PlannedIssue> = Vec::new();
    let off_diff = findings.off_diff.iter().map(|f| (f, false));
    let warnings = findings.warnings.iter().map(|f| (f, true));
    for (finding, is_warning) in off_diff.chain(warnings) {
        let (label, kind) = match is_warning {
            true => (WARNING_LABEL, "non-blocking warning"),
            false => (OFF_DIFF_LABEL, "off-diff"),
        };
        let (key, severity) = (key(finding), shown(finding, "severity"));
        if is_warning && text(finding, "file").is_empty() {
            notes.push("Warning: not filing a warning with no file location.".to_string());
            continue;
        }
        if severity == "suggestion" {
            notes.push(format!(
                "Skipping suggestion-severity {kind} finding: {key} (not filed as issue)"
            ));
            continue;
        }
        if planned.iter().any(|p| p.issue.key == key) {
            notes.push(format!(
                "Skipping {kind} finding: {key} already gets an issue"
            ));
            continue;
        }
        let finding_title = match is_warning {
            true => warning_title(&text(finding, "message")),
            false => shown(finding, "title").trim_end_matches('\n').to_string(),
        };
        let own_labels = iter_values(finding.get("labels")).into_iter();
        planned.push(PlannedIssue {
            issue: IssueToFile {
                title: format!("{finding_title} ({key})"),
                body: format!(
                    "**Severity:** {severity}\n**Location:** {key}\n**Found by:** {}\n\n{}",
                    shown(finding, "reviewer"),
                    shown(finding, "message").trim_end_matches('\n')
                ),
                labels: std::iter::once(label)
                    .chain(own_labels.filter_map(Value::as_str))
                    .filter(|label| !label.is_empty())
                    .map(str::to_string)
                    .collect(),
                key,
            },
            finding_title,
            severity,
            is_warning,
        });
    }
    planned
}

/// A warning has no title: its message's first sentence, without the suggested fix, cut to
/// [`TITLE_MAX`] characters.
fn warning_title(message: &str) -> String {
    const FIX: &str = " Suggested fix: ";
    let message = message.strip_suffix('\n').unwrap_or(message);
    // Only a fix that runs to the end is cut.
    let fix = message
        .match_indices(FIX)
        .map(|(at, _)| at)
        .find(|at| !message[*at..].contains('\n'));
    let message = &message[..fix.unwrap_or(message.len())];
    let first_line = message.lines().next().unwrap_or_default();
    let sentence = first_line.char_indices().find_map(|(at, c)| {
        let end = at + c.len_utf8();
        let ends = matches!(c, '.' | '!' | '?')
            && message[end..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace);
        ends.then(|| &message[..end])
    });
    let title = sentence.unwrap_or(message).trim_end_matches('\n');
    if title.is_empty() {
        "Review warning".to_string()
    } else if title.chars().count() > TITLE_MAX {
        format!("{}…", prefix_chars(title, TITLE_MAX - 1))
    } else {
        title.to_string()
    }
}

#[cfg(test)]
mod tests;
