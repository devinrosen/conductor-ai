//! The facts the merge check decides on, in one document (#4730), behind `conductor pipeline
//! pr-facts`.
//!
//! `check-pr-ready.sh` asks GitHub, and passes on what `gh` returned ([`Input`]). [`collect`] reads
//! that, the git history of the checkout and conductor's own database, and returns [`PrFacts`]. It
//! calls no GitHub and changes nothing. It decides nothing either: that is the part of the rules,
//! `pr-ready-rules.py`, which a repo can replace, and of the fixed floor under them,
//! [`super::pr_ready`] (#4126).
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
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::accepted_tests::short;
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
/// What a message calls a person's sign-off.
const SIGN_OFF: &str = "sign-off";
/// The first line of an All Clear review.
const ALL_CLEAR: &str = "## Conductor Review Swarm — All Clear";
/// What a review says when its approval doesn't count (`lib-review-notice.sh`): either that the PR
/// changes the review pipeline, or that this couldn't be checked, which the first phrase is part of.
const PIPELINE_NOTICE: &str = "changes the review pipeline";
/// The part of the first notice that the second one lacks.
const PIPELINE_CHANGED_NOTICE: &str = "changes the review pipeline that reviewed it";

// How the messages begin that `pr-ready-rules.py` tells apart: whether a fact that can't be read
// ends the check as an error or as a refusal depends on the reason.
const FETCH_FAILED: &str = "could not fetch ";
const MERGE_NOT_REDONE: &str = "could not redo the merge ";
const HAND_CHANGES_UNKNOWN: &str = "could not tell which files were changed by hand ";
const FINDINGS_NOT_COMPARED: &str = "could not compare the review ";

// --- input -------------------------------------------------------------------------------

/// What `gh` returned, and the step's inputs: the file `--input` names. Every key is required; one
/// that has no value is `null`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// `gh pr view --json number,title,body,isDraft,state,baseRefName,headRefName,headRefOid,
    /// mergeable,reviewDecision,latestReviews,url`.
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
    /// The head a person signed off at this run's own merge gate; `null` when nobody was asked.
    #[serde(deserialize_with = "nullable")]
    pub signed_off_sha: Option<String>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// A person looks at the merge gate before the merge, whatever the rules ask.
    pub confirm: bool,
    /// The merge gate asks a person about a withheld review and removed tests.
    pub ask_sign_off: bool,
    /// The merge gate is over: nobody can be asked any more.
    pub after_gate: bool,
    /// A person approved the withheld review with `queue approve`.
    pub signed_off: bool,
    pub auto_rereview: bool,
    pub wait_for_checks: bool,
    pub defer_base: bool,
    /// An agent resolved a conflict with the base in this run: an earlier run's sign-off of the
    /// review pipeline's changes doesn't count.
    pub after_conflict: bool,
    pub dry_run: bool,
}

// --- the document ------------------------------------------------------------------------

/// The answer of `conductor pipeline pr-facts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrFacts {
    pub pr: Option<Pr>,
    /// The commit checked out.
    pub local_head: Option<String>,
    /// How the branch checked out differs from the PR head (#4766), when they differ: the commits
    /// the PR lacks and how many of the PR's the branch lacks. Null when they are the same, and
    /// when git can't tell (the PR head isn't in the object store). Never a reason to refuse by
    /// itself: it only says what the refusal of a head that isn't pushed names.
    #[serde(default)]
    pub local_ahead: Option<LocalAhead>,
    pub verify_recipe: Option<VerifyRecipe>,
    /// Where the repo's verify recipe belongs, from the root of the checkout.
    pub verify_recipe_path: String,
    /// The standing review: the newest one by a trusted author that isn't dismissed.
    pub review: Option<Review>,
    /// A person's acceptance of that review's blocking findings.
    pub acceptance: Option<Acceptance>,
    /// Why the review's findings don't count as accepted; null when they do, and when the review
    /// has none to accept.
    pub acceptance_gap: Option<String>,
    /// A person's sign-off of the PR's withheld review in an earlier `prepare-merge` run.
    pub sign_off: Option<SignOff>,
    /// A person's sign-off at this run's own merge gate.
    pub gate_sign_off: Option<GateSignOff>,
    pub github_approval: Option<GithubApproval>,
    /// The people who replied to every removed-test finding of the review.
    pub answered_by: Option<Vec<String>>,
    /// For each blocking finding of the review, in its order, the newest acceptance of a finding
    /// about the same test at an earlier commit, to show at the merge gate. Nothing is accepted by
    /// it. Null without one, and for a finding that the gate can't ask about.
    pub earlier_acceptances: Vec<Option<EarlierAcceptance>>,
    /// For each blocking finding of the review, in its order, a person's acceptance of that same
    /// finding which ended because a file it is about changed (#4520). The merge gate can ask about
    /// it again. Null without one, for a finding about a removed test, and when the gate can't ask.
    pub ended_acceptances: Vec<Option<EndedAcceptance>>,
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

/// The commits on the branch checked out that the PR head doesn't have, and the other way round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocalAhead {
    /// The first of the commits the PR head doesn't have, oldest first: at most
    /// [`MAX_LOCAL_COMMITS`]. `ahead` counts them all.
    pub commits: Vec<LocalCommit>,
    /// How many commits the branch has that the PR head doesn't.
    pub ahead: u32,
    /// How many commits the PR head has that the branch doesn't: more than 0 when they diverged.
    pub behind: u32,
}

/// A commit, for a person to recognise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocalCommit {
    /// The full SHA.
    pub sha: String,
    /// The first line of its message.
    pub subject: String,
}

/// The most commits [`LocalAhead::commits`] lists.
pub const MAX_LOCAL_COMMITS: usize = 10;

/// The commits in `range` (`a..b`) of `repo`, oldest first; `None` when git can't list them.
/// The one place that lists commits for a person: the merge check and the queue both call it.
pub fn commits_between(repo: &Path, range: &str) -> Option<Vec<LocalCommit>> {
    let (code, out, _) =
        super::device_on_base::git_run(repo, &["log", "--reverse", "--format=%H%x1f%s", range]);
    if code != Some(0) {
        return None;
    }
    Some(
        out.lines()
            .filter_map(|line| {
                let (sha, subject) = line.split_once('\u{1f}')?;
                Some(LocalCommit {
                    sha: sha.to_string(),
                    subject: subject.to_string(),
                })
            })
            .collect(),
    )
}

/// A fact that is null because it couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Unreadable {
    /// The path of the null field: `checks`, `review.covers_head`.
    pub fact: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Pr {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub head: String,
    pub base: String,
    pub head_branch: String,
    /// GitHub's own report of conflicts with the base, which can lag behind a push.
    pub mergeable: Mergeable,
    /// It merges a `release/*` branch into the default branch, which a person does.
    pub release_pr: Option<bool>,
    /// The same-repo issues its text closes, else the ticket's.
    pub linked_issues: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    /// GitHub hasn't worked it out yet, or didn't say.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerifyRecipe {
    Present,
    /// The base gained it after the branch forked, so a merge of the base brings it in (#3780).
    ArrivesWithBase,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    /// Why its approval doesn't count without a person's; null when it does.
    pub approval_withheld: Option<ApprovalWithheld>,
    pub covers_head: Option<CoversHead>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalWithheld {
    /// The PR changes the pipeline that reviewed it.
    PipelineChanged,
    /// The review couldn't check whether it does.
    Unchecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataState {
    Readable,
    /// The review has none, as when it would have grown past GitHub's size limit.
    Missing,
    Unreadable,
}

/// What came after a commit up to the PR's head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoversHead {
    Exact,
    /// Only merges of the base, each exactly what git makes of its two parents.
    PlainBaseMerges,
    /// Only merges of the base, and someone changed at least one by hand, in these files.
    HandChangedBaseMerges {
        files: Vec<String>,
        /// Those of the review pipeline.
        pipeline_files: Vec<String>,
    },
    NewCommits {
        count: u64,
        /// The review-pipeline files the PR's own commits change, newest commit first.
        pipeline_files: Vec<String>,
    },
    /// The branch was rebased or force-pushed.
    NotAnAncestor,
}

impl CoversHead {
    /// Whether a review or an answer given at the earlier commit still stands for the head: nothing
    /// came after it, or only merges of the base that nobody changed.
    pub fn covers_head(&self) -> bool {
        matches!(self, Self::Exact | Self::PlainBaseMerges)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Acceptance {
    pub by: String,
    pub at: String,
    pub commit: String,
    pub covers_head: Option<CoversHead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SignOff {
    pub by: String,
    pub at: String,
    pub commit: String,
    pub covers_head: Option<CoversHead>,
    /// The run whose gate asked.
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateSignOff {
    pub commit: String,
    pub covers_head: Option<CoversHead>,
}

/// An acceptance that is only shown to the person who is asked again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EarlierAcceptance {
    pub commit: String,
    pub accepted_by: String,
    pub accepted_at: String,
    /// Whether the finding's file changed since; null when git can't tell.
    pub file_changed: Option<bool>,
}

/// An acceptance of a finding that no longer holds, and what ended it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EndedAcceptance {
    pub commit: String,
    pub accepted_by: String,
    pub accepted_at: String,
    /// The finding's file and those its text names, as far as they changed since.
    #[schemars(length(min = 1))]
    pub changed_files: Vec<String>,
    /// Their diff since the accepted commit. A long one is cut, and its last line says so.
    pub diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GithubApproval {
    /// The newest approver; `None` when GitHub names nobody.
    pub by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FailedCheck {
    pub name: String,
    /// Its failed jobs all hit one, by the rules of `lib-ci-rerun.sh`; `None` when nobody could
    /// tell yet.
    pub infrastructure_error: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    // Only for a head that isn't pushed, and never a gap: without it the refusal has less to say.
    let local_ahead = match (&local_head, &pr) {
        (Some(local), Some(pr)) if *local != pr.head => history::local_ahead(repo, &pr.head),
        _ => None,
    };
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
                .and_then(|h| h.since(LAST_REVIEW, standing.review.commit.as_deref()));
            let covers_head = gaps.known("review.covers_head", covers.map(CoversHead::from));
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
        None => Ok(people::Answer::NotAsked),
    });
    // Without a review there is nothing to accept, so a failed lookup is no gap.
    let acceptance_gap = (review.is_some() || accepted.is_ok())
        .then(|| gap_of(&accepted, "looking up an acceptance failed"))
        .flatten();
    let acceptance = gaps
        .known("acceptance", accepted)
        .and_then(people::Answer::yes);
    if acceptance.as_ref().is_some_and(|a| a.covers_head.is_none()) {
        let why = "what it covers can't be told: see review.covers_head";
        gaps.known::<()>("acceptance.covers_head", Err(why.to_string()));
    }

    let signed = asked.sign_off(input.request.after_conflict);
    let mut sign_off_gap = gap_of(&signed, "looking it up failed");
    let sign_off = gaps
        .known("sign_off", signed)
        .and_then(people::Answer::yes)
        .map(|sign_off| {
            let covers = history
                .clone()
                .and_then(|h| h.since(SIGN_OFF, Some(&sign_off.head_sha)));
            if let Ok(history) = &history {
                sign_off_gap = history.sign_off_gap(&sign_off.head_sha, &covers);
            }
            let covers_head = gaps.known("sign_off.covers_head", covers.map(CoversHead::from));
            SignOff {
                by: sign_off.accepted_by,
                at: sign_off.accepted_at,
                commit: sign_off.head_sha,
                covers_head,
                run_id: sign_off.run_id,
            }
        });
    let signed_off_sha = input.signed_off_sha.as_deref().filter(|c| !c.is_empty());
    let gate_sign_off = signed_off_sha.map(|commit| {
        let covers = history
            .clone()
            .and_then(|h| h.since(SIGN_OFF, Some(commit)));
        GateSignOff {
            commit: commit.to_string(),
            covers_head: gaps.known("gate_sign_off.covers_head", covers.map(CoversHead::from)),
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
    let answered = standing.clone().and_then(|s| match s {
        Some((standing, review)) => people::answered_by(&standing, &review, replies),
        None => Ok(Vec::new()),
    });
    let answered_by = gaps.known("answered_by", answered);
    let (earlier_acceptances, ended_acceptances) = match (standing, &history) {
        (Ok(Some((standing, review))), Ok(history)) if acceptance.is_none() => {
            let request = &input.request;
            (
                asked.earlier_acceptances(&standing, &review, request, history, &mut notes),
                asked.ended_acceptances(&review, request, history, &mut notes),
            )
        }
        (Ok(Some((_, review))), _) => {
            let count = review.blocking_findings.len();
            (vec![None; count], vec![None; count])
        }
        _ => (Vec::new(), Vec::new()),
    };

    let checks = gaps
        .known("checks", read_checks(&input.checks))
        .map(|list| check_facts(list, &history, &mut gaps, &mut notes));
    let pipeline_files = gaps.known(
        "pipeline_files",
        history.clone().and_then(|h| h.pr_pipeline_files()),
    );
    let base = gaps.known("base", history.and_then(|h| h.base()));
    let withheld = review
        .as_ref()
        .is_some_and(|r| r.approval_withheld.is_some())
        || pipeline_files
            .as_ref()
            .is_some_and(|files| !files.is_empty());
    let request = &input.request;
    // Only a gate that is still to come asks again.
    let gate_asks = request.ask_sign_off && !request.after_gate && !request.dry_run;
    let approved = request.signed_off || github_approval.is_some();
    if let (true, Some(pr), Some(_)) = (withheld && gate_asks && !approved, &pr, asked.run_id) {
        notes.push(sign_off_note(
            pr,
            sign_off.as_ref(),
            sign_off_gap.as_deref(),
        ));
    }
    Collected {
        facts: PrFacts {
            pr,
            local_head,
            local_ahead,
            verify_recipe,
            verify_recipe_path: input.recipe_path.clone(),
            review,
            acceptance,
            acceptance_gap,
            sign_off,
            gate_sign_off,
            github_approval,
            answered_by,
            earlier_acceptances,
            ended_acceptances,
            checks,
            pipeline_files,
            base,
            request: input.request.clone(),
            unreadable: gaps.0,
        },
        notes,
    }
}

/// Whether the merge gate asks about the review pipeline's changes again, and why.
fn sign_off_note(pr: &Pr, sign_off: Option<&SignOff>, gap: Option<&str>) -> String {
    let head = short(&pr.head);
    match (sign_off, gap) {
        (Some(sign_off), None) => format!(
            "the changes to the review pipeline were signed off at {} in run {}, and that covers \
             head {head}; the gate doesn't ask about them again.",
            short(&sign_off.commit),
            sign_off.run_id
        ),
        (_, gap) => format!(
            "no earlier sign-off of the review-pipeline changes covers head {head} ({}); the gate \
             asks about them.",
            one_line(gap.unwrap_or_default())
        ),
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
    state: RawState,
    is_draft: bool,
    base_ref_name: String,
    head_ref_name: String,
    head_ref_oid: String,
    mergeable: Option<String>,
    review_decision: Option<String>,
    latest_reviews: Option<Vec<RawReview>>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum RawState {
    Open,
    Closed,
    Merged,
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
        state: match raw.state {
            RawState::Open => PrState::Open,
            RawState::Closed => PrState::Closed,
            RawState::Merged => PrState::Merged,
        },
        draft: raw.is_draft,
        head: raw.head_ref_oid.clone(),
        base: raw.base_ref_name.clone(),
        head_branch: raw.head_ref_name.clone(),
        mergeable: match raw.mergeable.as_deref() {
            Some("MERGEABLE") => Mergeable::Mergeable,
            Some("CONFLICTING") => Mergeable::Conflicting,
            _ => Mergeable::Unknown,
        },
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
    /// The commits conductor reviewed, the newest review first.
    reviewed: Vec<String>,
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
    let mut reviewed: Vec<String> = Vec::new();
    for commit in posted.reviews.iter().filter_map(|r| r.commit.as_ref()) {
        if !reviewed.contains(commit) {
            reviewed.push(commit.clone());
        }
    }
    let Some(review) = posted.reviews.into_iter().find(|r| r.id == id) else {
        return Err(format!("review {id} is not in the answer"));
    };
    let body = body_of(input.delivery, text, id)?.unwrap_or_default();
    Ok(Some(Standing {
        review,
        body,
        reviewed,
    }))
}

impl Standing {
    /// The first line of its text. The rest holds agents' text, which may quote a heading (#3835).
    fn heading(&self) -> &str {
        self.body.lines().next().unwrap_or_default()
    }

    fn approval_withheld(&self) -> Option<ApprovalWithheld> {
        if self.body.contains(PIPELINE_CHANGED_NOTICE) {
            Some(ApprovalWithheld::PipelineChanged)
        } else if self.body.contains(PIPELINE_NOTICE) {
            Some(ApprovalWithheld::Unchecked)
        } else {
            None
        }
    }

    fn facts(&self, covers_head: Option<CoversHead>) -> Review {
        let (data, content) = match &self.review.data {
            ReviewData::Readable(content) => (DataState::Readable, Some(content.as_ref())),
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
            approval_withheld: self.approval_withheld(),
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

/// Why a person's answer doesn't count: the reason the lookup gave, or that it failed. Null when
/// it counts or nothing asked.
fn gap_of<T>(answer: &Result<people::Answer<T>, String>, failed: &str) -> Option<String> {
    match answer {
        Ok(people::Answer::No(reason)) => Some(reason.clone()),
        Err(why) => Some(format!("{failed}: {why}")),
        Ok(_) => None,
    }
}

#[cfg(test)]
mod tests;
