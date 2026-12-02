//! Which tickets other tickets name as their umbrella (`Part k/M of #U`).

use std::collections::{BTreeSet, HashMap};

use rusqlite::Connection;

use super::syncer::find_repo_by_remote;
use super::Ticket;
use crate::db::query_collect;
use crate::error::Result;
use crate::repo::Repo;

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
    // Each distinct umbrella remote is resolved against the repos table once.
    let mut remote_repos: HashMap<(String, String), Option<String>> = HashMap::new();
    for (source_id, repo_id, slug, body) in rows {
        let (Some(h), _) = crate::github_deps::parse_body(&body) else {
            continue;
        };
        let umbrella_repo_id = match &h.umbrella_repo {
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
