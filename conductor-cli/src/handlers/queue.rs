use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::queue::runner::{self, LoopEnd};
use conductor_core::queue::{
    self, AddReport, AddSource, GhMergeLookup, ParkedFrom, Placement, QueueItem, QueueState,
    RunnerStatus, SignOff, StatusEntry,
};

use crate::commands::QueueCommands;
use crate::helpers::truncate_str;
use crate::queue_host::{start_runner, stop_message, CliQueueHost};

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
        QueueCommands::Wait {
            repo,
            timeout,
            json,
        } => {
            let opts = queue::QueueWaitOptions {
                repos: repo,
                timeout: timeout.map(std::time::Duration::from_secs),
                ..Default::default()
            };
            let summary = queue::wait_for_queue(conn, config, &opts, &mut |_| {})?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&queue::wait_json(&summary))?
                );
            } else {
                print!("{}", queue::format_queue_wait(&summary));
            }
            let code = summary.outcome.exit_code();
            if code != 0 {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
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
        QueueCommands::Approve { ticket } => {
            println!("{}", crate::queue_host::approve(conn, config, &ticket)?)
        }
        QueueCommands::Retry { ticket, from_step } => println!(
            "{}",
            crate::queue_host::retry(conn, config, &ticket, from_step.as_deref())?
        ),
        QueueCommands::Run { foreground: true } => run_foreground(conn, config)?,
        QueueCommands::Run { foreground: false } => {
            let exe = std::env::current_exe().context("failed to locate the conductor binary")?;
            match start_runner(conn, config, &exe)?.describe() {
                (message, false) => println!("{message}"),
                (message, true) => bail!("{message}"),
            }
        }
        QueueCommands::Stop => println!("{}", stop_message(runner::request_stop(conn, config)?)),
    }
    Ok(())
}

/// `queue run --foreground`: the runner loop, in this process.
fn run_foreground(conn: &Connection, config: &Config) -> Result<()> {
    let _guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::QueueRunner,
    );
    // Runs start from the binary this runner started from, even after a reinstall.
    crate::background::launch::pin_run_exe();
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

/// The STATE column: the state, the sign-off a parked item needs from `queue approve`, and
/// `waiting` for an item parked only because an item it depends on is.
fn state_label(item: &QueueItem) -> String {
    match (item.state, item.sign_off, item.parked_from) {
        (QueueState::Parked, Some(SignOff::Needed), _) => "sign-off".to_string(),
        (QueueState::Parked, _, Some(ParkedFrom::Dependency)) => "waiting".to_string(),
        _ => item.state.as_str().to_string(),
    }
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
        // A merging item shows its verify-and-merge run, not the ticket run it came from.
        let run = match i.state {
            QueueState::Merging => i.merge_run_id.as_deref().or(i.workflow_run_id.as_deref()),
            _ => i.workflow_run_id.as_deref(),
        }
        .map(|r| r.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "-".into());
        let pr = i
            .pr_number
            .map(|n| format!("#{n}"))
            .unwrap_or_else(|| "-".into());
        let waits = if let Some(g) = &e.waiting_gate {
            format!(
                "a person, at gate {} (conductor workflow gate-approve {})",
                g.step_name, g.run_id
            )
        } else if let Some(s) = &e.waiting_for_slot {
            format!("answered at gate {}; waiting for a free slot", s.step_name)
        } else if let Some(m) = &e.waiting_for_merge {
            // Always the item's own repo, so the number alone is clear.
            let resume = i
                .resume_from_step
                .as_deref()
                .map(|step| format!(", then resume from step {step}"))
                .unwrap_or_default();
            format!("waiting for #{} to merge{resume}", m.source_id)
        } else if e.waiting_on.is_empty() {
            match (
                i.state,
                i.parked_reason.as_deref(),
                i.resume_from_step.as_deref(),
            ) {
                (QueueState::Parked | QueueState::Failed, Some(r), _) => r.to_string(),
                // A retry with --from-step: the runner resumes the run when it has a slot.
                (QueueState::Ready | QueueState::Running, _, Some(step)) => {
                    format!("resume from step {step}")
                }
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
            state_label(i),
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
    use conductor_core::queue::{WaitingForMerge, WaitingForSlot};
    use conductor_core::workflow::WaitGateSummary;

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

    fn entry(state: QueueState, sign_off: Option<SignOff>) -> StatusEntry {
        StatusEntry {
            item: QueueItem {
                id: "i".into(),
                repo_id: "r".into(),
                repo_slug: "alpha".into(),
                ticket_id: "t".into(),
                ticket_source_id: "7".into(),
                ticket_title: "seven".into(),
                ticket_url: String::new(),
                base_branch: "main".into(),
                workflow: "ticket-to-pr".into(),
                position: 0,
                state,
                workflow_run_id: Some("TICKETRUN1".into()),
                worktree_id: None,
                pr_number: Some(9),
                parked_reason: Some("needs sign-off".into()),
                created_at: String::new(),
                updated_at: String::new(),
                merge_run_id: Some("MERGERUN2".into()),
                sign_off,
                parked_from: None,
                parked_on: None,
                resume_from_step: None,
            },
            waiting_on: vec![],
            waiting_gate: None,
            waiting_for_merge: None,
            waiting_for_slot: None,
        }
    }

    #[test]
    fn status_text_shows_a_merge_waiting_for_a_person() {
        let mut waiting = entry(QueueState::Merging, None);
        waiting.waiting_gate = Some(WaitGateSummary {
            run_id: "GATERUN3".into(),
            workflow_name: "verify-and-merge".into(),
            step_id: "s".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: Some("line one\nline two".into()),
            timeout: None,
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: None,
        });
        let text = render_status_text(&[waiting]);
        assert!(text.contains("merging"), "{text}");
        assert!(
            text.contains(
                "a person, at gate human_review (conductor workflow gate-approve GATERUN3)"
            ),
            "{text}"
        );
        assert_eq!(text.lines().count(), 2, "the prompt is not shown: {text}");

        let merging = render_status_text(&[entry(QueueState::Merging, None)]);
        assert!(!merging.contains("a person"), "{merging}");
    }

    #[test]
    fn status_text_shows_the_merge_run_and_marks_a_sign_off_park() {
        let merging = render_status_text(&[entry(QueueState::Merging, None)]);
        assert!(
            merging.contains("merging") && merging.contains("MERGERUN"),
            "{merging}"
        );
        assert!(!merging.contains("TICKETRU"), "{merging}");

        let parked = render_status_text(&[entry(QueueState::Parked, Some(SignOff::Needed))]);
        assert!(
            parked.contains("sign-off") && parked.contains("needs sign-off"),
            "{parked}"
        );
        assert!(parked.contains("TICKETRU"), "{parked}");

        let plain = render_status_text(&[entry(QueueState::Parked, None)]);
        assert!(plain.contains("parked"), "{plain}");
    }

    #[test]
    fn status_text_shows_dependency_parks_and_pending_resumes() {
        let mut waiting = entry(QueueState::Parked, None);
        waiting.item.parked_from = Some(ParkedFrom::Dependency);
        waiting.item.parked_reason = Some("waiting on parked alpha#3".into());
        let text = render_status_text(&[waiting]);
        assert!(
            text.contains("waiting ") && text.contains("waiting on parked alpha#3"),
            "{text}"
        );

        let mut resuming = entry(QueueState::Ready, None);
        resuming.item.parked_reason = None;
        resuming.item.resume_from_step = Some("verify".into());
        let text = render_status_text(&[resuming]);
        assert!(text.contains("resume from step verify"), "{text}");
    }

    #[test]
    fn status_text_names_the_merge_a_ready_item_waits_for() {
        let mut held = entry(QueueState::Ready, None);
        held.item.parked_reason = None;
        held.waiting_for_merge = Some(WaitingForMerge {
            item_id: "j".into(),
            repo_slug: "alpha".into(),
            source_id: "298".into(),
            base_branch: "main".into(),
            state: QueueState::Merging,
            pr_number: Some(12),
        });
        let text = render_status_text(std::slice::from_ref(&held));
        assert!(text.contains("ready"), "{text}");
        assert!(text.ends_with("waiting for #298 to merge"), "{text}");

        held.item.resume_from_step = Some("verify".into());
        let text = render_status_text(&[held]);
        assert!(
            text.ends_with("waiting for #298 to merge, then resume from step verify"),
            "{text}"
        );
    }

    #[test]
    fn status_text_shows_an_answered_run_waiting_for_a_slot() {
        let mut held = entry(QueueState::Gated, None);
        held.item.parked_reason = None;
        held.waiting_for_slot = Some(WaitingForSlot {
            run_id: "GATERUN3".into(),
            step_name: "review-stop".into(),
            answered_at: "2026-12-13T10:00:00Z".into(),
        });
        let text = render_status_text(std::slice::from_ref(&held));
        assert!(text.contains("gated"), "{text}");
        assert!(
            text.ends_with("answered at gate review-stop; waiting for a free slot"),
            "{text}"
        );

        let json = conductor_core::queue::status_json(&[held], &RunnerStatus::default());
        assert_eq!(
            json["items"][0]["waiting_for_slot"],
            serde_json::json!({
                "run_id": "GATERUN3",
                "step_name": "review-stop",
                "answered_at": "2026-12-13T10:00:00Z",
            })
        );
        let plain = entry(QueueState::Gated, None);
        let json = conductor_core::queue::status_json(&[plain], &RunnerStatus::default());
        assert!(json["items"][0]["waiting_for_slot"].is_null());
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
