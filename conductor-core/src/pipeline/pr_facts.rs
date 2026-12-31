//! The facts the merge check decides on, in one document (#4730), behind `conductor pipeline
//! pr-facts`.
//!
//! `check-pr-ready.sh` asks GitHub, and passes on what `gh` returned ([`Input`]). [`collect`] reads
//! that, the git history of the checkout and conductor's own database, and returns [`PrFacts`]. It
//! calls no GitHub and changes nothing. It decides nothing either: that is the script's part.
//!
//! **Not readable is never the same as "none".** A fact that can't be read is `None`, and
//! [`PrFacts::unreadable`] names it, by its path in the document, with the reason. A `None` that
//! `unreadable` doesn't name means there is none: no review, no acceptance.
//!
//! - `history` reads git: what the review covers, the base, the recipe, the pipeline files.
//! - `people` reads what a person said: acceptances, sign-offs, approvals and replies.

use std::path::Path;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::pin::ReviewDelivery;
use super::posted_review::{body_of, is_sha, read_posted_reviews, ConductorReview, ReviewData};
use super::review_state::model::{prefix_chars, to_jq_json};
use history::{History, PipelineFiles};

mod history;
mod people;

pub use people::Database;

/// The most characters of a tool's own text in a message.
const MAX_TEXT: usize = 300;
const PR_UNREADABLE: &str = "the PR can't be read";
const REVIEW_UNREADABLE: &str = "the PR's reviews can't be read";
/// What a message calls the standing review.
const LAST_REVIEW: &str = "last conductor review";
/// The first line of an All Clear review.
const ALL_CLEAR: &str = "## Conductor Review Swarm — All Clear";

// --- input -------------------------------------------------------------------------------

/// What `gh` returned, and the step's inputs: the file `--input` names. Every key is required; one
/// that has no value is `null`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// `gh pr view --json number,title,body,isDraft,state,baseRefName,headRefName,headRefOid,
    /// reviewDecision,latestReviews,url`.
    pub pr: Read,
    /// The name of the repo's default branch.
    pub default_branch: Read,
    /// The PR's reviews or comments, as `conductor pipeline posted-reviews` reads them.
    pub reviews: Read,
    pub delivery: ReviewDelivery,
    /// `gh pr checks --required --json name,bucket,link`. A failing check can also have
    /// `infrastructure_error`, as `lib-ci-rerun.sh` judged it.
    pub checks: Read,
    /// `{"replies": [...]}`, as `fetch-pr-replies.sh` returns them; `null` when they weren't
    /// fetched.
    #[serde(deserialize_with = "nullable")]
    pub replies: Option<Read>,
    /// The `git fetch` of the base branch, which came before this.
    pub base_fetch: Read,
    /// The logins of the apps whose reviews count, separated by commas.
    pub trusted_bots: String,
    /// The repo's verify recipe, from the root of the checkout.
    pub recipe_path: String,
    /// Which files are the review pipeline's: `REVIEW_PIPELINE_RE` of `lib-review-pipeline.sh`.
    pub pipeline_file_pattern: String,
    /// The ticket's ID, for a PR that links no issue.
    #[serde(deserialize_with = "nullable")]
    pub ticket: Option<String>,
    /// The workflow run that asks. Its repo is searched for acceptances and sign-offs.
    #[serde(deserialize_with = "nullable")]
    pub run_id: Option<String>,
    pub request: Request,
}

/// A value that can be `null` but not left out, which serde allows for a plain `Option`.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// What a command returned.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Read {
    /// Why the command failed.
    fn failure(&self) -> String {
        match one_line(&self.stderr) {
            text if text.is_empty() => format!("it failed with exit {}", self.exit),
            text => text,
        }
    }

    /// What it printed. An empty answer is never "none": `gh` prints `[]` for that.
    fn text(&self) -> Result<&str, String> {
        if self.exit != 0 {
            return Err(self.failure());
        }
        match self.stdout.trim() {
            "" => Err("the answer is empty".to_string()),
            text => Ok(text),
        }
    }

    fn json<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_str(self.text()?).map_err(|e| format!("the answer can't be read: {e}"))
    }
}

/// The step's inputs, which the document repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub confirm: bool,
    pub ask_sign_off: bool,
    pub after_gate: bool,
    pub auto_rereview: bool,
    pub wait_for_checks: bool,
    pub defer_base: bool,
    pub after_conflict: bool,
    pub dry_run: bool,
}

// --- the document ------------------------------------------------------------------------

/// The answer of `conductor pipeline pr-facts`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrFacts {
    pub pr: Option<Pr>,
    /// The commit checked out.
    pub local_head: Option<String>,
    pub verify_recipe: Option<VerifyRecipe>,
    /// The standing review: the newest one by a trusted author that isn't dismissed.
    pub review: Option<Review>,
    /// A person's acceptance of that review's blocking findings.
    pub acceptance: Option<Acceptance>,
    /// A person's sign-off of the PR's withheld review in an earlier `prepare-merge` run.
    pub sign_off: Option<SignOff>,
    pub github_approval: Option<GithubApproval>,
    /// The people who replied to every removed-test finding of the review.
    pub answered_by: Option<Vec<String>>,
    /// The required checks.
    pub checks: Option<Checks>,
    /// The review-pipeline files the whole PR changes.
    pub pipeline_files: Option<Vec<String>>,
    pub base: Option<Base>,
    pub request: Request,
    /// The facts above that couldn't be read.
    pub unreadable: Vec<Unreadable>,
}

impl PrFacts {
    /// One line of JSON, as `jq -c` prints it.
    pub fn to_json(&self) -> String {
        to_jq_json(self)
    }
}

/// A fact that is null because it couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unreadable {
    /// The path of the null field: `checks`, `review.covers_head`.
    pub fact: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pr {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub head: String,
    pub base: String,
    /// It merges a `release/*` branch into the default branch, which a person does.
    pub release_pr: Option<bool>,
    /// The same-repo issues its text closes, else the ticket's.
    pub linked_issues: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all(serialize = "snake_case", deserialize = "UPPERCASE"))]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyRecipe {
    Present,
    /// The base gained it after the branch forked, so a merge of the base brings it in (#3780).
    ArrivesWithBase,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Review {
    pub id: u64,
    pub commit: Option<String>,
    /// The verdict of its data, else of its heading.
    pub overall_approved: bool,
    /// A reviewer that should have run didn't.
    pub incomplete: bool,
    pub data: DataState,
    /// As the review has them, in any shape; empty unless `data` is readable.
    pub blocking_findings: Vec<Value>,
    pub covers_head: Option<CoversHead>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataState {
    Readable,
    /// The review has none, as when it would have grown past GitHub's size limit.
    Missing,
    Unreadable,
}

/// What came after a commit up to the PR's head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoversHead {
    Exact,
    /// Only merges of the base, each exactly what git makes of its two parents.
    PlainBaseMerges,
    /// Only merges of the base, and someone changed at least one by hand, in these files.
    HandChangedBaseMerges {
        files: Vec<String>,
    },
    NewCommits {
        count: u64,
        /// The review-pipeline files the PR's own commits change, newest commit first.
        pipeline_files: Vec<String>,
    },
    /// The branch was rebased or force-pushed.
    NotAnAncestor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Acceptance {
    pub by: String,
    pub at: String,
    pub commit: String,
    pub covers_head: Option<CoversHead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SignOff {
    pub by: String,
    pub at: String,
    pub commit: String,
    pub covers_head: Option<CoversHead>,
    /// The run whose gate asked.
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GithubApproval {
    /// The newest approver; `None` when GitHub names nobody.
    pub by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Checks {
    /// None is reported, and the base says that the repo's PRs run no CI (#3812).
    NoneExpected,
    /// The checks GitHub reports. All three are empty when it reports none.
    Reported {
        passed: Vec<String>,
        running: Vec<String>,
        failed: Vec<FailedCheck>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedCheck {
    pub name: String,
    /// Its failed jobs all hit one, by the rules of `lib-ci-rerun.sh`; `None` when nobody could
    /// tell yet.
    pub infrastructure_error: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Base {
    /// The branch has all of it.
    Contained,
    /// It moved, and merges in without a conflict.
    Behind,
    Conflicts {
        files: Vec<String>,
    },
}

// --- collecting --------------------------------------------------------------------------

/// The document, and what a person should know about how it was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Collected {
    pub facts: PrFacts,
    pub notes: Vec<String>,
}

/// The facts that couldn't be read, so far.
#[derive(Default)]
struct Gaps(Vec<Unreadable>);

impl Gaps {
    /// The value, or `None` with `fact` named.
    fn known<T>(&mut self, fact: &str, value: Result<T, String>) -> Option<T> {
        value
            .map_err(|message| {
                self.0.push(Unreadable {
                    fact: fact.to_string(),
                    message,
                });
            })
            .ok()
    }
}

/// The facts about the PR checked out at `repo`. `db` is conductor's database, opened read-only.
pub fn collect(repo: &Path, input: &Input, db: &Database) -> Collected {
    let mut gaps = Gaps::default();
    let mut notes = Vec::new();
    let raw = gaps.known("pr", read_pr(&input.pr));
    let pr = raw.as_ref().map(|raw| pr_facts(raw, input, &mut gaps));
    let patterns = PipelineFiles::new(&input.pipeline_file_pattern);
    let history = pr
        .as_ref()
        .map(|pr| History::new(repo, pr, &input.base_fetch, &patterns))
        .ok_or_else(|| PR_UNREADABLE.to_string());
    let history = history.as_ref().map_err(Clone::clone);

    let local_head = gaps.known("local_head", history::local_head(repo));
    let verify_recipe = gaps.known(
        "verify_recipe",
        history::verify_recipe(repo, &input.recipe_path, &history),
    );
    let standing = standing_review(input);
    let review = gaps
        .known("review", standing.clone())
        .flatten()
        .map(|standing| {
            let covers = history
                .clone()
                .and_then(|h| h.covers_head(LAST_REVIEW, standing.review.commit.as_deref()));
            let covers_head = gaps.known("review.covers_head", covers);
            standing.facts(covers_head)
        });
    let standing = standing
        .map_err(|_| REVIEW_UNREADABLE.to_string())
        .map(|s| s.zip(review.clone()));

    let asked = people::Asked {
        db,
        run_id: input.run_id.as_deref().filter(|id| !id.is_empty()),
        pr: pr.as_ref(),
    };
    let accepted = standing.clone().and_then(|s| match s {
        Some((standing, review)) => asked.acceptance(&standing, &review),
        None => Ok(None),
    });
    let acceptance = gaps.known("acceptance", accepted).flatten();
    if acceptance.as_ref().is_some_and(|a| a.covers_head.is_none()) {
        let why = "what it covers can't be told: see review.covers_head";
        gaps.known::<()>("acceptance.covers_head", Err(why.to_string()));
    }
    let sign_off = gaps
        .known("sign_off", asked.sign_off())
        .flatten()
        .map(|sign_off| {
            let covers = history
                .clone()
                .and_then(|h| h.covers_head("sign-off", Some(&sign_off.head_sha)));
            let covers_head = gaps.known("sign_off.covers_head", covers);
            SignOff {
                by: sign_off.accepted_by,
                at: sign_off.accepted_at,
                commit: sign_off.head_sha,
                covers_head,
                run_id: sign_off.run_id,
            }
        });
    let approval = raw.as_ref().map(people::github_approval);
    let github_approval = gaps
        .known(
            "github_approval",
            approval.ok_or_else(|| PR_UNREADABLE.to_string()),
        )
        .flatten();
    let replies = input.replies.as_ref();
    let answered = standing.and_then(|s| match s {
        Some((standing, review)) => people::answered_by(&standing, &review, replies),
        None => Ok(Vec::new()),
    });
    let answered_by = gaps.known("answered_by", answered);

    let checks = gaps
        .known("checks", read_checks(&input.checks))
        .map(|list| check_facts(list, &history, &mut gaps, &mut notes));
    let pipeline_files = gaps.known(
        "pipeline_files",
        history.clone().and_then(|h| h.pr_pipeline_files()),
    );
    let base = gaps.known("base", history.and_then(|h| h.base()));
    Collected {
        facts: PrFacts {
            pr,
            local_head,
            verify_recipe,
            review,
            acceptance,
            sign_off,
            github_approval,
            answered_by,
            checks,
            pipeline_files,
            base,
            request: input.request.clone(),
            unreadable: gaps.0,
        },
        notes,
    }
}

/// The PR as `gh pr view` prints it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    number: u64,
    title: String,
    url: Option<String>,
    body: Option<String>,
    state: PrState,
    is_draft: bool,
    base_ref_name: String,
    head_ref_name: String,
    head_ref_oid: String,
    review_decision: Option<String>,
    latest_reviews: Option<Vec<RawReview>>,
}

/// A reviewer's latest review, as `gh pr view` prints it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReview {
    author: Option<RawAuthor>,
    state: String,
    submitted_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawAuthor {
    login: String,
}

fn read_pr(read: &Read) -> Result<RawPr, String> {
    let pr: RawPr = read.json()?;
    if !is_sha(&pr.head_ref_oid) {
        return Err(format!("its head is no commit: '{}'", pr.head_ref_oid));
    }
    if pr.base_ref_name.is_empty() {
        return Err("it names no base branch".to_string());
    }
    Ok(pr)
}

fn pr_facts(raw: &RawPr, input: &Input, gaps: &mut Gaps) -> Pr {
    let from_release = raw.head_ref_name.starts_with("release/");
    let default_branch = gaps.known("pr.release_pr", input.default_branch.text());
    Pr {
        number: raw.number,
        url: raw.url.clone().unwrap_or_default(),
        title: raw.title.clone(),
        state: raw.state,
        draft: raw.is_draft,
        head: raw.head_ref_oid.clone(),
        base: raw.base_ref_name.clone(),
        release_pr: default_branch.map(|default| from_release && raw.base_ref_name == default),
        linked_issues: linked_issues(
            raw.body.as_deref().unwrap_or_default(),
            input.ticket.as_deref(),
        ),
    }
}

/// The rule `close-linked-issues.yml` uses, same-repo only: `closes`, `fixes` or `resolves` and a
/// number on one line. Without one, the ticket when its ID is a number.
fn linked_issues(body: &str, ticket: Option<&str>) -> Vec<u64> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r"(?i)(?:closes|fixes|resolves)[ \t\x0b\x0c]+#([0-9]+)").expect("valid regex")
    });
    let body = body.replace('\r', "");
    let mut issues: Vec<u64> = link
        .captures_iter(&body)
        .filter_map(|c| c[1].parse().ok())
        .collect();
    issues.sort_unstable();
    issues.dedup();
    if issues.is_empty() {
        issues.extend(ticket.and_then(|t| t.parse::<u64>().ok()));
    }
    issues
}

/// The standing review with the text it was posted with.
#[derive(Debug, Clone)]
struct Standing {
    review: ConductorReview,
    body: String,
}

fn standing_review(input: &Input) -> Result<Option<Standing>, String> {
    let bots: Vec<String> = input
        .trusted_bots
        .split(',')
        .map(str::trim)
        .filter(|login| !login.is_empty())
        .map(str::to_string)
        .collect();
    let text = input.reviews.text()?;
    let posted = read_posted_reviews(input.delivery, &bots, text)?;
    let Some(id) = posted.standing_id else {
        return Ok(None);
    };
    let Some(review) = posted.reviews.into_iter().find(|r| r.id == id) else {
        return Err(format!("review {id} is not in the answer"));
    };
    let body = body_of(input.delivery, text, id)?.unwrap_or_default();
    Ok(Some(Standing { review, body }))
}

impl Standing {
    /// The first line of its text. The rest holds agents' text, which may quote a heading (#3835).
    fn heading(&self) -> &str {
        self.body.lines().next().unwrap_or_default()
    }

    fn facts(&self, covers_head: Option<CoversHead>) -> Review {
        let (data, content) = match &self.review.data {
            ReviewData::Readable(content) => (DataState::Readable, Some(content)),
            ReviewData::Missing => (DataState::Missing, None),
            ReviewData::Unreadable { .. } => (DataState::Unreadable, None),
        };
        let heading = self.heading();
        let approved_by_heading =
            heading == ALL_CLEAR || heading.starts_with(&format!("{ALL_CLEAR} (partial: "));
        Review {
            id: self.review.id,
            commit: self.review.commit.clone(),
            overall_approved: content.map_or(approved_by_heading, |c| c.overall_approved),
            incomplete: content.is_some_and(|c| c.incomplete),
            data,
            blocking_findings: content.map_or_else(Vec::new, |c| c.blocking_findings.clone()),
            covers_head,
        }
    }
}

/// A check as `gh pr checks` prints it.
#[derive(Debug, Clone, Deserialize)]
struct RawCheck {
    name: String,
    bucket: String,
    infrastructure_error: Option<bool>,
}

/// The checks `gh pr checks` listed. It exits 1 for a failing check and 8 for a pending one and
/// still prints the list, so a list counts whatever the exit code. Without one, only its own words
/// for it mean that there are none.
fn read_checks(read: &Read) -> Result<Vec<RawCheck>, String> {
    if let Ok(list) = serde_json::from_str(&read.stdout) {
        return Ok(list);
    }
    let none = read.stderr.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("no checks reported") || line.starts_with("no required checks reported")
    });
    if read.exit != 0 && read.stdout.trim().is_empty() && none {
        return Ok(Vec::new());
    }
    read.json()
}

fn check_facts(
    list: Vec<RawCheck>,
    history: &Result<&History, String>,
    gaps: &mut Gaps,
    notes: &mut Vec<String>,
) -> Checks {
    if list.is_empty() {
        // Checks are expected unless the base clearly says otherwise.
        match history.clone().and_then(|h| h.runs_no_ci()) {
            Ok(true) => return Checks::NoneExpected,
            Ok(false) => {}
            Err(why) => notes.push(format!("{why}; checks are expected as usual")),
        }
    }
    let (mut passed, mut running, mut failed) = (Vec::new(), Vec::new(), Vec::new());
    for check in list {
        match check.bucket.as_str() {
            "fail" | "cancel" => {
                let judged = check
                    .infrastructure_error
                    .ok_or_else(|| format!("nobody could judge the failed jobs of {}", check.name));
                failed.push(FailedCheck {
                    infrastructure_error: gaps.known("checks.failed.infrastructure_error", judged),
                    name: check.name,
                });
            }
            "pending" => running.push(check.name),
            _ => passed.push(check.name),
        }
    }
    Checks::Reported {
        passed,
        running,
        failed,
    }
}

/// `text` on one line, cut to [`MAX_TEXT`] characters.
fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    prefix_chars(&words.join(" "), MAX_TEXT)
}

#[cfg(test)]
mod tests;
