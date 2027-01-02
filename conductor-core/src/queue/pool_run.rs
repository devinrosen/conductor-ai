//! A pool place around one command (#4153): `conductor queue pool run <pool> -- <command>`.
//!
//! `[step_pools]` gives a place to a step. The same script can also run inside an agent step, in a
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
use super::pool_commands::{self, PoolCommand};
use super::pools::{
    describe_holder, limit_of, open_pools_of, queue_items_of_runs, run_label, ticket_name,
    HolderView,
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
pub use conductor_base::env_names::HOLDER_ENV;

/// How long the place, and the place in line, last without a renewal.
pub const PLACE_LEASE: Duration = Duration::seconds(60);
/// How often the place is renewed while the command runs.
pub const RENEW_EVERY: Duration = Duration::seconds(20);
/// How often a waiting command asks for its place.
pub const POLL_EVERY: Duration = Duration::seconds(5);
/// How long the command has to end after a signal before it is killed.
pub const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The most characters that a holder's label shows of each of its parts that has no limit of its
/// own: the command's program name, a given label and the worktree.
const LABEL_COMMAND_CHARS: usize = 80;

/// Where a command was started, by its environment, and what the CLI knows about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The run whose step started it. `None` outside a run.
    pub run_id: Option<String>,
    /// The step of that run.
    pub step: Option<String>,
    /// The processes whose places it runs under ([`HOLDER_ENV`]).
    pub under: Vec<String>,
    pub pid: u32,
    /// What the command is for, as [`parse_label`] returned it.
    pub label: Option<String>,
    /// The registered worktree it was started in, as `<repo slug>/<worktree slug>`. The CLI looks
    /// it up: nothing here reads the current directory. It shows only outside a run and without a
    /// label.
    pub worktree: Option<String>,
}

impl Caller {
    /// This process, as its environment has it: without a label or a worktree.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        Self {
            run_id: var(RUN_ID_ENV),
            step: var(STEP_ENV),
            under: var(HOLDER_ENV)
                .map(|ids| ids.split(',').map(str::to_string).collect())
                .unwrap_or_default(),
            pid: std::process::id(),
            label: None,
            worktree: None,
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

/// A `--label` as the pool list shows it: on one line, without spaces around it, and cut when it
/// is long. One with nothing in it is refused.
pub fn parse_label(text: &str) -> Result<String> {
    // Trimmed first, so that spaces around it don't count for the cut.
    let text = text.trim_matches(|c: char| c.is_whitespace() || c.is_control());
    if text.is_empty() {
        return Err(ConductorError::InvalidInput(
            "--label must not be empty; say what the command is for, or leave it out".to_string(),
        ));
    }
    Ok(shown_text(text))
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
    /// What the pool list's `command` says of it, kept by the holder's ID while it asks.
    command: PoolCommand,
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
        // An unknown run counts as none, as for the label and the place in line.
        let in_run = !tree.is_empty();
        let command = PoolCommand {
            program: shown_command(command),
            purpose: caller.label.clone(),
            run_id: caller.run_id.clone().filter(|_| in_run),
            step: caller.step.clone().filter(|_| in_run),
        };
        Ok(Self {
            conn,
            config,
            store: RunPoolStore::open(&db, &config.queue)?,
            pool,
            holder: Holder::process(crate::new_id(), label),
            command,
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
        // Before the first place in line, so that the pool list never shows it without.
        pool_commands::record(self.conn, self.holder.id(), &self.command, now)?;
        self.place = self.acquire(now)?;
        // The places of processes that were killed may be all that is in the way.
        if self.place.is_none() && reap_unserved(self.conn, self.config, now, settled)? {
            self.place = self.acquire(now)?;
        }
        self.forget_gone_commands(now);
        Ok(self.place.is_some())
    }

    /// Delete the rows of the commands that left the pools without a word, killed. A failure
    /// doesn't stop this one: the runner and the next command try again.
    fn forget_gone_commands(&self, now: DateTime<Utc>) {
        let forgotten = self
            .store
            .status(now)
            .map_err(ConductorError::from)
            .and_then(|statuses| pool_commands::forget_gone(self.conn, &statuses, now));
        if let Err(e) = forgotten {
            tracing::warn!("forgetting the commands that left the pools failed: {e}");
        }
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
        pool_commands::forget(self.conn, self.holder.id())?;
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
        } else if limit_of(&view.size) == Some(0) {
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

/// How the pool list names the holder: `ui-test.sh (alpha#41, ticket-to-pr at implement)`
/// in a run, `ui-test.sh (pid 4242)` outside. What the command is for goes in front, and the
/// program into the brackets: `Test the parser (ui-test.sh, pid 4242)`. That is the caller's label
/// or, outside a run, its worktree.
fn label(
    conn: &Connection,
    config: &Config,
    tree: &[String],
    caller: &Caller,
    command: &[String],
) -> String {
    let program = shown_command(command);
    let step = caller.step.as_deref();
    let (worktree, details) = match tree.last() {
        Some(root) => (None, run_details(conn, config, root, step)),
        None => (caller.worktree.as_deref(), format!("pid {}", caller.pid)),
    };
    match caller.label.clone().or_else(|| worktree.map(shown_text)) {
        Some(purpose) => format!("{purpose} ({program}, {details})"),
        None => format!("{program} ({details})"),
    }
}

/// The run `root` and the step, as a label names them: `alpha#41, ticket-to-pr at implement`.
fn run_details(conn: &Connection, config: &Config, root: &str, step: Option<&str>) -> String {
    let about = run_about(conn, config, root);
    let (repo, workflow) = (about.repo.as_deref(), about.workflow.as_deref());
    let run = match (ticket_name(repo, about.ticket.as_deref()), workflow) {
        (Some(ticket), Some(workflow)) => format!("{ticket}, {workflow}"),
        (Some(ticket), None) => ticket,
        (None, workflow) => {
            run_label(repo, None, workflow).unwrap_or_else(|| format!("run {root}"))
        }
    };
    match step {
        Some(step) => format!("{run} at {step}"),
        None => run,
    }
}

/// The command's program without its directory. The arguments are left out: the label shows in
/// `queue status`, the pool list and `/api/pools`, and an argument may be a secret.
fn shown_command(command: &[String]) -> String {
    let program = command.first().map(String::as_str).unwrap_or_default();
    shown_text(program.rsplit('/').next().unwrap_or(program))
}

/// `text` as a part of a label: control characters are spaces, and what is over
/// [`LABEL_COMMAND_CHARS`] is cut.
fn shown_text(text: &str) -> String {
    let mut chars = text.chars().map(|c| if c.is_control() { ' ' } else { c });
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
