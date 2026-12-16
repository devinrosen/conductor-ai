//! `queue.item_parked` and `queue.empty`: the milestone queue stopped on an item and needs a
//! person (#3496, #3497, #3891), or has nothing left to run (#3497). `queue.items_not_ready`:
//! the queue's check held new tickets as not ready, all announced together (#3872).

use std::sync::Arc;

use runkon_notify::{DedupStore, Event, Severity};

use crate::config::NotificationConfig;
use crate::waits::PersonRequestKind;

use super::catalog::{QUEUE_EMPTY, QUEUE_ITEMS_NOT_READY, QUEUE_ITEM_PARKED};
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
    /// What the parked item asks of a person: its person request's kind (#3928).
    /// `MergeSignOff` waits for a sign-off (`conductor queue approve`), `AlreadyFixed` for a
    /// person to confirm and close the ticket (`conductor queue retry --close-as-fixed`,
    /// #3891), and `Failed` for a decision about the failure. The title and the
    /// `sign_off_needed` and `already_fixed` fields come from it.
    pub kind: &'a PersonRequestKind,
    pub merge_run_id: Option<&'a str>,
    /// The failed run: the ticket run or the `verify-and-merge` run.
    pub run_id: Option<&'a str>,
    /// The step the run failed at, when known.
    pub failed_step: Option<&'a str>,
    /// `<repo>#<n>` of the items parked with this one because they depend on it.
    pub dependents: &'a [String],
}

/// Build the `queue.item_parked` event. The body names the repo, the ticket and the PR.
pub(crate) fn queue_parked_event(args: &QueueParkedArgs<'_>) -> Event {
    let pr = args
        .pr_number
        .map(|n| format!(" (PR #{n})"))
        .unwrap_or_default();
    let sign_off_needed = matches!(args.kind, PersonRequestKind::MergeSignOff { .. });
    let already_fixed = matches!(args.kind, PersonRequestKind::AlreadyFixed);
    let title = if sign_off_needed {
        "Conductor \u{2014} PR needs sign-off"
    } else if already_fixed {
        "Conductor \u{2014} Already fixed, confirm"
    } else {
        "Conductor \u{2014} Queue ticket failed"
    };
    Event {
        kind: QUEUE_ITEM_PARKED.into(),
        title: title.into(),
        body: format!(
            "{}#{}{pr}: {}{}",
            args.repo_slug,
            args.ticket,
            args.reason,
            if args.dependents.is_empty() {
                String::new()
            } else {
                format!("; waiting on it: {}", args.dependents.join(", "))
            }
        ),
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
            ("kind".into(), args.kind.as_str().to_string()),
            ("sign_off_needed".into(), sign_off_needed.to_string()),
            ("already_fixed".into(), already_fixed.to_string()),
            (
                "merge_run_id".into(),
                args.merge_run_id.unwrap_or("").to_string(),
            ),
            ("run_id".into(), args.run_id.unwrap_or("").to_string()),
            (
                "failed_step".into(),
                args.failed_step.unwrap_or("").to_string(),
            ),
            ("dependents".into(), args.dependents.join(",")),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// What a `queue.empty` event describes: where the queue ended up.
#[derive(Debug, Clone, Copy)]
pub struct QueueEmptyArgs<'a> {
    pub merged: usize,
    /// Items closed as already fixed (#3891).
    pub closed: usize,
    pub parked: usize,
    pub cancelled: usize,
    /// `<repo>#<n>` of the parked items.
    pub parked_tickets: &'a [String],
    /// The parked items again, by what they mean to a person. For the body only: the fields
    /// keep counting them together.
    pub failed: &'a [String],
    pub needs_sign_off: &'a [String],
    pub waiting: &'a [String],
    /// Items whose run found them already fixed, waiting for a person to confirm (#3891).
    pub already_fixed: &'a [String],
}

/// Build the `queue.empty` event: nothing is left to run.
pub(crate) fn queue_empty_event(args: &QueueEmptyArgs<'_>) -> Event {
    let mut parked = String::new();
    for (tickets, what) in [
        (args.failed, "failed"),
        (args.needs_sign_off, "waiting for a sign-off"),
        (args.already_fixed, "already fixed, to confirm"),
        (args.waiting, "waiting on another ticket"),
    ] {
        if !tickets.is_empty() {
            parked.push_str(&format!(
                ", {} {what} ({})",
                tickets.len(),
                tickets.join(", ")
            ));
        }
    }
    Event {
        kind: QUEUE_EMPTY.into(),
        title: "Conductor \u{2014} Queue empty".into(),
        body: format!(
            "Milestone queue is empty: {} merged{}{parked}",
            args.merged,
            if args.closed > 0 {
                format!(", {} closed as already fixed", args.closed)
            } else {
                String::new()
            }
        ),
        severity: Severity::Info,
        fields: [
            ("merged".to_string(), args.merged.to_string()),
            ("closed".into(), args.closed.to_string()),
            ("parked".into(), args.parked.to_string()),
            ("cancelled".into(), args.cancelled.to_string()),
            ("parked_tickets".into(), args.parked_tickets.join(",")),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// One ticket a `queue.items_not_ready` event lists.
#[derive(Debug, Clone)]
pub struct NotReadyTicket {
    /// `<repo>#<n>`
    pub label: String,
    pub url: String,
    /// The check's questions; the body shows their first line.
    pub questions: String,
}

/// What a `queue.items_not_ready` event describes: every ticket the check holds now.
#[derive(Debug, Clone, Copy)]
pub struct QueueNotReadyArgs<'a> {
    pub tickets: &'a [NotReadyTicket],
}

/// Build the `queue.items_not_ready` event: one message for all the held tickets.
pub(crate) fn queue_not_ready_event(args: &QueueNotReadyArgs<'_>) -> Event {
    let lines: Vec<String> = args
        .tickets
        .iter()
        .map(|t| {
            let first = crate::queue::check::first_question(&t.questions);
            format!("{}: {first}", t.label)
        })
        .collect();
    let n = args.tickets.len();
    Event {
        kind: QUEUE_ITEMS_NOT_READY.into(),
        title: "Conductor \u{2014} Queue tickets not ready".into(),
        body: format!(
            "{n} queued ticket{} not ready; answer on the ticket, or run `conductor queue approve` \
             to start one anyway. {}",
            if n == 1 { " is" } else { "s are" },
            lines.join("; ")
        ),
        severity: Severity::Warning,
        fields: [
            ("count".to_string(), n.to_string()),
            (
                "tickets".into(),
                args.tickets
                    .iter()
                    .map(|t| t.label.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            (
                "ticket_urls".into(),
                args.tickets
                    .iter()
                    .map(|t| t.url.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fire `event` of `kind` through the configured sinks, deduped on `(dedup_key, kind)`. Does
/// nothing when no notification sink is configured.
fn fire_queue_event(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    dedup_key: &str,
    event: &Event,
    kind: &str,
) {
    if !notification_sink_configured(config, notify_hooks) {
        return;
    }
    notify_hooks
        .runner_for(conn, event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(event, dedup_key, kind);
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
    let event = queue_parked_event(args);
    fire_queue_event(
        conn,
        config,
        notify_hooks,
        dedup_store,
        dedup_key,
        &event,
        QUEUE_ITEM_PARKED,
    );
}

/// Fire `queue.empty` for `args`, deduped on `(dedup_key, "queue.empty")` so two runners or a
/// restart mid-tick announce one emptying once. Does nothing when no notification sink is
/// configured.
pub fn fire_queue_empty(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    dedup_key: &str,
    args: &QueueEmptyArgs<'_>,
) {
    let event = queue_empty_event(args);
    fire_queue_event(
        conn,
        config,
        notify_hooks,
        dedup_store,
        dedup_key,
        &event,
        QUEUE_EMPTY,
    );
}

/// Fire `queue.items_not_ready` for `args`, deduped on `(dedup_key, "queue.items_not_ready")` so
/// a restart or a later tick doesn't announce the same held tickets twice. Does nothing when no
/// notification sink is configured.
pub fn fire_queue_items_not_ready(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    dedup_key: &str,
    args: &QueueNotReadyArgs<'_>,
) {
    let event = queue_not_ready_event(args);
    fire_queue_event(
        conn,
        config,
        notify_hooks,
        dedup_store,
        dedup_key,
        &event,
        QUEUE_ITEMS_NOT_READY,
    );
}
