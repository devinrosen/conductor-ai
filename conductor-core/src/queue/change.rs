//! Changing the queue (#4148): what `conductor queue`, the MCP queue tools and the API server's own
//! routes call. Each function finds the items it is given, makes the change with runkon's
//! [`QueueOps`](runkon_ops::QueueOps), and says what runkon refused in conductor's words.
//!
//! runkon's routes of the API server make the same changes with the same operations
//! ([`super::ops::SettledQueue`]). What conductor adds to a write is in [`super::ops::Changes`].
//!
//! A sign-off ([`approve_item`](super::approve_item)) and a recheck ([`super::recheck`]) have no
//! operation of runkon's and write to the store themselves.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use runkon_ops::{IdKind, OpError, RefusalCode, SetAfter};
use runkon_queue::{ItemId, QueueStore as _};
use rusqlite::Connection;
use serde::Serialize;

use super::actor::{record_on_item, Actor, Caller, QueueActionKind};
use super::after::{mark_for, wait_target};
use super::commands::{in_flight, in_flight_error};
use super::ops::{command, command_at, CommandOps, ResolvedAdd};
use super::retry::{
    after_retried, check_failed, choose_action, close_issue, refusal, start_over_hint, unavailable,
    unparked_labels, IssueCloser, RetryAction, RetryOutcome, RetryRefusalReason, RetryRequest,
};
use super::run_ops::tree_is_held;
use super::runkon::item::{phases, MERGE_PHASE};
use super::runkon::mapping::{is_merge_after, runkon_option};
use super::runner::{clear_noted_hold, note_stopped, read_notes, runner_status_with};
use super::store::{not_found, Row, Stores};
use super::watch::authorize::{agent_fix_marks, authorize, check_turn_limit_retry, AgentAction};
use super::{
    find_item, find_repo, get_item, list_items, pick_item, resolve_item, AddPlacement, AddReport,
    CheckState, PauseRequest, Placement, QueueItem, QueuePause, QueuePlace, Skipped,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;
use crate::tickets::Ticket;

/// How often a clear is tried again when an item changed while it was decided.
const CLEAR_TRIES: usize = 20;

// ---------------------------------------------------------------------------------------
// runkon's refusals in conductor's words
// ---------------------------------------------------------------------------------------

/// The items that `error` is about.
fn items_of(error: &OpError) -> Vec<&str> {
    let ids = error.refusal().map(|r| r.ids.as_slice());
    ids.unwrap_or_default()
        .iter()
        .filter(|id| id.kind == IdKind::Item)
        .map(|id| id.id.as_str())
        .collect()
}

/// `error`, with a missing item in the words every command uses for it. A refusal of conductor's
/// own rules has its words already.
fn in_words(error: OpError) -> ConductorError {
    let missing = matches!(
        error.refusal().map(|r| r.code),
        Some(RefusalCode::ItemNotFound | RefusalCode::AnchorNotFound | RefusalCode::InvalidItemId)
    );
    match items_of(&error).first().filter(|_| missing) {
        Some(id) => not_found(id),
        None => error.into(),
    }
}

/// Whether `error` says that the item isn't any more what it was when it was read.
fn has_changed(error: &OpError) -> bool {
    matches!(
        error.refusal().map(|r| r.code),
        Some(
            RefusalCode::ChangedMeanwhile
                | RefusalCode::ItemNotParked
                | RefusalCode::ItemNotFound
                | RefusalCode::ItemDone
        )
    )
}

// ---------------------------------------------------------------------------------------
// Adding and moving
// ---------------------------------------------------------------------------------------

/// Append `tickets` (all in `repo`) to the queue as `pending` items.
///
/// A ticket that already has an item is skipped as `already queued`. Everything else is inserted
/// at the end, in the order given, in one step. Deciding that a ticket's PR already merged needs
/// GitHub, so [`enqueue`](super::enqueue) filters those out first. The items aren't checked before
/// they start; [`add_items_checked`] checks them.
pub fn add_items(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
) -> Result<AddReport> {
    add_items_checked(conn, repo, tickets, base_branch, workflow, false)
}

/// [`add_items`], with `check`: the runner checks each new item's ticket is ready before it
/// starts it (#3872), unless the ticket already has a worktree or a PR.
pub fn add_items_checked(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
) -> Result<AddReport> {
    add_items_at(conn, repo, tickets, base_branch, workflow, check, None)
}

/// [`add_items_checked`], with `at`: the new items go, as one block in the order given, where
/// `at` says ([`QueuePlace`]) instead of at the end. They are stored there in one step, so an
/// anchor that is no longer queued fails the add and adds nothing. A placement is reported in
/// [`AddReport::placed`], `last` included, though the end is where an add puts its items anyway.
pub fn add_items_at(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
    at: Option<&QueuePlace>,
) -> Result<AddReport> {
    add_items_waiting(conn, repo, tickets, base_branch, workflow, check, at, None)
}

/// [`add_items_at`], with the release `after_release` that the new items wait for
/// (`--after-release`, #3819): they stay `pending` until it ships.
#[allow(clippy::too_many_arguments)]
pub fn add_items_waiting(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
    check: bool,
    at: Option<&QueuePlace>,
    after_release: Option<&str>,
) -> Result<AddReport> {
    let mut report = AddReport::default();
    let mut queued: HashSet<String> = Stores::on(conn)?
        .queue
        .list()?
        .iter()
        .filter_map(|i| i.payload["ticket_id"].as_str().map(str::to_string))
        .collect();
    let already_queued = |ticket: &Ticket| Skipped {
        ticket: format!("{}#{}", repo.slug, ticket.source_id),
        reason: "already queued".into(),
    };
    let mut adding: Vec<&Ticket> = Vec::new();
    for ticket in tickets {
        if queued.insert(ticket.id.clone()) {
            adding.push(ticket);
        } else {
            report.skipped.push(already_queued(ticket));
        }
    }
    let place = match at {
        Some(at) => runkon_place(at)?,
        None => runkon_queue::Placement::Last,
    };
    if adding.is_empty() {
        return Ok(report);
    }
    let requests = adding
        .iter()
        .map(|ticket| ResolvedAdd {
            repo_id: repo.id.clone(),
            ticket_id: ticket.id.clone(),
            base_branch: base_branch.to_string(),
            workflow: workflow.to_string(),
            check,
            after_release: after_release.map(str::to_string),
        })
        .collect();
    let stored = command(conn, None, None)?
        .add(requests, place, Utc::now())
        .map_err(in_words)?;
    for (ticket, stored) in adding.into_iter().zip(stored.items) {
        if stored.already_queued {
            // Someone else queued the ticket since the queue was read: the ticket is its key.
            report.skipped.push(already_queued(ticket));
            continue;
        }
        let item = get_item(conn, &stored.item.id.to_string())?;
        if item.check_state() == Some(CheckState::Due) {
            report.checking.push(item.label());
        }
        report.added.push(item);
    }
    if let (Some(at), false) = (at, report.added.is_empty()) {
        report.placed = Some(AddPlacement {
            placement: at.name(),
            anchor: at.anchor_label().map(str::to_string),
        });
    }
    Ok(report)
}

/// `place` as runkon-queue's. `first` goes ahead of the first item not yet started, which the store
/// finds in the step that writes. So started items that were ahead of it stay ahead.
fn runkon_place(place: &QueuePlace) -> Result<runkon_queue::Placement> {
    Ok(match place {
        QueuePlace::Anchor(anchor) => {
            let id: ItemId = anchor
                .item_id
                .parse()
                .map_err(|_| not_found(&anchor.item_id))?;
            match anchor.placement {
                Placement::Before => runkon_queue::Placement::Before(id),
                Placement::After => runkon_queue::Placement::After(id),
            }
        }
        QueuePlace::First => phases().before_unstarted(),
        QueuePlace::Last => runkon_queue::Placement::Last,
    })
}

/// Move `item_ids`, as one block in the order given, to `place` ([`QueuePlace`]), in one step of the
/// store: a runner that polls meanwhile sees the whole move or none of it. A repeated id counts
/// once. Refused when the anchor is one of the moved items or an id isn't queued. Order matters
/// only for items not yet started.
pub fn move_items_to(conn: &Connection, item_ids: &[String], place: &QueuePlace) -> Result<()> {
    move_items_to_at(conn, item_ids, place, Utc::now())
}

/// [`move_items_to`], made at `now`.
pub fn move_items_to_at(
    conn: &Connection,
    item_ids: &[String],
    place: &QueuePlace,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut block: Vec<&str> = Vec::with_capacity(item_ids.len());
    for id in item_ids {
        if !block.contains(&id.as_str()) {
            block.push(id);
        }
    }
    if block.is_empty() {
        return Err(ConductorError::InvalidInput(
            "name at least one queue item to move".into(),
        ));
    }
    if let QueuePlace::Anchor(a) = place {
        if block.contains(&a.item_id.as_str()) {
            return Err(ConductorError::InvalidInput(
                "cannot move a queue item relative to itself".into(),
            ));
        }
    }
    command_at(conn, None, None, now)?
        .move_items(&block, runkon_place(place)?, now)
        .map_err(in_words)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Removing
// ---------------------------------------------------------------------------------------

/// Delete a queue item. Refused while a run, gate or merge is in flight for it, its ticket's check
/// included: cancel the run first. An item whose own run has ended (cancelled, completed, stopped,
/// or failed with no resume coming; a run whose engine died is resumed by the runner, so it hasn't)
/// is removed whatever its stored state, even with the runner stopped and before it notices (#3952).
/// An item a live runner starts meanwhile is kept and the call fails. Returns the removed item.
pub fn remove_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    remove_item_at(conn, item_id, Utc::now())
}

/// [`remove_item`], made at `now`.
pub fn remove_item_at(conn: &Connection, item_id: &str, now: DateTime<Utc>) -> Result<QueueItem> {
    let item = get_item(conn, item_id)?;
    remove_all(conn, std::slice::from_ref(&item), now)?;
    Ok(item)
}

/// Remove the items `specs` name (see [`resolve_item`]). They all go in one step, so a typo, an
/// in-flight item or an item a runner starts meanwhile fails the call and removes nothing. An item
/// whose own run has ended is removed whatever its stored state (see [`remove_item`]). A spec naming
/// an item another spec already named is ignored.
pub fn remove_items(conn: &Connection, specs: &[String]) -> Result<Vec<QueueItem>> {
    remove_items_at(conn, specs, Utc::now())
}

/// [`remove_items`], made at `now`.
pub fn remove_items_at(
    conn: &Connection,
    specs: &[String],
    now: DateTime<Utc>,
) -> Result<Vec<QueueItem>> {
    let items = list_items(conn)?;
    let mut chosen: Vec<QueueItem> = Vec::new();
    for spec in specs {
        let item = pick_item(&items, spec)?;
        if !chosen.iter().any(|c| c.id == item.id) {
            chosen.push(item);
        }
    }
    remove_all(conn, &chosen, now)?;
    Ok(chosen)
}

/// Remove `items` at `now`, all or none.
fn remove_all(conn: &Connection, items: &[QueueItem], now: DateTime<Utc>) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let Err(error) = try_remove(conn, items, now)? else {
        return Ok(());
    };
    let code = error.refusal().map(|r| r.code);
    let in_flight = items_of(&error).first().map(|id| id.to_string());
    Err(match (code, in_flight) {
        // Read again: a runner may have started it since.
        (Some(RefusalCode::ItemInFlight), Some(id)) => {
            in_flight_error(conn, &get_item(conn, &id)?, now)?
        }
        (Some(RefusalCode::ChangedMeanwhile), _) => kept_changing(),
        _ => in_words(error),
    })
}

fn try_remove(
    conn: &Connection,
    items: &[QueueItem],
    now: DateTime<Utc>,
) -> Result<std::result::Result<(), OpError>> {
    let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
    let removed = command_at(conn, None, None, now)?.remove(&ids, now);
    Ok(removed.map(|_| ()))
}

fn kept_changing() -> ConductorError {
    ConductorError::Workflow(
        "the queue kept changing while items were removed; nothing was removed, try again".into(),
    )
}

/// What `queue clear` removed and what it kept because a run, gate or merge is in flight for
/// it, as `queue remove` judges it. Finished (merged or closed) items are history: a clear keeps
/// them and doesn't list them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ClearReport {
    /// Nothing was deleted: `removed` lists what a clear would remove.
    pub dry_run: bool,
    /// In queue order.
    pub removed: Vec<QueueItem>,
    /// In queue order.
    pub in_flight: Vec<QueueItem>,
}

/// `conductor queue clear` and `conductor_queue_clear`: clear the queue, or only the items of
/// the repo with slug `repo`. With `dry_run`, only report what that would remove.
///
/// It removes every pending, ready, parked or failed item, and every active one whose own run has
/// ended, as `queue remove` does, even with the runner stopped. Items whose run, gate or merge is in
/// flight are kept and reported, and so is one whose ticket is being checked. An item that starts
/// meanwhile is kept too.
pub fn clear(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    dry_run: bool,
) -> Result<ClearReport> {
    clear_at(conn, config, repo, dry_run, Utc::now())
}

/// [`clear`], made at `now`.
pub fn clear_at(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    dry_run: bool,
    now: DateTime<Utc>,
) -> Result<ClearReport> {
    let repo_id = match repo {
        Some(slug) => Some(find_repo(conn, config, slug)?.id),
        None => None,
    };
    // What a try found in flight stays in the queue.
    let mut refused: HashSet<String> = HashSet::new();
    for _ in 0..CLEAR_TRIES {
        let mut rows: Vec<Row> = Stores::on(conn)?.open_rows(conn)?;
        rows.retain(|row| {
            !row.view.state.is_finished() && repo_id.as_ref().is_none_or(|r| row.view.repo_id == *r)
        });
        let mut report = ClearReport {
            dry_run,
            ..ClearReport::default()
        };
        for row in rows {
            if refused.contains(&row.view.id) || in_flight(conn, &row, now)? {
                report.in_flight.push(row.view);
            } else {
                report.removed.push(row.view);
            }
        }
        if dry_run || report.removed.is_empty() {
            return Ok(report);
        }
        let Err(error) = try_remove(conn, &report.removed, now)? else {
            return Ok(report);
        };
        match error.refusal().map(|r| r.code) {
            Some(RefusalCode::ItemInFlight | RefusalCode::NotAllowed) => {
                refused.extend(items_of(&error).into_iter().map(str::to_string));
            }
            // Read the queue again.
            Some(RefusalCode::ChangedMeanwhile | RefusalCode::ItemNotFound) => {}
            _ => return Err(in_words(error)),
        }
    }
    Err(kept_changing())
}

// ---------------------------------------------------------------------------------------
// Retrying
// ---------------------------------------------------------------------------------------

/// Re-queue the failed item that `spec` names (`conductor queue retry` and
/// `conductor_queue_retry`), doing what `request` asks.
///
/// - An item its run parked resumes its run (`ready`, the runner does the resume through its
///   admission check and cap): from the recommended step without options (#4450), or from
///   `from_step`. A run that can't be resumed is refused with the reason and `--start-over`.
///   One whose own run completed after the park, with its PR open, is taken on from that run's
///   result instead ([`RetryRequest::UseFinishedRun`], the default then, #4524): it goes back to
///   `running` on the run, and no new run starts.
///   [`RetryRequest::StartOver`] starts a fresh run instead (`pending`; readiness makes it
///   `ready`).
/// - An item the merge lane parked goes back to `approved`: it prepares its PR again with
///   `prepare-merge` (#4217), or reruns `verify-and-merge` in a repo without `merge-prepared`.
///   `from_step` doesn't apply to it.
/// - An item whose run found its ticket already fixed (#3891) is closed as fixed with
///   [`RetryRequest::CloseAsFixed`]: `closer` closes its GitHub issue, then it becomes `closed`.
///   Without that request it starts over.
/// - An item that waits behind another one is refused (retry that one), and so is one that
///   needs a sign-off (`queue approve`).
///
/// The item's dependents parked behind it go back to `pending` and become `ready` once it
/// merges, or at once when it is closed as fixed.
///
/// A retry is recorded as `actor`'s action (#4004), with its action as the detail.
pub fn retry_item(
    conn: &Connection,
    spec: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    caller: impl Into<Caller>,
) -> Result<RetryOutcome> {
    retry_item_after(conn, spec, request, closer, None, caller)
}

/// What a retry takes beside its request, as [`ResumeOptions`](super::ResumeOptions) holds a
/// resume's.
#[derive(Debug, Clone, Copy, Default)]
pub struct RetryOptions<'a> {
    /// `queue retry --after` (#3877): the retry waits for the queue item this names to merge. The
    /// item becomes `pending`, and the runner applies the retry once that item is done
    /// ([`super::after`]).
    pub after: Option<&'a str>,
    /// `queue retry --from-step <step> --max-turns N` (#4089): the step the run resumes from gets
    /// a limit of N turns, for each of its attempts in that run, ahead of the `.wf` file's and
    /// the config's. It needs a resume from a step that the request names, and that step must be
    /// an agent step of the run; `0` is refused. A retry without it gives the run's steps their
    /// usual limits again.
    pub max_turns: Option<u32>,
}

impl<'a> RetryOptions<'a> {
    /// A retry that waits for the item `after` names.
    pub fn after(after: &'a str) -> Self {
        RetryOptions {
            after: Some(after),
            max_turns: None,
        }
    }

    /// A retry with a limit of `max_turns` for its step.
    pub fn max_turns(max_turns: u32) -> Self {
        RetryOptions {
            after: None,
            max_turns: Some(max_turns),
        }
    }
}

impl<'a> From<Option<&'a str>> for RetryOptions<'a> {
    fn from(after: Option<&'a str>) -> Self {
        RetryOptions {
            after,
            max_turns: None,
        }
    }
}

/// [`retry_item`], with `options`.
pub fn retry_item_after<'a>(
    conn: &Connection,
    spec: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    options: impl Into<RetryOptions<'a>>,
    caller: impl Into<Caller>,
) -> Result<RetryOutcome> {
    retry_item_after_at(conn, spec, request, closer, options, Utc::now(), caller)
}

/// [`retry_item_after`], made at `now`.
pub fn retry_item_after_at<'a>(
    conn: &Connection,
    spec: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    options: impl Into<RetryOptions<'a>>,
    now: DateTime<Utc>,
    caller: impl Into<Caller>,
) -> Result<RetryOutcome> {
    retry_loaded(
        conn,
        &resolve_item(conn, spec)?,
        request,
        closer,
        options.into(),
        now,
        caller.into(),
    )
}

/// [`retry_item`] for the item whose ID is exactly `item_id`. A named action is refused when it
/// doesn't apply to the item (any more), so it never does something else than was asked.
pub fn retry_item_by_id(
    conn: &Connection,
    item_id: &str,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    caller: impl Into<Caller>,
) -> Result<RetryOutcome> {
    let item = find_item(conn, item_id)?.ok_or_else(|| {
        refusal(
            RetryRefusalReason::NotFound,
            format!("queue item {item_id} not found; it may have been removed from the queue"),
        )
    })?;
    retry_loaded(
        conn,
        &item,
        request,
        closer,
        RetryOptions::default(),
        Utc::now(),
        caller.into(),
    )
}

/// Retry `item` as it was read. Refused when it changed since: of two retries, or a retry and the
/// runner, only the first takes effect.
///
/// [`RetryAction::CloseAsFixed`] closes the GitHub issue first, so a failed close writes
/// nothing; the item is then closed by the same guarded write as any retry.
pub(super) fn retry_loaded(
    conn: &Connection,
    item: &QueueItem,
    request: &RetryRequest,
    closer: &dyn IssueCloser,
    options: RetryOptions<'_>,
    now: DateTime<Utc>,
    caller: Caller,
) -> Result<RetryOutcome> {
    let RetryOptions { after, max_turns } = options;
    // Before anything is read or written for the retry, so a refusal changes nothing (#3999).
    authorize(conn, &caller, Some(&item.repo_id), &AgentAction::Retry, now)?;
    // An agent's retry of an item stopped at its turn limit has rules of its own (#4089).
    let turn_limit_retry = check_turn_limit_retry(conn, &caller, item, now)?;
    if let Some(n) = max_turns {
        check_max_turns(conn, item, request, n)?;
    }
    check_failed(conn, item)?;
    let (action, step) = choose_action(conn, item, request)?;
    let option = runkon_option(action, step.as_deref(), item.workflow_run_id.as_deref());
    let target = after
        .map(|spec| wait_target(conn, item, action, spec, now))
        .transpose()?;
    let issue_closed = action == RetryAction::CloseAsFixed && close_issue(conn, item, closer)?;
    let unparked = unparked_labels(conn, item)?;
    // A resume of a run that still goes on starts nothing: the runner finds it held (#4501). Only
    // a run that hasn't ended, held by a live engine, counts; an ended run doesn't (#4570).
    let run_was_live = match (action, target.as_ref(), item.workflow_run_id.as_deref()) {
        (RetryAction::Resume, None, Some(run)) => tree_is_held(conn, run, now)?,
        _ => false,
    };
    // The run's turn limits, written before the retry is stored (#4089): the runner is another
    // process and can start the resumed step as soon as it is. Finishing the retry leaves them. A
    // retry that is refused puts back the limits it replaced.
    let replaced = match item.workflow_run_id.as_deref() {
        Some(run) => {
            let limit = max_turns.zip(step.as_deref()).map(|(n, step)| (step, n));
            let by = if caller.is_limited() {
                crate::workflow::turn_limit::SET_BY_AGENT
            } else {
                crate::workflow::turn_limit::SET_BY_PERSON
            };
            let previous =
                crate::workflow::turn_limit::give_retry_turns(conn, run, limit, by, now)?
                    .map_err(unavailable)?;
            Some((run, previous))
        }
        None => None,
    };
    let put_back = || {
        if let Some((run, previous)) = &replaced {
            crate::workflow::turn_limit::put_back_turns(conn, run, previous);
        }
    };
    let ops = command_at(conn, Some(item), Some(action), now).inspect_err(|_| put_back())?;
    ops.keep_turn_limit();
    let retried = match &target {
        // A target that is done already is accepted: the runner makes the retry at its next poll,
        // after it merged the new base into the worktree.
        Some(target) => ops.set_after(
            &item.id,
            &SetAfter::on(&target.id)
                .with_option(option)
                .accepting_done(),
            now,
        ),
        None => ops.retry(&item.id, Some(option), now),
    };
    if let Err(e) = retried {
        put_back();
        return Err(not_retried(item, action, issue_closed, e));
    }
    record_retry(
        conn,
        item,
        action,
        target.as_ref(),
        &caller,
        turn_limit_retry,
        now,
    );
    if let Some(made) = ops.made() {
        after_retried(conn, &made)?;
    }
    Ok(RetryOutcome {
        item: get_item(conn, &item.id)?,
        action,
        unparked,
        resume_from_step: step,
        issue_closed,
        after_done: target.as_ref().is_some_and(|target| target.state.is_done()),
        after: target.map(|target| target.label()),
        run_was_live,
        max_turns,
    })
}

/// Refuse a `--max-turns` of `max_turns` that doesn't fit `request` on `item` (#4089), before
/// anything is written: it goes with a resume from a step the request names, that step is an
/// agent step of the item's run, and it is at least 1.
fn check_max_turns(
    conn: &Connection,
    item: &QueueItem,
    request: &RetryRequest,
    max_turns: u32,
) -> Result<()> {
    use crate::workflow::turn_limit;

    let step = match request {
        RetryRequest::Resume(step) => step.as_deref(),
        RetryRequest::Default => None,
        other => {
            return Err(unavailable(format!(
                "--max-turns goes with a resume from a step (--from-step), not with {}",
                retry_request_words(other)
            )))
        }
    };
    let checked = match item.workflow_run_id.as_deref() {
        Some(run) => turn_limit::check_max_turns_for_run(conn, run, step, max_turns)?,
        None => turn_limit::check_max_turns(None, step, max_turns),
    };
    checked.map_err(unavailable)
}

/// What a retry asks for, in the words of its flag.
fn retry_request_words(request: &RetryRequest) -> &'static str {
    match request {
        RetryRequest::Default | RetryRequest::Resume(_) => "a resume",
        RetryRequest::MergeAgain => "a merge again",
        RetryRequest::StartOver => "--start-over",
        RetryRequest::CloseAsFixed => "--close-as-fixed",
        RetryRequest::CheckAgain => "a check again",
        RetryRequest::FixFromNote => "--fix-from-note",
        RetryRequest::UseFinishedRun => "--use-finished-run",
    }
}

/// Record `actor`'s retry of `item` with `action`, which waits for `target` when there is one:
/// the detail is the action, or `after:<ticket>` beside it. A limited caller's retry of an item
/// stopped at its turn limit (`turn_limit`) is marked as such (#4089), so it counts as the one an
/// agent may make, also when it was recorded as a person's.
fn record_retry(
    conn: &Connection,
    item: &QueueItem,
    action: RetryAction,
    target: Option<&QueueItem>,
    by: &Caller,
    turn_limit: bool,
    now: DateTime<Utc>,
) {
    let mut detail = match target {
        Some(target) => format!("{} after:{}", action.as_str(), target.label()),
        None => action.as_str().to_string(),
    };
    if turn_limit {
        detail.push(' ');
        detail.push_str(super::watch::authorize::TURN_LIMIT_DETAIL);
    }
    record_on_item(
        conn,
        by,
        QueueActionKind::Retry,
        item,
        Some(detail),
        None,
        now,
    );
}

/// Why the retry of `item`, which conductor's own checks allowed, wasn't made.
fn not_retried(
    item: &QueueItem,
    action: RetryAction,
    issue_closed: bool,
    error: OpError,
) -> ConductorError {
    let label = item.label();
    match error.refusal() {
        Some(r) if r.code == RefusalCode::OptionNotOffered && action == RetryAction::Resume => {
            unavailable(format!(
                "{label}'s run has no unfinished step to resume from; {}",
                start_over_hint(&label)
            ))
        }
        Some(r)
            if r.code == RefusalCode::OptionNotOffered && action == RetryAction::UseFinishedRun =>
        {
            unavailable(format!(
                "{label}'s run is no longer a finished run to take on; check the queue again, \
                 or {}",
                start_over_hint(&label)
            ))
        }
        Some(r) if r.code == RefusalCode::InvalidAfter => {
            unavailable(format!("{label} can't wait for that item: {}", r.message))
        }
        Some(r) if has_changed(&error) || r.code == RefusalCode::OptionNotOffered => {
            let closed = if issue_closed {
                " Its issue was closed on GitHub, but the item wasn't; remove it with \
                 `conductor queue remove` if it is done."
            } else {
                ""
            };
            refusal(
                RetryRefusalReason::Changed,
                format!(
                    "{label} changed while it was being retried; check the queue again.{closed}"
                ),
            )
        }
        _ => in_words(error),
    }
}

// ---------------------------------------------------------------------------------------
// Merge holds
// ---------------------------------------------------------------------------------------

/// Hold the merge of `item` until `target` is done (`queue hold --after`): runkon's `after` on the
/// merge phase, which accepts a `target` that is done already and releases it at the runner's next
/// poll. Conductor's own refusals are [`super::hold::hold_item`]'s.
pub(super) fn hold_merge(
    conn: &Connection,
    item: &QueueItem,
    target: &QueueItem,
    now: DateTime<Utc>,
) -> Result<()> {
    let request = SetAfter::on(&target.id)
        .at_phase(MERGE_PHASE)
        .accepting_done();
    let held = command_at(conn, Some(item), None, now)?.set_after(&item.id, &request, now);
    held.map_err(|e| match e.refusal() {
        Some(r) if !has_changed(&e) && r.code == RefusalCode::InvalidAfter => {
            ConductorError::InvalidInput(format!(
                "{}'s merge can't wait for {}: {}",
                item.label(),
                target.label(),
                r.message
            ))
        }
        _ => held_error(item, e),
    })?;
    Ok(())
}

/// What a refused change of the merge hold of `item` says: that it changed meanwhile, or the
/// refusal in words.
fn held_error(item: &QueueItem, error: OpError) -> ConductorError {
    if has_changed(&error) {
        changed_while_held(item)
    } else {
        in_words(error)
    }
}

fn changed_while_held(item: &QueueItem) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "{} changed while it was being held (its merge may have started); check the queue again",
        item.label()
    ))
}

/// Release the merge hold of `item` (`queue hold --clear`): its merge starts at its turn. A hold
/// stored by 0.43 or 0.44 that the runner hasn't made runkon's yet, or one beside a `retry
/// --after`, is only in conductor's payload, which runkon doesn't know: that one is cleared there.
pub(super) fn release_hold(conn: &Connection, item: &QueueItem) -> Result<()> {
    let stores = Stores::on(conn)?;
    let Some(row) = stores.row(conn, &item.id)? else {
        return Err(not_found(&item.id));
    };
    let held = is_merge_after(row.item.after.as_ref());
    if !held {
        stores.update(&item.id, Utc::now(), |stored| {
            stored.payload.hold = None;
            stored.payload.hold_ended = None;
            Ok(())
        })?;
        // A payload edit doesn't wake the runner by itself, and the merge may start now (#4130).
        // The hold is cleared already, so a failed raise is no error: the next poll sees it.
        if let Err(e) = crate::db::raise_wake(conn) {
            tracing::warn!("queue: waking the runner for {}: {e}", item.label());
        }
        return Ok(());
    }
    let released = command(conn, Some(item), None)?.release_after(&item.id, Utc::now());
    released.map_err(|e| held_error(item, e))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Being fixed
// ---------------------------------------------------------------------------------------

/// Mark the failed item `spec` names as being fixed, with `note`, for `hours` from `now` (`queue
/// fixing`, `conductor_queue_fixing`). Marking a marked item again replaces the note and restarts
/// the clock. What it refuses is in [`super::after`]. A mark is recorded as the caller's action
/// (#4004), with the note. An agent's mark needs an attempt of `fixes` left for the item, and
/// lasts at most its `longest` (#3999, #4629).
pub fn mark_fixing(
    conn: &Connection,
    spec: &str,
    note: &str,
    hours: Option<u32>,
    now: DateTime<Utc>,
    caller: impl Into<Caller>,
) -> Result<QueueItem> {
    let caller = caller.into();
    let cap = if caller.is_limited() {
        let item = resolve_item(conn, spec)?;
        let marks = agent_fix_marks(conn, &item)?;
        let action = AgentAction::Fixing { marks };
        let limits = authorize(conn, &caller, Some(&item.repo_id), &action, now)?;
        fix_cap(hours, limits.as_ref())
    } else {
        None
    };
    let (item, mark) = mark_for(conn, spec, note, hours, cap, now)?;
    let marked =
        command_at(conn, Some(&item), None, now)?.mark_being_fixed(&item.id, &mark, None, now);
    marked.map_err(|e| {
        if has_changed(&e) {
            ConductorError::InvalidInput(format!(
                "{} changed while it was being marked; check the queue again",
                item.label()
            ))
        } else {
            in_words(e)
        }
    })?;
    // A limited caller's mark counts against the attempts of `fixes`, also one recorded as a
    // person's.
    let detail = caller
        .is_limited()
        .then(|| super::watch::authorize::LIMITED_DETAIL.to_string());
    record_on_item(
        conn,
        &caller,
        QueueActionKind::Fixing,
        &item,
        detail,
        Some(note),
        now,
    );
    get_item(conn, &item.id)
}

/// The longest an agent's mark may last: the `longest` of the `fixes` in force (#4629). Logs
/// when it cuts what the agent asked for (the default when it didn't). `None` for a caller
/// whose limits weren't checked.
fn fix_cap(
    hours: Option<u32>,
    limits: Option<&super::watch::Limits>,
) -> Option<std::time::Duration> {
    // An agent's action was allowed only with `fixes`, so a limited caller always has one.
    let cap = limits?.fixes?.longest();
    let asked = hours.unwrap_or(super::FIXING_DEFAULT_HOURS);
    // A length the mark refuses anyway is left for that refusal.
    if (1..=super::FIXING_MAX_HOURS).contains(&asked)
        && std::time::Duration::from_secs(u64::from(asked) * 3600) > cap
    {
        tracing::info!(
            asked_hours = asked,
            allowed = super::watch::modes::duration_text(cap),
            "queue: an agent's being-fixed mark is cut to the longest of its fixes"
        );
    }
    Some(cap)
}

/// Remove the being-fixed mark of the item `spec` names (`queue fixing --clear`). The item is
/// failed again and needs a person; no notification is sent, since a person did it. A cleared
/// mark is recorded as `actor`'s action (#4004).
pub fn clear_fixing(conn: &Connection, spec: &str, actor: Actor) -> Result<QueueItem> {
    let item = resolve_item(conn, spec)?;
    if item.being_fixed.is_none() {
        return Err(ConductorError::InvalidInput(format!(
            "{} isn't marked as being fixed",
            item.label()
        )));
    }
    let now = Utc::now();
    let cleared = command(conn, None, None)?.clear_being_fixed(&item.id, now);
    match cleared {
        // Retried meanwhile, which ended the mark.
        Err(e) if e.refusal().map(|r| r.code) == Some(RefusalCode::ItemNotParked) => {}
        cleared => {
            cleared.map_err(in_words)?;
            record_on_item(
                conn,
                actor,
                QueueActionKind::FixingClear,
                &item,
                None,
                None,
                now,
            );
        }
    }
    get_item(conn, &item.id)
}

// ---------------------------------------------------------------------------------------
// The runner: pause, stop and holds
// ---------------------------------------------------------------------------------------

/// The operations for a change that isn't about one item, made at `now`: its checks (a pause's
/// limit) use that time.
fn on_queue(conn: &Connection, now: DateTime<Utc>) -> Result<CommandOps<'_>> {
    command_at(conn, None, None, now)
}

/// Who a queue pause's `--in-flight` pauses runs as (#3911): `queue resume` resumes the runs
/// whose request has this `by`, never one a person paused.
pub const QUEUE_PAUSE_BY: &str = "queue pause";

/// What [`pause_queue_reporting`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueuePaused {
    /// The pause in force now.
    pub pause: QueuePause,
    /// The runs this pause paused at their next step (`--in-flight`), each with the step that
    /// finishes first. A run that had a pause already is in `kept`, not here.
    pub paused: Vec<super::run_ops::RunPause>,
    /// The runs under way that had a pause already, which `queue resume` leaves alone.
    pub kept: Vec<super::run_ops::RunPause>,
    /// The `--except` tickets that no live item has (they may be added later).
    pub unknown_except: Vec<String>,
}

/// What [`resume_queue_reporting`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueResumed {
    /// The pause that was in force, `None` when there was none.
    pub pause: Option<QueuePause>,
    /// The runs `--in-flight` had paused that this resumed, before anything new starts.
    pub resumed_runs: Vec<String>,
    /// The runs that couldn't be resumed, which stay paused. They are kept for the next
    /// `queue resume`, which tries them again.
    pub failed_runs: Vec<FailedResume>,
}

/// A run `queue resume` couldn't resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FailedResume {
    pub run_id: String,
    /// Why, as the resume said.
    pub error: String,
}

/// Pause the queue at `now`, replacing any pause already in force (its reason, length and
/// merge setting; `since` starts again). Returns the stored pause.
pub fn pause_queue(
    conn: &Connection,
    request: &PauseRequest,
    now: DateTime<Utc>,
) -> Result<QueuePause> {
    Ok(pause_queue_reporting(conn, request, now)?.pause)
}

/// [`pause_queue`], saying which runs `--in-flight` paused (#3911).
///
/// Without `except`, runkon's pause is stored, as before. With it, the pause is conductor's own
/// (`conductor_queue_pause`), and runkon's is cleared: the host's start check holds every item it
/// doesn't name. With `in_flight`, the current run of each item under way that the pause doesn't
/// leave out is paused at its next step, and only the runs that had no pause yet are recorded,
/// with those an earlier `--in-flight` recorded, for `queue resume`.
pub fn pause_queue_reporting(
    conn: &Connection,
    request: &PauseRequest,
    now: DateTime<Utc>,
) -> Result<QueuePaused> {
    let runkon_request = request.to_runkon(now)?;
    let except: Vec<String> = request
        .except
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let mut own = super::pause::read_own_pause(conn)?;
    // A person's pause replaces the install pause (#4454), and doesn't end with an install.
    own.until_conductor = None;
    let pause = if except.is_empty() {
        let paused = on_queue(conn, now)?
            .pause(&runkon_request, now)
            .map_err(|e| {
                let limit = e
                    .refusal()
                    .filter(|r| r.code == RefusalCode::InvalidPause)
                    .map(|r| r.message.trim_start_matches("invalid pause: "));
                match limit {
                    Some(why) => ConductorError::InvalidInput(why.to_string()),
                    None => in_words(e),
                }
            })?;
        own.except.clear();
        QueuePause::from_runkon(&paused.pause)
    } else {
        if let Some(why) =
            super::pause::over_limit(&runkon_request.reason, runkon_request.until, now)
        {
            return Err(ConductorError::InvalidInput(why));
        }
        // runkon's runner doesn't ask about an item its pause holds, so it mustn't hold one.
        on_queue(conn, now)?.resume(now).map_err(in_words)?;
        own.except = except.clone();
        own.reason = request
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(String::from);
        own.since = Some(now.to_rfc3339());
        own.until = runkon_request.until.map(|u| u.to_rfc3339());
        own.let_merges_finish = request.let_merges_finish;
        own.to_queue_pause(&now.to_rfc3339())
    };
    let items = super::store::list_live_items(conn)?;
    let unknown_except = except
        .iter()
        .filter(|spec| {
            !items
                .iter()
                .any(|i| super::pause::names_ticket(spec, &i.label()))
        })
        .cloned()
        .collect();
    let mut paused = Vec::new();
    let mut kept = Vec::new();
    if request.in_flight {
        let reason = request
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty());
        for item in &items {
            if pause.excepts(item) || !super::item_wait::under_way(item, None) {
                continue;
            }
            let Some(run_id) = item.own_run_id() else {
                continue;
            };
            match super::run_ops::pause_run_at(conn, run_id, QUEUE_PAUSE_BY, reason, now) {
                Ok(run) if run.already_requested => kept.push(run),
                Ok(run) => {
                    if !own.paused_runs.contains(&run.run_id) {
                        own.paused_runs.push(run.run_id.clone());
                    }
                    paused.push(run);
                }
                // One that ended or is being cancelled meanwhile has nothing to pause.
                Err(super::run_ops::PauseError::Refused { message, .. }) => {
                    tracing::info!(
                        "queue pause --in-flight: {} not paused: {message}",
                        item.label()
                    );
                }
                Err(super::run_ops::PauseError::Failed(e)) => return Err(e),
            }
        }
    }
    super::pause::write_own_pause(conn, &own)?;
    Ok(QueuePaused {
        pause: QueuePause {
            paused_runs: own.paused_runs.clone(),
            ..pause
        },
        paused,
        kept,
        unknown_except,
    })
}

/// Put runkon's pause back as `before` (what [`read_pause_at`](super::pause::read_pause_at) read
/// before a change), after a pause that runkon's own route stored couldn't be completed (the API's
/// `PUT /api/queue/pause` with `in_flight` or `except`). Without it, runkon's blanket pause would
/// stay in force for a request that failed. A pause that was conductor's own (`except`) isn't
/// runkon's, so runkon's is cleared for it.
pub fn restore_pause(
    conn: &Connection,
    before: Option<&QueuePause>,
    now: DateTime<Utc>,
) -> Result<()> {
    let ops = on_queue(conn, now)?;
    match before.filter(|p| p.except.is_empty()) {
        Some(pause) => ops.pause(&pause.to_runkon_request()?, now).map(drop),
        None => ops.resume(now).map(drop),
    }
    .map_err(in_words)
}

/// Forget the tickets an earlier `--except` pause left out, after a pause of the whole queue was
/// stored by runkon alone (the API's plain `PUT /api/queue/pause`), as [`pause_queue_reporting`]
/// does. Otherwise the old pause would hold again once the new one runs out. The record of the
/// runs `--in-flight` paused is kept.
pub fn drop_pause_exceptions(conn: &Connection) -> Result<()> {
    let own = super::pause::read_own_pause(conn)?;
    // The install pause's end goes too (#4454): the new pause is a person's.
    if own.except.is_empty() && own.until_conductor.is_none() {
        return Ok(());
    }
    let own = super::pause::OwnPause {
        paused_runs: own.paused_runs,
        ..Default::default()
    };
    super::pause::write_own_pause(conn, &own)
}

/// The reason of the install pause of conductor `version` (#4454).
pub fn install_pause_reason(version: &str) -> String {
    format!("installing conductor {version}")
}

/// Pause the queue at `now` until conductor `version` is installed (#4454): runkon's pause with
/// approved items still merging and no end time, and `until_conductor` in conductor's record of
/// it. A pause in force already is left as it is, and `None` returned: a person's pause isn't
/// replaced. Recorded in `queue_actions` as a person's, whose approval of the release's gate it
/// follows.
pub fn pause_for_install(
    conn: &Connection,
    version: &str,
    now: DateTime<Utc>,
) -> Result<Option<QueuePause>> {
    if super::pause::read_pause_at(conn, now)?.is_some() {
        return Ok(None);
    }
    let request = PauseRequest {
        reason: Some(install_pause_reason(version)),
        for_: None,
        let_merges_finish: true,
        in_flight: false,
        except: Vec::new(),
    };
    pause_queue_reporting(conn, &request, now)?;
    // `since` as the store reads it back, which `read_pause_at` compares with.
    let Some(stored) = super::pause::read_pause_at(conn, now)? else {
        return Ok(None);
    };
    let mut own = super::pause::read_own_pause(conn)?;
    own.since = Some(stored.since.clone());
    own.until_conductor = Some(version.to_string());
    super::pause::write_own_pause(conn, &own)?;
    super::pause_log::record_pause(conn, super::Caller::person(), now);
    super::pause::read_pause_at(conn, now)
}

/// End the install pause at `now` (#4454), when the pause in force is one. Returns it, `None`
/// when no install pause is in force: a person's pause isn't ended.
pub fn end_install_pause(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let in_force = super::pause::read_pause_at(conn, now)?;
    if !in_force
        .as_ref()
        .is_some_and(|p| p.until_conductor.is_some())
    {
        return Ok(None);
    }
    resume_queue_reporting(conn, now)?;
    super::pause_log::record_resume(conn, super::Caller::person(), now);
    Ok(in_force)
}

/// End the pause. Returns the pause that was in force at `now`, `None` when there was none (an
/// expired one is deleted too).
pub fn resume_queue(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    Ok(resume_queue_reporting(conn, now)?.pause)
}

/// [`resume_queue`], first resuming the runs `--in-flight` paused (#3911): each one whose tree
/// still has the queue pause's request, which is taken back, so the queue runner resumes it where
/// it paused before anything new starts. A run a person resumed, paused again or that ended is
/// left alone. Then both pauses are lifted and the record of the runs is cleared.
pub fn resume_queue_reporting(conn: &Connection, now: DateTime<Utc>) -> Result<QueueResumed> {
    let in_force = super::pause::read_pause_at(conn, now)?;
    let own = super::pause::read_own_pause(conn)?;
    let mut resumed_runs = Vec::new();
    let mut failed_runs = Vec::new();
    for run_id in &own.paused_runs {
        match super::run_ops::take_back_queue_pause(conn, run_id)? {
            super::run_ops::TakenBack::Resumed => resumed_runs.push(run_id.clone()),
            super::run_ops::TakenBack::NotOurs => {}
            super::run_ops::TakenBack::Failed(error) => failed_runs.push(FailedResume {
                run_id: run_id.clone(),
                error,
            }),
        }
    }
    // A run that couldn't be resumed stays recorded, so the next resume tries it again.
    let kept = super::pause::OwnPause {
        paused_runs: failed_runs.iter().map(|f| f.run_id.clone()).collect(),
        ..Default::default()
    };
    super::pause::write_own_pause(conn, &kept)?;
    let resumed = on_queue(conn, now)?.resume(now).map_err(in_words)?;
    let pause = resumed
        .cleared
        .as_ref()
        .map(QueuePause::from_runkon)
        .or_else(|| in_force.filter(|p| !p.except.is_empty()))
        .map(|p| QueuePause {
            paused_runs: own.paused_runs.clone(),
            ..p
        });
    Ok(QueueResumed {
        pause,
        resumed_runs,
        failed_runs,
    })
}

/// Ask the live runner to stop starting items and exit, and keep that the queue is stopped.
/// Returns its PID, or `None` when no runner is live (then no stop is pending for the next one).
pub fn request_stop(conn: &Connection) -> Result<Option<u32>> {
    request_stop_at(conn, Utc::now())
}

/// [`request_stop`], asked at `now`.
pub fn request_stop_at(conn: &Connection, now: DateTime<Utc>) -> Result<Option<u32>> {
    let status = runner_status_with(conn, now, &crate::process_utils::pid_is_alive)?;
    let Some(pid) = status.pid.filter(|_| status.running) else {
        // A runner that was killed still has its lease, so runkon would take it for a live one.
        note_stopped(conn, now)?;
        return Ok(None);
    };
    let asked = on_queue(conn, now)?.stop_runner(now).map_err(in_words)?;
    Ok(asked.runner_live.then_some(pid))
}

/// What `conductor queue run` did about a live runner's pending stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopWithdrawn {
    /// None was pending, or it was withdrawn: the runner goes on.
    GoesOn,
    /// The runner was told already and is exiting.
    Exiting,
}

/// Withdraw a stop the live runner hasn't been told of yet (`queue run` on a live runner does
/// this).
pub fn withdraw_stop(conn: &Connection) -> Result<StopWithdrawn> {
    withdraw_stop_at(conn, Utc::now())
}

/// [`withdraw_stop`] at `now`.
pub fn withdraw_stop_at(conn: &Connection, now: DateTime<Utc>) -> Result<StopWithdrawn> {
    match on_queue(conn, now)?.cancel_stop(now) {
        Ok(cancelled) if cancelled.runner_live => Ok(StopWithdrawn::GoesOn),
        Ok(_) => Ok(StopWithdrawn::Exiting),
        Err(e) if e.refusal().map(|r| r.code) == Some(RefusalCode::StopAlreadyDelivered) => {
            Ok(StopWithdrawn::Exiting)
        }
        Err(e) => Err(in_words(e)),
    }
}

/// Clear the usage hold, so the next launch of either kind is checked again (`queue run` does
/// this). It forces nothing: the check still decides. Returns whether a hold was set.
pub fn clear_holds(conn: &Connection) -> Result<bool> {
    clear_holds_at(conn, Utc::now())
}

/// [`clear_holds`] at `now`.
pub fn clear_holds_at(conn: &Connection, now: DateTime<Utc>) -> Result<bool> {
    let held = read_notes(conn)?.hold_until.is_some();
    let dropped = on_queue(conn, now)?.drop_holds(now).map_err(in_words)?;
    // With no runner live, runkon writes nothing and tells conductor nothing, but the next runner
    // reads the note.
    if !dropped.runner_live {
        clear_noted_hold(conn)?;
    }
    Ok(held)
}

#[cfg(test)]
mod tests;
