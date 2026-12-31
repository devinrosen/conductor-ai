use std::collections::{HashMap, HashSet};

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};
use tracing::warn;

use crate::db::{query_collect, sql_placeholders, with_in_clause};
use crate::error::{ConductorError, Result};
use crate::github::{merged_branches_for_repo, MergedPr};
use crate::github_deps::{dep_issue_key, DepRef, GithubDeps, IssueInfo, PartHeader, RepoRef};
use crate::queue::readiness::{ORIGIN_GITHUB_BODY, ORIGIN_GITHUB_RELATION};
use crate::repo::slug_by_id;
use crate::workflow::constants::TERMINAL_RUN_STATUSES_SQL;

use super::query::{map_ticket_row, query_dep_pairs, TICKET_COLS, TICKET_COLS_BARE};
use super::unresolved::{self, BlockerRef, UnresolvedBlocker, UnresolvedCause};
use super::{
    ticket_not_found, ReadyTicket, Ticket, TicketDependencies, TicketFilter, TicketInput,
    TicketLabel, VALID_TICKET_STATES,
};

pub struct TicketSyncer<'a> {
    pub(super) conn: &'a Connection,
    /// `[[notify.hooks]]` for the `worktree.removed` events ticket sync fires. Empty unless
    /// the caller supplies its `Config`'s hooks with [`TicketSyncer::with_hooks`].
    hooks: crate::notify::NotifyHooks<'a>,
}

pub(in crate::tickets) const CLOSED_TICKET_ARTIFACTS_SQL: &str = concat!(
    crate::worktree::worktree_with_repo_select!(),
    "
     WHERE w.repo_id = :repo_id
       AND w.status != 'merged'
       AND w.ticket_id IS NOT NULL
       AND w.ticket_id IN (SELECT id FROM tickets WHERE state = 'closed')"
);

/// Look up the internal ULID for a dependency ticket by its source_id.
/// Checks `id_map` first (O(1) in-batch lookup) then falls back to a DB query.
/// Returns `None` if the ticket does not exist; the caller is responsible for
/// warning and skipping the dependency in that case.
fn resolve_dep_ticket_id(
    id_map: &HashMap<&str, &str>,
    tx: &rusqlite::Transaction<'_>,
    repo_id: &str,
    source_type: &str,
    src: &str,
    owner_source_id: &str,
    context: &str,
) -> Result<Option<String>> {
    if let Some(&id) = id_map.get(src) {
        return Ok(Some(id.to_string()));
    }
    match tx.query_row(
        "SELECT id FROM tickets WHERE repo_id = :repo_id AND source_type = :source_type AND source_id = :source_id",
        named_params! { ":repo_id": repo_id, ":source_type": source_type, ":source_id": src },
        |row| row.get("id"),
    ) {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            warn!("ticket dependency source_id {} not found, skipping", src);
            Ok(None)
        }
        Err(e) => Err(ConductorError::TicketSync(format!(
            "ticket {}: {} lookup for source_id={}: {}",
            owner_source_id, context, src, e
        ))),
    }
}

/// Find the registered repo whose remote is `owner/name` (case-insensitive).
pub(crate) fn find_repo_by_remote(
    tx: &rusqlite::Connection,
    owner: &str,
    name: &str,
) -> Result<Option<String>> {
    find_other_repo_by_remote(tx, owner, name, None)
}

/// [`find_repo_by_remote`], skipping the repo with id `exclude` (`repo update` checks
/// whether another repo already has the new remote).
pub(crate) fn find_other_repo_by_remote(
    tx: &rusqlite::Connection,
    owner: &str,
    name: &str,
    exclude: Option<&str>,
) -> Result<Option<String>> {
    let mut stmt = tx.prepare("SELECT id, remote_url FROM repos")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>("id")?,
            row.get::<_, String>("remote_url")?,
        ))
    })?;
    for row in rows {
        let (id, remote) = row?;
        if exclude == Some(id.as_str()) {
            continue;
        }
        if let Some((o, n)) = crate::github::parse_github_remote(&remote) {
            if o.eq_ignore_ascii_case(owner) && n.eq_ignore_ascii_case(name) {
                return Ok(Some(id));
            }
        }
    }
    Ok(None)
}

/// `Part k/M of #U` (or `of owner/repo#U`) for the header `h`, as the sibling lookup warnings
/// print it. `M` is the header's own: the sibling shares its umbrella.
fn fmt_part(part: u32, h: &PartHeader) -> String {
    match &h.umbrella_repo {
        Some((o, n)) => format!("Part {part}/{} of {o}/{n}#{}", h.of, h.umbrella),
        None => format!("Part {part}/{} of #{}", h.of, h.umbrella),
    }
}

/// Map an optional `owner/repo` reference to a registered repo id: `None` is the repo
/// being synced. Gives `None` when the repo isn't registered.
fn resolve_repo_ref(
    tx: &rusqlite::Transaction<'_>,
    default_repo_id: &str,
    repo: Option<&RepoRef>,
) -> Result<Option<String>> {
    match repo {
        Some((owner, name)) => find_repo_by_remote(tx, owner, name),
        None => Ok(Some(default_repo_id.to_string())),
    }
}

/// `(umbrella, part, umbrella repo)` of a `Part k/M of #U` header.
type PartKey = (u64, u32, Option<RepoRef>);

/// For one repo, the `(id, source_id)` of the GitHub tickets claiming each part header,
/// in ticket-number order. Built once per sync, on first use.
pub(crate) type PartIndex = HashMap<PartKey, Vec<(String, String)>>;

pub(crate) fn build_part_index(conn: &Connection, repo_id: &str) -> Result<PartIndex> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, source_id, body FROM tickets
         WHERE repo_id = :repo_id AND source_type = 'github' AND body LIKE '%Part %/%#%'
         ORDER BY CAST(source_id AS INTEGER)",
    )?;
    let rows = stmt.query_map(named_params! { ":repo_id": repo_id }, |row| {
        Ok((
            row.get::<_, String>("id")?,
            row.get::<_, String>("source_id")?,
            row.get::<_, String>("body")?,
        ))
    })?;
    let mut index = PartIndex::new();
    for row in rows {
        let (id, source_id, body) = row?;
        if let Some(h) = crate::github_deps::parse_body(&body).0 {
            index
                .entry((h.umbrella, h.part, h.umbrella_repo))
                .or_default()
                .push((id, source_id));
        }
    }
    Ok(index)
}

/// What a GitHub dependency reference resolves to.
enum Resolution {
    /// The internal id of the blocking ticket.
    Ticket(String),
    Unresolved(UnresolvedCause),
}

/// Resolve a GitHub dependency reference to the blocking ticket, or say why it can't be resolved:
/// an unregistered repo, a ticket that was never synced, or a part with no header or no matching
/// sibling.
fn resolve_github_ref(
    tx: &rusqlite::Transaction<'_>,
    repo_id: &str,
    owner_source_id: &str,
    header: Option<&PartHeader>,
    dep: &DepRef,
    part_indexes: &mut HashMap<String, PartIndex>,
) -> Result<Resolution> {
    use Resolution::{Ticket, Unresolved};
    match dep {
        DepRef::Issue { repo, number } => {
            let Some(target_repo) = resolve_repo_ref(tx, repo_id, repo.as_ref())? else {
                return Ok(Unresolved(UnresolvedCause::RepoNotRegistered));
            };
            let id = tx
                .query_row(
                    "SELECT id FROM tickets WHERE repo_id = :repo_id AND source_type = 'github' AND source_id = :source_id",
                    named_params! { ":repo_id": target_repo, ":source_id": number.to_string() },
                    |row| row.get("id"),
                )
                .optional()?;
            Ok(id.map_or(Unresolved(UnresolvedCause::NotSynced), Ticket))
        }
        DepRef::Part { part } => {
            let Some(h) = header else {
                return Ok(Unresolved(UnresolvedCause::NoPartHeader));
            };
            let Some(umbrella_repo) = resolve_repo_ref(tx, repo_id, h.umbrella_repo.as_ref())?
            else {
                return Ok(Unresolved(UnresolvedCause::RepoNotRegistered));
            };
            if !part_indexes.contains_key(&umbrella_repo) {
                let index = build_part_index(tx, &umbrella_repo)?;
                part_indexes.insert(umbrella_repo.clone(), index);
            }
            let matches = part_indexes[&umbrella_repo]
                .get(&(h.umbrella, *part, h.umbrella_repo.clone()))
                .map(Vec::as_slice)
                .unwrap_or_default();
            if matches.len() > 1 {
                warn!(
                    "ticket #{owner_source_id}: {} tickets claim '{}'; using #{}",
                    matches.len(),
                    fmt_part(*part, h),
                    matches[0].1
                );
            }
            Ok(match matches.first() {
                Some((id, _)) => Ticket(id.clone()),
                None => Unresolved(UnresolvedCause::NoMatchingPart),
            })
        }
    }
}

/// Record that ticket `blocker_id` blocks `ticket_id`, unless it is the ticket itself.
/// DO NOTHING: a declared edge is never downgraded, and the relation (written first) wins over a
/// body line naming the same blocker.
fn insert_github_edge(
    tx: &rusqlite::Transaction<'_>,
    blocker_id: &str,
    ticket_id: &str,
    origin: &str,
) -> Result<()> {
    if blocker_id != ticket_id {
        tx.execute(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type, origin) VALUES (:from_id, :to_id, 'blocks', :origin)
             ON CONFLICT(from_ticket_id, to_ticket_id, dep_type) DO NOTHING",
            named_params! { ":from_id": blocker_id, ":to_id": ticket_id, ":origin": origin },
        )?;
    }
    Ok(())
}

/// The `(owner, name)` a reference with no repo means in a ticket of `repo_id`.
fn own_repo(
    tx: &rusqlite::Transaction<'_>,
    repo_id: &str,
    deps: &GithubDeps,
) -> Result<Option<RepoRef>> {
    if let Some(own) = &deps.own_repo {
        return Ok(Some(own.clone()));
    }
    let remote: Option<String> = tx
        .query_row(
            "SELECT remote_url FROM repos WHERE id = :id",
            named_params! { ":id": repo_id },
            |row| row.get("remote_url"),
        )
        .optional()?;
    Ok(remote.and_then(|remote| crate::github::parse_github_remote(&remote)))
}

/// Write the GitHub-sourced blockers of ticket `ticket_id`: an edge for each that resolves to a
/// synced ticket, and an unresolved blocker (#4324) for each that doesn't. The unresolved ones that
/// the ticket no longer names are deleted. One it still names keeps its row, and with it a
/// person's answer to start without it.
fn write_github_deps(
    tx: &rusqlite::Transaction<'_>,
    repo_id: &str,
    source_id: &str,
    ticket_id: &str,
    deps: &GithubDeps,
    part_indexes: &mut HashMap<String, PartIndex>,
    now: &str,
) -> Result<()> {
    tx.execute(
        "DELETE FROM ticket_dependencies WHERE to_ticket_id = :ticket_id AND dep_type = 'blocks' AND origin = 'github_body'",
        named_params! { ":ticket_id": ticket_id },
    )?;
    // `relation: None` means the GraphQL fetch failed: keep the previous edges.
    if deps.relation.is_some() {
        tx.execute(
            "DELETE FROM ticket_dependencies WHERE to_ticket_id = :ticket_id AND dep_type = 'blocks' AND origin = 'github_relation'",
            named_params! { ":ticket_id": ticket_id },
        )?;
    }
    let stored = unresolved::unresolved_blockers(tx, ticket_id)?;
    // The same for the unresolved links.
    let mut named: HashSet<String> = stored
        .iter()
        .filter(|blocker| deps.relation.is_none() && blocker.is_link())
        .map(|blocker| blocker.reference.to_string())
        .collect();

    let relation = deps.relation.iter().flatten();
    let relation = relation.map(|dep| (dep, ORIGIN_GITHUB_RELATION));
    let body = deps.body.iter().map(|dep| (dep, ORIGIN_GITHUB_BODY));
    let mut unresolved_deps = Vec::new();
    for (dep, origin) in relation.chain(body) {
        let header = deps.header.as_ref();
        match resolve_github_ref(tx, repo_id, source_id, header, dep, part_indexes)? {
            Resolution::Ticket(id) => insert_github_edge(tx, &id, ticket_id, origin)?,
            Resolution::Unresolved(cause) => unresolved_deps.push((dep, origin, cause)),
        }
    }

    let mut blockers = Vec::new();
    if !unresolved_deps.is_empty() {
        let own = own_repo(tx, repo_id, deps)?;
        for (dep, origin, cause) in unresolved_deps {
            let (reference, info) = match dep {
                DepRef::Part { part } => (BlockerRef::Part(*part), UnresolvedBlocker::no_issue()),
                DepRef::Issue { repo, number } => {
                    // A ref that names its repo needs no own one.
                    let own = own.as_ref().or(repo.as_ref());
                    let key = own.and_then(|(o, n)| dep_issue_key(dep, (o.as_str(), n.as_str())));
                    let Some(key) = key else {
                        warn!(
                            "ticket #{source_id}: the repo of dependency #{number} is unknown, skipping"
                        );
                        continue;
                    };
                    let info = deps.issues.get(&key).cloned();
                    let info = info.unwrap_or_else(|| IssueInfo::unknown("its state wasn't read"));
                    (BlockerRef::Issue(key), info)
                }
            };
            blockers.push(UnresolvedBlocker {
                reference,
                origin: origin.to_string(),
                cause,
                info,
                passed_over: false,
            });
        }
    }
    if deps.unreadable_link {
        blockers.push(UnresolvedBlocker {
            reference: BlockerRef::UnreadableLink,
            origin: ORIGIN_GITHUB_RELATION.to_string(),
            cause: UnresolvedCause::Unreadable,
            info: IssueInfo::unknown("GitHub lists a blocker that this account can't read"),
            passed_over: false,
        });
    }
    for blocker in &blockers {
        // The relation comes first and wins over a body line naming the same blocker.
        if named.insert(blocker.reference.to_string()) {
            unresolved::upsert(tx, ticket_id, blocker, now)?;
        }
    }
    for blocker in &stored {
        if !named.contains(&blocker.reference.to_string()) {
            unresolved::delete(tx, ticket_id, &blocker.reference)?;
        }
    }
    Ok(())
}

/// Try again to resolve every stored unresolved blocker, of any repo (#4324), so that the order in
/// which the repos are synced doesn't matter. One that is now a synced ticket becomes an ordinary
/// edge; the others get their cause refreshed.
fn retry_unresolved(
    tx: &rusqlite::Transaction<'_>,
    part_indexes: &mut HashMap<String, PartIndex>,
) -> Result<()> {
    for row in unresolved::all(tx)? {
        let (dep, header) = match &row.reference {
            BlockerRef::Issue(key) => {
                let repo = Some((key.owner.clone(), key.name.clone()));
                let number = key.number;
                (DepRef::Issue { repo, number }, None)
            }
            BlockerRef::Part(part) => (
                DepRef::Part { part: *part },
                crate::github_deps::parse_body(&row.body).0,
            ),
            BlockerRef::UnreadableLink => continue,
        };
        let header = header.as_ref();
        match resolve_github_ref(tx, &row.repo_id, &row.source_id, header, &dep, part_indexes)? {
            Resolution::Ticket(id) => {
                insert_github_edge(tx, &id, &row.ticket_id, &row.origin)?;
                unresolved::delete(tx, &row.ticket_id, &row.reference)?;
            }
            Resolution::Unresolved(cause) if cause != row.cause => {
                unresolved::set_cause(tx, &row.ticket_id, &row.reference, cause)?;
            }
            Resolution::Unresolved(_) => {}
        }
    }
    Ok(())
}

impl<'a> TicketSyncer<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            hooks: crate::notify::NotifyHooks::none(),
        }
    }

    /// Fire `worktree.removed` through these hooks (the caller's `Config::notify_hooks()`)
    /// when ticket sync removes a merged worktree.
    pub fn with_hooks(mut self, hooks: crate::notify::NotifyHooks<'a>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Upsert a batch of tickets for a repo. Returns the number of tickets upserted.
    pub fn upsert_tickets(&self, repo_id: &str, tickets: &[TicketInput]) -> Result<usize> {
        for ticket in tickets {
            ticket.validate()?;
        }

        let tx = self.conn.unchecked_transaction()?;
        let now = Utc::now().to_rfc3339();

        // Pre-fetch existing raw_json for all tickets that don't supply one,
        // replacing the per-ticket SELECT with a single bulk query.
        let none_source_ids: Vec<String> = tickets
            .iter()
            .filter(|t| t.raw_json.is_none())
            .map(|t| t.source_id.clone())
            .collect();
        let mut existing_raw_json: HashMap<(String, String), String> = HashMap::new();
        if !none_source_ids.is_empty() {
            with_in_clause(
                "SELECT source_type, source_id, raw_json FROM tickets WHERE repo_id = ?1 AND source_id IN",
                &[&repo_id as &dyn rusqlite::types::ToSql],
                &none_source_ids,
                |sql, params| -> Result<()> {
                    let mut stmt = tx.prepare(sql)?;
                    let rows = stmt.query_map(params, |row| {
                        Ok((
                            row.get::<_, String>("source_type")?,
                            row.get::<_, String>("source_id")?,
                            row.get::<_, String>("raw_json")?,
                        ))
                    })?;
                    for row in rows {
                        let (source_type, source_id, raw_json) = row?;
                        existing_raw_json.insert((source_type, source_id), raw_json);
                    }
                    Ok(())
                },
            )?;
        }

        // First pass: upsert tickets and their labels, collecting internal IDs.
        let mut ticket_ids: Vec<(&TicketInput, String)> = Vec::with_capacity(tickets.len());
        for ticket in tickets {
            let id = crate::new_id();
            let labels_json = ticket.labels_json();
            // When the caller supplies no raw_json (None), preserve whatever is
            // already stored rather than overwriting with an empty placeholder.
            // This is resolved in Rust so the SQL layer carries no sentinel knowledge.
            let raw_json: String = match &ticket.raw_json {
                Some(v) => v.clone(),
                None => existing_raw_json
                    .get(&(ticket.source_type.clone(), ticket.source_id.clone()))
                    .cloned()
                    .unwrap_or_else(|| "{}".to_string()),
            };
            let dates = ticket.issue_dates.as_ref();
            let ticket_id: String = tx.query_row(
                "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, filed_at, closed_at, closed_as)
                 VALUES (:id, :repo_id, :source_type, :source_id, :title, :body, :state, :labels, :assignee, :priority, :url, :synced_at, :raw_json, :filed_at, :closed_at, :closed_as)
                 ON CONFLICT(repo_id, source_type, source_id) DO UPDATE SET
                     title = excluded.title,
                     body = excluded.body,
                     state = excluded.state,
                     labels = excluded.labels,
                     assignee = excluded.assignee,
                     priority = excluded.priority,
                     url = excluded.url,
                     synced_at = excluded.synced_at,
                     raw_json = excluded.raw_json,
                     filed_at = CASE WHEN :has_dates THEN excluded.filed_at ELSE tickets.filed_at END,
                     closed_at = CASE WHEN :has_dates THEN excluded.closed_at ELSE tickets.closed_at END,
                     closed_as = CASE WHEN :has_dates THEN excluded.closed_as ELSE tickets.closed_as END
                 RETURNING id",
                named_params! {
                    ":id": id,
                    ":repo_id": repo_id,
                    ":source_type": ticket.source_type,
                    ":source_id": ticket.source_id,
                    ":title": ticket.title,
                    ":body": ticket.body,
                    ":state": ticket.state,
                    ":labels": labels_json,
                    ":assignee": ticket.assignee,
                    ":priority": ticket.priority,
                    ":url": ticket.url,
                    ":synced_at": now,
                    ":raw_json": raw_json,
                    ":filed_at": dates.and_then(|d| d.filed_at.as_deref()),
                    ":closed_at": dates.and_then(|d| d.closed_at.as_deref()),
                    ":closed_as": dates.and_then(|d| d.closed_as).map(super::ClosedAs::as_str),
                    ":has_dates": dates.is_some(),
                },
                |row| row.get("id"),
            )?;
            tx.execute(
                "DELETE FROM ticket_labels WHERE ticket_id = :ticket_id",
                named_params! { ":ticket_id": ticket_id },
            )?;
            for ld in &ticket.label_details {
                tx.execute(
                    "INSERT OR REPLACE INTO ticket_labels (ticket_id, label, color) VALUES (:ticket_id, :label, :color)",
                    named_params! { ":ticket_id": ticket_id, ":label": ld.name, ":color": ld.color },
                )?;
            }
            ticket_ids.push((ticket, ticket_id));
        }

        // Build a source_id → internal ULID map from the first pass for O(1) lookups.
        let id_map: HashMap<&str, &str> = ticket_ids
            .iter()
            .map(|(t, id)| (t.source_id.as_str(), id.as_str()))
            .collect();

        // Second pass: write ticket_dependencies. All tickets are already upserted above,
        // so forward references within the same batch resolve correctly.
        for (ticket, ticket_id) in &ticket_ids {
            // Clear stale dependency rows owned by this ticket before re-inserting,
            // but only per-field when the TicketInput actually declares that field.
            // An empty value (e.g. from a GitHub sync that doesn't parse body text)
            // is treated as "no opinion" and must not overwrite deps set by another
            // source. Each dep type is guarded independently so that setting only
            // `parent` does not accidentally wipe existing `blocked_by` or `children`.
            if !ticket.blocked_by.is_empty() {
                tx.execute(
                    "DELETE FROM ticket_dependencies WHERE to_ticket_id = :ticket_id AND dep_type = 'blocks' AND origin = 'declared'",
                    named_params! { ":ticket_id": ticket_id },
                )?;
            }
            if !ticket.children.is_empty() {
                tx.execute(
                    "DELETE FROM ticket_dependencies WHERE from_ticket_id = :ticket_id AND dep_type = 'parent_of'",
                    named_params! { ":ticket_id": ticket_id },
                )?;
            }

            // blocked_by: another ticket blocks this one → (blocker_id, ticket_id, 'blocks')
            for src in &ticket.blocked_by {
                let blocker_id = resolve_dep_ticket_id(
                    &id_map,
                    &tx,
                    repo_id,
                    &ticket.source_type,
                    src,
                    &ticket.source_id,
                    "blocked_by",
                )?;
                if let Some(id) = blocker_id {
                    tx.execute(
                        "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type, origin) VALUES (:from_id, :to_id, 'blocks', 'declared')
                         ON CONFLICT(from_ticket_id, to_ticket_id, dep_type) DO UPDATE SET origin = 'declared'",
                        named_params! { ":from_id": id, ":to_id": ticket_id },
                    )?;
                }
            }

            // children: this ticket is parent of another → (ticket_id, child_id, 'parent_of')
            for src in &ticket.children {
                let child_id = resolve_dep_ticket_id(
                    &id_map,
                    &tx,
                    repo_id,
                    &ticket.source_type,
                    src,
                    &ticket.source_id,
                    "children",
                )?;
                if let Some(id) = child_id {
                    tx.execute(
                        "INSERT OR IGNORE INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) VALUES (:from_id, :to_id, 'parent_of')",
                        named_params! { ":from_id": ticket_id, ":to_id": id },
                    )?;
                }
            }

            // parent: another ticket is parent of this one → (parent_id, ticket_id, 'parent_of')
            if let Some(src) = &ticket.parent {
                // Replace any existing parent for this ticket
                tx.execute(
                    "DELETE FROM ticket_dependencies WHERE to_ticket_id = :ticket_id AND dep_type = 'parent_of'",
                    named_params! { ":ticket_id": ticket_id },
                )?;
                let parent_id = resolve_dep_ticket_id(
                    &id_map,
                    &tx,
                    repo_id,
                    &ticket.source_type,
                    src,
                    &ticket.source_id,
                    "parent",
                )?;
                if let Some(id) = parent_id {
                    tx.execute(
                        "INSERT OR IGNORE INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) VALUES (:from_id, :to_id, 'parent_of')",
                        named_params! { ":from_id": id, ":to_id": ticket_id },
                    )?;
                }
            }
        }

        // Third pass: GitHub-sourced `blocks` edges (#3522). Only the GitHub origins of
        // each synced issue are replaced, so declared edges (Jira,
        // `conductor_upsert_ticket`) survive.
        let mut part_indexes: HashMap<String, PartIndex> = HashMap::new();
        for (ticket, ticket_id) in &ticket_ids {
            if let Some(deps) = &ticket.github_deps {
                let source_id = &ticket.source_id;
                write_github_deps(
                    &tx,
                    repo_id,
                    source_id,
                    ticket_id,
                    deps,
                    &mut part_indexes,
                    &now,
                )?;
            }
        }
        // Also with no tickets: a repo may have been registered since.
        retry_unresolved(&tx, &mut part_indexes)?;

        tx.commit()?;
        Ok(tickets.len())
    }

    /// Mark tickets as closed if they were not in the latest sync batch.
    /// After upserting open tickets, any ticket for the same repo+source_type
    /// that wasn't in the synced set is presumed closed.
    /// Returns the number of tickets marked closed.
    pub fn close_missing_tickets(
        &self,
        repo_id: &str,
        source_type: &str,
        synced_source_ids: &[&str],
    ) -> Result<usize> {
        if synced_source_ids.is_empty() {
            // Nothing was synced — don't mark everything as closed
            return Ok(0);
        }

        let now = Utc::now().to_rfc3339();
        let ids: Vec<String> = synced_source_ids.iter().map(|s| s.to_string()).collect();
        crate::db::with_in_clause(
            "UPDATE tickets SET state = 'closed', synced_at = ?1 \
             WHERE repo_id = ?2 AND source_type = ?3 AND state != 'closed' \
             AND source_id NOT IN",
            &[
                &now as &dyn rusqlite::types::ToSql,
                &repo_id as &dyn rusqlite::types::ToSql,
                &source_type as &dyn rusqlite::types::ToSql,
            ],
            &ids,
            |sql, params| Ok(self.conn.prepare(sql)?.execute(params)?),
        )
    }

    /// Return the most recent `synced_at` timestamp for tickets in a repo.
    /// Returns `None` when no tickets exist for the repo (i.e. never synced).
    pub fn latest_synced_at(&self, repo_id: &str) -> Result<Option<String>> {
        let ts: Option<String> = self.conn.query_row(
            "SELECT MAX(synced_at) AS max_synced_at FROM tickets WHERE repo_id = :repo_id",
            named_params! { ":repo_id": repo_id },
            |row| row.get("max_synced_at"),
        )?;
        Ok(ts)
    }

    /// List tickets, optionally filtered by repo.
    ///
    /// Results are sorted by issue number descending (highest first).
    /// Non-numeric `source_id` values (e.g. Jira keys like `PROJ-123`) cast to 0
    /// and sort after all numeric IDs, ordered among themselves by string comparison.
    pub fn list(&self, repo_id: Option<&str>) -> Result<Vec<Ticket>> {
        let query = match repo_id {
            Some(_) => {
                "SELECT id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, workflow, agent_map
                 FROM tickets WHERE repo_id = :repo_id ORDER BY CAST(source_id AS INTEGER) DESC, source_id DESC"
            }
            None => {
                "SELECT id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, workflow, agent_map
                 FROM tickets ORDER BY CAST(source_id AS INTEGER) DESC, source_id DESC"
            }
        };

        let tickets = if let Some(rid) = repo_id {
            query_collect(
                self.conn,
                query,
                rusqlite::named_params! { ":repo_id": rid },
                map_ticket_row,
            )?
        } else {
            query_collect(self.conn, query, [], map_ticket_row)?
        };
        Ok(tickets)
    }

    /// Shared SELECT clause for ticket queries.
    fn ticket_select() -> &'static str {
        "SELECT t.id, t.repo_id, t.source_type, t.source_id, t.title, t.body, \
         t.state, t.labels, t.assignee, t.priority, t.url, t.synced_at, t.raw_json, t.workflow, t.agent_map \
         FROM tickets t"
    }

    /// Shared label EXISTS subquery fragment (requires one `?` param bound to the label value).
    fn label_exists_subquery() -> &'static str {
        "EXISTS (SELECT 1 FROM ticket_labels tl WHERE tl.ticket_id = t.id AND tl.label = ?)"
    }

    /// Execute a ticket SELECT query with the given SQL and boxed parameters.
    fn execute_ticket_query(
        &self,
        sql: &str,
        param_values: Vec<Box<dyn rusqlite::types::ToSql>>,
    ) -> Result<Vec<Ticket>> {
        let params: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params.as_slice(), map_ticket_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// List tickets with optional filtering. Open-only by default.
    ///
    /// Filters are applied in SQL:
    /// - `repo_id`: scoped to a single repo when provided.
    /// - `filter.include_closed`: when `false`, restricts to `state = 'open'`.
    /// - `filter.labels`: ALL listed labels must be present (AND semantics via EXISTS subqueries).
    /// - `filter.search`: `LIKE %term%` on title and body (case-insensitive for ASCII).
    pub fn list_filtered(
        &self,
        repo_id: Option<&str>,
        filter: &TicketFilter,
    ) -> Result<Vec<Ticket>> {
        let select = Self::ticket_select();

        let mut conditions: Vec<String> = Vec::new();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(rid) = repo_id {
            conditions.push("t.repo_id = ?".to_string());
            param_values.push(Box::new(rid.to_string()));
        }

        if !filter.include_closed {
            conditions.push("t.state = 'open'".to_string());
        }

        for label in &filter.labels {
            conditions.push(Self::label_exists_subquery().to_string());
            param_values.push(Box::new(label.clone()));
        }

        if let Some(ref term) = filter.search {
            conditions.push("(t.title LIKE ? OR t.body LIKE ?)".to_string());
            let pattern = format!("%{term}%");
            param_values.push(Box::new(pattern.clone()));
            param_values.push(Box::new(pattern));
        }

        if filter.unlabeled_only {
            conditions.push(
                "NOT EXISTS (SELECT 1 FROM ticket_labels tl WHERE tl.ticket_id = t.id)".to_string(),
            );
        }

        let sql = if conditions.is_empty() {
            format!("{select} ORDER BY CAST(t.source_id AS INTEGER) DESC, t.source_id DESC")
        } else {
            format!(
                "{select} WHERE {} ORDER BY CAST(t.source_id AS INTEGER) DESC, t.source_id DESC",
                conditions.join(" AND ")
            )
        };

        self.execute_ticket_query(&sql, param_values)
    }

    /// Link a ticket to a worktree.
    /// Returns an error if the worktree already has a linked ticket.
    pub fn link_to_worktree(&self, ticket_id: &str, worktree_id: &str) -> Result<()> {
        let existing: Option<String> = self.conn.query_row(
            "SELECT ticket_id FROM worktrees WHERE id = :id",
            named_params! { ":id": worktree_id },
            |row| row.get("ticket_id"),
        )?;
        if existing.is_some() {
            return Err(ConductorError::TicketAlreadyLinked);
        }
        self.conn.execute(
            "UPDATE worktrees SET ticket_id = :ticket_id WHERE id = :worktree_id",
            named_params! { ":ticket_id": ticket_id, ":worktree_id": worktree_id },
        )?;
        Ok(())
    }

    /// Fetch a single ticket by repo ID + external source ID (e.g. GitHub issue number).
    /// Returns `TicketNotFound` if no matching ticket exists.
    pub fn get_by_source_id(&self, repo_id: &str, source_id: &str) -> Result<Ticket> {
        self.conn
            .query_row(
                "SELECT id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, workflow, agent_map
                 FROM tickets WHERE repo_id = :repo_id AND source_id = :source_id",
                named_params! { ":repo_id": repo_id, ":source_id": source_id },
                map_ticket_row,
            )
            .map_err(ticket_not_found(source_id))
    }

    /// Every ticket with this source ID, in any repo: issue numbers repeat across repos,
    /// and two source types can share an ID within one. Ordered by repo slug, then source
    /// type. Empty when there is none.
    pub fn list_by_source_id(&self, source_id: &str) -> Result<Vec<Ticket>> {
        let sql = format!(
            "SELECT {TICKET_COLS} FROM tickets t JOIN repos r ON r.id = t.repo_id \
             WHERE t.source_id = :source_id ORDER BY r.slug, t.source_type"
        );
        query_collect(
            self.conn,
            &sql,
            named_params! { ":source_id": source_id },
            map_ticket_row,
        )
    }

    /// The slug of the repo `ticket` belongs to.
    pub fn repo_slug(&self, ticket: &Ticket) -> Result<String> {
        slug_by_id(self.conn, &ticket.repo_id)
    }

    /// Fetch a single ticket by its internal (ULID) ID.
    pub fn get_by_id(&self, ticket_id: &str) -> Result<Ticket> {
        self.conn
            .query_row(
                "SELECT id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, workflow, agent_map
                 FROM tickets WHERE id = :id",
                named_params! { ":id": ticket_id },
                map_ticket_row,
            )
            .map_err(ticket_not_found(ticket_id))
    }

    /// The ticket `conductor pipeline bump` smokes `ticket-to-pr` and `quick-fix-pr` with when
    /// no `--ticket` is given: one of the repo's tickets, open first, then the most recently
    /// synced (ULID order breaks ties). `None` when the repo has no tickets.
    pub fn smoke_ticket_for_repo(&self, repo_id: &str) -> Result<Option<Ticket>> {
        let sql = format!(
            "SELECT {TICKET_COLS_BARE} FROM tickets WHERE repo_id = :repo_id \
             ORDER BY (state = 'open') DESC, synced_at DESC, id DESC LIMIT 1"
        );
        Ok(self
            .conn
            .query_row(&sql, named_params! { ":repo_id": repo_id }, map_ticket_row)
            .optional()?)
    }

    /// Fetch multiple tickets by their internal IDs in a single query.
    /// Unknown IDs are simply absent from the result. Returns an empty Vec when
    /// `ids` is empty (avoids a syntax-error `IN ()` clause).
    pub fn get_by_ids(&self, ids: &[&str]) -> Result<Vec<Ticket>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = sql_placeholders(ids.len());
        let sql = format!("SELECT {TICKET_COLS_BARE} FROM tickets WHERE id IN ({placeholders})");
        query_collect(
            self.conn,
            &sql,
            rusqlite::params_from_iter(ids.iter()),
            map_ticket_row,
        )
    }

    /// Resolve a mixed list of IDs (internal IDs or source_ids) within a single repo
    /// using at most 2 DB queries regardless of how many IDs are provided.
    ///
    /// First, all inputs are attempted as internal ticket IDs in a single IN-clause
    /// query.  Any IDs not found that way (or belonging to a different repo) are
    /// retried as `source_id`s in a second IN-clause query.
    /// Returns tickets in the same order as `raw_ids`.
    /// Returns `ConductorError::TicketNotFound` for the first unresolvable ID.
    pub fn resolve_tickets_in_repo(
        &self,
        repo_id: &str,
        raw_ids: &[String],
    ) -> Result<Vec<Ticket>> {
        if raw_ids.is_empty() {
            return Ok(vec![]);
        }

        // Query 1: batch-fetch by internal id.
        let ph = sql_placeholders(raw_ids.len());
        let sql = format!("SELECT {TICKET_COLS_BARE} FROM tickets WHERE id IN ({ph})");
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            raw_ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = query_collect(self.conn, &sql, params_vec.as_slice(), map_ticket_row)?;
        let mut by_id: HashMap<String, Ticket> = HashMap::with_capacity(rows.len());
        for t in rows {
            by_id.insert(t.id.clone(), t);
        }

        // Collect IDs that were not found or belong to a different repo.
        let fallback_ids: Vec<&str> = raw_ids
            .iter()
            .filter(|raw| by_id.get(raw.as_str()).is_none_or(|t| t.repo_id != repo_id))
            .map(String::as_str)
            .collect();

        // Query 2: batch-fetch misses by source_id (scoped to the repo).
        let mut by_source_id: HashMap<String, Ticket> = HashMap::new();
        if !fallback_ids.is_empty() {
            let ph2 = crate::db::sql_placeholders(fallback_ids.len());
            let sql2 = format!(
                "SELECT {TICKET_COLS_BARE} FROM tickets WHERE repo_id = ? AND source_id IN ({ph2})"
            );
            let mut p2: Vec<&dyn rusqlite::ToSql> = vec![&repo_id];
            p2.extend(fallback_ids.iter().map(|s| s as &dyn rusqlite::ToSql));
            let rows2 = query_collect(self.conn, &sql2, p2.as_slice(), map_ticket_row)?;
            for t in rows2 {
                by_source_id.insert(t.source_id.clone(), t);
            }
        }

        // Reconstruct in original order: internal-id hit first, then source_id hit.
        let mut resolved = Vec::with_capacity(raw_ids.len());
        for raw in raw_ids {
            let ticket = by_id
                .get(raw)
                .filter(|t| t.repo_id == repo_id)
                .or_else(|| by_source_id.get(raw))
                .ok_or_else(|| ConductorError::TicketNotFound { id: raw.clone() })?;
            resolved.push(ticket.clone());
        }
        Ok(resolved)
    }

    /// Update the `state`, `workflow`, and/or `agent_map` columns on a ticket.
    ///
    /// For `workflow` and `agent_map`:
    /// - `Some("")` clears the column to NULL.
    /// - `Some(value)` sets the column to `value`.
    /// - `None` leaves the column unchanged.
    ///
    /// For `state`:
    /// - `Some(value)` sets the state (must be one of: open, in_progress, closed).
    /// - `None` leaves the state unchanged.
    /// - Empty string is NOT valid for state (state is NOT NULL).
    pub fn update_ticket(
        &self,
        ticket_id: &str,
        state: Option<&str>,
        workflow: Option<&str>,
        agent_map: Option<&str>,
    ) -> Result<()> {
        // Verify ticket exists
        let _ = self.get_by_id(ticket_id)?;

        if let Some(s) = state {
            if !VALID_TICKET_STATES.contains(&s) {
                return Err(crate::error::ConductorError::InvalidInput(format!(
                    "Invalid ticket state '{}'. Must be one of: open, in_progress, closed.",
                    s
                )));
            }
            self.conn.execute(
                "UPDATE tickets SET state = :state WHERE id = :id",
                rusqlite::named_params! { ":state": s, ":id": ticket_id },
            )?;
        }
        if let Some(w) = workflow {
            let val: Option<&str> = if w.is_empty() { None } else { Some(w) };
            self.conn.execute(
                "UPDATE tickets SET workflow = :workflow WHERE id = :id",
                rusqlite::named_params! { ":workflow": val, ":id": ticket_id },
            )?;
        }
        if let Some(a) = agent_map {
            let val: Option<&str> = if a.is_empty() { None } else { Some(a) };
            self.conn.execute(
                "UPDATE tickets SET agent_map = :agent_map WHERE id = :id",
                rusqlite::named_params! { ":agent_map": val, ":id": ticket_id },
            )?;
        }
        Ok(())
    }

    /// Delete a ticket by its `(repo_id, source_type, source_id)` key.
    /// NULLs out `workflow_runs.ticket_id` first (that FK lacks ON DELETE SET NULL),
    /// then deletes the ticket row, and takes the ticket out of the queue. Returns an error if no matching ticket exists.
    pub fn delete_ticket(&self, repo_id: &str, source_type: &str, source_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;

        // Look up the ticket id first so we can clean up the FK.
        let ticket_id: String = tx
            .query_row(
                "SELECT id FROM tickets WHERE repo_id = :repo_id AND source_type = :source_type AND source_id = :source_id",
                named_params! { ":repo_id": repo_id, ":source_type": source_type, ":source_id": source_id },
                |row| row.get("id"),
            )
            .map_err(ticket_not_found(format!("{source_type}#{source_id}")))?;

        // NULL out workflow_runs.ticket_id (FK lacks ON DELETE SET NULL).
        tx.execute(
            "UPDATE workflow_runs SET ticket_id = NULL WHERE ticket_id = :ticket_id",
            named_params! { ":ticket_id": ticket_id },
        )?;

        // Delete the ticket row. Cascades handle ticket_labels;
        // worktrees.ticket_id is ON DELETE SET NULL.
        tx.execute(
            "DELETE FROM tickets WHERE id = :id",
            named_params! { ":id": ticket_id },
        )?;

        tx.commit()?;
        crate::queue::forget_deleted_tickets(self.conn, &format!("deleting ticket {ticket_id}"));
        Ok(())
    }

    /// Upsert a batch of synced tickets, close any missing ones, and mark their
    /// worktrees. Returns `(synced, closed)` counts. Errors from the close and
    /// mark steps are logged as warnings rather than propagated, matching the
    /// intent that one source failure should not abort the entire sync.
    pub fn sync_and_close_tickets(
        &self,
        repo_id: &str,
        source_type: &str,
        tickets: &[TicketInput],
    ) -> (usize, usize) {
        let warn_and_default = |result: Result<usize>, ctx: &str| {
            result.unwrap_or_else(|e| {
                warn!("{ctx} failed for {repo_id}: {e}");
                0
            })
        };
        let synced_ids: Vec<&str> = tickets.iter().map(|t| t.source_id.as_str()).collect();
        let synced = warn_and_default(self.upsert_tickets(repo_id, tickets), "upsert_tickets");
        let closed = warn_and_default(
            self.close_missing_tickets(repo_id, source_type, &synced_ids),
            "close_missing_tickets",
        );
        warn_and_default(
            self.mark_worktrees_for_closed_tickets(repo_id),
            "mark_worktrees_for_closed_tickets",
        );
        (synced, closed)
    }

    /// Query the normalized labels for a ticket by its internal (ULID) ID.
    pub fn get_labels(&self, ticket_id: &str) -> Result<Vec<TicketLabel>> {
        query_collect(
            self.conn,
            "SELECT ticket_id, label, color FROM ticket_labels WHERE ticket_id = :ticket_id ORDER BY label",
            named_params! { ":ticket_id": ticket_id },
            |row| {
                Ok(TicketLabel {
                    ticket_id: row.get("ticket_id")?,
                    label: row.get("label")?,
                    color: row.get("color")?,
                })
            },
        )
    }

    /// Fetch all label rows grouped by ticket_id.
    /// Returns a `HashMap<ticket_id, Vec<TicketLabel>>` in a single query,
    /// avoiding N+1 per-ticket queries.
    pub fn get_all_labels(&self) -> Result<HashMap<String, Vec<TicketLabel>>> {
        let all = query_collect(
            self.conn,
            "SELECT ticket_id, label, color FROM ticket_labels ORDER BY ticket_id, label",
            [],
            |row| {
                Ok(TicketLabel {
                    ticket_id: row.get("ticket_id")?,
                    label: row.get("label")?,
                    color: row.get("color")?,
                })
            },
        )?;
        let mut map: HashMap<String, Vec<TicketLabel>> = HashMap::new();
        for lbl in all {
            map.entry(lbl.ticket_id.clone()).or_default().push(lbl);
        }
        Ok(map)
    }

    /// The tickets that block `ticket_id`, each with the origin of its edge
    /// (`declared`, `github_relation` or `github_body`), ordered by source id.
    pub fn get_blocker_origins(&self, ticket_id: &str) -> Result<Vec<(Ticket, String)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TICKET_COLS}, d.origin AS dep_origin FROM tickets t
             JOIN ticket_dependencies d ON d.from_ticket_id = t.id
             WHERE d.to_ticket_id = :ticket_id AND d.dep_type = 'blocks'
             ORDER BY CAST(t.source_id AS INTEGER), t.source_id"
        ))?;
        let rows = stmt.query_map(named_params! { ":ticket_id": ticket_id }, |row| {
            Ok((map_ticket_row(row)?, row.get::<_, String>("dep_origin")?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Batch-loads dependencies for all tickets in two queries (one per dep_type).
    /// Returns `ticket_id → TicketDependencies`. Used by the TUI background
    /// poller to avoid N+1 queries.
    pub fn get_all_dependencies(&self) -> Result<HashMap<String, TicketDependencies>> {
        let blocks_rows = query_dep_pairs(self.conn, "blocks")?;
        let parent_rows = query_dep_pairs(self.conn, "parent_of")?;

        let mut map: HashMap<String, TicketDependencies> = HashMap::new();

        // blocks_rows: (from_id=blocker, to_id=blocked, from_ticket=blocker, to_ticket=blocked)
        // → to_id's blocked_by list gets the blocker; from_id's blocks list gets the blocked
        for (from_id, to_id, from_ticket, to_ticket) in blocks_rows {
            map.entry(to_id).or_default().blocked_by.push(from_ticket);
            map.entry(from_id).or_default().blocks.push(to_ticket);
        }

        // parent_rows: (from_id=parent, to_id=child, from_ticket=parent, to_ticket=child)
        // → to_id's parent gets the parent ticket; from_id's children list gets the child
        for (from_id, to_id, from_ticket, to_ticket) in parent_rows {
            map.entry(to_id).or_default().parent = Some(from_ticket);
            map.entry(from_id).or_default().children.push(to_ticket);
        }

        Ok(map)
    }

    /// Batch-loads `blocks` edges for a specific set of ticket IDs.
    /// Returns `(from_ticket_id, to_ticket_id)` pairs — i.e. (blocker, blocked).
    /// Callers must guard against an empty `ticket_ids` slice before calling.
    pub fn get_blocking_edges_for_tickets(
        &self,
        ticket_ids: &[&str],
    ) -> Result<Vec<(String, String)>> {
        if ticket_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = sql_placeholders(ticket_ids.len());
        let sql = format!(
            "SELECT from_ticket_id, to_ticket_id FROM ticket_dependencies \
             WHERE to_ticket_id IN ({placeholders}) AND dep_type = 'blocks'"
        );
        let params: Vec<&dyn rusqlite::ToSql> = ticket_ids
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let mut stmt = self.conn.prepare(&sql).map_err(ConductorError::Database)?;
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok((
                    row.get::<_, String>("from_ticket_id")?,
                    row.get::<_, String>("to_ticket_id")?,
                ))
            })
            .map_err(ConductorError::Database)?;
        rows.map(|r| r.map_err(ConductorError::Database)).collect()
    }

    /// Returns `(from_ticket_id, to_ticket_id)` pairs for `blocks` edges where
    /// **both** endpoints are within `ticket_ids`. Used by `WorktreeManager` to
    /// build the intra-set dependency graph for stacked-worktree creation.
    pub fn get_blocks_edges_within_set(
        &self,
        ticket_ids: &[String],
    ) -> Result<Vec<(String, String)>> {
        if ticket_ids.is_empty() {
            return Ok(vec![]);
        }
        let n = ticket_ids.len();
        let from_ph = sql_placeholders(n);
        let to_ph = crate::db::sql_placeholders(n);
        let sql = format!(
            "SELECT from_ticket_id, to_ticket_id \
             FROM ticket_dependencies \
             WHERE from_ticket_id IN ({from_ph}) \
               AND to_ticket_id IN ({to_ph}) \
               AND dep_type = 'blocks'"
        );
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(n * 2);
        for id in ticket_ids {
            params_vec.push(id);
        }
        for id in ticket_ids {
            params_vec.push(id);
        }
        query_collect(self.conn, &sql, params_vec.as_slice(), |row| {
            Ok((
                row.get::<_, String>("from_ticket_id")?,
                row.get::<_, String>("to_ticket_id")?,
            ))
        })
    }

    /// After syncing tickets, mark any linked worktrees whose ticket is now
    /// closed by setting their status to `'merged'`. Also removes the git
    /// worktree directory and branch for each affected worktree (best-effort).
    /// Only removes artifacts for worktrees whose PR has actually merged —
    /// a closed ticket is necessary but not sufficient (CI may still be pending).
    /// Called as part of the ticket sync flow, typically after
    /// [`TicketSyncer::close_missing_tickets`].
    /// Returns the number of worktrees updated.
    pub fn mark_worktrees_for_closed_tickets(&self, repo_id: &str) -> Result<usize> {
        self.mark_worktrees_for_closed_tickets_with_merge_check(repo_id, merged_branches_for_repo)
    }

    pub(super) fn mark_worktrees_for_closed_tickets_with_merge_check(
        &self,
        repo_id: &str,
        merge_check: impl Fn(&str, &[String]) -> HashMap<String, MergedPr>,
    ) -> Result<usize> {
        // Collect git paths before updating so we can clean up worktree dirs and branches.
        let artifacts: Vec<crate::worktree::WorktreeWithRepo> = query_collect(
            self.conn,
            CLOSED_TICKET_ARTIFACTS_SQL,
            named_params! { ":repo_id": repo_id },
            crate::worktree::map_worktree_with_repo_row,
        )?;

        let merged_by_remote = crate::worktree::merged_prs_by_remote(
            artifacts
                .iter()
                .map(|a| (a.remote_url.as_str(), a.wt.branch.as_str())),
            merge_check,
        );

        let derived_data = crate::worktree::derived_data::default_dir();
        let mut count = 0usize;

        for row in &artifacts {
            let crate::worktree::WorktreeWithRepo {
                wt,
                remote_url,
                repo_slug,
                ..
            } = row;
            let Some(merged) =
                crate::worktree::lookup_merged(&merged_by_remote, remote_url, &wt.branch)
            else {
                // Ticket is closed but PR not yet merged — leave the worktree alone.
                continue;
            };
            let done = crate::worktree::remove_merged_worktree(
                self.conn,
                row,
                &merged.head_oid,
                derived_data.as_deref(),
            )?;
            if done != crate::worktree::MergedWorktreeCleanup::Cleaned {
                continue;
            }
            count += 1;

            crate::notify::fire_worktree_removed(
                self.conn,
                self.hooks,
                &crate::notify::WorktreeEventArgs::from_worktree(repo_slug, wt, merged.number),
                crate::notify::WorktreeRemovedReason::Merged,
            );
        }

        Ok(count)
    }

    /// Return tickets that are ready to be worked on for `repo_id`.
    ///
    /// A ticket is ready when:
    /// - Its state is not `'closed'`
    /// - It has no unresolved `'blocks'` blocker (blocker is open OR its workflow run is not
    ///   completed)
    /// - It has no workflow run that hasn't ended (any status outside
    ///   `TERMINAL_RUN_STATUSES_SQL`: running, pending, waiting)
    ///
    /// Optional filters:
    /// - `root_ticket_id`: restrict to direct children of this ticket (parent_of edges)
    /// - `label`: restrict to tickets with this label in `ticket_labels`
    /// - `limit`: cap result count (default caller-supplied; must be > 0)
    pub fn get_ready_tickets(
        &self,
        repo_id: &str,
        root_ticket_id: Option<&str>,
        label: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ReadyTicket>> {
        let mut sql = format!(
            "SELECT t.id, t.source_id, t.title, t.url, \
             (SELECT dep.dep_type FROM ticket_dependencies dep \
              WHERE dep.to_ticket_id = t.id AND dep.dep_type = 'parent_of' LIMIT 1) AS dep_type \
             FROM tickets t \
             WHERE t.state != 'closed' \
               AND t.repo_id = ? \
               AND NOT EXISTS ( \
                   SELECT 1 FROM ticket_dependencies dep \
                   JOIN tickets blocker ON blocker.id = dep.from_ticket_id \
                   LEFT JOIN workflow_runs wr ON wr.ticket_id = blocker.id \
                   WHERE dep.to_ticket_id = t.id \
                     AND dep.dep_type = 'blocks' \
                     AND (blocker.state != 'closed' OR COALESCE(wr.status, 'completed') != 'completed') \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM workflow_runs wr \
                   WHERE wr.ticket_id = t.id \
                     AND wr.status NOT IN ({TERMINAL_RUN_STATUSES_SQL}) \
               )",
        );

        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> =
            vec![Box::new(repo_id.to_string())];

        if let Some(root_id) = root_ticket_id {
            sql.push_str(
                " AND EXISTS ( \
                   SELECT 1 FROM ticket_dependencies pof \
                   WHERE pof.from_ticket_id = ? AND pof.to_ticket_id = t.id \
                     AND pof.dep_type = 'parent_of' \
                 )",
            );
            param_values.push(Box::new(root_id.to_string()));
        }

        if let Some(lbl) = label {
            sql.push_str(&format!(" AND {}", Self::label_exists_subquery()));
            param_values.push(Box::new(lbl.to_string()));
        }

        sql.push_str(" ORDER BY CAST(t.source_id AS INTEGER) DESC, t.source_id DESC LIMIT ?");
        param_values.push(Box::new(limit as i64));

        let params: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(ReadyTicket {
                id: row.get("id")?,
                source_id: row.get("source_id")?,
                title: row.get("title")?,
                url: row.get("url")?,
                dep_type: row.get("dep_type")?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Resolve a user-supplied ticket identifier to `(source_type, source_id)`.
    ///
    /// Accepts three forms:
    /// - GitHub PR URL (contains `/pull/`) — resolves via PR → head branch → worktree → ticket
    /// - 26-character ULID — looks up by internal ID
    /// - Anything else — treated as an external source ID (GitHub issue number or Jira key)
    pub fn resolve_ticket_id(
        &self,
        repo: &crate::repo::Repo,
        ticket_id_str: &str,
    ) -> Result<(String, String)> {
        use crate::github;

        // PR URL path
        if ticket_id_str.contains("/pull/") {
            let pr_number = github::parse_pr_number_from_url(ticket_id_str).ok_or_else(|| {
                ConductorError::TicketSync(format!(
                    "could not parse PR number from URL: {ticket_id_str}"
                ))
            })?;
            let branch = github::get_pr_head_branch(&repo.remote_url, pr_number)?;
            let ticket_id = crate::worktree::get_ticket_id_by_branch(self.conn, &repo.id, &branch)?;
            let ticket_id = ticket_id.ok_or_else(|| {
                ConductorError::TicketSync(format!(
                    "worktree for branch {branch} has no linked ticket"
                ))
            })?;
            let ticket = self.get_by_id(&ticket_id)?;
            return Ok((ticket.source_type, ticket.source_id));
        }

        // ULID path (26 chars)
        if ticket_id_str.len() == 26 {
            match self.get_by_id(ticket_id_str) {
                Ok(ticket) => return Ok((ticket.source_type, ticket.source_id)),
                Err(ConductorError::TicketNotFound { .. }) => {
                    // Not a ULID match — fall through to source_id lookup
                }
                Err(e) => return Err(e),
            }
        }

        // External source_id path
        let ticket = self.get_by_source_id(&repo.id, ticket_id_str)?;
        Ok((ticket.source_type, ticket.source_id))
    }

    /// Resolve a user-supplied ticket spec to a ticket of `repo`.
    ///
    /// Accepts a ticket ULID (only when the ticket belongs to `repo`), an issue number
    /// (`42` or `#42`) or another source ID such as a Jira key (`PROJ-42`). The internal
    /// ID is tried first, then the source ID. An unknown spec fails with
    /// [`ConductorError::InvalidInput`] naming the spec and suggesting a ticket sync.
    pub fn resolve_in_repo(&self, repo: &crate::repo::Repo, spec: &str) -> Result<Ticket> {
        let mut tickets = self.resolve_specs_in_repo(repo, &[spec.to_string()])?;
        Ok(tickets.remove(0))
    }

    /// Resolve several user-supplied ticket specs to tickets of `repo`, in order.
    ///
    /// The one place that normalises a spec (see [`spec_in_repo`]) and maps an
    /// unresolvable one to [`no_ticket_in_repo_error`]; [`Self::resolve_in_repo`] and
    /// worktree stack creation both go through it.
    pub fn resolve_specs_in_repo(
        &self,
        repo: &crate::repo::Repo,
        specs: &[String],
    ) -> Result<Vec<Ticket>> {
        let normalised: Vec<String> = specs
            .iter()
            .map(|s| spec_in_repo(s, &repo.slug).to_string())
            .collect();
        self.resolve_tickets_in_repo(&repo.id, &normalised)
            .map_err(|e| match e {
                ConductorError::TicketNotFound { id } => no_ticket_in_repo_error(&id, &repo.slug),
                e => e,
            })
    }

    /// Resolve a ticket ID (a ULID or a source ID, without a repo or a leading `#`; see
    /// [`split_ticket_spec`]) when the repo may not be given (#3781).
    ///
    /// A ULID is exact. A source ID is looked up in `repo` only when that is given.
    /// Otherwise `cwd_repo`'s ticket wins, then a single match in any repo. More than one
    /// remaining match is a [`ConductorError::InvalidInput`] listing them.
    pub fn resolve_any_repo(
        &self,
        id: &str,
        repo: Option<&crate::repo::Repo>,
        cwd_repo: Option<&crate::repo::Repo>,
    ) -> Result<Ticket> {
        match self.get_by_id(id) {
            Ok(ticket) => {
                if let Some(r) = repo.filter(|r| r.id != ticket.repo_id) {
                    return Err(ConductorError::InvalidInput(format!(
                        "ticket {id} is {}#{}, not a ticket of {}",
                        self.repo_slug(&ticket)?,
                        ticket.source_id,
                        r.slug
                    )));
                }
                return Ok(ticket);
            }
            Err(ConductorError::TicketNotFound { .. }) => {}
            Err(e) => return Err(e),
        }

        let mut found = self.list_by_source_id(id)?;
        if let Some(r) = repo {
            found.retain(|t| t.repo_id == r.id);
            if found.is_empty() {
                return Err(no_ticket_in_repo_error(id, &r.slug));
            }
        } else if let Some(r) = cwd_repo {
            if found.iter().any(|t| t.repo_id == r.id) {
                found.retain(|t| t.repo_id == r.id);
            }
        }
        match found.len() {
            0 => Err(ConductorError::TicketNotFound { id: id.to_string() }),
            1 => Ok(found.remove(0)),
            _ => Err(self.ambiguous_ticket_error(id, &found)?),
        }
    }

    /// The error for a source ID with several matches. Each is listed as `<repo>#<id>`, or
    /// by its ULID when the repo has more than one ticket with that ID.
    fn ambiguous_ticket_error(&self, id: &str, found: &[Ticket]) -> Result<ConductorError> {
        let mut labels = Vec::with_capacity(found.len());
        for t in found {
            let slug = self.repo_slug(t)?;
            let in_repo = found.iter().filter(|o| o.repo_id == t.repo_id).count();
            labels.push(if in_repo > 1 {
                format!("{} ({slug} {} #{id}: {})", t.id, t.source_type, t.title)
            } else {
                format!("{slug}#{id} ({})", t.title)
            });
        }
        Ok(ConductorError::InvalidInput(format!(
            "'{id}' matches {} tickets; use one of: {}",
            found.len(),
            labels.join(", ")
        )))
    }
}

/// Split a user-supplied ticket spec into its repo slug, if any, and the ticket ID:
/// `<slug>#<id>` names a repo; `#<id>`, `<id>` and a ULID don't.
pub fn split_ticket_spec(spec: &str) -> (Option<&str>, &str) {
    let spec = spec.trim();
    match spec.split_once('#') {
        Some((slug, id)) if !slug.trim().is_empty() => (Some(slug.trim()), id.trim()),
        _ => (None, spec.trim_start_matches('#').trim()),
    }
}

/// A ticket spec as looked up in the repo `repo_slug`: trimmed, without a leading `#`
/// or the repo's own `<slug>#`. Another repo's `<slug>#<n>` is returned whole, so it
/// matches no ticket of this one.
pub(crate) fn spec_in_repo<'a>(spec: &'a str, repo_slug: &str) -> &'a str {
    match split_ticket_spec(spec) {
        (Some(slug), _) if slug != repo_slug => spec.trim(),
        (_, id) => id,
    }
}

/// The error for a ticket spec that matches no ticket of the repo `repo_slug`.
pub fn no_ticket_in_repo_error(spec: &str, repo_slug: &str) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "no ticket {spec} in {repo_slug}; run `conductor tickets sync {repo_slug}`"
    ))
}

#[cfg(test)]
mod fmt_part_tests {
    use super::fmt_part;
    use crate::github_deps::PartHeader;

    #[test]
    fn part_label_shows_k_m_and_umbrella() {
        let h = PartHeader {
            umbrella_repo: None,
            umbrella: 3146,
            part: 2,
            of: 3,
        };
        assert_eq!(fmt_part(2, &h), "Part 2/3 of #3146");
        let h = PartHeader {
            umbrella_repo: Some(("o".into(), "r".into())),
            ..h
        };
        assert_eq!(fmt_part(2, &h), "Part 2/3 of o/r#3146");
    }
}
