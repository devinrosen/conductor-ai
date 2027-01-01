//! The counts `conductor statusline` shows (#4012): what needs a person, what runs, and the
//! queue's size and state, across all repos; and, when conductor is idle, why (#4044).
//!
//! Everything is read from the database, each part at one moment, so a count can be one poll ahead
//! of another. Unlike the lists they come from, a read that fails is an error: a status line shows
//! nothing rather than a count that is too low.

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::Result;
use crate::idle::{read_idle_with, IdleReason};
use crate::needs_you::open_request_kinds;
use crate::queue::runner::runner_status_with;
use crate::queue::{list_live_items, QueueState, RunnerStatus};
use crate::waits::{admission_hold, PersonRequestGroup};
use crate::workflow::count_running_root_runs;

/// What a status line shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatuslineCounts {
    /// Open person requests in [`PersonRequestGroup::Decide`].
    pub decide: usize,
    /// Open person requests in [`PersonRequestGroup::Answer`].
    pub answer: usize,
    /// Open person requests in [`PersonRequestGroup::Fix`].
    pub fix: usize,
    /// Top-level workflow runs that are running now.
    pub running: u32,
    /// The queue, `None` when no item is unfinished.
    pub queue: Option<QueueCounts>,
    /// Why conductor is idle, in its idle spell; `None` while busy, and when there is nothing to
    /// do with an empty queue (the line has nothing to say then). Missing in a cache file written
    /// before it was added.
    #[serde(default)]
    pub idle: Option<IdleWord>,
}

/// Conductor's idle spell in short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleWord {
    pub reason: IdleReason,
    /// For `usage_limit`: when the usage window resets (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// The milestone queue in short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueCounts {
    /// The unfinished items, parked ones included.
    pub items: usize,
    /// The parked and failed items.
    pub parked: usize,
    /// What the runner is doing.
    pub runner: RunnerWord,
}

/// The queue runner's state in one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerWord {
    /// No live runner.
    Stopped,
    /// The queue is paused (`conductor queue pause`).
    Paused,
    /// The usage limit holds new runs.
    Held,
    /// The runner is up and may start work.
    Running,
}

impl RunnerWord {
    /// The word a status line shows.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Paused => "paused",
            Self::Held => "held",
            Self::Running => "running",
        }
    }

    /// The word for `runner` at `now`. When several apply, the first of stopped, paused and held.
    fn of(runner: &RunnerStatus, now: DateTime<Utc>) -> Self {
        if !runner.running {
            Self::Stopped
        } else if runner.pause.is_some() {
            Self::Paused
        } else if admission_hold(runner.admission_hold_until.as_deref(), now).is_some() {
            Self::Held
        } else {
            Self::Running
        }
    }
}

/// Read the counts now. Reads the database only, and fails when any part can't be read.
pub fn read_counts(conn: &Connection, config: &Config) -> Result<StatuslineCounts> {
    read_counts_at(
        conn,
        config,
        Utc::now(),
        &crate::process_utils::pid_is_alive,
    )
}

/// [`read_counts`] at `now`, with `alive` deciding whether the runner's PID is a live process.
fn read_counts_at(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<StatuslineCounts> {
    let queue = queue_counts(conn, now, alive)?;
    let mut counts = StatuslineCounts {
        running: count_running_root_runs(conn)?,
        idle: idle_word(conn, config, now, alive, queue.is_none())?,
        queue,
        ..StatuslineCounts::default()
    };
    for kind in open_request_kinds(conn, config, now)? {
        match kind.group() {
            PersonRequestGroup::Decide => counts.decide += 1,
            PersonRequestGroup::Answer => counts.answer += 1,
            PersonRequestGroup::Fix => counts.fix += 1,
        }
    }
    Ok(counts)
}

/// The idle reason, from the spell the pollers keep, else, with none polling, from the live state
/// ([`read_idle_with`]'s fallback). `None` while busy, and for nothing to do with an empty queue.
fn idle_word(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
    queue_empty: bool,
) -> Result<Option<IdleWord>> {
    let status = read_idle_with(conn, config, now, true, alive)?;
    let Some(reason) = status.reason.filter(|_| status.idle) else {
        return Ok(None);
    };
    if reason == IdleReason::NothingToDo && queue_empty {
        return Ok(None);
    }
    let resets_at = status
        .details
        .and_then(|mut details| details.remove("resets_at"));
    Ok(Some(IdleWord { reason, resets_at }))
}

fn queue_counts(
    conn: &Connection,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Option<QueueCounts>> {
    let items = list_live_items(conn)?;
    if items.is_empty() {
        return Ok(None);
    }
    let runner = runner_status_with(conn, now, alive)?;
    Ok(Some(QueueCounts {
        items: items.len(),
        parked: items
            .iter()
            .filter(|i| matches!(i.state, QueueState::Parked | QueueState::Failed))
            .count(),
        runner: RunnerWord::of(&runner, now),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentManager;
    use crate::queue::{self, ParkedFrom, PauseRequest};
    use crate::test_helpers::{
        insert_test_agent_run, make_ticket, set_test_wf_run_times, setup_db, t0,
    };
    use crate::tickets::TicketSyncer;
    use crate::waits::test_support::{gate, run};

    const RUNNER_PID: u32 = 4242;

    fn counts(conn: &Connection) -> StatuslineCounts {
        read_counts_at(conn, &Config::default(), t0(), &|pid| pid == RUNNER_PID).unwrap()
    }

    fn word(conn: &Connection) -> RunnerWord {
        counts(conn).queue.expect("the queue has an item").runner
    }

    /// Queue a new ticket `n` in `state`; returns the item's id.
    fn item(conn: &Connection, n: &str, state: QueueState) -> String {
        let syncer = TicketSyncer::new(conn);
        syncer
            .upsert_tickets("r1", &[make_ticket(n, "queued")])
            .unwrap();
        let ticket = syncer.get_by_source_id("r1", n).unwrap();
        let repo = queue::find_repo(conn, &Config::default(), "test-repo").unwrap();
        queue::add_items(conn, &repo, &[ticket], "main", "ticket-to-pr").unwrap();
        let id = queue::resolve_item(conn, &format!("test-repo#{n}"))
            .unwrap()
            .id;
        queue::edit_item(conn, &id, |item| item.state = state).unwrap();
        id
    }

    /// A runner that heartbeated at [`t0`], with process `pid`.
    fn runner(conn: &Connection, pid: u32) {
        queue::seed_runner(conn, pid, "test", chrono::Duration::hours(1));
    }

    fn hold(conn: &Connection, until: DateTime<Utc>) {
        queue::seed_usage_hold(conn, until, "the window is full");
    }

    fn pause(conn: &Connection) {
        queue::pause_queue(conn, &PauseRequest::default(), t0()).unwrap();
    }

    #[test]
    fn an_empty_database_counts_nothing() {
        let conn = setup_db();
        assert_eq!(counts(&conn), StatuslineCounts::default());
        assert_eq!(
            read_counts(&conn, &Config::default()).unwrap(),
            StatuslineCounts::default()
        );
    }

    #[test]
    fn requests_are_counted_by_group() {
        let conn = setup_db();
        for id in ["g1", "g2"] {
            run(&conn, id, "my-flow", "waiting", None);
            gate(
                &conn,
                &format!("{id}-gate"),
                id,
                "human_approval",
                "waiting",
            );
        }
        insert_test_agent_run(&conn, "a1", "w1");
        AgentManager::new(&conn)
            .request_feedback("a1", "Which base?", None)
            .unwrap();
        let failed = item(&conn, "8", QueueState::Pending);
        queue::park_item(&conn, &failed, "boom", ParkedFrom::Run, None, None, None).unwrap();

        let got = counts(&conn);
        assert_eq!((got.decide, got.answer, got.fix), (2, 1, 1));

        // A run that failed outside the queue (#4637) is one to fix.
        run(&conn, "release", "release", "failed", None);
        let ended = t0().to_rfc3339();
        set_test_wf_run_times(&conn, "release", &ended, Some(&ended));
        let got = counts(&conn);
        assert_eq!((got.decide, got.answer, got.fix), (2, 1, 2));
        // The runs wait at their gates: none of them is running.
        assert_eq!(got.running, 0);
    }

    #[test]
    fn only_running_top_level_runs_count_as_running() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "review-pr", "running", Some("root"));
        run(&conn, "waiting", "ticket-to-pr", "waiting", None);
        run(&conn, "done", "ticket-to-pr", "completed", None);
        run(&conn, "smoke", "ticket-to-pr", "running", None);
        conn.execute(
            "UPDATE workflow_runs SET dry_run = 1 WHERE id = 'smoke'",
            [],
        )
        .unwrap();
        assert_eq!(counts(&conn).running, 1);
    }

    #[test]
    fn the_queue_counts_unfinished_items_and_parked_ones_among_them() {
        let conn = setup_db();
        item(&conn, "1", QueueState::Merged);
        item(&conn, "2", QueueState::Closed);
        runner(&conn, RUNNER_PID);
        assert_eq!(counts(&conn).queue, None, "only finished items");

        item(&conn, "4", QueueState::Pending);
        item(&conn, "5", QueueState::Running);
        item(&conn, "6", QueueState::Parked);
        item(&conn, "7", QueueState::Parked);
        assert_eq!(
            counts(&conn).queue,
            Some(QueueCounts {
                items: 4,
                parked: 2,
                runner: RunnerWord::Running,
            })
        );
    }

    #[test]
    fn the_runner_word_is_the_first_that_applies() {
        let conn = setup_db();
        item(&conn, "1", QueueState::Pending);
        assert_eq!(word(&conn), RunnerWord::Stopped, "no runner yet");

        runner(&conn, RUNNER_PID);
        assert_eq!(word(&conn), RunnerWord::Running);

        hold(&conn, t0() - chrono::Duration::hours(1));
        assert_eq!(word(&conn), RunnerWord::Running, "the hold has passed");
        hold(&conn, t0() + chrono::Duration::hours(1));
        assert_eq!(word(&conn), RunnerWord::Held);

        pause(&conn);
        assert_eq!(word(&conn), RunnerWord::Paused, "paused before held");

        runner(&conn, 1);
        assert_eq!(word(&conn), RunnerWord::Stopped, "stopped before paused");
    }

    fn idle(conn: &Connection) -> Option<IdleWord> {
        counts(conn).idle
    }

    #[test]
    fn the_idle_reason_is_counted_when_idle() {
        let conn = setup_db();
        assert_eq!(
            idle(&conn),
            None,
            "nothing to do with an empty queue says nothing"
        );

        let failed = item(&conn, "8", QueueState::Pending);
        queue::park_item(&conn, &failed, "boom", ParkedFrom::Run, None, None, None).unwrap();
        assert_eq!(
            idle(&conn),
            Some(IdleWord {
                reason: IdleReason::NeedsYou,
                resets_at: None
            })
        );

        // A run that runs: busy.
        run(&conn, "root", "ticket-to-pr", "running", None);
        assert_eq!(idle(&conn), None);
    }

    #[test]
    fn a_usage_limit_gives_its_reset() {
        let conn = setup_db();
        item(&conn, "1", QueueState::Pending);
        runner(&conn, RUNNER_PID);
        let until = t0() + chrono::Duration::hours(1);
        hold(&conn, until);
        assert_eq!(
            idle(&conn),
            Some(IdleWord {
                reason: IdleReason::UsageLimit,
                resets_at: Some(until.to_rfc3339())
            })
        );
    }

    #[test]
    fn a_cache_written_before_idle_still_reads() {
        let old = r#"{"decide":1,"answer":0,"fix":0,"running":2,"queue":null}"#;
        let got: StatuslineCounts = serde_json::from_str(old).unwrap();
        assert_eq!(got.idle, None);
        assert_eq!(got.running, 2);
    }

    #[test]
    fn a_part_that_cannot_be_read_is_an_error() {
        let conn = setup_db();
        conn.execute_batch("DROP TABLE feedback_requests").unwrap();
        assert!(read_counts(&conn, &Config::default()).is_err());
    }
}
