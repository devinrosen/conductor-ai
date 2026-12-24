//! Which tickets other tickets name as their umbrella (`Part k/M of #U`).

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::Connection;

use super::syncer::find_repo_by_remote;
use super::Ticket;
use crate::db::query_collect;
use crate::error::Result;
use crate::repo::Repo;

/// A synced GitHub ticket with a `Part k/M of #U` header.
struct Part {
    repo_id: String,
    slug: String,
    source_id: String,
    umbrella: u64,
}

/// The parts among the synced tickets, open and closed ones of every repo, whose umbrella is in
/// the repo `umbrella_repo_id`. One that names itself is left out.
fn parts_of_repo(conn: &Connection, umbrella_repo_id: &str) -> Result<Vec<Part>> {
    let rows: Vec<(String, String, String, String)> = query_collect(
        conn,
        "SELECT t.source_id, t.repo_id, r.slug, t.body FROM tickets t \
         JOIN repos r ON r.id = t.repo_id \
         WHERE t.source_type = 'github' AND t.body LIKE '%Part %/%#%'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let mut parts = Vec::new();
    // Each distinct umbrella remote is resolved against the repos table once.
    let mut remote_repos: HashMap<(String, String), Option<String>> = HashMap::new();
    for (source_id, repo_id, slug, body) in rows {
        let (Some(h), _) = crate::github_deps::parse_body(&body) else {
            continue;
        };
        let named_repo_id = match &h.umbrella_repo {
            None => repo_id.clone(),
            Some((o, n)) => {
                let key = (o.to_ascii_lowercase(), n.to_ascii_lowercase());
                if !remote_repos.contains_key(&key) {
                    let id = find_repo_by_remote(conn, o, n)?;
                    remote_repos.insert(key.clone(), id);
                }
                match &remote_repos[&key] {
                    Some(id) => id.clone(),
                    None => continue,
                }
            }
        };
        let names_itself = repo_id == named_repo_id && source_id == h.umbrella.to_string();
        if named_repo_id == umbrella_repo_id && !names_itself {
            parts.push(Part {
                repo_id,
                slug,
                source_id,
                umbrella: h.umbrella,
            });
        }
    }
    Ok(parts)
}

/// The numbers of the issues in the repo `repo_id` that a synced ticket names as its umbrella.
/// The issues themselves needn't be synced.
pub(crate) fn umbrella_numbers(conn: &Connection, repo_id: &str) -> Result<HashSet<u64>> {
    let parts = parts_of_repo(conn, repo_id)?;
    Ok(parts.into_iter().map(|part| part.umbrella).collect())
}

/// For each of `tickets` (all GitHub tickets in `repo`) that another ticket names as its
/// umbrella in a `Part k/M of #U` header, the labels of those parts: `#N` in the same repo,
/// `slug#N` in another. Reads the tickets table, open and closed tickets of every repo, so it
/// needs no `gh` call. Keyed by ticket id.
pub fn umbrella_parts(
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
    // umbrella ticket id -> (other repo?, part number, label)
    let mut found: HashMap<String, BTreeSet<(bool, u64, String)>> = HashMap::new();
    for part in parts_of_repo(conn, &repo.id)? {
        let Some(umbrella) = candidates.get(part.umbrella.to_string().as_str()) else {
            continue;
        };
        let Part {
            slug, source_id, ..
        } = &part;
        let other = part.repo_id != repo.id;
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
