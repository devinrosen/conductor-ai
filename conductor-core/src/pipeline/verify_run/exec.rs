//! Running one command of verify (#4114): a clean environment, stdin closed, its own process
//! group, an optional time limit, and its output spooled to a file with a size cap.
//!
//! - **Environment.** The engine exports a workflow's inputs and context to script steps as
//!   `CONDUCTOR_*` and `FLOW_*` variables; a test that reads the environment would behave
//!   differently inside a run than locally or in CI (#3311). [`clean_env`] drops them, keeping
//!   `CONDUCTOR_HOME` and `CONDUCTOR_DB_PATH`, which whoever runs verify sets (validate must not
//!   fall back to the real `~/.conductor` when verify runs against a scratch home), and the three
//!   that `conductor queue pool run` finds the places it already has with (#4153): without them, a
//!   command it wraps would wait for the place of its own `verify` step.
//! - **Process group.** Each command leads its own group, so a time limit or a cancel ends
//!   everything it started (`kill(-pgid)`). On Linux the child also gets `PR_SET_PDEATHSIG`, so
//!   a SIGKILL of the runner ends it too; macOS has no equivalent.
//! - **Output.** stdout and stderr share one pipe (as `> log 2>&1` does), drained by a thread
//!   into a spool file of at most [`SPOOL_CAP`] bytes; the rest is read and dropped, and the
//!   file ends with [`TRUNCATED_MARKER`]. Memory stays bounded whatever the command prints. A
//!   command can ask for its stdout apart from its stderr ([`Capture::Split`]).
//! - **Time limit.** SIGTERM to the group, [`KILL_GRACE`] later SIGKILL.
//! - **Cancel.** [`install_cancel_handlers`] makes SIGTERM, SIGINT and SIGHUP set a flag; the
//!   wait loop polls it, ends the running command's group the same way and reports
//!   [`Ended::Cancelled`].

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The most bytes of one stream kept in its spool file.
pub const SPOOL_CAP: u64 = 64 * 1024 * 1024;
/// The start of the last line of a spool file whose copy failed.
pub const OUTPUT_ERROR_MARKER: &str = "[verify: output incomplete:";

/// The last line of a spool file whose stream went over [`SPOOL_CAP`].
pub const TRUNCATED_MARKER: &str = "[output truncated after 64 MiB]";
/// How long a command has after SIGTERM before SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(5);
/// How often the wait loop looks at the child, the clock and the cancel flag.
const POLL: Duration = Duration::from_millis(50);
/// How long the output is still drained after the command exited, for a background process
/// it left holding the pipe; after that the spool is read as it is.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_cancel_signal(_: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

/// Make SIGTERM, SIGINT and SIGHUP set the cancel flag instead of ending the process, so the
/// runner can end its commands' process groups first. Call once, from the CLI.
pub fn install_cancel_handlers() {
    let handler = on_cancel_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

/// Whether a cancel signal arrived.
pub fn cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

/// The engine's variables that [`clean_env`] keeps.
const KEPT_ENV: &[&str] = &[
    "CONDUCTOR_HOME",
    "CONDUCTOR_DB_PATH",
    crate::workflow::step_env::RUN_ID_ENV,
    crate::workflow::step_env::STEP_ENV,
    crate::queue::pool_run::HOLDER_ENV,
];

/// Whether a command of verify gets the variable `name`.
pub(super) fn keeps_env(name: &str) -> bool {
    KEPT_ENV.contains(&name) || !(name.starts_with("CONDUCTOR_") || name.starts_with("FLOW_"))
}

/// The parent environment without the engine's `CONDUCTOR_*` and `FLOW_*` variables, except
/// [`KEPT_ENV`].
pub fn clean_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| keeps_env(&k.to_string_lossy()))
        .collect()
}

/// Where a command's output goes.
#[derive(Debug, Clone)]
pub enum Capture {
    /// stdout and stderr together, in order, as `> log 2>&1`.
    Merged(PathBuf),
    /// stdout and stderr apart.
    Split { out: PathBuf, err: PathBuf },
}

/// One command to run.
#[derive(Debug, Clone)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The environment, whole (see [`clean_env`]).
    pub env: Vec<(OsString, OsString)>,
    pub timeout: Option<Duration>,
    pub capture: Capture,
}

impl Spec {
    /// `bash -c <cmd>` from `cwd`, output merged into `log`.
    pub fn bash(cmd: &str, cwd: &Path, env: Vec<(OsString, OsString)>, log: PathBuf) -> Spec {
        Spec {
            program: "bash".to_string(),
            args: vec!["-c".to_string(), cmd.to_string()],
            cwd: cwd.to_path_buf(),
            env,
            timeout: None,
            capture: Capture::Merged(log),
        }
    }

    /// `bash <file>` from `cwd`, output merged into `log`.
    pub fn bash_file(file: &str, cwd: &Path, env: Vec<(OsString, OsString)>, log: PathBuf) -> Spec {
        Spec {
            program: "bash".to_string(),
            args: vec![file.to_string()],
            cwd: cwd.to_path_buf(),
            env,
            timeout: None,
            capture: Capture::Merged(log),
        }
    }

    pub fn with_timeout(mut self, secs: Option<u64>) -> Spec {
        self.timeout = secs.map(Duration::from_secs);
        self
    }
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// It exited, or a signal ended it; `code` is the shell's `$?`: the exit code, or 128 + the
    /// signal number.
    Exited { code: i32 },
    /// It ran out of time and its group was ended.
    TimedOut { secs: u64 },
    /// A cancel signal arrived; its group was ended.
    Cancelled,
    /// It could not be started (`code` 127, as a shell reports a missing command).
    NotStarted,
}

impl Ended {
    /// The shell's `$?` for it: 124 for a time limit (as `timeout(1)`), 143 for a cancel.
    pub fn code(&self) -> i32 {
        match self {
            Ended::Exited { code } => *code,
            Ended::TimedOut { .. } => 124,
            Ended::Cancelled => 143,
            Ended::NotStarted => 127,
        }
    }

    pub fn success(&self) -> bool {
        matches!(self, Ended::Exited { code: 0 })
    }

    /// `exited N`, or `timed out after N s`.
    pub fn describe(&self) -> String {
        match self {
            Ended::TimedOut { secs } => format!("timed out after {secs} s"),
            other => format!("exited {}", other.code()),
        }
    }
}

/// A pipe with both ends close-on-exec (the child's dup2 onto 1 and 2 clears it there).
fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds is a valid two-element array for pipe(2) to fill.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: fd was just returned by pipe(2) and is open.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: both descriptors are open and owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Copy `from` into `to` up to [`SPOOL_CAP`] bytes, dropping the rest, and end the file with
/// [`TRUNCATED_MARKER`] when anything was dropped. A read or write error ends the copy and is
/// recorded as a marker line (and on stderr when even that can't be written), so the readers
/// don't take partial output for the whole. Returns when `from` reaches EOF.
fn drain(mut from: File, mut to: File) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut kept: u64 = 0;
    let mut dropped = false;
    let mut failed: Option<String> = None;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                failed = Some(format!("could not read the command's output: {e}"));
                break;
            }
        };
        let room = SPOOL_CAP.saturating_sub(kept) as usize;
        let take = n.min(room);
        if take > 0 {
            match to.write_all(&buf[..take]) {
                Ok(()) => kept += take as u64,
                Err(e) => {
                    failed = Some(format!("could not write the command's output: {e}"));
                    break;
                }
            }
        }
        if take < n {
            dropped = true;
        }
    }
    if dropped {
        let _ = write!(to, "\n{TRUNCATED_MARKER}\n");
    }
    if let Some(why) = failed {
        let line = format!("\n{OUTPUT_ERROR_MARKER} {why}]\n");
        if to.write_all(line.as_bytes()).is_err() {
            eprintln!("WARNING: verify: {why}");
        }
    }
    let _ = to.flush();
}

/// Send `sig` to process group `pgid`.
fn kill_group(pgid: u32, sig: libc::c_int) {
    if pgid > 1 {
        // SAFETY: kill(2) with a negative pid signals that process group; no memory is touched.
        unsafe { libc::kill(-(pgid as libc::pid_t), sig) };
    }
}

/// End group `pgid` and reap `child`: SIGTERM, then SIGKILL after [`KILL_GRACE`].
fn end_group(child: &mut std::process::Child, pgid: u32) {
    kill_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + KILL_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            // The leader is gone; anything else in its group gets the SIGKILL below too.
            break;
        }
        thread::sleep(POLL);
    }
    kill_group(pgid, libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

/// On Linux, have the kernel SIGKILL the command when the runner dies, even by SIGKILL.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut Command) {
    // SAFETY: the closure only calls prctl(2), which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// macOS has no equivalent of `PR_SET_PDEATHSIG`: a SIGKILL of the runner leaves its command
/// running (a SIGTERM, SIGINT or SIGHUP ends it, see [`install_cancel_handlers`]).
#[cfg(not(target_os = "linux"))]
fn die_with_parent(_cmd: &mut Command) {}

/// Run `spec` to its end. The spool file(s) hold its output afterwards. An error only when
/// the spool file or the pipe can't be made; a command that can't start is
/// [`Ended::NotStarted`] with the reason in its spool.
pub fn run(spec: &Spec) -> std::io::Result<Ended> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .process_group(0);
    die_with_parent(&mut cmd);

    let mut drains: Vec<(thread::JoinHandle<()>, mpsc::Receiver<()>)> = Vec::new();
    let mut spawn_drain = |read_end: OwnedFd, path: &Path| -> std::io::Result<()> {
        let file = File::create(path)?;
        let (tx, rx) = mpsc::channel();
        let from = File::from(read_end);
        let h = thread::spawn(move || {
            drain(from, file);
            let _ = tx.send(());
        });
        drains.push((h, rx));
        Ok(())
    };
    let first_log: PathBuf = match &spec.capture {
        Capture::Merged(log) => {
            let (r, w) = pipe()?;
            let w2 = w.try_clone()?;
            cmd.stdout(Stdio::from(w)).stderr(Stdio::from(w2));
            spawn_drain(r, log)?;
            log.clone()
        }
        Capture::Split { out, err } => {
            let (r1, w1) = pipe()?;
            let (r2, w2) = pipe()?;
            cmd.stdout(Stdio::from(w1)).stderr(Stdio::from(w2));
            spawn_drain(r1, out)?;
            spawn_drain(r2, err)?;
            err.clone()
        }
    };

    let spawned = cmd.spawn();
    // The parent's copies of the write ends live in `cmd`: drop them so the drains see EOF.
    drop(cmd);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            for (h, _) in drains {
                let _ = h.join();
            }
            let reason = format!("could not start `{}`: {e}\n", spec.program);
            if let Err(we) = std::fs::write(&first_log, &reason) {
                eprintln!(
                    "WARNING: {} (the reason could not be kept in {}: {we})",
                    reason.trim_end(),
                    first_log.display()
                );
            }
            return Ok(Ended::NotStarted);
        }
    };
    let pgid = child.id();
    let start = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status
                    .code()
                    .or_else(|| status.signal().map(|s| 128 + s))
                    .unwrap_or(1);
                break Ended::Exited { code };
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!(
                    "WARNING: verify: could not wait for `{}`: {e}",
                    spec.program
                );
                let _ = child.wait();
                break Ended::Exited { code: 1 };
            }
        }
        if cancelled() {
            end_group(&mut child, pgid);
            break Ended::Cancelled;
        }
        if let Some(limit) = spec.timeout {
            if start.elapsed() >= limit {
                end_group(&mut child, pgid);
                break Ended::TimedOut {
                    secs: limit.as_secs(),
                };
            }
        }
        thread::sleep(POLL);
    };
    // A background process the command left may hold the pipe open: drain for a while, then
    // read the spool as it is (the thread keeps appending until that process exits).
    let deadline = Instant::now() + DRAIN_GRACE;
    for (h, rx) in drains {
        let left = deadline.saturating_duration_since(Instant::now());
        if rx.recv_timeout(left).is_ok() {
            let _ = h.join();
        }
    }
    Ok(ended)
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    #[test]
    fn a_read_error_is_marked_in_the_spool() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("out.log");
        // Reading a directory fails (EISDIR) on unix after a successful open.
        let from = File::open(dir.path()).unwrap();
        drain(from, File::create(&spool).unwrap());
        let text = std::fs::read_to_string(&spool).unwrap();
        assert!(text.contains(OUTPUT_ERROR_MARKER), "{text}");
        assert!(
            text.contains("could not read the command's output"),
            "{text}"
        );
    }

    #[test]
    fn a_clean_copy_has_no_marker() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("in");
        let spool = dir.path().join("out.log");
        std::fs::write(&src, "hello\n").unwrap();
        drain(File::open(&src).unwrap(), File::create(&spool).unwrap());
        assert_eq!(std::fs::read_to_string(&spool).unwrap(), "hello\n");
    }
}
