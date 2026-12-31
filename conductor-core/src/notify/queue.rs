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
    POOL_GRANTED, POOL_WAITING, QUEUE_BRANCH_SUITES_FAILED, QUEUE_DISK_HOLD, QUEUE_EMPTY,
    QUEUE_ITEMS_NOT_READY, QUEUE_ITEM_PARKED, QUEUE_NEEDS_CONDUCTOR, QUEUE_RELEASE_READY,
    QUEUE_RELEASE_STARTED, RUN_RESUMED, RUN_SUSPENDED,
};
use super::{notification_sink_configured, NotifyHooks, NotifyHooksExt as _};

/// `""` for one, `"s"` otherwise: the plural ending of a counted noun.
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Build a queue event: the shape every builder in this file shares, stamped with the time.
fn queue_event(
    kind: &str,
    title: &str,
    body: String,
    severity: Severity,
    fields: Vec<(&str, String)>,
) -> Event {
    Event {
        kind: kind.into(),
        title: title.into(),
        body,
        severity,
        fields: fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .chain([("timestamp".to_string(), chrono::Utc::now().to_rfc3339())])
            .collect(),
    }
}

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
    queue_event(
        QUEUE_ITEM_PARKED,
        title,
        format!(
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
        Severity::Warning,
        vec![
            ("repo_slug", args.repo_slug.to_string()),
            ("ticket", args.ticket.to_string()),
            ("ticket_url", args.ticket_url.to_string()),
            (
                "pr_number",
                args.pr_number.map(|n| n.to_string()).unwrap_or_default(),
            ),
            ("pr_url", args.pr_url.unwrap_or("").to_string()),
            ("reason", args.reason.to_string()),
            ("kind", args.kind.as_str().to_string()),
            ("sign_off_needed", sign_off_needed.to_string()),
            ("already_fixed", already_fixed.to_string()),
            ("merge_run_id", args.merge_run_id.unwrap_or("").to_string()),
            ("run_id", args.run_id.unwrap_or("").to_string()),
            ("failed_step", args.failed_step.unwrap_or("").to_string()),
            ("dependents", args.dependents.join(",")),
        ],
    )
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
    queue_event(
        QUEUE_EMPTY,
        "Conductor \u{2014} Queue empty",
        format!(
            "Milestone queue is empty: {} merged{}{parked}",
            args.merged,
            if args.closed > 0 {
                format!(", {} closed as already fixed", args.closed)
            } else {
                String::new()
            }
        ),
        Severity::Info,
        vec![
            ("merged", args.merged.to_string()),
            ("closed", args.closed.to_string()),
            ("parked", args.parked.to_string()),
            ("cancelled", args.cancelled.to_string()),
            ("parked_tickets", args.parked_tickets.join(",")),
        ],
    )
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
    queue_event(
        QUEUE_ITEMS_NOT_READY,
        "Conductor \u{2014} Queue tickets not ready",
        format!(
            "{n} queued ticket{} {} not ready; answer on the ticket, or run `conductor queue approve` \
             to start one anyway. {}",
            plural(n),
            if n == 1 { "is" } else { "are" },
            lines.join("; ")
        ),
        Severity::Warning,
        vec![
            ("count", n.to_string()),
            (
                "tickets",
                args.tickets
                    .iter()
                    .map(|t| t.label.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            (
                "ticket_urls",
                args.tickets
                    .iter()
                    .map(|t| t.url.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        ],
    )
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
    queue_event(
        QUEUE_DISK_HOLD,
        "Conductor \u{2014} Queue holds new work",
        format!(
            "Queue holds new work: {} has {:.1} GB free (limit {} GB). Runs in flight go on; it \
             starts again by itself once there is room.",
            args.path, args.free_gb, args.min_free_gb
        ),
        Severity::Warning,
        vec![
            ("path", args.path.to_string()),
            ("free_gb", format!("{:.1}", args.free_gb)),
            ("min_free_gb", args.min_free_gb.to_string()),
            ("since", args.since.to_string()),
        ],
    )
}

/// What a `queue.branch_suites_failed` event describes (#4491): a base branch whose device suites
/// failed twice, and whose merges the queue holds.
#[derive(Debug, Clone, Copy)]
pub struct BranchSuitesFailedArgs<'a> {
    pub repo_slug: &'a str,
    pub base_branch: &'a str,
    pub sha: &'a str,
    pub failing_tests: &'a [String],
    /// `#<n>` (or the ticket, for a merge with no PR number) of each PR merged since the last
    /// good commit.
    pub merged_prs: &'a [String],
    pub run_id: &'a str,
}

/// Build the `queue.branch_suites_failed` event: merges into the base wait for a person.
pub(crate) fn branch_suites_failed_event(args: &BranchSuitesFailedArgs<'_>) -> Event {
    let short = crate::queue::branch_suites::short_sha(args.sha);
    let tests = if args.failing_tests.is_empty() {
        String::new()
    } else {
        format!(" Failing: {}.", args.failing_tests.join(", "))
    };
    let prs = if args.merged_prs.is_empty() {
        String::new()
    } else {
        format!(
            " Merged since the last good commit: {}.",
            args.merged_prs.join(", ")
        )
    };
    queue_event(
        QUEUE_BRANCH_SUITES_FAILED,
        "Conductor \u{2014} Device suites failed on a base branch",
        format!(
            "{} {}: the device suites failed twice on {short}, so the queue merges nothing more \
             into it.{tests}{prs} Run `{}` after a fix, or `--accept` to go on.",
            args.repo_slug,
            args.base_branch,
            crate::queue::branch_suites::retry_command(args.repo_slug, args.base_branch, true)
        ),
        Severity::Warning,
        vec![
            ("repo_slug", args.repo_slug.to_string()),
            ("base_branch", args.base_branch.to_string()),
            ("sha", args.sha.to_string()),
            ("failing_tests", args.failing_tests.join(",")),
            ("merged_prs", args.merged_prs.join(",")),
            ("run_id", args.run_id.to_string()),
        ],
    )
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
    queue_event(
        QUEUE_RELEASE_READY,
        "Conductor \u{2014} Release ready to ship",
        format!(
            "{} {} is ready to ship: its milestone has no open issue left ({} queue item{} \
             merged). Run the release steps; the items queued after it wait until it ships.",
            args.repo_slug,
            args.version,
            args.merged,
            plural(args.merged)
        ),
        Severity::Info,
        vec![
            ("repo_slug", args.repo_slug.to_string()),
            ("version", args.version.to_string()),
            ("milestone_url", args.milestone_url.to_string()),
            ("merged", args.merged.to_string()),
        ],
    )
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
    queue_event(
        QUEUE_RELEASE_STARTED,
        "Conductor \u{2014} Release shipped with open issues",
        format!(
            "{} {} shipped with {} open issue{} in its milestone: {}. The items queued after it \
             start on {} anyway; move those issues to a later milestone.",
            args.repo_slug,
            args.version,
            args.open_issues.len(),
            plural(args.open_issues.len()),
            args.open_issues.join("; "),
            args.branch
        ),
        Severity::Warning,
        vec![
            ("repo_slug", args.repo_slug.to_string()),
            ("version", args.version.to_string()),
            ("branch", args.branch.to_string()),
            ("open_issues", args.open_issues.join("; ")),
        ],
    )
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
    queue_event(
        QUEUE_NEEDS_CONDUCTOR,
        "Conductor \u{2014} Queue needs a newer conductor",
        format!(
            "Install conductor {}, then `conductor queue run`: pipeline base {} on {} {} needs \
             it, and the queue runner is {}. Waiting: {}.",
            args.min_conductor,
            args.base_version,
            args.repo_slug,
            args.base_branch,
            args.build,
            args.items.join(", ")
        ),
        Severity::Warning,
        vec![
            ("repo_slug", args.repo_slug.to_string()),
            ("base_branch", args.base_branch.to_string()),
            ("base_version", args.base_version.to_string()),
            ("min_conductor", args.min_conductor.to_string()),
            ("build", args.build.to_string()),
            ("items", args.items.join(",")),
        ],
    )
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
    let mut fields = vec![
        ("repo_slug", args.repo_slug.to_string()),
        ("ticket", args.ticket.to_string()),
        ("pool", args.pool.to_string()),
        ("run_id", args.run_id.to_string()),
        ("step", args.step.to_string()),
    ];
    if args.name == RUN_RESUMED {
        fields.push(("reason", args.reason.to_string()));
    }
    queue_event(args.name, title, body, Severity::Info, fields)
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
