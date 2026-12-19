//! The queue as conductor kept it up to 0.34: `queue_items`, `queue_runner` and `ticket_checks`.
//!
//! Only [`migrate_queue_to_runkon`](super::runkon::migrate_queue_to_runkon) reads them, once, at
//! the first start of a build that keeps the queue in runkon-queue's tables. Nothing writes them
//! after that. They stay through 0.35 as a record of the queue at the switch.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};

use super::after::{BeingFixed, RetryAfter};
use super::check::{CheckState, ItemCheck, StoredVerdict};
use super::hold::ItemHold;
use super::pause::QueuePause;
use super::{AlreadyFixed, QueueItem};
use crate::db::query_collect;
use crate::error::Result;
use crate::process_utils;
use crate::usage::parse_time;

/// Seconds without a heartbeat after which a 0.34 runner may be dead. Its own limit was three
/// polls, and at least a minute.
const RUNNER_STALE_SECS: i64 = 600;

const ITEM_SELECT: &str = "SELECT q.id, q.repo_id, r.slug AS repo_slug, q.ticket_id, \
     t.source_id AS ticket_source_id, t.title AS ticket_title, t.url AS ticket_url, \
     q.base_branch, q.workflow, q.position, q.state, q.workflow_run_id, q.worktree_id, \
     q.pr_number, q.parked_reason, q.created_at, q.updated_at, q.merge_run_id, q.sign_off, \
     q.parked_from, q.parked_on, q.resume_from_step, q.already_fixed, q.after_item_id, \
     q.after_ticket_id, q.after_action, q.fixing_note, q.fixing_since, q.fixing_until, \
     q.check_state, q.check_run_id, q.check_note, q.check_fingerprint, \
     q.hold_item_id, q.hold_ticket_id, q.hold_ended, \
     tc.verdict AS check_verdict, tc.questions AS check_questions, \
     tc.checked_at AS check_checked_at \
     FROM queue_items q \
     JOIN repos r ON r.id = q.repo_id \
     JOIN tickets t ON t.id = q.ticket_id \
     LEFT JOIN ticket_checks tc ON tc.ticket_id = q.ticket_id";

fn row_to_item(row: &rusqlite::Row) -> rusqlite::Result<QueueItem> {
    Ok(QueueItem {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        repo_slug: row.get("repo_slug")?,
        ticket_id: row.get("ticket_id")?,
        ticket_source_id: row.get("ticket_source_id")?,
        ticket_title: row.get("ticket_title")?,
        ticket_url: row.get("ticket_url")?,
        base_branch: row.get("base_branch")?,
        workflow: row.get("workflow")?,
        position: row.get("position")?,
        state: row.get("state")?,
        workflow_run_id: row.get("workflow_run_id")?,
        worktree_id: row.get("worktree_id")?,
        pr_number: row.get("pr_number")?,
        parked_reason: row.get("parked_reason")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        merge_run_id: row.get("merge_run_id")?,
        sign_off: row.get("sign_off")?,
        parked_from: row.get("parked_from")?,
        parked_on: row.get("parked_on")?,
        resume_from_step: row.get("resume_from_step")?,
        already_fixed: parse_already_fixed(row.get("id")?, row.get("already_fixed")?),
        after: parse_after(
            row.get("id")?,
            row.get("after_item_id")?,
            row.get("after_ticket_id")?,
            row.get("after_action")?,
        ),
        being_fixed: parse_being_fixed(
            row.get("fixing_note")?,
            row.get("fixing_since")?,
            row.get("fixing_until")?,
        ),
        check: item_check(row)?,
        hold: parse_hold(row.get("hold_item_id")?, row.get("hold_ticket_id")?),
        hold_ended: row.get("hold_ended")?,
    })
}

/// The `already_fixed` column; JSON that doesn't parse is logged and read as `None`.
fn parse_already_fixed(id: String, json: Option<String>) -> Option<AlreadyFixed> {
    let json = json?;
    serde_json::from_str(&json)
        .map_err(|e| tracing::warn!("queue item {id}: unreadable already_fixed {json:?}: {e}"))
        .ok()
}

/// The `after_*` columns; an action that doesn't parse is logged and read as no wait.
fn parse_after(
    id: String,
    item_id: Option<String>,
    ticket_id: Option<String>,
    action: Option<String>,
) -> Option<RetryAfter> {
    let (item_id, ticket_id, action) = (item_id?, ticket_id?, action?);
    let action = action
        .parse()
        .map_err(|e| tracing::warn!("queue item {id}: unreadable after_action: {e}"))
        .ok()?;
    Some(RetryAfter {
        item_id,
        ticket_id,
        action,
    })
}

/// The `fixing_*` columns.
fn parse_being_fixed(
    note: Option<String>,
    since: Option<String>,
    until: Option<String>,
) -> Option<BeingFixed> {
    Some(BeingFixed {
        note: note?,
        since: since?,
        until: until?,
    })
}

/// The `hold_item_id` and `hold_ticket_id` columns.
fn parse_hold(item_id: Option<String>, ticket_id: Option<String>) -> Option<ItemHold> {
    Some(ItemHold {
        item_id: item_id?,
        ticket_id: ticket_id?,
    })
}

/// The check's columns of `ITEM_SELECT`, read into an [`ItemCheck`]. `None` when the item isn't
/// checked.
fn item_check(row: &rusqlite::Row) -> rusqlite::Result<Option<ItemCheck>> {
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

/// Every row of `queue_items`, in queue order.
pub(super) fn list_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    query_collect(
        conn,
        &format!("{ITEM_SELECT} ORDER BY q.position, q.id"),
        [],
        row_to_item,
    )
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

/// The `_conductor_meta` key the pause was stored under.
const PAUSE_KEY: &str = "queue_pause";

/// The pause in force at `now`. One that can't be read holds the queue, as it did in 0.34:
/// someone meant to hold it.
pub(super) fn read_pause(conn: &Connection, now: DateTime<Utc>) -> Result<Option<QueuePause>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = ?1",
            [PAUSE_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let pause = serde_json::from_str::<QueuePause>(&raw).unwrap_or_else(|e| {
        tracing::warn!("queue: the stored queue pause can't be read ({e}); holding the queue");
        QueuePause {
            reason: Some(
                "the stored pause can't be read; `conductor queue resume` clears it".to_string(),
            ),
            since: now.to_rfc3339(),
            until: None,
            let_merges_finish: false,
        }
    });
    let ended = pause
        .until
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|until| until <= now);
    Ok((!ended).then_some(pause))
}

/// The process ID of the 0.34 runner that is alive at `now`, if one is: its process runs, and
/// either its heartbeat is fresh or, after the machine slept, the process is still the one that
/// claimed the queue.
pub(crate) fn live_runner(conn: &Connection, now: DateTime<Utc>) -> Result<Option<u32>> {
    let row: Option<(Option<u32>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT pid, started_at, heartbeat_at FROM queue_runner WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((Some(pid), started_at, heartbeat)) = row else {
        return Ok(None);
    };
    if !process_utils::pid_is_alive(pid) {
        return Ok(None);
    }
    let fresh = heartbeat
        .as_deref()
        .and_then(parse_time)
        .is_some_and(|at| (now - at).num_seconds() < RUNNER_STALE_SECS);
    // Only macOS can say whether the process ID went to another process meanwhile.
    let same_process = cfg!(target_os = "macos")
        && started_at.is_some_and(|at| !process_utils::pid_was_recycled(pid, &at));
    Ok((fresh || same_process).then_some(pid))
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::test_helpers::{create_test_conn, old_queue};

    fn started_at(conn: &Connection, at: &str) {
        conn.execute("UPDATE queue_runner SET started_at = ?1", [at])
            .unwrap();
    }

    #[test]
    fn a_process_with_a_fresh_heartbeat_is_the_runner() {
        let conn = create_test_conn();
        let pid = std::process::id();
        assert_eq!(live_runner(&conn, Utc::now()).unwrap(), None);
        old_queue::set_runner(&conn, pid);
        started_at(&conn, "2020-01-01T00:00:00+00:00");
        assert_eq!(live_runner(&conn, Utc::now()).unwrap(), Some(pid));
    }

    #[test]
    fn a_runner_that_exited_is_not_live() {
        let conn = create_test_conn();
        old_queue::set_runner(&conn, std::process::id());
        conn.execute("UPDATE queue_runner SET pid = NULL", [])
            .unwrap();
        assert_eq!(live_runner(&conn, Utc::now()).unwrap(), None);
    }

    /// Its process ID went to another program after it died.
    #[test]
    fn an_old_heartbeat_of_another_process_is_not_the_runner() {
        let conn = create_test_conn();
        old_queue::set_runner(&conn, std::process::id());
        started_at(&conn, "2020-01-01T00:00:00+00:00");
        let later = Utc::now() + Duration::hours(8);
        assert_eq!(live_runner(&conn, later).unwrap(), None);
    }

    /// Right after the machine wakes every heartbeat is old.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_runner_that_slept_is_still_live() {
        let conn = create_test_conn();
        let pid = std::process::id();
        old_queue::set_runner(&conn, pid);
        let started = process_utils::process_started_at_rfc3339(pid).unwrap();
        started_at(&conn, &started);
        let later = Utc::now() + Duration::hours(8);
        assert_eq!(live_runner(&conn, later).unwrap(), Some(pid));
    }

    #[test]
    fn a_pause_that_cant_be_read_holds_the_queue() {
        let conn = create_test_conn();
        assert_eq!(read_pause(&conn, Utc::now()).unwrap(), None);
        conn.execute(
            "INSERT INTO _conductor_meta (key, value) VALUES (?1, 'not json')",
            [PAUSE_KEY],
        )
        .unwrap();
        let pause = read_pause(&conn, Utc::now()).unwrap().unwrap();
        assert!(pause.reason.unwrap().contains("can't be read"));
        assert!(pause.until.is_none() && !pause.let_merges_finish);
    }
}
