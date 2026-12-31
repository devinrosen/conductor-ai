//! What people said about the PR: accepted findings, sign-offs, approvals and replies.

use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;

use super::super::review_state::model::{alt, num, number, text, tostring, Object};
use super::super::review_state::names_file;
use super::{
    one_line, Acceptance, DataState, GithubApproval, Pr, RawPr, Read, Review, Standing,
    PR_UNREADABLE,
};
use crate::github::TRUSTED_ASSOCIATIONS;
use crate::workflow::review_acceptance::{
    acceptance_for_pr, repo_of_run, withheld_sign_off_for_pr, AcceptanceLookup, AcceptedFinding,
    WithheldLookup, WithheldSignOff,
};

/// The first line of a review that asks for changes.
const CHANGES_REQUESTED: &str = "## Conductor Review Swarm — Changes Requested";
/// What an agent's comment starts with: agents can post under the developer's own login.
const AGENT_PREFIXES: [&str; 2] = ["[Pushback on", "[Clarify on"];
/// The start of every marker conductor puts in what it posts.
const CONDUCTOR_MARKER: &str = "<!-- conductor-";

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

impl Asked<'_> {
    /// A person's acceptance of the blocking findings of the standing review. It counts only when
    /// it was posted on the PR and the gate showed every one of them (#3853). An incomplete review
    /// can't be accepted.
    pub(super) fn acceptance(
        &self,
        standing: &Standing,
        review: &Review,
    ) -> Result<Option<Acceptance>, String> {
        if review.overall_approved || review.incomplete {
            return Ok(None);
        }
        let Some(commit) = review.commit.as_deref().filter(|c| c.len() == 40) else {
            return Ok(None);
        };
        let Some((conn, repo_id, _)) = self.repo()? else {
            return Ok(None);
        };
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let lookup = acceptance_for_pr(conn, &repo_id, pr.number, commit)
            .map_err(|e| unreadable(&e.to_string()))?;
        let AcceptanceLookup::Accepted(accepted) = lookup else {
            return Ok(None);
        };
        let covered = match review.data {
            DataState::Readable => shown(&review.blocking_findings, &accepted.findings)?,
            // Its findings can't be compared, so it must be the very review the gate was about.
            DataState::Missing => {
                review.id.to_string() == accepted.review_id
                    && standing.heading() == CHANGES_REQUESTED
            }
            DataState::Unreadable => false,
        };
        Ok((covered && accepted.recorded).then(|| Acceptance {
            by: accepted.accepted_by,
            at: accepted.accepted_at,
            commit: accepted.head_sha,
            covers_head: review.covers_head.clone(),
        }))
    }

    /// A person's sign-off of the PR's withheld review in an earlier `prepare-merge` run (#4649).
    pub(super) fn sign_off(&self) -> Result<Option<WithheldSignOff>, String> {
        let Some((conn, repo_id, run_id)) = self.repo()? else {
            return Ok(None);
        };
        let pr = self.pr.ok_or(PR_UNREADABLE)?;
        let lookup = withheld_sign_off_for_pr(conn, &repo_id, run_id, pr.number)
            .map_err(|e| unreadable(&e.to_string()))?;
        Ok(match lookup {
            WithheldLookup::SignedOff(sign_off) => Some(*sign_off),
            WithheldLookup::NotSignedOff { .. } => None,
        })
    }

    /// The database, with the repo of the run that asks and that run's ID. `None` when there is no
    /// run, no database, or no such run in it: nobody can have answered then.
    fn repo(&self) -> Result<Option<(&Connection, String, &str)>, String> {
        let Some(run_id) = self.run_id else {
            return Ok(None);
        };
        let conn = match self.db {
            Database::Missing => return Ok(None),
            Database::Unreadable(why) => return Err(unreadable(why)),
            Database::Open(conn) => conn,
        };
        let repo_id = repo_of_run(conn, run_id).map_err(|e| unreadable(&e.to_string()))?;
        Ok(repo_id.map(|repo_id| (*conn, repo_id, run_id)))
    }
}

fn unreadable(why: &str) -> String {
    format!("conductor's database can't be read: {}", one_line(why))
}

/// Whether there are `blocking` findings and the gate showed each one.
fn shown(blocking: &[Value], accepted: &[AcceptedFinding]) -> Result<bool, String> {
    let mut all = !blocking.is_empty();
    for finding in blocking {
        let finding = finding.as_object().ok_or(
            "could not compare the review with what the review stop showed: it has a blocking \
             finding that is not an object",
        )?;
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
    let names = |reply: &Object, file: &str| {
        names_file(&text(reply, "path"), &text(reply, "body"), file)
    };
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
    let body = text(reply, "body");
    TRUSTED_ASSOCIATIONS.contains(&text(reply, "author_association").as_str())
        && text(reply, "author_type") != "Bot"
        && !text(reply, "author").ends_with("[bot]")
        && !body.contains(CONDUCTOR_MARKER)
        && !AGENT_PREFIXES.iter().any(|prefix| body.starts_with(prefix))
}
