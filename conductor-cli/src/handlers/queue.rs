use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::queue::runner::{self, LoopEnd};
use conductor_core::queue::{
    self, AddReport, AddSource, GhMergeLookup, Placement, QueueState, RunnerStatus, StatusEntry,
};

use crate::commands::QueueCommands;
use crate::helpers::truncate_str;
use crate::queue_host::{start_runner, CliQueueHost, StartOutcome};

pub fn handle_queue(command: QueueCommands, conn: &Connection, config: &Config) -> Result<()> {
    match command {
        QueueCommands::Add {
            repo,
            tickets,
            milestone,
            base,
            workflow,
            force,
        } => {
            let repo = queue::find_repo(conn, config, &repo)?;
            let source = match milestone.as_deref() {
                Some(title) => AddSource::Milestone(title),
                None => AddSource::Tickets(&tickets),
            };
            let report = queue::enqueue(
                conn,
                &repo,
                source,
                base.as_deref(),
                workflow.as_deref(),
                force,
                &GhMergeLookup::new(),
            )?;
            println!("{}", render_add_report(&report));
        }
        QueueCommands::Status { json } => {
            let entries = queue::refresh(conn, config, &GhMergeLookup::new())?;
            let runner = runner::runner_status(conn, config)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&queue::status_json(&entries, &runner))?
                );
            } else {
                println!("{}", render_runner(&runner, Utc::now()));
                println!("{}", render_status_text(&entries));
            }
        }
        QueueCommands::Remove { tickets } => {
            for item in queue::remove_items(conn, &tickets)? {
                println!("Removed {} from the queue", item.label());
            }
        }
        QueueCommands::Move {
            ticket,
            before,
            after,
        } => {
            let item = queue::resolve_item(conn, &ticket)?;
            let (placement, anchor) = match (before, after) {
                (Some(a), None) => (Placement::Before, a),
                (None, Some(a)) => (Placement::After, a),
                _ => bail!("give exactly one of --before and --after"),
            };
            let anchor = queue::resolve_item(conn, &anchor)?;
            queue::move_item(conn, &item.id, placement, &anchor.id)?;
            println!("Moved {} next to {}", item.label(), anchor.label());
        }
        QueueCommands::Run { foreground: true } => run_foreground(conn, config)?,
        QueueCommands::Run { foreground: false } => {
            let exe = std::env::current_exe().context("failed to locate the conductor binary")?;
            match start_runner(conn, config, &exe)? {
                StartOutcome::Started { pid } => println!("Queue runner started (pid {pid})"),
                StartOutcome::AlreadyRunning { pid, heartbeat_at } => println!(
                    "Queue runner already running (pid {pid}, heartbeat {})",
                    heartbeat_at.as_deref().unwrap_or("unknown")
                ),
                StartOutcome::NoClaim { pid, log } => bail!(
                    "the queue runner (pid {pid}) hasn't claimed the queue yet; see {}",
                    log.display()
                ),
            }
        }
        QueueCommands::Stop => match runner::request_stop(conn, config)? {
            Some(pid) => println!(
                "Stop requested; the queue runner (pid {pid}) exits at its next poll. \
                 Runs already started keep going."
            ),
            None => println!("No queue runner is running."),
        },
    }
    Ok(())
}

/// `queue run --foreground`: the runner loop, in this process.
fn run_foreground(conn: &Connection, config: &Config) -> Result<()> {
    let _guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::QueueRunner,
    );
    // Runs start from the binary this runner started from, even after a reinstall.
    crate::mcp::launch::pin_run_exe();
    let pid = std::process::id();
    let build = format!(
        "{} {}",
        conductor_core::build_info::VERSION,
        conductor_core::build_info::get().git_sha
    );
    println!("Queue runner starting (pid {pid}, conductor {build})");
    match runner::run_loop(conn, config, &CliQueueHost::default(), pid, &build)? {
        LoopEnd::Stopped => println!("Queue runner stopped."),
        LoopEnd::LostClaim => println!("Another queue runner took over; exiting."),
        LoopEnd::AlreadyRunning { pid } => {
            println!("Queue runner already running (pid {pid}); exiting.")
        }
    }
    Ok(())
}

/// The runner's lines above the status table.
pub(crate) fn render_runner(r: &RunnerStatus, now: DateTime<Utc>) -> String {
    let age = |t: &Option<String>| {
        t.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| {
                let secs = (now - t.with_timezone(&Utc)).num_seconds().max(0);
                format!("{secs}s ago")
            })
            .unwrap_or_else(|| "never".to_string())
    };
    let mut out = match (r.running, r.pid) {
        (true, Some(pid)) => {
            let mut line = format!(
                "Queue runner: running (pid {pid}, heartbeat {}",
                age(&r.heartbeat_at)
            );
            if r.stop_requested_at.is_some() {
                line.push_str(", stopping");
            }
            line.push(')');
            line
        }
        _ => "Queue runner: not running (start it with `conductor queue run`)".to_string(),
    };
    if let Some(until) = &r.admission_hold_until {
        out.push_str(&format!(
            "\n  starts held until {until}: {}",
            r.admission_message
                .as_deref()
                .unwrap_or("usage admission refused")
        ));
    }
    if let Some(e) = &r.last_error {
        out.push_str(&format!("\n  last error: {e}"));
    }
    out
}

pub(crate) fn render_add_report(report: &AddReport) -> String {
    let mut lines = Vec::new();
    for item in &report.added {
        lines.push(format!(
            "Queued {} (position {}, base {}, workflow {})",
            item.label(),
            item.position,
            item.base_branch,
            item.workflow
        ));
    }
    for s in &report.skipped {
        lines.push(format!("Skipped {}: {}", s.ticket, s.reason));
    }
    for s in &report.lookup_failed {
        lines.push(format!("Warning: {}: {}", s.ticket, s.reason));
    }
    if lines.is_empty() {
        lines.push("Nothing to queue.".to_string());
    }
    lines.join("\n")
}

pub(crate) fn render_status_text(entries: &[StatusEntry]) -> String {
    if entries.is_empty() {
        return "Queue is empty.".to_string();
    }
    let mut out = format!(
        "{:<4} {:<22} {:<30} {:<9} {:<16} {:<10} {:<8} {}\n",
        "POS", "TICKET", "TITLE", "STATE", "BASE", "RUN", "PR", "WAITS ON"
    );
    for e in entries {
        let i = &e.item;
        let run = i
            .workflow_run_id
            .as_deref()
            .map(|r| r.chars().take(8).collect::<String>())
            .unwrap_or_else(|| "-".into());
        let pr = i
            .pr_number
            .map(|n| format!("#{n}"))
            .unwrap_or_else(|| "-".into());
        let waits = if e.waiting_on.is_empty() {
            match (i.state, i.parked_reason.as_deref()) {
                (QueueState::Parked | QueueState::Failed, Some(r)) => r.to_string(),
                _ => "-".to_string(),
            }
        } else {
            e.waiting_on
                .iter()
                .map(|w| {
                    let note = if w.reason == "not_merged" {
                        String::new()
                    } else {
                        format!(" [{}]", w.reason)
                    };
                    let origin = match w.origin.as_str() {
                        "github_body" => " (body)",
                        "github_relation" => " (gh)",
                        _ => "",
                    };
                    format!(
                        "{}#{}{origin} ({}){note}",
                        w.repo_slug, w.source_id, w.base_branch
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "{:<4} {:<22} {:<30} {:<9} {:<16} {:<10} {:<8} {}\n",
            i.position,
            truncate_str(&i.label(), 22),
            truncate_str(&i.ticket_title, 30),
            i.state.as_str(),
            truncate_str(&i.base_branch, 16),
            run,
            pr,
            waits
        ));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_lines_show_pid_heartbeat_hold_and_error() {
        let now = Utc::now();
        let idle = RunnerStatus::default();
        assert!(render_runner(&idle, now).starts_with("Queue runner: not running"));

        let live = RunnerStatus {
            running: true,
            pid: Some(77),
            heartbeat_at: Some((now - chrono::Duration::seconds(12)).to_rfc3339()),
            stop_requested_at: Some(now.to_rfc3339()),
            admission_hold_until: Some("2099-01-01T00:00:00+00:00".into()),
            admission_message: Some("over the 5-hour threshold".into()),
            last_error: Some("boom".into()),
            ..Default::default()
        };
        let text = render_runner(&live, now);
        assert!(
            text.contains("running (pid 77, heartbeat 12s ago, stopping)"),
            "{text}"
        );
        assert!(
            text.contains("starts held until 2099-01-01T00:00:00+00:00: over the 5-hour threshold")
        );
        assert!(text.contains("last error: boom"));
    }

    #[test]
    fn empty_queue_and_empty_add_have_messages() {
        assert_eq!(render_status_text(&[]), "Queue is empty.");
        assert_eq!(
            render_add_report(&AddReport::default()),
            "Nothing to queue."
        );
    }
}
