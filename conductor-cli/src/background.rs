//! Background workflow execution for Unix systems.
//!
//! When `conductor workflow run --background` (or `--wait`) is used, the CLI
//! starts a fresh copy of itself (same arguments, minus `--background`, plus a
//! hidden `--background-notify-fd <fd>`) in a new session, and reads the
//! workflow run ID back through a pipe. The parent prints the ID and exits
//! immediately, or with `--wait` waits on the run like `workflow wait`.
//!
//! # Process boundary
//!
//! - **Parent** ([`spawn_background_workflow`]): starts the child, reads the run
//!   ID (or an `ERROR:` line) from the pipe, returns.
//! - **Child** ([`run_as_background_child`]): resolves the same workflow, starts
//!   it, writes the run ID to the pipe, redirects stdio to `/dev/null`, drives the
//!   workflow to completion and exits.
//!
//! # MCP server runs
//!
//! `conductor mcp serve` starts runs the same way, through the hidden
//! `workflow launch-detached --notify-fd <fd>` subcommand ([`spawn_detached`]):
//! the server validates and resolves the target, then execs the installed
//! binary with a [`LaunchSpec`] on stdin. The run therefore uses the binary
//! installed when it started and survives the server being restarted (#3124).
//! The subcommand name, the spec and the reply line are contracts between
//! builds, because the server and the binary it execs can differ.
//!
//! # Why not `fork()`
//!
//! The parent has the SQLite database open when it starts the child. After a
//! `fork()` the child inherits SQLite's per-process state for that file (inode
//! and WAL shared-memory bookkeeping) without the POSIX locks it describes, and
//! a "fresh" connection opened in the child reuses that state. With other
//! processes active in the WAL, the child's writes then fail with
//! `SQLITE_PROTOCOL` ("locking protocol"). See #3051. Starting a new process
//! with exec gives the child a clean SQLite state; SQLite opens its files with
//! `O_CLOEXEC`, so the parent's database descriptors are not inherited.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub(crate) mod launch;

use conductor_core::agent::AgentManager;
use conductor_core::queue::runkon::launcher::{RunResume, RunStart};
use conductor_core::workflow::{
    drive_pending_run, execute_workflow_standalone, resume_run_in_pools,
    resume_workflow_standalone, PendingRunStart, WorkflowExecStandalone, WorkflowResumeStandalone,
};

/// Hidden flag that marks the re-executed child and names its pipe fd.
pub const NOTIFY_FD_FLAG: &str = "--background-notify-fd";

/// The arguments for the background child: the parent's own arguments without
/// `--background`, plus [`NOTIFY_FD_FLAG`] and the pipe's write fd.
fn child_args(
    parent_args: impl IntoIterator<Item = std::ffi::OsString>,
    write_fd: i32,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = parent_args
        .into_iter()
        .filter(|a| a != "--background")
        .collect();
    args.push(NOTIFY_FD_FLAG.into());
    args.push(write_fd.to_string().into());
    args
}

/// The notify fd when this process is the background child, i.e. when it was
/// started with [`NOTIFY_FD_FLAG`].
pub fn notify_fd(command: &crate::commands::Commands) -> Option<i32> {
    use crate::commands::{Commands, WorkflowCommands};
    match command {
        Commands::Workflow {
            command:
                WorkflowCommands::Run {
                    background_notify_fd,
                    ..
                },
        } => *background_notify_fd,
        Commands::Workflow {
            command: WorkflowCommands::LaunchDetached { notify_fd },
        } => Some(*notify_fd),
        _ => None,
    }
}

/// What the MCP server sends to `workflow launch-detached` on stdin: the
/// already-resolved target of a run or resume.
///
/// **This is a contract between builds.** The server execs whatever `conductor`
/// is installed, which may be older or newer than itself. So there is no
/// `deny_unknown_fields`, and every field added later needs `#[serde(default)]`
/// (or must be an `Option`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchSpec {
    Run {
        workflow_name: String,
        #[serde(default)]
        worktree_id: Option<String>,
        working_dir: String,
        repo_path: String,
        #[serde(default)]
        ticket_id: Option<String>,
        #[serde(default)]
        repo_id: Option<String>,
        #[serde(default)]
        inputs: HashMap<String, String>,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        target_label: Option<String>,
        #[serde(default)]
        db_path: Option<PathBuf>,
        /// The usage admission decision the server already made; the child
        /// doesn't check again.
        #[serde(default)]
        usage_admission: Option<conductor_core::usage::admission::AdmissionDecision>,
    },
    Resume {
        run_id: String,
        #[serde(default)]
        from_step: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        db_path: Option<PathBuf>,
        #[serde(default)]
        usage_admission: Option<conductor_core::usage::admission::AdmissionDecision>,
        /// The place and pool runkon's queue gives the resumed run (#4020).
        #[serde(default)]
        queue: Option<RunResume>,
        /// The queue's build of the run's base branch (#4752): the run's script steps get it as
        /// `CONDUCTOR_BRANCH_BUILD`. An older child ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_build: Option<PathBuf>,
    },
    /// Drive a run whose row exists already, `pending` (#4020). Its own kind, and not a field of
    /// `Run`: a binary that predates it refuses the spec, where an ignored field would make it
    /// create a second run.
    Start {
        run_id: String,
        start: RunStart,
        #[serde(default)]
        db_path: Option<PathBuf>,
        /// As `Resume`'s (#4752).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_build: Option<PathBuf>,
    },
}

/// Prefix of the line the child sends instead of a run ID when it fails to start.
const ERROR_PREFIX: &str = "ERROR:";

/// The pipe line reporting a startup failure; newlines are flattened so the
/// parent reads it as one line.
fn error_line(msg: &str) -> String {
    format!("{ERROR_PREFIX}{}\n", msg.replace('\n', " "))
}

/// Write one line to the parent's pipe and close the child's end.
fn send_to_parent(write_fd: i32, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    // SAFETY: write_fd came from the parent's pipe via NOTIFY_FD_FLAG and is
    // used nowhere else; the File takes ownership and closes it on drop.
    let mut pipe = unsafe { std::fs::File::from_raw_fd(write_fd) };
    pipe.write_all(line.as_bytes())
}

/// Report a failure that happened before [`run_as_background_child`] took over
/// (opening the database, resolving the repo, worktree or workflow) to the
/// waiting parent, since this process has no visible stdio.
pub fn report_startup_error(write_fd: i32, err: &anyhow::Error) {
    // Best effort: this process is already exiting with `err`, and with no
    // visible stdio there is nowhere else to report a failed write.
    let _ = send_to_parent(write_fd, &error_line(&format!("{err:#}")));
}

/// A started detached child, after it reported its run ID.
#[derive(Debug)]
pub struct DetachedChild {
    pub run_id: String,
    /// The child's `<version> <sha>`, when it reported one (older builds don't).
    pub build: Option<String>,
    /// Kept so a long-lived parent can `wait()` on it and not leave a zombie.
    pub child: Child,
}

/// Start this same `conductor workflow run` invocation as a detached background
/// process and wait for it to report the run ID. Returns the run ID string.
///
/// `extra_args` are appended to the child's arguments (the usage admission
/// decision the parent made, so the child doesn't probe again).
pub fn spawn_background_workflow(extra_args: &[OsString]) -> Result<String> {
    let exe = std::env::current_exe().context("Failed to locate the conductor executable")?;
    let mut parent_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    parent_args.extend(extra_args.iter().cloned());
    let started = spawn_detached(&exe, |write_fd| child_args(parent_args, write_fd), None)?;
    Ok(started.run_id)
}

/// Exec `exe` in a new session with the arguments `make_args(notify_fd)` builds,
/// optionally feed it `stdin_payload`, and wait for it to report the run ID (or
/// an `ERROR:` line) on the notify pipe.
///
/// The child's stdout and stderr are `/dev/null`. With a payload, stdin is a
/// pipe the payload is written to and then closed (so the child can read to
/// EOF); without one it is `/dev/null`.
pub fn spawn_detached(
    exe: &Path,
    make_args: impl FnOnce(i32) -> Vec<OsString>,
    stdin_payload: Option<&[u8]>,
) -> Result<DetachedChild> {
    // Create a pipe for the child to send the run ID back to the parent.
    let mut fds = [0i32; 2];
    // SAFETY: `pipe` writes two valid file descriptors into `fds`. We check the
    // return value before using them.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        anyhow::bail!("pipe() failed: {}", std::io::Error::last_os_error());
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // The child only needs the write end; keep the read end out of it.
    // SAFETY: read_fd is a valid fd from pipe().
    if unsafe { libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        let err = std::io::Error::last_os_error();
        // SAFETY: both fds are valid fds from pipe().
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        anyhow::bail!("fcntl(FD_CLOEXEC) on the notify pipe failed: {err}");
    }

    let mut cmd = Command::new(exe);
    // The engine isn't an agent, also when an agent's shell started it (#3999), and it builds in
    // its own worktree's `target/` (#4673): a detached run is started without them, whoever
    // starts it.
    crate::run_env::remove_from(&mut cmd);
    cmd.args(make_args(write_fd))
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach from the controlling terminal so the workflow survives if the
    // parent's terminal closes.
    // SAFETY: setsid() is async-signal-safe, which is all pre_exec allows.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();

    // Close the write end in the parent whether or not the spawn worked, so the
    // read below sees EOF once the child closes its copy.
    // SAFETY: write_fd is a valid fd from pipe().
    unsafe {
        libc::close(write_fd);
    }
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            // SAFETY: read_fd is a valid fd from pipe().
            unsafe {
                libc::close(read_fd);
            }
            anyhow::bail!("Failed to start {}: {e}", exe.display());
        }
    };

    if let Some(payload) = stdin_payload {
        use std::io::Write;
        // Dropping the handle closes the pipe, which is the child's EOF. A
        // failed write means the child already exited; the reply read below
        // reports how.
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload);
        }
    }

    // Wrap the read end in a File so Rust manages its lifetime.
    // SAFETY: read_fd is a valid fd from pipe(); ownership transfers to File.
    let read_file = unsafe { std::fs::File::from_raw_fd(read_fd) };
    match read_child_reply(BufReader::new(read_file))? {
        ChildReply::RunId { id, build } => Ok(DetachedChild {
            run_id: id,
            build,
            child,
        }),
        ChildReply::Error(msg) => anyhow::bail!("Background workflow failed to start: {msg}"),
        ChildReply::Nothing => {
            // The child closed the pipe without reporting (crash, signal, exec
            // failure). It has no visible output, so report how it exited.
            let how = match child.wait() {
                Ok(status) => status.to_string(),
                Err(e) => format!("unknown ({e})"),
            };
            anyhow::bail!(
                "Background process {} exited without sending a run ID ({how}). \
                 If that conductor is older than the one starting it, it may not know \
                 the `workflow launch-detached` command; reinstall it (`conductor dev reinstall`).",
                exe.display()
            )
        }
    }
}

/// What the background child sent on the notify pipe.
#[derive(Debug, PartialEq)]
enum ChildReply {
    /// The run ID, plus the child's build when it reported one.
    RunId {
        id: String,
        build: Option<String>,
    },
    Error(String),
    /// The pipe closed without a line.
    Nothing,
}

/// Read the child's first line: `<run id>` optionally followed by the child's
/// build (`<version> <sha>`), or an error prefixed with [`ERROR_PREFIX`]. The
/// build is optional so a child from before it was added still parses.
fn read_child_reply(mut reader: impl BufRead) -> Result<ChildReply> {
    // A ULID is 26 chars; errors are short strings.
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .context("Failed to read run ID from background process")?;

    let line = line.trim();
    Ok(if line.is_empty() {
        ChildReply::Nothing
    } else if let Some(msg) = line.strip_prefix(ERROR_PREFIX) {
        ChildReply::Error(msg.trim().to_string())
    } else {
        let (id, build) = match line.split_once(char::is_whitespace) {
            Some((id, rest)) => (id, Some(rest.trim()).filter(|b| !b.is_empty())),
            None => (line, None),
        };
        ChildReply::RunId {
            id: id.to_string(),
            build: build.map(str::to_string),
        }
    })
}

/// The message of a thread panic payload, for the failed run's recorded error.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned());
    match detail {
        Some(msg) => format!("Background workflow thread panicked: {msg}"),
        None => "Background workflow thread panicked".to_string(),
    }
}

/// The run ID slot the child shares with the engine thread.
type RunIdPair = Arc<(Mutex<Option<String>>, Condvar)>;

/// Entry point for the re-executed background child: starts the workflow,
/// writes the run ID (or an error) to `write_fd`, then drives the workflow to
/// completion.
///
/// This function never returns -- it calls `std::process::exit`.
pub fn run_as_background_child(
    mut params: WorkflowExecStandalone,
    db_path: Option<PathBuf>,
    write_fd: i32,
) -> ! {
    // When execute_workflow creates the run record, it writes the ID into the
    // Mutex and signals the Condvar -- all synchronously within execute_workflow
    // before any steps execute.
    let notify_pair: RunIdPair = Arc::new((Mutex::new(None), Condvar::new()));
    params.run_id_notify = Some(Arc::clone(&notify_pair));
    // WorkflowExecStandalone is Send (all owned types + Arc), and
    // execute_workflow_standalone opens its own DB connection.
    drive_detached(
        notify_pair,
        true,
        Duration::from_secs(30),
        db_path,
        write_fd,
        move || execute_workflow_standalone(&params).map(|_| ()),
    )
}

/// Entry point for the child of a detached resume: like
/// [`run_as_background_child`], except the run ID is already known, so it
/// waits briefly only to catch a startup failure. `queue` is the place and pool
/// runkon's queue gives the run.
///
/// This function never returns -- it calls `std::process::exit`.
pub fn resume_as_background_child(
    params: WorkflowResumeStandalone,
    queue: Option<RunResume>,
    db_path: Option<PathBuf>,
    write_fd: i32,
) -> ! {
    let notify_pair: RunIdPair = Arc::new((
        Mutex::new(Some(params.workflow_run_id.clone())),
        Condvar::new(),
    ));
    drive_detached(
        notify_pair,
        false,
        Duration::from_secs(2),
        db_path,
        write_fd,
        move || {
            match &queue {
                Some(resume) => resume_run_in_pools(&params, resume),
                None => resume_workflow_standalone(&params),
            }
            .map(|_| ())
        },
    )
}

/// Entry point for the child that drives a run whose row exists already (#4020): like
/// [`resume_as_background_child`], the run ID is known. A run another process has taken by now
/// is left to it.
///
/// This function never returns -- it calls `std::process::exit`.
pub fn start_as_background_child(
    pending: PendingRunStart,
    db_path: Option<PathBuf>,
    write_fd: i32,
) -> ! {
    let notify_pair: RunIdPair =
        Arc::new((Mutex::new(Some(pending.run_id.clone())), Condvar::new()));
    drive_detached(
        notify_pair,
        false,
        Duration::from_secs(2),
        db_path,
        write_fd,
        move || drive_pending_run(&pending).map(|_| ()),
    )
}

/// Shared child-side driver. Runs `exec` on a thread, waits up to `wait` for
/// the run ID (when `wait_for_id`) or a startup error, reports the outcome on
/// `write_fd`, then redirects stdio and waits for `exec` to finish.
fn drive_detached(
    notify_pair: RunIdPair,
    wait_for_id: bool,
    wait: Duration,
    db_path: Option<PathBuf>,
    write_fd: i32,
    exec: impl FnOnce() -> conductor_core::error::Result<()> + Send + 'static,
) -> ! {
    // Slot to capture early startup errors (before the run record is created).
    let error_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let error_slot_bg = Arc::clone(&error_slot);
    let notify_pair_bg = Arc::clone(&notify_pair);

    // Returns Ok(()) on success or Err(error_string) so the main thread can
    // detect post-notification failures and clean up the DB.
    // The bool is `should_fail_run_after(err)`, decided where the error type
    // is still known.
    let exec_handle = std::thread::spawn(move || -> std::result::Result<(), (String, bool)> {
        match exec() {
            Ok(()) => Ok(()),
            Err(e) => {
                let fail_run = should_fail_run_after(&e);
                let msg = e.to_string();
                *error_slot_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                // Wake the main thread so it can surface the error. Taking the
                // lock first means the wakeup can't fall between the waiter's
                // check and its wait.
                let _guard = notify_pair_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                notify_pair_bg.1.notify_one();
                Err((msg, fail_run))
            }
        }
    });

    // Wait for the run ID / a startup error, up to `wait`.
    let (lock, cvar) = notify_pair.as_ref();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _timed_out) = cvar
        .wait_timeout_while(guard, wait, |v| {
            (!wait_for_id || v.is_none())
                && error_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
        })
        .unwrap_or_else(|e| e.into_inner());

    // Build the line to send through the pipe.
    let run_id = guard.clone();
    let (line, is_error) = if let Some(err) = error_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        (error_line(err), true)
    } else {
        match guard.as_ref() {
            Some(id) => (
                format!(
                    "{id} {} {}\n",
                    conductor_core::build_info::VERSION,
                    conductor_core::build_info::get().git_sha
                ),
                false,
            ),
            None => (
                error_line(&format!(
                    "Timed out waiting for workflow run ID ({}s)",
                    wait.as_secs()
                )),
                true,
            ),
        }
    };
    // Drop the guard before writing to avoid holding the lock.
    drop(guard);

    if let Err(e) = send_to_parent(write_fd, &line) {
        // The parent never learns the run ID and would otherwise wait on this
        // process for the whole workflow. Fail the run and exit now.
        if let (false, Some(id)) = (is_error, run_id.as_deref()) {
            cleanup_failed_run_or_log(
                db_path.as_deref(),
                id,
                &format!("could not report the run ID to the CLI: {e}"),
            );
        }
        std::process::exit(1);
    }

    // If we sent an error, exit immediately.
    if is_error {
        std::process::exit(1);
    }

    // Redirect stdio to /dev/null now that the parent has the run ID.
    redirect_stdio_to_devnull();

    // Wait for the workflow execution thread to finish.
    let exec_result = exec_handle.join();

    // Check if the exec thread returned an error (or panicked) AFTER we
    // already sent the run ID to the parent. In that case the workflow_run
    // row exists in the DB but may still be in pending/running status. We
    // must mark it (and the parent agent run) as failed.
    // The run ID was set in the notify pair before the parent was notified.
    let run_id = notify_pair
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let error_msg = match &exec_result {
        Ok(Ok(())) => None,
        // Another process took the run over (#3435): it owns the run's status
        // now, so writing `failed` here would overwrite its result.
        // stdio is /dev/null by now, so append the message to the run's log
        // file, which outlives this process, and exit with the lease-lost code
        // so a wrapper can tell this from a real failure.
        Ok(Err((e, false))) => {
            log_lease_lost(run_id.as_deref(), e);
            std::process::exit(lease_lost_exit_code())
        }
        Ok(Err((e, true))) => Some(e.clone()),
        Err(payload) => Some(panic_message(payload.as_ref())),
    };

    if let Some(error_msg) = error_msg {
        if let Some(run_id) = run_id {
            // Best-effort cleanup: open a fresh DB connection and mark the
            // workflow run + parent agent run as failed. Errors go to the
            // run's log file.
            cleanup_failed_run_or_log(db_path.as_deref(), &run_id, &error_msg);
        }

        std::process::exit(1);
    }

    std::process::exit(0);
}

/// Whether the detached child should mark the run failed after `err`.
///
/// A lost lease means another process claimed the run and is executing it, so
/// the child must leave the run and its parent agent run alone (#3435).
fn should_fail_run_after(err: &conductor_core::error::ConductorError) -> bool {
    !matches!(
        err,
        conductor_core::error::ConductorError::WorkflowLeaseLost
    )
}

/// Exit code of a detached child that lost its run's lease.
fn lease_lost_exit_code() -> i32 {
    conductor_core::error::ConductorError::WorkflowLeaseLost.exit_code()
}

/// Best-effort: append why this process stopped to the run's log file.
fn log_lease_lost(run_id: Option<&str>, msg: &str) {
    if let Some(run_id) = run_id {
        append_run_log(
            run_id,
            &format!("run stopped: {msg}; another process owns it"),
        );
    }
}

/// Best-effort: append a line to the run's log file, which outlives this process.
fn append_run_log(run_id: &str, line: &str) {
    use std::io::Write;
    let Ok(path) = conductor_core::config::workflow_log_path(run_id) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Run [`cleanup_failed_run`]; record a failure in the run's log file, since stdio may
/// already be `/dev/null` and nothing else can act on it.
fn cleanup_failed_run_or_log(db_path: Option<&Path>, workflow_run_id: &str, error_msg: &str) {
    if let Err(e) = cleanup_failed_run(db_path, workflow_run_id, error_msg) {
        append_run_log(
            workflow_run_id,
            &format!("failed to end workflow run {workflow_run_id}: {e}"),
        );
    }
}

/// Best-effort cleanup when a background workflow fails after the run ID
/// was already sent to the parent process.
///
/// Opens a fresh DB connection (the exec thread's connection may be in an
/// inconsistent state) and ends the workflow run with [`fail_workflow_run`]'s guard:
/// a live run becomes `failed`, a `cancelling` run becomes `cancelled`, and a run that
/// already ended keeps its status. The parent agent run is marked failed when the
/// workflow run is `failed` (written or kept) and cancelled when `cancelled` was written;
/// otherwise it is left untouched. `db_path` is the database the run uses; `None` is the
/// default one.
///
/// [`fail_workflow_run`]: conductor_core::workflow::fail_workflow_run
fn cleanup_failed_run(
    db_path: Option<&Path>,
    workflow_run_id: &str,
    error_msg: &str,
) -> conductor_core::error::Result<()> {
    use conductor_core::workflow::{FailedRunWrite, WorkflowRunStatus};

    let db_path = db_path
        .map(Path::to_path_buf)
        .unwrap_or_else(conductor_core::config::db_path);
    let conn = conductor_core::db::open_database(&db_path)?;

    let FailedRunWrite {
        parent_run_id,
        status,
        written,
    } = conductor_core::workflow::fail_workflow_run(&conn, workflow_run_id, error_msg)?;

    // Bring the parent agent run in line with the workflow run.
    let agent_mgr = AgentManager::new(&conn);
    match status {
        WorkflowRunStatus::Failed => agent_mgr.update_run_failed(&parent_run_id, error_msg)?,
        WorkflowRunStatus::Cancelled if written => {
            agent_mgr.update_run_cancelled(&parent_run_id)?
        }
        _ => {}
    }
    Ok(())
}

/// Redirect stdin, stdout, and stderr to `/dev/null`.
///
/// Called after the run ID has been sent through the pipe so the detached child
/// does not hold the terminal's file descriptors open.
fn redirect_stdio_to_devnull() {
    // SAFETY: We open /dev/null (always available on Unix) and dup2 it onto the
    // standard file descriptors. This is standard Unix daemonization practice.
    unsafe {
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if devnull < 0 {
            return; // Best effort -- don't crash the workflow over this.
        }
        libc::dup2(devnull, 0); // stdin
        libc::dup2(devnull, 1); // stdout
        libc::dup2(devnull, 2); // stderr
        if devnull > 2 {
            libc::close(devnull);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::queue::runkon::launcher::{PhaseLaunch, ResumeReason};
    use std::ffi::OsString;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn child_args_drops_background_and_adds_notify_fd() {
        let args = child_args(
            os(&[
                "workflow",
                "run",
                "review-pr",
                "repo",
                "wt",
                "--background",
                "--input",
                "k=v",
            ]),
            7,
        );
        assert_eq!(
            args,
            os(&[
                "workflow",
                "run",
                "review-pr",
                "repo",
                "wt",
                "--input",
                "k=v",
                NOTIFY_FD_FLAG,
                "7"
            ])
        );
    }

    fn parse(args: Vec<OsString>) -> clap::error::Result<crate::commands::Cli> {
        use clap::Parser;
        let mut full = os(&["conductor"]);
        full.extend(args);
        crate::commands::Cli::try_parse_from(full)
    }

    #[test]
    fn child_args_round_trip_through_clap() {
        let parent = os(&["workflow", "run", "review-pr", "repo", "wt", "--background"]);
        let cli = parse(child_args(parent, 9)).expect("child args must parse");
        match cli.command {
            crate::commands::Commands::Workflow {
                command:
                    crate::commands::WorkflowCommands::Run {
                        background,
                        background_notify_fd,
                        ..
                    },
            } => {
                assert!(
                    !background,
                    "the child must not start another background process"
                );
                assert_eq!(background_notify_fd, Some(9));
            }
            _ => panic!("expected `workflow run`"),
        }
        assert_eq!(
            notify_fd(
                &parse(child_args(os(&["workflow", "run", "x", "r", "w"]), 4))
                    .unwrap()
                    .command
            ),
            Some(4)
        );
    }

    /// `--wait` stays in the child's arguments (with its wait flags): the child
    /// must still parse them, and its notify fd takes precedence (#3690).
    #[test]
    fn child_args_of_a_wait_run_parse_with_the_notify_fd() {
        let parent = os(&[
            "workflow",
            "run",
            "review-pr",
            "repo",
            "wt",
            "--wait",
            "--json",
            "--timeout",
            "5",
        ]);
        let cli = parse(child_args(parent, 6)).expect("child args must parse");
        match cli.command {
            crate::commands::Commands::Workflow {
                command:
                    crate::commands::WorkflowCommands::Run {
                        wait,
                        json,
                        timeout,
                        background_notify_fd,
                        ..
                    },
            } => {
                assert!(wait);
                assert!(json);
                assert_eq!(timeout, Some(5));
                assert_eq!(background_notify_fd, Some(6));
            }
            _ => panic!("expected `workflow run`"),
        }
    }

    #[test]
    fn wait_conflicts_with_background_and_wait_flags_need_wait() {
        let base = ["workflow", "run", "x", "r", "w"];
        let with = |extra: &[&str]| {
            let mut v: Vec<&str> = base.to_vec();
            v.extend_from_slice(extra);
            parse(os(&v))
        };
        assert!(with(&["--wait", "--background"]).is_err());
        for flag in [
            &["--json"][..],
            &["--through-gates"],
            &["--timeout", "5"],
            &["--stall-after", "5"],
        ] {
            assert!(with(flag).is_err(), "{flag:?} must require --wait");
            let mut waited = vec!["--wait"];
            waited.extend_from_slice(flag);
            assert!(with(&waited).is_ok(), "{flag:?} must parse with --wait");
        }
    }

    /// `<repo> --pr N` targets the PR's linked worktree; `--pr` still conflicts
    /// with a worktree.
    #[test]
    fn pr_parses_with_a_positional_repo_but_not_a_worktree() {
        assert!(parse(os(&["workflow", "run", "x", "r", "--pr", "42", "--wait"])).is_ok());
        assert!(parse(os(&["workflow", "run", "x", "r", "w", "--pr", "42"])).is_err());
    }

    #[test]
    fn notify_fd_conflicts_with_background() {
        let err = parse(os(&[
            "workflow",
            "run",
            "x",
            "r",
            "w",
            "--background",
            NOTIFY_FD_FLAG,
            "3",
        ]));
        assert!(
            err.is_err(),
            "--background and the notify fd must be mutually exclusive"
        );
    }

    #[test]
    fn notify_fd_is_none_for_a_normal_run() {
        let cli = parse(os(&["workflow", "run", "x", "r", "w"])).unwrap();
        assert_eq!(notify_fd(&cli.command), None);
    }

    fn reply(s: &str) -> ChildReply {
        read_child_reply(std::io::Cursor::new(s.to_string())).unwrap()
    }

    #[test]
    fn read_child_reply_returns_the_id() {
        assert_eq!(
            reply("01M5HXSKQ2VZ2052WAQ89AYSYW\n"),
            ChildReply::RunId {
                id: "01M5HXSKQ2VZ2052WAQ89AYSYW".into(),
                build: None
            }
        );
    }

    #[test]
    fn read_child_reply_returns_the_build_when_sent() {
        assert_eq!(
            reply("01M5HXSKQ2VZ2052WAQ89AYSYW 0.19.0 abc1234\n"),
            ChildReply::RunId {
                id: "01M5HXSKQ2VZ2052WAQ89AYSYW".into(),
                build: Some("0.19.0 abc1234".into())
            }
        );
    }

    #[test]
    fn read_child_reply_surfaces_child_errors() {
        assert_eq!(
            reply("ERROR:worktree 'wt' not found\n"),
            ChildReply::Error("worktree 'wt' not found".into())
        );
    }

    #[test]
    fn read_child_reply_reports_a_silent_exit() {
        assert_eq!(reply(""), ChildReply::Nothing);
    }

    #[test]
    fn send_to_parent_reports_a_failed_write() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // No reader: the write fails with EPIPE (Rust ignores SIGPIPE).
        unsafe { libc::close(fds[0]) };
        assert!(send_to_parent(fds[1], "01M5HXSKQ2VZ2052WAQ89AYSYW\n").is_err());
    }

    #[test]
    fn report_startup_error_writes_one_error_line() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let err = anyhow::anyhow!("repo 'r'\nnot found").context("loading target");
        report_startup_error(fds[1], &err);
        let read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        assert_eq!(
            read_child_reply(BufReader::new(read)).unwrap(),
            ChildReply::Error("loading target: repo 'r' not found".into())
        );
    }

    #[test]
    fn read_child_reply_ignores_trailing_whitespace_after_the_id() {
        assert_eq!(
            reply("01M5HXSKQ2VZ2052WAQ89AYSYW  \n"),
            ChildReply::RunId {
                id: "01M5HXSKQ2VZ2052WAQ89AYSYW".into(),
                build: None
            }
        );
    }

    /// `sh -c <script>` as the detached child, with the notify fd as `$FD`.
    fn sh_child(script: &'static str) -> Result<DetachedChild> {
        spawn_detached(
            Path::new("/bin/sh"),
            move |fd| vec!["-c".into(), script.replace("$FD", &fd.to_string()).into()],
            None,
        )
    }

    #[test]
    fn spawn_detached_reports_a_child_that_exits_without_replying() {
        let err = sh_child("exit 0").unwrap_err();
        assert!(
            err.to_string().contains("exited without sending a run ID"),
            "{err:#}"
        );
    }

    #[test]
    fn spawn_detached_returns_the_run_id_and_build() {
        let mut started = sh_child("echo 'RUN1 0.19.0 abc1234' >&$FD").unwrap();
        assert_eq!(started.run_id, "RUN1");
        assert_eq!(started.build.as_deref(), Some("0.19.0 abc1234"));
        started.child.wait().unwrap();
    }

    /// A run the queue runner starts has a session, and so a process group, of its own: ending
    /// the runner's process group, as launchd may when it stops the runner's agent, doesn't end
    /// the run (#4597).
    #[test]
    fn a_detached_run_has_a_session_and_a_process_group_of_its_own() {
        // It replies, lets the pipe go and stays up.
        let script = "echo 'RUN1 0.19.0 abc1234' >&$FD; eval \"exec $FD>&-\"; exec sleep 30";
        let mut started = sh_child(script).unwrap();
        let pid = libc::pid_t::try_from(started.child.id()).unwrap();
        // SAFETY: getsid and getpgid only read the process table.
        let (sid, pgid) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        // SAFETY: as above, for this process.
        let (own_sid, own_pgid) = unsafe { (libc::getsid(0), libc::getpgid(0)) };
        started.child.kill().unwrap();
        started.child.wait().unwrap();
        assert_eq!(sid, pid, "the run leads a session of its own");
        assert_eq!(pgid, pid, "and a process group of its own");
        assert_ne!(sid, own_sid);
        assert_ne!(pgid, own_pgid);
    }

    #[test]
    fn spawn_detached_surfaces_a_child_error_line() {
        let err = sh_child("echo 'ERROR:no such workflow' >&$FD").unwrap_err();
        assert!(err.to_string().contains("no such workflow"), "{err:#}");
    }

    #[test]
    fn spawn_detached_feeds_the_payload_to_stdin_and_closes_it() {
        // The child reads the payload to EOF and echoes it back as its reply.
        let mut started = spawn_detached(
            Path::new("/bin/sh"),
            |fd| {
                vec![
                    "-c".into(),
                    format!("read line; cat >/dev/null; echo \"$line\" >&{fd}").into(),
                ]
            },
            Some(b"RUN2 1.0 sha\n"),
        )
        .unwrap();
        assert_eq!(started.run_id, "RUN2");
        assert_eq!(started.build.as_deref(), Some("1.0 sha"));
        started.child.wait().unwrap();
    }

    #[test]
    fn panic_message_includes_the_payload() {
        let p = std::thread::spawn(|| panic!("boom {}", 1))
            .join()
            .unwrap_err();
        assert_eq!(
            panic_message(p.as_ref()),
            "Background workflow thread panicked: boom 1"
        );
        let p = std::thread::spawn(|| panic!("static boom"))
            .join()
            .unwrap_err();
        assert_eq!(
            panic_message(p.as_ref()),
            "Background workflow thread panicked: static boom"
        );
        assert_eq!(panic_message(&42u32), "Background workflow thread panicked");
    }

    #[test]
    fn cleanup_failed_run_fails_the_run_in_the_given_database_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("scratch.db");
        let conn = conductor_core::db::open_database(&db).unwrap();
        let parent = AgentManager::new(&conn)
            .create_run(None, "workflow", None)
            .unwrap();
        let run = conductor_core::workflow::create_workflow_run(
            &conn, "wf", None, &parent.id, false, "manual", None,
        )
        .unwrap();

        cleanup_failed_run(Some(&db), &run.id, "engine exploded").unwrap();

        let status = conductor_core::workflow::get_workflow_run_status(&conn, &run.id).unwrap();
        assert_eq!(status.as_deref(), Some("failed"));
        let agent = AgentManager::new(&conn)
            .get_run(&parent.id)
            .unwrap()
            .unwrap();
        assert_eq!(agent.status.to_string(), "failed");
    }

    /// A tempdir database holding a parent agent run and a workflow run set to `status`.
    fn cleanup_fixture(
        status: conductor_core::workflow::WorkflowRunStatus,
    ) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("scratch.db");
        let conn = conductor_core::db::open_database(&db).unwrap();
        let parent = AgentManager::new(&conn)
            .create_run(None, "workflow", None)
            .unwrap();
        let run = conductor_core::workflow::create_workflow_run(
            &conn, "wf", None, &parent.id, false, "manual", None,
        )
        .unwrap();
        conductor_core::workflow::update_workflow_status(&conn, &run.id, status, None, None)
            .unwrap();
        (dir, db, parent.id, run.id.clone())
    }

    /// Run `cleanup_failed_run` on a workflow run that starts as `start`; return the
    /// workflow run's and the agent run's statuses afterwards.
    fn cleanup_from(start: conductor_core::workflow::WorkflowRunStatus) -> (String, String) {
        let (_dir, db, parent_id, run_id) = cleanup_fixture(start);

        cleanup_failed_run(Some(&db), &run_id, "process ended").unwrap();

        let conn = conductor_core::db::open_database(&db).unwrap();
        let wf = conductor_core::workflow::get_workflow_run_status(&conn, &run_id)
            .unwrap()
            .unwrap();
        let agent = AgentManager::new(&conn)
            .get_run(&parent_id)
            .unwrap()
            .unwrap();
        (wf, agent.status.to_string())
    }

    #[test]
    fn cleanup_failed_run_leaves_the_agent_run_of_a_kept_completed_run() {
        let (wf, agent) = cleanup_from(conductor_core::workflow::WorkflowRunStatus::Completed);
        assert_eq!(wf, "completed");
        assert_eq!(agent, "running");
    }

    #[test]
    fn cleanup_failed_run_leaves_the_agent_run_of_a_kept_cancelled_run() {
        let (wf, agent) = cleanup_from(conductor_core::workflow::WorkflowRunStatus::Cancelled);
        assert_eq!(wf, "cancelled");
        assert_eq!(agent, "running");
    }

    #[test]
    fn cleanup_failed_run_fails_the_agent_run_of_a_kept_failed_run() {
        let (wf, agent) = cleanup_from(conductor_core::workflow::WorkflowRunStatus::Failed);
        assert_eq!(wf, "failed");
        assert_eq!(agent, "failed");
    }

    #[test]
    fn cleanup_failed_run_fails_the_agent_run_of_a_running_run() {
        let (wf, agent) = cleanup_from(conductor_core::workflow::WorkflowRunStatus::Running);
        assert_eq!(wf, "failed");
        assert_eq!(agent, "failed");
    }

    #[test]
    fn cleanup_failed_run_cancels_the_agent_run_of_a_cancelling_run() {
        let (wf, agent) = cleanup_from(conductor_core::workflow::WorkflowRunStatus::Cancelling);
        assert_eq!(wf, "cancelled");
        assert_eq!(agent, "cancelled");
    }

    #[test]
    fn cleanup_failed_run_or_log_records_the_error_in_the_run_log() {
        // A directory can't be opened as a database.
        let dir = tempfile::tempdir().unwrap();
        let run_id = conductor_core::new_id();

        cleanup_failed_run_or_log(Some(dir.path()), &run_id, "process ended");

        let path = conductor_core::config::workflow_log_path(&run_id).unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.starts_with(&format!("failed to end workflow run {run_id}: ")));
    }

    #[test]
    fn log_lease_lost_appends_message_to_run_log() {
        let run_id = conductor_core::new_id();
        let path = conductor_core::config::workflow_log_path(&run_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "earlier line\n").unwrap();

        log_lease_lost(Some(&run_id), "lease lost");

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("earlier line\n"));
        assert!(content.ends_with("run stopped: lease lost; another process owns it\n"));
    }

    #[test]
    fn log_lease_lost_without_run_id_or_with_invalid_id_writes_nothing() {
        // Neither call may panic or create a file.
        log_lease_lost(None, "lease lost");
        log_lease_lost(Some("../etc/passwd"), "lease lost");
    }

    #[test]
    fn lease_lost_exit_code_is_68() {
        assert_eq!(lease_lost_exit_code(), 68);
    }

    #[test]
    fn lease_loss_does_not_fail_the_run() {
        use conductor_core::error::ConductorError;
        assert!(!should_fail_run_after(&ConductorError::WorkflowLeaseLost));
        assert!(should_fail_run_after(&ConductorError::WorkflowCancelled));
        assert!(should_fail_run_after(&ConductorError::Workflow("x".into())));
    }

    #[test]
    fn launch_spec_round_trips() {
        let run = LaunchSpec::Run {
            workflow_name: "wf".into(),
            worktree_id: Some("w1".into()),
            working_dir: "/tmp/wt".into(),
            repo_path: "/tmp/repo".into(),
            ticket_id: None,
            repo_id: Some("r1".into()),
            inputs: HashMap::from([("k".to_string(), "v".to_string())]),
            dry_run: true,
            target_label: Some("repo/wt".into()),
            db_path: Some(PathBuf::from("/tmp/db")),
            usage_admission: None,
        };
        let resume = LaunchSpec::Resume {
            run_id: "01X".into(),
            from_step: Some("plan".into()),
            model: None,
            db_path: None,
            usage_admission: None,
            queue: Some(RunResume {
                reason: ResumeReason::Died,
                pool_priority: 3,
                agent_pool: None,
                start_place: None,
                gate_place: None,
            }),
            branch_build: Some(PathBuf::from("/h/branch-builds/r/abc/conductor")),
        };
        let start = LaunchSpec::Start {
            run_id: "01Y".into(),
            start: RunStart {
                launch: PhaseLaunch {
                    workflow: "ticket-to-pr".into(),
                    inputs: HashMap::new(),
                },
                start_place: None,
                agent_pool: None,
                pool_priority: -1,
                gate_place: None,
            },
            db_path: Some(PathBuf::from("/tmp/db")),
            branch_build: None,
        };
        for spec in [run, resume, start] {
            let json = serde_json::to_vec(&spec).unwrap();
            assert_eq!(serde_json::from_slice::<LaunchSpec>(&json).unwrap(), spec);
        }
    }

    #[test]
    fn launch_spec_tolerates_unknown_and_missing_fields() {
        let spec: LaunchSpec = serde_json::from_str(
            r#"{"kind":"run","workflow_name":"wf","working_dir":"/w","repo_path":"/r","from_the_future":1}"#,
        )
        .unwrap();
        match spec {
            LaunchSpec::Run {
                inputs,
                dry_run,
                db_path,
                ..
            } => {
                assert!(inputs.is_empty());
                assert!(!dry_run);
                assert!(db_path.is_none());
            }
            _ => panic!("expected a run spec"),
        }
    }

    #[test]
    fn launch_spec_without_usage_admission_deserializes_to_none() {
        let run: LaunchSpec = serde_json::from_str(
            r#"{"kind":"run","workflow_name":"wf","working_dir":"/w","repo_path":"/r"}"#,
        )
        .unwrap();
        match run {
            LaunchSpec::Run {
                usage_admission, ..
            } => assert!(usage_admission.is_none()),
            _ => panic!("expected a run spec"),
        }
        let resume: LaunchSpec =
            serde_json::from_str(r#"{"kind":"resume","run_id":"01X"}"#).unwrap();
        match resume {
            LaunchSpec::Resume {
                usage_admission, ..
            } => assert!(usage_admission.is_none()),
            _ => panic!("expected a resume spec"),
        }
    }

    #[test]
    fn launch_detached_is_a_hidden_command_with_a_notify_fd() {
        let cli = parse(os(&["workflow", "launch-detached", "--notify-fd", "5"])).unwrap();
        assert_eq!(notify_fd(&cli.command), Some(5));
    }

    #[test]
    fn child_args_keeps_values_that_merely_contain_background() {
        let args = child_args(
            os(&["workflow", "run", "x", "--input", "mode=--background-ish"]),
            3,
        );
        assert!(args.contains(&OsString::from("mode=--background-ish")));
        assert!(!args.contains(&OsString::from("--background")));
    }
}
