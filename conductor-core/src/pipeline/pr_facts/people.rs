//! What people said about the PR: accepted findings, sign-offs, approvals and replies.

use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;

use super::super::accepted_findings::{same_finding, FindingsState};
use super::super::review_state::model::{alt, num, number, text, tostring, Object};
use super::super::review_state::{names_file, written_by_person};
use super::history::{GoneTest, History};
use super::{
    one_line, Acceptance, CoversHead, DataState, EarlierAcceptance, EndedAcceptance,
    GithubApproval, Pr, RawPr, Read, Request, Review, Standing, FINDINGS_NOT_COMPARED,
    PR_UNREADABLE,
};
use crate::github::TRUSTED_ASSOCIATIONS;
use crate::workflow::review_acceptance::{
    acceptances_for_pr, accepted_findings_for_pr, repo_of_run, withheld_sign_off_for_pr,
    AcceptanceLookup, AcceptedFinding, ReviewAcceptance, WithheldLookup, WithheldSignOff,
};

/// The first line of a review that asks for changes.
const CHANGES_REQUESTED: &str = "## Conductor Review Swarm — Changes Requested";

/// Conductor's database, for the acceptances and sign-offs it holds.
pub enum Database<'a> {
    /// There is none, or nothing to look up in it.
    Missing,
    Open(&'a Connection),
    /// It couldn't be opened, for this reason.
    Unreadable(String),
}

/// The run that asks, and about which PR.
pub(super) struct Asked<'a> {
    pub(super) db: &'a Database<'a>,
    pub(super) run_id: Option<&'a str>,
    pub(super) pr: Option<&'a Pr>,
}

/// What looking up a person's answer gave.
pub(super) enum Answer<T> {
    /// There was nothing to look up.
    NotAsked,
    /// None counts, for this reason.
    No(String),
    Yes(T),
}

impl<T> Answer<T> {
    pub(super) fn yes(self) -> Option<T> {
        match self {
            Self::Yes(answer) => Some(answer),
            Self::NotAsked | Self::No(_) => None,
        }
    }
}

const NO_DATABASE: &str = "there is no conductor database";
const UNKNOWN_RUN: &str = "the run that asks is not in the database or has no registered repo";
const AFTER_CONFLICT: &str = "after a conflict an agent resolved, the review on the resolved head \
    must be All Clear; earlier acceptances don't count. Run iterate-pr to fix or answer the findings";
const NOTHING_TO_ASK_WITH: &str =
    "no acceptance can be looked up without a workflow run ID and the reviewed commit";
const NOT_POSTED: &str =
    "the acceptance at the review stop is not posted on the PR; resume its iterate-pr run";
const NOT_SHOWN: &str = "it has a blocking finding that the approved review stop didn't show";
const NO_DATA: &str = "the review has no readable data and is not the one the gate showed";

/// How many earlier reviewed commits are searched for an acceptance to show.
const EARLIER_COMMITS: usize = 10;

/// The repo of the run that asks, or why there is none.
enum RepoOfRun<'a> {
    Known(&'a Connection, String),
    Missing(&'static str),
}

impl Asked<'_> {
    /// A person's acceptance of the blocking findings of the standing review. It counts only when
    /// it was posted on the PR and the gate showed every one of them (#3853). An incomplete review
    /// can't be accepted, and no acceptance covers what an agent made of a conflict (#4210).
    pub(super) fn acceptance(
        &self,
        standing: &Standing,
        review: &Review,
        after_conflict: bool,
    ) -> Result<Answer<Acceptance>, String> {
        if review.overall_approved || review.incomplete {
            return Ok(Answer::NotAsked);
        }
        let no = |reason: &str| Ok(Answer::No(reason.to_string()));
        if after_conflict {
            return no(AFTER_CONFLICT);
        }
        let commit = review.commit.as_deref().filter(|c| c.len() == 40);
        let (Some(run_id), Some(commit)) = (self.run_id, commit) else {
            return no(NOTHING_TO_ASK_WITH);
        };
        let (conn, repo_id) = match self.repo(run_id)? {
            RepoOfRun::Known(conn, repo_id) => (conn, repo_id),
            RepoOfRun::Missing(why) => return no(why),
        };
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let lookups = accepted_at(conn, &repo_id, pr.number, &[commit])?;
        let accepted = match lookups.into_iter().next() {
            Some(AcceptanceLookup::Accepted(accepted)) => accepted,
            Some(AcceptanceLookup::NotAccepted { reason, .. }) => return Ok(Answer::No(reason)),
            None => return no(NOTHING_TO_ASK_WITH),
        };
        if !accepted.recorded {
            return no(NOT_POSTED);
        }
        match review.data {
            DataState::Readable => {
                if !shown(&review.blocking_findings, &accepted.findings)? {
                    return no(NOT_SHOWN);
                }
            }
            // Its findings can't be compared, so it must be the very review the gate was about.
            DataState::Missing
                if review.id.to_string() == accepted.review_id
                    && standing.heading() == CHANGES_REQUESTED => {}
            DataState::Missing | DataState::Unreadable => return no(NO_DATA),
        }
        Ok(Answer::Yes(Acceptance {
            by: accepted.accepted_by,
            at: accepted.accepted_at,
            commit: accepted.head_sha,
            covers_head: review.covers_head.clone(),
        }))
    }

    /// A person's sign-off of the PR's withheld review in an earlier `prepare-merge` run (#4649).
    pub(super) fn sign_off(&self) -> Result<Answer<WithheldSignOff>, String> {
        let Some(run_id) = self.run_id else {
            return Ok(Answer::NotAsked);
        };
        let (conn, repo_id) = match self.repo(run_id)? {
            RepoOfRun::Known(conn, repo_id) => (conn, repo_id),
            RepoOfRun::Missing(why) => return Ok(Answer::No(why.to_string())),
        };
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let lookup =
            withheld_sign_off_for_pr(conn, &repo_id, run_id, pr.number).map_err(unreadable)?;
        Ok(match lookup {
            WithheldLookup::SignedOff(sign_off) => Answer::Yes(*sign_off),
            WithheldLookup::NotSignedOff { reason } => Answer::No(reason),
        })
    }

    /// For each blocking finding, the newest acceptance of a finding about the same test at an
    /// earlier commit, when the merge gate can ask about the findings: every one is about a removed
    /// or flipped test, and the review is on the head (#4301). It is only shown there, so whatever
    /// fails here is a note.
    pub(super) fn earlier_acceptances(
        &self,
        standing: &Standing,
        review: &Review,
        request: &Request,
        history: &History,
        notes: &mut Vec<String>,
    ) -> Vec<Option<EarlierAcceptance>> {
        let none = || vec![None; review.blocking_findings.len()];
        if !gate_can_ask(review, request)
            || sign_off_files(&review.blocking_findings).is_none()
        {
            return none();
        }
        let accepted = match self.earlier_reviews_accepted(standing, history.head()) {
            Ok(accepted) => accepted,
            Err(why) => {
                notes.push(format!(
                    "could not look up earlier acceptances of the sign-off findings ({}); the gate \
                     won't name one.",
                    one_line(&why)
                ));
                return none();
            }
        };
        if accepted.is_empty() {
            return none();
        }
        // The removed and flipped tests' names tell two tests in one file apart.
        let tests = history.gone_tests().unwrap_or_else(|_| {
            let note =
                "could not list the PR's removed tests; an earlier acceptance is named only \
                        for an identical finding.";
            notes.push(note.to_string());
            Vec::new()
        });
        let findings = review.blocking_findings.iter().filter_map(Value::as_object);
        findings
            .map(|finding| {
                let finding = finding_key(finding);
                let earlier = accepted
                    .iter()
                    .find(|a| a.findings.iter().any(|f| same_test(&finding, f, &tests)))?;
                Some(EarlierAcceptance {
                    commit: earlier.head_sha.clone(),
                    accepted_by: earlier.accepted_by.clone(),
                    accepted_at: earlier.accepted_at.clone(),
                    file_changed: history.file_changed_since(&earlier.head_sha, &finding.file),
                })
            })
            .collect()
    }

    /// For each blocking finding that isn't about a removed or flipped test, the acceptance of it
    /// that ended because a file it is about changed, when the merge gate can still ask (#4520).
    /// Whatever fails here is a note, and the finding then blocks as one nobody accepted.
    pub(super) fn ended_acceptances(
        &self,
        review: &Review,
        request: &Request,
        history: &History,
        notes: &mut Vec<String>,
    ) -> Vec<Option<EndedAcceptance>> {
        let none = || vec![None; review.blocking_findings.len()];
        if !gate_can_ask(review, request) || !review.blocking_findings.iter().any(is_ordinary) {
            return none();
        }
        let state = match self.accepted_findings(history) {
            Ok(state) => state,
            Err(why) => {
                notes.push(format!(
                    "could not look up earlier acceptances of the findings ({}); the gate won't \
                     ask about them.",
                    one_line(&why)
                ));
                return none();
            }
        };
        notes.extend(state.warnings);
        let mut ended = Vec::new();
        for finding in &review.blocking_findings {
            let key = finding.as_object().filter(|_| is_ordinary(finding));
            let key = key.map(finding_key);
            let found = key.and_then(|key| {
                let mut all = state.ended.iter();
                all.find(|e| same_finding(&e.acceptance.finding, &key))
            });
            let Some(found) = found else {
                ended.push(None);
                continue;
            };
            let acceptance = &found.acceptance;
            match history.diff_since(&acceptance.commit, &found.changed_files) {
                Ok(diff) => ended.push(Some(EndedAcceptance {
                    commit: acceptance.commit.clone(),
                    accepted_by: acceptance.accepted_by.clone(),
                    accepted_at: acceptance.accepted_at.clone(),
                    changed_files: found.changed_files.clone(),
                    diff,
                })),
                Err(why) => {
                    notes.push(format!(
                        "could not show what changed since a finding in {} was accepted ({why}); \
                         the gate won't ask about it.",
                        one_line(&acceptance.finding.file)
                    ));
                    ended.push(None);
                }
            }
        }
        ended
    }

    /// The PR's accepted findings at its head: those that hold and those that ended.
    fn accepted_findings(&self, history: &History) -> Result<FindingsState, String> {
        let run_id = self.run_id.ok_or("no workflow run ID")?;
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let RepoOfRun::Known(conn, repo_id) = self.repo(run_id)? else {
            return Ok(FindingsState::default());
        };
        let records = accepted_findings_for_pr(conn, &repo_id, pr.number).map_err(unreadable)?;
        Ok(history.accepted_findings(&records))
    }

    /// The posted acceptances of reviews of the PR before the one on `head`, newest review first.
    fn earlier_reviews_accepted(
        &self,
        standing: &Standing,
        head: &str,
    ) -> Result<Vec<ReviewAcceptance>, String> {
        let run_id = self.run_id.ok_or("no workflow run ID")?;
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let commits = standing.reviewed.iter();
        let earlier = commits.filter(|c| c.len() == 40 && *c != head);
        let RepoOfRun::Known(conn, repo_id) = self.repo(run_id)? else {
            return Ok(Vec::new());
        };
        let earlier: Vec<&str> = earlier.take(EARLIER_COMMITS).map(String::as_str).collect();
        let lookups = accepted_at(conn, &repo_id, pr.number, &earlier)?;
        Ok(lookups
            .into_iter()
            .filter_map(|lookup| match lookup {
                AcceptanceLookup::Accepted(acceptance) if acceptance.recorded => Some(*acceptance),
                _ => None,
            })
            .collect())
    }

    fn repo(&self, run_id: &str) -> Result<RepoOfRun<'_>, String> {
        let conn = match self.db {
            Database::Missing => return Ok(RepoOfRun::Missing(NO_DATABASE)),
            Database::Unreadable(why) => return Err(unreadable(why)),
            Database::Open(conn) => *conn,
        };
        let repo_id = repo_of_run(conn, run_id).map_err(unreadable)?;
        Ok(repo_id.map_or(RepoOfRun::Missing(UNKNOWN_RUN), |id| {
            RepoOfRun::Known(conn, id)
        }))
    }
}

/// What the database says about the review stop of each of these commits of the PR, in one walk of
/// the repo's gates, in the commits' order.
fn accepted_at(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
    commits: &[&str],
) -> Result<Vec<AcceptanceLookup>, String> {
    acceptances_for_pr(conn, repo_id, pr_number, commits).map_err(unreadable)
}

/// Whether `accepted` is about the test that `finding` is about: the same reviewer and file, and
/// the same message or one that names each removed test of the file which `finding` names.
fn same_test(finding: &AcceptedFinding, accepted: &AcceptedFinding, tests: &[GoneTest]) -> bool {
    if accepted.reviewer != finding.reviewer || accepted.file != finding.file {
        return false;
    }
    let mut named = tests
        .iter()
        .filter(|t| t.file == finding.file && names_test(&finding.message, &t.name))
        .peekable();
    accepted.message == finding.message
        || (named.peek().is_some() && named.all(|t| names_test(&accepted.message, &t.name)))
}

/// Whether `message` has `name` as a whole word.
fn names_test(message: &str, name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !name.is_empty()
        && message.match_indices(name).any(|(start, _)| {
            !message[..start].ends_with(word) && !message[start + name.len()..].starts_with(word)
        })
}

fn unreadable(why: impl std::fmt::Display) -> String {
    format!(
        "conductor's database can't be read: {}",
        one_line(&why.to_string())
    )
}

/// Whether there are `blocking` findings and the gate showed each one.
fn shown(blocking: &[Value], accepted: &[AcceptedFinding]) -> Result<bool, String> {
    let mut all = !blocking.is_empty();
    for finding in blocking {
        let finding = finding.as_object().ok_or_else(|| {
            format!(
                "{FINDINGS_NOT_COMPARED}with what the review stop showed: it has a blocking \
                 finding that is not an object"
            )
        })?;
        all &= accepted.contains(&finding_key(finding));
    }
    Ok(all)
}

/// A finding as the gate records it (`finding_key` in `lib-findings.sh`).
fn finding_key(finding: &Object) -> AcceptedFinding {
    let trimmed = |key: &str| text(finding, key).trim().to_string();
    let severity = alt(finding.get("severity")).map_or("warning".to_string(), tostring);
    let message = alt(finding.get("message")).or_else(|| alt(finding.get("title")));
    AcceptedFinding {
        reviewer: trimmed("reviewer"),
        file: trimmed("file"),
        line: num(&number(finding, "line")).floor() as i64,
        severity: severity.trim().to_string(),
        message: message.map(tostring).unwrap_or_default().trim().to_string(),
    }
}

/// GitHub's approval of the PR.
pub(super) fn github_approval(pr: &RawPr) -> Option<GithubApproval> {
    if pr.review_decision.as_deref() != Some("APPROVED") {
        return None;
    }
    let by = pr
        .latest_reviews
        .iter()
        .flatten()
        .filter(|r| r.state == "APPROVED")
        .max_by(|a, b| a.submitted_at.cmp(&b.submitted_at))
        .and_then(|r| r.author.as_ref())
        .map(|author| author.login.clone())
        .filter(|login| !login.is_empty());
    Some(GithubApproval { by })
}

#[derive(Deserialize)]
struct Replies {
    replies: Vec<Value>,
}

/// The people whose replies answer the review: every blocking finding is about a removed or flipped
/// test, and for each one's file a person replied after the review and named it (#4141). A reply is
/// only a reason to review again, never a proof.
pub(super) fn answered_by(
    standing: &Standing,
    review: &Review,
    replies: Option<&Read>,
) -> Result<Vec<String>, String> {
    let Some(files) = sign_off_files(&review.blocking_findings) else {
        return Ok(Vec::new());
    };
    let since = standing.review.posted_at.as_deref();
    let since = since.ok_or("the review has no date to compare the replies with")?;
    let replies: Replies = replies
        .ok_or("nobody fetched the replies on the PR")?
        .json()?;
    let counted: Vec<&Object> = replies
        .replies
        .iter()
        .filter_map(Value::as_object)
        .filter(|reply| text(reply, "at").as_str() > since && is_persons_own(reply))
        .collect();
    let names =
        |reply: &Object, file: &str| names_file(&text(reply, "path"), &text(reply, "body"), file);
    if !files.iter().all(|f| counted.iter().any(|r| names(r, f))) {
        return Ok(Vec::new());
    }
    let mut people: Vec<String> = counted
        .iter()
        .filter(|r| files.iter().any(|f| names(r, f)))
        .map(|r| text(r, "author"))
        .collect();
    people.sort_unstable();
    people.dedup();
    Ok(people)
}

/// Whether the merge gate can ask about the review's findings: it is still to come, and the review
/// is complete and on the head.
fn gate_can_ask(review: &Review, request: &Request) -> bool {
    request.ask_sign_off
        && !request.after_gate
        && !review.incomplete
        && review.covers_head == Some(CoversHead::Exact)
}

/// Whether the finding names a file and isn't about a removed or flipped test.
fn is_ordinary(finding: &Value) -> bool {
    finding.as_object().is_some_and(|f| {
        f.get("sign_off") != Some(&Value::Bool(true)) && !text(f, "file").trim().is_empty()
    })
}

/// The files of the findings when each one is about a removed or flipped test and names its file.
fn sign_off_files(blocking: &[Value]) -> Option<Vec<String>> {
    let files: Option<Vec<String>> = blocking
        .iter()
        .map(|finding| {
            let finding = finding.as_object()?;
            let file = text(finding, "file").trim().to_string();
            let sign_off = finding.get("sign_off") == Some(&Value::Bool(true));
            (sign_off && !file.is_empty()).then_some(file)
        })
        .collect();
    files.filter(|files| !files.is_empty())
}

/// Written by a person the repo trusts: not an app's, an agent's or conductor's own post.
fn is_persons_own(reply: &Object) -> bool {
    TRUSTED_ASSOCIATIONS.contains(&text(reply, "author_association").as_str())
        && written_by_person(
            &text(reply, "author"),
            &text(reply, "author_type"),
            &text(reply, "body"),
        )
}
