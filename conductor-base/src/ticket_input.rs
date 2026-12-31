//! What a ticket source hands to the ticket sync (#4708): plain types, which `github` and
//! `github_deps` fill and `conductor_core::tickets::TicketSyncer` stores. `conductor_core::tickets` re-exports
//! them.

use crate::error::{ConductorError, Result};

/// A normalized ticket from any source, ready to be upserted into the database.
pub struct TicketInput {
    pub source_type: String,
    pub source_id: String,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub priority: Option<String>,
    pub url: String,
    pub raw_json: Option<String>,
    /// Label details (name + color) for populating the ticket_labels join table.
    /// Pass `vec![]` for sources that do not supply color data.
    pub label_details: Vec<TicketLabelInput>,
    /// Source IDs (within the same source_type) of tickets that block this one.
    /// Resolved to internal ULIDs and written to ticket_dependencies during upsert.
    pub blocked_by: Vec<String>,
    /// Source IDs of child tickets (this ticket is the parent).
    /// Resolved to internal ULIDs and written to ticket_dependencies during upsert.
    pub children: Vec<String>,
    /// Source ID of the parent ticket (this ticket is a child).
    /// Resolved and written to ticket_dependencies during upsert.
    /// Setting this replaces any existing parent relationship for this ticket.
    pub parent: Option<String>,
    /// GitHub-sourced dependency edges, resolved and written during upsert with
    /// origin `github_relation` / `github_body`. `None` means no opinion: the
    /// ticket's GitHub-origin edges are left alone.
    pub github_deps: Option<crate::github_deps::GithubDeps>,
    /// When the GitHub issue was filed and closed, and how. `None` means no opinion: the stored
    /// dates are left alone. `Some` sets all three, so an issue the open sync sees open again
    /// loses its stored closing date and reason.
    pub issue_dates: Option<IssueDates>,
}

/// A GitHub issue's own dates, never the time of the sync (#4632).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueDates {
    /// RFC 3339: when the issue was filed. `None` when the source didn't give it.
    pub filed_at: Option<String>,
    /// RFC 3339: when it was last closed. `None` while it is open.
    pub closed_at: Option<String>,
    /// How it was closed. `None` while it is open.
    pub closed_as: Option<ClosedAs>,
}

/// How a closed issue was closed: as done or as not planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedAs {
    /// `completed`, or no reason (an old issue).
    Done,
    /// `not_planned` or `duplicate`.
    NotPlanned,
}

impl ClosedAs {
    /// The value of `tickets.closed_as`.
    pub fn as_str(self) -> &'static str {
        match self {
            ClosedAs::Done => "done",
            ClosedAs::NotPlanned => "not_planned",
        }
    }

    /// The `ClosedAs` of a stored `tickets.closed_as`, the inverse of [`ClosedAs::as_str`].
    pub fn from_stored(value: &str) -> Option<Self> {
        [ClosedAs::Done, ClosedAs::NotPlanned]
            .into_iter()
            .find(|c| c.as_str() == value)
    }

    /// The `ClosedAs` of GitHub's `stateReason` (any case): `NOT_PLANNED` and `DUPLICATE` are
    /// not planned, anything else, `null` included, is done.
    pub fn from_state_reason(reason: Option<&str>) -> Self {
        match reason.map(str::to_ascii_uppercase).as_deref() {
            Some("NOT_PLANNED") | Some("DUPLICATE") => ClosedAs::NotPlanned,
            _ => ClosedAs::Done,
        }
    }
}

pub const VALID_TICKET_STATES: &[&str] = &["open", "in_progress", "closed"];

impl TicketInput {
    /// Validate this ticket input, returning an error if any field is invalid.
    pub fn validate(&self) -> Result<()> {
        if !VALID_TICKET_STATES.contains(&self.state.as_str()) {
            return Err(ConductorError::InvalidInput(format!(
                "Invalid ticket state '{}'. Must be one of: open, in_progress, closed.",
                self.state
            )));
        }
        Ok(())
    }

    pub fn labels_json(&self) -> String {
        serde_json::to_string(&self.labels).unwrap_or_else(|_| "[]".to_string())
    }
}

/// Label detail passed in during sync. Carries color alongside the name.
pub struct TicketLabelInput {
    pub name: String,
    pub color: Option<String>,
}
