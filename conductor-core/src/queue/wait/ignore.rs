//! The items a wait was told to ignore: `queue wait --ignore` (#4302).
//!
//! A wait ignores what an item needs a person for when the wait starts, not the item: its open
//! gate, its park (a failure, a sign-off or already fixed) or its ready-check hold
//! ([`Need`](super::need::Need)).
//! [`Ignores::resolve`] notes it once, and [`Ignores::check`] compares it on every poll. Once the
//! item needs a person for something else, or for nothing, the note is dropped for good.
//! Nothing is stored: other waits and `needs_person` don't know about it.
//!
//! A ticket conductor knows that has no queue item any more (removed, or merged outside the
//! queue) needs nobody: it is named in `nothing_to_ignore`, so a wait restarted with the same
//! list goes on (#4510).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::need::{Need, Noted};
use crate::error::{ConductorError, Result};
use crate::queue::parking::{park_kind_at, ParkKind};
use crate::queue::readiness::{try_waiting_gate, waiting_person_gates};
use crate::queue::{list_items, pick_item, QueueItem};
use crate::tickets::TicketSyncer;
use crate::workflow::WaitGateSummary;

/// The synced ticket `spec` names, as (ticket ID, repo ID, `<repo>#<n>` label): a ticket ULID or
/// `<repo>#<n>`. A bare number names no repo, so it names no ticket here.
fn known_ticket(conn: &Connection, spec: &str) -> Result<Option<(String, String, String)>> {
    let spec = spec.trim();
    let syncer = TicketSyncer::new(conn);
    let ticket = if spec.len() == 26 && !spec.contains('#') {
        match syncer.get_by_id(spec) {
            Ok(ticket) => ticket,
            Err(ConductorError::TicketNotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        }
    } else {
        let Some((slug, n)) = spec.split_once('#').filter(|(slug, _)| !slug.is_empty()) else {
            return Ok(None);
        };
        let repo_id: Option<String> = conn
            .query_row(
                "SELECT id FROM repos WHERE slug = :slug",
                named_params! { ":slug": slug },
                |row| row.get(0),
            )
            .optional()?;
        let Some(repo_id) = repo_id else {
            return Ok(None);
        };
        match syncer.get_by_source_id(&repo_id, n) {
            Ok(ticket) => ticket,
            Err(ConductorError::TicketNotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    let slug = syncer.repo_slug(&ticket)?;
    let label = format!("{slug}#{}", ticket.source_id);
    Ok(Some((ticket.id, ticket.repo_id, label)))
}

/// What a wait ignores.
#[derive(Debug, Default)]
pub(super) struct Ignores {
    /// The noted need of each ignored item, by item ID.
    noted: HashMap<String, Need>,
    /// The labels of the named items that needed nobody when the wait started.
    pub(super) nothing_to_ignore: Vec<String>,
}

impl Ignores {
    /// Find the items `specs` name, as `queue retry` does, among those of `scope` (repo ids;
    /// `None` is every repo), and note what each needs a person for at `now`. A known ticket
    /// (`<repo>#<n>` or its ULID) with no queue item is named in `nothing_to_ignore`. A ticket
    /// conductor doesn't know, a bare number that matches no queue item, or a ticket outside
    /// `scope` is an error.
    pub(super) fn resolve(
        conn: &Connection,
        scope: Option<&HashSet<String>>,
        specs: &[String],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let mut ignores = Self::default();
        if specs.is_empty() {
            return Ok(ignores);
        }
        let all = list_items(conn)?;
        let in_scope: Vec<QueueItem> = all
            .iter()
            .filter(|i| scope.is_none_or(|ids| ids.contains(&i.repo_id)))
            .cloned()
            .collect();
        let out_of_scope = |spec: &str, label: &str| {
            ConductorError::InvalidInput(format!(
                "can't ignore '{spec}': {label} isn't in a repo this wait is limited to"
            ))
        };
        let mut seen = HashSet::new();
        for spec in specs {
            let item = match pick_item(&in_scope, spec) {
                Ok(item) => item,
                Err(e) => match pick_item(&all, spec) {
                    Ok(other) if scope.is_some_and(|ids| !ids.contains(&other.repo_id)) => {
                        return Err(out_of_scope(spec, &other.label()));
                    }
                    Ok(_) => return Err(e),
                    Err(_) => {
                        // No queue item anywhere: a ticket conductor knows has left the queue.
                        let Some((ticket_id, repo_id, label)) = known_ticket(conn, spec)? else {
                            return Err(e);
                        };
                        // Its items match more than once: say so, as `queue retry` does.
                        if all.iter().any(|i| i.ticket_id == ticket_id) {
                            return Err(e);
                        }
                        if scope.is_some_and(|ids| !ids.contains(&repo_id)) {
                            return Err(out_of_scope(spec, &label));
                        }
                        if seen.insert(format!("ticket:{ticket_id}")) {
                            ignores.nothing_to_ignore.push(label);
                        }
                        continue;
                    }
                },
            };
            if !seen.insert(item.id.clone()) {
                continue;
            }
            let gate = try_waiting_gate(conn, &item)?;
            let need = match park_kind_at(&item, now) {
                // Someone is on it, so it needs nobody now.
                Some(ParkKind::BeingFixed) => None,
                _ => Need::of(conn, &item, gate.as_ref(), now)?,
            };
            match need {
                Some(need) => {
                    ignores.noted.insert(item.id, need);
                }
                None => ignores.nothing_to_ignore.push(item.label()),
            }
        }
        Ok(ignores)
    }

    /// The IDs of the items noted, sorted: what the wait leaves to a person (#4473).
    pub(super) fn item_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.noted.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Compare what `item`, with the oldest open gate `gate`, needs a person for at `now` with
    /// what was noted for it, and drop the note when that is over.
    pub(super) fn check(
        &mut self,
        conn: &Connection,
        item: &QueueItem,
        gate: Option<&WaitGateSummary>,
        now: DateTime<Utc>,
    ) -> Result<Noted> {
        let Some(noted) = self.noted.get(&item.id) else {
            return Ok(Noted::No);
        };
        let need = Need::of(conn, item, gate, now)?;
        if !need.is_some_and(|need| need.is_still(noted)) {
            self.noted.remove(&item.id);
            return Ok(Noted::No);
        }
        if let Need::Gate { step_id } = noted {
            let other = waiting_person_gates(conn, item)?
                .into_iter()
                .find(|g| g.step_id != *step_id);
            if let Some(other) = other {
                return Ok(Noted::ButGate(Box::new(other)));
            }
        }
        Ok(Noted::Yes)
    }
}
