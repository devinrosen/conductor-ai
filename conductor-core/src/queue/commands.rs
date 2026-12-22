//! The commands that change which items are queued and in what order: add, remove, clear, move,
//! and approve.

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use runkon_queue::{
    ClaimEnd, ItemId, ItemRevision, NewItem, QueueError, QueueStore as _, RemoveBlocked,
    RemoveOutcome,
};

use super::check::{self, CheckState};
use super::parking::{self, hold_reason, park_kind, ParkKind};
use super::runkon::item::{
    phases, plan, ticket_blockers, CheckRecord, ConductorItem, MAX_ATTEMPTS,
};
use super::store::{not_found, Row, Stores};
use super::{
    clear_park, find_repo, get_item, item_workflow_def, pick_item, readiness, runner, AddPlacement,
    AddReport, Placement, QueueItem, QueuePlace, QueueState, SignOff, Skipped,
};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;
use crate::tickets::Ticket;
use crate::workflow::manager::lease::ExpiredLeases;
use crate::workflow::{classify_run, RunClass};

/// How often a removal is tried again when an item changed while it was decided.
const REMOVE_TRIES: usize = 20;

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
    let stores = Stores::on(conn)?;
    let mut report = AddReport::default();
    let queued: Vec<String> = stores
        .queue
        .list()?
        .iter()
        .filter_map(|i| i.payload["ticket_id"].as_str().map(str::to_string))
        .collect();
    let already_queued = |ticket: &Ticket| Skipped {
        ticket: format!("{}#{}", repo.slug, ticket.source_id),
        reason: "already queued".into(),
    };
    let mut adding: Vec<(&Ticket, ItemId)> = Vec::new();
    let mut new_items = Vec::new();
    for ticket in tickets {
        if queued.contains(&ticket.id) || adding.iter().any(|(t, _)| t.id == ticket.id) {
            report.skipped.push(already_queued(ticket));
            continue;
        }
        let check_state = check::initial_state(conn, &ticket.id, check)?;
        let mut payload = ConductorItem::new(&repo.id, &ticket.id, base_branch, workflow);
        // `due` follows from the item's first phase.
        payload.check = check_state
            .filter(|state| *state != CheckState::Due)
            .map(|state| CheckRecord {
                state: Some(state),
                ..CheckRecord::default()
            });
        let id = ItemId::new();
        new_items.push(
            NewItem::new(payload, plan(check_state))
                .with_id(id)
                .depending_on(vec![ticket_blockers(&ticket.id)])
                .with_max_attempts(MAX_ATTEMPTS)
                .with_unique_key(&ticket.id)
                .encode()?,
        );
        adding.push((ticket, id));
    }
    let place = match at {
        Some(at) => runkon_place(at)?,
        None => runkon_queue::Placement::Last,
    };
    let stored = if new_items.is_empty() {
        Vec::new()
    } else {
        stores
            .queue
            .enqueue_at(new_items, place, Utc::now())
            .map_err(name_missing)?
    };
    let mut added = Vec::new();
    for ((ticket, id), stored) in adding.iter().zip(&stored) {
        if stored.id == *id {
            added.push(id.to_string());
        } else {
            // Someone else queued the ticket since the queue was read: the ticket is its key.
            report.skipped.push(already_queued(ticket));
        }
    }
    if let (Some(at), false) = (at, added.is_empty()) {
        report.placed = Some(AddPlacement {
            placement: at.name(),
            anchor: at.anchor_label().map(str::to_string),
        });
    }
    for id in added {
        let item = get_item(conn, &id)?;
        if item.check_state() == Some(CheckState::Due) {
            report.checking.push(item.label());
        }
        report.added.push(item);
    }
    Ok(report)
}

/// `place` as runkon-queue's. `first` goes ahead of the first item not yet started, which the store
/// finds in the step that writes. So started items that were ahead of it stay ahead.
fn runkon_place(place: &QueuePlace) -> Result<runkon_queue::Placement> {
    Ok(match place {
        QueuePlace::Anchor(anchor) => {
            let id = parse_id(&anchor.item_id)?;
            match anchor.placement {
                Placement::Before => runkon_queue::Placement::Before(id),
                Placement::After => runkon_queue::Placement::After(id),
            }
        }
        QueuePlace::First => phases().before_unstarted(),
        QueuePlace::Last => runkon_queue::Placement::Last,
    })
}

fn parse_id(id: &str) -> Result<ItemId> {
    id.parse().map_err(|_| not_found(id))
}

/// A missing item in the words every command uses for it.
fn name_missing(e: QueueError) -> ConductorError {
    match e {
        QueueError::NotFound(id) => not_found(&id.to_string()),
        e => e.into(),
    }
}

/// Move `item_ids`, as one block in the order given, to `place` ([`QueuePlace`]), in one step of the
/// store: a runner that polls meanwhile sees the whole move or none of it. A repeated id counts
/// once. Refused when the anchor is one of the moved items or an id isn't queued. Order matters
/// only for items not yet started.
pub fn move_items_to(conn: &Connection, item_ids: &[String], place: &QueuePlace) -> Result<()> {
    let mut block: Vec<String> = Vec::with_capacity(item_ids.len());
    for id in item_ids {
        if !block.contains(id) {
            block.push(id.clone());
        }
    }
    if block.is_empty() {
        return Err(ConductorError::InvalidInput(
            "name at least one queue item to move".into(),
        ));
    }
    if let QueuePlace::Anchor(a) = place {
        if block.contains(&a.item_id) {
            return Err(ConductorError::InvalidInput(
                "cannot move a queue item relative to itself".into(),
            ));
        }
    }
    let ids = block
        .iter()
        .map(|id| parse_id(id))
        .collect::<Result<Vec<_>>>()?;
    Stores::on(conn)?
        .queue
        .reposition(&ids, runkon_place(place)?, Utc::now())
        .map_err(name_missing)?;
    Ok(())
}

/// Delete a queue item. Refused while a run, gate or merge is in flight for it: cancel the
/// run first. An item whose own run has ended (cancelled, completed, stopped, or failed with
/// no resume coming; a run whose engine died is resumed by the runner, so it hasn't) is removed
/// whatever its stored state, even with the runner stopped and before it notices (#3952). An item a
/// live runner starts meanwhile is kept and the call fails. Returns the removed item.
pub fn remove_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    let mut removed = remove_all(conn, |rows| {
        rows.iter()
            .position(|row| row.view.id == item_id)
            .map(|at| vec![at])
            .ok_or_else(|| not_found(item_id))
    })?;
    removed.pop().ok_or_else(|| not_found(item_id))
}

/// Remove the items `specs` name (see [`resolve_item`](super::resolve_item)). They all go in one
/// step, so a typo, an in-flight item or an item a runner starts meanwhile fails the call and
/// removes nothing. An item whose own run has ended is removed whatever its stored state (see
/// [`remove_item`]). A spec naming an item another spec already named is ignored.
pub fn remove_items(conn: &Connection, specs: &[String]) -> Result<Vec<QueueItem>> {
    remove_all(conn, |rows| {
        let views: Vec<QueueItem> = rows.iter().map(|row| row.view.clone()).collect();
        let mut chosen = Vec::new();
        for spec in specs {
            let item = pick_item(&views, spec)?;
            let at = views.iter().position(|v| v.id == item.id);
            if let Some(at) = at.filter(|at| !chosen.contains(at)) {
                chosen.push(at);
            }
        }
        Ok(chosen)
    })
}

/// Remove the rows `choose` picks, all or none, as long as nothing is in flight for any of them.
/// Decided again when one changed in between.
fn remove_all(
    conn: &Connection,
    choose: impl Fn(&[Row]) -> Result<Vec<usize>>,
) -> Result<Vec<QueueItem>> {
    let stores = Stores::on(conn)?;
    for _ in 0..REMOVE_TRIES {
        let rows = stores.rows(conn)?;
        let chosen: Vec<&Row> = choose(&rows)?.into_iter().map(|at| &rows[at]).collect();
        for row in &chosen {
            if in_flight(conn, row)? {
                return Err(in_flight_error(conn, &row.view)?);
            }
        }
        if remove_rows(&stores, &chosen, Utc::now())? {
            return Ok(chosen.into_iter().map(|row| row.view.clone()).collect());
        }
    }
    Err(kept_changing())
}

fn kept_changing() -> ConductorError {
    ConductorError::Workflow(
        "the queue kept changing while items were removed; nothing was removed, try again".into(),
    )
}

/// Remove `rows`, none of which is in flight, in one step. False when one of them changed since it
/// was read, and then nothing is removed.
fn remove_rows(stores: &Stores<'_>, rows: &[&Row], now: DateTime<Utc>) -> Result<bool> {
    let revisions: Vec<ItemRevision> = rows.iter().map(|row| ItemRevision::of(&row.item)).collect();
    let blocks = match stores.queue.remove_unchanged(&revisions, now)? {
        RemoveOutcome::Removed => return Ok(true),
        RemoveOutcome::Blocked(blocks) => blocks,
    };
    // The runner still claims an item whose run ended until its next poll, or until the claim's
    // lease runs out when it is stopped, and one whose ticket is being checked. The claim ended
    // here is the one that was read: one the runner took since stays.
    for block in &blocks {
        if !matches!(block.why, RemoveBlocked::Claimed { .. }) {
            continue;
        }
        let claim = rows
            .iter()
            .find(|row| row.item.id == block.item)
            .and_then(|row| row.item.claim.as_ref());
        if let Some(claim) = claim {
            let _ended = stores.queue.end_claim(claim, ClaimEnd::Succeeded, now)?;
        }
    }
    Ok(false)
}

/// The error for removing `item` while a run, gate or merge is in flight for it, or while it
/// is active with no run recorded yet.
fn in_flight_error(conn: &Connection, item: &QueueItem) -> Result<ConductorError> {
    let label = item.label();
    let died = match readiness::own_run_id(item) {
        Some(run_id) => engine_died(conn, run_id)?,
        None => false,
    };
    Ok(ConductorError::InvalidInput(if died {
        format!(
            "{label} is {} and its run's engine died; start the queue runner to resume the run, \
             then cancel it before removing the item from the queue",
            item.state
        )
    } else if item.state.is_active() {
        format!(
            "{label} is {}; cancel its run before removing it from the queue",
            item.state
        )
    } else {
        format!("{label} is being started; cancel its run before removing it from the queue")
    }))
}

/// Whether the engine of the unfinished run `run_id` is gone, so that the queue runner resumes it.
fn engine_died(conn: &Connection, run_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT status = 'needs_resume' OR (status IN ('running', 'waiting') \
                   AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND {}) \
                 FROM workflow_runs WHERE id = :id",
                ExpiredLeases::from_system().sql()
            ),
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether `item`'s own run (see [`readiness::own_run_id`]) has ended: cancelled, completed,
/// stopped, failed with no usage-limit resume coming, or its row deleted. False when the run is
/// live or waiting at a gate, when its engine died (the runner resumes it), when a resume is
/// pending, and when the item has no run recorded (the runner may be about to start it).
fn own_run_ended(conn: &Connection, item: &QueueItem) -> Result<bool> {
    let Some(run_id) = readiness::own_run_id(item) else {
        return Ok(false);
    };
    Ok(match classify_run(conn, run_id)? {
        RunClass::Live { .. }
        | RunClass::Failed {
            pending_resume: true,
            ..
        } => false,
        RunClass::Completed
        | RunClass::Cancelled
        | RunClass::Stopped { .. }
        | RunClass::Failed {
            pending_resume: false,
            ..
        }
        | RunClass::Missing => true,
    })
}

/// A run, gate or merge is in flight for `row`'s item: it is active and its own run hasn't ended
/// (see [`own_run_ended`]), its ticket is being checked, or the runner is starting one of them.
/// `queue remove` refuses such an item and `queue clear` keeps it. An `approved` or `prepared`
/// item whose merge is held (#3933) isn't: its merge can't start until the hold ends.
fn in_flight(conn: &Connection, row: &Row) -> Result<bool> {
    let item = &row.view;
    // The runner claims an item before it starts a run for it, which changes nothing else.
    let claimed = row.item.has_live_claim(Utc::now());
    if item.state.awaits_merge() {
        return Ok(claimed || item.may_finish());
    }
    if !item.state.is_active() {
        return Ok(claimed && !check::is_checking(item));
    }
    Ok(!own_run_ended(conn, item)?)
}

/// What `queue clear` removed and what it kept because a run, gate or merge is in flight for
/// it: the item is active and its own run hasn't ended, as `queue remove` judges it. Finished
/// (merged or closed) items are history: a clear keeps them and doesn't list them.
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
/// flight are kept and reported. An item that starts meanwhile is kept too.
pub fn clear(
    conn: &Connection,
    config: &Config,
    repo: Option<&str>,
    dry_run: bool,
) -> Result<ClearReport> {
    let repo_id = match repo {
        Some(slug) => Some(find_repo(conn, config, slug)?.id),
        None => None,
    };
    let stores = Stores::on(conn)?;
    for _ in 0..REMOVE_TRIES {
        let mut rows = stores.open_rows(conn)?;
        rows.retain(|row| {
            !row.view.state.is_finished() && repo_id.as_ref().is_none_or(|r| row.view.repo_id == *r)
        });
        let mut to_remove = Vec::new();
        let mut kept = Vec::new();
        for row in &rows {
            if in_flight(conn, row)? {
                kept.push(row.view.clone());
            } else {
                to_remove.push(row);
            }
        }
        if dry_run || remove_rows(&stores, &to_remove, Utc::now())? {
            return Ok(ClearReport {
                dry_run,
                removed: to_remove.into_iter().map(|r| r.view.clone()).collect(),
                in_flight: kept,
            });
        }
    }
    Err(kept_changing())
}

/// Record a person's sign-off on a parked item: the item goes back to `approved`, and the
/// runner reruns `prepare-merge` (#4217), or `verify-and-merge` in a repo without the split, with
/// the sign-off. Refused unless the item is parked waiting for sign-off, and when that workflow
/// has no `sign_off` input (a `verify-and-merge` older than template 1.5.0): the rerun would fail
/// on the unknown input. The one path `queue approve` and `conductor_queue_approve` share.
///
/// Only for a `verify-and-merge` older than the `ask_sign_off` input (#3846); a newer one asks at
/// its own gate. `docs/queue.md` says when this can be removed.
///
/// An item its check held as not ready (#3872) is started anyway instead: its check becomes
/// `overridden`, it goes back to `pending` and its dependents are released. The returned item is
/// then `pending`, not `approved`. So is one settling after an edit during its check (#4220).
pub fn approve_item(conn: &Connection, config: &Config, spec: &str) -> Result<QueueItem> {
    let item = super::resolve_item(conn, spec)?;
    if matches!(
        park_kind(&item),
        Some(ParkKind::NotReady | ParkKind::Settling)
    ) {
        if !check::override_hold(conn, &item.id)? {
            return Err(ConductorError::InvalidInput(format!(
                "{} changed while it was being approved; check `conductor queue status`",
                item.label()
            )));
        }
        return get_item(conn, &item.id);
    }
    if item.state != QueueState::Parked || item.sign_off != Some(SignOff::Needed) {
        let reason = item.parked_reason.as_deref().unwrap_or("no reason given");
        let why = match park_kind(&item) {
            Some(ParkKind::Failed) => format!("it failed for another reason ({reason})"),
            Some(ParkKind::Waiting) => format!("it is held back by another item ({reason})"),
            Some(ParkKind::BeingFixed) => format!(
                "it failed ({reason}) and is marked as being fixed; retry it once it is fixed"
            ),
            Some(ParkKind::TransientRetry) => format!(
                "its merge failed on a transient GitHub error ({reason}), and the runner runs it \
                 again itself at {}; run `conductor queue retry {}` to run it now",
                item.transient_retry_local().unwrap_or_default(),
                item.label()
            ),
            Some(ParkKind::AlreadyFixed) => format!(
                "its run found it already fixed; run `conductor queue retry {} --close-as-fixed` \
                 to close it",
                item.label()
            ),
            Some(ParkKind::Held) => format!(
                "it is held for a person to merge its PR ({}); it leaves the queue when the PR \
                 merges or closes",
                hold_reason(&item).unwrap_or("no reason given")
            ),
            _ if check::awaits_check(&item) => {
                "it is waiting for its check that the ticket is ready".to_string()
            }
            _ => format!("it is {}, not waiting for a sign-off", item.state),
        };
        return Err(ConductorError::InvalidInput(format!(
            "{} can't be approved: {why}",
            item.label()
        )));
    }
    // A sign-off asked for during prepare is passed to `prepare-merge` (#4217).
    let workflow = if item.prepare_run_id.is_some() && item.merge_run_id.is_none() {
        runner::PREPARE_WORKFLOW
    } else {
        runner::MERGE_WORKFLOW
    };
    let def = item_workflow_def(conn, config, &item, workflow)?;
    if !def.inputs.iter().any(|i| i.name == "sign_off") {
        return Err(ConductorError::InvalidInput(format!(
            "{}'s {workflow} workflow has no `sign_off` input, so the queue can't pass the \
             sign-off to it: update it from the template (v1.5.0 or later), or approve the PR on \
             GitHub and run it by hand with confirm=true",
            item.repo_slug,
        )));
    }
    // Checked again on the stored item, so a runner moving the item meanwhile wins.
    let approved = Stores::on(conn)?.update_view(conn, &item.id, Utc::now(), |now| {
        if now.state != QueueState::Parked || now.sign_off != Some(SignOff::Needed) {
            return Ok(false);
        }
        now.state = QueueState::Approved;
        now.sign_off = Some(SignOff::Given);
        clear_park(now);
        Ok(true)
    })?;
    if !approved {
        return Err(ConductorError::InvalidInput(format!(
            "{} changed while it was being approved; check `conductor queue status`",
            item.label()
        )));
    }
    // Its dependents were parked behind the sign-off; they wait on the merge now.
    parking::reconcile_parked(conn)?;
    get_item(conn, &item.id)
}

#[cfg(test)]
mod tests {
    use crate::test_helpers::queue_fixture::check;
    use chrono::Duration;
    use runkon_queue::{ClaimOutcome, Claimant};

    use super::*;
    use crate::queue::hold::ItemHold;
    use crate::queue::{edit_item, insert_item, list_items, set_state, ItemCheck};
    use crate::test_helpers::{create_test_conn, insert_test_wf_run};

    /// The runner claims the item at `at`, for an hour.
    fn claim_at(conn: &Connection, item_id: &str, at: DateTime<Utc>) {
        let claimed = Stores::on(conn)
            .unwrap()
            .queue
            .claim(
                &item_id.parse().unwrap(),
                &Claimant::agent("runner"),
                Duration::hours(1),
                at,
            )
            .unwrap();
        assert!(
            matches!(claimed.outcome, ClaimOutcome::Granted(_)),
            "{claimed:?}"
        );
    }

    fn claim(conn: &Connection, item_id: &str) {
        claim_at(conn, item_id, Utc::now());
    }

    fn is_claimed(conn: &Connection, item_id: &str) -> bool {
        let row = Stores::on(conn).unwrap().row(conn, item_id).unwrap();
        row.unwrap().item.has_live_claim(Utc::now())
    }

    /// The item runs `run`, a ticket run with `status`.
    fn run_item(conn: &Connection, item_id: &str, run: &str, status: &str) {
        insert_test_wf_run(conn, run, "ticket-to-pr", status, None);
        edit_item(conn, item_id, |item| {
            item.state = QueueState::Running;
            item.workflow_run_id = Some(run.to_string());
        })
        .unwrap();
    }

    fn set_check(conn: &Connection, item_id: &str, state: CheckState, run_id: Option<&str>) {
        edit_item(conn, item_id, |item| {
            item.check = Some(ItemCheck {
                run_id: run_id.map(str::to_string),
                ..check(state)
            });
        })
        .unwrap();
    }

    fn refusal(conn: &Connection, item_id: &str) -> String {
        let err = remove_item(conn, item_id).unwrap_err().to_string();
        assert_eq!(list_items(conn).unwrap().len(), 1, "{err}");
        err
    }

    /// The tickets' numbers, in queue order.
    fn order(conn: &Connection) -> Vec<String> {
        list_items(conn)
            .unwrap()
            .into_iter()
            .map(|i| i.ticket_source_id)
            .collect()
    }

    #[test]
    fn an_item_the_runner_is_starting_is_in_flight() {
        for state in [QueueState::Pending, QueueState::Ready] {
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            set_state(&conn, &id, state, None).unwrap();
            claim(&conn, &id);

            let err = refusal(&conn, &id);
            assert!(err.contains("is being started"), "{state}: {err}");
            let report = clear(&conn, &Config::default(), None, false).unwrap();
            assert!(report.removed.is_empty(), "{state}");
            assert_eq!(report.in_flight.len(), 1, "{state}");
            assert!(is_claimed(&conn, &id), "{state}");
        }
    }

    #[test]
    fn a_claim_that_ran_out_keeps_nothing() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        claim_at(&conn, &id, Utc::now() - Duration::hours(2));
        remove_item(&conn, &id).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn an_approved_item_is_in_flight_unless_its_merge_is_held() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        set_state(&conn, &id, QueueState::Approved, None).unwrap();
        let err = refusal(&conn, &id);
        assert!(err.contains("is approved; cancel its run"), "{err}");

        edit_item(&conn, &id, |item| {
            item.hold = Some(ItemHold {
                item_id: "other".into(),
                ticket_id: "other".into(),
            });
        })
        .unwrap();
        // The runner took it just before the hold.
        claim(&conn, &id);
        refusal(&conn, &id);
        claim_is_given_up(&conn, &id);
        remove_item(&conn, &id).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    /// The runner ends its claim on the item.
    fn claim_is_given_up(conn: &Connection, item_id: &str) {
        let stores = Stores::on(conn).unwrap();
        let row = stores.row(conn, item_id).unwrap().unwrap();
        let _ended = stores
            .queue
            .end_claim(
                row.item.claim.as_ref().unwrap(),
                ClaimEnd::Succeeded,
                Utc::now(),
            )
            .unwrap();
    }

    #[test]
    fn an_item_whose_run_lost_its_engine_is_left_to_the_runner() {
        let lease = |ago: i64| (Utc::now() - Duration::minutes(ago)).to_rfc3339();
        // Right after the machine woke, a lease that ran out proves nothing yet.
        let expired_is_dead = ExpiredLeases::from_system() == ExpiredLeases::Trusted;
        for (status, owner, lease_until, died) in [
            ("needs_resume", None, None, true),
            ("running", Some("engine"), Some(lease(60)), expired_is_dead),
            ("waiting", Some("engine"), Some(lease(60)), expired_is_dead),
            ("running", Some("engine"), Some(lease(-60)), false),
            ("running", None, Some(lease(60)), false),
            ("running", None, None, false),
        ] {
            let case = format!("{status} {owner:?} {lease_until:?}");
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            run_item(&conn, &id, "run1", status);
            conn.execute(
                "UPDATE workflow_runs SET owner_token = ?1, lease_until = ?2 WHERE id = 'run1'",
                rusqlite::params![owner, lease_until],
            )
            .unwrap();

            let err = refusal(&conn, &id);
            assert_eq!(err.contains("its run's engine died"), died, "{case}: {err}");
            assert_eq!(err.contains("start the queue runner"), died, "{case}");
            assert!(err.contains("is running"), "{case}: {err}");
            let report = clear(&conn, &Config::default(), None, true).unwrap();
            assert_eq!(report.in_flight.len(), 1, "{case}");
        }
    }

    /// The runner keeps its claim on an item whose run ended until its next poll, and when it
    /// stopped meanwhile, until the lease runs out.
    #[test]
    fn a_claim_left_over_from_an_ended_run_does_not_keep_the_item() {
        for status in ["completed", "failed", "cancelled", "stopped"] {
            let conn = create_test_conn();
            let id = insert_item(&conn, "r1", "1");
            run_item(&conn, &id, "run1", status);
            claim(&conn, &id);
            assert_eq!(remove_item(&conn, &id).unwrap().id, id, "{status}");
            assert!(list_items(&conn).unwrap().is_empty(), "{status}");
        }

        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        run_item(&conn, &id, "run1", "cancelled");
        claim(&conn, &id);
        insert_item(&conn, "r1", "2");
        let report = clear(&conn, &Config::default(), None, false).unwrap();
        assert_eq!(report.removed.len(), 2);
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn an_item_whose_ticket_is_being_checked_can_be_removed() {
        let conn = create_test_conn();
        let id = insert_item(&conn, "r1", "1");
        set_check(&conn, &id, CheckState::Checking, Some("check1"));
        claim(&conn, &id);
        remove_item(&conn, &id).unwrap();
        assert!(list_items(&conn).unwrap().is_empty());
    }

    #[test]
    fn items_are_removed_all_or_none() {
        let conn = create_test_conn();
        let ended = insert_item(&conn, "r1", "1");
        run_item(&conn, &ended, "run1", "completed");
        claim(&conn, &ended);
        let idle = insert_item(&conn, "r1", "2");
        let starting = insert_item(&conn, "r1", "3");
        claim(&conn, &starting);

        let all = [ended.clone(), idle.clone(), starting.clone()];
        let err = remove_items(&conn, &all).unwrap_err().to_string();
        assert!(err.contains("#3 is being started"), "{err}");
        assert_eq!(order(&conn), ["1", "2", "3"]);
        // Nor did it touch the claim of an item it could have removed.
        assert!(is_claimed(&conn, &ended));

        let removed = remove_items(&conn, &[idle.clone(), ended.clone(), idle]).unwrap();
        let removed: Vec<&str> = removed
            .iter()
            .map(|i| i.ticket_source_id.as_str())
            .collect();
        assert_eq!(removed, ["2", "1"]);
        assert_eq!(order(&conn), ["3"]);
    }

    /// What was decided about an item holds only for the item as it was read.
    #[test]
    fn an_item_that_changed_since_it_was_read_keeps_the_others() {
        let conn = create_test_conn();
        let one = insert_item(&conn, "r1", "1");
        let two = insert_item(&conn, "r1", "2");
        let stores = Stores::on(&conn).unwrap();

        let rows = stores.rows(&conn).unwrap();
        let rows: Vec<&Row> = rows.iter().collect();
        set_state(&conn, &two, QueueState::Running, None).unwrap();
        assert!(!remove_rows(&stores, &rows, Utc::now()).unwrap());
        assert_eq!(order(&conn), ["1", "2"]);

        // A claim taken since isn't the one that was read, so it isn't ended.
        let rows = stores.rows(&conn).unwrap();
        let rows: Vec<&Row> = rows.iter().collect();
        claim(&conn, &one);
        assert!(!remove_rows(&stores, &rows, Utc::now()).unwrap());
        assert_eq!(order(&conn), ["1", "2"]);
        assert!(is_claimed(&conn, &one));
    }

    #[test]
    fn a_move_to_first_stays_behind_an_item_the_runner_is_starting() {
        let conn = create_test_conn();
        let starting = insert_item(&conn, "r1", "1");
        insert_item(&conn, "r1", "2");
        let last = insert_item(&conn, "r1", "3");
        claim(&conn, &starting);
        move_items_to(&conn, &[last], &QueuePlace::First).unwrap();
        assert_eq!(order(&conn), ["1", "3", "2"]);
        assert!(is_claimed(&conn, &starting));
    }

    #[test]
    fn a_move_to_first_goes_ahead_of_an_item_whose_ticket_is_only_being_checked() {
        let conn = create_test_conn();
        let checked = insert_item(&conn, "r1", "1");
        let last = insert_item(&conn, "r1", "2");
        set_check(&conn, &checked, CheckState::Due, None);
        claim(&conn, &checked);
        move_items_to(&conn, &[last], &QueuePlace::First).unwrap();
        assert_eq!(order(&conn), ["2", "1"]);
    }

    #[test]
    fn a_move_names_at_least_one_item_and_only_queued_ones() {
        let conn = create_test_conn();
        insert_item(&conn, "r1", "1");
        insert_item(&conn, "r1", "2");
        let err = move_items_to(&conn, &[], &QueuePlace::Last).unwrap_err();
        assert!(err.to_string().contains("at least one"), "{err}");
        for unknown in [crate::new_id(), "no-id".to_string()] {
            let err = move_items_to(&conn, &[unknown], &QueuePlace::First).unwrap_err();
            assert!(err.to_string().contains("not found"), "{err}");
        }
        assert_eq!(order(&conn), ["1", "2"]);
    }
}
