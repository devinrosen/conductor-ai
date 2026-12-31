//! The review swarm's aggregate (#3064), behind `conductor pipeline review-state` (#3707).
//!
//! `.conductor/scripts/aggregate-reviews.sh` runs as review-pr's `review-aggregator` step and
//! calls this; before #3707 it was a 300-line jq program, where a missing or renamed field read
//! as `null` and the step carried on. [`aggregate`] is a pure function of the engine's
//! `prior_contexts` and the `[review] warnings_block` setting (which the script reads with
//! `review_setting`), and prints byte for byte what the jq printed (the golden tests compare
//! every old fixture case). The rules:
//!
//! - Reviewer entries are found by convention (#3544): every step named `review-*` except
//!   review-reply-check and review-aggregator, plus validate-workflows ([`reviewers`]). A
//!   retried reviewer counts by its last entry; reviewers are listed in step-name order. A
//!   reviewer blocks when it has the has_review_issues marker or any critical/warning finding.
//!   A reviewer whose output can't be parsed or has no boolean `approved`, or that doesn't
//!   approve but lists no finding, gets a blocking finding saying so.
//! - A disputed-only re-review (#3720) adds the last select-reviewers entry's
//!   `carried_reviewers` that no reviewer of this round reports under, as approvals with no
//!   findings, and outputs `carried_reviewers` and `carried_from`.
//! - review-reply-check's `answered` findings move to `answered_findings` when a trusted
//!   author (owner, member, collaborator, or an app) actually replied about the file; a
//!   Security or critical finding needs a person (#3624), flagged `answered_by_person`.
//! - Every blocking finding of the previous review (fetch-previous-round, #3587) that its
//!   reviewer didn't raise again is settled or carried as blocking. The reviewer that raised it
//!   rules on it first (#4689), in its output's `previous` list:
//!   - `resolved` settles it (`resolved_findings`) when git shows a change since the review that
//!     raised it, in the cited file or another one. A Security or critical finding also needs
//!     review-reply-check's `fixed`. A `resolved` that doesn't count is no ruling.
//!   - `open` carries it with the reviewer's reason, unless a trusted reply answered it.
//!   - No ruling (it gave none, didn't run, was carried or is unreadable): review-reply-check
//!     decides, by the rules below.
//! - Without a ruling a finding is fixed (and git shows the file changed), fixed in another file
//!   (#3783), answered, unverified (#3749: may be fixed, listed, not blocking), or carried. One
//!   check, `let_go`, says when the last word may be the reviewer's silence: git shows a change
//!   in the cited file or another one, the reviewer that raised the finding ran again with
//!   readable output and didn't raise it (not even off-diff), and it is neither Security nor
//!   critical. It decides whether these count, and otherwise the finding is carried:
//!   - `fixed` when the cited file didn't change;
//!   - `unverified`;
//!   - `open` as unverified (#3866), when fetch-previous-round says its evidence was incomplete
//!     (`evidence_complete: false`) and review-reply-check quoted no line that is in the file at
//!     git HEAD ([`HeadFiles`]: its `quote`, looked for in `quote_file` and the cited file). A
//!     quote found at HEAD, or a file git couldn't read, keeps it blocking.
//! - A carried `open` finding whose cited file changed and whose reply check gave a reason
//!   reads "partly fixed in <sha>: <reason>" instead of "neither fixed nor answered" (#4289):
//!   `<sha>` is fetch-previous-round's `last_change`, else HEAD's short sha. It still blocks.
//! - A finding tagged `decision: N` within 1..decision_count of fetch-plan-decisions only
//!   disputes a plan decision (#3484) and moves to `decided_findings`, unless it is Security
//!   or critical.
//! - A `sign_off` finding (#3986: an uncited removed or flipped test, which only a person can
//!   clear) counts only from Test Coverage, is always critical, keeps the flag into the next
//!   round and never merges with an ordinary finding. A previous-round one is set aside only
//!   when detect-removed-tests made a complete list this round (`removed_tests_listed`) and
//!   Test Coverage ran again with readable output and didn't raise it (it re-judges the whole
//!   list, so a citation a person added clears it); a "fixed" reply check or a `resolved` ruling
//!   never settles it, and an `open` ruling keeps it.
//!   Otherwise it is carried, and only a person's own reply answers it (not an agent's or
//!   conductor's post under the same login).
//! - A sign-off finding, fresh or from the previous round, whose tests a person accepted moves
//!   to `accepted_sign_offs` and doesn't block (#4312). The `accepted-tests` step says which of
//!   the listed tests are accepted; when a finding is about no listed test, or about one that
//!   isn't accepted, it blocks as before. With that step's list, a reply counts for a listed
//!   test only through the acceptance it recorded, so it never covers a test removed later.
//! - Any other finding a person accepted moves to `accepted_findings` and doesn't block while its
//!   file, and every file its text names, is the same as at the accepted commit (#4520). The
//!   `accepted-tests` step lists those that hold, from conductor's own records
//!   ([`super::accepted_findings`]). A previous-round finding is compared with them before anything
//!   else, so neither a ruling nor a reply matters, and a new finding nearby doesn't take its
//!   place. A finding of this round counts only when it is the same to the letter.
//! - Blocking findings that different reviewers raise about one problem merge (#3482).
//! - With `warnings_block` false (#3722), warnings move to `nonblocking_warnings` after the
//!   merge; the synthetic findings always block.
//! - Off-diff findings are deduplicated by (file, line), keeping the higher severity.

pub mod model;
pub mod reviewers;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde_json::{Number, Value};

pub use model::{
    has_marker, needs_person, parse_prior_contexts, to_jq_json, AcceptedEntry, Aggregate,
    AggregateError, CarriedFrom, Finding, Object, OffDiffFinding, PriorContextEntry,
    ReviewerOutput, SettledFinding, Severity, UnverifiedFinding, SECURITY_REVIEWER,
    TEST_COVERAGE_REVIEWER,
};
pub use reviewers::{
    derived_name, is_reviewer_step, reviewer_info, reviewer_step, ReviewerInfo, REVIEWERS,
};

use super::accepted_findings::same_finding;
use super::accepted_tests::{short, AboutTest, AcceptedTest, HeldAcceptance, ListedTest};
use crate::github::TRUSTED_ASSOCIATIONS;
use crate::workflow::review_acceptance::{AcceptedFinding, FindingAcceptance};
use model::{
    alt, field, iter_values, num, number, objects, prefix_chars, sign_off_of, text, tonumber,
    tostring,
};

/// The error when `prior_contexts` can't be read.
pub const NOT_AN_ARRAY: &str = "PRIOR_CONTEXTS is empty or not a JSON array";
/// The error when no reviewer reported.
pub const NO_REVIEWER: &str = "no reviewer output was found in prior_contexts";

/// Two findings this many lines apart or fewer can be one problem.
const MERGE_WINDOW: f64 = 10.0;

/// Files as they are at git HEAD, for the quote check of an `open` previous-round finding
/// (#3866). `Ok(None)` when the path isn't in HEAD; `Err` when git couldn't read it, which
/// counts as a found quote (the finding keeps blocking).
pub trait HeadFiles {
    fn read(&self, path: &str) -> Result<Option<String>, String>;

    /// HEAD's short sha, for a partly fixed finding with no `last_change` (#4289); `None`
    /// when git can't tell.
    fn short_head(&self) -> Option<String> {
        None
    }
}

/// [`HeadFiles`] from `git show HEAD:<path>` in the current directory, cached per path.
#[derive(Debug, Default)]
pub struct GitHead {
    cache: RefCell<BTreeMap<String, Result<Option<String>, String>>>,
    short: OnceLock<Option<String>>,
}

impl GitHead {
    pub fn new() -> Self {
        Self::default()
    }
}

/// A path the quote check may read: relative, inside the repo, and not an option.
fn readable_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('-')
        && !path.contains('\0')
        && !path.split('/').any(|seg| seg == "..")
}

impl HeadFiles for GitHead {
    fn read(&self, path: &str) -> Result<Option<String>, String> {
        if !readable_path(path) {
            return Ok(None);
        }
        if let Some(hit) = self.cache.borrow().get(path) {
            return hit.clone();
        }
        let got = git_show_head(path);
        self.cache
            .borrow_mut()
            .insert(path.to_string(), got.clone());
        got
    }

    fn short_head(&self) -> Option<String> {
        self.short.get_or_init(git_short_head).clone()
    }
}

/// `git rev-parse --short HEAD` in the current directory, the same length as
/// fetch-previous-round's `%h`.
fn git_short_head() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !sha.is_empty()).then_some(sha)
}

fn git_show_head(path: &str) -> Result<Option<String>, String> {
    let out = Command::new("git")
        .arg("show")
        .arg(format!("HEAD:{path}"))
        .output()
        .map_err(|e| format!("git show could not run: {e}"))?;
    if out.status.success() {
        return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // A path that isn't in HEAD (deleted, never committed, or only on disk).
    if err.contains("does not exist in")
        || err.contains("exists on disk, but not in")
        || (err.contains("path '") && err.contains("does not exist"))
    {
        return Ok(None);
    }
    Err(format!("git show HEAD:{path} failed: {}", err.trim()))
}

/// The aggregate when it could not be computed: the fail-closed error aggregate as one line
/// of JSON, and the reason (for stderr). The caller decides the exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewStateFailure {
    pub json: String,
    pub message: String,
}

/// The output of `conductor pipeline review-state --format json`: the aggregate as one line
/// of JSON, or the fail-closed [`ReviewStateFailure`]. Same shape as `hook_context_json`:
/// `Ok` is the line to print, `Err` carries what to say about it.
pub fn review_state_json(
    prior_contexts: &str,
    warnings_block: bool,
    head: &dyn HeadFiles,
) -> Result<String, ReviewStateFailure> {
    match aggregate_text(prior_contexts, warnings_block, head) {
        Ok(agg) => Ok(to_jq_json(&agg)),
        Err(message) => Err(ReviewStateFailure {
            json: to_jq_json(&AggregateError::new(&message)),
            message,
        }),
    }
}

/// [`aggregate`] over the raw `PRIOR_CONTEXTS` text.
pub fn aggregate_text(
    prior_contexts: &str,
    warnings_block: bool,
    head: &dyn HeadFiles,
) -> Result<Aggregate, String> {
    if prior_contexts.trim().is_empty() {
        return Err(NOT_AN_ARRAY.to_string());
    }
    let entries = parse_prior_contexts(prior_contexts).ok_or_else(|| NOT_AN_ARRAY.to_string())?;
    aggregate(&entries, warnings_block, head)
}

/// One reviewer of this round: fresh (ran) or carried from the disputed review.
#[derive(Debug, Clone)]
struct Rev {
    step: String,
    name: String,
    labels: Vec<String>,
    out: Option<ReviewerOutput>,
    marker_blocks: bool,
}

/// Whether a finding object is a sign-off one: the flag counts only from Test Coverage.
fn sign_off_from(reviewer: &str, o: &Object) -> Option<bool> {
    sign_off_of(o).filter(|_| reviewer == TEST_COVERAGE_REVIEWER)
}

/// A finding on its way through the stages, with the fields that never reach the output.
#[derive(Debug, Clone)]
struct Work {
    f: Finding,
    symbols: BTreeSet<String>,
    always_block: bool,
}

/// What a reviewer says about a finding it raised in the previous round (#4689).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RulingStatus {
    /// Fixed, or no longer worth a change.
    Resolved,
    Open,
}

/// One entry of a reviewer's `previous` list.
#[derive(Debug, Clone)]
struct Ruling {
    /// The display name of the reviewer whose output it is in.
    reviewer: String,
    file: String,
    line: Number,
    status: RulingStatus,
    reason: String,
}

/// The rulings of the reviewers that ran this round with readable output. An entry with an
/// unknown status is no ruling.
fn rulings_of(fresh: &[Rev]) -> Vec<Ruling> {
    let mut rulings = Vec::new();
    for r in fresh {
        let Some(out) = &r.out else { continue };
        for raw in iter_values(alt(Some(&out.previous))) {
            let Some(o) = raw.as_object() else { continue };
            let status = match text(o, "status").as_str() {
                "resolved" => RulingStatus::Resolved,
                "open" => RulingStatus::Open,
                _ => continue,
            };
            rulings.push(Ruling {
                reviewer: r.name.clone(),
                file: text(o, "file"),
                line: number(o, "line"),
                status,
                reason: text(o, "reason"),
            });
        }
    }
    rulings
}

/// A finding of the previous round, as fetch-previous-round gave it.
#[derive(Debug, Clone)]
struct Raised<'a> {
    f: Finding,
    /// The other reviewers whose findings were merged into it.
    also: Vec<String>,
    entry: &'a Object,
}

impl<'a> Raised<'a> {
    fn new(entry: &'a Object) -> Self {
        let mut f = Finding::new(
            &text(entry, "reviewer"),
            &text(entry, "file"),
            number(entry, "line"),
            Severity::of_value(field(entry, "severity")),
            text(entry, "message"),
        );
        let also: Vec<String> = iter_values(field(entry, "also_raised_by"))
            .into_iter()
            .map(tostring)
            .collect();
        // A group that also holds another reviewer's finding is an ordinary one.
        if also.is_empty() {
            f.sign_off = sign_off_from(&f.reviewer, entry);
        }
        if f.is_sign_off() {
            f.severity = Severity::Critical;
        }
        Self { f, also, entry }
    }

    /// Whether `r` is an `open` ruling on it, by any reviewer that raised it.
    fn ruled_open_by(&self, r: &Ruling) -> bool {
        r.status == RulingStatus::Open
            && at_finding(&r.file, &r.line, &self.f)
            && (r.reviewer == self.f.reviewer || self.also.contains(&r.reviewer))
    }
}

/// The ruling on a previous-round finding: an `open` one of any reviewer that raised it wins,
/// else its own reviewer's `resolved`. A place has to match exactly, since a near one could be
/// another finding's.
fn ruling_on<'a>(rulings: &'a [Ruling], raised: &Raised) -> Option<&'a Ruling> {
    rulings
        .iter()
        .find(|r| raised.ruled_open_by(r))
        .or_else(|| {
            rulings.iter().find(|r| {
                r.status == RulingStatus::Resolved
                    && r.reviewer == raised.f.reviewer
                    && at_finding(&r.file, &r.line, &raised.f)
            })
        })
}

/// A previous-round finding and how it was settled.
#[derive(Debug, Clone)]
struct Prev {
    f: Finding,
    state: PrevState,
    carried_from: String,
    answered_by: String,
    reply: String,
    answered_by_person: bool,
    /// The ruling's reason when the ruling decided, else review-reply-check's.
    reason: String,
    last_change: String,
    /// The cited file didn't change, but git shows that other files did.
    elsewhere: bool,
    /// review-reply-check said open, but the evidence was cut and no quote was found (#3866).
    downgraded_open: bool,
    /// Why git couldn't read a file for the quote check, when it couldn't (#3866).
    quote_error: Option<String>,
    /// review-reply-check's status was `open` (#4289).
    said_open: bool,
    /// fetch-previous-round says the cited file changed (#4289).
    file_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrevState {
    Covered,
    /// Its reviewer ruled it resolved (#4689).
    Resolved,
    /// A reviewer that raised it ruled it open (#4689).
    RuledOpen,
    Fixed,
    /// Fixed in another file; the cited one didn't change (#3783).
    FixedElsewhere,
    Answered,
    Unverified,
    Unconfirmed,
    Open,
    /// A sign-off finding Test Coverage judged again from a full list and didn't raise (#3986).
    SignOffCleared,
    /// About tests a person accepted (#4312), or accepted itself and still holding (#4520).
    Accepted,
}

/// A reply from someone whose reply can set a finding aside.
#[derive(Debug, Clone)]
struct TrustedReply {
    author: String,
    author_type: String,
    path: String,
    body: String,
    at: String,
    url: String,
}

/// What an agent's comment starts with: agents can post under the developer's own login.
const AGENT_PREFIXES: [&str; 3] = ["[Pushback on", "[Clarify on", "[Checked for"];
/// The start of every marker conductor puts in what it posts.
const CONDUCTOR_MARKER: &str = "<!-- conductor-";

/// Written by a person: not an app's, an agent's or conductor's own post. The one rule for
/// `TrustedReply` and for the merge check's `answered_by` (`pr_facts`), so they can't drift.
pub(super) fn written_by_person(author: &str, author_type: &str, body: &str) -> bool {
    author_type != "Bot"
        && !author.ends_with("[bot]")
        && !body.contains(CONDUCTOR_MARKER)
        && !AGENT_PREFIXES
            .iter()
            .any(|p| body.trim_start().starts_with(p))
}

impl TrustedReply {
    fn is_persons_own(&self) -> bool {
        written_by_person(&self.author, &self.author_type, &self.body)
    }
}

/// The removed and flipped tests at HEAD and which of them a person accepted, from this round's
/// `accepted-tests` step (#4312). Empty without a readable list.
#[derive(Debug, Default)]
struct AcceptedList {
    tests: Vec<ListedTest>,
    /// The acceptance of each of `tests`.
    accepted: Vec<Option<AcceptedTest>>,
    /// A reply counts for a listed test only through its recorded acceptance. False when
    /// fetch-pr-replies didn't say which commit was reviewed, so none could be recorded.
    replies_recorded: bool,
}

/// Whether the tests a sign-off finding is about are accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Acceptance {
    /// It is about no listed test.
    Unknown,
    /// At least one of its tests isn't accepted.
    Open,
    /// Who accepted its tests, and at which commits.
    Accepted { by: String, commit: String },
}

impl AcceptedList {
    fn read(step: Option<&Object>, replies: Option<&Object>) -> Self {
        let Some(step) = step.filter(|o| text(o, "accepted_tests_listed") == "true") else {
            return Self::default();
        };
        fn list<T: serde::de::DeserializeOwned>(o: &Object, key: &str) -> Option<Vec<T>> {
            serde_json::from_value(o.get(key)?.clone()).ok()
        }
        let (Some(held), Some(open)) = (
            list::<HeldAcceptance>(step, "accepted_tests"),
            list::<ListedTest>(step, "open_tests"),
        ) else {
            return Self::default();
        };
        let mut out = Self {
            replies_recorded: replies.is_some_and(|r| !text(r, "replies_review_commit").is_empty()),
            ..Self::default()
        };
        for t in open {
            out.tests.push(t);
            out.accepted.push(None);
        }
        for h in held {
            for line in h.lines {
                out.tests.push(ListedTest {
                    file: h.test.file.clone(),
                    name: h.test.name.clone(),
                    kind: h.test.kind,
                    new_name: h.test.new_name.clone(),
                    line,
                });
                out.accepted.push(Some(h.test.clone()));
            }
        }
        out
    }

    /// The verdict on a sign-off finding. `previous`: it is from the last round, so its line may
    /// be out of date.
    fn judge(&self, f: &Finding, previous: bool) -> Acceptance {
        let message = strip_carry(&f.message);
        let about = AboutTest {
            file: &f.file,
            line: num(&f.line) as i64,
            message: &message,
        };
        let matched = if previous {
            about.named_else_at_line(&self.tests)
        } else {
            about.at_line_or_named(&self.tests)
        };
        if matched.is_empty() {
            return Acceptance::Unknown;
        }
        let Some(accepted) = matched
            .iter()
            .map(|&i| self.accepted[i].as_ref())
            .collect::<Option<Vec<_>>>()
        else {
            return Acceptance::Open;
        };
        let join = |set: BTreeSet<&str>| set.into_iter().collect::<Vec<_>>().join(", ");
        Acceptance::Accepted {
            by: join(accepted.iter().map(|a| a.accepted_by.as_str()).collect()),
            commit: join(accepted.iter().map(|a| short(&a.commit)).collect()),
        }
    }

    /// Whether a reply may still answer a finding with this verdict by itself.
    fn reply_may_answer(&self, verdict: &Acceptance) -> bool {
        !(self.replies_recorded && *verdict == Acceptance::Open)
    }
}

/// A sign-off finding set aside because its tests are accepted.
fn accepted_sign_off(f: &Finding, by: String, commit: String) -> AcceptedEntry {
    AcceptedEntry {
        reviewer: f.reviewer.clone(),
        file: f.file.clone(),
        line: f.line.clone(),
        severity: f.severity,
        message: strip_carry(&f.message),
        carried_from: None,
        also_raised_by: None,
        accepted_by: by,
        accepted_commit: commit,
    }
}

/// The accepted findings that hold at HEAD, from this round's `accepted-tests` step (#4520). Empty
/// without a readable list.
#[derive(Debug, Default)]
struct HeldFindings(Vec<FindingAcceptance>);

impl HeldFindings {
    fn read(step: Option<&Object>) -> Self {
        let list = step.and_then(|o| o.get("accepted_findings")).cloned();
        Self(
            list.and_then(|list| serde_json::from_value(list).ok())
                .unwrap_or_default(),
        )
    }

    /// The acceptance of `f`. A sign-off finding has none: [`AcceptedList`] judges it.
    fn of(&self, f: &Finding) -> Option<&FindingAcceptance> {
        if f.is_sign_off() {
            return None;
        }
        let f = AcceptedFinding::new(
            &f.reviewer,
            &f.file,
            num(&f.line),
            f.severity.name(),
            &f.message,
        );
        self.0.iter().find(|held| same_finding(&held.finding, &f))
    }
}

impl AcceptedEntry {
    /// The finding it is, to compare with [`same_finding`].
    fn key(&self) -> AcceptedFinding {
        AcceptedFinding::new(
            &self.reviewer,
            &self.file,
            num(&self.line),
            self.severity.name(),
            &self.message,
        )
    }
}

/// A finding set aside because `held` accepts it.
fn accepted_finding(
    f: &Finding,
    held: &FindingAcceptance,
    carried_from: Option<String>,
    also: Vec<String>,
) -> AcceptedEntry {
    AcceptedEntry {
        reviewer: f.reviewer.clone(),
        file: f.file.clone(),
        line: f.line.clone(),
        severity: f.severity,
        message: strip_carry(&f.message),
        carried_from,
        also_raised_by: (!also.is_empty()).then_some(also),
        accepted_by: held.accepted_by.clone(),
        accepted_commit: short(&held.commit).to_string(),
    }
}

/// The aggregate of the reviewers' outputs in `entries` (the parsed `prior_contexts` array).
/// An entry that is neither an object nor null is an error, as is a round with no reviewer.
/// `head` reads files at git HEAD for the quote check of an `open` previous-round finding.
pub fn aggregate(
    entries: &[Value],
    warnings_block: bool,
    head: &dyn HeadFiles,
) -> Result<Aggregate, String> {
    let mut all = Vec::with_capacity(entries.len());
    for v in entries {
        match v {
            Value::Null => {}
            Value::Object(_) => all.extend(PriorContextEntry::from_value(v)),
            _ => return Err("a prior_contexts entry is not a JSON object".to_string()),
        }
    }
    let last_of = |step: &str| all.iter().rev().find(|e| e.is_step(step));
    let parsed_of = |step: &str| last_of(step).map(|e| e.parsed().unwrap_or_default());

    // Number of decisions fetch-plan-decisions listed (the last entry wins; 0 when absent).
    let decision_count = parsed_of("fetch-plan-decisions")
        .and_then(|p| field(&p, "decision_count").and_then(tonumber))
        .map(|n| num(&n))
        .unwrap_or(0.0);

    // Fresh reviewers: the last entry of each reviewer step, in step-name order.
    let mut by_step: BTreeMap<&str, &PriorContextEntry> = BTreeMap::new();
    for e in &all {
        if let Some(step) = e.step.as_deref() {
            if is_reviewer_step(step) {
                by_step.insert(step, e);
            }
        }
    }
    let mut fresh = Vec::new();
    for (step, e) in &by_step {
        let info = reviewer_info(step);
        fresh.push(Rev {
            step: step.to_string(),
            name: info.name,
            labels: info.labels,
            out: ReviewerOutput::from_entry(e),
            marker_blocks: has_marker(&e.markers, "has_review_issues")?,
        });
    }

    // Reviewers carried from the disputed review (select-reviewers, #3720).
    let sel = parsed_of("select-reviewers").unwrap_or_default();
    let carried_names: BTreeSet<String> = iter_values(field(&sel, "carried_reviewers"))
        .into_iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut carried = Vec::new();
    for n in &carried_names {
        if fresh.iter().any(|r| &r.name == n) {
            continue;
        }
        let st = reviewer_step(n);
        if st.is_empty() {
            continue;
        }
        carried.push(Rev {
            labels: reviewer_info(&st).labels,
            step: st,
            name: n.clone(),
            out: Some(ReviewerOutput::carried_approval()),
            marker_blocks: false,
        });
    }
    let revs: Vec<Rev> = fresh.iter().chain(carried.iter()).cloned().collect();

    // The blocking findings of the previous review (#3587) and this round's rulings on them
    // (#4689).
    let pf = parsed_of("fetch-previous-round").unwrap_or_default();
    let prev: Vec<Raised> = match (
        field(&pf, "previous_available"),
        pf.get("previous_blocking"),
    ) {
        (Some(Value::String(s)), Some(Value::Array(list))) if s == "true" => list
            .iter()
            .filter_map(Value::as_object)
            .filter(|p| !text(p, "file").is_empty())
            .map(Raised::new)
            .collect(),
        _ => Vec::new(),
    };
    let rulings = rulings_of(&fresh);

    // Findings that block, per reviewer.
    let mut reviewer_findings: Vec<Work> = Vec::new();
    for v in &revs {
        // An `open` ruling on a known finding is why the reviewer didn't approve.
        let ruled_open = rulings
            .iter()
            .any(|r| r.reviewer == v.name && prev.iter().any(|p| p.ruled_open_by(r)));
        reviewer_findings.extend(reviewer_findings_of(v, ruled_open)?);
    }

    // Sign-off findings about tests a person accepted (#4312) and other accepted findings that
    // hold (#4520) don't block. They leave the list here, so they don't cover a previous-round
    // finding nearby either.
    let accepted_step = parsed_of("accepted-tests");
    let accepted_list = AcceptedList::read(
        accepted_step.as_ref(),
        parsed_of("fetch-pr-replies").as_ref(),
    );
    let held_findings = HeldFindings::read(accepted_step.as_ref());
    let mut accepted_sign_offs: Vec<AcceptedEntry> = Vec::new();
    let mut raised_again: Vec<AcceptedEntry> = Vec::new();
    reviewer_findings.retain(|w| {
        if !w.f.is_sign_off() {
            let held = held_findings.of(&w.f).filter(|_| !w.always_block);
            raised_again.extend(held.map(|h| accepted_finding(&w.f, h, None, Vec::new())));
            return held.is_none();
        }
        match accepted_list.judge(&w.f, false) {
            Acceptance::Accepted { by, commit } => {
                accepted_sign_offs.push(accepted_sign_off(&w.f, by, commit));
                false
            }
            _ => true,
        }
    });

    // Findings that only dispute an in-range decision do not block (#3484).
    let mut decided = Vec::new();
    let mut blocking_all = Vec::new();
    for w in &reviewer_findings {
        let decidable =
            w.f.decision
                .as_ref()
                .is_some_and(|d| num(d) <= decision_count)
                && !needs_person(&w.f.reviewer, w.f.severity);
        if decidable {
            decided.push(w.f.clone());
        } else {
            let mut w = w.clone();
            w.f.decision = None;
            blocking_all.push(w);
        }
    }

    // Replies that answered a finding (review-reply-check).
    let reply_check = parsed_of("review-reply-check").unwrap_or_default();
    let answers = objects(Some(&reply_check), "answered");
    let prev_status = objects(Some(&reply_check), "previous");
    let trusted = trusted_replies(parsed_of("fetch-pr-replies").as_ref());
    let replies = Replies { trusted: &trusted };

    let mut marked: Vec<(Work, bool)> = Vec::new();
    for b in blocking_all {
        let b_step = revs
            .iter()
            .find(|r| r.name == b.f.reviewer)
            .map(|r| r.step.clone())
            .unwrap_or_default();
        let a = answers.iter().find(|a| {
            let rv = alt(a.get("reviewer"))
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let rv_ok =
                rv == Value::String(b.f.reviewer.clone()) || rv == Value::String(b_step.clone());
            rv_ok && text(a, "file") == b.f.file && num(&number(a, "line")) == num(&b.f.line)
        });
        let reply_counts =
            !b.f.is_sign_off() || accepted_list.reply_may_answer(&accepted_list.judge(&b.f, false));
        match a {
            Some(a) if reply_counts && replies.can_answer(&text(a, "answered_by"), &b.f) => {
                let who = text(a, "answered_by");
                let mut w = b;
                w.f.answered_by_person = Some(replies.person_answer(&who, &w.f.file));
                w.f.answered_by = Some(who);
                w.f.reply = Some(text(a, "reply"));
                marked.push((w, true));
            }
            _ => marked.push((b, false)),
        }
    }

    // Blocking findings of the previous review that no reviewer repeated (#3587).
    // Whether detect-removed-tests made a complete list this round (#3986).
    let removed_tests_listed = parsed_of("detect-removed-tests").is_some_and(|p| {
        field(&p, "removed_tests_listed").map(tostring).as_deref() == Some("true")
    });
    let prev_sha = prefix_chars(&text(&pf, "previous_head"), 8);
    let accepted_fresh = accepted_sign_offs.len();
    let mut accepted_findings: Vec<AcceptedEntry> = Vec::new();
    let mut prev_classified = Vec::new();
    for raised in prev {
        let ruling = ruling_on(&rulings, &raised);
        let Raised { f, entry: p, also } = raised;
        let carried_from = match text(p, "carried_from") {
            c if c.is_empty() => prev_sha.clone(),
            c => c,
        };
        let s = prev_status.iter().copied().find(|o| matches_prev(o, &f));
        let ans = answers.iter().copied().find(|o| matches_prev(o, &f));
        let who = s
            .and_then(|s| field(s, "answered_by"))
            .or_else(|| ans.and_then(|a| field(a, "answered_by")))
            .map(tostring)
            .unwrap_or_default();
        let status = s.and_then(|s| field(s, "status"));
        let status_is = |want: &str| status == Some(&Value::String(want.to_string()));
        let file_changed = p.get("file_changed") == Some(&Value::Bool(true));
        let elsewhere = p.get("file_changed") == Some(&Value::Bool(false))
            && p.get("other_files_changed") == Some(&Value::Bool(true));
        let changed = file_changed || elsewhere;
        let person_only = needs_person(&f.reviewer, f.severity);
        // The reviewer that raised it ruled on it (#4689). Its `resolved` needs a change since
        // then, and for a Security or critical finding a second opinion.
        let ruled_open = ruling.is_some_and(|r| r.status == RulingStatus::Open);
        let ruled_resolved = ruling.is_some_and(|r| r.status == RulingStatus::Resolved)
            && changed
            && (!person_only || status_is("fixed"));
        // The reviewer that raised it ran again this round with readable output (a carried one
        // never looked again) and didn't repeat it off-diff, where an incremental round may put
        // a finding in an unchanged file. Raising it again on the diff is Covered, below.
        let not_repeated = fresh
            .iter()
            .find(|r| r.name == f.reviewer)
            .and_then(|r| r.out.as_ref())
            .is_some_and(|out| !raised_off_diff(out, &f));
        // A sign-off finding (#3986): judged again from a full list and not raised, so the
        // decision it asked for is now cited. Without a list, silence says nothing.
        let sign_off_cleared =
            f.is_sign_off() && removed_tests_listed && not_repeated && !ruled_open;
        // Whether the reviewer's silence can support an answer of review-reply-check that git
        // doesn't confirm in the cited file (#3749, #3783, #3866).
        let let_go = changed && !person_only && not_repeated;
        let says_answered = status_is("answered") || ans.is_some();
        // fetch-previous-round cut or left out some of the evidence (#3866); absent means
        // complete, as from an older base.
        let evidence_cut = p.get("evidence_complete") == Some(&Value::Bool(false));
        // Read files only when the answer can change the outcome.
        let check = if status_is("open")
            && evidence_cut
            && let_go
            && !says_answered
            && !ruled_open
            && !ruled_resolved
        {
            s.map(|s| quote_check(head, s, &f.file))
        } else {
            None
        };
        let downgraded_open = check == Some(QuoteCheck::NotFound);
        let acceptance = if f.is_sign_off() {
            accepted_list.judge(&f, true)
        } else {
            Acceptance::Unknown
        };
        let quote_error = match check {
            Some(QuoteCheck::Unknown(e)) => Some(e),
            _ => None,
        };
        let state = if let Some(held) = held_findings.of(&f) {
            accepted_findings.push(accepted_finding(&f, held, Some(carried_from.clone()), also));
            PrevState::Accepted
        } else if reviewer_findings.iter().any(|w| {
            w.f.reviewer == f.reviewer
                && w.f.is_sign_off() == f.is_sign_off()
                && same_place(&w.f.file, &w.f.line, &f)
        }) {
            PrevState::Covered
        } else if let Acceptance::Accepted { by, commit } = &acceptance {
            let nearby = |a: &AcceptedEntry| same_place(&a.file, &a.line, &f);
            if !accepted_sign_offs[..accepted_fresh].iter().any(nearby) {
                accepted_sign_offs.push(accepted_sign_off(&f, by.clone(), commit.clone()));
            }
            PrevState::Accepted
        } else if f.is_sign_off() {
            // Only a person's reply or a fresh judgement of the list settles it.
            if says_answered
                && accepted_list.reply_may_answer(&acceptance)
                && replies.can_answer(&who, &f)
            {
                PrevState::Answered
            } else if sign_off_cleared {
                PrevState::SignOffCleared
            } else if ruled_open {
                PrevState::RuledOpen
            } else {
                PrevState::Open
            }
        } else if ruled_resolved {
            PrevState::Resolved
        } else if ruled_open {
            if says_answered && replies.can_answer(&who, &f) {
                PrevState::Answered
            } else {
                PrevState::RuledOpen
            }
        } else if status_is("fixed") && file_changed {
            PrevState::Fixed
        } else if status_is("fixed") && let_go {
            PrevState::FixedElsewhere
        } else if says_answered && replies.can_answer(&who, &f) {
            PrevState::Answered
        } else if status_is("unverified") {
            if let_go {
                PrevState::Unverified
            } else {
                PrevState::Unconfirmed
            }
        } else if status_is("fixed") && elsewhere {
            PrevState::Unconfirmed
        } else if downgraded_open {
            PrevState::Unverified
        } else {
            PrevState::Open
        };
        let reply = s
            .and_then(|s| field(s, "reply"))
            .or_else(|| ans.and_then(|a| field(a, "reply")))
            .map(tostring)
            .unwrap_or_default();
        let reason = match (state, ruling) {
            (PrevState::Resolved | PrevState::RuledOpen, Some(r)) => r.reason.clone(),
            _ => s.map(|s| text(s, "reason")).unwrap_or_default(),
        };
        prev_classified.push(Prev {
            answered_by_person: replies.person_answer(&who, &f.file),
            f,
            state,
            carried_from,
            answered_by: who,
            reply,
            reason,
            last_change: text(p, "last_change"),
            elsewhere,
            downgraded_open,
            quote_error,
            said_open: status_is("open"),
            file_changed,
        });
    }

    // One raised again that the previous round has too is listed once, with where it came from.
    for f in raised_again {
        let key = f.key();
        let same = |a: &AcceptedEntry| same_finding(&a.key(), &key);
        if !accepted_findings.iter().any(same) {
            accepted_findings.push(f);
        }
    }

    let mut open = Vec::new();
    let mut prev_answered = Vec::new();
    let mut unverified = Vec::new();
    let mut fixed_elsewhere = Vec::new();
    let mut resolved = Vec::new();
    for c in &prev_classified {
        match c.state {
            PrevState::Open | PrevState::RuledOpen | PrevState::Unconfirmed => {
                let how = carry_how(c, head);
                let mut f = c.f.clone();
                f.message = format!(
                    "{}{}",
                    carry_prefix(&c.carried_from, &how),
                    strip_carry(&c.f.message)
                );
                f.carried_from = Some(c.carried_from.clone());
                open.push(Work {
                    f,
                    symbols: BTreeSet::new(),
                    always_block: false,
                });
            }
            PrevState::Answered => {
                let mut f = c.f.clone();
                f.carried_from = Some(c.carried_from.clone());
                f.answered_by = Some(c.answered_by.clone());
                f.reply = Some(c.reply.clone());
                f.answered_by_person = Some(c.answered_by_person);
                prev_answered.push(f);
            }
            PrevState::Unverified => {
                let at = if c.elsewhere {
                    format!("another file since {}", c.carried_from)
                } else if c.last_change.is_empty() {
                    c.carried_from.clone()
                } else {
                    c.last_change.clone()
                };
                unverified.push(UnverifiedFinding {
                    reviewer: c.f.reviewer.clone(),
                    file: c.f.file.clone(),
                    line: c.f.line.clone(),
                    severity: c.f.severity,
                    carried_from: c.carried_from.clone(),
                    reason: if c.downgraded_open {
                        one_line_reason(&format!("{DOWNGRADED_OPEN}{}", c.reason))
                    } else {
                        one_line_reason(&c.reason)
                    },
                    last_change: (!c.last_change.is_empty()).then(|| c.last_change.clone()),
                    in_other_file: c.elsewhere.then_some(true),
                    message: format!(
                        "May be fixed in {at}; not re-raised by {}. {}",
                        c.f.reviewer,
                        strip_carry(&c.f.message)
                    ),
                });
            }
            PrevState::FixedElsewhere => fixed_elsewhere.push(settled_finding(c)),
            PrevState::Resolved => resolved.push(settled_finding(c)),
            PrevState::Covered
            | PrevState::Fixed
            | PrevState::SignOffCleared
            | PrevState::Accepted => {}
        }
    }

    let to_merge: Vec<Work> = marked
        .iter()
        .filter(|(_, answered)| !answered)
        .map(|(w, _)| w.clone())
        .chain(open.iter().cloned())
        .collect();
    let blocking_merged = merge_findings(to_merge);

    // [review] warnings_block = false (#3722): warnings stop blocking, after the merge.
    let (blocking, nonblocking): (Vec<Finding>, Vec<Finding>) = if warnings_block {
        (
            blocking_merged.into_iter().map(|w| w.f).collect(),
            Vec::new(),
        )
    } else {
        let mut blocking = Vec::new();
        let mut nonblocking = Vec::new();
        for w in blocking_merged {
            if w.f.severity.is_critical() || w.always_block {
                blocking.push(w.f);
            } else {
                let mut f = w.f;
                f.labels = Some(
                    revs.iter()
                        .find(|r| r.name == f.reviewer)
                        .map(|r| r.labels.clone())
                        .unwrap_or_else(|| vec!["enhancement".to_string()]),
                );
                nonblocking.push(f);
            }
        }
        (blocking, nonblocking)
    };
    let answered: Vec<Finding> = marked
        .into_iter()
        .filter(|(_, answered)| *answered)
        .map(|(w, _)| w.f)
        .chain(prev_answered)
        .collect();
    let prev_settled = prev_classified
        .iter()
        .filter(|c| {
            matches!(
                c.state,
                PrevState::Resolved
                    | PrevState::Fixed
                    | PrevState::FixedElsewhere
                    | PrevState::Answered
                    | PrevState::SignOffCleared
            )
        })
        .count();

    let off_diff = off_diff_findings(&revs);

    let approved = blocking.is_empty();
    let mut markers = vec![if approved {
        "approved"
    } else {
        "has_review_issues"
    }
    .to_string()];
    if !blocking.is_empty() {
        markers.push("has_blocking_findings".to_string());
    }
    if blocking.iter().any(|f| f.severity == Severity::Warning) {
        markers.push("has_warnings".to_string());
    }
    let reviewed_by = revs
        .iter()
        .map(|r| r.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if reviewed_by.is_empty() {
        return Err(NO_REVIEWER.to_string());
    }

    let mut summary = if revs.is_empty() {
        "No reviewer output found.".to_string()
    } else if approved {
        let mut s = if !nonblocking.is_empty() {
            format!(
                "No blocking findings; {} warning(s) listed as not blocking ([review] warnings_block = false).",
                nonblocking.len()
            )
        } else {
            "All reviewers approved.".to_string()
        };
        if !answered.is_empty() {
            s += &format!(
                " {} finding(s) were already answered on the PR.",
                answered.len()
            );
        }
        if !decided.is_empty() {
            s += &format!(
                " {} finding(s) dispute a decision the user made; not blocking.",
                decided.len()
            );
        }
        if prev_settled > 0 {
            s += &format!(
                " {prev_settled} finding(s) from the previous review were fixed or answered."
            );
        }
        if !unverified.is_empty() {
            s += &format!(
                " {} finding(s) from the previous review may be fixed (not re-raised, not confirmed).",
                unverified.len()
            );
        }
        s
    } else {
        let who: BTreeSet<&str> = blocking
            .iter()
            .flat_map(|f| {
                std::iter::once(f.reviewer.as_str())
                    .chain(f.also_raised_by.iter().flatten().map(String::as_str))
            })
            .collect();
        let mut s = format!(
            "{} blocking finding(s) from {}.",
            blocking.len(),
            who.into_iter().collect::<Vec<_>>().join(", ")
        );
        if !answered.is_empty() {
            s += &format!(" {} already answered.", answered.len());
        }
        if !decided.is_empty() {
            s += &format!(
                " {} finding(s) dispute a decision the user made; not blocking.",
                decided.len()
            );
        }
        if !open.is_empty() {
            s += &format!(
                " {} finding(s) from the previous review are still open.",
                open.len()
            );
        }
        if !nonblocking.is_empty() {
            s += &format!(" {} warning(s) not blocking.", nonblocking.len());
        }
        if !unverified.is_empty() {
            s += &format!(
                " {} finding(s) from the previous review may be fixed (not re-raised, not confirmed).",
                unverified.len()
            );
        }
        s
    };
    if !accepted_sign_offs.is_empty() {
        summary += &format!(
            " {} sign-off finding(s) about tests a person accepted; not blocking.",
            accepted_sign_offs.len()
        );
    }
    if !accepted_findings.is_empty() {
        summary += &format!(
            " {} finding(s) a person accepted, in files that didn't change since; not blocking.",
            accepted_findings.len()
        );
    }
    let carried_from = if carried.is_empty() {
        None
    } else {
        summary += &format!(
            " {} reviewer(s) carried from the previous review ({}).",
            carried.len(),
            prefix_chars(&text(&sel, "carried_head"), 8)
        );
        Some(CarriedFrom {
            review_id: text(&sel, "carried_review_id"),
            head: text(&sel, "carried_head"),
        })
    };

    Ok(Aggregate {
        markers,
        reviewed_by,
        carried_reviewers: carried.iter().map(|r| r.name.clone()).collect(),
        blocking_findings: blocking,
        answered_findings: answered,
        decided_findings: decided,
        off_diff_findings: off_diff,
        nonblocking_warnings: nonblocking,
        unverified_findings: unverified,
        fixed_elsewhere_findings: fixed_elsewhere,
        resolved_findings: resolved,
        accepted_sign_offs,
        accepted_findings,
        overall_approved: approved,
        context: summary.clone(),
        summary,
        carried_from,
    })
}

/// A settled previous-round finding as it is listed.
fn settled_finding(c: &Prev) -> SettledFinding {
    SettledFinding {
        reviewer: c.f.reviewer.clone(),
        file: c.f.file.clone(),
        line: c.f.line.clone(),
        severity: c.f.severity,
        carried_from: c.carried_from.clone(),
        reason: one_line_reason(&c.reason),
        message: strip_carry(&c.f.message),
    }
}

/// Why a carried finding is still open, for [`carry_prefix`].
fn carry_how(c: &Prev, head: &dyn HeadFiles) -> String {
    let why = one_line_reason(&c.reason);
    if c.state == PrevState::RuledOpen {
        let why = partly_reason(&why);
        return if why.is_empty() {
            CARRY_RULED.to_string()
        } else {
            format!("{CARRY_RULED}: {why}")
        };
    }
    if c.state == PrevState::Unconfirmed {
        return if why.is_empty() {
            CARRY_UNCONFIRMED.to_string()
        } else {
            format!("{CARRY_UNCONFIRMED} ({why})")
        };
    }
    match &c.quote_error {
        Some(e) => format!(
            "{CARRY_OPEN} (could not check the quote at HEAD: {})",
            one_line_reason(e)
        ),
        // The file changed and the reply check says what is left (#4289).
        None if c.said_open && c.file_changed && !why.is_empty() => {
            let sha = if c.last_change.is_empty() {
                head.short_head().unwrap_or_else(|| "HEAD".to_string())
            } else {
                c.last_change.clone()
            };
            format!("{CARRY_PARTLY} {sha}: {}", partly_reason(&why))
        }
        None => CARRY_OPEN.to_string(),
    }
}

/// The blocking findings of one reviewer, including the synthetic ones for unreadable output
/// and for a reviewer that did not approve but listed no finding. `ruled_open`: it ruled a
/// previous-round finding open (#4689), which is carried and says why it didn't approve.
fn reviewer_findings_of(v: &Rev, ruled_open: bool) -> Result<Vec<Work>, String> {
    let synthetic = |message: String| Work {
        f: Finding::new(&v.name, "", Number::from(0), Severity::Warning, message),
        symbols: BTreeSet::new(),
        always_block: true,
    };
    let Some(out) = &v.out else {
        return Ok(vec![synthetic(format!(
            "The {} reviewer returned no parseable output, so its review could not be read. Re-run the review.",
            v.name
        ))]);
    };
    let mut found = Vec::new();
    for raw in iter_values(alt(Some(&out.findings))) {
        let Some(o) = raw.as_object() else { continue };
        let severity = match field(o, "severity") {
            Some(Value::String(s)) => match Severity::parse(s) {
                Some(severity) => severity,
                None => continue,
            },
            _ => continue,
        };
        let suggestion = field(o, "suggestion");
        let message = match field(o, "message") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(format!("a {} finding's message is not a string", v.name)),
        };
        let message = match suggestion {
            Some(Value::String(s)) if s.is_empty() => message,
            None => message,
            Some(Value::String(s)) => format!("{message} Suggested fix: {s}"),
            Some(_) => return Err(format!("a {} finding's suggestion is not a string", v.name)),
        };
        let decision = match o.get("decision") {
            Some(Value::Number(n)) => {
                let d = num(n);
                (d == d.floor() && d >= 1.0).then(|| n.clone())
            }
            _ => None,
        };
        let mut f = Finding::new(
            &v.name,
            &text(o, "file"),
            number(o, "line"),
            severity,
            message,
        );
        f.decision = decision;
        f.sign_off = sign_off_from(&v.name, o);
        if f.is_sign_off() {
            f.severity = Severity::Critical;
        }
        found.push(Work {
            f,
            symbols: code_symbols(&suggestion.map(tostring).unwrap_or_default()),
            always_block: false,
        });
    }
    if found.is_empty() && (v.marker_blocks || !out.approved) && !ruled_open {
        let summary = alt(Some(&out.summary)).map(tostring).unwrap_or_default();
        return Ok(vec![synthetic(format!(
            "The {} reviewer did not approve but listed no finding: {summary}",
            v.name
        ))]);
    }
    Ok(found)
}

/// Code identifiers in a suggestion: tokens with `_`, `::` or a camelCase boundary, plus the
/// last segment of a `::` path. English words are dropped.
pub fn code_symbols(suggestion: &str) -> BTreeSet<String> {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let token = TOKEN.get_or_init(|| {
        Regex::new("[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*").expect("valid regex")
    });
    let is_code = |t: &str| {
        t.contains('_')
            || t.contains("::")
            || t.as_bytes()
                .windows(2)
                .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
    };
    let tokens: Vec<&str> = token
        .find_iter(suggestion)
        .map(|m| m.as_str())
        .filter(|t| t.len() >= 4 && is_code(t))
        .collect();
    let lasts = tokens
        .iter()
        .filter(|t| t.contains("::"))
        .filter_map(|t| t.split("::").last());
    tokens
        .iter()
        .copied()
        .chain(lasts)
        .filter(|t| t.len() >= 4)
        .map(str::to_string)
        .collect()
}

fn linked(a: &Work, b: &Work) -> bool {
    // A sign-off finding stays apart: only a person clears it, an agent fixes the rest.
    a.f.is_sign_off() == b.f.is_sign_off()
        && a.f.file == b.f.file
        && !a.f.file.is_empty()
        && (num(&a.f.line) == num(&b.f.line)
            || (a.f.reviewer != b.f.reviewer
                && (num(&a.f.line) - num(&b.f.line)).abs() <= MERGE_WINDOW
                && a.symbols.intersection(&b.symbols).next().is_some()))
}

/// Single-linkage groups of findings (#3482), each emitted as one finding: the lead
/// (Security first, then the highest severity, then the earliest) with the group's highest
/// severity, the others' messages appended and their reviewers in `also_raised_by`.
fn merge_findings(items: Vec<Work>) -> Vec<Work> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for x in 0..items.len() {
        let (joined, rest): (Vec<Vec<usize>>, Vec<Vec<usize>>) = groups
            .into_iter()
            .partition(|g| g.iter().any(|&m| linked(&items[m], &items[x])));
        let mut new: Vec<usize> = joined.into_iter().flatten().collect();
        new.push(x);
        groups = rest;
        groups.push(new);
    }
    for g in &mut groups {
        g.sort_unstable();
    }
    groups.sort_by_key(|g| g[0]);
    groups
        .into_iter()
        .map(|g| {
            let lead = *g
                .iter()
                .min_by_key(|&&i| {
                    (
                        items[i].f.reviewer != SECURITY_REVIEWER,
                        std::cmp::Reverse(items[i].f.severity.rank()),
                        i,
                    )
                })
                .expect("a group is never empty");
            let others: Vec<&Work> = g
                .iter()
                .filter(|&&i| i != lead)
                .map(|&i| &items[i])
                .collect();
            let also: BTreeSet<&str> = others
                .iter()
                .map(|w| w.f.reviewer.as_str())
                .filter(|r| *r != items[lead].f.reviewer)
                .collect();
            let mut w = items[lead].clone();
            w.f.severity =
                Severity::from_critical(g.iter().any(|&i| items[i].f.severity.is_critical()));
            for o in &others {
                w.f.message += &format!(
                    " Also raised by {} at {}:{}: {}",
                    o.f.reviewer, o.f.file, o.f.line, o.f.message
                );
            }
            if !also.is_empty() {
                w.f.also_raised_by = Some(also.into_iter().map(str::to_string).collect());
            }
            w.symbols.clear();
            w
        })
        .collect()
}

/// Off-diff findings, deduplicated by (file, line) in (file, line) order, keeping the higher
/// severity (the later one on a tie, as jq's `max_by`), labelled by reviewer (plus `bug` for
/// critical).
fn off_diff_findings(revs: &[Rev]) -> Vec<OffDiffFinding> {
    let mut all = Vec::new();
    for v in revs {
        let Some(out) = &v.out else { continue };
        for raw in iter_values(alt(Some(&out.off_diff_findings))) {
            let Some(o) = raw.as_object() else { continue };
            let critical = Severity::of_value(o.get("severity")).is_critical();
            let mut labels = v.labels.clone();
            if critical {
                labels.push("bug".to_string());
            }
            labels.sort();
            labels.dedup();
            all.push(OffDiffFinding {
                file: text(o, "file"),
                line: number(o, "line"),
                severity: Severity::from_critical(critical),
                title: text(o, "title"),
                message: field(o, "body")
                    .or_else(|| field(o, "message"))
                    .map(tostring)
                    .unwrap_or_default(),
                reviewer: v.name.clone(),
                labels,
            });
        }
    }
    // Stable, like jq's group_by.
    all.sort_by(|a, b| {
        a.file.cmp(&b.file).then(
            num(&a.line)
                .partial_cmp(&num(&b.line))
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    let mut out: Vec<OffDiffFinding> = Vec::new();
    let mut last_key: Option<(String, f64)> = None;
    for f in all {
        let key = (f.file.clone(), num(&f.line));
        if last_key.as_ref() == Some(&key) {
            let kept = out.last_mut().expect("a group has a kept finding");
            if f.severity.rank() >= kept.severity.rank() {
                *kept = f;
            }
        } else {
            last_key = Some(key);
            out.push(f);
        }
    }
    out
}

/// The replies from trusted authors (fetch-pr-replies): owners, members and collaborators,
/// and apps installed on the repo. Anyone can comment on a public PR.
fn trusted_replies(parsed: Option<&Object>) -> Vec<TrustedReply> {
    objects(parsed, "replies")
        .into_iter()
        .filter(|r| {
            let assoc = field(r, "author_association");
            let trusted_assoc = matches!(assoc, Some(Value::String(s))
                if TRUSTED_ASSOCIATIONS.contains(&s.as_str()));
            trusted_assoc || r.get("author_type") == Some(&Value::String("Bot".into()))
        })
        .map(|r| TrustedReply {
            author: text(r, "author"),
            author_type: text(r, "author_type"),
            path: text(r, "path"),
            body: text(r, "body"),
            at: text(r, "at"),
            url: text(r, "url"),
        })
        .collect()
}

struct Replies<'a> {
    trusted: &'a [TrustedReply],
}

impl Replies<'_> {
    /// A trusted author actually replied about the file.
    fn trusted_answer(&self, who: &str, file: &str) -> bool {
        self.last_reply(who, file, |_| true).is_some()
    }

    /// A person (not an app) with write access replied about the file: the only author whose
    /// reply can answer a Security or critical finding (#3624).
    fn person_answer(&self, who: &str, file: &str) -> bool {
        self.last_reply(who, file, |r| r.author_type != "Bot")
            .is_some()
    }

    /// The last reply about the file that `who` wrote themselves: what a sign-off finding
    /// needs.
    fn own_answer(&self, who: &str, file: &str) -> Option<&TrustedReply> {
        self.last_reply(who, file, TrustedReply::is_persons_own)
    }

    /// The last reply by `who` about `file` that `extra` accepts. None for an empty `who` or
    /// `file`.
    fn last_reply(
        &self,
        who: &str,
        file: &str,
        extra: impl Fn(&TrustedReply) -> bool,
    ) -> Option<&TrustedReply> {
        if who.is_empty() || file.is_empty() {
            return None;
        }
        self.trusted
            .iter()
            .rfind(|r| r.author == who && extra(r) && names_file(&r.path, &r.body, file))
    }

    fn can_answer(&self, who: &str, f: &Finding) -> bool {
        if f.is_sign_off() {
            self.own_answer(who, &f.file).is_some()
        } else if needs_person(&f.reviewer, f.severity) {
            self.person_answer(who, &f.file)
        } else {
            self.trusted_answer(who, &f.file)
        }
    }
}

/// A person's reply that answers a sign-off finding in `file` (#4312).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignOffReply {
    pub file: String,
    pub author: String,
    pub at: String,
    pub url: String,
}

/// This round's [`SignOffReply`]s, one per file and author.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignOffReplies {
    /// The commit of the last review, which the replies are about; "" when it isn't known.
    pub commit: String,
    pub replies: Vec<SignOffReply>,
}

/// The replies of review-pr's `prior_contexts` that accept the removed or flipped tests of a
/// file: review-reply-check says a reply answers a sign-off finding in it, and that person, with
/// write access, wrote a reply that names it. An answer to an ordinary finding doesn't count, nor
/// does one at a place that holds both kinds.
pub fn sign_off_replies(prior_contexts: &str) -> Result<SignOffReplies, String> {
    let entries = parse_prior_contexts(prior_contexts).ok_or_else(|| NOT_AN_ARRAY.to_string())?;
    let all: Vec<PriorContextEntry> = entries
        .iter()
        .filter_map(PriorContextEntry::from_value)
        .collect();
    let last_of = |step: &str| all.iter().rev().find(|e| e.is_step(step));
    let parsed_of = |step: &str| last_of(step).and_then(PriorContextEntry::parsed);

    let check = parsed_of("review-reply-check").unwrap_or_default();
    let fetched = parsed_of("fetch-pr-replies").unwrap_or_default();
    let previous_round = parsed_of("fetch-previous-round").unwrap_or_default();
    let trusted = trusted_replies(Some(&fetched));
    let replies = Replies { trusted: &trusted };

    let coverage =
        last_of(&reviewer_step(TEST_COVERAGE_REVIEWER)).and_then(ReviewerOutput::from_entry);
    let fresh: Vec<&Object> = iter_values(coverage.as_ref().and_then(|o| alt(Some(&o.findings))))
        .into_iter()
        .filter_map(Value::as_object)
        .collect();
    let previous: Vec<&Object> = objects(Some(&previous_round), "previous_blocking")
        .into_iter()
        .filter(|p| text(p, "reviewer") == TEST_COVERAGE_REVIEWER)
        .collect();
    // The findings an answer is about: Some(true) when all of them need a sign-off.
    let sign_off_at = |findings: &[&Object], a: &Object| {
        let at: Vec<bool> = findings
            .iter()
            .filter(|f| {
                text(f, "file") == text(a, "file")
                    && num(&number(f, "line")) == num(&number(a, "line"))
            })
            .map(|f| sign_off_of(f).is_some() && iter_values(field(f, "also_raised_by")).is_empty())
            .collect();
        (!at.is_empty()).then(|| at.iter().all(|s| *s))
    };

    let from_coverage = |a: &&Object| same_reviewer(&text(a, "reviewer"), TEST_COVERAGE_REVIEWER);
    let answered = objects(Some(&check), "answered")
        .into_iter()
        .filter(from_coverage)
        .filter(|a| sign_off_at(&fresh, a).or_else(|| sign_off_at(&previous, a)) == Some(true));
    let settled = objects(Some(&check), "previous")
        .into_iter()
        .filter(from_coverage)
        .filter(|a| text(a, "status") == "answered" && sign_off_at(&previous, a) == Some(true));

    let mut out = SignOffReplies {
        commit: text(&fetched, "replies_review_commit"),
        replies: Vec::new(),
    };
    for a in answered.chain(settled) {
        let file = text(a, "file");
        let Some(reply) = replies.own_answer(&text(a, "answered_by"), &file) else {
            continue;
        };
        let found = SignOffReply {
            file,
            author: reply.author.clone(),
            at: reply.at.clone(),
            url: reply.url.clone(),
        };
        if !out.replies.contains(&found) {
            out.replies.push(found);
        }
    }
    Ok(out)
}

/// A reply is about a file when it is an inline comment on it or its body names it, by full
/// path or by basename as a whole token (`queries.rs:181`).
pub(super) fn names_file(path: &str, body: &str, file: &str) -> bool {
    path == file || body.contains(file) || names_basename(body, file)
}

/// `(^|[^A-Za-z0-9_./-])<basename>($|[^A-Za-z0-9_])` without a regex.
fn names_basename(body: &str, file: &str) -> bool {
    let base = file.rsplit('/').next().unwrap_or(file);
    let before_ok = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'));
    let after_ok = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    let mut start = 0;
    while start <= body.len() {
        let Some(pos) = body[start..].find(base).map(|p| p + start) else {
            return false;
        };
        let prev = body[..pos].chars().next_back();
        let next = body[pos + base.len()..].chars().next();
        if prev.is_none_or(before_ok) && next.is_none_or(after_ok) {
            return true;
        }
        // Advance by one character.
        match body[pos..].chars().next() {
            Some(c) => start = pos + c.len_utf8(),
            None => return false,
        }
    }
    false
}

/// Whether a file and line are where a previous-round finding is: the same file, within the
/// window.
fn same_place(file: &str, line: &Number, f: &Finding) -> bool {
    file == f.file && (num(line) - num(&f.line)).abs() <= MERGE_WINDOW
}

/// Whether a reviewer's own off-diff findings (before they are deduplicated across reviewers)
/// repeat a previous-round finding of that reviewer.
fn raised_off_diff(out: &ReviewerOutput, f: &Finding) -> bool {
    iter_values(alt(Some(&out.off_diff_findings)))
        .into_iter()
        .filter_map(Value::as_object)
        .any(|o| same_place(&text(o, "file"), &number(o, "line"), f))
}

/// The start of a downgraded `open` finding's unverified reason (#3866).
const DOWNGRADED_OPEN: &str =
    "Reply check said open, but its evidence was cut off and it quoted no line found at HEAD: ";

/// Whether review-reply-check's quote of an `open` finding is in the code at HEAD.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QuoteCheck {
    Found,
    /// No quote, or a quote that is in neither file at HEAD.
    NotFound,
    /// Git couldn't read a file (the first error); counts as found, so the finding keeps blocking.
    Unknown(String),
}

/// Look for a reply-check entry's `quote` in its `quote_file` and in the cited file at HEAD.
/// Lenient on purpose: whitespace is collapsed, each quote line only has to be part of some
/// line of the file, and a `N: ` excerpt prefix or a `+`/`-` diff marker may be left in. A
/// lenient match only keeps a finding blocking.
fn quote_check(head: &dyn HeadFiles, entry: &Object, cited_file: &str) -> QuoteCheck {
    let quote = match entry.get("quote") {
        Some(Value::String(q)) => q.clone(),
        _ => return QuoteCheck::NotFound,
    };
    let lines: Vec<String> = quote
        .lines()
        .map(collapse_space)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return QuoteCheck::NotFound;
    }
    let mut files: Vec<String> = Vec::new();
    if let Some(Value::String(qf)) = entry.get("quote_file") {
        let qf = qf.trim();
        if !qf.is_empty() {
            files.push(qf.to_string());
        }
    }
    if !files.iter().any(|f| f == cited_file) {
        files.push(cited_file.to_string());
    }
    let mut unknown: Option<String> = None;
    for path in &files {
        match head.read(path) {
            Ok(Some(content)) => {
                let file_lines: Vec<String> = content.lines().map(collapse_space).collect();
                let has = |q: &str| !q.is_empty() && file_lines.iter().any(|l| l.contains(q));
                if lines
                    .iter()
                    .all(|q| quote_variants(q).iter().any(|v| has(v)))
                {
                    return QuoteCheck::Found;
                }
            }
            Ok(None) => {}
            Err(e) => {
                unknown.get_or_insert(e);
            }
        }
    }
    match unknown {
        Some(e) => QuoteCheck::Unknown(e),
        None => QuoteCheck::NotFound,
    }
}

/// A quote line as given, without a leading `N: ` excerpt prefix, and without a leading
/// `+`/`-` diff marker.
fn quote_variants(line: &str) -> Vec<String> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"^[0-9]+: ?").expect("valid regex"));
    let mut out = vec![line.to_string()];
    let unnumbered = prefix.replace(line, "").into_owned();
    if unnumbered != line {
        out.push(unnumbered.trim().to_string());
    }
    if let Some(rest) = line.strip_prefix(['+', '-']) {
        out.push(rest.trim().to_string());
    }
    out
}

/// Trimmed, with each run of whitespace as one space.
fn collapse_space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A review-reply-check entry about a previous-round finding: same reviewer, file and line.
fn matches_prev(o: &Object, f: &Finding) -> bool {
    same_reviewer(&text(o, "reviewer"), &f.reviewer)
        && at_finding(&text(o, "file"), &number(o, "line"), f)
}

/// Whether a file and line are exactly a previous-round finding's.
fn at_finding(file: &str, line: &Number, f: &Finding) -> bool {
    file == f.file && num(line) == num(&f.line)
}

/// review-reply-check names the reviewer by step name; accept the display name too.
fn same_reviewer(x: &str, display: &str) -> bool {
    x == display || (x.starts_with("review-") && reviewer_info(x).name == display)
}

/// The start of a carried finding's prefix, and the four reasons it gives. `carry_prefix`
/// writes the prefix and `strip_carry` reads it back, both from these.
const CARRY_HEAD: &str = "Still open from the previous review";
const CARRY_OPEN: &str = "neither fixed nor answered";
const CARRY_UNCONFIRMED: &str = "not confirmed fixed";
/// An `open` finding on a changed file whose reply check gave a reason (#4289), followed by
/// ` <sha>: <reason>`.
const CARRY_PARTLY: &str = "partly fixed in";
/// A finding its reviewer ruled `open` (#4689), followed by `: <reason>` when it gave one.
const CARRY_RULED: &str = "the reviewer says it is still there";

/// The prefix of a carried finding's message: where it came from and why it is still open.
/// `how` is one of:
///
/// - [`CARRY_OPEN`], optionally with a parenthesised note about the quote check;
/// - [`CARRY_UNCONFIRMED`], with an optional parenthesised reason;
/// - [`CARRY_PARTLY`] ` <sha>: <reason>`, the reason free of `". "` ([`partly_reason`]);
/// - [`CARRY_RULED`], with an optional `: <reason>`, the reason free of `". "` too.
fn carry_prefix(carried_from: &str, how: &str) -> String {
    format!("{CARRY_HEAD} ({carried_from}): {how}. ")
}

/// A carried message's earlier "Still open from the previous review" prefix, removed so rounds
/// don't stack them.
pub fn strip_carry(message: &str) -> String {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let re = PREFIX.get_or_init(|| {
        Regex::new(&format!(
            r"^{} \([^)]*\): ({}|{}( \([^()]*\))?|{} [^ :]+: [^()]*?|{}(: [^()]*?)?)\. ",
            regex_lite::escape(CARRY_HEAD),
            regex_lite::escape(CARRY_OPEN),
            regex_lite::escape(CARRY_UNCONFIRMED),
            regex_lite::escape(CARRY_PARTLY),
            regex_lite::escape(CARRY_RULED),
        ))
        .expect("valid regex")
    });
    re.replace(message, "").into_owned()
}

/// A one-line reason for the partly fixed (#4289) and ruled open (#4689) prefixes: each `". "` becomes `"; "` and a
/// trailing `.` goes, so the prefix still ends at the first `". "` and `strip_carry` removes it.
fn partly_reason(why: &str) -> String {
    why.replace(". ", "; ").trim_end_matches('.').to_string()
}

/// A reply-check reason as display text: one line, without parentheses (so the carried
/// prefix stays strippable), capped at 200 characters.
pub fn one_line_reason(reason: &str) -> String {
    let mut s = String::with_capacity(reason.len());
    let mut in_space = false;
    for c in reason.chars() {
        if c.is_whitespace() {
            if !in_space {
                s.push(' ');
            }
            in_space = true;
        } else {
            in_space = false;
            s.push(match c {
                '(' => '[',
                ')' => ']',
                c => c,
            });
        }
    }
    let s = s.trim_matches(' ');
    if s.chars().count() > 200 {
        format!("{}…", prefix_chars(s, 200))
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests;
