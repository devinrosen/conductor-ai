use crate::config::NotificationConfig;

pub mod anomalies;
pub mod catalog;
pub mod conductor_idle;
pub mod dedup;
pub mod event;
pub mod gates;
pub mod needs_you;
pub mod pending;
pub mod queue;
pub mod repo_hooks;
pub mod runs;
pub mod server_key;
pub mod session_idle;
pub mod sources;
#[cfg(test)]
mod tests;
pub mod transitions;
mod wait;
pub mod worktree;

pub use anomalies::*;
pub use catalog::{event_spec, EventField, EventSpec, EVENTS};
pub use conductor_idle::{
    conductor_busy_event, conductor_idle_event, ConductorIdleNotifier, CONDUCTOR_BUSY_EVENT_TYPE,
    CONDUCTOR_IDLE_EVENT_TYPE,
};
pub use dedup::{notification_claimed, try_claim_notification, SqliteDedupStore};
pub use event::{build_synthetic_event, build_synthetic_for_pattern};
pub use gates::*;
pub use needs_you::{
    needs_you_done_event, needs_you_summary_event, needs_you_waiting_event, NeedsYouFired,
    NeedsYouNotifier, NEEDS_YOU_DONE_EVENT_TYPE, NEEDS_YOU_WAITING_EVENT_TYPE,
};
pub use pending::*;
pub use queue::{
    fire_pool_or_run_event, fire_queue_disk_hold, fire_queue_empty, fire_queue_item_parked,
    fire_queue_items_not_ready, BranchSuitesFailedArgs, NeedsConductorArgs, NotReadyTicket,
    PoolOrRunEvent, QueueDiskHoldArgs, QueueEmptyArgs, QueueNotReadyArgs, QueueParkedArgs,
    ReleaseReadyArgs, ReleaseStartedArgs,
};
pub use runkon_notify::HookRunner;
pub use runs::*;
pub use server_key::fire_server_key_created;
pub use session_idle::*;
pub use sources::{EffectiveHook, HookSource, NotifyHooks};
pub use transitions::*;
pub use worktree::*;

/// Items older than this when first seen are not announced, so a first start doesn't burst
/// for months-old ones. Applies to feedback requests, idle sessions and the live events for gates.
/// `gate.waiting` hooks have no cutoff: a gate that still waits is announced at any age.
pub const NOTIFY_MAX_AGE_SECS: i64 = 24 * 60 * 60;

/// True when `created_at` (RFC 3339) is within `max_age` of `now`. Fails open (true) when
/// the timestamp can't be parsed, so a malformed value never suppresses a notification.
pub fn is_recent(
    created_at: &str,
    now: chrono::DateTime<chrono::Utc>,
    max_age: chrono::Duration,
) -> bool {
    match chrono::DateTime::parse_from_rfc3339(created_at) {
        Ok(t) => now.signed_duration_since(t.with_timezone(&chrono::Utc)) <= max_age,
        Err(_) => true,
    }
}

/// Returns `true` when at least one notification sink is configured: the
/// desktop/Slack sink (`[notifications] enabled`) or any `[[notify.hooks]]` entry (the user's, or those of a repo with `trust_hooks`).
///
/// Single source of truth for the `fire_*` early-return guards and for callers
/// that decide whether to load notification data at all.
pub fn notification_sink_configured(config: &NotificationConfig, hooks: NotifyHooks<'_>) -> bool {
    config.enabled || !hooks.is_empty()
}

/// Returns `true` if a notification should fire given the config and run outcome.
///
/// Pure function — no side effects — extracted so the three early-return guards
/// can be unit-tested without side effects.
///
/// When `config.workflows` is `None` (no legacy `[notifications.workflows]` block),
/// hook `on` patterns are the sole filter and this function always returns `true`.
/// When `Some(wf)`, the legacy per-event flags are respected (backward compat).
pub fn should_notify(config: &NotificationConfig, succeeded: bool) -> bool {
    let Some(wf) = &config.workflows else {
        return true;
    };
    if !config.enabled {
        return false;
    }
    if succeeded && !wf.on_success {
        return false;
    }
    if !succeeded && !wf.on_failure {
        return false;
    }
    true
}

/// Build the notification body string from the workflow name and optional target label.
pub fn notification_body(workflow_name: &str, target_label: Option<&str>) -> String {
    match target_label {
        Some(label) => format!("{workflow_name} on {label}"),
        None => workflow_name.to_string(),
    }
}

/// Parse `"repo_slug/branch"` from an optional target label.
///
/// Returns `("", "")` when the label is `None` or contains no `'/'` separator.
pub fn parse_target_label(label: Option<&str>) -> (&str, &str) {
    label.and_then(|s| s.split_once('/')).unwrap_or(("", ""))
}

/// Build a deep link URL for a workflow run.
///
/// Returns `Some(url)` when all three of `web_url`, `repo_id`, and `worktree_id` are
/// provided. Trailing slashes on `web_url` are trimmed automatically.
pub fn build_workflow_deep_link(
    web_url: Option<&str>,
    repo_id: Option<&str>,
    worktree_id: Option<&str>,
    run_id: &str,
) -> Option<String> {
    match (web_url, repo_id, worktree_id) {
        (Some(base), Some(repo), Some(wt)) => Some(format!(
            "{}/repos/{}/worktrees/{}/workflows/runs/{}",
            base.trim_end_matches('/'),
            repo,
            wt,
            run_id
        )),
        _ => None,
    }
}
