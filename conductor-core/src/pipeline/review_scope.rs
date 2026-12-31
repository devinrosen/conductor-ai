//! What the next review of a PR covers, and whether an earlier one can be reused (#4125), behind
//! `conductor pipeline review-scope`.
//!
//! [`decide`] is a pure function over the request, the PR's posted reviews
//! ([`super::posted_review`]), a person's acceptance and git's history. The rules:
//!
//! - A requested `full`, and `incremental` with a commit, are taken as they are.
//! - `resolution`, the review after a base conflict was resolved (#4211), covers the PR's files
//!   that changed since a commit. Any doubt gives a full review.
//! - Else the last review by a trusted author decides: the next one covers the commits since it,
//!   or the whole PR when there is no such review or its commit left HEAD's history.
//! - When that review covers HEAD itself, a caller that allows it reuses the review: a new one of
//!   the same code only finds other, non-deterministic things (#3307). Any doubt gives a full
//!   review.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::accepted_tests::is_ancestor;
use super::posted_review::{
    is_sha, limited_paths, ConductorReview, PostedReviews, PostedState, ReviewContent, ReviewData,
    ReviewScope,
};
use super::review_state::model::{prefix_chars, to_jq_json};
use super::verify_plan::git;

/// The scope a review is asked for with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedScope {
    /// The commits since the last review.
    Auto,
    Full,
    /// The commits since a given one; without one, as `Auto`.
    Incremental,
    /// The PR's files that changed since a given commit, after a base conflict was resolved.
    Resolution,
}

/// The files a review is limited to, given as a JSON array of paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopePaths(Vec<String>);

impl std::str::FromStr for ScopePaths {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        serde_json::from_str(text)
            .map(Self)
            .map_err(|_| "expected a JSON array of paths".to_string())
    }
}

/// What the caller asks.
#[derive(Debug, Clone)]
pub struct ScopeRequest {
    pub requested: RequestedScope,
    pub since: Option<String>,
    pub paths: Option<ScopePaths>,
    /// The PR's base branch, which `Resolution` needs.
    pub base: Option<String>,
    /// Review HEAD again although the last review covers it.
    pub force: bool,
    /// The caller can reuse the last review.
    pub allow_reuse: bool,
}

impl ScopeRequest {
    /// `since` when git can take it as a commit.
    fn usable_since(&self) -> Option<&str> {
        self.since.as_deref().filter(|s| is_sha(s))
    }
}

/// A person's acceptance of the last review's findings, as `conductor pipeline
/// review-acceptance` prints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Acceptance {
    pub accepted: bool,
    /// The acceptance is posted on the PR.
    #[serde(default)]
    pub recorded: bool,
}

/// The answer of `conductor pipeline review-scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeAnswer {
    pub next: NextReview,
    pub reason: Reason,
    /// A git failure behind a full review, for stderr.
    #[serde(skip)]
    pub note: Option<String>,
}

/// What the next review covers. Serializes as `{"kind": "full" | "incremental" | "reuse", …}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum NextReview {
    /// A new review, with the scope [`ReviewScope`] gives.
    Review(ReviewScope),
    /// No new review: hand on this one, which covered `scope`.
    Reuse {
        kind: ReuseKind,
        review_id: u64,
        scope: ReviewScope,
    },
}

/// The `kind` of a reuse answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReuseKind {
    Reuse,
}

impl NextReview {
    pub fn full() -> Self {
        Self::Review(ReviewScope::Full)
    }

    pub fn incremental(since: String, paths: Option<Vec<String>>) -> Self {
        Self::Review(ReviewScope::Incremental { since, paths })
    }

    pub fn reuse(review_id: u64, scope: ReviewScope) -> Self {
        Self::Reuse {
            kind: ReuseKind::Reuse,
            review_id,
            scope,
        }
    }
}

/// Why, for a program and for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: ReasonCode,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    Requested,
    FirstReview,
    NewCommits,
    HistoryRewritten,
    HeadAlreadyReviewed,
    Forced,
    ReviewDismissed,
    NoReviewData,
    /// A person accepted the removed or flipped tests of the last review (#4312).
    TestsAccepted,
    Resolution,
    ReviewsUnreadable,
}

impl ScopeAnswer {
    fn new(next: NextReview, code: ReasonCode, text: String) -> Self {
        Self {
            next,
            reason: Reason { code, text },
            note: None,
        }
    }

    fn full(code: ReasonCode, text: String) -> Self {
        Self::new(NextReview::full(), code, text)
    }

    /// One line of JSON, as `jq -c` prints it.
    pub fn to_json(&self) -> String {
        to_jq_json(self)
    }
}

/// What [`decide`] asks of the local git history. Every commit it passes is 7 to 40 hex digits.
pub trait History {
    /// Whether `commit` is HEAD or an ancestor of it. A commit git doesn't know (rebased away)
    /// is no; git failing to run or to read the repo is an error.
    fn has(&self, commit: &str) -> Result<bool, String>;
    fn is_head(&self, commit: &str) -> Result<bool, String>;
    /// How many commits HEAD has that `commit` hasn't.
    fn count_since(&self, commit: &str) -> Result<u64, String>;
    /// The files a review of a resolved base conflict covers ([`GitHistory`]), sorted.
    fn resolution_paths(&self, since: &str, base: &str) -> Result<Vec<String>, String>;
}

/// What the next review covers. `reviews` is `None` when the PR's reviews couldn't be read, and
/// `acceptance` when nobody was asked. An error is a git command that failed.
pub fn decide(
    request: &ScopeRequest,
    reviews: Option<&PostedReviews>,
    acceptance: Option<&Acceptance>,
    history: &impl History,
) -> Result<ScopeAnswer, String> {
    match (request.requested, request.usable_since()) {
        (RequestedScope::Full, _) => Ok(ScopeAnswer::full(
            ReasonCode::Requested,
            "Scope full requested; reviewing the full PR.".to_string(),
        )),
        (RequestedScope::Incremental, Some(since)) => Ok(requested_since(since, request)),
        (RequestedScope::Resolution, _) => resolution(request, history),
        (RequestedScope::Auto | RequestedScope::Incremental, _) => {
            since_last_review(request, reviews, acceptance, history)
        }
    }
}

fn requested_since(since: &str, request: &ScopeRequest) -> ScopeAnswer {
    let paths = limited_paths(request.paths.iter().flat_map(|p| p.0.iter().cloned()));
    let limit = paths
        .as_ref()
        .map_or(String::new(), |p| format!(" in {} file(s)", p.len()));
    ScopeAnswer::new(
        NextReview::incremental(since.to_string(), paths),
        ReasonCode::Requested,
        format!(
            "Scope incremental requested; reviewing the commits since {}{limit}.",
            short(since)
        ),
    )
}

fn resolution(request: &ScopeRequest, history: &impl History) -> Result<ScopeAnswer, String> {
    let full = |text: String| ScopeAnswer::full(ReasonCode::Resolution, text);
    let since = match request.usable_since() {
        Some(s) if history.has(s)? => s,
        _ => {
            return Ok(full(format!(
                "Scope resolution requested, but '{}' is not a commit in HEAD's history; reviewing the full PR.",
                request.since.as_deref().unwrap_or_default()
            )));
        }
    };
    let Some(base) = request.base.as_deref().filter(|b| !b.is_empty()) else {
        return Ok(full(
            "Scope resolution requested without a base branch; reviewing the full PR.".to_string(),
        ));
    };
    Ok(match history.resolution_paths(since, base) {
        Err(e) => ScopeAnswer {
            note: Some(e),
            ..full(format!(
                "Scope resolution requested, but the files changed since {} could not be listed; reviewing the full PR.",
                short(since)
            ))
        },
        Ok(paths) if paths.is_empty() => full(format!(
            "Scope resolution requested, but no PR file changed since {}; reviewing the full PR.",
            short(since)
        )),
        Ok(paths) => ScopeAnswer::new(
            NextReview::incremental(since.to_string(), Some(paths.clone())),
            ReasonCode::Resolution,
            format!(
                "Scope resolution: reviewing the base merge and its resolution since {} in {} PR file(s): {}.",
                short(since),
                paths.len(),
                paths.join(", ")
            ),
        ),
    })
}

fn since_last_review(
    request: &ScopeRequest,
    reviews: Option<&PostedReviews>,
    acceptance: Option<&Acceptance>,
    history: &impl History,
) -> Result<ScopeAnswer, String> {
    let Some(reviews) = reviews else {
        return Ok(ScopeAnswer::full(
            ReasonCode::ReviewsUnreadable,
            "Could not read earlier reviews; reviewing the full PR.".to_string(),
        ));
    };
    // A dismissed review still says what was reviewed.
    let last = reviews
        .newest()
        .and_then(|r| r.commit.as_deref().map(|commit| (r, commit)));
    let Some((review, commit)) = last else {
        return Ok(ScopeAnswer::full(
            ReasonCode::FirstReview,
            "No earlier conductor review; reviewing the full PR.".to_string(),
        ));
    };
    if !is_sha(commit) || !history.has(commit)? {
        return Ok(ScopeAnswer::full(
            ReasonCode::HistoryRewritten,
            format!(
                "Last reviewed commit {} is not in HEAD's history (rebase or force-push); reviewing the full PR.",
                short(commit)
            ),
        ));
    }
    if history.is_head(commit)? {
        return head_reviewed(request, review, commit, acceptance, history);
    }
    let count = history.count_since(commit)?;
    Ok(ScopeAnswer::new(
        NextReview::incremental(commit.to_string(), None),
        ReasonCode::NewCommits,
        format!(
            "Reviewing {count} commit(s) since the last review ({}).",
            short(commit)
        ),
    ))
}

/// The last review covers HEAD: reuse it, or review the whole PR again.
fn head_reviewed(
    request: &ScopeRequest,
    review: &ConductorReview,
    commit: &str,
    acceptance: Option<&Acceptance>,
    history: &impl History,
) -> Result<ScopeAnswer, String> {
    let at = short(commit);
    if request.force {
        return Ok(ScopeAnswer::full(
            ReasonCode::Forced,
            format!("No commits since the last review ({at}) but force_review is set; reviewing the full PR."),
        ));
    }
    if !request.allow_reuse {
        return Ok(ScopeAnswer::full(
            ReasonCode::HeadAlreadyReviewed,
            format!("No commits since the last review ({at}) and a review was requested; reviewing the full PR."),
        ));
    }
    if review.state == PostedState::Dismissed {
        return Ok(ScopeAnswer::full(
            ReasonCode::ReviewDismissed,
            format!("The last conductor review ({at}) was dismissed; reviewing the full PR."),
        ));
    }
    let ReviewData::Readable(content) = &review.data else {
        return Ok(ScopeAnswer::full(
            ReasonCode::NoReviewData,
            format!("The last conductor review ({at}) has no reusable review data; reviewing the full PR."),
        ));
    };
    // Reusing it would raise the accepted tests again; a new review doesn't (#4312).
    if needs_sign_off(content) && acceptance.is_some_and(|a| a.accepted && a.recorded) {
        return Ok(ScopeAnswer::full(
            ReasonCode::TestsAccepted,
            format!("A person accepted the removed or flipped tests of the last conductor review ({at}); reviewing the full PR, which doesn't ask about them again."),
        ));
    }
    let scope = match &content.scope {
        ReviewScope::Incremental { since, .. } if is_sha(since) && history.has(since)? => {
            content.scope.clone()
        }
        _ => ReviewScope::Full,
    };
    Ok(ScopeAnswer::new(
        NextReview::reuse(review.id, scope),
        ReasonCode::HeadAlreadyReviewed,
        format!(
            "HEAD is the commit the last conductor review covered ({at}); reusing review {} instead of re-reviewing (#3307).",
            review.id
        ),
    ))
}

/// Whether the review blocks on a finding only a person can clear: a removed or flipped test.
fn needs_sign_off(content: &ReviewContent) -> bool {
    content
        .blocking_findings
        .iter()
        .any(|f| f.get("sign_off") == Some(&Value::Bool(true)))
}

/// A commit as the messages name it.
fn short(commit: &str) -> String {
    prefix_chars(commit, 8)
}

/// The history of the checkout at `repo`.
pub struct GitHistory<'a> {
    pub repo: &'a Path,
}

impl GitHistory<'_> {
    fn names(&self, args: &[&str]) -> Result<Vec<String>, String> {
        Ok(git(self.repo, args)?
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect())
    }

    fn changed(&self, range: &[&str]) -> Result<Vec<String>, String> {
        self.names(&[&["diff", "--name-only", "-z", "--no-renames"][..], range].concat())
    }
}

impl History for GitHistory<'_> {
    fn has(&self, commit: &str) -> Result<bool, String> {
        // An unknown commit is the rebased-away case; any other git failure is an error.
        let known = Command::new("git")
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .current_dir(self.repo)
            .output()
            .map_err(|e| format!("could not run git cat-file: {e}"))?;
        if !known.status.success() {
            return Ok(false);
        }
        is_ancestor(self.repo, commit, "HEAD")
    }

    fn is_head(&self, commit: &str) -> Result<bool, String> {
        let sha = |rev: &str| git(self.repo, &["rev-parse", "--verify", rev]);
        Ok(sha("HEAD")?.trim() == sha(&format!("{commit}^{{commit}}"))?.trim())
    }

    fn count_since(&self, commit: &str) -> Result<u64, String> {
        let out = git(
            self.repo,
            &["rev-list", "--count", &format!("{commit}..HEAD")],
        )?;
        out.trim()
            .parse()
            .map_err(|_| format!("git rev-list --count printed `{}`", out.trim()))
    }

    /// The PR's files now, its files at `since` (a change the resolution dropped by taking the
    /// base's side) and the files a merge since then made differ from every parent (edits by hand
    /// beyond the conflict), where they changed since `since`. A PR file the base didn't touch
    /// shows no change, and the base's own files are in none of the three.
    fn resolution_paths(&self, since: &str, base: &str) -> Result<Vec<String>, String> {
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        candidates.extend(self.changed(&[&format!("origin/{base}...HEAD")])?);
        candidates.extend(self.changed(&[&format!("origin/{base}...{since}")])?);
        let merges = git(
            self.repo,
            &["rev-list", "--merges", &format!("{since}..HEAD")],
        )?;
        for merge in merges.split_whitespace() {
            candidates.extend(self.names(&[
                "diff-tree",
                "-r",
                "--cc",
                "--name-only",
                "--no-commit-id",
                "-z",
                merge,
            ])?);
        }
        let changed: BTreeSet<String> = self.changed(&[since, "HEAD"])?.into_iter().collect();
        Ok(changed.intersection(&candidates).cloned().collect())
    }
}

#[cfg(test)]
mod tests;
