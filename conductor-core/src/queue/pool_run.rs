//! A pool place around one command (#4153): `conductor queue pool run <pool> -- <command>`.
//!
//! `[resources]` gives a place to a step. The same script can also run inside an agent step, in a
//! merge's acceptance check or in a terminal, and this takes the place there. The command's
//! process holds it as runkon's [`Holder::Process`], whether or not it runs inside a run, and it
//! stands in line with the queue's runs.
//!
//! - **Which places count as its own.** A command whose run tree has a place in the pool starts at
//!   once and takes none ([`PoolLine::try_start`]): the run itself, a run above it, or the queue
//!   item the tree works for. It knows its run from [`RUN_ID_ENV`]. A wrapped command inside a
//!   wrapped command knows the outer one's place from [`HOLDER_ENV`].
//! - **Leases.** The place lasts [`PLACE_LEASE`] and is renewed every [`RENEW_EVERY`]. While the
//!   command waits, each poll renews its place in line. A process that is killed loses both when
//!   the lease runs out.
//! - **A lost place.** When the machine slept past the lease, somebody else may have got the place.
//!   The command goes on, and its process stands in line again until it has one
//!   ([`PoolLine::keep`]). It never takes a place over the pool's size.
//!
//! The process itself (signals, exit codes, the child) is conductor-cli's. Every function here
//! takes the time, so that tests don't wait for leases.

use chrono::{DateTime, Duration, Utc};
use runkon_pool::{Fenced, Holder, Place, PoolKey, PoolStore as _};
use rusqlite::Connection;

use super::outside::{reap_unserved, OUTSIDE_PRIORITY};
use super::pause::{parse_length, LengthError};
use super::pools::{
    describe_holder, open_pools_of, queue_items_of_runs, run_label, ticket_name, HolderView,
};
use super::priority::{combine, stage_of, TableRanking};
use super::runkon::item::step_pool_problem;
use super::runkon::pool_store::RunPoolStore;
use super::runkon::run_loop::settled;
use super::step_pools::{ancestors, phase_run};
use super::store::Stores;
use crate::config::Config;
use crate::db::connection_db_path;
use crate::error::{ConductorError, Result};
use crate::needs_you::run_about;
use crate::process_utils::awake_for;
use crate::workflow::step_env::{RUN_ID_ENV, STEP_ENV};

/// How long the place, and the place in line, last without a renewal.
pub const PLACE_LEASE: Duration = Duration::seconds(60);
/// How often the place is renewed while the command runs.
pub const RENEW_EVERY: Duration = Duration::seconds(20);
/// How often a waiting command asks for its place.
pub const POLL_EVERY: Duration = Duration::seconds(5);
/// How long the command has to end after a signal before it is killed.
pub const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The ids of the processes whose places a command runs under, separated by commas: set for the
/// command, so that one it wraps for the same pool doesn't wait for it.
pub const HOLDER_ENV: &str = "CONDUCTOR_POOL_HOLDER";

/// The most characters of the command that a holder's label shows.
const LABEL_COMMAND_CHARS: usize = 80;

/// Where a command was started, by its environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The run whose step started it. `None` outside a run.
    pub run_id: Option<String>,
    /// The step of that run.
    pub step: Option<String>,
    /// The processes whose places it runs under ([`HOLDER_ENV`]).
    pub under: Vec<String>,
    pub pid: u32,
}

impl Caller {
    /// This process, as its environment has it.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        Self {
            run_id: var(RUN_ID_ENV),
            step: var(STEP_ENV),
            under: var(HOLDER_ENV)
                .map(|ids| ids.split(',').map(str::to_string).collect())
                .unwrap_or_default(),
            pid: std::process::id(),
        }
    }
}

/// The pool that `name`, as a person types it, names for a command. The queue's own pools are
/// refused.
pub fn check_pool_name(name: &str) -> Result<PoolKey> {
    match step_pool_problem(name, false) {
        Some(problem) => Err(ConductorError::InvalidInput(format!(
            "the pool {name:?} {problem}"
        ))),
        None => Ok(PoolKey::new(name)),
    }
}

/// A `--max-wait`: `30s`, `10m`, `2h` or `1d`, as `queue pool set --for` reads it.
pub fn parse_max_wait(length: &str) -> Result<Duration> {
    parse_length(length).map(Duration::seconds).map_err(|e| {
        ConductorError::InvalidInput(match e {
            LengthError::Unreadable => {
                format!("can't read --max-wait {length:?}; give it like 30s, 10m, 2h or 1d")
            }
            LengthError::NotPositive => "--max-wait must be more than zero".to_string(),
            LengthError::TooLong => {
                "--max-wait is at most 30 days; leave it out to wait as long as it takes"
                    .to_string()
            }
        })
    })
}

/// What a command that asked for its place does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// It starts, with a place of its own.
    HasPlace,
    /// It starts: its run tree, or the command it runs under, has the pool's place.
    RunsUnder,
    /// It stands in line.
    Waits,
}

/// What became of the place of a running command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// It has its place, or never needed one.
    Kept,
    /// Its place was given back meanwhile. It stands in line again.
    Lost,
    /// It lost its place earlier, and still stands in line.
    StillLost,
    /// It lost its place, and has one again.
    Regained,
}

/// A command's stand in the line of a pool, and then its place. Dropped, it leaves both.
pub struct PoolLine<'c> {
    conn: &'c Connection,
    config: &'c Config,
    store: RunPoolStore,
    pool: PoolKey,
    holder: Holder,
    priority: i64,
    /// The caller's run and the runs above it, the root last. Empty outside a run.
    tree: Vec<String>,
    under: Vec<String>,
    place: Option<Place>,
    /// It asked for a place and hasn't left since, so it has one or stands in line.
    asked: bool,
}

impl<'c> PoolLine<'c> {
    /// For `command`, which `caller` started. Asks for nothing yet.
    pub fn new(
        conn: &'c Connection,
        config: &'c Config,
        pool: PoolKey,
        caller: &Caller,
        command: &[String],
    ) -> Result<Self> {
        let db = connection_db_path(conn)
            .ok_or_else(|| ConductorError::InvalidInput("the pools need a database file".into()))?;
        // A run that doesn't exist has no ancestors either: the command is outside a run.
        let tree = match &caller.run_id {
            Some(run_id) => ancestors(conn, run_id)?,
            None => Vec::new(),
        };
        let label = label(conn, config, &tree, caller, command);
        Ok(Self {
            conn,
            config,
            store: RunPoolStore::open(&db, &config.queue)?,
            pool,
            holder: Holder::process(crate::new_id(), label),
            priority: priority(conn, config, &tree)?,
            tree,
            under: caller.under.clone(),
            place: None,
            asked: false,
        })
    }

    /// Ask for the place at `now`, and stand in line without one. Each call while it waits renews
    /// its place in line.
    pub fn try_start(&mut self, now: DateTime<Utc>) -> Result<Turn> {
        self.try_start_when(now, settled(awake_for()))
    }

    fn try_start_when(&mut self, now: DateTime<Utc>, settled: bool) -> Result<Turn> {
        // Looked up at every poll: the command it runs under may have lost its place, and get it
        // back while this one waits.
        if self.runs_under_a_place(now)? {
            self.leave()?;
            return Ok(Turn::RunsUnder);
        }
        Ok(if self.ask(now, settled)? {
            Turn::HasPlace
        } else {
            Turn::Waits
        })
    }

    /// Whether the caller's run tree, or a command it runs under, has a place in the pool.
    fn runs_under_a_place(&self, now: DateTime<Utc>) -> Result<bool> {
        if self.tree.is_empty() && self.under.is_empty() {
            return Ok(false);
        }
        let statuses = self.store.status(now)?;
        let places = statuses
            .iter()
            .filter(|status| status.pool == self.pool)
            .flat_map(|status| &status.places);
        for place in places {
            let own = match &place.holder {
                Holder::Run { run_id, .. } => self.tree.contains(run_id),
                Holder::QueueItem { item_id, phase } => match self.tree.last() {
                    Some(root) => phase_run(self.conn, item_id, phase)?.as_ref() == Some(root),
                    None => false,
                },
                Holder::Process { id, .. } => self.under.contains(id),
            };
            if own {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Take a place, or a place in line. True when it has a place.
    fn ask(&mut self, now: DateTime<Utc>, settled: bool) -> Result<bool> {
        self.asked = true;
        self.place = self.acquire(now)?;
        // The places of processes that were killed may be all that is in the way.
        if self.place.is_none() && reap_unserved(self.conn, self.config, now, settled)? {
            self.place = self.acquire(now)?;
        }
        Ok(self.place.is_some())
    }

    fn acquire(&self, now: DateTime<Utc>) -> Result<Option<Place>> {
        Ok(self
            .store
            .acquire(&self.pool, &self.holder, self.priority, PLACE_LEASE, now)?)
    }

    /// Renew the place of the running command at `now`. A command that lost it asks for one again,
    /// and gets it only when the pool has room.
    pub fn keep(&mut self, now: DateTime<Utc>) -> Result<Kept> {
        self.keep_when(now, settled(awake_for()))
    }

    fn keep_when(&mut self, now: DateTime<Utc>, settled: bool) -> Result<Kept> {
        if !self.asked {
            return Ok(Kept::Kept);
        }
        let mut lost_now = false;
        if let Some(place) = &self.place {
            match self.store.renew(place, PLACE_LEASE, now)? {
                Fenced::Applied(renewed) => {
                    self.place = Some(renewed);
                    return Ok(Kept::Kept);
                }
                Fenced::Stale => {
                    self.place = None;
                    lost_now = true;
                }
            }
        }
        Ok(match (self.ask(now, settled)?, lost_now) {
            (true, _) => Kept::Regained,
            (false, true) => Kept::Lost,
            (false, false) => Kept::StillLost,
        })
    }

    /// Give the place back, or leave the line. Does nothing when it has neither.
    pub fn leave(&mut self) -> Result<()> {
        if !self.asked {
            return Ok(());
        }
        if let Some(place) = &self.place {
            let _stale_when_lost = self.store.release(place)?;
            self.place = None;
        }
        self.store.cancel_wait(&self.pool, &self.holder)?;
        self.asked = false;
        Ok(())
    }

    /// The value of [`HOLDER_ENV`] for the command.
    pub fn holder_env(&self) -> String {
        let mut ids = self.under.clone();
        if self.place.is_some() {
            ids.push(self.holder.id().to_string());
        }
        ids.join(",")
    }

    /// Who has the pool's places at `now`, and who is ahead in line, for a person who waits.
    pub fn who_has_it(&self, now: DateTime<Utc>) -> Result<String> {
        let view = open_pools_of(self.conn)?.get(self.pool.id().as_str(), now)?;
        let mut said = if !view.holders.is_empty() {
            format!("taken by {}", names(view.holders.iter()))
        } else if view.capacity == Some(0) {
            "it is held, with no places".to_string()
        } else {
            "nobody has a place in it".to_string()
        };
        let ahead = names(
            view.waiters
                .iter()
                .take_while(|waiter| !waiter.holder.same_as(&self.holder)),
        );
        if !ahead.is_empty() {
            said.push_str(&format!("; ahead in line: {ahead}"));
        }
        Ok(said)
    }
}

impl Drop for PoolLine<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.leave() {
            tracing::warn!(
                "giving back the place in the pool {} failed; it ends within {} s: {e}",
                self.pool,
                PLACE_LEASE.num_seconds()
            );
        }
    }
}

fn names<'a>(views: impl Iterator<Item = &'a HolderView>) -> String {
    views.map(describe_holder).collect::<Vec<_>>().join(", ")
}

/// How the pool list names the holder: `ui-test.sh --fast (alpha#41, ticket-to-pr at implement)`
/// in a run, `ui-test.sh --fast (pid 4242)` outside.
fn label(
    conn: &Connection,
    config: &Config,
    tree: &[String],
    caller: &Caller,
    command: &[String],
) -> String {
    let command = shown_command(command);
    let Some(root) = tree.last() else {
        return format!("{command} (pid {})", caller.pid);
    };
    let about = run_about(conn, config, root);
    let (repo, workflow) = (about.repo.as_deref(), about.workflow.as_deref());
    let run = match (ticket_name(repo, about.ticket.as_deref()), workflow) {
        (Some(ticket), Some(workflow)) => format!("{ticket}, {workflow}"),
        (Some(ticket), None) => ticket,
        (None, workflow) => {
            run_label(repo, None, workflow).unwrap_or_else(|| format!("run {root}"))
        }
    };
    match &caller.step {
        Some(step) => format!("{command} ({run} at {step})"),
        None => format!("{command} ({run})"),
    }
}

/// The command on one line, its program without its directory, cut to [`LABEL_COMMAND_CHARS`].
fn shown_command(command: &[String]) -> String {
    let mut words = command.iter().map(String::as_str);
    let program = words.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or(program);
    let line = std::iter::once(program)
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = line.chars().map(|c| if c.is_control() { ' ' } else { c });
    let shown: String = chars.by_ref().take(LABEL_COMMAND_CHARS).collect();
    if chars.next().is_some() {
        format!("{shown}…")
    } else {
        shown
    }
}

/// Where the command stands in line, for as long as it waits: with the ticket it works for, or
/// ahead of the queue as a run started outside it, because a person waits for it.
fn priority(conn: &Connection, config: &Config, tree: &[String]) -> Result<i64> {
    let Some(root) = tree.last() else {
        return Ok(OUTSIDE_PRIORITY);
    };
    let Some(item_id) = queue_items_of_runs(conn)?.remove(root) else {
        return Ok(OUTSIDE_PRIORITY);
    };
    let Some(row) = Stores::on(conn)?.row(conn, &item_id)? else {
        return Ok(OUTSIDE_PRIORITY);
    };
    let Some(stage) = stage_of(conn, &row.item)? else {
        return Ok(OUTSIDE_PRIORITY);
    };
    let rank = TableRanking::from_config(config).rank_of(Some(&row.view.repo_slug), stage);
    Ok(combine(rank, row.item.position))
}

#[cfg(test)]
mod tests;
