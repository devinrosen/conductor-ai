//! The machine-wide milestone queue (#3494, part 1 of #3146).
//!
//! `queue_items` records which tickets are queued, in what order, against which base branch
//! and with which workflow. This module holds the records and the commands over them (add,
//! list, remove, move) and the readiness rule ([`readiness`]) that the commands and the
//! future runner share. There is no runner here: nothing starts a workflow from a queue item.
//!
//! The functions are free functions over a `&Connection` rather than a manager: there is no
//! state to hold.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::str::FromStr;

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{Ticket, TicketSyncer};

pub mod readiness;

#[cfg(test)]
mod tests;

pub use readiness::{
    evaluate, refresh, GhMergeLookup, MergeLookup, Readiness, StatusEntry, WaitingOn,
};

/// The workflow a queue item runs when none is given.
pub const DEFAULT_WORKFLOW: &str = "ticket-to-pr";

/// Where a queue item is in its life. `pending` and `ready` are decided by [`readiness`];
/// the rest belong to the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueState {
    Pending,
    Ready,
    Running,
    Gated,
    Approved,
    Merging,
    Merged,
    Parked,
    Failed,
    Cancelled,
}

impl QueueState {
    pub const ALL: [QueueState; 10] = [
        QueueState::Pending,
        QueueState::Ready,
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Merging,
        QueueState::Merged,
        QueueState::Parked,
        QueueState::Failed,
        QueueState::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            QueueState::Pending => "pending",
            QueueState::Ready => "ready",
            QueueState::Running => "running",
            QueueState::Gated => "gated",
            QueueState::Approved => "approved",
            QueueState::Merging => "merging",
            QueueState::Merged => "merged",
            QueueState::Parked => "parked",
            QueueState::Failed => "failed",
            QueueState::Cancelled => "cancelled",
        }
    }

    /// A run, gate or merge is in flight for the item: it can't be removed or reordered
    /// out from under the runner.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            QueueState::Running | QueueState::Gated | QueueState::Approved | QueueState::Merging
        )
    }
}

impl fmt::Display for QueueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QueueState {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        QueueState::ALL
            .into_iter()
            .find(|st| st.as_str() == s)
            .ok_or_else(|| format!("unknown queue state: {s}"))
    }
}

crate::impl_sql_enum!(QueueState);

/// A row of `queue_items`, joined with the repo slug and the ticket's identifying fields.
#[derive(Debug, Clone, Serialize)]
pub struct QueueItem {
    pub id: String,
    pub repo_id: String,
    pub repo_slug: String,
    pub ticket_id: String,
    pub ticket_source_id: String,
    pub ticket_title: String,
    pub ticket_url: String,
    pub base_branch: String,
    pub workflow: String,
    pub position: i64,
    pub state: QueueState,
    pub workflow_run_id: Option<String>,
    pub worktree_id: Option<String>,
    pub pr_number: Option<i64>,
    pub parked_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl QueueItem {
    /// `<repo-slug>#<source-id>`, the form `resolve_item` accepts.
    pub fn label(&self) -> String {
        format!("{}#{}", self.repo_slug, self.ticket_source_id)
    }
}

const ITEM_SELECT: &str = "SELECT q.id, q.repo_id, r.slug AS repo_slug, q.ticket_id, \
     t.source_id AS ticket_source_id, t.title AS ticket_title, t.url AS ticket_url, \
     q.base_branch, q.workflow, q.position, q.state, q.workflow_run_id, q.worktree_id, \
     q.pr_number, q.parked_reason, q.created_at, q.updated_at \
     FROM queue_items q \
     JOIN repos r ON r.id = q.repo_id \
     JOIN tickets t ON t.id = q.ticket_id";

fn row_to_item(row: &rusqlite::Row) -> rusqlite::Result<QueueItem> {
    Ok(QueueItem {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        repo_slug: row.get("repo_slug")?,
        ticket_id: row.get("ticket_id")?,
        ticket_source_id: row.get("ticket_source_id")?,
        ticket_title: row.get("ticket_title")?,
        ticket_url: row.get("ticket_url")?,
        base_branch: row.get("base_branch")?,
        workflow: row.get("workflow")?,
        position: row.get("position")?,
        state: row.get("state")?,
        workflow_run_id: row.get("workflow_run_id")?,
        worktree_id: row.get("worktree_id")?,
        pr_number: row.get("pr_number")?,
        parked_reason: row.get("parked_reason")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// Every queue item, in queue order.
pub fn list_items(conn: &Connection) -> Result<Vec<QueueItem>> {
    query_collect(
        conn,
        &format!("{ITEM_SELECT} ORDER BY q.position, q.id"),
        [],
        row_to_item,
    )
}

/// One queue item by its id.
pub fn get_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    conn.query_row(
        &format!("{ITEM_SELECT} WHERE q.id = :id"),
        named_params! { ":id": item_id },
        row_to_item,
    )
    .optional()?
    .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {item_id} not found")))
}

/// A ticket that `add_items` did not queue, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    /// `<repo-slug>#<source-id>`
    pub ticket: String,
    pub reason: String,
}

/// The ticket's live (non-cancelled) queue item as `(base_branch, state)`. The one place
/// that decides which item counts as the ticket's own.
pub(crate) fn live_item_for_ticket(
    conn: &Connection,
    ticket_id: &str,
) -> Result<Option<(String, QueueState)>> {
    Ok(conn
        .query_row(
            "SELECT base_branch, state FROM queue_items \
             WHERE ticket_id = :t AND state != 'cancelled'",
            named_params! { ":t": ticket_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// What an add did: the items it created (in queue order) and the tickets it skipped.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AddReport {
    pub added: Vec<QueueItem>,
    pub skipped: Vec<Skipped>,
    /// Tickets queued without the merged-PR check, because `gh` couldn't answer.
    pub lookup_failed: Vec<Skipped>,
}

/// Append `tickets` (all in `repo`) to the queue as `pending` items.
///
/// A ticket that already has a non-cancelled item is skipped as `already queued`. Everything
/// else is inserted at the end, in the order given, in one transaction. Deciding that a
/// ticket's PR already merged needs GitHub, so [`enqueue`] filters those out first.
pub fn add_items(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base_branch: &str,
    workflow: &str,
) -> Result<AddReport> {
    let tx = conn.unchecked_transaction()?;
    let mut report = AddReport::default();
    let mut next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items",
        [],
        |r| r.get(0),
    )?;
    let now = Utc::now().to_rfc3339();
    let mut new_ids = Vec::new();
    for ticket in tickets {
        if live_item_for_ticket(&tx, &ticket.id)?.is_some() {
            report.skipped.push(Skipped {
                ticket: format!("{}#{}", repo.slug, ticket.source_id),
                reason: "already queued".into(),
            });
            continue;
        }
        let id = crate::new_id();
        tx.execute(
            "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, workflow, position, \
             state, created_at, updated_at) \
             VALUES (:id, :repo, :ticket, :base, :wf, :pos, 'pending', :now, :now)",
            named_params! {
                ":id": id, ":repo": repo.id, ":ticket": ticket.id, ":base": base_branch,
                ":wf": workflow, ":pos": next, ":now": now,
            },
        )?;
        next += 1;
        new_ids.push(id);
    }
    tx.commit()?;
    for id in new_ids {
        report.added.push(get_item(conn, &id)?);
    }
    Ok(report)
}

/// Delete a queue item. Refused while a run, gate or merge is in flight for it: cancel the
/// run first. Returns the removed item.
pub fn remove_item(conn: &Connection, item_id: &str) -> Result<QueueItem> {
    let item = get_item(conn, item_id)?;
    if item.state.is_active() {
        return Err(ConductorError::InvalidInput(format!(
            "{} is {}; cancel its run before removing it from the queue",
            item.label(),
            item.state
        )));
    }
    conn.execute(
        "DELETE FROM queue_items WHERE id = :id",
        named_params! { ":id": item_id },
    )?;
    Ok(item)
}

/// Remove the items `specs` name (see [`resolve_item`]). Every spec is resolved, and checked
/// for being removable, before anything is deleted, so a typo removes nothing. A failure
/// while deleting reports what was already removed.
pub fn remove_items(conn: &Connection, specs: &[String]) -> Result<Vec<QueueItem>> {
    let items = specs
        .iter()
        .map(|s| resolve_item(conn, s))
        .collect::<Result<Vec<_>>>()?;
    if let Some(busy) = items.iter().find(|i| i.state.is_active()) {
        return Err(ConductorError::InvalidInput(format!(
            "{} is {}; cancel its run before removing it from the queue",
            busy.label(),
            busy.state
        )));
    }
    let mut removed = Vec::new();
    for item in items {
        match remove_item(conn, &item.id) {
            Ok(i) => removed.push(i),
            Err(e) => {
                let done: Vec<String> = removed.iter().map(QueueItem::label).collect();
                return Err(ConductorError::InvalidInput(format!(
                    "{e}; removed before the failure: {}",
                    if done.is_empty() {
                        "none".to_string()
                    } else {
                        done.join(", ")
                    }
                )));
            }
        }
    }
    Ok(removed)
}

/// Which side of the anchor [`move_item`] puts the item on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Before,
    After,
}

/// Move `item_id` directly before or after `anchor_id` and renumber every position `0..n`.
pub fn move_item(
    conn: &Connection,
    item_id: &str,
    placement: Placement,
    anchor_id: &str,
) -> Result<()> {
    if item_id == anchor_id {
        return Err(ConductorError::InvalidInput(
            "cannot move a queue item relative to itself".into(),
        ));
    }
    let tx = conn.unchecked_transaction()?;
    let mut ids: Vec<String> = query_collect(
        &tx,
        "SELECT id FROM queue_items ORDER BY position, id",
        [],
        |r| r.get(0),
    )?;
    let from = ids
        .iter()
        .position(|i| i == item_id)
        .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {item_id} not found")))?;
    let moved = ids.remove(from);
    let anchor = ids
        .iter()
        .position(|i| i == anchor_id)
        .ok_or_else(|| ConductorError::InvalidInput(format!("queue item {anchor_id} not found")))?;
    let at = match placement {
        Placement::Before => anchor,
        Placement::After => anchor + 1,
    };
    ids.insert(at, moved);
    for (pos, id) in ids.iter().enumerate() {
        tx.execute(
            "UPDATE queue_items SET position = :p WHERE id = :id",
            named_params! { ":p": pos as i64, ":id": id },
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Set an item's state (and its parked reason: cleared when `None`).
pub fn set_state(
    conn: &Connection,
    item_id: &str,
    state: QueueState,
    parked_reason: Option<&str>,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE queue_items SET state = :s, parked_reason = :r, updated_at = :now WHERE id = :id",
        named_params! {
            ":s": state, ":r": parked_reason, ":now": Utc::now().to_rfc3339(), ":id": item_id,
        },
    )?;
    if n == 0 {
        return Err(ConductorError::InvalidInput(format!(
            "queue item {item_id} not found"
        )));
    }
    Ok(())
}

/// Find the queue item a user means. `spec` is an item id, a ticket id (both 26-character
/// ULIDs), `<repo-slug>#<n>`, or a bare `<n>` / `#<n>`. A bare number that matches items in
/// more than one repo is an error that lists the `<repo>#<n>` forms. A cancelled item is
/// only matched when no live item fits.
pub fn resolve_item(conn: &Connection, spec: &str) -> Result<QueueItem> {
    let spec = spec.trim();
    let items = list_items(conn)?;
    if spec.len() == 26 {
        if let Some(i) = items.iter().find(|i| i.id == spec) {
            return Ok(i.clone());
        }
    }
    let matches = |i: &&QueueItem| -> bool {
        if spec.len() == 26 && i.ticket_id == spec {
            return true;
        }
        match spec.split_once('#') {
            Some((slug, n)) if !slug.is_empty() => i.repo_slug == slug && i.ticket_source_id == n,
            Some((_, n)) => i.ticket_source_id == n,
            None => i.ticket_source_id == spec,
        }
    };
    let mut found: Vec<&QueueItem> = items.iter().filter(matches).collect();
    if found.iter().any(|i| i.state != QueueState::Cancelled) {
        found.retain(|i| i.state != QueueState::Cancelled);
    }
    match found.as_slice() {
        [] => Err(ConductorError::InvalidInput(format!(
            "no queue item matches '{spec}'"
        ))),
        [one] => Ok((*one).clone()),
        many => Err(ConductorError::InvalidInput(format!(
            "'{spec}' matches {} queue items; use one of: {}",
            many.len(),
            many.iter()
                .map(|i| i.label())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// What to queue.
#[derive(Debug, Clone, Copy)]
pub enum AddSource<'a> {
    /// The repo's open issues in a GitHub milestone, in issue order.
    Milestone(&'a str),
    /// These tickets (id, ULID, `#n` or source id), in the order given.
    Tickets(&'a [String]),
}

/// Queue a milestone's open tickets or a list of tickets. The one add path: the CLI and the
/// MCP tool both call it.
///
/// `base` defaults to the repo's default branch and `workflow` to [`DEFAULT_WORKFLOW`]. A
/// ticket already queued, or whose PR already merged into `base`, is skipped with a reason.
pub fn enqueue(
    conn: &Connection,
    repo: &Repo,
    source: AddSource<'_>,
    base: Option<&str>,
    workflow: Option<&str>,
    force: bool,
    lookup: &dyn MergeLookup,
) -> Result<AddReport> {
    let syncer = TicketSyncer::new(conn);
    let tickets: Vec<Ticket> = match source {
        AddSource::Milestone(title) => {
            let (owner, name) =
                crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
                    ConductorError::InvalidInput(format!(
                        "{} has no GitHub remote; a milestone needs one",
                        repo.slug
                    ))
                })?;
            let number = crate::github::find_milestone_number(&owner, &name, title, None)?;
            let mut inputs = crate::github::fetch_milestone_issues(&owner, &name, number, None)?;
            inputs.sort_by_key(|t| t.source_id.parse::<u64>().unwrap_or(u64::MAX));
            syncer.upsert_tickets(&repo.id, &inputs)?;
            inputs
                .iter()
                .map(|t| syncer.get_by_source_id(&repo.id, &t.source_id))
                .collect::<Result<_>>()?
        }
        AddSource::Tickets(specs) => specs
            .iter()
            .map(|s| resolve_ticket(&syncer, repo, s))
            .collect::<Result<_>>()?,
    };
    // An umbrella never belongs in a milestone run. A named one is refused unless forced.
    let umbrellas = match source {
        AddSource::Milestone(_) => UmbrellaRule::Skip,
        AddSource::Tickets(_) if force => UmbrellaRule::Allow,
        AddSource::Tickets(_) => UmbrellaRule::Refuse,
    };
    add_resolved(conn, repo, &tickets, base, workflow, umbrellas, lookup)
}

/// What an add does with a ticket that other tickets name as their umbrella.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UmbrellaRule {
    /// Report it as skipped.
    Skip,
    /// Fail the whole add, queuing nothing.
    Refuse,
    /// Queue it like any other ticket.
    Allow,
}

/// `umbrella of #a, #b`: why an umbrella isn't queued.
fn umbrella_reason(parts: &[String]) -> String {
    format!("umbrella of {}", parts.join(", "))
}

/// For each of `tickets` (all GitHub tickets in `repo`) that another ticket names as its
/// umbrella in a `Part k/M of #U` header, the labels of those parts: `#N` in the same repo,
/// `slug#N` in another. Reads the tickets table, open and closed tickets of every repo, so it
/// needs no `gh` call. Keyed by ticket id.
pub(crate) fn umbrella_parts(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
) -> Result<HashMap<String, Vec<String>>> {
    let candidates: HashMap<&str, &Ticket> = tickets
        .iter()
        .filter(|t| t.source_type == "github")
        .map(|t| (t.source_id.as_str(), t))
        .collect();
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, String, String)> = query_collect(
        conn,
        "SELECT t.source_id, t.repo_id, r.slug, t.body FROM tickets t \
         JOIN repos r ON r.id = t.repo_id \
         WHERE t.source_type = 'github' AND t.body LIKE '%Part %/%#%'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    // umbrella ticket id -> (other repo?, part number, label)
    let mut found: HashMap<String, BTreeSet<(bool, u64, String)>> = HashMap::new();
    for (source_id, repo_id, slug, body) in rows {
        let (Some(h), _) = crate::github_deps::parse_body(&body) else {
            continue;
        };
        let umbrella_repo_id = match &h.umbrella_repo {
            None => repo_id.clone(),
            Some((o, n)) => match crate::tickets::find_repo_by_remote(conn, o, n)? {
                Some(id) => id,
                None => continue,
            },
        };
        if umbrella_repo_id != repo.id {
            continue;
        }
        let umbrella_id = h.umbrella.to_string();
        let Some(umbrella) = candidates.get(umbrella_id.as_str()) else {
            continue;
        };
        if repo_id == repo.id && source_id == umbrella_id {
            continue;
        }
        let other = repo_id != repo.id;
        let label = if other {
            format!("{slug}#{source_id}")
        } else {
            format!("#{source_id}")
        };
        let number = source_id.parse::<u64>().unwrap_or(u64::MAX);
        found
            .entry(umbrella.id.clone())
            .or_default()
            .insert((other, number, label));
    }
    Ok(found
        .into_iter()
        .map(|(id, parts)| (id, parts.into_iter().map(|(_, _, l)| l).collect()))
        .collect())
}

/// The part of [`enqueue`] after the tickets are known: no GitHub listing, only `lookup`.
pub fn add_resolved(
    conn: &Connection,
    repo: &Repo,
    tickets: &[Ticket],
    base: Option<&str>,
    workflow: Option<&str>,
    umbrellas: UmbrellaRule,
    lookup: &dyn MergeLookup,
) -> Result<AddReport> {
    let umbrella_map = if umbrellas == UmbrellaRule::Allow {
        HashMap::new()
    } else {
        umbrella_parts(conn, repo, tickets)?
    };
    if umbrellas == UmbrellaRule::Refuse {
        let refused: Vec<String> = tickets
            .iter()
            .filter_map(|t| {
                umbrella_map.get(&t.id).map(|parts| {
                    format!(
                        "{}#{} is the {}; queue its parts, or pass --force (MCP: force: true) to queue it anyway",
                        repo.slug,
                        t.source_id,
                        umbrella_reason(parts)
                    )
                })
            })
            .collect();
        if !refused.is_empty() {
            return Err(ConductorError::InvalidInput(refused.join("; ")));
        }
    }
    let base = base.unwrap_or(&repo.default_branch);
    let workflow = workflow.unwrap_or(DEFAULT_WORKFLOW);
    let mut skipped = Vec::new();
    let mut lookup_failed = Vec::new();
    let mut to_add = Vec::new();
    for ticket in tickets {
        if ticket.source_type == "github" {
            let label = format!("{}#{}", repo.slug, ticket.source_id);
            if let Some(parts) = umbrella_map.get(&ticket.id) {
                if umbrellas == UmbrellaRule::Skip {
                    skipped.push(Skipped {
                        ticket: label,
                        reason: umbrella_reason(parts),
                    });
                    continue;
                }
            }
            // A failed lookup doesn't block the add (the item is only queued, not run), but
            // it is reported: the merged-PR check never ran for this ticket.
            match lookup.merged_pr_into(repo, &ticket.source_id, base) {
                Ok(Some(pr)) => {
                    skipped.push(Skipped {
                        ticket: label,
                        reason: format!("merged PR #{pr} into {base}"),
                    });
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("merged-PR check for {label} failed: {e}");
                    lookup_failed.push(Skipped {
                        ticket: label,
                        reason: format!("merged-PR check failed: {e}"),
                    });
                }
            }
        }
        to_add.push(ticket.clone());
    }
    let mut report = add_items(conn, repo, &to_add, base, workflow)?;
    skipped.extend(report.skipped);
    report.skipped = skipped;
    report.lookup_failed = lookup_failed;
    Ok(report)
}

fn resolve_ticket(syncer: &TicketSyncer<'_>, repo: &Repo, spec: &str) -> Result<Ticket> {
    let spec = spec.trim();
    let not_found = || {
        ConductorError::InvalidInput(format!(
            "ticket {spec} not found in {}; sync the repo's tickets first (`conductor tickets sync {}`)",
            repo.slug, repo.slug
        ))
    };
    if spec.len() == 26 {
        if let Ok(t) = syncer.get_by_id(spec) {
            if t.repo_id == repo.id {
                return Ok(t);
            }
        }
    }
    syncer
        .get_by_source_id(&repo.id, spec.trim_start_matches('#'))
        .map_err(|e| match e {
            ConductorError::TicketNotFound { .. } => not_found(),
            other => other,
        })
}

/// Look up a registered repo by slug, with its resolved default branch.
pub fn find_repo(conn: &Connection, config: &Config, slug: &str) -> Result<Repo> {
    RepoManager::new(conn, config).get_by_slug(slug)
}

/// The JSON shared by `conductor queue status --json` and `conductor_queue_status`.
pub fn status_json(entries: &[StatusEntry]) -> Value {
    let items: Vec<Value> = entries
        .iter()
        .map(|e| {
            let i = &e.item;
            json!({
                "id": i.id,
                "position": i.position,
                "repo": i.repo_slug,
                "ticket": i.ticket_source_id,
                "ticket_id": i.ticket_id,
                "title": i.ticket_title,
                "url": i.ticket_url,
                "state": i.state,
                "base_branch": i.base_branch,
                "workflow": i.workflow,
                "workflow_run_id": i.workflow_run_id,
                "worktree_id": i.worktree_id,
                "pr_number": i.pr_number,
                "parked_reason": i.parked_reason,
                "created_at": i.created_at,
                "updated_at": i.updated_at,
                "waiting_on": e.waiting_on.iter().map(|w| json!({
                    "repo": w.repo_slug,
                    "ticket": w.source_id,
                    "ticket_id": w.ticket_id,
                    "title": w.title,
                    "base_branch": w.base_branch,
                    "reason": w.reason,
                    "origin": w.origin,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "items": items })
}
