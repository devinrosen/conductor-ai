//! `queue.item_parked`: the milestone queue stopped on an item and needs a person (#3496).

use std::sync::Arc;

use runkon_notify::{DedupStore, Event, Severity};

use crate::config::NotificationConfig;

use super::catalog::QUEUE_ITEM_PARKED;
use super::{notification_sink_configured, NotifyHooks};

/// What a `queue.item_parked` event describes.
#[derive(Debug, Clone, Copy)]
pub struct QueueParkedArgs<'a> {
    pub repo_slug: &'a str,
    /// The ticket's source id (`3496`).
    pub ticket: &'a str,
    pub ticket_url: &'a str,
    pub pr_number: Option<i64>,
    /// The PR's URL when the repo is on GitHub and the PR number is known.
    pub pr_url: Option<&'a str>,
    pub reason: &'a str,
    /// The item waits for a person's sign-off (`conductor queue approve`).
    pub sign_off_needed: bool,
    pub merge_run_id: Option<&'a str>,
}

/// Build the `queue.item_parked` event. The body names the repo, the ticket and the PR.
pub(crate) fn queue_parked_event(args: &QueueParkedArgs<'_>) -> Event {
    let pr = args
        .pr_number
        .map(|n| format!(" (PR #{n})"))
        .unwrap_or_default();
    let title = if args.sign_off_needed {
        "Conductor \u{2014} PR needs sign-off"
    } else {
        "Conductor \u{2014} Queue item parked"
    };
    Event {
        kind: QUEUE_ITEM_PARKED.into(),
        title: title.into(),
        body: format!("{}#{}{pr}: {}", args.repo_slug, args.ticket, args.reason),
        severity: Severity::Warning,
        fields: [
            ("repo_slug".to_string(), args.repo_slug.to_string()),
            ("ticket".into(), args.ticket.to_string()),
            ("ticket_url".into(), args.ticket_url.to_string()),
            (
                "pr_number".into(),
                args.pr_number.map(|n| n.to_string()).unwrap_or_default(),
            ),
            ("pr_url".into(), args.pr_url.unwrap_or("").to_string()),
            ("reason".into(), args.reason.to_string()),
            ("sign_off_needed".into(), args.sign_off_needed.to_string()),
            (
                "merge_run_id".into(),
                args.merge_run_id.unwrap_or("").to_string(),
            ),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fire `queue.item_parked` for `args`, deduped on `(dedup_key, "queue.item_parked")` so a
/// runner that restarts mid-tick doesn't announce the same park twice. Does nothing when no
/// notification sink is configured.
pub fn fire_queue_item_parked(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    dedup_key: &str,
    args: &QueueParkedArgs<'_>,
) {
    if !notification_sink_configured(config, notify_hooks) {
        return;
    }
    let event = queue_parked_event(args);
    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, dedup_key, QUEUE_ITEM_PARKED);
}
