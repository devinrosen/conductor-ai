//! Checking that queued tickets are ready before the queue starts them (#3872).
//!
//! When tickets are added to the queue, the runner checks each new one with
//! [`CHECK_WORKFLOW`] before it starts any work on them: one check at a time, only while no queue
//! run or merge is in flight, and through usage admission like any run. A ready ticket goes on.
//! A ticket that isn't ready is parked as not ready ([`super::ParkKind::NotReady`]) with its
//! questions as the reason: it needs a person, its dependents wait behind it and other tickets go
//! on. Once every new ticket is checked, one `queue.items_not_ready` notification lists all the
//! held tickets.
//!
//! The verdict is stored per ticket (`ticket_checks`) with a [`fingerprint`] of the ticket's
//! title, body, labels and comments, leaving out the check's own assessment comment and labels,
//! and of the repo's own rules ([`RULES_FILE`]) at the item's base branch. A verdict whose
//! fingerprint still matches is reused, also after a runner restart or a remove and re-add. A
//! held ticket whose fingerprint changes (an edit, a comment, a label or a change to the rules)
//! is checked again.
//!
//! A repo adds rules of its own to the check in [`RULES_FILE`] (#4011). The check's agent reads
//! the file from `origin/<base branch>`, named by [`BASE_BRANCH_INPUT`], and applies its rules
//! after the shared criteria. The runner fetches that branch before it reads a fingerprint.
//!
//! The check is told the queue's view of the ticket's blockers ([`BLOCKERS_INPUT`], #3921): each
//! one that hasn't merged, its state, whether it is queued and whether the queue waits for it,
//! from the same data `queue status` shows as `waiting_on`. A blocker the queue waits for is no
//! reason to hold the ticket. The input goes only to a [`CHECK_WORKFLOW`] that declares it, so a
//! repo on an older pipeline base gets today's check.
//!
//! A check that fails (an error, not a verdict) doesn't hold the ticket: it starts, with a note
//! that it wasn't checked. A ticket that already has a worktree or a PR isn't checked.
//!
//! An item's check is in `queue_items.check_*` ([`ItemCheck`]): `NULL` when the item isn't
//! checked at all (the check was turned off, or the item predates it).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::runner::{
    admit_or_hold, beat, note_error, run_held, HoldKind, QueueHost, RunnerState, StartError,
    TickReport,
};
use super::{
    list_items, park_item, parking, ParkKind, ParkedFrom, QueueItem, QueueState, CLEAR_PARK_SQL,
};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::RepoManager;

/// The workflow that checks a ticket: it assesses the ticket and posts (or updates) one marked
/// comment with the verdict.
pub const CHECK_WORKFLOW: &str = "qualify-ticket-comment";
/// The step of [`CHECK_WORKFLOW`] whose markers carry the verdict and whose context carries the
/// questions.
pub const ASSESS_STEP: &str = "assess-ticket-readiness";
/// What the check's own comment starts with. A comment that contains it is left out of the
/// fingerprint, so posting the verdict doesn't count as a change to the ticket.
pub const ASSESSMENT_MARKER: &str = "<!-- conductor:assessment -->";
/// The [`CHECK_WORKFLOW`] input that carries the queue's view of the ticket's blockers (#3921).
/// Passed only when the workflow declares it.
pub const BLOCKERS_INPUT: &str = "queue_blockers";
/// The [`CHECK_WORKFLOW`] input that names the item's base branch, where the check reads
/// [`RULES_FILE`] (#4011). Passed only when the workflow declares it.
pub const BASE_BRANCH_INPUT: &str = "queue_base_branch";
/// A repo's own rules for the check, applied after the shared criteria (#4011). Read from
/// `origin/<the item's base branch>`, never from a working tree.
pub const RULES_FILE: &str = ".conductor/ready-check.md";
/// The labels `comment-ticket-assessment.sh` puts on a ticket after a check. They are left out of
/// the fingerprint, so labelling the verdict doesn't count as a change to the ticket.
pub const CHECK_LABELS: [&str; 3] = ["qualified", "needs-work", "pending-close"];
/// How often a held ticket is re-read for a change when no sync showed one. The sync doesn't
/// fetch comments, so this is what catches an answer given in a comment.
pub const CHECK_REFRESH_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often the runner brings a repo's checkout up to date with `origin` before a ready check
/// (#3979), and fetches a base branch before a fingerprint read (#4011): the checks of one tick
/// fetch once.
pub const CHECKOUT_SYNC_EVERY: Duration = Duration::from_secs(60);
/// The most held tickets re-read from GitHub in one tick; the others wait for the next.
pub(super) const MAX_REREADS_PER_TICK: usize = 2;
/// The longest park reason a held ticket gets; its full questions are in `check.questions`.
const REASON_MAX_CHARS: usize = 200;

/// Where an item's check stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    /// To be checked before any new work starts.
    Due,
    /// Its check run is in flight (`run_id`).
    Checking,
    /// Checked and ready.
    Passed,
    /// Checked and not ready: the item is parked with the questions.
    Held,
    /// The check failed (an error, not a verdict); the item goes on unchecked, `note` says why.
    Failed,
    /// Not checked: the ticket already had a worktree or a PR.
    Skipped,
    /// A person started it anyway (`queue approve`) after it was held.
    Overridden,
}

impl CheckState {
    pub const ALL: [CheckState; 7] = [
        CheckState::Due,
        CheckState::Checking,
        CheckState::Passed,
        CheckState::Held,
        CheckState::Failed,
        CheckState::Skipped,
        CheckState::Overridden,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CheckState::Due => "due",
            CheckState::Checking => "checking",
            CheckState::Passed => "passed",
            CheckState::Held => "held",
            CheckState::Failed => "failed",
            CheckState::Skipped => "skipped",
            CheckState::Overridden => "overridden",
        }
    }
}

impl fmt::Display for CheckState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CheckState {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        CheckState::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| format!("unknown check state: {s}"))
    }
}

crate::impl_sql_enum!(CheckState);

/// A stored verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ready,
    NotReady,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Ready => "ready",
            Verdict::NotReady => "not_ready",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Verdict {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "ready" => Ok(Verdict::Ready),
            "not_ready" => Ok(Verdict::NotReady),
            other => Err(format!("unknown check verdict: {other}")),
        }
    }
}

crate::impl_sql_enum!(Verdict);

/// An item's check, as `queue status --json`, `conductor_queue_status` and `GET /api/queue`
/// show it. `null` on an item that isn't checked (the check was off when it was added).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ItemCheck {
    pub state: CheckState,
    /// Why a `failed` check didn't check the ticket, or why a held ticket couldn't be re-read.
    pub note: Option<String>,
    /// The check's `qualify-ticket-comment` run.
    pub run_id: Option<String>,
    /// The fingerprint of the ticket's title, body, labels and comments, and of the repo's ready-check rules, when it was checked.
    pub fingerprint: Option<String>,
    /// The ticket's stored verdict, when it has one.
    pub verdict: Option<Verdict>,
    /// The questions of a `not_ready` verdict.
    pub questions: Option<String>,
    /// When the stored verdict was reached (RFC 3339).
    pub checked_at: Option<String>,
}

/// The check's columns of `ITEM_SELECT`, read into an [`ItemCheck`]. `None` when the item isn't
/// checked.
pub(super) fn item_check(row: &rusqlite::Row) -> rusqlite::Result<Option<ItemCheck>> {
    let Some(state) = row.get::<_, Option<CheckState>>("check_state")? else {
        return Ok(None);
    };
    Ok(Some(ItemCheck {
        state,
        note: row.get("check_note")?,
        run_id: row.get("check_run_id")?,
        fingerprint: row.get("check_fingerprint")?,
        verdict: row.get("check_verdict")?,
        questions: row.get("check_questions")?,
        checked_at: row.get("check_checked_at")?,
    }))
}

impl QueueItem {
    /// The state of the item's check; `None` when it isn't checked.
    pub fn check_state(&self) -> Option<CheckState> {
        self.check.as_ref().map(|c| c.state)
    }
}

/// One comment of a ticket, for [`fingerprint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketComment {
    pub author: String,
    pub body: String,
}

/// What [`fingerprint`] covers of a ticket and of its repo.
#[derive(Debug, Clone, Copy)]
pub struct FingerprintParts<'a> {
    pub title: &'a str,
    pub body: &'a str,
    /// The names of the ticket's labels, in any order.
    pub labels: &'a [String],
    /// The ticket's comments, oldest first.
    pub comments: &'a [TicketComment],
    /// The content of the repo's [`RULES_FILE`]; `None` when it has none.
    pub rules: Option<&'a str>,
}

/// The sha256 (hex) of a ticket's title, body, labels and comments, and of its repo's rules file
/// (#4011). The labels are sorted, so their order doesn't matter, and [`CHECK_LABELS`] are left
/// out. A comment that starts with [`ASSESSMENT_MARKER`] and was written by `own_login` (the
/// identity that posts the check's comment) is the check's own and is left out. Anyone else's
/// comment counts, marker or not. Each part is length-prefixed, the labels are counted and the
/// rules are tagged as present or absent, so text moved from one part to the next still changes
/// it.
pub fn fingerprint(parts: &FingerprintParts<'_>, own_login: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut labels: Vec<&str> = parts
        .labels
        .iter()
        .map(String::as_str)
        .filter(|l| !CHECK_LABELS.iter().any(|own| own.eq_ignore_ascii_case(l)))
        .collect();
    labels.sort_unstable();
    labels.dedup();

    let mut hasher = Sha256::new();
    let mut part = |s: &str| {
        hasher.update((s.len() as u64).to_le_bytes());
        hasher.update(s.as_bytes());
    };
    part(parts.title);
    part(parts.body);
    part(&labels.len().to_string());
    for label in labels {
        part(label);
    }
    match parts.rules {
        Some(rules) => {
            part("rules");
            part(rules);
        }
        None => part("no rules"),
    }
    for c in parts
        .comments
        .iter()
        .filter(|c| !(c.author == own_login && c.body.trim_start().starts_with(ASSESSMENT_MARKER)))
    {
        part(&c.author);
        part(&c.body);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The content of `repo`'s [`RULES_FILE`] at `origin/<base_branch>`, as last fetched. `None` when
/// the branch has no such file, and, with a logged warning, when `origin` has no such branch.
fn repo_rules(repo: &crate::repo::Repo, base_branch: &str) -> Result<Option<String>> {
    let git_ref = format!("origin/{base_branch}");
    let root = std::path::Path::new(&repo.local_path);
    match crate::git::file_at_ref(root, &git_ref, RULES_FILE) {
        // `rev-parse --verify --quiet` exits 1 only for a ref that doesn't exist.
        Err(ConductorError::Git(f)) if f.exit_code == Some(1) => {
            tracing::warn!(
                "queue: {} has no {git_ref}, so its ready check has no {RULES_FILE}",
                repo.slug
            );
            Ok(None)
        }
        other => other,
    }
}

/// The fingerprint of GitHub issue `issue_number` of `repo` as GitHub has it now: its title,
/// body, labels and comments, read with `gh` ([`crate::github::fetch_issue_text`]), and the
/// repo's [`RULES_FILE`] at `origin/<base_branch>`.
pub fn github_fingerprint(
    repo: &crate::repo::Repo,
    issue_number: &str,
    base_branch: &str,
) -> Result<String> {
    let (owner, name) = crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
        ConductorError::InvalidInput(format!(
            "{} has no GitHub remote, so its tickets can't be checked",
            repo.slug
        ))
    })?;
    let rules = repo_rules(repo, base_branch)?;
    let issue = crate::github::fetch_issue_text(&owner, &name, issue_number)?;
    let comments: Vec<TicketComment> = issue
        .comments
        .into_iter()
        .map(|c| TicketComment {
            author: c.author,
            body: c.body,
        })
        .collect();
    let own_login = crate::github::current_user_login()?;
    Ok(fingerprint(
        &FingerprintParts {
            title: &issue.title,
            body: &issue.body,
            labels: &issue.labels,
            comments: &comments,
            rules: rules.as_deref(),
        },
        &own_login,
    ))
}

/// A ticket's stored verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredVerdict {
    pub fingerprint: String,
    pub verdict: Verdict,
    pub questions: Option<String>,
    pub run_id: Option<String>,
    pub checked_at: String,
}

/// The verdict stored for `ticket_id`, if any.
pub fn get_verdict(conn: &Connection, ticket_id: &str) -> Result<Option<StoredVerdict>> {
    Ok(conn
        .query_row(
            "SELECT fingerprint, verdict, questions, run_id, checked_at FROM ticket_checks \
             WHERE ticket_id = :t",
            named_params! { ":t": ticket_id },
            |r| {
                Ok(StoredVerdict {
                    fingerprint: r.get(0)?,
                    verdict: r.get(1)?,
                    questions: r.get(2)?,
                    run_id: r.get(3)?,
                    checked_at: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Every stored verdict with its ticket's ID, also of tickets that aren't queued.
pub(super) fn list_verdicts(conn: &Connection) -> Result<Vec<(String, StoredVerdict)>> {
    query_collect(
        conn,
        "SELECT ticket_id, fingerprint, verdict, questions, run_id, checked_at \
         FROM ticket_checks ORDER BY ticket_id",
        [],
        |r| {
            Ok((
                r.get("ticket_id")?,
                StoredVerdict {
                    fingerprint: r.get("fingerprint")?,
                    verdict: r.get("verdict")?,
                    questions: r.get("questions")?,
                    run_id: r.get("run_id")?,
                    checked_at: r.get("checked_at")?,
                },
            ))
        },
    )
}

/// Store `verdict` as `ticket_id`'s, replacing any earlier one.
pub fn upsert_verdict(conn: &Connection, ticket_id: &str, verdict: &StoredVerdict) -> Result<()> {
    conn.execute(
        "INSERT INTO ticket_checks (ticket_id, fingerprint, verdict, questions, run_id, checked_at) \
         VALUES (:t, :f, :v, :q, :r, :at) \
         ON CONFLICT(ticket_id) DO UPDATE SET fingerprint = excluded.fingerprint, \
         verdict = excluded.verdict, questions = excluded.questions, run_id = excluded.run_id, \
         checked_at = excluded.checked_at",
        named_params! {
            ":t": ticket_id, ":f": verdict.fingerprint, ":v": verdict.verdict,
            ":q": verdict.questions, ":r": verdict.run_id, ":at": verdict.checked_at,
        },
    )?;
    Ok(())
}

/// Forget `ticket_id`'s verdict, so its next check runs (`queue retry` on a held ticket).
pub fn delete_verdict(conn: &Connection, ticket_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM ticket_checks WHERE ticket_id = :t",
        named_params! { ":t": ticket_id },
    )?;
    Ok(())
}

/// The check state a new item gets when it is added: `due` when `check` is on, `skipped` when the
/// ticket already has an active worktree or a known PR, `None` when the check is off.
pub(super) fn initial_state(
    conn: &Connection,
    ticket_id: &str,
    check: bool,
) -> Result<Option<CheckState>> {
    if !check {
        return Ok(None);
    }
    let started: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM worktrees WHERE ticket_id = :t AND status = 'active') \
         OR EXISTS (SELECT 1 FROM queue_items WHERE ticket_id = :t AND pr_number IS NOT NULL)",
        named_params! { ":t": ticket_id },
        |r| r.get(0),
    )?;
    Ok(Some(if started {
        CheckState::Skipped
    } else {
        CheckState::Due
    }))
}

/// Set every check column of an item.
fn set_check(
    conn: &Connection,
    item_id: &str,
    state: CheckState,
    run_id: Option<&str>,
    note: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE queue_items SET check_state = :s, check_run_id = :r, check_note = :n, \
         check_fingerprint = :f, updated_at = :now WHERE id = :id",
        named_params! {
            ":s": state, ":r": run_id, ":n": note, ":f": fingerprint,
            ":now": Utc::now().to_rfc3339(), ":id": item_id,
        },
    )?;
    Ok(())
}

/// The item's check is due and it may be checked now: it is `pending` or `ready`, or waits behind
/// another item (its check doesn't depend on that one).
pub fn is_due(item: &QueueItem) -> bool {
    item.check_state() == Some(CheckState::Due)
        && match item.state {
            QueueState::Pending | QueueState::Ready => true,
            QueueState::Parked => item.parked_from == Some(ParkedFrom::Dependency),
            _ => false,
        }
}

/// The item's check run is in flight.
pub fn is_checking(item: &QueueItem) -> bool {
    item.check_state() == Some(CheckState::Checking) && !item.state.is_finished()
}

/// The item isn't started before its check passes: its check is due or in flight.
pub fn awaits_check(item: &QueueItem) -> bool {
    matches!(
        item.check_state(),
        Some(CheckState::Due | CheckState::Checking)
    )
}

/// Some item's check is due or in flight: the runner starts no new work until every check ends,
/// so the checks come first and the held tickets are reported together.
pub(super) fn checks_pending(items: &[QueueItem]) -> bool {
    items.iter().any(|i| is_due(i) || is_checking(i))
}

/// Some item's check run is in flight: no other launch goes next to it.
pub(super) fn check_in_flight(items: &[QueueItem]) -> bool {
    items.iter().any(is_checking)
}

/// What a held ticket shows when its check gave no questions.
const NO_QUESTIONS: &str = "no questions given";

/// The non-blank lines of `questions`, trimmed, with a leading list or heading mark removed.
/// Every place that shows a held ticket's questions reads them through this.
pub fn question_lines(questions: &str) -> impl Iterator<Item = &str> {
    questions
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*', '#']).trim())
        .filter(|l| !l.is_empty())
}

/// The first of the `questions`, or a note that there were none.
pub fn first_question(questions: &str) -> &str {
    question_lines(questions).next().unwrap_or(NO_QUESTIONS)
}

/// The first question, shortened for a park reason.
fn first_line(questions: &str) -> String {
    let line = first_question(questions);
    if line.chars().count() > REASON_MAX_CHARS {
        let cut: String = line.chars().take(REASON_MAX_CHARS).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

/// The reason a held ticket's park shows.
pub fn not_ready_reason(questions: &str) -> String {
    format!("not ready: {}", first_line(questions))
}

/// Hold `item` as not ready with `questions`, in one transaction: its check becomes `held` and it
/// is parked from the run lane. Its dependents are parked behind it afterwards. No notification:
/// held tickets are announced together ([`notify_held`]).
fn hold(
    conn: &Connection,
    item: &QueueItem,
    questions: &str,
    run_id: Option<&str>,
    fingerprint: &str,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    set_check(
        &tx,
        &item.id,
        CheckState::Held,
        run_id,
        None,
        Some(fingerprint),
    )?;
    park_item(
        &tx,
        &item.id,
        &not_ready_reason(questions),
        ParkedFrom::Run,
        None,
        None,
        None,
    )?;
    tx.commit()?;
    parking::reconcile_parked(conn)?;
    Ok(())
}

/// Apply a verdict to `item`: `passed`, or `held` and parked.
fn apply_verdict(conn: &Connection, item: &QueueItem, verdict: &StoredVerdict) -> Result<()> {
    match verdict.verdict {
        Verdict::Ready => set_check(
            conn,
            &item.id,
            CheckState::Passed,
            verdict.run_id.as_deref(),
            None,
            Some(&verdict.fingerprint),
        ),
        Verdict::NotReady => hold(
            conn,
            item,
            verdict.questions.as_deref().unwrap_or(""),
            verdict.run_id.as_deref(),
            &verdict.fingerprint,
        ),
    }
}

/// Record a failed check: the item goes on unchecked, with `note`.
fn fail(conn: &Connection, item: &QueueItem, note: &str) -> Result<()> {
    tracing::warn!("queue: {}: {note}", item.label());
    set_check(
        conn,
        &item.id,
        CheckState::Failed,
        item.check.as_ref().and_then(|c| c.run_id.as_deref()),
        Some(note),
        item.check.as_ref().and_then(|c| c.fingerprint.as_deref()),
    )
}

/// What the completed check run `run_id` decided, from the markers of its last completed
/// [`ASSESS_STEP`], with the precedence of `apply-qualification-label.sh`: `should_close`, then
/// `has_open_questions`, then `ticket_ready`. `None` when no step says.
pub(super) fn run_verdict(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<(Verdict, Option<String>)>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT markers_out, context_out FROM workflow_run_steps \
             WHERE workflow_run_id = :run AND step_name = :step AND status = 'completed' \
             ORDER BY position DESC, datetime(started_at) DESC, id DESC LIMIT 1",
            named_params! { ":run": run_id, ":step": ASSESS_STEP },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((markers, context)) = row else {
        return Ok(None);
    };
    let markers: Vec<String> = markers
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or_default();
    let has = |m: &str| markers.iter().any(|x| x == m);
    let questions = context.filter(|c| !c.trim().is_empty());
    Ok(if has("should_close") || has("has_open_questions") {
        Some((Verdict::NotReady, questions))
    } else if has("ticket_ready") {
        Some((Verdict::Ready, questions))
    } else {
        None
    })
}

/// Bring every item whose check is in flight up to date with its check run. An item marked
/// `checking` with no run (the runner died between marking it and launching) goes back to `due`.
pub(super) fn watch_checks(
    conn: &Connection,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    for item in list_items(conn)?.iter().filter(|i| is_checking(i)) {
        match watch_check(conn, host, state, item) {
            Ok(true) => report.moved.push(item.id.clone()),
            Ok(false) => {}
            Err(e) => note_error(report, format!("watching {}'s check: {e}", item.label())),
        }
    }
    Ok(())
}

/// [`watch_checks`] for one item. True when its check ended.
fn watch_check(
    conn: &Connection,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
) -> Result<bool> {
    let check = item.check.as_ref().expect("a checking item has a check");
    let fingerprint = check.fingerprint.clone().unwrap_or_default();
    let Some(run_id) = check.run_id.as_deref() else {
        set_check(
            conn,
            &item.id,
            CheckState::Due,
            None,
            None,
            check.fingerprint.as_deref(),
        )?;
        return Ok(true);
    };
    match check_end(conn, run_id, crate::workflow::classify_run(conn, run_id)?)? {
        CheckEnd::GoesOn => Ok(false),
        CheckEnd::Answered { verdict, questions } => {
            let stored = StoredVerdict {
                fingerprint,
                verdict,
                questions,
                run_id: Some(run_id.to_string()),
                checked_at: host.now().to_rfc3339(),
            };
            upsert_verdict(conn, &item.ticket_id, &stored)?;
            apply_verdict(conn, item, &stored)?;
            Ok(true)
        }
        // Check it again once the window resets.
        CheckEnd::UsageLimit { reset, message } => {
            let until = reset.unwrap_or_else(|| {
                host.now() + chrono::Duration::seconds(super::runner::DEFAULT_HOLD_SECS)
            });
            state.hold(conn, HoldKind::Run, until, &message)?;
            set_check(
                conn,
                &item.id,
                CheckState::Due,
                None,
                None,
                check.fingerprint.as_deref(),
            )?;
            Ok(true)
        }
        CheckEnd::NotChecked(note) => {
            fail(conn, item, &note)?;
            Ok(true)
        }
    }
}

/// How a check run ended, for its ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CheckEnd {
    /// It hasn't ended, or its usage-limit resume is coming.
    GoesOn,
    Answered {
        verdict: Verdict,
        questions: Option<String>,
    },
    /// It hit a usage limit, which is no verdict and no failure of the check. `reset` is when
    /// the window resets, if the message says.
    UsageLimit {
        reset: Option<DateTime<Utc>>,
        message: String,
    },
    /// It gave no verdict, for the reason in this note: the ticket goes on unchecked.
    NotChecked(String),
}

/// How the check run `run_id`, which is in `class`, ended.
pub(super) fn check_end(
    conn: &Connection,
    run_id: &str,
    class: crate::workflow::RunClass,
) -> Result<CheckEnd> {
    use crate::workflow::{failed_step_message, RunClass};

    Ok(match class {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => CheckEnd::GoesOn,
        RunClass::Completed => match run_verdict(conn, run_id)? {
            Some((verdict, questions)) => CheckEnd::Answered { verdict, questions },
            None => CheckEnd::NotChecked(format!(
                "not checked: the check run {run_id} ended without a verdict; it starts unchecked"
            )),
        },
        RunClass::Failed { reason, .. } => {
            let message = failed_step_message(conn, run_id).unwrap_or(reason);
            match crate::usage::limit::is_usage_limit_text(&message) {
                Some(reset) => CheckEnd::UsageLimit { reset, message },
                None => CheckEnd::NotChecked(format!(
                    "not checked: the check run failed: {}",
                    one_line(&message)
                )),
            }
        }
        RunClass::Stopped { reason } => CheckEnd::NotChecked(format!(
            "not checked: the check run stopped: {}",
            one_line(&reason)
        )),
        RunClass::Cancelled => CheckEnd::NotChecked("not checked: the check run was cancelled".into()),
        RunClass::Missing => CheckEnd::NotChecked(CHECK_RUN_GONE.into()),
    })
}

/// [`CheckEnd::NotChecked`]'s note for a check run whose row is gone.
pub(super) const CHECK_RUN_GONE: &str = "not checked: the check run no longer exists";
/// The note of a ticket that isn't on GitHub.
pub(super) const ONLY_GITHUB: &str =
    "not checked: only GitHub tickets are checked; it starts unchecked";

/// The note of a ticket that couldn't be read before its check.
pub(super) fn unreadable_ticket(e: &ConductorError) -> String {
    format!("not checked: couldn't read the ticket: {e}; it starts unchecked")
}

/// The note of a ticket whose check run couldn't start.
pub(super) fn check_not_started(e: &str) -> String {
    format!("not checked: the {CHECK_WORKFLOW} run couldn't start: {e}; it starts unchecked")
}

/// The note of a held ticket that couldn't be read again.
pub(super) fn unread_change(e: &ConductorError) -> String {
    format!("couldn't re-read the ticket for a change: {e}")
}

fn one_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// Re-read each held ticket and check it again once it changed: when a sync saw the ticket since
/// its last re-read (its [`crate::tickets::Ticket::synced_at`] moved), and otherwise every
/// [`CHECK_REFRESH_EVERY`] (comments aren't synced). A runner that starts re-reads each at once. A changed ticket goes back to `pending` with
/// its check `due`, and its dependents are released. A failed re-read leaves it held, with a note.
pub(super) fn refresh_held(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    let items = list_items(conn)?;
    let held: Vec<&QueueItem> = items
        .iter()
        .filter(|i| super::park_kind(i) == Some(ParkKind::NotReady))
        .collect();
    state
        .held_refreshed
        .retain(|id, _| held.iter().any(|i| i.id == *id));
    if held.is_empty() {
        return Ok(());
    }
    let now = host.now();
    let every = chrono::Duration::seconds(CHECK_REFRESH_EVERY.as_secs() as i64);
    let repos = RepoManager::new(conn, config);
    let mut repo_cache: HashMap<String, crate::repo::Repo> = HashMap::new();
    let mut reads = 0;
    for item in held {
        let synced = ticket_synced_at(conn, &item.ticket_id)?;
        let due = match state.held_refreshed.get(&item.id) {
            Some((read_at, synced_then)) => *synced_then != synced || now - *read_at >= every,
            None => true,
        };
        if !due {
            continue;
        }
        // The rest stay due and are read on the next ticks, so the re-reads don't hold up the
        // merges and starts behind them.
        if reads >= MAX_REREADS_PER_TICK {
            break;
        }
        reads += 1;
        if !beat(conn, host, pid, report)? {
            return Ok(());
        }
        state
            .held_refreshed
            .insert(item.id.clone(), (now, synced.clone()));
        let repo = match repo_cache.get(&item.repo_id) {
            Some(repo) => Ok(repo.clone()),
            None => repos.get_by_id(&item.repo_id).inspect(|repo| {
                repo_cache.insert(item.repo_id.clone(), repo.clone());
            }),
        };
        let current = repo.and_then(|repo| {
            fetch_base_before_read(host, state, &repo, &item.base_branch);
            host.ticket_fingerprint(conn, &repo, item)
        });
        let check = item.check.as_ref().expect("a held item has a check");
        let fingerprint = match current {
            Ok(f) => f,
            Err(e) => {
                let note = unread_change(&e);
                if check.note.as_deref() != Some(note.as_str()) {
                    set_check(
                        conn,
                        &item.id,
                        CheckState::Held,
                        check.run_id.as_deref(),
                        Some(&note),
                        check.fingerprint.as_deref(),
                    )?;
                }
                note_error(report, format!("{}: {note}", item.label()));
                continue;
            }
        };
        if check.fingerprint.as_deref() == Some(fingerprint.as_str()) {
            if check.note.is_some() {
                set_check(
                    conn,
                    &item.id,
                    CheckState::Held,
                    check.run_id.as_deref(),
                    None,
                    check.fingerprint.as_deref(),
                )?;
            }
            continue;
        }
        // Changed: check it again. The guard keeps a person's approve or retry meanwhile.
        if release_held(conn, &item.id, CheckState::Due)? {
            tracing::info!(
                "queue runner: {} changed since its check; checking it again",
                item.label()
            );
            report.moved.push(item.id.clone());
        }
    }
    parking::reconcile_parked(conn)?;
    Ok(())
}

/// When the ticket was last synced, as stored.
pub(super) fn ticket_synced_at(conn: &Connection, ticket_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT synced_at FROM tickets WHERE id = :t",
            named_params! { ":t": ticket_id },
            |r| r.get(0),
        )
        .optional()?)
}

/// Start the next check: the first item in queue order whose check is due, when no queue run or
/// merge is in flight (a merge waiting at a gate for a person doesn't count), no other check is, and usage admission lets it. A ticket with a current
/// verdict gets it without a run. One check per tick.
pub(super) fn start_check(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    pid: u32,
    state: &mut RunnerState,
    report: &mut TickReport,
) -> Result<()> {
    let items = list_items(conn)?;
    if check_in_flight(&items) {
        return Ok(());
    }
    for item in &items {
        if is_busy(conn, item)? {
            return Ok(());
        }
    }
    let Some(item) = items.iter().find(|i| is_due(i)) else {
        return Ok(());
    };
    if !beat(conn, host, pid, report)? {
        return Ok(());
    }
    match check_item(conn, config, host, state, item) {
        Ok(true) => report.moved.push(item.id.clone()),
        Ok(false) => {}
        Err(e) => note_error(report, format!("checking {}: {e}", item.label())),
    }
    Ok(())
}

/// An agent run of the queue is in flight for `item`: it is `running`, or `merging` and its merge
/// run isn't waiting at a gate for a person (that wait can take days, and lets other merges
/// pass too).
fn is_busy(conn: &Connection, item: &QueueItem) -> Result<bool> {
    match item.state {
        QueueState::Running => Ok(true),
        QueueState::Merging => match item.merge_run_id.as_deref() {
            Some(run_id) => Ok(!matches!(
                crate::workflow::classify_run(conn, run_id)?,
                crate::workflow::RunClass::Live { gated: true }
            )),
            None => Ok(true),
        },
        _ => Ok(false),
    }
}

/// [`start_check`] for `item`. True when its check moved on (launched, applied, skipped or
/// failed); false when usage holds it.
fn check_item(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    item: &QueueItem,
) -> Result<bool> {
    if item.worktree_id.is_some() || item.pr_number.is_some() {
        set_check(conn, &item.id, CheckState::Skipped, None, None, None)?;
        return Ok(true);
    }
    let source_type: Option<String> = conn
        .query_row(
            "SELECT source_type FROM tickets WHERE id = :t",
            named_params! { ":t": item.ticket_id },
            |r| r.get(0),
        )
        .optional()?;
    if source_type.as_deref() != Some("github") {
        fail(conn, item, ONLY_GITHUB)?;
        return Ok(true);
    }
    let repo = RepoManager::new(conn, config).get_by_id(&item.repo_id)?;
    let stored = get_verdict(conn, &item.ticket_id)?;
    // A held run lets no check start: it is an agent run like any other. A stored verdict
    // launches no agent, so it can still apply, but the ticket is then re-read at most every
    // CHECK_REFRESH_EVERY, not on every tick of the hold.
    let usage_held = run_held(conn, host.now())?;
    if usage_held {
        let now = host.now();
        let every = chrono::Duration::seconds(CHECK_REFRESH_EVERY.as_secs() as i64);
        let recent = state
            .check_read_during_hold
            .get(&item.id)
            .is_some_and(|read_at| now - *read_at < every);
        if stored.is_none() || recent {
            return Ok(false);
        }
        state.check_read_during_hold.insert(item.id.clone(), now);
    } else {
        state.check_read_during_hold.remove(&item.id);
    }
    fetch_base_before_read(host, state, &repo, &item.base_branch);
    let fingerprint = match host.ticket_fingerprint(conn, &repo, item) {
        Ok(f) => f,
        Err(e) => {
            fail(conn, item, &unreadable_ticket(&e))?;
            return Ok(true);
        }
    };
    if let Some(stored) = stored {
        if stored.fingerprint == fingerprint {
            apply_verdict(conn, item, &stored)?;
            return Ok(true);
        }
    }
    if usage_held {
        return Ok(false);
    }
    let admitted = match admit_or_hold(
        conn,
        config,
        host,
        state,
        HoldKind::Run,
        item,
        CHECK_WORKFLOW,
        &repo,
    ) {
        Ok(d) => d,
        Err(StartError::Held | StartError::NoSlot) => return Ok(false),
        Err(StartError::Failed { message, .. }) => {
            fail(
                conn,
                item,
                &format!("not checked: {message}; it starts unchecked"),
            )?;
            return Ok(true);
        }
    };
    // Marked before the launch, so a runner that dies mid-launch finds it again.
    set_check(
        conn,
        &item.id,
        CheckState::Checking,
        None,
        None,
        Some(&fingerprint),
    )?;
    sync_checkout_before_check(conn, config, host, state, &repo);
    let inputs = check_inputs(
        conn,
        config,
        host.lookup(),
        &|ticket_id| super::live_item_for_ticket(conn, ticket_id),
        &mut state.blockers_input_missing_logged,
        item,
        &repo,
    );
    match host.launch_check(conn, config, item, &repo, &admitted, &inputs) {
        Ok(run_id) => {
            set_check(
                conn,
                &item.id,
                CheckState::Checking,
                Some(&run_id),
                None,
                Some(&fingerprint),
            )?;
        }
        Err(e) => {
            let item = super::get_item(conn, &item.id)?;
            fail(conn, &item, &check_not_started(&e.to_string()))?;
        }
    }
    Ok(true)
}

/// Whether `key`'s once-per-[`CHECKOUT_SYNC_EVERY`] work is due at `now`. A due call records
/// `now`, so the next one within the interval isn't.
pub(super) fn throttle_due<K: Eq + Hash>(
    last: &mut HashMap<K, DateTime<Utc>>,
    key: K,
    now: DateTime<Utc>,
) -> bool {
    let every = chrono::Duration::seconds(CHECKOUT_SYNC_EVERY.as_secs() as i64);
    if last.get(&key).is_some_and(|at| now - *at < every) {
        return false;
    }
    last.insert(key, now);
    true
}

/// Fetch `repo`'s `base_branch` before a fingerprint is read from it ([`QueueHost::fetch_base`]),
/// at most once per [`CHECKOUT_SYNC_EVERY`] per repo and branch (#4011). A failed fetch is only
/// logged: the read then uses the last fetched `origin/<base_branch>`, so being offline neither
/// releases a held ticket nor starts a due one unchecked.
fn fetch_base_before_read(
    host: &dyn QueueHost,
    state: &mut RunnerState,
    repo: &crate::repo::Repo,
    base_branch: &str,
) {
    let key = (repo.id.clone(), base_branch.to_string());
    if !throttle_due(&mut state.base_fetched, key, host.now()) {
        return;
    }
    if let Some(w) = host.fetch_base(repo, base_branch) {
        tracing::warn!(
            "queue: {RULES_FILE} of {} may be out of date: {w}",
            repo.slug
        );
    }
}

/// Bring `repo`'s checkout up to date with `origin/<default branch>` before a check runs from
/// it ([`QueueHost::sync_checkout`]), at most once per [`CHECKOUT_SYNC_EVERY`] per repo, so the
/// check loads the base `origin` pins rather than a lagging checkout's (#3979). Logs each warning,
/// and a checkout whose pin still differs from `origin`'s. Returns whether it synced.
pub(super) fn sync_checkout_before_check(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    repo: &crate::repo::Repo,
) -> bool {
    if !throttle_due(&mut state.checkout_synced, repo.id.clone(), host.now()) {
        return false;
    }
    for w in host.sync_checkout(conn, config, repo) {
        tracing::warn!("queue: checkout of {}: {w}", repo.slug);
    }
    if let Some(msg) = pin_lag_warning(repo) {
        tracing::warn!("queue: {msg}");
    }
    true
}

/// A warning when `repo`'s checkout pins another pipeline base than `origin/<default branch>`
/// does, after the checkout couldn't be fast-forwarded. `None` when they match or either can't be
/// read: this is best effort.
pub(super) fn pin_lag_warning(repo: &crate::repo::Repo) -> Option<String> {
    let root = std::path::Path::new(&repo.local_path);
    let remote_ref = format!("origin/{}", repo.default_branch);
    let local = crate::pipeline::pin::read_pin(root).ok()?;
    let remote = crate::pipeline::pin::read_pin_at_ref(root, &remote_ref).ok()?;
    if local == remote {
        return None;
    }
    let show = |p: &Option<String>| p.clone().unwrap_or_else(|| "none".to_string());
    Some(format!(
        "the ready check of {} runs on the checkout's base {}, but {remote_ref} pins {}; the \
         checkout couldn't be fast-forwarded, so the check may lack inputs the newer base has",
        repo.slug,
        show(&local),
        show(&remote)
    ))
}

/// Log, once per runner and repo, that `repo`'s [`CHECK_WORKFLOW`] doesn't declare
/// [`BLOCKERS_INPUT`], naming the base it loaded (#3979). Returns whether it logged.
pub(super) fn note_blockers_input_missing(
    logged: &mut HashSet<String>,
    repo: &crate::repo::Repo,
) -> bool {
    if !logged.insert(repo.id.clone()) {
        return false;
    }
    let base = match crate::pipeline::pin::read_pin(std::path::Path::new(&repo.local_path)) {
        Ok(Some(v)) => v,
        Ok(None) => "unpinned".to_string(),
        Err(_) => "unknown".to_string(),
    };
    tracing::warn!(
        "the ready check of {} predates {BLOCKERS_INPUT} (base {base}); blockers the queue waits \
         for can hold tickets",
        repo.slug
    );
    true
}

/// The extra inputs of `item`'s check, each only when the repo's [`CHECK_WORKFLOW`] declares it:
/// [`BLOCKERS_INPUT`] and [`BASE_BRANCH_INPUT`]. Never fails: a definition that doesn't load, or
/// blockers that can't be read, are logged and leave the input out, so the check runs as it did
/// before #3921. A definition without [`BLOCKERS_INPUT`] is logged once per repo
/// ([`note_blockers_input_missing`]); `logged` has the repos already logged.
pub(super) fn check_inputs(
    conn: &Connection,
    config: &Config,
    lookup: &dyn super::readiness::MergeLookup,
    live: &super::readiness::LiveItems<'_>,
    logged: &mut HashSet<String>,
    item: &QueueItem,
    repo: &crate::repo::Repo,
) -> HashMap<String, String> {
    let mut inputs = HashMap::new();
    let label = item.label();
    let def =
        match crate::workflow::load_def_by_name(&repo.local_path, &repo.local_path, CHECK_WORKFLOW)
        {
            Ok(def) => def,
            // The launch reports a definition it can't load.
            Err(e) => {
                tracing::warn!(
                    "{label}: couldn't load {CHECK_WORKFLOW} to see which inputs it has: {e}"
                );
                return inputs;
            }
        };
    let declares = |name: &str| def.inputs.iter().any(|i| i.name == name);
    if declares(BASE_BRANCH_INPUT) {
        inputs.insert(BASE_BRANCH_INPUT.to_string(), item.base_branch.clone());
    }
    if declares(BLOCKERS_INPUT) {
        match blockers_input_with(conn, config, item, lookup, live) {
            Ok(text) => {
                inputs.insert(BLOCKERS_INPUT.to_string(), text);
            }
            Err(e) => tracing::warn!(
                "{label}: couldn't read the blockers for the {BLOCKERS_INPUT} input: {e}"
            ),
        }
    } else {
        note_blockers_input_missing(logged, repo);
    }
    inputs
}

/// The queue's view of `item`'s blockers, as markdown for the check's agent (#3921): each blocker
/// that isn't done, from [`super::readiness::evaluate`] (what `queue status` shows as
/// `waiting_on`), with its state, whether it is queued and whether the queue waits for it.
pub(super) fn blockers_input(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn super::readiness::MergeLookup,
) -> Result<String> {
    blockers_input_with(conn, config, item, lookup, &|ticket_id| {
        super::live_item_for_ticket(conn, ticket_id)
    })
}

/// [`blockers_input`], with the blockers' own queue items from `live`.
fn blockers_input_with(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn super::readiness::MergeLookup,
    live: &super::readiness::LiveItems<'_>,
) -> Result<String> {
    let readiness = super::readiness::evaluate_with(conn, config, item, lookup, live)?;
    if readiness.waiting_on.is_empty() {
        return Ok(
            "The queue knows of no unmerged blocker for this ticket, so a dependency \
                   written in the ticket's text is one the queue can't see."
                .to_string(),
        );
    }
    let mut out = String::from(
        "The milestone queue's view of this ticket's unmerged blockers. The queue doesn't start \
         the ticket until each of them is done.\n",
    );
    for w in &readiness.waiting_on {
        let ticket_state: Option<String> = conn
            .query_row(
                "SELECT state FROM tickets WHERE id = :t",
                named_params! { ":t": w.ticket_id },
                |r| r.get(0),
            )
            .optional()?;
        let closed = ticket_state.as_deref() == Some("closed");
        // A closed GitHub blocker that is still waited on wasn't closed as completed: that would
        // have made it done. Only a failed lookup leaves that unknown.
        let state = match (closed, w.is_not_merged()) {
            (true, true) => "closed, not as completed (for example not planned)",
            (true, false) => "closed",
            (false, _) => "open",
        };
        let own = live(&w.ticket_id)?;
        let queued = match &own {
            Some(own) => format!("queued ({})", own.state.as_str()),
            None => "not queued".to_string(),
        };
        let waits = own.as_ref().is_some_and(|o| !o.state.is_finished()) && !closed;
        let verdict = if waits {
            format!(
                "the queue waits for it to merge into {} before it starts this ticket",
                w.base_branch
            )
        } else {
            "the queue can't resolve it: it isn't queued, or was closed without being completed, \
             so this ticket would wait on it indefinitely"
                .to_string()
        };
        let origin = match w.origin.as_str() {
            super::readiness::ORIGIN_DECLARED => "a dependency declared in conductor",
            super::readiness::ORIGIN_GITHUB_RELATION => "a GitHub blocked-by relation",
            super::readiness::ORIGIN_GITHUB_BODY => {
                "a link in the ticket's body that the queue reads"
            }
            other => other,
        };
        out.push_str(&format!(
            "- {}#{} \"{}\": {state}; {queued}; {verdict}. From {origin}.",
            w.repo_slug, w.source_id, w.title
        ));
        if let Some(msg) = w.lookup_failed_message() {
            out.push_str(&format!(
                " GitHub couldn't be asked whether it merged ({msg}); the queue still waits for it."
            ));
        }
        out.push('\n');
    }
    Ok(out)
}

/// Tell a person about every held ticket at once, when no check is due or in flight. Deduped on
/// the held items and the fingerprint each was checked at: the same set isn't announced twice,
/// and a ticket held again after a change is.
pub(super) fn notify_held(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
) -> Result<()> {
    let items = list_items(conn)?;
    if checks_pending(&items) {
        return Ok(());
    }
    let held: Vec<QueueItem> = items
        .into_iter()
        .filter(|i| super::park_kind(i) == Some(ParkKind::NotReady))
        .collect();
    if held.is_empty() {
        return Ok(());
    }
    let key = held_key(&held);
    if state.not_ready_announced.as_deref() == Some(key.as_str()) {
        return Ok(());
    }
    host.notify_not_ready(conn, config, &held, &key);
    state.not_ready_announced = Some(key);
    Ok(())
}

/// The dedup key of the `held` items' announcement: each item with the fingerprint it was
/// checked at, in any order.
pub(super) fn held_key(held: &[QueueItem]) -> String {
    let mut keys: Vec<String> = held
        .iter()
        .map(|i| {
            format!(
                "{}:{}",
                i.id,
                i.check
                    .as_ref()
                    .and_then(|c| c.fingerprint.as_deref())
                    .unwrap_or("")
            )
        })
        .collect();
    keys.sort();
    keys.join(",")
}

/// Start `item_id` anyway after its check held it (`queue approve`): its check becomes
/// `overridden`, it goes back to `pending` and its dependents are released. False when it isn't
/// held (any more).
pub(super) fn override_hold(conn: &Connection, item_id: &str) -> Result<bool> {
    let released = release_held(conn, item_id, CheckState::Overridden)?;
    if released {
        parking::reconcile_parked(conn)?;
    }
    Ok(released)
}

/// Move a held item back to `pending` with its check `next` (`due` to check it again,
/// `overridden` to start it anyway). The guard keeps a person's approve or retry that came
/// meanwhile; false when the item isn't held (any more). The one place this reset is written.
fn release_held(conn: &Connection, item_id: &str, next: CheckState) -> Result<bool> {
    let forget_run = if next == CheckState::Due {
        "check_run_id = NULL, "
    } else {
        ""
    };
    let n = conn.execute(
        &format!(
            "UPDATE queue_items SET state = 'pending', {CLEAR_PARK_SQL}, \
             check_state = :next, {forget_run}check_note = NULL, updated_at = :now \
             WHERE id = :id AND state = 'parked' AND check_state = 'held'"
        ),
        named_params! {
            ":next": next.as_str(),
            ":now": Utc::now().to_rfc3339(),
            ":id": item_id,
        },
    )?;
    Ok(n > 0)
}

/// The held items' questions, for a notification: `(label, url, questions)` per item.
pub fn held_questions(items: &[QueueItem]) -> Vec<(String, String, String)> {
    items
        .iter()
        .map(|i| {
            let questions = i
                .check
                .as_ref()
                .and_then(|c| c.questions.clone())
                .or_else(|| i.parked_reason.clone())
                .unwrap_or_default();
            (i.label(), i.ticket_url.clone(), questions)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_due_once_per_interval_and_key() {
        let mut last = HashMap::new();
        let start = Utc::now();
        let every = chrono::Duration::seconds(CHECKOUT_SYNC_EVERY.as_secs() as i64);
        let second = chrono::Duration::seconds(1);

        assert!(throttle_due(&mut last, "a", start));
        assert!(!throttle_due(&mut last, "a", start + every - second));
        assert!(throttle_due(&mut last, "b", start + second));
        // A refused call doesn't push the next due time out.
        assert!(throttle_due(&mut last, "a", start + every));
    }

    fn repo_at(path: &std::path::Path) -> crate::repo::Repo {
        crate::repo::Repo {
            id: "r1".into(),
            slug: "alpha".into(),
            local_path: path.to_string_lossy().to_string(),
            remote_url: String::new(),
            default_branch: "main".into(),
            workspace_dir: String::new(),
            created_at: String::new(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        }
    }

    #[test]
    fn a_checkout_that_couldnt_be_fast_forwarded_is_named_with_both_pins() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = crate::test_helpers::lagging_checkout(dir.path());
        std::fs::write(checkout.join("notes.txt"), "edited\n").unwrap();
        let repo = repo_at(&checkout);
        crate::worktree::sync_checkout_to_origin(&repo.local_path, "main").unwrap();
        let warning = pin_lag_warning(&repo).expect("the pins differ");
        assert!(warning.contains("checkout's base 0.32.0"), "{warning}");
        assert!(warning.contains("origin/main pins 0.33.1"), "{warning}");

        // Once the checkout is clean, the sync fast-forwards it and the pins agree.
        crate::test_helpers::git_fixture(&checkout, &["checkout", "--", "notes.txt"]);
        crate::worktree::sync_checkout_to_origin(&repo.local_path, "main").unwrap();
        assert_eq!(pin_lag_warning(&repo), None);
    }

    #[test]
    fn a_checkout_that_isnt_a_git_repo_gets_no_pin_warning() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(pin_lag_warning(&repo_at(dir.path())), None);
    }

    const BOT: &str = "conductor-ai-reviewer[bot]";

    fn comment(author: &str, body: &str) -> TicketComment {
        TicketComment {
            author: author.into(),
            body: body.into(),
        }
    }

    /// The fingerprint of a ticket with no labels in a repo with no rules.
    fn hash_ticket(title: &str, body: &str, comments: &[TicketComment], own: &str) -> String {
        let parts = FingerprintParts {
            title,
            body,
            labels: &[],
            comments,
            rules: None,
        };
        fingerprint(&parts, own)
    }

    /// The fingerprint of one ticket with `labels`, in a repo with `rules`.
    fn hash_with(labels: &[&str], rules: Option<&str>) -> String {
        let labels: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        let parts = FingerprintParts {
            title: "Title",
            body: "Body",
            labels: &labels,
            comments: &[],
            rules,
        };
        fingerprint(&parts, BOT)
    }

    #[test]
    fn the_fingerprint_covers_the_labels_in_any_order() {
        let base = hash_with(&["ui", "design-ok"], None);
        assert_eq!(base, hash_with(&["design-ok", "ui"], None));
        assert_eq!(base, hash_with(&["ui", "design-ok", "ui"], None));
        assert_ne!(base, hash_with(&["ui"], None), "a label removed");
        assert_ne!(base, hash_with(&["ui", "design-ok", "bug"], None), "added");
        assert_ne!(hash_with(&["ab"], None), hash_with(&["a", "b"], None));
    }

    #[test]
    fn the_fingerprint_ignores_the_checks_own_labels() {
        let base = hash_with(&["ui"], None);
        for own in CHECK_LABELS {
            assert_eq!(base, hash_with(&["ui", own], None), "{own}");
        }
        let script = include_str!("../../../.conductor/scripts/comment-ticket-assessment.sh");
        let mut set: Vec<&str> = script
            .lines()
            .filter_map(|l| l.trim().strip_prefix("LABEL=\"")?.strip_suffix('"'))
            .collect();
        set.sort_unstable();
        let mut own = CHECK_LABELS;
        own.sort_unstable();
        assert_eq!(set, own, "the labels the script sets are the ones left out");
    }

    #[test]
    fn the_fingerprint_covers_the_rules_file() {
        let none = hash_with(&[], None);
        let empty = hash_with(&[], Some(""));
        let rules = hash_with(&[], Some("- A rule."));
        let edited = hash_with(&[], Some("- Another rule."));
        let all = HashSet::from([&none, &empty, &rules, &edited]);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn labels_cant_pass_as_a_comment() {
        let labelled = hash_with(&["a", "b"], None);
        assert_ne!(
            labelled,
            hash_ticket("Title", "Body", &[comment("a", "b")], BOT)
        );
    }

    #[test]
    fn the_rules_are_read_from_the_base_branch_on_origin() {
        use crate::test_helpers::{git_fixture, lagging_checkout, write_fixture};
        let dir = tempfile::tempdir().unwrap();
        let checkout = lagging_checkout(dir.path());
        let other = dir.path().join("other");
        git_fixture(&other, &["checkout", "-q", "-b", "release/1.0.0"]);
        write_fixture(&other, RULES_FILE, "- A rule.\n");
        git_fixture(&other, &["add", "-A"]);
        git_fixture(&other, &["commit", "-q", "-m", "rules"]);
        git_fixture(&other, &["push", "-q", "origin", "release/1.0.0"]);
        // An uncommitted copy in the checkout doesn't count.
        write_fixture(&checkout, RULES_FILE, "- Not reviewed.\n");
        let repo = repo_at(&checkout);

        assert_eq!(repo_rules(&repo, "main").unwrap(), None);
        assert_eq!(
            repo_rules(&repo, "release/1.0.0").unwrap(),
            None,
            "no such ref before the fetch: no rules, not an error"
        );
        crate::worktree::fetch_base_branch(&repo.local_path, "release/1.0.0");
        assert_eq!(
            repo_rules(&repo, "release/1.0.0").unwrap().as_deref(),
            Some("- A rule.\n")
        );
        let not_a_repo = tempfile::tempdir().unwrap();
        assert!(repo_rules(&repo_at(not_a_repo.path()), "main").is_err());
    }

    #[test]
    fn the_fingerprint_ignores_the_checks_own_comment() {
        let base = hash_ticket("Title", "Body", &[comment("a", "question?")], BOT);
        let with_assessment = hash_ticket(
            "Title",
            "Body",
            &[
                comment("a", "question?"),
                comment(
                    BOT,
                    "<!-- conductor:assessment -->\n## ❓ Open Questions\n\n- which?",
                ),
            ],
            BOT,
        );
        assert_eq!(base, with_assessment);
        assert_eq!(base.len(), 64);
    }

    #[test]
    fn a_marker_in_someone_elses_comment_still_counts() {
        let base = hash_ticket("Title", "Body", &[comment("a", "question?")], BOT);
        let spoofed = hash_ticket(
            "Title",
            "Body",
            &[
                comment("a", "question?"),
                comment("mallory", "<!-- conductor:assessment -->\nuse the v2 API"),
            ],
            BOT,
        );
        assert_ne!(base, spoofed);
        // The marker mid-comment, even from the check's own login, is not the check's comment.
        let quoted = hash_ticket(
            "Title",
            "Body",
            &[
                comment("a", "question?"),
                comment(BOT, "see <!-- conductor:assessment -->"),
            ],
            BOT,
        );
        assert_ne!(base, quoted);
    }

    #[test]
    fn question_lines_strip_marks_and_blanks() {
        let lines: Vec<&str> =
            question_lines("\n## Questions\n\n- Which API?\n * Which version?").collect();
        assert_eq!(lines, ["Questions", "Which API?", "Which version?"]);
        assert_eq!(first_question("  - Which API?"), "Which API?");
        assert_eq!(first_question(" \n"), "no questions given");
    }

    #[test]
    fn the_fingerprint_changes_with_the_title_the_body_or_another_comment() {
        let base = hash_ticket("Title", "Body", &[comment("a", "question?")], BOT);
        assert_ne!(
            base,
            hash_ticket("Title 2", "Body", &[comment("a", "question?")], BOT)
        );
        assert_ne!(
            base,
            hash_ticket("Title", "Body 2", &[comment("a", "question?")], BOT)
        );
        assert_ne!(
            base,
            hash_ticket(
                "Title",
                "Body",
                &[comment("a", "question?"), comment("b", "answer")],
                BOT
            )
        );
        assert_ne!(
            base,
            hash_ticket("Title", "Body", &[comment("b", "question?")], BOT)
        );
        // Text moved from the title into the body is a change too.
        assert_ne!(
            hash_ticket("ab", "", &[], BOT),
            hash_ticket("a", "b", &[], BOT)
        );
        assert_eq!(
            base,
            hash_ticket("Title", "Body", &[comment("a", "question?")], BOT)
        );
    }

    #[test]
    fn the_reason_is_the_first_question_shortened() {
        assert_eq!(
            not_ready_reason("\n## Questions\n- Which API?\n- Which version?"),
            "not ready: Questions"
        );
        assert_eq!(not_ready_reason("  * Which API?"), "not ready: Which API?");
        assert_eq!(not_ready_reason(""), "not ready: no questions given");
        let long = "x".repeat(500);
        let reason = not_ready_reason(&long);
        assert!(reason.ends_with('…'));
        assert_eq!(
            reason.chars().count(),
            "not ready: ".len() + REASON_MAX_CHARS + 1
        );
    }

    /// The runner passes [`BLOCKERS_INPUT`] only when the check declares it, and the prompt's
    /// point 5 is what turns it into "no hold" (#3921): a rename or a lost rule would quietly
    /// bring back the hold for a blocker the queue waits for.
    #[test]
    fn the_check_declares_the_blockers_input_and_the_prompt_uses_it() {
        let wf = include_str!("../../../.conductor/workflows/qualify-ticket-comment.wf");
        let def = crate::workflow::parse_workflow_str(wf, "<test>").unwrap();
        assert!(def.inputs.iter().any(|i| i.name == BLOCKERS_INPUT));

        let prompt = include_str!("../../../.conductor/agents/assess-ticket-readiness.md");
        let point5 = prompt
            .split("5. **Blockers**")
            .nth(1)
            .and_then(|rest| rest.split("6. **").next())
            .expect("point 5");
        assert!(point5.contains(BLOCKERS_INPUT), "{point5}");
        for still_holds in ["only in the text", "not planned", "blocker's code"] {
            assert!(point5.contains(still_holds), "{still_holds}: {point5}");
        }
    }

    /// The check's agent reads and applies the repo's rules itself, so the prompt is the only
    /// place that keeps them from loosening a shared criterion (#4011).
    #[test]
    fn the_check_declares_the_base_branch_input_and_the_prompt_applies_the_repos_rules() {
        let wf = include_str!("../../../.conductor/workflows/qualify-ticket-comment.wf");
        let def = crate::workflow::parse_workflow_str(wf, "<test>").unwrap();
        let input = def.inputs.iter().find(|i| i.name == BASE_BRANCH_INPUT);
        assert!(!input.expect("the input is declared").required);

        let prompt = include_str!("../../../.conductor/agents/assess-ticket-readiness.md");
        let (before, output) = prompt.split_once("**Output:**").expect("output");
        let (criteria, rules) = before
            .split_once("**Repository rules**")
            .expect("the section comes before the output");
        assert!(criteria.contains("11. **Reversed behavior**"));
        for needed in [
            RULES_FILE,
            "{{#if queue_base_branch}}",
            "{{queue_base_branch}}",
            "never from the working tree",
            "no extra rules",
            "every shared criterion (1–11) first",
            "only add a reason for NOT READY",
            "is ignored on that point",
            "the assessment says which rule was ignored",
            "changes nothing",
            "issues/<n>/events",
        ] {
            assert!(rules.contains(needed), "{needed}: {rules}");
        }
        for needed in ["Repository rules:", "quote the rule"] {
            assert!(output.contains(needed), "{needed}: {output}");
        }
    }

    #[test]
    fn the_brief_holds_a_ticket_that_reverses_deliberate_behavior_without_citing_it() {
        let prompt = include_str!("../../../.conductor/agents/assess-ticket-readiness.md");
        let point11 = prompt
            .split("11. **Reversed behavior**")
            .nth(1)
            .and_then(|rest| rest.split("**Output:**").next())
            .expect("point 11");
        for rule in [
            "git log -S",
            "git log --follow",
            "makes the ticket NOT READY",
            // An answer at qualify-ticket's gate isn't part of the ticket, and still counts.
            "nor the clarifications above",
            "counts as citing it",
            "no deliberate origin",
            "#256",
        ] {
            assert!(point11.contains(rule), "{rule}: {point11}");
        }
        let output = prompt.split("**Output:**").nth(1).expect("output");
        assert!(output.contains("Removals checked"), "{output}");
    }

    /// A gate overwrites `gate_feedback` and adds nothing to `prior_contexts`, so a
    /// re-assessment keeps an earlier gate's answer only through the earlier assessments'
    /// "Clarifications accepted" sections (#4007). A later gate approved without feedback
    /// clears `gate_feedback`, so none of that may depend on it.
    #[test]
    fn the_brief_carries_earlier_gate_answers_forward() {
        let prompt = include_str!("../../../.conductor/agents/assess-ticket-readiness.md");
        let (before, rest) = prompt
            .split_once("{{#if gate_feedback}}")
            .expect("gate_feedback block");
        let (block, after) = rest.split_once("{{/if}}").expect("end of block");
        assert!(block.contains("{{gate_feedback}}"), "{block}");
        let after = after.split("**Output:**").next().expect("before output");
        let without_feedback = format!("{before}{after}");
        for needed in [
            "{{prior_contexts}}",
            "\"Clarifications accepted\" section of every earlier",
            "fetch the ticket again",
        ] {
            assert!(
                without_feedback.contains(needed),
                "{needed}: {without_feedback}"
            );
        }
        let output = prompt.split("**Output:**").nth(1).expect("output");
        assert!(output.contains("Clarifications accepted"), "{output}");

        fn gate_prompt(wf: &str) -> &str {
            wf.split("gate human_review")
                .nth(1)
                .and_then(|rest| rest.split("prompt").nth(1))
                .and_then(|rest| rest.split('"').nth(1))
                .expect("human_review gate prompt")
        }
        let wf = gate_prompt(include_str!(
            "../../../.conductor/workflows/qualify-ticket.wf"
        ));
        let wft = gate_prompt(include_str!("../../templates/qualify-ticket.wft"));
        assert!(wf.contains("add it to the issue"), "{wf}");
        assert_eq!(wf, wft);
    }

    #[test]
    fn check_states_round_trip() {
        for state in CheckState::ALL {
            assert_eq!(state.as_str().parse::<CheckState>(), Ok(state));
        }
        assert!("nope".parse::<CheckState>().is_err());
        assert_eq!("not_ready".parse::<Verdict>(), Ok(Verdict::NotReady));
    }
}
