//! Who watches the queue (#4473): one row of `queue_watches` (migration 119) for each `queue wait`,
//! from the CLI or the MCP, with who started it, its process, the repos it covers, the items its
//! `--ignore` named, and when it returned. All SQL on the table is here.
//!
//! [`super::hands`] reads the agents' rows to tell whether a request is in an agent's hands. A
//! person's wait is recorded too, and never counts as an agent watching.
//!
//! A record that fails is logged, and the wait goes on: it is only what the notices are told from.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{named_params, Connection};

use crate::db::query_collect;
use crate::error::Result;
use crate::queue::Actor;
use crate::waits::parse_since;

/// A returned wait is kept this long, then pruned.
const KEEP_RETURNED_HOURS: i64 = 24;
/// A wait that never returned (its process died) is kept this long, then pruned.
const KEEP_UNRETURNED_DAYS: i64 = 7;

/// One `queue wait`, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueWatch {
    pub id: String,
    pub started_at: DateTime<Utc>,
    /// Who started it.
    pub actor: Actor,
    /// The process that waits.
    pub pid: u32,
    /// The repos it covers; empty for every repo.
    pub repo_ids: Vec<String>,
    /// The items its `--ignore` named.
    pub ignored_item_ids: Vec<String>,
    /// When it returned; `None` while it runs, or when its process died first.
    pub returned_at: Option<DateTime<Utc>>,
    /// Whether its process is alive, when it hasn't returned. The loader asks.
    pub alive: bool,
}

impl QueueWatch {
    /// Whether it covers the repo `repo_id`.
    pub fn covers(&self, repo_id: &str) -> bool {
        self.repo_ids.is_empty() || self.repo_ids.iter().any(|r| r == repo_id)
    }

    /// Whether it watches at `now`: it runs in a live process, or it returned less than
    /// `minutes` ago, while the session works on what it reported. A person's never does.
    pub fn watches_at(&self, now: DateTime<Utc>, minutes: u32) -> bool {
        if self.actor != Actor::Agent {
            return false;
        }
        match self.returned_at {
            None => self.alive,
            Some(returned) => now < returned + Duration::minutes(i64::from(minutes)),
        }
    }

    /// Whether it watched at some time from `since` to `now`: it started before `now` and hadn't
    /// returned by `since`. A person's never did.
    pub fn watched_during(&self, since: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        self.actor == Actor::Agent
            && self.started_at <= now
            && self.returned_at.is_none_or(|returned| returned >= since)
    }
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Record a wait that starts at `now`, and prune the old ones. Returns its ID.
pub fn start(
    conn: &Connection,
    actor: Actor,
    pid: u32,
    repo_ids: &[String],
    ignored_item_ids: &[String],
    now: DateTime<Utc>,
) -> Result<String> {
    conn.execute(
        "DELETE FROM queue_watches WHERE returned_at < :returned OR \
         (returned_at IS NULL AND started_at < :started)",
        named_params! {
            ":returned": rfc3339(now - Duration::hours(KEEP_RETURNED_HOURS)),
            ":started": rfc3339(now - Duration::days(KEEP_UNRETURNED_DAYS)),
        },
    )?;
    let id = crate::new_id();
    conn.execute(
        "INSERT INTO queue_watches (id, started_at, actor, pid, repo_ids, ignored_item_ids) \
         VALUES (:id, :started_at, :actor, :pid, :repo_ids, :ignored)",
        named_params! {
            ":id": id,
            ":started_at": rfc3339(now),
            ":actor": actor.name(),
            ":pid": i64::from(pid),
            ":repo_ids": serde_json::to_string(repo_ids).unwrap_or_else(|_| "[]".into()),
            ":ignored": serde_json::to_string(ignored_item_ids).unwrap_or_else(|_| "[]".into()),
        },
    )?;
    Ok(id)
}

/// Record that the wait `id` returned at `now` with `outcome`.
pub fn finish(conn: &Connection, id: &str, outcome: &str, now: DateTime<Utc>) -> Result<()> {
    conn.execute(
        "UPDATE queue_watches SET returned_at = :at, outcome = :outcome \
         WHERE id = :id AND returned_at IS NULL",
        named_params! { ":id": id, ":at": rfc3339(now), ":outcome": outcome },
    )?;
    Ok(())
}

/// The agents' waits that may count at `now`: those that run, and those that returned in the
/// kept time, newest first. `alive` decides whether the process of one that runs is alive.
pub fn agent_watches(
    conn: &Connection,
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Vec<QueueWatch>> {
    let rows = query_collect(
        conn,
        "SELECT id, started_at, actor, pid, repo_ids, ignored_item_ids, returned_at \
         FROM queue_watches \
         WHERE actor = 'agent' AND (returned_at IS NULL OR returned_at >= :since) \
         ORDER BY started_at DESC",
        named_params! { ":since": rfc3339(now - Duration::hours(KEEP_RETURNED_HOURS)) },
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        },
    )?;
    let mut watches = Vec::new();
    for (id, started_at, actor, pid, repo_ids, ignored, returned_at) in rows {
        let Some(started_at) = parse_since(&started_at) else {
            tracing::warn!(id, "queue: a recorded wait's start can't be read; skipped");
            continue;
        };
        let actor = actor.parse().unwrap_or(Actor::Person);
        let pid = u32::try_from(pid).unwrap_or(0);
        let returned_at = returned_at.as_deref().and_then(parse_since);
        watches.push(QueueWatch {
            id,
            started_at,
            actor,
            pid,
            repo_ids: serde_json::from_str(&repo_ids).unwrap_or_default(),
            ignored_item_ids: serde_json::from_str(&ignored).unwrap_or_default(),
            alive: returned_at.is_none() && pid != 0 && alive(pid),
            returned_at,
        });
    }
    Ok(watches)
}

/// Sets `returned_at` on the wait it holds when dropped, on every return of the wait, an error
/// included. A wait that couldn't be recorded holds none.
pub(crate) struct WatchGuard<'a> {
    conn: &'a Connection,
    id: Option<String>,
    /// What the wait returned, once it is known: `error` until then.
    pub(crate) outcome: String,
    clock: &'a dyn Fn() -> DateTime<Utc>,
}

impl<'a> WatchGuard<'a> {
    /// Record a wait by `actor` in this process, covering `repo_ids` and ignoring
    /// `ignored_item_ids`. A record that fails is logged.
    pub(crate) fn start(
        conn: &'a Connection,
        actor: Actor,
        repo_ids: &[String],
        ignored_item_ids: &[String],
        clock: &'a dyn Fn() -> DateTime<Utc>,
    ) -> Self {
        let id = match start(
            conn,
            actor,
            std::process::id(),
            repo_ids,
            ignored_item_ids,
            clock(),
        ) {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!("queue: recording the wait failed: {e}");
                None
            }
        };
        WatchGuard {
            conn,
            id,
            outcome: "error".to_string(),
            clock,
        }
    }
}

impl Drop for WatchGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            if let Err(e) = finish(self.conn, id, &self.outcome, (self.clock)()) {
                tracing::warn!(id, "queue: recording the wait's return failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_conn, t0};

    fn at(minutes: i64) -> DateTime<Utc> {
        t0() + Duration::minutes(minutes)
    }

    #[test]
    fn a_wait_is_recorded_until_it_returns_and_only_an_agents_counts() {
        let conn = create_test_conn();
        let agent = start(
            &conn,
            Actor::Agent,
            42,
            &["r1".into()],
            &["i1".into()],
            at(0),
        )
        .unwrap();
        let person = start(&conn, Actor::Person, 43, &[], &[], at(0)).unwrap();
        let watches = agent_watches(&conn, at(1), &|_| true).unwrap();
        assert_eq!(watches.len(), 1, "only the agent's");
        let w = &watches[0];
        assert_eq!(w.id, agent);
        assert_eq!((w.pid, w.alive), (42, true));
        assert_eq!(w.repo_ids, ["r1"]);
        assert_eq!(w.ignored_item_ids, ["i1"]);
        assert!(w.covers("r1") && !w.covers("r2"));
        assert!(w.watches_at(at(1), 15));

        finish(&conn, &agent, "gate", at(5)).unwrap();
        finish(&conn, &person, "gate", at(5)).unwrap();
        let w = &agent_watches(&conn, at(6), &|_| true).unwrap()[0];
        assert_eq!(w.returned_at, Some(at(5)));
        assert!(w.watches_at(at(19), 15));
        assert!(!w.watches_at(at(20), 15));
        // A returned wait is pruned a day later, when another starts.
        start(&conn, Actor::Agent, 44, &[], &[], at(60 * 25)).unwrap();
        let ids: Vec<String> = agent_watches(&conn, at(60 * 25), &|_| true)
            .unwrap()
            .into_iter()
            .map(|w| w.id)
            .collect();
        assert!(!ids.contains(&agent), "{ids:?}");
    }

    #[test]
    fn a_wait_whose_process_died_doesnt_watch() {
        let conn = create_test_conn();
        start(&conn, Actor::Agent, 42, &[], &[], at(0)).unwrap();
        let w = &agent_watches(&conn, at(1), &|_| false).unwrap()[0];
        assert!(!w.alive);
        assert!(!w.watches_at(at(1), 15));
    }

    #[test]
    fn the_guard_records_the_return_also_on_an_error() {
        let conn = create_test_conn();
        let clock = || at(3);
        {
            let _guard = WatchGuard::start(&conn, Actor::Agent, &[], &[], &clock);
        }
        let (returned, outcome): (Option<String>, Option<String>) = conn
            .query_row("SELECT returned_at, outcome FROM queue_watches", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(returned.is_some());
        assert_eq!(outcome.as_deref(), Some("error"));
    }
}
