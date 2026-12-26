//! The cap on what a queue item may cost while a watch mode lasts (#3999).
//!
//! The queue runner enforces it for every item of a repo, whoever started the item: when the
//! recorded cost of the item's ticket run and its child runs ([`crate::queue::cost::item_cost`])
//! goes over the cap, the run is paused ([`COST_CAP_BY`]), so the step that runs finishes and the
//! run stops before the next one. Once it is paused, the item is parked as failed with the cost
//! and the cap, and the pause request is cleared: a person's `queue retry` resumes the run from
//! the step it paused before. The cap it was parked at is kept on the item, which isn't stopped
//! again at that cap (or a lower one), only at a higher one.
//!
//! A pause counts as in effect only once no engine holds the run's tree (#4501). While a retried
//! run goes on, its root may still show the pause it was resumed from; that pause doesn't park the
//! item, and a pause in effect parks it only when [`should_cap`] says so.
//!
//! Only the ticket run is capped. A `prepare-merge` or merge run that parks reruns from its
//! start, so its retry couldn't resume where the cap stopped it, and costs little.

use rusqlite::Connection;

use super::modes::Limits;
use crate::error::Result;
use crate::pipeline::AgentPolicy;
use crate::queue::{QueueItem, QueueState};
use crate::workflow::{ConductorWorkflowRun, WaitingOn, WorkflowRunStatus};

/// Who the cost cap pauses a run as.
pub const COST_CAP_BY: &str = "queue cost cap";

/// The cap in force on a repo's items under the mode `mode` and the repo's `policy`: the mode's
/// cap, lowered to the policy's when its `[queue.agent]` has a lower one. A mode without a cap
/// caps nothing, whatever the policy says. A repo without a readable policy has the mode's cap:
/// the cap governs the runner, not an agent.
pub fn effective_cap(mode: &Limits, policy: &AgentPolicy) -> Option<f64> {
    let mode_cap = mode.cost_cap_usd?;
    let policy_cap = match policy {
        AgentPolicy::Table(table) => table.cost_cap_usd,
        AgentPolicy::Missing | AgentPolicy::Unreadable(_) => None,
    };
    Some(policy_cap.map_or(mode_cap, |cap| cap.min(mode_cap)))
}

/// `usd` in whole cents.
pub fn cents(usd: f64) -> u64 {
    if usd.is_finite() && usd > 0.0 {
        (usd * 100.0).round() as u64
    } else {
        0
    }
}

/// Whether an item that cost `cost` is stopped at `cap`: it is over it, and it wasn't parked at
/// this cap or a higher one already (`capped_cents`).
pub fn should_cap(cost: f64, cap: f64, capped_cents: Option<u64>) -> bool {
    cost > cap && capped_cents.is_none_or(|capped| capped < cents(cap))
}

/// Why the item is paused, as the pause records it.
pub fn pause_reason(cost: f64, cap: f64, mode: &str) -> String {
    format!("its runs cost ${cost:.2}, over the cap of ${cap:.2} of watch mode `{mode}`")
}

/// Why the item is parked, for a person.
pub fn park_reason(cost: f64, cap: f64, mode: &str, step: &str) -> String {
    format!(
        "{}; it stopped before step `{step}`, and a person's `conductor queue retry` resumes it \
         from there without stopping it again at this cap",
        pause_reason(cost, cap, mode)
    )
}

/// The run the cap watches of `item`: its ticket run, while that is the one in flight.
pub fn capped_run(item: &QueueItem) -> Option<&str> {
    let ticket_run = match item.state {
        QueueState::Running => true,
        QueueState::Gated => item.prepare_run_id.is_none() && item.merge_run_id.is_none(),
        _ => false,
    };
    item.workflow_run_id.as_deref().filter(|_| ticket_run)
}

/// Where the cap's pause of a run is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapPause {
    /// The run has no pause, asked or in effect.
    None,
    /// The cap asked for one, which hasn't taken effect: the step that runs finishes first.
    Requested,
    /// The cap's pause took effect, before `step`.
    Paused { step: String },
    /// Someone else paused it, or asked to.
    Other,
}

/// Where the pause of the root run `run` is.
pub fn cap_pause(run: &ConductorWorkflowRun) -> CapPause {
    if let Some(WaitingOn::Paused { by, step, .. }) = &run.waiting_on {
        if run.status == WorkflowRunStatus::Waiting {
            return match by.as_str() {
                COST_CAP_BY => CapPause::Paused { step: step.clone() },
                _ => CapPause::Other,
            };
        }
    }
    match &run.pause {
        Some(request) if request.by == COST_CAP_BY => CapPause::Requested,
        Some(_) => CapPause::Other,
        None => CapPause::None,
    }
}

/// The cap in force on the repo `repo_id`'s items under `mode`.
pub fn repo_cap(conn: &Connection, mode: &Limits, repo_id: &str) -> Result<Option<f64>> {
    if mode.cost_cap_usd.is_none() {
        return Ok(None);
    }
    let (_, policy) = super::authorize::repo_policy(conn, repo_id)?;
    Ok(effective_cap(mode, &policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::watch::ModeOverride;

    fn policy_cap(cap: Option<f64>) -> AgentPolicy {
        AgentPolicy::Table(ModeOverride {
            cost_cap_usd: cap,
            ..ModeOverride::default()
        })
    }

    #[test]
    fn the_cap_is_the_modes_lowered_by_the_policy() {
        let night = Limits::night();
        assert_eq!(effective_cap(&night, &AgentPolicy::Missing), Some(20.0));
        assert_eq!(
            effective_cap(&night, &AgentPolicy::Unreadable("bad".into())),
            Some(20.0)
        );
        assert_eq!(effective_cap(&night, &policy_cap(None)), Some(20.0));
        assert_eq!(effective_cap(&night, &policy_cap(Some(5.0))), Some(5.0));
        assert_eq!(effective_cap(&night, &policy_cap(Some(50.0))), Some(20.0));
        // `off` has no cap, and a policy doesn't make one.
        assert_eq!(effective_cap(&Limits::off(), &policy_cap(Some(5.0))), None);
    }

    #[test]
    fn an_item_is_capped_once_per_cap() {
        assert!(!should_cap(19.99, 20.0, None));
        assert!(!should_cap(20.0, 20.0, None), "at the cap isn't over it");
        assert!(should_cap(20.01, 20.0, None));
        assert!(
            !should_cap(25.0, 20.0, Some(2000)),
            "parked at this cap already"
        );
        assert!(!should_cap(25.0, 10.0, Some(2000)), "nor at a lower one");
        assert!(
            should_cap(45.0, 40.0, Some(2000)),
            "a higher cap stops it again"
        );
        assert_eq!(cents(20.0), 2000);
        assert_eq!(cents(19.999), 2000);
        assert_eq!(cents(f64::NAN), 0);
    }

    #[test]
    fn the_reason_names_the_cost_the_cap_and_the_mode() {
        let reason = park_reason(23.414, 20.0, "night", "review");
        assert!(reason.contains("$23.41"), "{reason}");
        assert!(reason.contains("$20.00"), "{reason}");
        assert!(reason.contains("`night`"), "{reason}");
        assert!(reason.contains("`review`"), "{reason}");
        assert!(reason.contains("queue retry"), "{reason}");
    }
}
