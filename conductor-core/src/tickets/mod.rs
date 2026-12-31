pub mod flow;
pub mod kind;
mod query;
mod rename;
mod sync_all;
mod syncer;
mod umbrella;
mod unresolved;

pub use flow::{ticket_flow, FlowWeek, KindCounts, Pace, RepoFlow, TicketFlow};
pub use kind::{kinds_of, TicketKind};
pub use rename::{heal_github_rename_or_keep, heal_github_rename_with, RenameCheck};
pub use sync_all::{
    sync_all_repos, sync_all_repos_with, sync_repo, sync_repo_sources, sync_repos,
    sync_timer_period, LiveFetch, RepoSyncSummary, RepoTarget, SourceCounts, SourceStep,
    SourceSync, SyncErrorLog, SyncRound, TicketFetch,
};
pub(crate) use syncer::{
    build_part_index, find_other_repo_by_remote, find_repo_by_remote, spec_in_repo, PartIndex,
};
pub use syncer::{no_ticket_in_repo_error, split_ticket_spec, TicketSyncer};
pub(crate) use umbrella::umbrella_numbers;
pub use umbrella::umbrella_parts;
pub(crate) use unresolved::pass_over;
pub use unresolved::{unresolved_blockers, BlockerRef, UnresolvedBlocker, UnresolvedCause};

use serde::{Deserialize, Serialize};

use crate::error::ConductorError;
pub(crate) use crate::ticket_input::VALID_TICKET_STATES;
pub use crate::ticket_input::{ClosedAs, IssueDates, TicketInput, TicketLabelInput};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub repo_id: String,
    pub source_type: String,
    pub source_id: String,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: String,
    pub assignee: Option<String>,
    pub priority: Option<String>,
    pub url: String,
    pub synced_at: String,
    pub raw_json: String,
    pub workflow: Option<String>,
    pub agent_map: Option<String>,
}

/// A label row from the ticket_labels table.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketLabel {
    pub ticket_id: String,
    pub label: String,
    pub color: Option<String>,
}

/// Dependency relationships for a single ticket.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TicketDependencies {
    /// Tickets that must complete before this one (blocks this ticket).
    pub blocked_by: Vec<Ticket>,
    /// Tickets that this ticket blocks.
    pub blocks: Vec<Ticket>,
    /// Parent ticket, if any.
    pub parent: Option<Ticket>,
    /// Child tickets.
    pub children: Vec<Ticket>,
}

impl TicketDependencies {
    /// Returns `true` if this ticket has at least one unresolved (non-closed) blocker.
    pub fn is_actively_blocked(&self) -> bool {
        self.blocked_by.iter().any(|b| b.state != "closed")
    }

    /// Returns an iterator over unresolved (non-closed) blockers.
    pub fn active_blockers(&self) -> impl Iterator<Item = &Ticket> {
        self.blocked_by.iter().filter(|b| b.state != "closed")
    }
}

/// A ticket that is ready to be worked on: not closed, has no unresolved blockers,
/// and is not already linked to an active workflow run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadyTicket {
    pub id: String,
    pub source_id: String,
    pub title: String,
    pub url: String,
    /// The dep_type of an incoming parent_of edge, if any ('parent_of'), or `None` for
    /// unconstrained tickets with no dependency edges pointing at them.
    pub dep_type: Option<String>,
}

/// Filter options for [`TicketSyncer::list_filtered`].
#[derive(Default)]
pub struct TicketFilter {
    /// Only include tickets that have ALL of these labels.
    /// NOTE: label filtering uses the `ticket_labels` join table, which is only
    /// populated when `label_details` are provided during upsert. Tickets synced
    /// without label details will never match a label filter even if their JSON
    /// `labels` field is non-empty.
    pub labels: Vec<String>,
    /// Case-insensitive substring match against ticket title and body (ASCII only).
    pub search: Option<String>,
    /// When `false` (default), only open tickets are returned.
    pub include_closed: bool,
    /// When `true`, only include tickets with no entries in `ticket_labels`.
    pub unlabeled_only: bool,
}

impl Ticket {
    pub fn matches_filter(&self, query: &str) -> bool {
        self.title.to_lowercase().contains(query)
            || self.source_id.contains(query)
            || self.labels.to_lowercase().contains(query)
    }
}

pub(super) fn ticket_not_found(
    id: impl Into<String>,
) -> impl FnOnce(rusqlite::Error) -> ConductorError {
    let id = id.into();
    move |e| match e {
        rusqlite::Error::QueryReturnedNoRows => ConductorError::TicketNotFound { id },
        _ => ConductorError::Database(e),
    }
}

#[cfg(test)]
mod tests;
