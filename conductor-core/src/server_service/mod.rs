//! The API server and the queue runner as services of the operating system: `conductor server
//! install`, `uninstall`, `status` and `restart`, and `conductor queue service install`,
//! `uninstall` and `status` (#4597).
//!
//! [`Service`] holds what the server's four commands do, and
//! [`queue_runner::QueueRunnerService`] what the runner's do, on top of a [`ServiceManager`]: the
//! part that talks to the operating system. Each manages one [`Job`]. launchd
//! ([`launchd::Launchd`]) is the only one so far; a systemd version implements the same trait and
//! is chosen in [`system_manager`].

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{ConductorError, Result};
use crate::process_registry::{ProcessRecord, StaleInfo};
use crate::server_token;

pub mod environment;
pub mod launchd;
pub mod log;
mod plist;
pub mod queue_runner;
#[cfg(all(test, unix))]
mod tests;

/// The name of the server's service.
pub const LABEL: &str = "com.devinrosen.conductor-server";

/// The name of the queue runner's service.
pub const QUEUE_LABEL: &str = "com.devinrosen.conductor-queue";

/// What a service runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// The API server, `conductor server run`.
    Server,
    /// The queue runner, `conductor queue run --foreground`.
    QueueRunner,
}

impl Job {
    /// The name of its service.
    pub fn label(self) -> &'static str {
        match self {
            Job::Server => LABEL,
            Job::QueueRunner => QUEUE_LABEL,
        }
    }

    /// What it is called in a message.
    pub fn noun(self) -> &'static str {
        match self {
            Job::Server => "server",
            Job::QueueRunner => "queue runner",
        }
    }

    /// The `conductor` command whose subcommands manage its service.
    pub fn command(self) -> &'static str {
        match self {
            Job::Server => "server",
            Job::QueueRunner => "queue service",
        }
    }

    /// The command that starts it, in a message.
    fn start_command(self) -> &'static str {
        match self {
            Job::Server => "conductor server restart",
            Job::QueueRunner => "conductor queue run",
        }
    }

    /// Its log in the conductor directory.
    pub fn log(self, conductor_dir: &Path) -> PathBuf {
        match self {
            Job::Server => log::path(conductor_dir),
            Job::QueueRunner => log::runner_path(conductor_dir),
        }
    }
}

/// The address `conductor server run` binds when none is given.
pub const DEFAULT_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// The port `conductor server run` listens on when none is given.
pub const DEFAULT_PORT: u16 = 3000;

/// How long a started server may take to answer `/health`.
const HEALTHY_WITHIN: Duration = Duration::from_secs(30);

/// How many lines of the log a failed start shows.
const TAIL_LINES: usize = 20;

/// Create the folder of the log `log`.
fn ensure_log_folder(log: &Path) -> Result<()> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            service_error(format!(
                "can't create the log folder {}: {e}",
                dir.display()
            ))
        })?;
    }
    Ok(())
}

/// What a person should know after an installation that kept the replaced definition as `kept`:
/// which of its variables (`left_out`, by name) the new one doesn't have, and how to set one
/// again.
fn replaced_agent_note(
    manager: &dyn ServiceManager,
    job: Job,
    left_out: &[String],
    kept: &Path,
) -> String {
    if left_out.is_empty() {
        return format!("kept the replaced agent as {}", kept.display());
    }
    let [unload, load] = manager.reload_commands();
    format!(
        "the new agent doesn't have these variables of the replaced one: {}\n  \
         The replaced agent, with their values, is kept as {}\n  \
         To set one again, add it to EnvironmentVariables in {}, then load that file again:\n    \
         {unload}\n    \
         {load}\n  \
         `{}` doesn't reload an edited file, and the next `conductor {} install` leaves the \
         variable out again",
        left_out.join(", "),
        kept.display(),
        manager.definition_path().display(),
        job.start_command(),
        job.command()
    )
}

fn service_error(message: String) -> ConductorError {
    ConductorError::Service(message)
}

/// The address a server with `host` and `port` listens on.
fn address(host: Option<IpAddr>, port: Option<u16>) -> SocketAddr {
    SocketAddr::new(host.unwrap_or(DEFAULT_HOST), port.unwrap_or(DEFAULT_PORT))
}

/// A token, which nothing may print.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(hidden)")
    }
}

/// What a service to install runs, with what only that job has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobSpec {
    /// The server's address and `--allow-plain-http`. Each is stored only when given; else the
    /// server's own default applies.
    Server {
        host: Option<IpAddr>,
        port: Option<u16>,
        allow_plain_http: bool,
    },
    /// The queue runner, which has no options.
    QueueRunner,
}

impl JobSpec {
    /// Which job it is.
    pub fn kind(&self) -> Job {
        match self {
            JobSpec::Server { .. } => Job::Server,
            JobSpec::QueueRunner => Job::QueueRunner,
        }
    }
}

/// The service to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    /// What it runs.
    pub job: JobSpec,
    /// The full path of `conductor`.
    pub program: PathBuf,
    pub path: String,
    pub conductor_home: Option<PathBuf>,
    pub log: PathBuf,
    pub working_dir: PathBuf,
}

impl ServiceSpec {
    /// The address the server listens on. A queue runner listens on nothing; it gets the server's
    /// default.
    pub fn address(&self) -> SocketAddr {
        match &self.job {
            JobSpec::Server { host, port, .. } => address(*host, *port),
            JobSpec::QueueRunner => address(None, None),
        }
    }

    /// Whether the server is to run with `--allow-plain-http`.
    pub fn allow_plain_http(&self) -> bool {
        matches!(
            self.job,
            JobSpec::Server {
                allow_plain_http: true,
                ..
            }
        )
    }
}

/// What the definition on disk says. Conductor wrote it, or a person did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installed {
    pub program: Option<String>,
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub allow_plain_http: bool,
    /// It runs the `conductor-web` of 0.42 or older, directly or through a wrapper.
    pub runs_conductor_web: bool,
    /// It is as [`ServiceManager::install`] writes it.
    pub by_conductor: bool,
    pub conductor_home: Option<PathBuf>,
    /// The `PATH` in its environment.
    pub path: Option<String>,
    /// The names of the variables in its environment that a new definition doesn't get. Never
    /// their values: they may be secrets.
    pub left_out: Vec<String>,
    pub log: Option<PathBuf>,
    /// Why the definition can't be read.
    pub problem: Option<String>,
    /// A server token in its environment.
    token: Option<Secret>,
}

impl Installed {
    fn address(&self) -> SocketAddr {
        address(self.host, self.port)
    }
}

/// What the operating system knows about the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunState {
    pub loaded: bool,
    pub pid: Option<u32>,
    /// The definition it was loaded from.
    pub definition: Option<PathBuf>,
}

/// The part of the operating system that keeps a [`Job`] running.
pub trait ServiceManager {
    /// Where the definition is, or would be.
    fn definition_path(&self) -> PathBuf;
    /// What the definition says; `None` without one.
    fn installed(&self) -> Result<Option<Installed>>;
    fn state(&self) -> Result<RunState>;
    /// Write the definition, in place of any other one, and start the service. With `keep_old`,
    /// the definition it replaces is kept beside it, and its path returned.
    fn install(&self, spec: &ServiceSpec, keep_old: bool) -> Result<Option<PathBuf>>;
    /// Stop the service and remove its definition; either may be missing.
    fn remove(&self) -> Result<()>;
    /// Start the service in a new process, stopping the running one.
    fn restart(&self) -> Result<()>;
    /// The shell commands, in order, with which a person loads an edited definition.
    fn reload_commands(&self) -> [String; 2];
    /// The service that `pid` is the process of, described for a person.
    fn job_of(&self, pid: u32) -> Option<String>;
}

/// The service manager of this system for `job`. `command` is the command of [`Job::command`]
/// that needs it.
pub fn system_manager(job: Job, command: &str) -> Result<Box<dyn ServiceManager>> {
    if cfg!(test) {
        panic!("a test must not reach the real launchd: build a Launchd with a fake launchctl");
    }
    if !cfg!(target_os = "macos") {
        let run = match job {
            Job::Server => "conductor server run",
            Job::QueueRunner => "conductor queue run --foreground",
        };
        return Err(service_error(format!(
            "`conductor {} {command}` needs launchd, which only macOS has; run `{run}` under \
             your own service manager",
            job.command()
        )));
    }
    Ok(Box::new(launchd::Launchd::system(job)?))
}

/// A checked installation that hasn't changed anything yet.
#[derive(Debug)]
pub struct InstallPlan {
    pub spec: ServiceSpec,
    /// What changes from the service it replaces.
    pub changes: Vec<String>,
    /// The new server will require a token.
    pub has_token: bool,
    /// A token that only the replaced definition holds.
    new_token: Option<Secret>,
    /// The names of the variables of the replaced definition that the new one doesn't have.
    left_out: Vec<String>,
    old_pid: Option<u32>,
    keep_old: bool,
}

/// A server that answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub pid: u32,
    pub address: SocketAddr,
    /// What an installation did besides starting the server.
    pub notes: Vec<String>,
}

/// The build of a running server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Build {
    pub version: String,
    pub git_sha: String,
}

/// `conductor server status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub installed: bool,
    pub loaded: bool,
    pub running: bool,
    pub pid: Option<u32>,
    /// Where the server listens, the defaults filled in; `null` when it isn't installed.
    pub address: Option<String>,
    /// As set in the definition.
    pub host: Option<IpAddr>,
    /// As set in the definition.
    pub port: Option<u16>,
    pub allow_plain_http: bool,
    pub program: Option<String>,
    pub runs_conductor_web: bool,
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
}

/// The four commands.
pub struct Service {
    manager: Box<dyn ServiceManager>,
    conductor_dir: PathBuf,
    healthy_within: Duration,
    poll: Duration,
}

impl Service {
    pub fn new(manager: Box<dyn ServiceManager>, conductor_dir: &Path) -> Self {
        Self {
            manager,
            conductor_dir: conductor_dir.to_path_buf(),
            healthy_within: HEALTHY_WITHIN,
            poll: Duration::from_millis(250),
        }
    }

    pub fn definition_path(&self) -> PathBuf {
        self.manager.definition_path()
    }

    /// The `PATH` of the installed service, which a new installation keeps.
    pub fn installed_path(&self) -> Result<Option<String>> {
        Ok(self.manager.installed()?.and_then(|old| old.path))
    }

    /// Check that `spec` can be installed while `servers` are running, and say what it changes.
    /// Everything that can refuse an installation is here, before anything is stopped or written.
    pub fn plan_install(
        &self,
        spec: ServiceSpec,
        servers: &[ProcessRecord],
    ) -> Result<InstallPlan> {
        let installed = self.manager.installed()?;
        let state = self.own_state()?;
        self.refuse_other_server(servers, state.pid, "install")?;
        let old_address = match (&installed, state.pid) {
            (Some(old), Some(_)) => Some(old.address()),
            _ => None,
        };
        refuse_taken_address(spec.address(), old_address)?;

        let mut changes = installed
            .as_ref()
            .map_or_else(Vec::new, |old| changes(old, &spec));
        let old_token = installed.as_ref().and_then(|old| old.token.clone());
        let file_token = server_token::peek(&self.conductor_dir)?;
        let has_token = file_token.is_some() || old_token.is_some();
        let new_token = match (file_token, old_token) {
            (None, old) => old,
            (Some(file), Some(old)) if file != old.0 => {
                changes.push(
                    "the replaced agent set another server token than the token file has; the \
                     service uses the file, so clients may need the token that `conductor server \
                     token` prints"
                        .to_string(),
                );
                None
            }
            _ => None,
        };
        Ok(InstallPlan {
            spec,
            changes,
            has_token,
            new_token,
            old_pid: state.pid,
            keep_old: installed.as_ref().is_some_and(|old| !old.by_conductor),
            left_out: installed.map_or_else(Vec::new, |old| old.left_out),
        })
    }

    /// Install the service of `plan` and wait until its server answers.
    pub fn install(&self, plan: InstallPlan) -> Result<Started> {
        let mut notes = Vec::new();
        if let Some(token) = &plan.new_token {
            let file = server_token::store_new(&self.conductor_dir, &token.0)?;
            notes.push(format!(
                "moved the server token of the replaced agent to {} (mode 0600)",
                file.display()
            ));
        }
        ensure_log_folder(&plan.spec.log)?;
        let before = log::mark(&plan.spec.log);
        if let Some(kept) = self.manager.install(&plan.spec, plan.keep_old)? {
            notes.push(replaced_agent_note(
                self.manager.as_ref(),
                Job::Server,
                &plan.left_out,
                &kept,
            ));
        }
        let address = plan.spec.address();
        let pid = self
            .wait_until_healthy(plan.old_pid, address, &plan.spec.log, before)
            .map_err(|e| {
                // A variable that was left out may be the cause.
                let notes: String = notes.iter().map(|n| format!("\nnote: {n}")).collect();
                service_error(format!(
                    "{e}\nThe agent stays installed, and launchd keeps starting it. Once the \
                     cause is fixed, check it with `conductor server status`; `conductor server \
                     uninstall` removes it{notes}"
                ))
            })?;
        Ok(Started {
            pid,
            address,
            notes,
        })
    }

    /// Stop and remove the service. `false` when there was none.
    pub fn uninstall(&self) -> Result<bool> {
        let state = self.own_state()?;
        if !state.loaded && self.manager.installed()?.is_none() {
            return Ok(false);
        }
        self.manager.remove()?;
        Ok(true)
    }

    /// Restart the service while `servers` are running, and wait until the new process answers.
    pub fn restart(&self, servers: &[ProcessRecord]) -> Result<Started> {
        let state = self.own_state()?;
        let Some(installed) = self.manager.installed()? else {
            return Err(service_error(
                "the conductor server isn't installed as a service; run `conductor server \
                 install`"
                    .to_string(),
            ));
        };
        if let Some(problem) = &installed.problem {
            return Err(service_error(format!(
                "can't read {}: {problem}; run `conductor server install` to replace it",
                self.definition_path().display()
            )));
        }
        if installed.runs_conductor_web {
            return Err(service_error(
                "the agent still runs conductor-web, which is now `conductor server run`; run \
                 `conductor server install` to replace it"
                    .to_string(),
            ));
        }
        self.refuse_other_server(servers, state.pid, "restart")?;
        let address = installed.address();
        refuse_taken_address(address, state.pid.map(|_| address))?;
        let log = installed.log.unwrap_or_else(|| self.default_log());
        let before = log::mark(&log);
        self.manager.restart()?;
        let pid = self.wait_until_healthy(state.pid, address, &log, before)?;
        Ok(Started {
            pid,
            address,
            notes: Vec::new(),
        })
    }

    /// `servers` are the registered processes that run, `stale` those of them that run an older
    /// build than the installed one.
    pub fn status(&self, servers: &[ProcessRecord], stale: &[StaleInfo]) -> Result<Status> {
        let installed = self.manager.installed()?;
        let mut state = self.manager.state()?;
        let loaded_from = self.other_definition(&state);
        if loaded_from.is_some() {
            state = RunState::default();
        }
        let record = state
            .pid
            .and_then(|pid| servers.iter().find(|r| r.is_server() && runs_in(r, pid)));
        let stale = record.and_then(|r| stale.iter().find(|s| s.record.pid == r.pid));
        let is_installed = installed.is_some();
        let old = installed.unwrap_or_default();
        Ok(Status {
            installed: is_installed,
            loaded: state.loaded,
            running: state.pid.is_some(),
            pid: state.pid,
            address: is_installed.then(|| old.address().to_string()),
            host: old.host,
            port: old.port,
            allow_plain_http: old.allow_plain_http,
            program: old.program,
            runs_conductor_web: old.runs_conductor_web,
            build: record.map(|r| Build {
                version: r.version.clone(),
                git_sha: r.git_sha.clone(),
            }),
            stale: stale.is_some(),
            stale_reason: stale.map(|s| s.reason.clone()),
            plist: self.definition_path(),
            log: old.log.unwrap_or_else(|| self.default_log()),
            loaded_from,
        })
    }

    fn default_log(&self) -> PathBuf {
        log::path(&self.conductor_dir)
    }

    /// The file the loaded service came from, when it isn't the one this process would write.
    fn other_definition(&self, state: &RunState) -> Option<PathBuf> {
        other_definition(self.manager.as_ref(), state)
    }

    /// The state of the service, refusing one that isn't ours to change.
    fn own_state(&self) -> Result<RunState> {
        own_state(self.manager.as_ref(), LABEL)
    }

    /// Refuse while a server runs that isn't the service's, whose process is `own`: only one can
    /// have the address, and launchd would start the other again and again.
    fn refuse_other_server(
        &self,
        servers: &[ProcessRecord],
        own: Option<u32>,
        command: &str,
    ) -> Result<()> {
        let others: Vec<String> = servers
            .iter()
            .filter(|r| r.is_server() && !own.is_some_and(|pid| runs_in(r, pid)))
            .map(|r| match self.place_of(r) {
                Some(place) => format!("pid {} ({place})", r.pid),
                None => format!("pid {}", r.pid),
            })
            .collect();
        if others.is_empty() {
            return Ok(());
        }
        Err(service_error(format!(
            "another conductor server is running: {}. Stop it, then run `conductor server \
             {command}` again",
            others.join(", ")
        )))
    }

    /// Where the process of `record` runs, so that a person can find it.
    fn place_of(&self, record: &ProcessRecord) -> Option<String> {
        if let Some(job) = self.manager.job_of(record.pid) {
            return Some(job);
        }
        if let Some(tty) = tty_of(record.pid) {
            return Some(match tmux_pane_on(&tty) {
                Some(pane) => format!("tmux pane {pane}"),
                None => format!("tty {tty}"),
            });
        }
        let folder = record.cwd.as_ref()?;
        Some(format!("started in {}", folder.display()))
    }

    /// Wait until a process other than `old_pid` answers `/health` at `address`, and return its
    /// pid. The pid must be the same before and after the answer: that leaves out the process
    /// being replaced, and one that dies because something else has the address.
    fn wait_until_healthy(
        &self,
        old_pid: Option<u32>,
        address: SocketAddr,
        log: &Path,
        before: log::Mark,
    ) -> Result<u32> {
        let url = format!("http://{}/health", probe_address(address));
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(2))
            .build();
        let deadline = Instant::now() + self.healthy_within;
        loop {
            let pid = self
                .manager
                .state()?
                .pid
                .filter(|pid| Some(*pid) != old_pid);
            if let Some(pid) = pid {
                let healthy = agent.get(&url).call().is_ok_and(|r| r.status() == 200);
                if healthy && self.manager.state()?.pid == Some(pid) {
                    return Ok(pid);
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(self.poll);
        }
        let end = match log::tail(log, before, TAIL_LINES) {
            Err(e) => format!("Can't read its log {}: {e}", log.display()),
            Ok(tail) if tail.is_empty() => format!("Its log {} is empty", log.display()),
            Ok(tail) => format!("The end of its log {}:\n{tail}", log.display()),
        };
        Err(service_error(format!(
            "the server didn't answer {url} within {} seconds. {end}",
            self.healthy_within.as_secs()
        )))
    }
}

/// The file the service of `manager` was loaded from, when it isn't the one this process would
/// write: that of another home folder, or one a person keeps elsewhere.
fn other_definition(manager: &dyn ServiceManager, state: &RunState) -> Option<PathBuf> {
    let loaded = state.definition.as_ref().filter(|_| state.loaded)?;
    (resolved(loaded) != resolved(&manager.definition_path())).then(|| loaded.clone())
}

/// The state of the service `label` of `manager`, refusing one that isn't ours to change.
fn own_state(manager: &dyn ServiceManager, label: &str) -> Result<RunState> {
    let state = manager.state()?;
    match other_definition(manager, &state) {
        None => Ok(state),
        Some(other) => Err(service_error(format!(
            "{label} is loaded from {}, not from {}; unload that one first",
            other.display(),
            manager.definition_path().display()
        ))),
    }
}

/// Whether `record` is the process `pid`, or the child of a wrapper script that is.
fn runs_in(record: &ProcessRecord, pid: u32) -> bool {
    record.pid == pid || record.parent_pid == Some(pid)
}

/// `path` with the symlinks of its folder resolved; the file itself may be gone.
fn resolved(path: &Path) -> PathBuf {
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(folder)), Some(name)) => folder.join(name),
        _ => path.to_path_buf(),
    }
}

/// What a person should know about replacing `old` with `spec`.
fn changes(old: &Installed, spec: &ServiceSpec) -> Vec<String> {
    let mut changes = Vec::new();
    if let Some(problem) = &old.problem {
        changes.push(format!("replaces an agent that can't be read: {problem}"));
        return changes;
    }
    if !old.by_conductor {
        let program = old.program.as_deref().unwrap_or("nothing");
        changes.push(format!(
            "replaces an agent that conductor didn't write, or that was changed since, which ran \
             {program}"
        ));
    }
    if old.address() != spec.address() {
        changes.push(format!(
            "the address changes from {} to {} (set it with --host and --port)",
            old.address(),
            spec.address()
        ));
    }
    if old.conductor_home != spec.conductor_home {
        let name = |home: &Option<PathBuf>| {
            home.as_ref()
                .map_or("the default".to_string(), |h| h.display().to_string())
        };
        changes.push(format!(
            "CONDUCTOR_HOME changes from {} to {}",
            name(&old.conductor_home),
            name(&spec.conductor_home)
        ));
    }
    changes
}

/// Refuse an address that something listens on. `own` is the address of the service's running
/// process, which is about to stop: it isn't in the way of itself.
fn refuse_taken_address(wanted: SocketAddr, own: Option<SocketAddr>) -> Result<()> {
    if own.is_some_and(|own| {
        own == wanted
            || (own.port() == wanted.port()
                && (own.ip().is_unspecified() || wanted.ip().is_unspecified()))
    }) {
        return Ok(());
    }
    match TcpListener::bind(wanted) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(service_error(format!(
            "another program already listens on {wanted}; stop it, or install the service on \
             another address with --host and --port"
        ))),
        Err(e) => Err(service_error(format!("can't listen on {wanted}: {e}"))),
    }
}

/// Where to reach a server on this machine that listens on `address`. The server answers only
/// under names it knows, which its own address and loopback are.
fn probe_address(address: SocketAddr) -> SocketAddr {
    let host = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(host, address.port())
}

/// What `program` prints with `args`; `None` when it fails or prints nothing.
fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The terminal of `pid`, such as `ttys009`.
fn tty_of(pid: u32) -> Option<String> {
    output_of("ps", &["-o", "tty=", "-p", &pid.to_string()])
        .filter(|tty| !matches!(tty.as_str(), "?" | "??" | "-"))
}

/// The tmux pane on `tty`, as `<session>:<window>.<pane>`.
fn tmux_pane_on(tty: &str) -> Option<String> {
    let format = "#{pane_tty} #{session_name}:#{window_index}.#{pane_index}";
    let panes = output_of("tmux", &["list-panes", "-a", "-F", format])?;
    let device = format!("/dev/{tty} ");
    panes
        .lines()
        .find_map(|line| line.strip_prefix(&device))
        .map(str::to_string)
}
