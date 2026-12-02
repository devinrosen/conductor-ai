use anyhow::{bail, Result};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::queue::{
    self, AddReport, AddSource, GhMergeLookup, Placement, QueueState, StatusEntry,
};

use crate::commands::QueueCommands;
use crate::helpers::truncate_str;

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
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&queue::status_json(&entries))?
                );
            } else {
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
    }
    Ok(())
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
                (QueueState::Parked, Some(r)) => r.to_string(),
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
    fn empty_queue_and_empty_add_have_messages() {
        assert_eq!(render_status_text(&[]), "Queue is empty.");
        assert_eq!(
            render_add_report(&AddReport::default()),
            "Nothing to queue."
        );
    }
}
