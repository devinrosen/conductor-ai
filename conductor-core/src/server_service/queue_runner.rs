//! The queue runner as a launchd user agent (#4597): `conductor queue service install`,
//! `uninstall` and `status`, and the start that `conductor queue run` makes when the agent is
//! installed.
//!
//! The agent runs `conductor queue run --foreground` at login, and again after an exit with an
//! error. `conductor queue stop` makes the runner exit with 0, so it stays down until `queue run`
//! or the next login. Before the agent is replaced or removed, its runner is asked to stop as
//! `queue stop` does, and waited for, so that launchd never ends it in the middle of a merge.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::Connection;
use serde::Serialize;

use super::{
    launchd, other_definition, own_state, resolved, runs_in, service_error, Build, Job, RunState,
    ServiceManager, ServiceSpec, QUEUE_LABEL,
};
use crate::error::Result;
use crate::process_registry::{ProcessKind, ProcessRecord, StaleInfo};
use crate::queue::runner;

/// How long a runner that was asked to stop may take to exit. It finishes what it is doing
/// first, such as a base check.
pub const STOP_WAIT: Duration = Duration::from_secs(120);

/// How long a started runner may take to claim the queue.
const CLAIM_WAIT: Duration = Duration::from_secs(10);

/// The conductor home under the user's home folder when `CONDUCTOR_HOME` isn't set.
const DEFAULT_HOME: &str = ".conductor";

/// The database's file name in a conductor home.
const DB_FILE: &str = "conductor.db";

/// `conductor queue service status`. The names are those of `conductor server status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueServiceStatus {
    pub installed: bool,
    pub loaded: bool,
    /// The agent's process runs. A runner started without the agent doesn't count: see
    /// `other_runner`.
    pub running: bool,
    pub pid: Option<u32>,
    pub program: Option<String>,
    /// The build of the agent's running process.
    pub build: Option<Build>,
    /// The running build is older than the installed one.
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub plist: PathBuf,
    pub log: PathBuf,
    /// A service with the same name that was loaded from another file, which conductor leaves
    /// alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded_from: Option<PathBuf>,
    /// The pid of a runner that runs and isn't the agent's: one `conductor queue run` started
    /// without the agent, or in a terminal. Only the text form names it.
    #[serde(skip)]
    pub other_runner: Option<u32>,
}

/// What `conductor queue service install` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerInstalled {
    /// The agent's runner, once it holds the queue's claim; `None` when it didn't in time, which
    /// a note says.
    pub pid: Option<u32>,
    /// The runner that was asked to stop first, and exited.
    pub stopped: Option<u32>,
    /// What the installation did besides starting the agent.
    pub notes: Vec<String>,
}

/// The queue runner's agent: install, uninstall, status and start.
pub struct QueueRunnerService {
    manager: Box<dyn ServiceManager>,
    conductor_dir: PathBuf,
    /// The user's home folder, whose conductor home the agent uses without `CONDUCTOR_HOME`.
    user_home: PathBuf,
    stop_wait: Duration,
    claim_wait: Duration,
    poll: Duration,
}

impl QueueRunnerService {
    pub fn new(manager: Box<dyn ServiceManager>, conductor_dir: &Path, user_home: &Path) -> Self {
        Self {
            manager,
            conductor_dir: conductor_dir.to_path_buf(),
            user_home: user_home.to_path_buf(),
            stop_wait: STOP_WAIT,
            claim_wait: CLAIM_WAIT,
            poll: Duration::from_millis(200),
        }
    }

    /// The same service, waiting up to `stop_wait` for a stopped runner to exit and up to
    /// `claim_wait` for a started one to claim the queue, and looking every `poll`.
    pub fn with_waits(self, stop_wait: Duration, claim_wait: Duration, poll: Duration) -> Self {
        Self {
            stop_wait,
            claim_wait,
            poll,
            ..self
        }
    }

    pub fn definition_path(&self) -> PathBuf {
        self.manager.definition_path()
    }

    /// The `PATH` of the installed agent, which a new installation keeps.
    pub fn installed_path(&self) -> Result<Option<String>> {
        Ok(self.manager.installed()?.and_then(|old| old.path))
    }

    fn default_log(&self) -> PathBuf {
        Job::QueueRunner.log(&self.conductor_dir)
    }

    /// `runners` are the registered processes that run, `stale` those of them that run an older
    /// build than the installed one. It opens no database.
    pub fn status(
        &self,
        runners: &[ProcessRecord],
        stale: &[StaleInfo],
    ) -> Result<QueueServiceStatus> {
        let installed = self.manager.installed()?;
        let mut state = self.manager.state()?;
        let loaded_from = other_definition(self.manager.as_ref(), &state);
        if loaded_from.is_some() {
            state = RunState::default();
        }
        let is_agents = |r: &ProcessRecord| state.pid.is_some_and(|pid| runs_in(r, pid));
        let mut runners = runners
            .iter()
            .filter(|r| r.kind == ProcessKind::QueueRunner);
        let record = runners.clone().find(|r| is_agents(r));
        let other_runner = runners.find(|r| !is_agents(r)).map(|r| r.pid);
        let stale = record.and_then(|r| stale.iter().find(|s| s.record.pid == r.pid));
        let is_installed = installed.is_some();
        let old = installed.unwrap_or_default();
        Ok(QueueServiceStatus {
            installed: is_installed,
            loaded: state.loaded,
            running: state.pid.is_some(),
            pid: state.pid,
            program: old.program,
            build: record.map(|r| Build {
                version: r.version.clone(),
                git_sha: r.git_sha.clone(),
            }),
            stale: stale.is_some(),
            stale_reason: stale.map(|s| s.reason.clone()),
            plist: self.definition_path(),
            log: old.log.unwrap_or_else(|| self.default_log()),
            loaded_from,
            other_runner,
        })
    }

    /// Install the agent of `spec` in place of any other, and start it. A runner that is running,
    /// the agent's own or one started without it, is asked to stop first, and waited for: the
    /// queue has one runner, and the runs under way go on. When it doesn't exit in time, nothing
    /// is installed.
    pub fn install(&self, conn: &Connection, spec: &ServiceSpec) -> Result<RunnerInstalled> {
        own_state(self.manager.as_ref(), QUEUE_LABEL)?;
        let installed = self.manager.installed()?;
        if let Some(dir) = spec.log.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                service_error(format!(
                    "can't create the log folder {}: {e}",
                    dir.display()
                ))
            })?;
        }
        let stopped = self.stop_runner(conn, None, "nothing is installed")?;
        let mut notes = Vec::new();
        let keep_old = installed.as_ref().is_some_and(|old| !old.by_conductor);
        if let Some(kept) = self.manager.install(spec, keep_old)? {
            let left_out = installed.map_or_else(Vec::new, |old| old.left_out);
            notes.push(if left_out.is_empty() {
                format!("kept the replaced agent as {}", kept.display())
            } else {
                format!(
                    "the new agent doesn't have these variables of the replaced one: {}; the \
                     replaced agent, with their values, is kept as {}",
                    left_out.join(", "),
                    kept.display()
                )
            });
        }
        let pid = self.wait_for_claim(conn)?;
        if pid.is_none() {
            notes.push(format!(
                "the queue runner hasn't claimed the queue yet; see {}",
                spec.log.display()
            ));
        }
        Ok(RunnerInstalled {
            pid,
            stopped,
            notes,
        })
    }

    /// Stop the agent's runner as `conductor queue stop` does, wait for it to exit, and remove
    /// the agent. `false` when there was none. A runner started without the agent is left alone.
    pub fn uninstall(&self, conn: &Connection) -> Result<bool> {
        let state = own_state(self.manager.as_ref(), QUEUE_LABEL)?;
        if !state.loaded && self.manager.installed()?.is_none() {
            return Ok(false);
        }
        if let Some(pid) = state.pid {
            self.stop_runner(
                conn,
                Some(pid),
                "the agent stays installed; run this again once it has exited",
            )?;
        }
        self.manager.remove()?;
        Ok(true)
    }

    /// Start the agent's runner, and return its pid. One that runs already is left as it is: it
    /// may be waiting for the lease of a runner that died.
    pub fn start(&self) -> Result<u32> {
        let state = own_state(self.manager.as_ref(), QUEUE_LABEL)?;
        if let Some(pid) = state.pid {
            return Ok(pid);
        }
        self.manager.restart()?;
        let deadline = Instant::now() + self.claim_wait;
        loop {
            if let Some(pid) = self.manager.state()?.pid {
                return Ok(pid);
            }
            if Instant::now() >= deadline {
                return Err(service_error(format!(
                    "launchd didn't start {QUEUE_LABEL} within {} seconds; see {}",
                    self.claim_wait.as_secs(),
                    self.default_log().display()
                )));
            }
            std::thread::sleep(self.poll);
        }
    }

    /// Whether the installed agent's runner works on the database `db_path`: that of its stored
    /// `CONDUCTOR_HOME`, else of the conductor home in the user's home folder. A scratch home or
    /// `CONDUCTOR_DB_PATH` gets a detached runner of its own.
    pub fn serves(&self, db_path: &Path) -> bool {
        let Ok(Some(installed)) = self.manager.installed() else {
            return false;
        };
        let home = installed
            .conductor_home
            .unwrap_or_else(|| self.user_home.join(DEFAULT_HOME));
        resolved(&home.join(DB_FILE)) == resolved(db_path)
    }

    /// Ask the running runner to stop, when there is one and it is `only` (when given), and wait
    /// for it to exit. Returns its pid. When it doesn't exit in time, a stop it wasn't told of yet
    /// is withdrawn, so that the queue isn't left without a runner, and this fails: `then` says
    /// what that leaves.
    fn stop_runner(&self, conn: &Connection, only: Option<u32>, then: &str) -> Result<Option<u32>> {
        let status = runner::runner_status(conn)?;
        let Some(pid) = status.pid.filter(|_| status.running) else {
            return Ok(None);
        };
        if only.is_some_and(|own| own != pid) {
            return Ok(None);
        }
        let Some(pid) = runner::request_stop_at(conn, Utc::now())? else {
            return Ok(None);
        };
        let exited = runner::wait_for_runner_exit(conn, pid, self.stop_wait, self.poll, &Utc::now)?;
        if exited.is_some() {
            return Ok(Some(pid));
        }
        runner::withdraw_stop_at(conn, Utc::now())?;
        Err(service_error(format!(
            "the queue runner (pid {pid}) didn't exit within {} seconds of the stop request; \
             {then}",
            self.stop_wait.as_secs()
        )))
    }

    /// Wait until the agent's runner holds the queue's claim, and return its pid; `None` when it
    /// doesn't in time.
    fn wait_for_claim(&self, conn: &Connection) -> Result<Option<u32>> {
        let deadline = Instant::now() + self.claim_wait;
        loop {
            if let Some(pid) = self.manager.state()?.pid {
                let status = runner::runner_status(conn)?;
                if status.running && status.pid == Some(pid) {
                    return Ok(Some(pid));
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(self.poll);
        }
    }
}

/// The installed agent of this user, for `conductor queue run`; `None` without one, on anything
/// but macOS, and in core's own tests, which must not reach the real launchd.
pub fn system_runner_agent() -> Option<QueueRunnerService> {
    if cfg!(test) || !cfg!(target_os = "macos") {
        return None;
    }
    let manager = launchd::Launchd::system(Job::QueueRunner).ok()?;
    if !manager.definition_path().exists() {
        return None;
    }
    let home = dirs::home_dir()?;
    Some(QueueRunnerService::new(
        Box::new(manager),
        crate::config::conductor_dir(),
        &home,
    ))
}
