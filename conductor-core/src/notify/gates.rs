use runkon_notify::{Event, Severity};

use crate::config::NotificationConfig;
use crate::waits::PersonRequestKind;

use crate::workflow::step_log::truncate_utf8;
use crate::workflow::GateType;

use super::catalog::GATE_WAITING;
use super::notification_body;

/// Build the notification title and body for a gate based on its type.
///
/// Pure function — no side effects — extracted so the formatting logic is
/// unit-testable without touching the dedup DB.
pub fn gate_notification_text(
    gate_type: Option<&GateType>,
    step_name: &str,
    workflow_name: &str,
    target_label: Option<&str>,
    gate_prompt: Option<&str>,
) -> (&'static str, String) {
    let wf = notification_body(workflow_name, target_label);

    match gate_type {
        Some(GateType::HumanApproval | GateType::HumanReview) => {
            let title = if matches!(gate_type, Some(GateType::HumanApproval)) {
                "Conductor \u{2014} Awaiting Your Approval"
            } else {
                "Conductor \u{2014} Review Requested"
            };
            let body = match gate_prompt {
                Some(prompt) => format!("{wf} \u{2192} {step_name}: {prompt}"),
                None => format!("{wf} \u{2192} {step_name}"),
            };
            (title, body)
        }
        Some(GateType::PrApproval) => {
            let title = "Conductor \u{2014} Awaiting PR Review";
            let body = format!("{wf}: PR needs review");
            (title, body)
        }
        Some(GateType::PrChecks) => {
            let title = "Conductor \u{2014} Waiting on CI";
            let body = format!("{wf}: PR checks running");
            (title, body)
        }
        Some(GateType::QualityGate) => {
            let title = "Conductor \u{2014} Quality Gate";
            let body = format!("{wf}: {step_name} evaluating");
            (title, body)
        }
        Some(GateType::Other(_)) | None => {
            let title = "Conductor \u{2014} Approval Required";
            let body = format!("{wf}: {step_name}");
            (title, body)
        }
    }
}

/// Parameters for `gate_event`.
pub struct GateNotificationParams<'a> {
    pub workflow_run_id: &'a str,
    pub step_id: &'a str,
    pub step_name: &'a str,
    pub workflow_name: &'a str,
    pub target_label: Option<&'a str>,
    pub gate_type: Option<&'a GateType>,
    pub gate_prompt: Option<&'a str>,
    pub repo_slug: &'a str,
    pub branch: &'a str,
    pub ticket_url: Option<String>,
    /// What the person is asked: the gate's person request kind.
    pub kind: &'a PersonRequestKind,
}

/// Returns `true` if a gate notification should fire given the config and gate type.
///
/// Pure function — no side effects — checks master `enabled` flag then maps
/// each gate type to its per-type config flag.
///
/// When `config.workflows` is `None` (no legacy `[notifications.workflows]` block),
/// hook `on` patterns are the sole filter and this function always returns `true`.
/// When `Some(wf)`, the legacy per-gate-type flags are respected (backward compat).
pub fn should_notify_gate(config: &NotificationConfig, gate_type: Option<&GateType>) -> bool {
    let Some(wf) = &config.workflows else {
        return true;
    };
    if !config.enabled {
        return false;
    }
    match gate_type {
        None => true,
        Some(GateType::HumanApproval | GateType::HumanReview) => wf.on_gate_human,
        Some(GateType::PrChecks) => wf.on_gate_ci,
        Some(GateType::PrApproval) => wf.on_gate_pr_review,
        Some(GateType::QualityGate) => false,
        Some(GateType::Other(_)) => true,
    }
}

/// Longest `gate_prompt` field, in bytes: shell hooks get it as an environment variable.
pub(crate) const MAX_GATE_PROMPT_BYTES: usize = 8 * 1024;

/// The `gate.waiting` title, naming what the person is asked.
fn gate_waiting_title(kind: &PersonRequestKind) -> String {
    format!("Conductor \u{2014} Gate Waiting: {}", kind.label())
}

/// Build the `gate.waiting` event for one gate. `run_id` holds the workflow step id, as it
/// always has; an answer needs `workflow_run_id` and `step_id`.
/// `gate_prompt` is left out when the gate has no prompt.
pub(crate) fn gate_event(params: &GateNotificationParams<'_>) -> Event {
    let label = notification_body(params.workflow_name, params.target_label);
    let now = chrono::Utc::now().to_rfc3339();
    let prompt = params.gate_prompt.filter(|p| !p.is_empty()).map(|p| {
        (
            "gate_prompt".to_string(),
            truncate_utf8(p, MAX_GATE_PROMPT_BYTES),
        )
    });

    Event {
        kind: GATE_WAITING.into(),
        title: gate_waiting_title(params.kind),
        body: label,
        severity: Severity::Info,
        fields: [
            ("run_id".into(), params.step_id.into()),
            ("workflow_run_id".into(), params.workflow_run_id.into()),
            ("step_id".into(), params.step_id.into()),
            ("step_name".into(), params.step_name.into()),
            ("repo_slug".into(), params.repo_slug.into()),
            ("branch".into(), params.branch.into()),
            (
                "ticket_url".into(),
                params.ticket_url.as_deref().unwrap_or("").into(),
            ),
            ("kind".into(), params.kind.as_str().into()),
            ("asks".into(), params.kind.asks()),
            ("timestamp".into(), now),
        ]
        .into_iter()
        .chain(prompt)
        .collect(),
    }
}

/// Determine the most "actionable" gate type from a slice of optional gate types.
///
/// Priority (highest to lowest): `HumanApproval` / `HumanReview`, then `PrApproval`,
/// then `PrChecks`, then `QualityGate`, then `Other` / `None`. Returns the
/// highest-priority type found, or `None` if the slice is empty.
fn most_urgent_gate_type<'a>(gate_types_slice: &[Option<&'a GateType>]) -> Option<&'a GateType> {
    let mut best: Option<&GateType> = None;
    let mut best_priority = 0u8;
    for gt in gate_types_slice {
        let p = match gt {
            Some(GateType::HumanApproval | GateType::HumanReview) => 4,
            Some(GateType::PrApproval) => 3,
            Some(GateType::PrChecks) => 2,
            Some(GateType::QualityGate) => 1,
            Some(GateType::Other(_)) | None => 0,
        };
        if p > best_priority {
            best_priority = p;
            best = *gt;
        }
    }
    best
}

/// Build the notification title and body for a grouped gate notification.
///
/// Pure function — no side effects. The title reflects the most urgent gate type
/// in the group; the body shows the workflow name, optional target, and count.
pub fn grouped_gate_notification_text(
    gate_types_slice: &[Option<&GateType>],
    workflow_name: &str,
    target_label: Option<&str>,
    count: usize,
) -> (&'static str, String) {
    let urgent = most_urgent_gate_type(gate_types_slice);
    let title = match urgent {
        Some(GateType::HumanApproval | GateType::HumanReview) => {
            "Conductor \u{2014} Awaiting Your Approval"
        }
        Some(GateType::PrApproval) => "Conductor \u{2014} Awaiting PR Review",
        Some(GateType::PrChecks) => "Conductor \u{2014} Waiting on CI",
        Some(GateType::QualityGate) => "Conductor \u{2014} Quality Gate",
        Some(GateType::Other(_)) | None => "Conductor \u{2014} Approval Required",
    };

    let wf = notification_body(workflow_name, target_label);
    let body = format!("{wf}: {count} gates pending");

    (title, body)
}

/// Parameters for `grouped_gate_event`.
pub struct GroupedGateNotificationParams<'a> {
    pub run_id: &'a str,
    pub workflow_name: &'a str,
    pub target_label: Option<&'a str>,
    pub gate_types: Vec<Option<&'a GateType>>,
    /// The steps of the gates this alert announces.
    pub step_ids: Vec<&'a str>,
    /// Gates this alert announces, which can be fewer than the run has waiting.
    pub count: usize,
    /// What the person is asked: the oldest announced gate's person request kind.
    pub kind: &'a PersonRequestKind,
}

/// Build the `gate.waiting` event for several gates in one run. `run_id` holds the
/// workflow run id.
pub(crate) fn grouped_gate_event(params: &GroupedGateNotificationParams<'_>) -> Event {
    let label = notification_body(params.workflow_name, params.target_label);
    let now = chrono::Utc::now().to_rfc3339();

    Event {
        kind: GATE_WAITING.into(),
        title: gate_waiting_title(params.kind),
        body: label,
        severity: Severity::Info,
        fields: [
            ("run_id".into(), params.run_id.into()),
            ("workflow_run_id".into(), params.run_id.into()),
            ("step_ids".into(), params.step_ids.join(",")),
            (
                "step_name".into(),
                format!("{} gates pending", params.count),
            ),
            ("count".into(), params.count.to_string()),
            ("kind".into(), params.kind.as_str().into()),
            ("asks".into(), params.kind.asks()),
            ("timestamp".into(), now),
        ]
        .into_iter()
        .collect(),
    }
}
