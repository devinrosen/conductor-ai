//! Answering a ticket that its ready check held as not ready, in one call (`queue answer`, #4519).
//!
//! [`answer_item`] does what an agent otherwise does in four steps:
//!
//! 1. Refuse, changing nothing: an agent without `answer_holds` (the rule of `queue recheck`,
//!    #3999), an item that isn't held as not ready (or settling), a ticket that isn't a GitHub
//!    issue, an item a recheck would refuse, an empty text, and a text that names a private
//!    registered repo (the guard of `github check-text`, [`PrivateNamesGuard`]).
//! 2. Post the text as a comment on the issue, with the `gh` account in use.
//! 3. Sync what the check reads: the issue again, with its "blocked by" relation and the state of
//!    each issue it names, and then each of its blockers that is a synced ticket, so the check is
//!    told their current state. The comments aren't stored: the check reads them from GitHub.
//! 4. Check it again, through the same path as `queue recheck` ([`super::recheck`]).
//!
//! The call is recorded as a [`QueueActionKind::Recheck`] with the detail `answered: <status>`.
//! When step 3 or 4 fails, the comment stays: the error, an [`AnswerUnfinished`], says that it was
//! posted and which command to run next, so nobody posts it twice.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::actor::{record_on_item, Caller, QueueActionKind};
use super::parking::{park_kind, ParkKind};
use super::recheck::{judge, recheck_unrecorded, RecheckOutcome};
use super::retry::{refusal_reasons, ticket_source_type};
use super::watch::{authorize, AgentAction};
use super::{resolve_item, QueueItem};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::github::parse_github_remote;
use crate::private_names::{PrivateNamesGuard, VisibilitySource};
use crate::tickets::{TicketInput, TicketSyncer};

/// What `queue answer` asks of GitHub. A trait so tests post and fetch nothing.
pub trait AnswerGithub {
    /// Post `body` as a comment on issue `number` of `owner/name`. Returns the comment's URL when
    /// it is known.
    fn post_comment(
        &self,
        owner: &str,
        name: &str,
        number: &str,
        body: &str,
    ) -> Result<Option<String>>;

    /// Issue `number` of `owner/name`, with its "blocked by" relation and the state of the issues
    /// it names, as a ticket sync reads it.
    fn fetch_issue(&self, owner: &str, name: &str, number: i64) -> Result<TicketInput>;
}

/// [`AnswerGithub`] backed by `gh issue comment` and `gh issue view` (with the relation's query).
#[derive(Debug, Clone, Copy, Default)]
pub struct GhAnswerGithub;

impl AnswerGithub for GhAnswerGithub {
    fn post_comment(
        &self,
        owner: &str,
        name: &str,
        number: &str,
        body: &str,
    ) -> Result<Option<String>> {
        crate::github::comment_on_issue(owner, name, number, body)
    }

    fn fetch_issue(&self, owner: &str, name: &str, number: i64) -> Result<TicketInput> {
        crate::github::fetch_github_issue(owner, name, number, None)
    }
}

refusal_reasons! {
    /// Why `queue answer` refused an answer of its own accord. The refusals it shares with
    /// `queue recheck` are a [`super::RecheckRefusal`], those of an agent's permission a
    /// [`super::watch::AgentRefusal`], and a private name a
    /// [`crate::private_names::PrivateNamesRefusal`].
    AnswerRefusalReason {
        /// The item isn't held as not ready: there is no question to answer.
        NotHeld => "queue_item_not_held",
        /// The ticket isn't a GitHub issue, or its repo isn't on GitHub.
        NotGithub => "queue_answer_not_github",
        /// The text is empty.
        EmptyText => "queue_answer_empty",
    }
}

/// A refused answer. Nothing was posted or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerRefusal {
    pub reason: AnswerRefusalReason,
    /// The sentence to show a person.
    pub message: String,
}

fn refusal(reason: AnswerRefusalReason, message: String) -> ConductorError {
    ConductorError::QueueAnswerRefused(Box::new(AnswerRefusal { reason, message }))
}

/// The step that failed after the comment was posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerStep {
    /// Reading the issue, or one of its blockers, again.
    Sync,
    /// Making the check due.
    Recheck,
}

/// An answer that was posted, after which the sync or the recheck failed. The comment stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerUnfinished {
    /// The posted comment, when `gh` printed its URL.
    pub comment_url: Option<String>,
    pub failed: AnswerStep,
    /// The command (or commands, in order) to run next.
    pub next: String,
    /// The sentence to show a person: that the comment was posted, what failed, and `next`.
    pub message: String,
}

/// What [`answer_item`] did.
#[derive(Debug, Clone)]
pub struct AnswerOutcome {
    /// The recheck, and the item after it.
    pub recheck: RecheckOutcome,
    /// The posted comment, when `gh` printed its URL.
    pub comment_url: Option<String>,
    /// The blockers whose tickets were synced along with the item's own.
    pub blockers_synced: usize,
}

impl AnswerOutcome {
    /// What was done and what happens now, in words for a person. The CLI and MCP show it.
    pub fn message(&self, runner_running: bool) -> String {
        let label = self.recheck.item.label();
        let url = self
            .comment_url
            .as_deref()
            .map(|url| format!(" ({url})"))
            .unwrap_or_default();
        let blockers = match self.blockers_synced {
            0 => String::new(),
            1 => " and its blocker".to_string(),
            n => format!(" and its {n} blockers"),
        };
        format!(
            "Posted the answer on {label}{url} and synced its ticket{blockers}. {}",
            self.recheck.message(runner_running)
        )
    }
}

/// Answer the questions of the held item `spec` names (see [`resolve_item`]) with `text`, sync
/// its ticket and check it again (`conductor queue answer`, `conductor_queue_answer`). `github`
/// posts and fetches; `visibility` says which registered repos are private.
pub fn answer_item(
    conn: &Connection,
    config: &Config,
    spec: &str,
    text: &str,
    caller: impl Into<Caller>,
    github: &dyn AnswerGithub,
    visibility: &dyn VisibilitySource,
) -> Result<AnswerOutcome> {
    answer_item_at(
        conn,
        config,
        spec,
        text,
        caller,
        github,
        visibility,
        Utc::now(),
    )
}

/// [`answer_item`], as a change made at `now`.
#[allow(clippy::too_many_arguments)]
pub fn answer_item_at(
    conn: &Connection,
    config: &Config,
    spec: &str,
    text: &str,
    caller: impl Into<Caller>,
    github: &dyn AnswerGithub,
    visibility: &dyn VisibilitySource,
    now: DateTime<Utc>,
) -> Result<AnswerOutcome> {
    let caller = caller.into();
    let item = resolve_item(conn, spec)?;
    let (owner, name) = refuse_or_target(conn, config, &item, text, &caller, visibility, now)?;
    let label = item.label();

    let comment_url = github
        .post_comment(&owner, &name, &item.ticket_source_id, text)
        .map_err(|e| match e {
            // The outcome is unknown: the comment may be on the issue.
            ConductorError::Io(_) => ConductorError::TicketSync(format!(
                "posting the answer on {label} may or may not have worked: {e}; look at the \
                 issue before running `queue answer` again, or the answer may be posted twice"
            )),
            e => ConductorError::TicketSync(format!(
                "posting the answer on {label} failed, and nothing was posted: {e}"
            )),
        })?;
    let posted = |failed: AnswerStep, what: &str, e: &ConductorError| {
        unfinished(&item, comment_url.clone(), failed, what, e)
    };

    let blockers_synced = sync_ticket(conn, &item, &owner, &name, github)
        .map_err(|e| posted(AnswerStep::Sync, "syncing its ticket", &e))?;
    let recheck = recheck_unrecorded(conn, config, &item, now)
        .map_err(|e| posted(AnswerStep::Recheck, "checking it again", &e))?;
    record_on_item(
        conn,
        caller.actor,
        QueueActionKind::Recheck,
        &item,
        Some(format!("answered: {}", recheck.status.name())),
        None,
        now,
    );
    Ok(AnswerOutcome {
        recheck,
        comment_url,
        blockers_synced,
    })
}

/// Every refusal, before anything is posted: `Ok` with the issue's `(owner, name)` when the answer
/// may be posted.
fn refuse_or_target(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    text: &str,
    caller: &Caller,
    visibility: &dyn VisibilitySource,
    now: DateTime<Utc>,
) -> Result<(String, String)> {
    let label = item.label();
    authorize(
        conn,
        caller,
        Some(&item.repo_id),
        &AgentAction::Recheck,
        now,
    )?;
    if !matches!(
        park_kind(item),
        Some(ParkKind::NotReady | ParkKind::Settling)
    ) {
        return Err(refusal(
            AnswerRefusalReason::NotHeld,
            format!(
                "{label} isn't held as not ready (it is {}), so there is no question of its check \
                 to answer; `conductor queue recheck {label}` checks a ticket that hasn't started \
                 again",
                item.shown_state()
            ),
        ));
    }
    let source = ticket_source_type(conn, item)?.unwrap_or_else(|| "unknown".to_string());
    let remote: String = conn.query_row(
        "SELECT remote_url FROM repos WHERE id = :id",
        named_params! { ":id": item.repo_id },
        |r| r.get(0),
    )?;
    let target = parse_github_remote(&remote).filter(|_| source == "github");
    let Some(target) = target else {
        return Err(refusal(
            AnswerRefusalReason::NotGithub,
            format!(
                "`queue answer` posts only to GitHub issues, and {label} is a {source} ticket: \
                 answer it there, then run `conductor queue recheck {label}`"
            ),
        ));
    };
    // A held item is parked, so the runner isn't starting it, whatever is left of a claim.
    judge(item, config.queue_check_enabled(&item.repo_slug), false)?;
    if text.trim().is_empty() {
        return Err(refusal(
            AnswerRefusalReason::EmptyText,
            format!("the answer for {label} is empty, so there is nothing to post"),
        ));
    }
    PrivateNamesGuard::new(conn, config, visibility).check_target(&item.repo_slug, &[text])?;
    Ok(target)
}

/// Read the item's issue again and store it, its relation and the state of what it names, then
/// each of its blockers that is a synced GitHub ticket. Returns how many blockers were synced.
fn sync_ticket(
    conn: &Connection,
    item: &QueueItem,
    owner: &str,
    name: &str,
    github: &dyn AnswerGithub,
) -> Result<usize> {
    let number: i64 = item.ticket_source_id.parse().map_err(|_| {
        ConductorError::InvalidInput(format!(
            "{} has no GitHub issue number: {}",
            item.label(),
            item.ticket_source_id
        ))
    })?;
    let syncer = TicketSyncer::new(conn);
    let ticket = github
        .fetch_issue(owner, name, number)
        .map_err(|e| ConductorError::TicketSync(format!("reading {owner}/{name}#{number}: {e}")))?;
    syncer.upsert_tickets(&item.repo_id, &[ticket])?;

    let mut remotes: HashMap<String, Option<(String, String)>> = HashMap::new();
    let mut synced = 0;
    let mut skipped = Vec::new();
    for (blocker, _origin) in syncer.get_blocker_origins(&item.ticket_id)? {
        if blocker.source_type != "github" {
            continue;
        }
        let remote = match remotes.get(&blocker.repo_id) {
            Some(remote) => remote.clone(),
            None => {
                let remote: Option<String> = conn
                    .query_row(
                        "SELECT remote_url FROM repos WHERE id = :id",
                        named_params! { ":id": blocker.repo_id },
                        |r| r.get(0),
                    )
                    .optional()?;
                let remote = remote.and_then(|url| parse_github_remote(&url));
                remotes.insert(blocker.repo_id.clone(), remote.clone());
                remote
            }
        };
        let (Some((owner, name)), Ok(number)) = (remote, blocker.source_id.parse::<i64>()) else {
            skipped.push(blocker.source_id.clone());
            continue;
        };
        let ticket = github.fetch_issue(&owner, &name, number).map_err(|e| {
            ConductorError::TicketSync(format!("reading blocker {owner}/{name}#{number}: {e}"))
        })?;
        syncer.upsert_tickets(&blocker.repo_id, &[ticket])?;
        synced += 1;
    }
    if !skipped.is_empty() {
        tracing::warn!(
            "queue answer: {} blocker(s) of {} are not on a GitHub remote and were not re-read: {}",
            skipped.len(),
            item.label(),
            skipped.join(", ")
        );
    }
    Ok(synced)
}

/// The error of a step that failed after the comment was posted.
fn unfinished(
    item: &QueueItem,
    comment_url: Option<String>,
    failed: AnswerStep,
    what: &str,
    error: &ConductorError,
) -> ConductorError {
    let label = item.label();
    let recheck = format!("conductor queue recheck {label}");
    let commands = match failed {
        AnswerStep::Sync => vec![
            format!("conductor tickets sync {}", item.repo_slug),
            recheck,
        ],
        AnswerStep::Recheck => vec![recheck],
    };
    let quoted: Vec<String> = commands.iter().map(|c| format!("`{c}`")).collect();
    let url = comment_url
        .as_deref()
        .map(|url| format!(" ({url})"))
        .unwrap_or_default();
    let message = format!(
        "The answer was posted on {label}{url}, but {what} failed: {error}. Don't post it again: \
         run {}.",
        quoted.join(", then ")
    );
    ConductorError::QueueAnswerUnfinished(Box::new(AnswerUnfinished {
        comment_url,
        failed,
        next: commands.join(", then "),
        message,
    }))
}
