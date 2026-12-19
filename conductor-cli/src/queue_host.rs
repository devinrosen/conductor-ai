//! What `conductor queue` and the MCP queue tools share: the commands' messages, the usage check of
//! a start, and starting the runner process itself (#3495).
//!
//! The runner is `conductor queue run --foreground`, detached
//! ([`run_loop`](conductor_core::queue::runkon::run_loop)), and starts its runs with the
//! [`CliQueueLauncher`](crate::queue_launcher::CliQueueLauncher).

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::error::Result as CoreResult;
use conductor_core::queue::runner::{self, RunnerStatus, StopWithdrawn};
use conductor_core::queue::{self, QueueItem};
use conductor_core::repo::Repo;
use conductor_core::usage::admission::{admit_workflow, AdmissionDecision};

/// The usage admission check for starting `workflow` in `repo`. The worktree may not exist yet:
/// the repo checkout locates the definition and any workflows it calls.
pub(crate) fn admit_start(
    conn: &Connection,
    config: &Config,
    workflow: &str,
    repo: &Repo,
) -> CoreResult<AdmissionDecision> {
    let path = &repo.local_path;
    let def = conductor_core::workflow::load_def_by_name(path, path, workflow)?;
    admit_workflow(conn, config, &def, Some(&repo.id), path, path, false)
}

/// `queue retry`: re-queue a failed item, or with `after` make it wait for that queued ticket
/// to merge first (the checks live in [`queue::retry_item_after`]). The one path the CLI and
/// `conductor_queue_retry` share. Returns the message to print.
pub fn retry(
    conn: &Connection,
    spec: &str,
    request: &queue::RetryRequest,
    after: Option<&str>,
) -> anyhow::Result<String> {
    // Read first: once the retry is recorded, nothing may report it as failed.
    let runner = runner::runner_status(conn)?;
    let outcome = queue::retry_item_after(conn, spec, request, &queue::GhIssueCloser, after)?;
    Ok(outcome.message(runner.running))
}

/// `queue fixing`: mark a failed item as being fixed with `note` for `hours`, or with `clear`
/// remove the mark (the checks live in [`queue::mark_fixing`] and [`queue::clear_fixing`]). The
/// one path the CLI and `conductor_queue_fixing` share. Returns the message to print.
pub fn fixing(
    conn: &Connection,
    spec: &str,
    note: Option<&str>,
    hours: Option<u32>,
    clear: bool,
) -> anyhow::Result<String> {
    if clear {
        let item = queue::clear_fixing(conn, spec)?;
        return Ok(format!(
            "Removed the being-fixed mark of {}: it is failed again and needs a person.",
            item.label()
        ));
    }
    let note = note.ok_or_else(|| anyhow::anyhow!("give a note, or clear the mark"))?;
    let item = queue::mark_fixing(conn, spec, note, hours, Utc::now())?;
    let label = item.label();
    let until = item
        .being_fixed
        .as_ref()
        .map(|b| b.until_local())
        .unwrap_or_default();
    Ok(format!(
        "Marked {label} as being fixed until {until}: {note}. It doesn't need a person until \
         then, the queue runner doesn't start it and the items behind it keep waiting. Retry it \
         once it is fixed (which ends the mark), or remove the mark with `conductor queue fixing \
         {label} --clear`.",
        note = note.trim()
    ))
}

/// `queue hold`: hold an item's merge until the queued ticket `after` names merges, or with
/// `clear` end the hold (the checks live in [`queue::hold_item`] and [`queue::clear_hold`]). The
/// one path the CLI and `conductor_queue_hold` share. Returns the message to print.
pub fn hold(
    conn: &Connection,
    spec: &str,
    after: Option<&str>,
    clear: bool,
) -> anyhow::Result<String> {
    if clear {
        let item = queue::clear_hold(conn, spec)?;
        return Ok(format!(
            "Ended the hold on {}'s merge: it merges at its turn once it is approved.",
            item.label()
        ));
    }
    let after = after.ok_or_else(|| anyhow::anyhow!("give --after <ticket>, or clear the hold"))?;
    let outcome = queue::hold_item(conn, spec, after)?;
    let label = outcome.item.label();
    let other = &outcome.after;
    let replaced = outcome
        .replaced
        .as_deref()
        .map(|old| format!(" It replaces the hold after {old}."))
        .unwrap_or_default();
    if outcome.after_done {
        return Ok(format!(
            "{other} is already done, so the hold on {label}'s merge is released at the queue \
             runner's next poll.{replaced}"
        ));
    }
    Ok(format!(
        "Held {label}'s merge until {other} merges. {label} stays {state} and its run goes on; \
         its merge starts once {other} has merged. If {other} fails, needs a person or leaves \
         the queue, {label} is parked as a failed merge once it is approved. End the hold with \
         `conductor queue hold {label} --clear`.{replaced}",
        state = outcome.item.state
    ))
}

/// `queue move`: move `tickets`, as one block in the order given, directly before or after the
/// queued ticket `before` or `after` names, `first` (ahead of every item not yet started) or
/// `last` (the checks live in [`queue::resolve_place`] and [`queue::move_items_to`]). The one
/// path the CLI and `conductor_queue_move` share. Returns the message to print.
pub fn move_tickets(
    conn: &Connection,
    tickets: &[String],
    before: Option<&str>,
    after: Option<&str>,
    first: bool,
    last: bool,
) -> anyhow::Result<String> {
    if tickets.is_empty() {
        anyhow::bail!("name at least one ticket to move");
    }
    let items = tickets
        .iter()
        .map(|t| queue::resolve_item(conn, t))
        .collect::<CoreResult<Vec<QueueItem>>>()?;
    let place = queue::resolve_place(conn, before, after, first, last)?
        .ok_or_else(|| anyhow::anyhow!(queue::NO_ANCHOR))?;
    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    queue::move_items_to(conn, &ids, &place)?;
    let mut labels: Vec<String> = Vec::new();
    for item in &items {
        let label = item.label();
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let labels = labels.join(", ");
    Ok(match &place {
        queue::QueuePlace::Anchor(anchor) => format!(
            "Moved {labels} {} {}",
            anchor.placement.as_str(),
            anchor.label
        ),
        queue::QueuePlace::First => {
            format!("Moved {labels} first, ahead of every item not yet started")
        }
        queue::QueuePlace::Last => format!("Moved {labels} last"),
    })
}

/// `queue approve`: record a person's sign-off on an item whose PR's review was a COMMENT, or
/// start an item its check held as not ready anyway (the checks live in
/// [`queue::approve_item`]). The one path the CLI and `conductor_queue_approve` share. Returns
/// the message to print.
pub fn approve(conn: &Connection, config: &Config, spec: &str) -> anyhow::Result<String> {
    let approved = queue::approve_item(conn, config, spec)?;
    let runner = runner::runner_status(conn)?;
    if approved.check_state() == Some(queue::CheckState::Overridden)
        && approved.state != queue::QueueState::Approved
    {
        let next = if runner.running {
            "The queue runner starts it once its blockers are done."
        } else {
            "The queue runner isn't running; start it with `conductor queue run`."
        };
        return Ok(format!(
            "Starting {} anyway: its check found it not ready, and it won't be checked again. \
             {next}",
            approved.label()
        ));
    }
    let next = if runner.running {
        "The queue runner will verify and merge it at its next poll."
    } else {
        "The queue runner isn't running; start it with `conductor queue run`."
    };
    Ok(format!(
        "Approved {}: it will be verified and merged with your sign-off. {next}",
        approved.label()
    ))
}

/// What [`start_runner`] did.
#[derive(Debug)]
pub enum StartOutcome {
    /// A new runner process claimed the queue.
    Started { pid: u32 },
    /// A live runner already holds the claim; a pending stop request and the usage hold were
    /// cleared. `cleared_hold`: a usage hold was in place, so the next launch is checked again.
    AlreadyRunning {
        pid: u32,
        heartbeat_at: Option<String>,
        cleared_hold: bool,
    },
    /// The live runner was told to stop already and hasn't exited in time, so no other started.
    StillExiting { pid: u32 },
    /// The process started, and claims the queue once the lease of the runner that died ends,
    /// in at most `secs` seconds.
    TakesOver { pid: u32, died: u32, secs: i64 },
    /// The process started but hadn't claimed the queue in time; see the log.
    NoClaim { pid: u32, log: std::path::PathBuf },
}

impl StartOutcome {
    /// The line `queue run` and `conductor_queue_run` report, and whether it is a failure.
    pub fn describe(&self) -> (String, bool) {
        match self {
            StartOutcome::Started { pid } => (format!("Queue runner started (pid {pid})"), false),
            StartOutcome::AlreadyRunning {
                pid,
                heartbeat_at,
                cleared_hold,
            } => (
                format!(
                    "Queue runner already running (pid {pid}, heartbeat {}){}",
                    heartbeat_at.as_deref().unwrap_or("unknown"),
                    if *cleared_hold {
                        "; cleared the usage hold, the next launch is checked again"
                    } else {
                        ""
                    }
                ),
                false,
            ),
            StartOutcome::StillExiting { pid } => (
                format!(
                    "The queue runner (pid {pid}) was told to stop and is still exiting; it may \
                     wait for a base check to end. Run this again once it has stopped"
                ),
                true,
            ),
            StartOutcome::TakesOver { pid, died, secs } => (
                format!(
                    "Queue runner started (pid {pid}); it takes over from the runner that died \
                     (pid {died}) within {secs}s"
                ),
                false,
            ),
            StartOutcome::NoClaim { pid, log } => (
                format!(
                    "The queue runner (pid {pid}) hasn't claimed the queue yet; see {}",
                    log.display()
                ),
                true,
            ),
        }
    }
}

/// What `queue stop` and `conductor_queue_stop` report: the stopped runner's PID, or that
/// none is running.
pub fn stop_message(stopped: Option<u32>) -> String {
    match stopped {
        Some(pid) => format!(
            "Stop requested; the queue runner (pid {pid}) exits at its next poll. \
             Runs already started keep going."
        ),
        None => "No queue runner is running.".to_string(),
    }
}

/// One line describing `pause`: since when, until when, why, and whether merges finish.
pub fn describe_pause(pause: &queue::QueuePause) -> String {
    let mut line = format!("since {}", pause.since);
    if let Some(until) = &pause.until {
        line.push_str(&format!(" until {until}"));
    }
    if let Some(reason) = &pause.reason {
        line.push_str(&format!(": {reason}"));
    }
    line
}

/// `queue pause` (#4040): store the pause and say what it does. The one path the CLI and
/// `conductor_queue_pause` share. Returns the message to print.
pub fn pause(conn: &Connection, request: &queue::PauseRequest) -> anyhow::Result<String> {
    let pause = queue::pause_queue(conn, request, Utc::now())?;
    let merges = if pause.let_merges_finish {
        "approved items still merge"
    } else {
        "approved items wait too"
    };
    let mut message = format!(
        "Queue paused {}. Runs in flight keep going and are recorded; {merges}; nothing new          starts until `conductor queue resume`{}.",
        describe_pause(&pause),
        if pause.until.is_some() {
            " or the pause ends"
        } else {
            ""
        }
    );
    if !runner::runner_status(conn)?.running {
        message.push_str(" No queue runner is running; the pause applies when one starts.");
    }
    Ok(message)
}

/// `queue resume` (#4040): end the pause. The one path the CLI and `conductor_queue_resume`
/// share. Returns the message to print.
pub fn resume(conn: &Connection) -> anyhow::Result<String> {
    Ok(match queue::resume_queue(conn, Utc::now())? {
        Some(pause) => format!(
            "Queue resumed (it was paused {}); the runner's next poll starts the next item.",
            describe_pause(&pause)
        ),
        None => "The queue wasn't paused.".to_string(),
    })
}

/// The note `queue run` adds while the queue is paused, so starting the runner doesn't look
/// like it resumes the queue.
pub fn paused_note(conn: &Connection) -> anyhow::Result<Option<String>> {
    Ok(queue::read_pause(conn)?.map(|p| {
        format!(
            "The queue is paused {}; nothing new starts until `conductor queue resume`.",
            describe_pause(&p)
        )
    }))
}

/// How long to wait for a started runner to claim the queue, and for one that was told to stop
/// to exit.
const CLAIM_WAIT: Duration = Duration::from_secs(10);

/// How often [`start_runner`] looks while it waits.
const CLAIM_POLL: Duration = Duration::from_millis(200);

/// Start the detached runner with `exe`, unless one is live: then withdraw a pending stop, clear
/// the usage hold and report it. A live one that was told to stop already exits whatever is
/// withdrawn, so a new one starts once it has. A new runner clears the hold when it claims the
/// queue. The one path `conductor queue run` and `conductor_queue_run` share.
pub fn start_runner(
    conn: &Connection,
    config: &Config,
    exe: &Path,
) -> anyhow::Result<StartOutcome> {
    let mut status = runner::runner_status(conn)?;
    if let (true, Some(pid)) = (status.running, status.pid) {
        match runner::withdraw_stop(conn)? {
            StopWithdrawn::GoesOn => {
                let cleared_hold = runner::clear_holds(conn)?;
                return Ok(StartOutcome::AlreadyRunning {
                    pid,
                    heartbeat_at: status.heartbeat_at,
                    cleared_hold,
                });
            }
            StopWithdrawn::Exiting => match wait_for_exit(conn, pid, CLAIM_WAIT)? {
                Some(stopped) => status = stopped,
                None => return Ok(StartOutcome::StillExiting { pid }),
            },
        }
    }
    let dead = dead_runner(&status, config, Utc::now());
    let db_path = conductor_core::db::connection_db_path(conn);
    let log = conductor_core::config::conductor_dir()
        .join("logs")
        .join("queue-runner.log");
    let pid = spawn_queue_runner(exe, db_path.as_deref(), &log)?;
    if let Some((died, secs)) = dead {
        return Ok(StartOutcome::TakesOver { pid, died, secs });
    }

    let started = Instant::now();
    while started.elapsed() < CLAIM_WAIT {
        let status = runner::runner_status(conn)?;
        if status.running && status.pid == Some(pid) {
            return Ok(StartOutcome::Started { pid });
        }
        std::thread::sleep(CLAIM_POLL);
    }
    Ok(StartOutcome::NoClaim { pid, log })
}

/// Wait up to `limit` for the runner `pid` to give the queue up. Its state then, or `None` when it
/// still has it.
fn wait_for_exit(
    conn: &Connection,
    pid: u32,
    limit: Duration,
) -> anyhow::Result<Option<RunnerStatus>> {
    let started = Instant::now();
    loop {
        let status = runner::runner_status(conn)?;
        if !status.running || status.pid != Some(pid) {
            return Ok(Some(status));
        }
        if started.elapsed() >= limit {
            return Ok(None);
        }
        std::thread::sleep(CLAIM_POLL);
    }
}

/// The process ID of a runner that died without giving its lease up, and how many seconds that
/// lease may still last at `now`. Nobody else can be the runner before it ends.
fn dead_runner(status: &RunnerStatus, config: &Config, now: DateTime<Utc>) -> Option<(u32, i64)> {
    if status.running {
        return None;
    }
    let heartbeat = DateTime::parse_from_rfc3339(status.heartbeat_at.as_deref()?).ok()?;
    let lease = i64::try_from(runner::runner_lease_secs(config)).ok()?;
    let left = lease - (now - heartbeat.with_timezone(&Utc)).num_seconds();
    Some((status.pid?, left)).filter(|(_, left)| *left > 0)
}

/// Exec `exe queue run --foreground` in a new session, with its output appended to `log`,
/// and return its PID. `db_path` is the database the caller has open, so the runner works on
/// the same one.
fn spawn_queue_runner(exe: &Path, db_path: Option<&Path>, log: &Path) -> anyhow::Result<u32> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("failed to open {}", log.display()))?;
    let err = out.try_clone()?;
    let mut cmd = Command::new(exe);
    cmd.args(["queue", "run", "--foreground"])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    if let Some(db) = db_path {
        cmd.env("CONDUCTOR_DB_PATH", db);
    }
    // SAFETY: setsid() is async-signal-safe, which is all pre_exec allows.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start {}", exe.display()))?;
    let pid = child.id();
    // Reap the child if this process outlives it (the MCP server does).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_reports_each_outcome_and_which_ones_fail() {
        let (msg, failed) = StartOutcome::Started { pid: 7 }.describe();
        assert_eq!(
            (msg.as_str(), failed),
            ("Queue runner started (pid 7)", false)
        );

        let running = |heartbeat_at| StartOutcome::AlreadyRunning {
            pid: 8,
            heartbeat_at,
            cleared_hold: false,
        };
        let (msg, failed) = running(Some("2026-12-03T10:00:00Z".into())).describe();
        assert_eq!(
            msg,
            "Queue runner already running (pid 8, heartbeat 2026-12-03T10:00:00Z)"
        );
        assert!(!failed);
        let (msg, failed) = running(None).describe();
        assert!(msg.ends_with("heartbeat unknown)"), "{msg}");
        assert!(!failed);
        let (msg, failed) = StartOutcome::AlreadyRunning {
            pid: 8,
            heartbeat_at: None,
            cleared_hold: true,
        }
        .describe();
        assert!(
            msg.ends_with("; cleared the usage hold, the next launch is checked again"),
            "{msg}"
        );
        assert!(!failed);

        let (msg, failed) = StartOutcome::NoClaim {
            pid: 9,
            log: "/tmp/q.log".into(),
        }
        .describe();
        assert!(msg.contains("pid 9") && msg.contains("/tmp/q.log"), "{msg}");
        assert!(failed);

        let (msg, failed) = StartOutcome::StillExiting { pid: 10 }.describe();
        assert!(msg.contains("pid 10") && msg.contains("exiting"), "{msg}");
        assert!(failed);

        let takes_over = StartOutcome::TakesOver {
            pid: 12,
            died: 11,
            secs: 40,
        };
        assert_eq!(
            takes_over.describe(),
            (
                "Queue runner started (pid 12); it takes over from the runner that died (pid 11) \
                 within 40s"
                    .to_string(),
                false
            )
        );
    }

    #[test]
    fn a_live_runner_is_reported_with_its_stop_and_hold_withdrawn() {
        use conductor_core::test_helpers::create_test_conn;

        let conn = create_test_conn();
        let pid = std::process::id();
        queue::seed_runner(&conn, pid, "0.35.0 abc1234", chrono::Duration::hours(1));
        let until = Utc::now() + chrono::Duration::hours(1);
        queue::seed_usage_hold(&conn, until, "the window is full");
        assert_eq!(runner::request_stop(&conn).unwrap(), Some(pid));

        // Never started: a live runner is there.
        let exe = Path::new("/nonexistent/conductor-under-test");
        let outcome = start_runner(&conn, &Config::default(), exe).unwrap();
        assert!(
            matches!(
                outcome,
                StartOutcome::AlreadyRunning {
                    pid: live,
                    cleared_hold: true,
                    ..
                } if live == pid
            ),
            "{outcome:?}"
        );
        let status = runner::runner_status(&conn).unwrap();
        assert!(status.running);
        assert_eq!(status.build.as_deref(), Some("0.35.0 abc1234"));
        assert_eq!(status.stop_requested_at, None);
        assert_eq!(status.admission_hold_until, None);
    }

    #[test]
    fn waiting_for_an_exit_ends_with_it_or_at_the_limit() {
        use conductor_core::test_helpers::create_test_conn;

        let conn = create_test_conn();
        let pid = std::process::id();
        queue::seed_runner(&conn, pid, "test", chrono::Duration::hours(1));
        assert!(wait_for_exit(&conn, pid, Duration::ZERO).unwrap().is_none());
        queue::stop_seeded_runner(&conn);
        let stopped = wait_for_exit(&conn, pid, Duration::ZERO).unwrap().unwrap();
        assert!(!stopped.running);
    }

    #[test]
    fn only_a_dead_runner_with_time_left_on_its_lease_is_waited_for() {
        let now = Utc::now();
        let config = Config::default();
        let lease = i64::try_from(runner::runner_lease_secs(&config)).unwrap();
        let at = |ago: i64, running: bool, pid: Option<u32>| RunnerStatus {
            running,
            pid,
            heartbeat_at: Some((now - chrono::Duration::seconds(ago)).to_rfc3339()),
            ..RunnerStatus::default()
        };
        assert_eq!(
            dead_runner(&at(5, false, Some(7)), &config, now),
            Some((7, lease - 5))
        );
        assert_eq!(dead_runner(&at(lease, false, Some(7)), &config, now), None);
        assert_eq!(dead_runner(&at(5, true, Some(7)), &config, now), None);
        // It stopped, and gave its process ID up.
        assert_eq!(dead_runner(&at(5, false, None), &config, now), None);
        assert_eq!(dead_runner(&RunnerStatus::default(), &config, now), None);
    }

    #[test]
    fn stop_message_names_the_pid_or_says_none_is_running() {
        let msg = stop_message(Some(42));
        assert!(msg.contains("pid 42") && msg.contains("Runs already started keep going"));
        assert_eq!(stop_message(None), "No queue runner is running.");
    }

    #[test]
    fn spawning_a_missing_binary_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let err = spawn_queue_runner(
            Path::new("/nonexistent/conductor-under-test"),
            None,
            &dir.path().join("logs").join("queue-runner.log"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("failed to start"), "{err}");
        assert!(dir.path().join("logs").join("queue-runner.log").exists());
    }

    /// The runner gets the caller's database as `CONDUCTOR_DB_PATH`. What its runs then do
    /// with it is covered by `scratch_home_in_agent_step` in `tests/cli_tests.rs` (#3828).
    #[test]
    fn the_runner_is_started_on_the_callers_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("conductor-stub");
        std::fs::write(&exe, "#!/bin/sh\necho \"db=$CONDUCTOR_DB_PATH args=$*\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = dir.path().join("conductor.db");
        let log = dir.path().join("queue-runner.log");
        spawn_queue_runner(&exe, Some(&db), &log).unwrap();

        let want = format!("db={} args=queue run --foreground\n", db.display());
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got = String::new();
        while got != want && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            got = std::fs::read_to_string(&log).unwrap();
        }
        assert_eq!(got, want);
    }
}
