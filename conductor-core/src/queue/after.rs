//! What a person already decided about a failed queue item (#3877), recorded so the item stops
//! needing a person.
//!
//! - **Retry after another item** (`queue retry <ticket> --after <other>`,
//!   [`retry_item_after`](super::retry_item_after)). The
//!   item becomes `pending` and waits for the other one. Once that one is done (`merged`, or
//!   `closed` as already fixed) the runner applies the retry that was asked for: start over,
//!   resume from a step, or run the merge again. A run retry first merges the
//!   new `origin/<base>` into the item's worktree ([`merge_remote_base`]). A merge retry needs no
//!   such step: `verify-and-merge` brings the base in itself and has the new head reviewed. If
//!   the other item fails, needs a sign-off, is found already fixed or leaves the queue, the
//!   waiting item is failed again, with a reason that names it.
//! - **Being fixed** (`queue fixing <ticket> --note <text>`,
//!   [`mark_fixing`](super::mark_fixing)). A failed item is
//!   marked for a few hours. It shows as `waiting` with the note, the runner doesn't start it (it
//!   never starts a parked item) and its dependents stay held. A retry, `--clear` or the time
//!   limit ends the mark; when the time runs out the runner announces the item again.
//!
//! Neither needs a person while it waits, and neither adds a state: the items are `pending` and
//! `parked`.
//!
//! A merge hold (`queue hold --after`, #3933) is the same kind of wait for an unfinished item's
//! merge; it lives in [`super::hold`] and shares [`waiting_after`] and the cycle check here.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use runkon_ops::MarkBeingFixed;
use rusqlite::Connection;
use serde::Serialize;

use super::parking::{self, park_kind_at, ParkKind};
use super::retry::{unavailable, RetryAction};
use super::store::find_states;
use super::{clear_park, list_live_items, resolve_item, QueueItem, QueueState, QueueStatusAfter};
use crate::error::{ConductorError, Result};
use crate::usage::parse_time;
use crate::worktree::Worktree;

/// How long a being-fixed mark lasts when `--for` isn't given.
pub const FIXING_DEFAULT_HOURS: u32 = 4;
/// The longest a mark may last, so a forgotten fix doesn't hide an item for days.
pub const FIXING_MAX_HOURS: u32 = 24;
/// The longest note a mark may have.
pub const FIXING_NOTE_MAX_CHARS: usize = 200;

/// A retry that waits for another queue item to merge (`queue retry --after`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetryAfter {
    /// The queue item waited for.
    pub item_id: String,
    /// Its ticket, which still names it once the item is removed from the queue.
    pub ticket_id: String,
    /// The retry the runner applies once that item is done.
    pub action: RetryAction,
}

/// A failed item marked as being fixed (`queue fixing`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BeingFixed {
    /// What the person said is being done.
    pub note: String,
    /// When the item was marked.
    pub since: String,
    /// When the mark runs out and the item needs a person again.
    pub until: String,
}

impl BeingFixed {
    /// Whether the mark still counts at `now`. One whose time doesn't parse never counts.
    pub fn counts_at(&self, now: DateTime<Utc>) -> bool {
        parse_time(&self.until).is_some_and(|until| until > now)
    }

    /// `until` as `HH:MM` in local time, for a person.
    pub fn until_local(&self) -> String {
        parse_time(&self.until)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_else(|| self.until.clone())
    }
}

impl QueueStatusAfter {
    /// `<repo>#<n>` of the item waited for.
    pub fn label(&self) -> String {
        format!("{}#{}", self.repo, self.ticket)
    }

    /// What happens once it is done, in words for a person.
    pub fn then(&self) -> String {
        if self.hold {
            return "merge".to_string();
        }
        match (self.action, &self.from_step) {
            (RetryAction::StartOver, _) => "start over".to_string(),
            (RetryAction::Resume, Some(step)) => format!("resume from step {step}"),
            (RetryAction::Resume, None) => "resume".to_string(),
            (RetryAction::MergeAgain, _) => "merge again".to_string(),
            (RetryAction::CloseAsFixed, _) => "close as fixed".to_string(),
            (RetryAction::CheckAgain, _) => "check again".to_string(),
            (RetryAction::FixFromNote, _) => "fix from the note".to_string(),
            (RetryAction::UseFinishedRun, _) => "take on its finished run".to_string(),
        }
    }
}

/// `(repo slug, source id)` of a ticket, `None` when its row is gone.
fn ticket_names(conn: &Connection, ticket_id: &str) -> Result<Option<(String, String)>> {
    Ok(ticket_names_of(conn, &[ticket_id])?.remove(ticket_id))
}

/// [`ticket_names`] of each of `ticket_ids`, by ticket ID, in one query; a ticket whose row is
/// gone isn't in the map.
fn ticket_names_of(
    conn: &Connection,
    ticket_ids: &[&str],
) -> Result<HashMap<String, (String, String)>> {
    let ids = crate::db::unique_ids(ticket_ids.iter().copied());
    let rows: Vec<(String, String, String)> = crate::db::query_by_ids(
        conn,
        "SELECT t.id, r.slug, t.source_id FROM tickets t JOIN repos r ON r.id = t.repo_id \
         WHERE t.id IN (SELECT value FROM json_each(:ids))",
        &ids,
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(rows
        .into_iter()
        .map(|(id, slug, source)| (id, (slug, source)))
        .collect())
}

/// `<repo>#<n>` of a ticket, or its id when its row is gone.
pub(super) fn ticket_label(conn: &Connection, ticket_id: &str) -> Result<String> {
    Ok(ticket_names(conn, ticket_id)?
        .map(|(slug, n)| format!("{slug}#{n}"))
        .unwrap_or_else(|| ticket_id.to_string()))
}

/// What `item`'s `retry --after` waits for, or else what its merge is held after (`queue hold
/// --after`, #3933, with `hold` true and the merge as its action); `None` when it waits for
/// neither. A hold counts only on an item that may be held ([`super::hold::may_hold`]): a park
/// keeps the stored hold, but a parked or failed item shows what it needs instead, and the hold
/// shows again after its retry. A failed lookup is logged and gives `None`: `queue status` must not fail on it.
pub fn waiting_after(conn: &Connection, item: &QueueItem) -> Option<QueueStatusAfter> {
    waitings_after(conn, &[item], &HashMap::new()).remove(&item.id)
}

/// What an item waits for by [`waiting_after`]'s rule: the item, its ticket, the action and
/// whether it is a hold.
type AfterTarget<'a> = (&'a String, &'a String, RetryAction, bool);

/// The ticket names and the stored states [`waitings_after`] reads: by ticket ID and by item ID.
type AfterFacts = (
    HashMap<String, (String, String)>,
    HashMap<String, QueueState>,
);

/// What `item` waits for by [`waiting_after`]'s rule; `None` when it waits for nothing.
fn after_target(item: &QueueItem) -> Option<AfterTarget<'_>> {
    match (&item.after, &item.hold) {
        (Some(after), _) => Some((&after.item_id, &after.ticket_id, after.action, false)),
        (None, Some(hold)) if super::hold::may_hold(item.state).is_ok() => Some((
            &hold.item_id,
            &hold.ticket_id,
            RetryAction::MergeAgain,
            true,
        )),
        (None, _) => None,
    }
}

/// [`waiting_after`] of each of `items`, by item ID, in a fixed number of queries however many
/// there are (#4666): one for the tickets waited for, and one read of the queue for the states of
/// the items waited for that `known` (item ID → stored state, as [`find_states`] reads it) doesn't
/// have. An item that waits for nothing isn't in the map; a failed lookup is logged for each item
/// it leaves out.
pub(super) fn waitings_after(
    conn: &Connection,
    items: &[&QueueItem],
    known: &HashMap<String, QueueState>,
) -> HashMap<String, QueueStatusAfter> {
    let waiting: Vec<(&QueueItem, AfterTarget<'_>)> = items
        .iter()
        .filter_map(|item| Some((*item, after_target(item)?)))
        .collect();
    if waiting.is_empty() {
        return HashMap::new();
    }
    let looked_up = (|| -> Result<AfterFacts> {
        let ticket_ids: Vec<&str> = waiting.iter().map(|(_, t)| t.1.as_str()).collect();
        let tickets = ticket_names_of(conn, &ticket_ids)?;
        let unknown: Vec<&str> = crate::db::unique_ids(
            waiting
                .iter()
                .map(|(_, t)| t.0.as_str())
                .filter(|id| !known.contains_key(*id)),
        );
        let mut states = find_states(conn, &unknown)?;
        states.extend(known.iter().map(|(id, state)| (id.clone(), *state)));
        Ok((tickets, states))
    })();
    let (tickets, states) = match looked_up {
        Ok(found) => found,
        Err(e) => {
            for (item, _) in &waiting {
                tracing::warn!("retry-after lookup failed for {}: {e}", item.label());
            }
            return HashMap::new();
        }
    };
    waiting
        .into_iter()
        .map(|(item, (item_id, ticket_id, action, hold))| {
            let (repo, ticket) = tickets
                .get(ticket_id)
                .cloned()
                .unwrap_or_else(|| (String::new(), ticket_id.clone()));
            let state = states
                .get(item_id)
                .copied()
                .filter(|s| *s != QueueState::Cancelled);
            let after = QueueStatusAfter {
                item_id: item_id.clone(),
                repo,
                ticket,
                state,
                action,
                from_step: (action == RetryAction::Resume)
                    .then(|| item.resume_from_step.clone())
                    .flatten(),
                hold,
            };
            (item.id.clone(), after)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// retry --after
// ---------------------------------------------------------------------------------------

/// The queue item `spec` names, which a retry of the failed `item` with `action` may wait for.
/// Refused when that item isn't queued ([`check_target`]), and for an `action` that can't wait
/// ([`check_action`]). Whether a being-fixed mark counts is read at `now`.
pub(super) fn wait_target(
    conn: &Connection,
    item: &QueueItem,
    action: RetryAction,
    spec: &str,
    now: DateTime<Utc>,
) -> Result<QueueItem> {
    check_action(item, action)?;
    let target = resolve_item(conn, spec).map_err(|e| match e {
        ConductorError::InvalidInput(e) => unavailable(format!(
            "{e}; --after takes a queued ticket: queue it first, or retry {} without --after",
            item.label()
        )),
        e => e,
    })?;
    check_target(conn, item, &target, now)?;
    Ok(target)
}

/// Refuse a retry of `item` with `action` that would wait for another item, when that retry is
/// something a person does now.
pub(super) fn check_action(item: &QueueItem, action: RetryAction) -> Result<()> {
    let label = item.label();
    let why = match action {
        RetryAction::CloseAsFixed => {
            format!("--after doesn't go with closing {label} as fixed: that finishes it now")
        }
        RetryAction::FixFromNote => format!(
            "--after doesn't go with fixing {label} from the gate's note: retry it with \
             --fix-from-note once the other item merges"
        ),
        RetryAction::CheckAgain => format!(
            "--after doesn't go with {label}, which its check found not ready: check it \
             again with `conductor queue recheck {label}`, edit or comment on the ticket, or run \
             `conductor queue approve {label}` to start it anyway"
        ),
        RetryAction::UseFinishedRun => format!(
            "--after doesn't go with taking {label} on from its finished run: retry it without \
             --after, or with --start-over to wait"
        ),
        RetryAction::StartOver | RetryAction::Resume | RetryAction::MergeAgain => return Ok(()),
    };
    Err(unavailable(why))
}

/// Refuse to let a retry of `item` wait for `target`: when that is `item` itself or cancelled,
/// can't merge before it (a cycle through other waits or `blocks` edges), or needs a person now.
/// An item that is being fixed is accepted, and so is one that is done: the retry is then made at
/// the runner's next poll, after it merged the new base into the item's worktree. A being-fixed
/// mark counts at `now`.
pub(super) fn check_target(
    conn: &Connection,
    item: &QueueItem,
    target: &QueueItem,
    now: DateTime<Utc>,
) -> Result<()> {
    let (label, target_label) = (item.label(), target.label());
    if target.state == QueueState::Cancelled {
        return Err(unavailable(format!(
            "{target_label} was cancelled and isn't queued; queue it first, or retry {label} \
             without --after"
        )));
    }
    if target.id == item.id {
        return Err(unavailable(format!("{label} can't wait for itself")));
    }
    if let Some(path) = cycle(conn, item, target)? {
        return Err(unavailable(format!(
            "{label} can't wait for {target_label}: {target_label} can't merge before {label} \
             ({})",
            path.join(" -> ")
        )));
    }
    let needs = match park_kind_at(target, now) {
        Some(ParkKind::Failed) => format!(
            "{target_label} failed; retry it, or mark it with `conductor queue fixing \
             {target_label} --note <text>`, first"
        ),
        Some(ParkKind::SignOff) => format!(
            "{target_label} needs a sign-off; run `conductor queue approve {target_label}` first"
        ),
        Some(ParkKind::AlreadyFixed) => format!(
            "{target_label}'s run found it already fixed; close it with `conductor queue retry \
             {target_label} --close-as-fixed`, or start it over, first"
        ),
        Some(ParkKind::NotReady) => format!(
            "{target_label} isn't ready; answer its questions on the ticket, or run `conductor \
             queue approve {target_label}` to start it anyway, first"
        ),
        Some(ParkKind::StartHeld) => format!(
            "{target_label} wasn't started ({}); {}, first",
            target
                .parked_reason
                .as_deref()
                .unwrap_or("held before it starts"),
            super::retry::start_hold_next(&target_label, target)
        ),
        _ => return Ok(()),
    };
    Err(unavailable(needs))
}

/// Make the failed `item` wait for `target` to merge, and then retry with `action` (from `step`
/// for a resume). It becomes `pending` and keeps its runs, so a failed wait still offers the same
/// retries.
pub(super) fn wait_for(
    item: &mut QueueItem,
    target: &QueueItem,
    action: RetryAction,
    step: Option<String>,
) {
    item.state = QueueState::Pending;
    clear_park(item);
    item.after = Some(RetryAfter {
        item_id: target.id.clone(),
        ticket_id: target.ticket_id.clone(),
        action,
    });
    if action == RetryAction::Resume {
        item.resume_from_step = step;
    }
}

/// The tickets through which `item` comes before `target`, when `target` can't merge before
/// `item`: a chain of `blocks` edges, other `retry --after` waits and merge holds (`queue hold
/// --after`, #3933) from `item`'s ticket to `target`'s. `None` when there is none, so `item` may
/// wait for `target`. The search is [`super::hold::wait_path`].
pub(super) fn cycle(
    conn: &Connection,
    item: &QueueItem,
    target: &QueueItem,
) -> Result<Option<Vec<String>>> {
    // ticket -> the tickets that can't merge before it.
    let mut edges: HashMap<String, Vec<String>> = parking::blocks_edges(conn)?;
    for waiter in list_live_items(conn)? {
        let waited_for = [
            waiter.after.as_ref().map(|a| &a.ticket_id),
            waiter.hold.as_ref().map(|h| &h.ticket_id),
        ];
        for ticket_id in waited_for.into_iter().flatten() {
            edges
                .entry(ticket_id.clone())
                .or_default()
                .push(waiter.ticket_id.clone());
        }
    }
    super::hold::wait_path(&edges, &item.ticket_id, &target.ticket_id)
        .map(|path| {
            path.iter()
                .map(|t| ticket_label(conn, t))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()
}

/// The reason an item parks with when the base can't be merged into its worktree, after the item
/// it waited for merged.
pub(super) fn base_not_merged(base: &str, target_label: &str, e: &ConductorError) -> String {
    format!(
        "couldn't merge {base} into its worktree after {target_label} merged: {e}; resolve it in \
         the worktree and retry"
    )
}

/// The reason a failed item is announced with once its being-fixed `mark` ran out.
pub(super) fn mark_ran_out(mark: &BeingFixed, reason: Option<&str>, now: DateTime<Utc>) -> String {
    let hours = parse_time(&mark.since)
        .map(|since| ((now - since).num_minutes() + 30) / 60)
        .unwrap_or(0);
    format!(
        "marked as being fixed (\"{}\") {hours}h ago, and the mark ran out: {}",
        mark.note,
        reason.unwrap_or("no reason given")
    )
}

/// Merge the freshly fetched `origin/<base>` into the item's worktree, before a run retry that
/// waited for another item (#3877), so the run sees that item's change. Does nothing when the
/// branch already has it. Refuses a worktree with uncommitted changes; a conflict is aborted and
/// reported with the conflicted paths. When the item has a PR, the merge is pushed to it.
pub fn merge_remote_base(item: &QueueItem, worktree: &Worktree) -> Result<()> {
    let dir = Path::new(&worktree.path);
    fetch_base(dir, &item.base_branch)?;
    if merge_base(dir, &item.base_branch)? == MergeOutcome::UpToDate {
        return Ok(());
    }
    if item.pr_number.is_some() {
        push_head(dir)?;
    }
    Ok(())
}

/// What [`merge_base`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeOutcome {
    /// The branch already has `origin/<base>`: nothing was merged.
    UpToDate,
    /// `origin/<base>` was merged into the branch (a merge commit or a fast-forward).
    Merged,
}

/// `git fetch origin <base>` in `dir`.
pub(crate) fn fetch_base(dir: &Path, base: &str) -> Result<()> {
    crate::git::check_output(crate::git::git_in(dir).args(["fetch", "origin", base]))?;
    Ok(())
}

/// What [`merge_base_checked`] did: [`MergeOutcome`]'s two cases, or a conflict with its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeTry {
    /// The branch already has `origin/<base>`: nothing was merged.
    UpToDate,
    /// `origin/<base>` was merged into the branch (a merge commit or a fast-forward).
    Merged,
    /// Merging `origin/<base>` conflicts in these files. The merge was aborted, so the branch
    /// is as it was.
    Conflicts(Vec<String>),
}

/// The reason a conflicting merge of `origin/<base>` is reported with:
/// `merging origin/<base> conflicts in a, b`.
pub(crate) fn conflict_reason(base: &str, files: &[String]) -> String {
    format!("merging origin/{base} conflicts in {}", files.join(", "))
}

/// Merge the already fetched `origin/<base>` into the branch checked out in `dir`. Does nothing
/// when the branch already has it. Refuses a worktree with uncommitted changes; a conflict is
/// aborted and reported with the conflicted paths, leaving the branch as it was.
pub(crate) fn merge_base(dir: &Path, base: &str) -> Result<MergeOutcome> {
    match merge_base_checked(dir, base)? {
        MergeTry::UpToDate => Ok(MergeOutcome::UpToDate),
        MergeTry::Merged => Ok(MergeOutcome::Merged),
        MergeTry::Conflicts(files) => {
            Err(ConductorError::InvalidInput(conflict_reason(base, &files)))
        }
    }
}

/// [`merge_base`], with a conflict returned as [`MergeTry::Conflicts`] and its files rather than
/// as an error (#4143), so the queue's base check can tell it from a failed build. The merge is
/// aborted, leaving the branch as it was. A merge that fails with no conflicted file is still an
/// error.
pub(crate) fn merge_base_checked(dir: &Path, base: &str) -> Result<MergeTry> {
    use crate::git::{check_output, git_in};

    let remote = format!("origin/{base}");
    let has_base = git_in(dir)
        .args(["merge-base", "--is-ancestor", remote.as_str(), "HEAD"])
        .status()
        .map_err(|e| ConductorError::InvalidInput(format!("running git: {e}")))?
        .success();
    if has_base {
        return Ok(MergeTry::UpToDate);
    }
    if !crate::git::is_clean(dir)? {
        return Err(ConductorError::InvalidInput(format!(
            "{} has uncommitted changes",
            dir.display()
        )));
    }
    if let Err(e) = check_output(git_in(dir).args(["merge", "--no-edit", remote.as_str()])) {
        let conflicted = check_output(git_in(dir).args(["diff", "--name-only", "--diff-filter=U"]))
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let _ = git_in(dir).args(["merge", "--abort"]).output();
        return if conflicted.is_empty() {
            Err(e)
        } else {
            Ok(MergeTry::Conflicts(conflicted))
        };
    }
    Ok(MergeTry::Merged)
}

/// `git push origin HEAD` in `dir`.
pub(crate) fn push_head(dir: &Path) -> Result<()> {
    crate::git::check_output(crate::git::git_in(dir).args(["push", "origin", "HEAD"]))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// queue fixing
// ---------------------------------------------------------------------------------------

/// The failed item `spec` names, and its being-fixed mark with `note` for `hours` (default
/// [`FIXING_DEFAULT_HOURS`], 1 to [`FIXING_MAX_HOURS`]) from `now`, cut to `cap` when one is
/// given (an agent's `fixes` longest, #4629). Refused for anything but a failed item: a
/// sign-off, an already-fixed item, one that waits and one that didn't fail each have their own
/// next step.
pub(super) fn mark_for(
    conn: &Connection,
    spec: &str,
    note: &str,
    hours: Option<u32>,
    cap: Option<std::time::Duration>,
    now: DateTime<Utc>,
) -> Result<(QueueItem, MarkBeingFixed)> {
    let note = check_note(note)?;
    let hours = hours.unwrap_or(FIXING_DEFAULT_HOURS);
    if !(1..=FIXING_MAX_HOURS).contains(&hours) {
        return Err(ConductorError::InvalidInput(format!(
            "a mark lasts 1 to {FIXING_MAX_HOURS} hours, not {hours}"
        )));
    }
    let item = resolve_item(conn, spec)?;
    check_markable(conn, &item, now)?;
    let mut length = chrono::Duration::hours(i64::from(hours));
    if let Some(cap) = cap.and_then(|c| chrono::Duration::from_std(c).ok()) {
        length = length.min(cap);
    }
    let mark = MarkBeingFixed {
        note: note.to_string(),
        until: now + length,
    };
    Ok((item, mark))
}

/// Conductor's limits on a being-fixed mark that runkon's route asks for (`POST
/// /api/queue/{item}/fixing`), as [`mark_for`] has them for the CLI: the note, a time at most
/// [`FIXING_MAX_HOURS`] hours from `now`, and a failed `item`.
pub(super) fn check_mark(
    conn: &Connection,
    item: &QueueItem,
    note: &str,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    check_note(note)?;
    if until > now + chrono::Duration::hours(i64::from(FIXING_MAX_HOURS)) {
        return Err(ConductorError::InvalidInput(format!(
            "a mark lasts at most {FIXING_MAX_HOURS} hours"
        )));
    }
    check_markable(conn, item, now)
}

/// `note`, trimmed, when it is a mark's: not empty, and at most [`FIXING_NOTE_MAX_CHARS`] long.
fn check_note(note: &str) -> Result<&str> {
    let note = note.trim();
    if note.is_empty() {
        return Err(ConductorError::InvalidInput(
            "the note is empty; say what is being done".to_string(),
        ));
    }
    if note.chars().count() > FIXING_NOTE_MAX_CHARS {
        return Err(ConductorError::InvalidInput(format!(
            "the note is longer than {FIXING_NOTE_MAX_CHARS} characters"
        )));
    }
    Ok(note)
}

/// Refuse to mark `item` as being fixed unless it failed: a sign-off, an already-fixed item, one
/// that waits and one that didn't fail each have their own next step.
fn check_markable(conn: &Connection, item: &QueueItem, now: DateTime<Utc>) -> Result<()> {
    let label = item.label();
    let refused = match park_kind_at(item, now) {
        // It failed, even if the runner retries its merge itself (#4265).
        Some(ParkKind::Failed | ParkKind::BeingFixed | ParkKind::TransientRetry) => None,
        Some(ParkKind::SignOff) => Some(format!(
            "{label} waits for a sign-off, not a fix; run `conductor queue approve {label}`"
        )),
        Some(ParkKind::AlreadyFixed) => Some(format!(
            "{label}'s run found it already fixed; close it with `conductor queue retry {label} \
             --close-as-fixed`, or start it over"
        )),
        Some(ParkKind::Waiting) => Some(format!(
            "{label} only waits on another item; mark that one instead"
        )),
        Some(ParkKind::Held) => Some(format!(
            "{label} is held for a person to merge its PR; nothing failed, so there is nothing \
             to fix"
        )),
        Some(ParkKind::NotReady) => Some(format!(
            "{label} wasn't started: its check found it not ready. Answer on the ticket, or run \
             `conductor queue approve {label}` to start it anyway"
        )),
        Some(ParkKind::Settling) => Some(format!(
            "{label} wasn't started: its ticket changed while it was being checked, and it is \
             checked again once its edits settle. Nothing failed, so there is nothing to fix"
        )),
        Some(ParkKind::StartHeld) => Some(format!(
            "{label} wasn't started ({}); nothing failed, so there is nothing to fix: {}",
            item.parked_reason
                .as_deref()
                .unwrap_or("held before it starts"),
            super::retry::start_hold_next(&label, item)
        )),
        None => Some(match waiting_after(conn, item).filter(|a| !a.hold) {
            Some(after) => format!("{label} already waits for {} to merge", after.label()),
            None => format!(
                "{label} is {}, not failed; only a failed item can be marked as being fixed",
                item.state
            ),
        }),
    };
    match refused {
        Some(message) => Err(ConductorError::InvalidInput(message)),
        None => Ok(()),
    }
}
