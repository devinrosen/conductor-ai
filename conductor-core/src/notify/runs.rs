use std::sync::Arc;

use runkon_notify::{DedupStore, Event, Severity};

use crate::config::NotificationConfig;

use super::NotifyHooks;

use super::catalog::{
    AGENT_RUN_COMPLETED, AGENT_RUN_FAILED, FEEDBACK_REQUESTED, WORKFLOW_RUN_COMPLETED,
    WORKFLOW_RUN_FAILED, WORKFLOW_RUN_STOPPED,
};
use super::{build_workflow_deep_link, notification_body, should_notify};

/// Narrow context bundle for [`fire_workflow_notification`].
pub struct NotificationCtx<'a> {
    pub conn: &'a rusqlite::Connection,
    pub config: &'a NotificationConfig,
    pub hooks: NotifyHooks<'a>,
    pub dedup_store: Arc<dyn DedupStore>,
}

/// Parameters for [`fire_workflow_notification`].
pub struct WorkflowNotificationArgs<'a> {
    pub run_id: &'a str,
    pub workflow_name: &'a str,
    pub target_label: Option<&'a str>,
    pub succeeded: bool,
    pub parent_workflow_run_id: Option<&'a str>,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    pub duration_ms: Option<u64>,
    pub ticket_url: Option<String>,
    pub error: Option<&'a str>,
    /// Conductor repo ID for deep-link construction. `None` for ephemeral PR runs.
    pub repo_id: Option<&'a str>,
    /// Conductor worktree ID for deep-link construction. `None` for ephemeral PR runs.
    pub worktree_id: Option<&'a str>,
}

/// Parameters for [`fire_agent_run_notification`].
pub struct AgentRunNotificationArgs<'a> {
    pub run_id: &'a str,
    pub worktree_slug: Option<&'a str>,
    pub succeeded: bool,
    pub error_msg: Option<&'a str>,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    pub duration_ms: Option<u64>,
    pub ticket_url: Option<String>,
}

/// Parameters for [`fire_feedback_notification`].
pub struct FeedbackNotificationParams<'a> {
    /// `feedback_requests.id`; the dedup key and the `feedback_id` field.
    pub request_id: &'a str,
    /// The agent run that asked; the `run_id` field.
    pub run_id: &'a str,
    pub prompt_preview: &'a str,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    /// `None` for repo-scoped agents, which have no worktree.
    pub worktree_slug: Option<&'a str>,
}

/// Repo and worktree context of an agent run, for feedback notifications.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedbackRunContext {
    pub repo_slug: String,
    pub branch: String,
    pub worktree_slug: Option<String>,
}

/// Resolve agent run ids to their repo slug, branch and worktree slug in one query.
///
/// Repo-scoped runs have no worktree, so `branch` is empty and `worktree_slug` is `None`.
/// Ids that match no run are absent from the map.
pub fn feedback_run_contexts(
    conn: &rusqlite::Connection,
    run_ids: &[&str],
) -> crate::error::Result<std::collections::HashMap<String, FeedbackRunContext>> {
    let mut unique: Vec<&str> = run_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(Default::default());
    }
    let sql = format!(
        "SELECT ar.id, COALESCE(r.slug, ''), COALESCE(w.branch, ''), w.slug \
         FROM agent_runs ar \
         LEFT JOIN worktrees w ON w.id = ar.worktree_id \
         LEFT JOIN repos r ON r.id = COALESCE(ar.repo_id, w.repo_id) \
         WHERE ar.id IN ({})",
        crate::db::sql_placeholders(unique.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(unique.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            FeedbackRunContext {
                repo_slug: row.get(1)?,
                branch: row.get(2)?,
                worktree_slug: row.get(3)?,
            },
        ))
    })?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (id, ctx) = row?;
        map.insert(id, ctx);
    }
    Ok(map)
}

/// `"<error> — cause: <cause>"`, skipping the suffix when the error already contains it.
pub(crate) fn merge_error_and_cause(error: Option<&str>, cause: Option<&str>) -> Option<String> {
    match (error, cause) {
        (Some(e), Some(c)) if !e.contains(c) => Some(format!("{e} \u{2014} cause: {c}")),
        (Some(e), _) => Some(e.to_string()),
        (None, Some(c)) => Some(format!("cause: {c}")),
        (None, None) => None,
    }
}

/// Fire a notification for a workflow run that reached a terminal state.
///
/// Deduped on `(run_id, "completed"|"failed"|"stopped")` via SQLite. A `stopped` run
/// (#3747), or a failed run that stopped on purpose the legacy way (see
/// [`crate::workflow::run_stop_reason`]), is a `stopped` event, gated like a failure.
pub fn fire_workflow_notification(
    ctx: &NotificationCtx<'_>,
    params: &WorkflowNotificationArgs<'_>,
) {
    let has_hooks = !ctx.hooks.is_empty();
    if !should_notify(ctx.config, params.succeeded) && !has_hooks {
        return;
    }

    let event = workflow_event(ctx, params);
    let event_type = match event.kind.as_str() {
        WORKFLOW_RUN_COMPLETED => "completed",
        WORKFLOW_RUN_STOPPED => "stopped",
        _ => "failed",
    };

    ctx.hooks
        .runner_for(ctx.conn, &event)
        .with_dedup_store(ctx.dedup_store.clone())
        .fire_with_dedup(&event, params.run_id, event_type);
}

/// How a terminal workflow run ended, as notifications present it.
///
/// The one place that decides Completed, Stopped or Failed: a failed run with a stop reason
/// stopped on purpose; a succeeded run ignores any stop reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome<'a> {
    Completed,
    /// Stopped on purpose, with the reason.
    Stopped(&'a str),
    Failed,
}

impl<'a> RunOutcome<'a> {
    fn new(succeeded: bool, stop_reason: Option<&'a str>) -> Self {
        match (succeeded, stop_reason) {
            (true, _) => Self::Completed,
            (false, Some(reason)) => Self::Stopped(reason),
            (false, None) => Self::Failed,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Stopped(_) => "Stopped",
            Self::Failed => "Failed",
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Completed => WORKFLOW_RUN_COMPLETED,
            Self::Stopped(_) => WORKFLOW_RUN_STOPPED,
            Self::Failed => WORKFLOW_RUN_FAILED,
        }
    }

    fn severity(self) -> Severity {
        match self {
            Self::Completed => Severity::Info,
            Self::Stopped(_) => Severity::Warning,
            Self::Failed => Severity::Error,
        }
    }
}

/// Why a run that didn't succeed stopped on purpose, or `None` when it failed.
///
/// Reads the run's `stop_reason`, which is set on a `stopped` run (#3747, from its `error`,
/// so a DSL `stop` without a step row counts too) and on a `failed` run whose deepest failed
/// step is a legacy `conductor-stop:` line or a person's gate rejection. A run that can't be
/// read falls back to the derived reason.
fn terminal_stop_reason(conn: &rusqlite::Connection, run_id: &str) -> Option<String> {
    match crate::workflow::get_workflow_run(conn, run_id) {
        Ok(Some(run)) => run.stop_reason,
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(run_id, error = %e, "run lookup for the stop reason failed");
            crate::workflow::run_stop_reason(conn, run_id)
        }
    }
}

/// Title and body of a web push for a terminal workflow run.
///
/// `stop_reason` is the run's `stop_reason` (set on a `stopped` run and on a failed run that
/// stopped on purpose the legacy way); it picks "Stopped" over "Failed", so a host never
/// decides that itself.
pub fn workflow_push_text(
    succeeded: bool,
    workflow_name: &str,
    stop_reason: Option<&str>,
) -> (String, String) {
    let outcome = RunOutcome::new(succeeded, stop_reason);
    let body = match outcome {
        RunOutcome::Completed => format!("Workflow '{workflow_name}' completed successfully"),
        RunOutcome::Stopped(reason) => format!("Workflow '{workflow_name}' stopped: {reason}"),
        RunOutcome::Failed => format!("Workflow '{workflow_name}' failed"),
    };
    (format!("Workflow {}", outcome.label()), body)
}

/// Build the event for a terminal workflow run, adding the nested failure cause when failed,
/// or the stop reason when the run stopped on purpose.
pub(crate) fn workflow_event(
    ctx: &NotificationCtx<'_>,
    params: &WorkflowNotificationArgs<'_>,
) -> Event {
    let body = notification_body(params.workflow_name, params.target_label);
    let deep_link = build_workflow_deep_link(
        ctx.config.web_url.as_deref(),
        params.repo_id,
        params.worktree_id,
        params.run_id,
    );
    let is_root = params.parent_workflow_run_id.is_none();
    let now = chrono::Utc::now().to_rfc3339();

    let mut fields: std::collections::HashMap<String, String> = [
        ("run_id".into(), params.run_id.into()),
        ("workflow_name".into(), params.workflow_name.into()),
        (
            "parent_workflow_run_id".into(),
            params.parent_workflow_run_id.unwrap_or("").into(),
        ),
        ("repo_slug".into(), params.repo_slug.into()),
        ("branch".into(), params.branch.into()),
        (
            "duration_ms".into(),
            params
                .duration_ms
                .map(|ms| ms.to_string())
                .unwrap_or_default(),
        ),
        (
            "ticket_url".into(),
            params.ticket_url.as_deref().unwrap_or("").into(),
        ),
        ("url".into(), deep_link.as_deref().unwrap_or("").into()),
        ("timestamp".into(), now),
        ("is_root".into(), is_root.to_string()),
    ]
    .into_iter()
    .collect();

    let stop_reason = if params.succeeded {
        None
    } else {
        terminal_stop_reason(ctx.conn, params.run_id)
    };
    let outcome = RunOutcome::new(params.succeeded, stop_reason.as_deref());
    match outcome {
        RunOutcome::Stopped(reason) => {
            fields.insert("reason".into(), reason.into());
        }
        RunOutcome::Completed | RunOutcome::Failed => {
            let cause = if outcome == RunOutcome::Failed {
                crate::workflow::run_failure_cause(ctx.conn, params.run_id)
            } else {
                None
            };
            if let Some(cause) = &cause {
                fields.insert("cause".into(), cause.clone());
            }
            if let Some(err) = merge_error_and_cause(params.error, cause.as_deref()) {
                fields.insert("error".into(), err);
            }
        }
    }

    Event {
        kind: outcome.kind().into(),
        title: format!("Conductor \u{2014} Workflow {}", outcome.label()),
        body,
        severity: outcome.severity(),
        fields,
    }
}

/// Build the `feedback.requested` event.
///
/// The body is `"<worktree or repo slug>: <prompt>"`, or the bare prompt with neither.
pub(crate) fn feedback_event(params: &FeedbackNotificationParams<'_>) -> Event {
    let label = params
        .worktree_slug
        .filter(|s| !s.is_empty())
        .or(Some(params.repo_slug).filter(|s| !s.is_empty()));
    let body = match label {
        Some(l) => format!("{l}: {}", params.prompt_preview),
        None => params.prompt_preview.to_string(),
    };
    Event {
        kind: FEEDBACK_REQUESTED.into(),
        title: "Conductor \u{2014} Feedback Requested".into(),
        body,
        severity: Severity::Info,
        fields: [
            ("run_id".into(), params.run_id.into()),
            ("feedback_id".into(), params.request_id.into()),
            ("prompt_preview".into(), params.prompt_preview.into()),
            ("repo_slug".into(), params.repo_slug.into()),
            ("branch".into(), params.branch.into()),
            (
                "worktree_slug".into(),
                params.worktree_slug.unwrap_or("").into(),
            ),
            ("timestamp".into(), chrono::Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// Fire a notification for an agent feedback request.
///
/// Deduped on `(request_id, "feedback_requested")` via SQLite.
pub fn fire_feedback_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    params: &FeedbackNotificationParams<'_>,
) {
    if !super::notification_sink_configured(config, notify_hooks) {
        return;
    }

    let event = feedback_event(params);

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, params.request_id, "feedback_requested");
}

/// Fire a notification for a standalone agent run that reached a terminal state.
///
/// Deduped on `(run_id, "agent_completed"|"agent_failed")` via SQLite.
pub fn fire_agent_run_notification(
    conn: &rusqlite::Connection,
    config: &NotificationConfig,
    notify_hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    params: &AgentRunNotificationArgs<'_>,
) {
    let has_hooks = !notify_hooks.is_empty();
    if !should_notify(config, params.succeeded) && !has_hooks {
        return;
    }

    let event_type = if params.succeeded {
        "agent_completed"
    } else {
        "agent_failed"
    };
    let event = agent_run_event(params);

    notify_hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, params.run_id, event_type);
}

/// Build the `agent_run.completed` / `agent_run.failed` event.
pub(crate) fn agent_run_event(params: &AgentRunNotificationArgs<'_>) -> Event {
    let label = params.worktree_slug.unwrap_or(params.run_id).to_string();
    let now = chrono::Utc::now().to_rfc3339();

    let mut fields: std::collections::HashMap<String, String> = [
        ("run_id".into(), params.run_id.into()),
        ("repo_slug".into(), params.repo_slug.into()),
        ("branch".into(), params.branch.into()),
        (
            "duration_ms".into(),
            params
                .duration_ms
                .map(|ms| ms.to_string())
                .unwrap_or_default(),
        ),
        (
            "ticket_url".into(),
            params.ticket_url.as_deref().unwrap_or("").into(),
        ),
        ("timestamp".into(), now),
    ]
    .into_iter()
    .collect();

    if let Some(err) = params.error_msg {
        fields.insert("error".into(), err.into());
    }

    let (kind, title, severity) = if params.succeeded {
        (
            AGENT_RUN_COMPLETED,
            "Conductor \u{2014} Agent Completed",
            Severity::Info,
        )
    } else {
        (
            AGENT_RUN_FAILED,
            "Conductor \u{2014} Agent Failed",
            Severity::Error,
        )
    };

    Event {
        kind: kind.into(),
        title: title.into(),
        body: label,
        severity,
        fields,
    }
}

#[cfg(test)]
mod push_text_tests {
    use super::*;

    #[test]
    fn completed_ignores_a_stop_reason() {
        for reason in [None, Some("r")] {
            let (title, body) = workflow_push_text(true, "wf", reason);
            assert_eq!(title, "Workflow Completed");
            assert_eq!(body, "Workflow 'wf' completed successfully");
        }
    }

    #[test]
    fn stopped_carries_the_reason() {
        let (title, body) = workflow_push_text(false, "wf", Some("r"));
        assert_eq!(title, "Workflow Stopped");
        assert_eq!(body, "Workflow 'wf' stopped: r");
    }

    #[test]
    fn failed_without_a_stop_reason() {
        let (title, body) = workflow_push_text(false, "wf", None);
        assert_eq!(title, "Workflow Failed");
        assert_eq!(body, "Workflow 'wf' failed");
    }
}
