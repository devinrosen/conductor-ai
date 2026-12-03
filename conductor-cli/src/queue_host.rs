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
use conductor_core::queue::runner::{self, LaunchRequest, QueueHost, MERGE_WORKFLOW};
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
        // The worktree may not exist yet: the repo checkout locates the definition and any
        // workflows it calls.
        let def = conductor_core::workflow::load_def_by_name(
            &repo.local_path,
            &repo.local_path,
            workflow,
        )?;
        admit_workflow(
            conn,
            config,
            &def,
            Some(&repo.id),
            &repo.local_path,
            &repo.local_path,
            false,
        )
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
        let spec = LaunchSpec::Run {
            workflow_name: request.workflow.to_string(),
            worktree_id: Some(worktree.id.clone()),
            working_dir: worktree.path.clone(),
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

    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64> {
        conductor_core::github::detect_pr_number(&repo.remote_url, branch)
    }

    fn notify_parked(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
        reason: &str,
        sign_off_needed: bool,
    ) {
        use conductor_core::notify::{fire_queue_item_parked, QueueParkedArgs, SqliteDedupStore};

        let pr_url = item.pr_number.and_then(|n| {
            conductor_core::github::parse_github_remote(&repo_remote(conn, &item.repo_id)?)
                .map(|(owner, name)| format!("https://github.com/{owner}/{name}/pull/{n}"))
        });
        // The dedup claim goes through the database the runner works on, not the default.
        let store = match conductor_core::db::connection_db_path(conn) {
            Some(path) => SqliteDedupStore::new(path),
            None => SqliteDedupStore::default_db(),
        };
        // One park of one merge run is announced once, whichever runner process sees it.
        let dedup_key = format!("{}:{}", item.id, item.merge_run_id.as_deref().unwrap_or(""));
        fire_queue_item_parked(
            conn,
            &config.notifications,
            config.notify_hooks(),
            std::sync::Arc::new(store),
            &dedup_key,
            &QueueParkedArgs {
                repo_slug: &item.repo_slug,
                ticket: &item.ticket_source_id,
                ticket_url: &item.ticket_url,
                pr_number: item.pr_number,
                pr_url: pr_url.as_deref(),
                reason,
                sign_off_needed,
                merge_run_id: item.merge_run_id.as_deref(),
            },
        );
    }
}

fn repo_remote(conn: &Connection, repo_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT remote_url FROM repos WHERE id = ?1",
        [repo_id],
        |r| r.get(0),
    )
    .ok()
}

/// `queue approve`: record a person's sign-off on an item parked because its PR's review was
/// a COMMENT, so the runner reruns `verify-and-merge` with it. The one path the CLI and
/// `conductor_queue_approve` share. Refused when the repo's `verify-and-merge` has no
/// `sign_off` input (a copy older than template 1.5.0): the rerun would fail on the unknown
/// input. Returns the message to print.
pub fn approve(conn: &Connection, config: &Config, spec: &str) -> anyhow::Result<String> {
    let item = queue::resolve_item(conn, spec)?;
    // An item that isn't parked for sign-off gets `approve_item`'s own refusal below.
    if item.state == queue::QueueState::Parked && item.sign_off == Some(queue::SignOff::Needed) {
        let repo = queue::find_repo(conn, config, &item.repo_slug)?;
        let worktree_path = item
            .worktree_id
            .as_deref()
            .and_then(|id| {
                conductor_core::worktree::WorktreeManager::new(conn, config)
                    .get_by_id(id)
                    .ok()
            })
            .map(|wt| wt.path)
            .unwrap_or_else(|| repo.local_path.clone());
        let def = conductor_core::workflow::load_def_by_name(
            &worktree_path,
            &repo.local_path,
            MERGE_WORKFLOW,
        )?;
        if !def.inputs.iter().any(|i| i.name == "sign_off") {
            anyhow::bail!(
                "{}'s {MERGE_WORKFLOW} workflow has no `sign_off` input, so the queue can't pass \
                 the sign-off to it: update it from the template (v1.5.0 or later), or approve \
                 the PR on GitHub and run it by hand with confirm=true",
                repo.slug
            );
        }
    }
    let approved = queue::approve_item(conn, spec)?;
    let runner = runner::runner_status(conn, config)?;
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
    /// A live runner already holds the claim; a pending stop request was cleared.
    AlreadyRunning {
        pid: u32,
        heartbeat_at: Option<String>,
    },
    /// The process started but hadn't claimed the queue in time; see the log.
    NoClaim { pid: u32, log: std::path::PathBuf },
}

impl StartOutcome {
    /// The line `queue run` and `conductor_queue_run` report, and whether it is a failure.
    pub fn describe(&self) -> (String, bool) {
        match self {
            StartOutcome::Started { pid } => (format!("Queue runner started (pid {pid})"), false),
            StartOutcome::AlreadyRunning { pid, heartbeat_at } => (
                format!(
                    "Queue runner already running (pid {pid}, heartbeat {})",
                    heartbeat_at.as_deref().unwrap_or("unknown")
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

/// How long to wait for a started runner to claim the queue.
const CLAIM_WAIT: Duration = Duration::from_secs(10);

/// Start the detached runner with `exe`, unless one is live (then clear a pending stop and
/// report it). The one path `conductor queue run` and `conductor_queue_run` share.
pub fn start_runner(
    conn: &Connection,
    config: &Config,
    exe: &Path,
) -> anyhow::Result<StartOutcome> {
    let status = runner::runner_status(conn, config)?;
    if let (true, Some(pid)) = (status.running, status.pid) {
        runner::clear_stop(conn)?;
        return Ok(StartOutcome::AlreadyRunning {
            pid,
            heartbeat_at: status.heartbeat_at,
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
}
