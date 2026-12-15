//! A ticket run that found its ticket already fixed on the base (#3891).
//!
//! `ticket-to-pr`'s plan sets `already_fixed` (the evidence) and `fixed_by` (the commit) when the
//! base already meets every acceptance item (#3682). `report-already-fixed` then comments the
//! evidence on the issue, and the run ends `completed` with no PR. The queue runner parks such an
//! item as already fixed instead of as a failure, and `queue retry --close-as-fixed` closes the
//! issue and finishes the item ([`super::retry`]).

use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::query_collect;
use crate::error::Result;

/// The step that comments the evidence on the issue.
pub const REPORT_STEP: &str = "report-already-fixed";
/// The step whose structured output says the ticket is already fixed.
pub const PLAN_STEP: &str = "plan";
/// The marker the report step emits.
pub const MARKER: &str = "already_fixed";

/// What a ticket run found when its plan said the ticket is already fixed. Stored as JSON in
/// `queue_items.already_fixed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AlreadyFixed {
    /// The ticket run that found it.
    pub run_id: String,
    /// The base branch the plan checked.
    pub base: String,
    /// The commit (or PR) that fixed it, as the plan named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_by: Option<String>,
    /// The issue comment that holds the evidence. Absent for a ticket outside GitHub, or a
    /// pipeline base older than 0.32.0, whose report step doesn't emit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_url: Option<String>,
}

/// One row of the steps [`AlreadyFixed::from_run`] reads.
struct StepRow {
    name: String,
    status: String,
    position: i64,
    markers: Option<String>,
    output: Option<String>,
}

fn has_marker(markers: Option<&str>, marker: &str) -> bool {
    markers
        .and_then(|m| serde_json::from_str::<Vec<String>>(m).ok())
        .is_some_and(|m| m.iter().any(|x| x == marker))
}

/// The non-blank string at `key` of a step's JSON output.
fn output_str(output: Option<&str>, key: &str) -> Option<String> {
    let value: Value = serde_json::from_str(output?).ok()?;
    let s = value.get(key)?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl AlreadyFixed {
    /// What the completed run `run_id` found, or `None` unless it ended in the already-fixed
    /// exit: its `report-already-fixed` step completed with the `already_fixed` marker, or (for
    /// a run whose report step left no row) its plan set `already_fixed` and no step ran after
    /// the plan.
    pub fn from_run(conn: &Connection, run_id: &str, base: &str) -> Result<Option<Self>> {
        let steps: Vec<StepRow> = query_collect(
            conn,
            "SELECT step_name, status, position, markers_out, structured_output \
             FROM workflow_run_steps WHERE workflow_run_id = :run \
             ORDER BY position DESC, datetime(started_at) DESC, id DESC",
            named_params! { ":run": run_id },
            |r| {
                Ok(StepRow {
                    name: r.get(0)?,
                    status: r.get(1)?,
                    position: r.get(2)?,
                    markers: r.get(3)?,
                    output: r.get(4)?,
                })
            },
        )?;
        // Newest first: the last plan of the run decides.
        let Some(plan) = steps
            .iter()
            .find(|s| s.name == PLAN_STEP && s.status == "completed")
        else {
            return Ok(None);
        };
        let report = steps.iter().find(|s| {
            s.name == REPORT_STEP
                && s.status == "completed"
                && s.position > plan.position
                && has_marker(s.markers.as_deref(), MARKER)
        });
        let found = match report {
            Some(_) => true,
            None => {
                output_str(plan.output.as_deref(), "already_fixed").is_some()
                    && !steps.iter().any(|s| s.position > plan.position)
            }
        };
        if !found {
            return Ok(None);
        }
        Ok(Some(AlreadyFixed {
            run_id: run_id.to_string(),
            base: base.to_string(),
            fixed_by: output_str(plan.output.as_deref(), "fixed_by"),
            comment_url: report.and_then(|r| output_str(r.output.as_deref(), "comment_url")),
        }))
    }

    /// Where a person reads the evidence: the comment, or the ticket and the run when the
    /// comment's URL isn't known.
    pub fn evidence_link(&self, ticket_url: &str) -> String {
        match &self.comment_url {
            Some(url) => url.clone(),
            None if ticket_url.trim().is_empty() => format!("run {}", self.run_id),
            None => format!("{ticket_url}, run {}", self.run_id),
        }
    }

    /// The item's parked reason: `already fixed on <base> by <commit>: confirm and close the
    /// issue (evidence: <link>)`. Without a commit the `by` part is left out.
    pub fn reason(&self, ticket_url: &str) -> String {
        let by = self
            .fixed_by
            .as_deref()
            .map(|c| format!(" by {c}"))
            .unwrap_or_default();
        format!(
            "already fixed on {}{by}: confirm and close the issue (evidence: {})",
            self.base,
            self.evidence_link(ticket_url)
        )
    }

    /// The comment `close_as_fixed` posts when it closes the issue.
    pub fn close_comment(&self, ticket_url: &str) -> String {
        format!(
            "Closed as already fixed from the conductor queue. Evidence: {}",
            self.evidence_link(ticket_url)
        )
    }

    /// The JSON stored in `queue_items.already_fixed`.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("AlreadyFixed serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(comment_url: Option<&str>, fixed_by: Option<&str>) -> AlreadyFixed {
        AlreadyFixed {
            run_id: "01RUN".into(),
            base: "release/1.2.3".into(),
            fixed_by: fixed_by.map(Into::into),
            comment_url: comment_url.map(Into::into),
        }
    }

    #[test]
    fn reason_names_base_commit_and_evidence() {
        let f = fixed(
            Some("https://x/issues/1#issuecomment-9"),
            Some("d0e341df (#3624)"),
        );
        assert_eq!(
            f.reason("https://x/issues/1"),
            "already fixed on release/1.2.3 by d0e341df (#3624): confirm and close the issue \
             (evidence: https://x/issues/1#issuecomment-9)"
        );
    }

    #[test]
    fn reason_without_commit_or_comment_falls_back_to_ticket_and_run() {
        let f = fixed(None, None);
        assert_eq!(
            f.reason("https://x/issues/1"),
            "already fixed on release/1.2.3: confirm and close the issue \
             (evidence: https://x/issues/1, run 01RUN)"
        );
        assert_eq!(f.evidence_link(""), "run 01RUN");
    }

    #[test]
    fn json_round_trips_and_omits_missing_fields() {
        let f = fixed(None, Some("abc"));
        let json = f.to_json();
        assert!(!json.contains("comment_url"));
        assert_eq!(serde_json::from_str::<AlreadyFixed>(&json).unwrap(), f);
    }
}
