//! `queue.item_parked` and `queue.empty`: the milestone queue stopped on an item and needs a
//! person (#3496, #3497, #3891), or has nothing left to run (#3497). `queue.items_not_ready`:
//! the queue's check held new tickets as not ready, all announced together (#3872).
//! `queue.disk_hold`: the runner starts nothing new while the build disk is nearly full (#4449).
//! `queue.release_ready`, `queue.release_started` and `queue.needs_conductor`: a release is ready
//! to ship, one shipped with issues still open, and items wait for a newer conductor (#3819). `pool.*` and
//! `run.*`: places in the queue's pools, for the queue on runkon-queue (#4020).

use std::sync::Arc;

use runkon_notify::{DedupStore, Event, Severity};

use crate::config::NotificationConfig;
use crate::waits::PersonRequestKind;

use super::catalog::{
    POOL_GRANTED, POOL_WAITING, QUEUE_DISK_HOLD, QUEUE_EMPTY, QUEUE_ITEMS_NOT_READY,
    QUEUE_ITEM_PARKED, QUEUE_NEEDS_CONDUCTOR, QUEUE_RELEASE_READY, QUEUE_RELEASE_STARTED,
    RUN_RESUMED, RUN_SUSPENDED,
};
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

/// What a `queue.disk_hold` event describes (#4449): the file system that is short of space.
#[derive(Debug, Clone, Copy)]
pub struct QueueDiskHoldArgs<'a> {
    pub path: &'a str,
    pub free_gb: f64,
    pub min_free_gb: u64,
    /// When the hold began (RFC 3339).
    pub since: &'a str,
}

/// Build the `queue.disk_hold` event: the queue starts nothing new until there is room.
pub(crate) fn queue_disk_hold_event(args: &QueueDiskHoldArgs<'_>) -> Event {
    Event {
        kind: QUEUE_DISK_HOLD.into(),
        title: "Conductor \u{2014} Queue holds new work".into(),
        body: format!(
            "Queue holds new work: {} has {:.1} GB free (limit {} GB). Runs in flight go on; it \
             starts again by itself once there is room.",
            args.path, args.free_gb, args.min_free_gb
        ),
        severity: Severity::Warning,
        fields: [
            ("path".to_string(), args.path.to_string()),
            ("free_gb".into(), format!("{:.1}", args.free_gb)),
            ("min_free_gb".into(), args.min_free_gb.to_string()),
            ("since".into(), args.since.to_string()),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// What a `queue.release_ready` event describes (#3819).
#[derive(Debug, Clone, Copy)]
pub struct ReleaseReadyArgs<'a> {
    pub repo_slug: &'a str,
    pub version: &'a str,
    /// Empty for a repo without a GitHub milestone.
    pub milestone_url: &'a str,
    pub merged: usize,
}

/// Build the `queue.release_ready` event: the release has no open issue left.
pub(crate) fn release_ready_event(args: &ReleaseReadyArgs<'_>) -> Event {
    Event {
        kind: QUEUE_RELEASE_READY.into(),
        title: "Conductor \u{2014} Release ready to ship".into(),
        body: format!(
            "{} {} is ready to ship: its milestone has no open issue left ({} queue item{} \
             merged). Run the release steps; the items queued after it wait until it ships.",
            args.repo_slug,
            args.version,
            args.merged,
            if args.merged == 1 { "" } else { "s" }
        ),
        severity: Severity::Info,
        fields: [
            ("repo_slug".to_string(), args.repo_slug.to_string()),
            ("version".into(), args.version.to_string()),
            ("milestone_url".into(), args.milestone_url.to_string()),
            ("merged".into(), args.merged.to_string()),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// What a `queue.release_started` event describes (#3819).
#[derive(Debug, Clone, Copy)]
pub struct ReleaseStartedArgs<'a> {
    pub repo_slug: &'a str,
    /// The release that shipped.
    pub version: &'a str,
    /// The next release's branch.
    pub branch: &'a str,
    /// The shipped milestone's open issues, `#n title`.
    pub open_issues: &'a [String],
}

/// Build the `queue.release_started` event: a release shipped with open issues, and the next one
/// starts anyway.
pub(crate) fn release_started_event(args: &ReleaseStartedArgs<'_>) -> Event {
    Event {
        kind: QUEUE_RELEASE_STARTED.into(),
        title: "Conductor \u{2014} Release shipped with open issues".into(),
        body: format!(
            "{} {} shipped with {} open issue{} in its milestone: {}. The items queued after it \
             start on {} anyway; move those issues to a later milestone.",
            args.repo_slug,
            args.version,
            args.open_issues.len(),
            if args.open_issues.len() == 1 { "" } else { "s" },
            args.open_issues.join("; "),
            args.branch
        ),
        severity: Severity::Warning,
        fields: [
            ("repo_slug".to_string(), args.repo_slug.to_string()),
            ("version".into(), args.version.to_string()),
            ("branch".into(), args.branch.to_string()),
            ("open_issues".into(), args.open_issues.join("; ")),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// What a `queue.needs_conductor` event describes (#3819).
#[derive(Debug, Clone, Copy)]
pub struct NeedsConductorArgs<'a> {
    pub repo_slug: &'a str,
    pub base_branch: &'a str,
    pub base_version: &'a str,
    pub min_conductor: &'a str,
    /// The runner's build.
    pub build: &'a str,
    /// `<repo>#<n>` of the items that wait.
    pub items: &'a [String],
}

/// Build the `queue.needs_conductor` event: items wait for a newer conductor to be installed.
pub(crate) fn needs_conductor_event(args: &NeedsConductorArgs<'_>) -> Event {
    Event {
        kind: QUEUE_NEEDS_CONDUCTOR.into(),
        title: "Conductor \u{2014} Queue needs a newer conductor".into(),
        body: format!(
            "Install conductor {}, then `conductor queue run`: pipeline base {} on {} {} needs \
             it, and the queue runner is {}. Waiting: {}.",
            args.min_conductor,
            args.base_version,
            args.repo_slug,
            args.base_branch,
            args.build,
            args.items.join(", ")
        ),
        severity: Severity::Warning,
        fields: [
            ("repo_slug".to_string(), args.repo_slug.to_string()),
            ("base_branch".into(), args.base_branch.to_string()),
            ("base_version".into(), args.base_version.to_string()),
            ("min_conductor".into(), args.min_conductor.to_string()),
            ("build".into(), args.build.to_string()),
            ("items".into(), args.items.join(",")),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// What a `pool.*` or `run.*` event describes (#4020): where a run or a queue item stands with
/// the places of the queue's pools. A value that doesn't apply is empty.
#[derive(Debug, Clone, Copy)]
pub struct PoolOrRunEvent<'a> {
    /// One of the four names in [`super::catalog`].
    pub name: &'a str,
    pub repo_slug: &'a str,
    /// The ticket's source id.
    pub ticket: &'a str,
    pub pool: &'a str,
    pub run_id: &'a str,
    pub step: &'a str,
    /// Why a run was resumed. Only `run.resumed` has it.
    pub reason: &'a str,
}

/// Build the event `args` describes.
pub(crate) fn pool_or_run_event(args: &PoolOrRunEvent<'_>) -> Event {
    let who = match (args.ticket, args.run_id) {
        ("", run_id) => format!("Run {run_id}"),
        (ticket, _) => format!("{}#{ticket}", args.repo_slug),
    };
    let (title, body) = match args.name {
        POOL_GRANTED => (
            "Conductor \u{2014} Pool place granted",
            format!("{who} got a place in pool {}", args.pool),
        ),
        POOL_WAITING => (
            "Conductor \u{2014} Waiting for a pool place",
            format!("{who} waits for a place in pool {}", args.pool),
        ),
        RUN_SUSPENDED => (
            "Conductor \u{2014} Run suspended",
            format!("{who}'s run waits for a place in pool {}", args.pool),
        ),
        _ => (
            "Conductor \u{2014} Run resumed",
            format!("{who}'s run was resumed ({})", args.reason),
        ),
    };
    let mut fields: std::collections::HashMap<String, String> = [
        ("repo_slug", args.repo_slug),
        ("ticket", args.ticket),
        ("pool", args.pool),
        ("run_id", args.run_id),
        ("step", args.step),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .collect();
    if args.name == RUN_RESUMED {
        fields.insert("reason".into(), args.reason.to_string());
    }
    fields.insert("timestamp".into(), chrono::Utc::now().to_rfc3339());
    Event {
        kind: args.name.into(),
        title: title.into(),
        body,
        severity: Severity::Info,
        fields,
    }
}

/// Fire the event `args` describes, to the hooks that ask for it by name or prefix
/// ([`super::catalog::opts_in`]). Not deduped: a run may wait and go on many times. Does nothing
/// when no notification sink is configured.
pub fn fire_pool_or_run_event(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    args: &PoolOrRunEvent<'_>,
) {
    if !notification_sink_configured(config, notify_hooks) {
        return;
    }
    let event = pool_or_run_event(args);
    notify_hooks.runner_for(conn, &event).fire(&event);
}

/// Fire `event` of `kind` through the configured sinks, deduped on `(dedup_key, kind)`. Does
/// nothing when no notification sink is configured.
pub(crate) fn fire_queue_event(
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

/// Fire `queue.disk_hold` for `args`, deduped on `(dedup_key, "queue.disk_hold")` so one hold is
/// announced once, whatever the runner's polls or restarts. Does nothing when no notification
/// sink is configured.
pub fn fire_queue_disk_hold(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    dedup_key: &str,
    args: &QueueDiskHoldArgs<'_>,
) {
    let event = queue_disk_hold_event(args);
    fire_queue_event(
        conn,
        config,
        notify_hooks,
        dedup_store,
        dedup_key,
        &event,
        QUEUE_DISK_HOLD,
    );
}
