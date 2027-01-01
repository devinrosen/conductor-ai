//! The format of a review conductor posted on a PR (#4125): the hidden markers, the data
//! payload, and whose reviews count. This module reads a review back, behind `conductor pipeline
//! posted-reviews`, and has the code that writes the markers and the data.
//!
//! A conductor review is a formal PR review or, with `[review] delivery = "comment"`, an issue
//! comment. Its body is visible text followed by the markers:
//!
//! ```text
//! <!-- conductor-review -->
//!
//! <!-- conductor-review-commit: SHA -->
//!
//! <!-- conductor-review-data:v1 BASE64 -->
//! ```
//!
//! The visible text comes from agents, PR replies and hooks, so it can hold anything, a forged
//! marker too. The writer defuses `<!--` in it, and the reader takes the last marker of a kind,
//! since the real ones come after all visible text (#3787). Anyone can post the markers, so only
//! a trusted author's review counts: by association, or a bot the repo names.
//!
//! Everything here reads leniently what older versions posted. Findings stay raw JSON values.

use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::pin::ReviewDelivery;
use super::review_state::model::{alt, text, to_jq_json, Object};
use crate::github::TRUSTED_ASSOCIATIONS;

/// The marker every conductor review's body has.
pub const REVIEW_MARKER: &str = "<!-- conductor-review -->";
const COMMIT_PREFIX: &str = "<!-- conductor-review-commit: ";
const DATA_PREFIX: &str = "<!-- conductor-review-data:v1 ";
const MARKER_END: &str = " -->";
/// The payload's version, as in [`DATA_PREFIX`].
const DATA_VERSION: u8 = 1;

/// Base64 as jq's `@base64d` reads it: padding is optional and trailing bits are ignored.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Whether `text` is a commit git can take: 7 to 40 lowercase hex digits, never an option or
/// another revision. For text that may be shortened, such as a marker or a scope's `since`.
/// With [`is_full_sha`] it is the one place in `pipeline` for what counts as a commit ID.
pub(super) fn is_sha(text: &str) -> bool {
    (7..=40).contains(&text.len()) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `text` is a full commit ID: [`is_sha`] with all 40 digits. For a recorded commit,
/// which is never shortened.
pub(super) fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && is_sha(text)
}

/// The answer of `conductor pipeline posted-reviews`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostedReviews {
    /// The newest review, dismissed or not.
    pub newest_id: Option<u64>,
    /// The newest review that isn't dismissed.
    pub standing_id: Option<u64>,
    /// How many posts have the review marker but an author who isn't trusted.
    pub ignored_untrusted: usize,
    /// Every conductor review by a trusted author, newest first.
    pub reviews: Vec<ConductorReview>,
}

impl PostedReviews {
    /// The newest review, dismissed or not.
    pub fn newest(&self) -> Option<&ConductorReview> {
        let id = self.newest_id?;
        self.reviews.iter().find(|r| r.id == id)
    }

    /// One line of JSON, as `jq -c` prints it.
    pub fn to_json(&self) -> String {
        to_jq_json(self)
    }
}

/// One conductor review by a trusted author.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConductorReview {
    pub id: u64,
    pub url: Option<String>,
    /// The commit it covers; `None` when it names none.
    pub commit: Option<String>,
    pub state: PostedState,
    /// The author's login, an app's with its `[bot]` suffix; `None` for a deleted account.
    pub author: Option<String>,
    pub posted_at: Option<String>,
    pub data: ReviewData,
}

/// What GitHub says of the review. A folded comment is `Dismissed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostedState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
}

/// The data payload of a review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewData {
    /// Boxed, so the largest variant doesn't set the size of every `ReviewData`.
    Readable(Box<ReviewContent>),
    /// The body has no payload, as when it would have grown past GitHub's size limit.
    Missing,
    /// The body has a payload that can't be read. An earlier one is never used instead: it would
    /// be a forged one (#3787).
    Unreadable { message: String },
}

/// What a review says, as its payload holds it. The finding lists are raw values, in any shape a
/// reviewer gave them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewContent {
    pub overall_approved: bool,
    /// A reviewer that should have run didn't.
    pub incomplete: bool,
    pub scope: ReviewScope,
    /// The reviewers' display names. The payload joins them with commas, so a name has none.
    pub reviewed_by: Vec<String>,
    pub summary: String,
    pub blocking_findings: Vec<Value>,
    pub answered_findings: Vec<Value>,
    pub decided_findings: Vec<Value>,
    pub nonblocking_warnings: Vec<Value>,
    pub unverified_findings: Vec<Value>,
    /// Findings a person accepted that held at the reviewed commit (#4520). The next round gets
    /// them too, so that a later change to their files raises them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_findings: Vec<Value>,
}

/// What a review covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewScope {
    Full,
    Incremental {
        /// As the payload has it: check that it is a SHA before giving it to git.
        since: String,
        /// The only files covered; `None` for no limit.
        paths: Option<Vec<String>>,
    },
}

// --- reading -----------------------------------------------------------------------------

/// The conductor reviews in `input`, what `gh` returned for `delivery`: a stream of JSON values,
/// where an array (a page) counts as its elements. Empty input is a PR without reviews.
/// `trusted_bots` are the logins of the apps whose reviews count.
pub fn read_posted_reviews(
    delivery: ReviewDelivery,
    trusted_bots: &[String],
    input: &str,
) -> Result<PostedReviews, String> {
    let mut ignored_untrusted = 0;
    let mut reviews = Vec::new();
    for item in posts(input)? {
        let post = Post::read(delivery, &item)?;
        if post.pending || !post.body.contains(REVIEW_MARKER) {
            continue;
        }
        if post.trusted(trusted_bots) {
            reviews.push(post.into_review());
        } else {
            ignored_untrusted += 1;
        }
    }
    // Of two posted at the same time, the later one in the input is the newer.
    reviews.sort_by(|a, b| a.posted_at.cmp(&b.posted_at));
    reviews.reverse();
    Ok(PostedReviews {
        newest_id: reviews.first().map(|r| r.id),
        standing_id: reviews
            .iter()
            .find(|r| r.state != PostedState::Dismissed)
            .map(|r| r.id),
        ignored_untrusted,
        reviews,
    })
}

/// The text of the post `id` in `input`, read as [`read_posted_reviews`] reads it; `None` when no
/// post has that ID.
pub(super) fn body_of(
    delivery: ReviewDelivery,
    input: &str,
    id: u64,
) -> Result<Option<String>, String> {
    for item in posts(input)? {
        let post = Post::read(delivery, &item)?;
        if post.id == id {
            return Ok(Some(post.body));
        }
    }
    Ok(None)
}

fn posts(input: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for value in serde_json::Deserializer::from_str(input).into_iter::<Value>() {
        match value.map_err(|e| format!("the input is not JSON: {e}"))? {
            Value::Array(page) => out.extend(page),
            other => out.push(other),
        }
    }
    Ok(out)
}

/// A review or comment of the PR, whoever wrote it, with the fields the two shapes share.
struct Post {
    id: u64,
    url: Option<String>,
    commit: Option<String>,
    state: PostedState,
    /// A formal review its author hasn't submitted yet.
    pending: bool,
    login: Option<String>,
    is_bot: bool,
    association: String,
    posted_at: Option<String>,
    body: String,
}

impl Post {
    fn read(delivery: ReviewDelivery, item: &Value) -> Result<Self, String> {
        let (what, id_key) = match delivery {
            ReviewDelivery::Review => ("review", "id"),
            ReviewDelivery::Comment => ("comment", "databaseId"),
        };
        let post = item
            .as_object()
            .ok_or_else(|| format!("the input has a {what} that is not an object"))?;
        let id = post
            .get(id_key)
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("the input has a {what} without a numeric {id_key}"))?;
        Ok(match delivery {
            ReviewDelivery::Review => Self::from_review(id, post),
            ReviewDelivery::Comment => Self::from_comment(id, post),
        })
    }

    /// A review as REST returns it.
    fn from_review(id: u64, review: &Object) -> Self {
        let user = review.get("user").and_then(Value::as_object);
        let state = text(review, "state");
        Self {
            id,
            url: non_empty(review, "html_url"),
            commit: non_empty(review, "commit_id"),
            state: match state.as_str() {
                "APPROVED" => PostedState::Approved,
                "CHANGES_REQUESTED" => PostedState::ChangesRequested,
                "DISMISSED" => PostedState::Dismissed,
                _ => PostedState::Commented,
            },
            pending: state == "PENDING",
            login: user.and_then(|u| non_empty(u, "login")),
            is_bot: user.is_some_and(|u| text(u, "type") == "Bot"),
            association: text(review, "author_association"),
            posted_at: non_empty(review, "submitted_at"),
            body: text(review, "body"),
        }
    }

    /// An issue comment as GraphQL returns it.
    fn from_comment(id: u64, comment: &Object) -> Self {
        let author = comment.get("author").and_then(Value::as_object);
        let is_bot = author.is_some_and(|a| text(a, "__typename") == "Bot");
        // GraphQL leaves the suffix off an app's login, which REST and the repo's list have
        // (#3779).
        let login = author.and_then(|a| non_empty(a, "login")).map(|login| {
            if is_bot && !login.ends_with("[bot]") {
                format!("{login}[bot]")
            } else {
                login
            }
        });
        let body = text(comment, "body");
        Self {
            id,
            url: non_empty(comment, "url"),
            commit: last_marker(&body, COMMIT_PREFIX, is_sha).map(str::to_string),
            state: if comment.get("isMinimized") == Some(&Value::Bool(true)) {
                PostedState::Dismissed
            } else {
                PostedState::Commented
            },
            pending: false,
            login,
            is_bot,
            association: text(comment, "authorAssociation"),
            posted_at: non_empty(comment, "createdAt"),
            body,
        }
    }

    /// The rule for whose reviews count (#3421). Replies are trusted by `lib-trusted-review.sh`
    /// when `fetch-pr-replies.sh` fetches them, which is a separate rule. A bot is matched by its type and exact login, never by association: GitHub
    /// reports the reviewer app as `NONE`, and any app can post a review.
    fn trusted(&self, bots: &[String]) -> bool {
        TRUSTED_ASSOCIATIONS.contains(&self.association.as_str())
            || (self.is_bot && self.login.as_ref().is_some_and(|l| bots.contains(l)))
    }

    fn into_review(self) -> ConductorReview {
        ConductorReview {
            id: self.id,
            url: self.url,
            commit: self.commit,
            state: self.state,
            author: self.login,
            posted_at: self.posted_at,
            data: read_data(&self.body),
        }
    }
}

fn non_empty(o: &Object, key: &str) -> Option<String> {
    Some(text(o, key)).filter(|s| !s.is_empty())
}

/// The value of the last marker `<prefix>VALUE -->` in `body` whose value is `valid`.
fn last_marker<'a>(body: &'a str, prefix: &str, valid: impl Fn(&str) -> bool) -> Option<&'a str> {
    body.rmatch_indices(prefix).find_map(|(at, _)| {
        let rest = &body[at + prefix.len()..];
        let value = &rest[..rest.find(MARKER_END)?];
        valid(value).then_some(value)
    })
}

/// The data payload of a review's body.
fn read_data(body: &str) -> ReviewData {
    if !body.contains(DATA_PREFIX) {
        return ReviewData::Missing;
    }
    let payload = last_marker(body, DATA_PREFIX, |v| {
        !v.is_empty()
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    });
    let content = payload
        .ok_or_else(|| "the data marker is malformed".to_string())
        .and_then(decode_content);
    match content {
        Ok(content) => ReviewData::Readable(Box::new(content)),
        Err(message) => ReviewData::Unreadable { message },
    }
}

fn decode_content(payload: &str) -> Result<ReviewContent, String> {
    let bytes = LENIENT_BASE64
        .decode(payload)
        .map_err(|e| format!("the data is not base64: {e}"))?;
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes))
        .map_err(|e| format!("the data is not JSON: {e}"))?;
    let data = value
        .as_object()
        .ok_or_else(|| "the data is not an object".to_string())?;
    let overall_approved = data
        .get("overall_approved")
        .and_then(Value::as_bool)
        .ok_or_else(|| "the data has no boolean overall_approved".to_string())?;
    if !data.get("blocking_findings").is_some_and(Value::is_array) {
        return Err("the data has no blocking_findings list".to_string());
    }
    Ok(ReviewContent {
        overall_approved,
        incomplete: data.get("incomplete") == Some(&Value::Bool(true)),
        scope: read_scope(data),
        reviewed_by: text(data, "reviewed_by")
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
        summary: text(data, "summary"),
        blocking_findings: findings(data, "blocking_findings")?,
        answered_findings: findings(data, "answered_findings")?,
        decided_findings: findings(data, "decided_findings")?,
        nonblocking_warnings: findings(data, "nonblocking_warnings")?,
        unverified_findings: findings(data, "unverified_findings")?,
        accepted_findings: findings(data, "accepted_findings")?,
    })
}

/// A finding list. An older payload can lack one.
fn findings(data: &Object, key: &str) -> Result<Vec<Value>, String> {
    match alt(data.get(key)) {
        None => Ok(Vec::new()),
        Some(Value::Array(list)) => Ok(list.clone()),
        Some(_) => Err(format!("the data's {key} is not a list")),
    }
}

fn read_scope(data: &Object) -> ReviewScope {
    let since = text(data, "since");
    if text(data, "scope") != "incremental" || since.is_empty() {
        return ReviewScope::Full;
    }
    let paths = data
        .get("paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string);
    ReviewScope::Incremental {
        since,
        paths: limited_paths(paths),
    }
}

/// The one rule for a list of paths: empty strings are dropped, and no path left means no limit.
pub(super) fn limited_paths(paths: impl IntoIterator<Item = String>) -> Option<Vec<String>> {
    let paths: Vec<String> = paths.into_iter().filter(|p| !p.is_empty()).collect();
    (!paths.is_empty()).then_some(paths)
}

// --- writing -----------------------------------------------------------------------------

/// The payload in the body, with its keys in the order `submit-review.sh` writes them.
#[derive(Serialize)]
struct Payload<'a> {
    v: u8,
    scope: &'static str,
    since: &'a str,
    paths: &'a [String],
    overall_approved: bool,
    incomplete: bool,
    reviewed_by: String,
    summary: &'a str,
    blocking_findings: &'a [Value],
    answered_findings: &'a [Value],
    decided_findings: &'a [Value],
    nonblocking_warnings: &'a [Value],
    unverified_findings: &'a [Value],
    #[serde(skip_serializing_if = "<[Value]>::is_empty")]
    accepted_findings: &'a [Value],
}

/// The marker that names the reviewed commit, which is where a review comment's commit is read
/// from. `sha` is 7 to 40 hex digits.
pub fn commit_marker(sha: &str) -> String {
    format!("{COMMIT_PREFIX}{sha}{MARKER_END}")
}

/// The marker with the review's data. Base64 keeps a `-->` in a finding from closing it.
pub fn data_marker(content: &ReviewContent) -> String {
    let (scope, since, paths) = match &content.scope {
        ReviewScope::Full => ("full", "", <&[String]>::default()),
        ReviewScope::Incremental { since, paths } => (
            "incremental",
            since.as_str(),
            paths.as_deref().unwrap_or_default(),
        ),
    };
    let payload = to_jq_json(&Payload {
        v: DATA_VERSION,
        scope,
        since,
        paths,
        overall_approved: content.overall_approved,
        incomplete: content.incomplete,
        reviewed_by: content.reviewed_by.join(", "),
        summary: &content.summary,
        blocking_findings: &content.blocking_findings,
        answered_findings: &content.answered_findings,
        decided_findings: &content.decided_findings,
        nonblocking_warnings: &content.nonblocking_warnings,
        unverified_findings: &content.unverified_findings,
        accepted_findings: &content.accepted_findings,
    });
    format!("{DATA_PREFIX}{}{MARKER_END}", STANDARD.encode(payload))
}

/// Visible text that can't pass for a marker (#3787).
pub fn defuse(text: &str) -> String {
    text.replace("<!--", "&lt;!--")
}

/// A review's body: the visible text, defused, then the markers. `commit` is `None` when the
/// reviewed commit isn't known, `data` when the body has no room for it.
pub fn review_body(visible: &str, commit: Option<&str>, data: Option<&ReviewContent>) -> String {
    let mut parts = vec![
        defuse(visible.trim_end_matches('\n')),
        REVIEW_MARKER.to_string(),
    ];
    parts.extend(commit.map(commit_marker));
    parts.extend(data.map(data_marker));
    parts.join("\n\n")
}

#[cfg(test)]
pub(super) mod tests;
