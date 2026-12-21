use std::sync::Arc;

use runkon_notify::{DedupStore, Event, Severity};

use crate::config::NotificationConfig;

use super::NotifyHooks;

use super::catalog::{
    GATE_PENDING_TOO_LONG, WORKFLOW_RUN_COST_SPIKE, WORKFLOW_RUN_DURATION_SPIKE,
    WORKFLOW_RUN_ORPHAN_RESUMED, WORKFLOW_RUN_REAPED,
};
use super::{build_workflow_deep_link, notification_body, parse_target_label};

fn stale_notifications_active(config: &NotificationConfig, notify_hooks: NotifyHooks<'_>) -> bool {
    let legacy_enabled = config
        .workflows
        .as_ref()
        .is_some_and(|wf| config.enabled && wf.on_stale);
    legacy_enabled || !notify_hooks.is_empty()
}

/// Fire a notification when orphaned/stuck workflow runs are auto-resumed on startup.
///
/// Deduped on `(dedup_key, "workflow_orphan_resumed")` via SQLite.
pub fn fire_orphan_resumed_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    run_ids: &[String],
) {
    if !stale_notifications_active(config, notify_hooks) {
        return;
    }
    if run_ids.is_empty() {
        return;
    }

    let first_run_id = run_ids.first().unwrap();
    let dedup_key = format!("orphan_resumed_{first_run_id}");

    let (workflow_name, target_label) = conn
        .query_row(
            "SELECT workflow_name, target_label FROM workflow_runs WHERE id = :id",
            rusqlite::named_params! { ":id": first_run_id },
            |row| {
                Ok((
                    row.get::<_, String>("workflow_name")?,
                    row.get::<_, Option<String>>("target_label")?,
                ))
            },
        )
        .unwrap_or_else(|e| {
            tracing::warn!(
                run_id = %first_run_id,
                "fire_orphan_resumed_notification: DB error fetching run metadata, \
                 notification will have empty fields: {e}"
            );
            (String::new(), None)
        });
    let event = orphan_resumed_event(
        first_run_id,
        run_ids.len(),
        workflow_name,
        target_label.as_deref(),
    );

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, &dedup_key, "workflow_orphan_resumed");
}

/// Build the `workflow_run.orphan_resumed` event for `count` resumed runs; the fields
/// describe the first one.
pub(crate) fn orphan_resumed_event(
    first_run_id: &str,
    count: usize,
    workflow_name: String,
    target_label: Option<&str>,
) -> Event {
    let body = if count == 1 {
        "1 stuck workflow run was automatically resumed".to_string()
    } else {
        format!("{count} stuck workflow runs were automatically resumed")
    };
    let (repo_slug, branch) = parse_target_label(target_label);
    let now = chrono::Utc::now().to_rfc3339();

    Event {
        kind: WORKFLOW_RUN_ORPHAN_RESUMED.into(),
        title: "Conductor \u{2014} Workflows Resumed".into(),
        body,
        severity: Severity::Warning,
        fields: [
            ("run_id".into(), first_run_id.to_string()),
            ("workflow_name".into(), workflow_name),
            ("repo_slug".into(), repo_slug.into()),
            ("branch".into(), branch.into()),
            ("timestamp".into(), now),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fire a notification when a stuck workflow run fails to auto-resume after being reaped.
///
/// Deduped on `(run_id, "workflow_run.reaped")` via SQLite.
#[allow(clippy::too_many_arguments)]
pub fn fire_heartbeat_stuck_failed_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    run_id: &str,
    workflow_name: &str,
    target_label: Option<&str>,
    error: &str,
) {
    if !stale_notifications_active(config, notify_hooks) {
        return;
    }

    let event = reaped_event(run_id, workflow_name, target_label, error);

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, run_id, "workflow_run.reaped");
}

/// Build the `workflow_run.reaped` event.
pub(crate) fn reaped_event(
    run_id: &str,
    workflow_name: &str,
    target_label: Option<&str>,
    error: &str,
) -> Event {
    let (repo_slug, branch) = parse_target_label(target_label);
    let body = notification_body(workflow_name, target_label);
    let now = chrono::Utc::now().to_rfc3339();

    Event {
        kind: WORKFLOW_RUN_REAPED.into(),
        title: "Conductor \u{2014} Dead Workflow Detected".into(),
        body,
        severity: Severity::Error,
        fields: [
            ("run_id".into(), run_id.into()),
            ("workflow_name".into(), workflow_name.into()),
            ("repo_slug".into(), repo_slug.into()),
            ("branch".into(), branch.into()),
            ("error".into(), error.into()),
            ("timestamp".into(), now),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fields shared by the cost and duration spike events.
pub struct SpikeCommon<'a> {
    pub run_id: &'a str,
    pub workflow_name: &'a str,
    pub target_label: Option<&'a str>,
    pub multiple: f64,
    pub duration_ms: Option<i64>,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    pub parent_workflow_run_id: Option<&'a str>,
    pub repo_id: Option<&'a str>,
    pub worktree_id: Option<&'a str>,
}

/// Build a spike event: the shared fields plus `extra` (e.g. `cost_usd`).
fn spike_event(
    web_url: Option<&str>,
    kind: &str,
    title: &str,
    c: &SpikeCommon<'_>,
    extra: Option<(&str, String)>,
) -> Event {
    let label = notification_body(c.workflow_name, c.target_label);
    let deep_link = build_workflow_deep_link(web_url, c.repo_id, c.worktree_id, c.run_id);
    let is_root = c.parent_workflow_run_id.is_none();
    let now = chrono::Utc::now().to_rfc3339();

    let mut fields: std::collections::HashMap<String, String> = [
        ("run_id".to_string(), c.run_id.to_string()),
        ("workflow_name".into(), c.workflow_name.into()),
        (
            "parent_workflow_run_id".into(),
            c.parent_workflow_run_id.unwrap_or("").into(),
        ),
        ("repo_slug".into(), c.repo_slug.into()),
        ("branch".into(), c.branch.into()),
        (
            "duration_ms".into(),
            c.duration_ms.map(|ms| ms.to_string()).unwrap_or_default(),
        ),
        ("url".into(), deep_link.as_deref().unwrap_or("").into()),
        ("timestamp".into(), now),
        ("multiple".into(), c.multiple.to_string()),
        ("is_root".into(), is_root.to_string()),
    ]
    .into_iter()
    .collect();
    if let Some((k, v)) = extra {
        fields.insert(k.into(), v);
    }

    Event {
        kind: kind.into(),
        title: title.into(),
        body: label,
        severity: Severity::Warning,
        fields: fields.into_iter().collect(),
    }
}

/// Parameters for [`fire_cost_spike_notification`].
pub struct CostSpikeArgs<'a> {
    pub common: SpikeCommon<'a>,
    pub cost_usd: f64,
}

/// Build the `workflow_run.cost_spike` event. `web_url` is `[notifications] web_url`.
pub(crate) fn cost_spike_event(web_url: Option<&str>, params: &CostSpikeArgs<'_>) -> Event {
    spike_event(
        web_url,
        WORKFLOW_RUN_COST_SPIKE,
        "Conductor \u{2014} Cost Spike",
        &params.common,
        Some(("cost_usd", params.cost_usd.to_string())),
    )
}

/// Fire a cost-spike notification for a completed workflow run.
///
/// Deduped on `(run_id, "workflow_run.cost_spike")` via SQLite.
/// The `when_field_gte: { "multiple" => threshold }` predicate on each hook config
/// controls which hooks actually fire.
pub fn fire_cost_spike_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    params: &CostSpikeArgs<'_>,
) {
    if notify_hooks.is_empty() {
        return;
    }

    let event = cost_spike_event(config.web_url.as_deref(), params);

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, params.common.run_id, "workflow_run.cost_spike");
}

/// Parameters for [`fire_duration_spike_notification`].
pub struct DurationSpikeArgs<'a> {
    pub common: SpikeCommon<'a>,
}

/// Build the `workflow_run.duration_spike` event. `web_url` is `[notifications] web_url`.
pub(crate) fn duration_spike_event(web_url: Option<&str>, params: &DurationSpikeArgs<'_>) -> Event {
    spike_event(
        web_url,
        WORKFLOW_RUN_DURATION_SPIKE,
        "Conductor \u{2014} Duration Spike",
        &params.common,
        None,
    )
}

/// Fire a duration-spike notification for a completed workflow run.
///
/// Deduped on `(run_id, "workflow_run.duration_spike")` via SQLite.
/// The `when_field_gte: { "multiple" => threshold }` predicate on each hook config
/// controls which hooks actually fire.
pub fn fire_duration_spike_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    params: &DurationSpikeArgs<'_>,
) {
    if notify_hooks.is_empty() {
        return;
    }

    let event = duration_spike_event(config.web_url.as_deref(), params);

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, params.common.run_id, "workflow_run.duration_spike");
}

/// The spike baseline is taken over the completed top-level runs of this many days.
pub const SPIKE_BASELINE_DAYS: u32 = 30;

/// A workflow with fewer completed top-level runs in the window has no spike baseline.
pub const SPIKE_BASELINE_MIN_RUNS: usize = 5;

/// The cost and duration spike events of `run`, which just made the transition `t`, against
/// `baseline`: a cost spike when the run has a cost and the baseline's average cost is above
/// zero, a duration spike when it has a duration and the baseline's p75 duration is above zero.
/// The hooks' `when_field_gte` decides which of them fire, on `multiple`.
pub(crate) fn spike_events(
    web_url: Option<&str>,
    baseline: &crate::workflow::SpikeBaseline,
    t: &super::WorkflowTerminalTransition,
    run: &crate::workflow::WorkflowRun,
) -> Vec<Event> {
    let common = |multiple: f64| SpikeCommon {
        run_id: &t.run_id,
        workflow_name: &t.workflow_name,
        target_label: t.target_label.as_deref(),
        multiple,
        duration_ms: run.total_duration_ms,
        repo_slug: &t.repo_slug,
        branch: &t.branch,
        parent_workflow_run_id: t.parent_workflow_run_id.as_deref(),
        repo_id: t.repo_id.as_deref(),
        worktree_id: t.worktree_id.as_deref(),
    };
    let mut events = Vec::new();
    let cost_usd = run
        .extensions
        .get::<crate::workflow::LlmRunMetrics>()
        .and_then(|m| m.total_cost_usd);
    if let Some(cost_usd) = cost_usd {
        if baseline.avg_cost_usd > 0.0 {
            events.push(cost_spike_event(
                web_url,
                &CostSpikeArgs {
                    common: common(cost_usd / baseline.avg_cost_usd),
                    cost_usd,
                },
            ));
        }
    }
    if let Some(duration_ms) = run.total_duration_ms {
        if baseline.p75_duration_ms > 0.0 {
            events.push(duration_spike_event(
                web_url,
                &DurationSpikeArgs {
                    common: common(duration_ms as f64 / baseline.p75_duration_ms),
                },
            ));
        }
    }
    events
}

/// Fire the cost and duration spike notifications of `run`, which just made the transition `t`
/// (see [`spike_events`]). Only a completed top-level run that isn't a dry run is compared, with
/// the baseline of [`crate::workflow::get_workflow_spike_baseline`]. Each event is deduped on
/// `(run_id, kind)` via SQLite.
///
/// The run's totals are written just after its status (`run_figures`, #4057). A poll that lands
/// between the two writes sees the run ended without them and compares nothing; the window is
/// milliseconds, so that is accepted.
pub fn fire_spike_notifications(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    t: &super::WorkflowTerminalTransition,
    run: &crate::workflow::WorkflowRun,
) {
    if notify_hooks.is_empty() || !t.succeeded || t.parent_workflow_run_id.is_some() || run.dry_run
    {
        return;
    }
    let baseline = match crate::workflow::get_workflow_spike_baseline(
        conn,
        &run.workflow_name,
        SPIKE_BASELINE_DAYS,
        SPIKE_BASELINE_MIN_RUNS,
    ) {
        Ok(Some(baseline)) => baseline,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                run_id = %t.run_id,
                "could not read the spike baseline of workflow '{}': {e}",
                run.workflow_name
            );
            return;
        }
    };
    for event in spike_events(config.web_url.as_deref(), &baseline, t, run) {
        notify_hooks
            .runner_for(conn, &event)
            .with_dedup_store(dedup_store.clone())
            .fire_with_dedup(&event, &t.run_id, &event.kind);
    }
}

/// Parameters for [`fire_gate_pending_too_long_notification`].
pub struct GatePendingTooLongArgs<'a> {
    pub step_id: &'a str,
    pub step_name: &'a str,
    pub workflow_run_id: &'a str,
    pub workflow_name: &'a str,
    pub target_label: Option<&'a str>,
    pub pending_ms: u64,
    pub duration_ms: Option<i64>,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    pub repo_id: Option<&'a str>,
    pub worktree_id: Option<&'a str>,
}

/// Build the `gate.pending_too_long` event. `web_url` is `[notifications] web_url`.
pub(crate) fn gate_pending_too_long_event(
    web_url: Option<&str>,
    params: &GatePendingTooLongArgs<'_>,
) -> Event {
    let label = notification_body(params.workflow_name, params.target_label);
    let deep_link = build_workflow_deep_link(
        web_url,
        params.repo_id,
        params.worktree_id,
        params.workflow_run_id,
    );
    let now = chrono::Utc::now().to_rfc3339();

    Event {
        kind: GATE_PENDING_TOO_LONG.into(),
        title: "Conductor \u{2014} Gate Pending Too Long".into(),
        body: label,
        severity: Severity::Warning,
        fields: [
            ("run_id".into(), params.workflow_run_id.into()),
            ("step_id".into(), params.step_id.into()),
            ("step_name".into(), params.step_name.into()),
            ("repo_slug".into(), params.repo_slug.into()),
            ("branch".into(), params.branch.into()),
            (
                "duration_ms".into(),
                params
                    .duration_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_default(),
            ),
            ("url".into(), deep_link.as_deref().unwrap_or("").into()),
            ("timestamp".into(), now),
            ("pending_ms".into(), params.pending_ms.to_string()),
        ]
        .into_iter()
        .collect(),
    }
}

/// `gate.pending_too_long`'s `pending_ms`: how long a gate that began waiting at `since` has
/// waited at `now`, through [`crate::waits::waited_for`]. Zero when `since` can't be read.
pub fn gate_pending_ms(since: &str, now: chrono::DateTime<chrono::Utc>) -> u64 {
    crate::waits::waited_for(since, now)
        .map_or(0, |d| u64::try_from(d.num_milliseconds()).unwrap_or(0))
}

/// Fire a notification when a gate step has been waiting longer than the configured threshold.
///
/// The pre-dispatch check uses the conductor-level `gate_pending_ms` field so that the
/// dedup slot is not claimed when no hook would fire. Deduped on
/// `(step_id, "gate.pending_too_long")` via SQLite.
pub fn fire_gate_pending_too_long_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    params: &GatePendingTooLongArgs<'_>,
) {
    const DEFAULT_THRESHOLD_MS: u64 = 1_800_000; // 30 minutes

    let hooks = notify_hooks.effective(conn, params.repo_slug, "gate.pending_too_long");
    let has_qualifying_hook = hooks.iter().any(|h| {
        let threshold = h
            .hook
            .when_field_gte
            .as_ref()
            .and_then(|m| m.get("pending_ms").copied())
            .unwrap_or(DEFAULT_THRESHOLD_MS as f64);
        params.pending_ms as f64 >= threshold
    });
    if !has_qualifying_hook {
        return;
    }

    let event = gate_pending_too_long_event(config.web_url.as_deref(), params);

    super::sources::runner_from(&hooks)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, params.step_id, "gate.pending_too_long");
}
