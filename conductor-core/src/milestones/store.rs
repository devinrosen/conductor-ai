//! All SQL on the milestone tables (migration 114).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::{MilestoneIssueState, MilestoneLabel, ReleasedMilestone};
use crate::db::{group_by_key, immediate, query_collect};
use crate::error::{ConductorError, Result};

/// What the milestones need of a registered repo.
pub(super) struct RepoRow {
    pub(super) id: String,
    pub(super) slug: String,
    pub(super) remote_url: String,
}

/// The `milestone_syncs` row of a repo, all `None` when it has none.
#[derive(Debug, Default)]
pub(super) struct SyncRow {
    pub(super) github_repo: Option<String>,
    pub(super) synced_at: Option<String>,
    pub(super) attempted_at: Option<String>,
    pub(super) requested_at: Option<String>,
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredMilestone {
    pub(super) number: u64,
    pub(super) title: String,
    pub(super) description: Option<String>,
    pub(super) url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredTicket {
    pub(super) number: u64,
    pub(super) milestone_number: u64,
    pub(super) title: String,
    pub(super) body: String,
    pub(super) url: String,
    pub(super) state: MilestoneIssueState,
    pub(super) labels: Vec<MilestoneLabel>,
    pub(super) umbrella: bool,
    pub(super) part_of: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredBlocker {
    pub(super) ticket_number: u64,
    pub(super) reference: String,
    pub(super) github_repo: Option<String>,
    pub(super) number: Option<u64>,
    pub(super) title: Option<String>,
    pub(super) state: MilestoneIssueState,
    pub(super) milestone: Option<String>,
    pub(super) error: Option<String>,
}

/// Everything one sync of a repo finds: the milestones and the tickets by number, and the blockers
/// by ticket and then in the ticket's order.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Contents {
    pub(super) milestones: Vec<StoredMilestone>,
    pub(super) tickets: Vec<StoredTicket>,
    pub(super) blockers: Vec<StoredBlocker>,
}

/// The registered repos, by slug.
pub(super) fn repos(conn: &Connection) -> Result<Vec<RepoRow>> {
    query_collect(
        conn,
        "SELECT id, slug, remote_url FROM repos ORDER BY slug",
        [],
        |row| {
            Ok(RepoRow {
                id: row.get("id")?,
                slug: row.get("slug")?,
                remote_url: row.get("remote_url")?,
            })
        },
    )
}

pub(super) fn sync_row(conn: &Connection, repo_id: &str) -> Result<SyncRow> {
    let row = conn
        .prepare_cached(
            "SELECT github_repo, synced_at, attempted_at, requested_at, error \
             FROM milestone_syncs WHERE repo_id = :repo_id",
        )?
        .query_row(named_params! { ":repo_id": repo_id }, sync_of)
        .optional()?;
    Ok(row.unwrap_or_default())
}

/// The `milestone_syncs` row of every repo that has one, by repo ID: [`sync_row`] of them all
/// with one query.
pub(super) fn sync_rows(conn: &Connection) -> Result<HashMap<String, SyncRow>> {
    let rows: Vec<(String, SyncRow)> = query_collect(
        conn,
        "SELECT repo_id, github_repo, synced_at, attempted_at, requested_at, error \
         FROM milestone_syncs",
        [],
        |row| Ok((row.get("repo_id")?, sync_of(row)?)),
    )?;
    Ok(rows.into_iter().collect())
}

fn sync_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncRow> {
    Ok(SyncRow {
        github_repo: row.get("github_repo")?,
        synced_at: row.get("synced_at")?,
        attempted_at: row.get("attempted_at")?,
        requested_at: row.get("requested_at")?,
        error: row.get("error")?,
    })
}

/// Whose body `contents` reads. Any other ticket has an empty one.
#[derive(Clone, Copy)]
pub(super) enum Bodies {
    All,
    Of(u64),
}

/// The stored milestones, tickets and blockers of a repo. `None` reads no bodies at all.
pub(super) fn contents(
    conn: &Connection,
    repo_id: &str,
    bodies: Option<Bodies>,
) -> Result<Contents> {
    let (all, only) = match bodies {
        Some(Bodies::All) => (true, None),
        Some(Bodies::Of(number)) => (false, Some(number)),
        None => (false, None),
    };
    let milestones = query_collect(
        conn,
        "SELECT number, title, description, url FROM milestones \
         WHERE repo_id = :repo_id ORDER BY number",
        named_params! { ":repo_id": repo_id },
        milestone_of,
    )?;
    let tickets = query_collect(
        conn,
        "SELECT number, milestone_number, title, url, state, labels, umbrella, part_of, \
                CASE WHEN :all OR number = :only THEN body ELSE '' END AS body \
         FROM milestone_tickets WHERE repo_id = :repo_id ORDER BY number",
        named_params! { ":repo_id": repo_id, ":all": all, ":only": only },
        ticket_of,
    )?;
    let blockers = query_collect(
        conn,
        "SELECT ticket_number, reference, github_repo, number, title, state, milestone, error \
         FROM milestone_ticket_blockers WHERE repo_id = :repo_id ORDER BY ticket_number, position",
        named_params! { ":repo_id": repo_id },
        blocker_of,
    )?;
    Ok(Contents {
        milestones,
        tickets,
        blockers,
    })
}

/// The stored milestones, tickets and blockers of every repo, by repo ID: [`contents`] of each
/// repo with no bodies (`None`), with three queries for them all. A repo with nothing stored has
/// no entry.
pub(super) fn all_contents(conn: &Connection) -> Result<HashMap<String, Contents>> {
    let milestones: Vec<(String, StoredMilestone)> = query_collect(
        conn,
        "SELECT repo_id, number, title, description, url FROM milestones \
         ORDER BY repo_id, number",
        [],
        |row| Ok((row.get("repo_id")?, milestone_of(row)?)),
    )?;
    let tickets: Vec<(String, StoredTicket)> = query_collect(
        conn,
        "SELECT repo_id, number, milestone_number, title, url, state, labels, umbrella, part_of, \
                '' AS body \
         FROM milestone_tickets ORDER BY repo_id, number",
        [],
        |row| Ok((row.get("repo_id")?, ticket_of(row)?)),
    )?;
    let blockers: Vec<(String, StoredBlocker)> = query_collect(
        conn,
        "SELECT repo_id, ticket_number, reference, github_repo, number, title, state, milestone, \
                error \
         FROM milestone_ticket_blockers ORDER BY repo_id, ticket_number, position",
        [],
        |row| Ok((row.get("repo_id")?, blocker_of(row)?)),
    )?;
    let repo_ids: HashSet<&String> = milestones
        .iter()
        .map(|(id, _)| id)
        .chain(tickets.iter().map(|(id, _)| id))
        .chain(blockers.iter().map(|(id, _)| id))
        .collect();
    let repo_ids: Vec<String> = repo_ids.into_iter().cloned().collect();
    let mut milestones = group_by_key(milestones);
    let mut tickets = group_by_key(tickets);
    let mut blockers = group_by_key(blockers);
    Ok(repo_ids
        .into_iter()
        .map(|repo_id| {
            let contents = Contents {
                milestones: milestones.remove(&repo_id).unwrap_or_default(),
                tickets: tickets.remove(&repo_id).unwrap_or_default(),
                blockers: blockers.remove(&repo_id).unwrap_or_default(),
            };
            (repo_id, contents)
        })
        .collect())
}

fn milestone_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMilestone> {
    Ok(StoredMilestone {
        number: row.get("number")?,
        title: row.get("title")?,
        description: row.get("description")?,
        url: row.get("url")?,
    })
}

fn ticket_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredTicket> {
    let labels: String = row.get("labels")?;
    Ok(StoredTicket {
        number: row.get("number")?,
        milestone_number: row.get("milestone_number")?,
        title: row.get("title")?,
        body: row.get("body")?,
        url: row.get("url")?,
        state: row.get("state")?,
        labels: serde_json::from_str(&labels).unwrap_or_default(),
        umbrella: row.get("umbrella")?,
        part_of: row.get("part_of")?,
    })
}

fn blocker_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredBlocker> {
    Ok(StoredBlocker {
        ticket_number: row.get("ticket_number")?,
        reference: row.get("reference")?,
        github_repo: row.get("github_repo")?,
        number: row.get("number")?,
        title: row.get("title")?,
        state: row.get("state")?,
        milestone: row.get("milestone")?,
        error: row.get("error")?,
    })
}

/// Conductor's IDs of the repo's stored tickets, by number. One that the ticket sync never saw has
/// none.
pub(super) fn ticket_ids(conn: &Connection, repo_id: &str) -> Result<HashMap<u64, String>> {
    let ids: Vec<(u64, String)> = query_collect(
        conn,
        "SELECT m.number, t.id FROM milestone_tickets m \
         JOIN tickets t ON t.repo_id = m.repo_id AND t.source_type = 'github' \
             AND t.source_id = CAST(m.number AS TEXT) \
         WHERE m.repo_id = :repo_id",
        named_params! { ":repo_id": repo_id },
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(ids.into_iter().collect())
}

/// Conductor's IDs of the stored tickets of every repo, by repo ID and number: [`ticket_ids`] of
/// each repo with one query.
pub(super) fn all_ticket_ids(conn: &Connection) -> Result<HashMap<String, HashMap<u64, String>>> {
    let ids: Vec<(String, u64, String)> = query_collect(
        conn,
        "SELECT m.repo_id, m.number, t.id FROM milestone_tickets m \
         JOIN tickets t ON t.repo_id = m.repo_id AND t.source_type = 'github' \
             AND t.source_id = CAST(m.number AS TEXT)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(group_by_key(
        ids.into_iter()
            .map(|(repo_id, number, id)| (repo_id, (number, id))),
    )
    .into_iter()
    .map(|(repo_id, ids)| (repo_id, ids.into_iter().collect()))
    .collect())
}

/// `(repo ID, number, part_of)` of every stored ticket that is a part of an umbrella.
pub(super) fn parts(conn: &Connection) -> Result<Vec<(String, u64, String)>> {
    query_collect(
        conn,
        "SELECT repo_id, number, part_of FROM milestone_tickets WHERE part_of IS NOT NULL",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

/// The stored (open) milestone of each `(repo ID, title)` of `pairs` that has one, by that pair,
/// with the repo's slug: one query for them all. A pair without one has no entry.
pub(super) fn open_milestones_titled(
    conn: &Connection,
    pairs: &[(&str, &str)],
) -> Result<HashMap<(String, String), ReleasedMilestone>> {
    let rows: Vec<(String, ReleasedMilestone)> = query_collect(
        conn,
        "SELECT m.repo_id, r.slug, m.number, m.title \
         FROM json_each(:pairs) p \
         CROSS JOIN milestones m ON m.repo_id = json_extract(p.value, '$[0]') \
             AND m.title = json_extract(p.value, '$[1]') \
         CROSS JOIN repos r ON r.id = m.repo_id",
        named_params! { ":pairs": serde_json::json!(pairs).to_string() },
        |row| {
            Ok((
                row.get(0)?,
                ReleasedMilestone {
                    repo: row.get(1)?,
                    number: row.get(2)?,
                    title: row.get(3)?,
                },
            ))
        },
    )?;
    Ok(rows
        .into_iter()
        .map(|(repo_id, m)| ((repo_id, m.title.clone()), m))
        .collect())
}

/// A time that `milestone_syncs` records. Its column is interpolated into the SQL, so it is one of
/// these and never text.
#[derive(Clone, Copy)]
enum SyncTime {
    Requested,
    Attempted,
}

impl SyncTime {
    fn column(self) -> &'static str {
        match self {
            SyncTime::Requested => "requested_at",
            SyncTime::Attempted => "attempted_at",
        }
    }
}

fn set_time(conn: &Connection, repo_id: &str, time: SyncTime, now: DateTime<Utc>) -> Result<()> {
    let column = time.column();
    conn.execute(
        &format!(
            "INSERT INTO milestone_syncs (repo_id, {column}) VALUES (:repo_id, :now) \
             ON CONFLICT (repo_id) DO UPDATE SET {column} = excluded.{column}"
        ),
        named_params! { ":repo_id": repo_id, ":now": now.to_rfc3339() },
    )?;
    Ok(())
}

/// Record that somebody asked for a sync at `now`.
pub(super) fn request(conn: &Connection, repo_id: &str, now: DateTime<Utc>) -> Result<()> {
    set_time(conn, repo_id, SyncTime::Requested, now)
}

/// Record that a sync starts at `now`.
pub(super) fn start(conn: &Connection, repo_id: &str, now: DateTime<Utc>) -> Result<()> {
    set_time(conn, repo_id, SyncTime::Attempted, now)
}

/// Record that the sync failed, and keep what is stored. `true` when the error is a new one.
pub(super) fn fail(conn: &Connection, repo_id: &str, error: &str) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE milestone_syncs SET error = :error \
         WHERE repo_id = :repo_id AND error IS NOT :error",
        named_params! { ":repo_id": repo_id, ":error": error },
    )?;
    Ok(changed > 0)
}

/// Store what the sync that started at `now` found, and drop the error of the one before. `true`
/// when the contents or the error changed, or this is the repo's first sync that worked.
pub(super) fn save(
    conn: &Connection,
    repo_id: &str,
    github_repo: &str,
    found: &Contents,
    now: DateTime<Utc>,
) -> Result<bool> {
    let tx = immediate(conn)?;
    let before = sync_row(&tx, repo_id)?;
    let differs = contents(&tx, repo_id, Some(Bodies::All))? != *found;
    if differs {
        replace(&tx, repo_id, found)?;
    }
    tx.execute(
        "UPDATE milestone_syncs SET github_repo = :github_repo, synced_at = :now, error = NULL \
         WHERE repo_id = :repo_id",
        named_params! {
            ":repo_id": repo_id,
            ":github_repo": github_repo,
            ":now": now.to_rfc3339(),
        },
    )?;
    tx.commit()?;
    Ok(differs || before.error.is_some() || before.synced_at.is_none())
}

fn replace(conn: &Connection, repo_id: &str, found: &Contents) -> Result<()> {
    for table in [
        "milestones",
        "milestone_tickets",
        "milestone_ticket_blockers",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE repo_id = :repo_id"),
            named_params! { ":repo_id": repo_id },
        )?;
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO milestones (repo_id, number, title, description, url) \
         VALUES (:repo_id, :number, :title, :description, :url)",
    )?;
    for m in &found.milestones {
        insert.execute(named_params! {
            ":repo_id": repo_id,
            ":number": m.number,
            ":title": m.title,
            ":description": m.description,
            ":url": m.url,
        })?;
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO milestone_tickets \
         (repo_id, number, milestone_number, title, body, url, state, labels, umbrella, part_of) \
         VALUES (:repo_id, :number, :milestone_number, :title, :body, :url, :state, :labels, \
                 :umbrella, :part_of)",
    )?;
    for t in &found.tickets {
        let labels = serde_json::to_string(&t.labels)
            .map_err(|e| ConductorError::TicketSync(format!("labels of #{}: {e}", t.number)))?;
        insert.execute(named_params! {
            ":repo_id": repo_id,
            ":number": t.number,
            ":milestone_number": t.milestone_number,
            ":title": t.title,
            ":body": t.body,
            ":url": t.url,
            ":state": t.state,
            ":labels": labels,
            ":umbrella": t.umbrella,
            ":part_of": t.part_of,
        })?;
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO milestone_ticket_blockers \
         (repo_id, ticket_number, reference, position, github_repo, number, title, state, \
          milestone, error) \
         VALUES (:repo_id, :ticket_number, :reference, :position, :github_repo, :number, :title, \
                 :state, :milestone, :error)",
    )?;
    // The place in the whole list also orders those of one ticket.
    for (position, b) in found.blockers.iter().enumerate() {
        insert.execute(named_params! {
            ":repo_id": repo_id,
            ":ticket_number": b.ticket_number,
            ":reference": b.reference,
            ":position": position,
            ":github_repo": b.github_repo,
            ":number": b.number,
            ":title": b.title,
            ":state": b.state,
            ":milestone": b.milestone,
            ":error": b.error,
        })?;
    }
    Ok(())
}
