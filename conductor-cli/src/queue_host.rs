//! The milestone queue runner's real host (#3495): admission, worktrees and detached run
//! launches for [`conductor_core::queue::runner`], plus starting the runner process itself.
//!
//! Runs start through the same `workflow launch-detached` path `conductor_run_workflow`
//! uses, so each run is its own process on the installed binary and keeps going when the
//! runner stops.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::queue::runner::{
    self, LaunchRequest, ParkNotice, QueueEmptySummary, QueueHost,
};
use conductor_core::queue::{self, GhMergeLookup, MergeLookup, QueueItem};
use conductor_core::repo::Repo;
use conductor_core::usage::admission::{admit_workflow, AdmissionDecision};
use conductor_core::worktree::Worktree;

use crate::background::LaunchSpec;

/// The queue runner's [`QueueHost`] over the real `gh`, git, usage probe and detached
/// workflow launches.
#[derive(Default)]
pub struct CliQueueHost {
    lookup: GhMergeLookup,
}

impl QueueHost for CliQueueHost {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    fn lookup(&self) -> &dyn MergeLookup {
        &self.lookup
    }

    fn admit(
        &self,
        conn: &Connection,
        config: &Config,
        _item: &QueueItem,
        workflow: &str,
        repo: &Repo,
    ) -> CoreResult<AdmissionDecision> {
        admit_start(conn, config, workflow, repo)
    }

    fn launch(
        &self,
        conn: &Connection,
        _config: &Config,
        request: &LaunchRequest<'_>,
        repo: &Repo,
        worktree: &Worktree,
        admitted: &AdmissionDecision,
    ) -> CoreResult<String> {
        let item = request.item;
        let mut inputs = HashMap::from([("ticket_id".to_string(), item.ticket_id.clone())]);
        inputs.extend(request.inputs.clone());
        launch_run(
            conn,
            request.workflow,
            Some(worktree),
            &worktree.path,
            repo,
            item,
            inputs,
            admitted,
        )
    }

    fn ticket_fingerprint(
        &self,
        _conn: &Connection,
        repo: &Repo,
        item: &QueueItem,
    ) -> CoreResult<String> {
        queue::check::github_fingerprint(repo, &item.ticket_source_id, &item.base_branch)
    }

    fn launch_check(
        &self,
        conn: &Connection,
        _config: &Config,
        item: &QueueItem,
        repo: &Repo,
        admitted: &AdmissionDecision,
        inputs: &HashMap<String, String>,
    ) -> CoreResult<String> {
        let mut inputs = inputs.clone();
        inputs.insert("ticket_id".to_string(), item.ticket_id.clone());
        // The check targets the ticket: it runs from the repo's checkout, with no worktree.
        launch_run(
            conn,
            queue::CHECK_WORKFLOW,
            None,
            &repo.local_path,
            repo,
            item,
            inputs,
            admitted,
        )
    }

    fn notify_not_ready(
        &self,
        conn: &Connection,
        config: &Config,
        held: &[QueueItem],
        dedup_key: &str,
    ) {
        use conductor_core::notify::{
            fire_queue_items_not_ready, NotReadyTicket, QueueNotReadyArgs,
        };

        let tickets: Vec<NotReadyTicket> = queue::check::held_questions(held)
            .into_iter()
            .map(|(label, url, questions)| NotReadyTicket {
                label,
                url,
                questions,
            })
            .collect();
        fire_queue_items_not_ready(
            conn,
            &config.notifications,
            config.notify_hooks(),
            dedup_store(conn),
            dedup_key,
            &QueueNotReadyArgs { tickets: &tickets },
        );
    }

    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64> {
        conductor_core::github::detect_pr_number(&repo.remote_url, branch)
    }

    fn admit_resume(
        &self,
        conn: &Connection,
        config: &Config,
        _item: &QueueItem,
        run: &conductor_core::workflow::ConductorWorkflowRun,
    ) -> CoreResult<Option<AdmissionDecision>> {
        conductor_core::usage::admission::admit_run_resume(conn, config, run, false)
    }

    fn resume(
        &self,
        conn: &Connection,
        _config: &Config,
        run_id: &str,
        from_step: Option<&str>,
        admitted: Option<&AdmissionDecision>,
    ) -> CoreResult<()> {
        let spec = LaunchSpec::Resume {
            run_id: run_id.to_string(),
            from_step: from_step.map(str::to_string),
            model: None,
            db_path: conductor_core::db::connection_db_path(conn),
            usage_admission: admitted.cloned(),
            queue: None,
        };
        crate::background::launch::launch(&spec)
            .map(|_| ())
            .map_err(|e| ConductorError::Workflow(format!("{e:#}")))
    }

    fn notify_parked(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        notice: &ParkNotice<'_>,
    ) {
        use conductor_core::notify::{fire_queue_item_parked, QueueParkedArgs};

        let pr_url = queue::item_pr_url(conn, config, item).unwrap_or_else(|e| {
            eprintln!(
                "warning: couldn't build the PR URL for {}: {e}",
                item.label()
            );
            None
        });
        // One park is announced once, whichever runner process sees it. A retried run that
        // parks again on the same run id parks at a later time, so it still notifies.
        let dedup_key = format!(
            "{}:{}:{}",
            item.id,
            notice.run_id.unwrap_or(""),
            item.updated_at
        );
        fire_queue_item_parked(
            conn,
            &config.notifications,
            config.notify_hooks(),
            dedup_store(conn),
            &dedup_key,
            &QueueParkedArgs {
                repo_slug: &item.repo_slug,
                ticket: &item.ticket_source_id,
                ticket_url: &item.ticket_url,
                pr_number: item.pr_number,
                pr_url: pr_url.as_deref(),
                reason: notice.reason,
                kind: &notice.kind,
                merge_run_id: item.merge_run_id.as_deref(),
                run_id: notice.run_id,
                failed_step: notice.failed_step,
                dependents: notice.dependents,
            },
        );
    }

    fn notify_queue_empty(&self, conn: &Connection, config: &Config, summary: &QueueEmptySummary) {
        use conductor_core::notify::{fire_queue_empty, QueueEmptyArgs};

        fire_queue_empty(
            conn,
            &config.notifications,
            config.notify_hooks(),
            dedup_store(conn),
            &summary.dedup_key,
            &QueueEmptyArgs {
                merged: summary.merged,
                closed: summary.closed,
                parked: summary.parked,
                cancelled: summary.cancelled,
                parked_tickets: &summary.parked_tickets,
                failed: &summary.buckets.failed,
                needs_sign_off: &summary.buckets.needs_sign_off,
                waiting: &summary.buckets.waiting,
                already_fixed: &summary.buckets.already_fixed,
            },
        );
    }
}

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

/// The dedup claim goes through the database the runner works on, not the default.
fn dedup_store(conn: &Connection) -> std::sync::Arc<conductor_core::notify::SqliteDedupStore> {
    use conductor_core::notify::SqliteDedupStore;

    std::sync::Arc::new(match conductor_core::db::connection_db_path(conn) {
        Some(path) => SqliteDedupStore::new(path),
        None => SqliteDedupStore::default_db(),
    })
}

/// `queue retry`: re-queue a failed item, or with `after` make it wait for that queued ticket
/// to merge first (the checks live in [`queue::retry_item_after`]). The one path the CLI and
/// `conductor_queue_retry` share. Returns the message to print.
pub fn retry(
    conn: &Connection,
    config: &Config,
    spec: &str,
    request: &queue::RetryRequest,
    after: Option<&str>,
) -> anyhow::Result<String> {
    // Read first: once the retry is recorded, nothing may report it as failed.
    let runner = runner::runner_status(conn, config)?;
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
    let runner = runner::runner_status(conn, config)?;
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
pub fn pause(
    conn: &Connection,
    config: &Config,
    request: &queue::PauseRequest,
) -> anyhow::Result<String> {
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
    if !runner::runner_status(conn, config)?.running {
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

/// How long to wait for a started runner to claim the queue.
const CLAIM_WAIT: Duration = Duration::from_secs(10);

/// Start the detached runner with `exe`, unless one is live (then clear a pending stop and
/// the usage hold, and report it). A new runner clears the hold when it claims the queue. The one path `conductor queue run` and `conductor_queue_run` share.
pub fn start_runner(
    conn: &Connection,
    config: &Config,
    exe: &Path,
) -> anyhow::Result<StartOutcome> {
    let status = runner::runner_status(conn, config)?;
    if let (true, Some(pid)) = (status.running, status.pid) {
        runner::clear_stop(conn)?;
        let cleared_hold = runner::clear_holds(conn)?;
        return Ok(StartOutcome::AlreadyRunning {
            pid,
            heartbeat_at: status.heartbeat_at,
            cleared_hold,
        });
    }
    let db_path = conductor_core::db::connection_db_path(conn);
    let log = conductor_core::config::conductor_dir()
        .join("logs")
        .join("queue-runner.log");
    let pid = spawn_queue_runner(exe, db_path.as_deref(), &log)?;

    let started = Instant::now();
    while started.elapsed() < CLAIM_WAIT {
        let status = runner::runner_status(conn, config)?;
        if status.running && status.pid == Some(pid) {
            return Ok(StartOutcome::Started { pid });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(StartOutcome::NoClaim { pid, log })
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

/// Launch `workflow` for `item`'s ticket as a background run: the one place the queue's run
/// spec and the mapping of a launch error live.
#[allow(clippy::too_many_arguments)]
fn launch_run(
    conn: &Connection,
    workflow: &str,
    worktree: Option<&Worktree>,
    working_dir: &str,
    repo: &Repo,
    item: &QueueItem,
    inputs: HashMap<String, String>,
    admitted: &AdmissionDecision,
) -> CoreResult<String> {
    let spec = LaunchSpec::Run {
        workflow_name: workflow.to_string(),
        worktree_id: worktree.map(|w| w.id.clone()),
        working_dir: working_dir.to_string(),
        repo_path: repo.local_path.clone(),
        ticket_id: Some(item.ticket_id.clone()),
        repo_id: Some(repo.id.clone()),
        inputs,
        dry_run: false,
        target_label: Some(repo.slug.clone()),
        db_path: conductor_core::db::connection_db_path(conn),
        usage_admission: Some(admitted.clone()),
    };
    crate::background::launch::launch(&spec)
        .map(|launched| launched.run_id)
        .map_err(|e| ConductorError::Workflow(format!("{e:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_reports_each_outcome_and_only_no_claim_fails() {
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

    /// The host turns a queue item into the same `queue.*` payloads as `conductor-core`'s
    /// `tests/queue_contract.rs` records, so both compare with that crate's golden files (#4017).
    #[test]
    fn notifications_match_the_queue_contract() {
        use conductor_core::test_helpers::golden::Goldens;
        use conductor_core::test_helpers::open_test_db_file;
        use conductor_core::test_helpers::queue_fixture::{
            empty_summary, park_scenarios, seed, HookCapture, NOT_READY,
        };

        let dir = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&dir.path().join("conductor.db"));
        let fixture = seed(&conn);
        let hook = HookCapture::new();
        let host = CliQueueHost::default();
        let core = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("conductor-core");
        let mut goldens = Goldens::compare_only(core, "queue_contract");
        goldens.know(&fixture.names);

        for s in park_scenarios(&conn, &fixture) {
            let notice = ParkNotice {
                reason: s.reason(),
                kind: s.kind.clone(),
                run_id: s.run_id.as_deref(),
                failed_step: s.failed_step,
                dependents: &s.dependents,
            };
            host.notify_parked(&conn, &hook.config, &s.item, &notice);
            let surface = format!("CliQueueHost::notify_parked ({})", s.golden);
            goldens.check(s.golden, &surface, &hook.take());
        }

        let held = [queue::get_item(&conn, fixture.item(NOT_READY)).unwrap()];
        host.notify_not_ready(&conn, &hook.config, &held, "not-ready");
        goldens.check(
            "items-not-ready",
            "CliQueueHost::notify_not_ready",
            &hook.take(),
        );

        host.notify_queue_empty(&conn, &hook.config, &empty_summary());
        goldens.check("empty", "CliQueueHost::notify_queue_empty", &hook.take());
        goldens.finish();
    }
}
