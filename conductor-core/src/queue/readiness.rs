//! The readiness rule, shared by `conductor queue status` and the future runner.
//!
//! An item is ready when every ticket that blocks it (a `blocks` edge, from any repo) is
//! done: the blocker's own queue item is `merged`, or a PR that closes it merged into the
//! blocker's base branch, or the blocker is closed as completed. Anything else, including a
//! failed GitHub lookup, keeps the item waiting.

use std::cell::RefCell;
use std::collections::HashMap;

use rusqlite::{named_params, Connection, OptionalExtension};

use super::{list_items, set_state, QueueItem, QueueState};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};

/// The GitHub questions readiness asks. Behind a trait so tests answer from a fixture.
pub trait MergeLookup {
    /// The number of a PR merged into `base` in `repo` that closes issue `ticket_source_id`.
    fn merged_pr_into(
        &self,
        repo: &Repo,
        ticket_source_id: &str,
        base: &str,
    ) -> Result<Option<i64>>;

    /// Is issue `ticket_source_id` closed as completed (not "not planned")?
    fn closed_as_completed(&self, repo: &Repo, ticket_source_id: &str) -> Result<bool>;
}

/// [`MergeLookup`] backed by `gh`. Remembers each answer, so one `status` call asks `gh`
/// once per question; a failed call isn't remembered.
#[derive(Default)]
pub struct GhMergeLookup {
    merged: RefCell<HashMap<(String, String, String), Option<i64>>>,
    closed: RefCell<HashMap<(String, String), bool>>,
}

impl GhMergeLookup {
    pub fn new() -> Self {
        Self::default()
    }
}

fn owner_repo(repo: &Repo) -> Result<(String, String)> {
    crate::github::parse_github_remote(&repo.remote_url)
        .ok_or_else(|| ConductorError::InvalidInput(format!("{} has no GitHub remote", repo.slug)))
}

fn issue_number(source_id: &str) -> Result<i64> {
    source_id.parse().map_err(|_| {
        ConductorError::InvalidInput(format!("'{source_id}' is not a GitHub issue number"))
    })
}

impl MergeLookup for GhMergeLookup {
    fn merged_pr_into(
        &self,
        repo: &Repo,
        ticket_source_id: &str,
        base: &str,
    ) -> Result<Option<i64>> {
        let key = (
            repo.id.clone(),
            ticket_source_id.to_string(),
            base.to_string(),
        );
        if let Some(hit) = self.merged.borrow().get(&key) {
            return Ok(*hit);
        }
        let (owner, name) = owner_repo(repo)?;
        let found = crate::github::merged_pr_closing_issue(
            &owner,
            &name,
            issue_number(ticket_source_id)?,
            base,
        )?;
        self.merged.borrow_mut().insert(key, found);
        Ok(found)
    }

    fn closed_as_completed(&self, repo: &Repo, ticket_source_id: &str) -> Result<bool> {
        let key = (repo.id.clone(), ticket_source_id.to_string());
        if let Some(hit) = self.closed.borrow().get(&key) {
            return Ok(*hit);
        }
        let (owner, name) = owner_repo(repo)?;
        let closed = crate::github::issue_closed_as_completed(
            &owner,
            &name,
            issue_number(ticket_source_id)?,
        )?;
        self.closed.borrow_mut().insert(key, closed);
        Ok(closed)
    }
}

/// A blocker that isn't done yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingOn {
    pub ticket_id: String,
    pub repo_slug: String,
    pub source_id: String,
    pub title: String,
    /// The branch a PR for the blocker has to merge into.
    pub base_branch: String,
    /// `not_merged`, or `lookup_failed: <message>` when GitHub couldn't be asked.
    pub reason: String,
}

/// Whether an item can start, and what it waits on if not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Readiness {
    pub ready: bool,
    pub waiting_on: Vec<WaitingOn>,
}

/// A queue item with what it waits on, as `queue status` shows it.
#[derive(Debug, Clone)]
pub struct StatusEntry {
    pub item: QueueItem,
    pub waiting_on: Vec<WaitingOn>,
}

struct Blocker {
    id: String,
    repo_id: String,
    source_type: String,
    source_id: String,
    title: String,
    state: String,
}

/// The branch a blocker's PR must merge into: the blocker's own queue item's base, else the
/// dependent's base when they share a repo, else the blocker repo's default branch (a PR in
/// another repo can't merge into a branch of this one).
fn dependency_base(
    conn: &Connection,
    item: &QueueItem,
    blocker: &Blocker,
    blocker_repo: &Repo,
) -> Result<String> {
    let own: Option<String> = conn
        .query_row(
            "SELECT base_branch FROM queue_items WHERE ticket_id = :t AND state != 'cancelled'",
            named_params! { ":t": blocker.id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(match own {
        Some(base) => base,
        None if blocker.repo_id == item.repo_id => item.base_branch.clone(),
        None => blocker_repo.default_branch.clone(),
    })
}

/// Evaluate one item against its `blocks` dependencies. Reads the database and asks
/// `lookup`; writes nothing.
pub fn evaluate(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn MergeLookup,
) -> Result<Readiness> {
    let blockers = query_collect(
        conn,
        "SELECT t.id, t.repo_id, t.source_type, t.source_id, t.title, t.state \
         FROM ticket_dependencies d JOIN tickets t ON t.id = d.from_ticket_id \
         WHERE d.to_ticket_id = :t AND d.dep_type = 'blocks' \
         ORDER BY t.repo_id, t.source_id",
        named_params! { ":t": item.ticket_id },
        |r| {
            Ok(Blocker {
                id: r.get("id")?,
                repo_id: r.get("repo_id")?,
                source_type: r.get("source_type")?,
                source_id: r.get("source_id")?,
                title: r.get("title")?,
                state: r.get("state")?,
            })
        },
    )?;
    let repos = RepoManager::new(conn, config);
    let mut waiting_on = Vec::new();
    for blocker in &blockers {
        let own_state: Option<QueueState> = conn
            .query_row(
                "SELECT state FROM queue_items WHERE ticket_id = :t AND state != 'cancelled'",
                named_params! { ":t": blocker.id },
                |r| r.get(0),
            )
            .optional()?;
        if own_state == Some(QueueState::Merged) {
            continue;
        }
        let blocker_repo = repos.get_by_id(&blocker.repo_id)?;
        let base = dependency_base(conn, item, blocker, &blocker_repo)?;
        let reason = if blocker.source_type == "github" {
            match github_done(lookup, &blocker_repo, &blocker.source_id, &base) {
                Ok(true) => continue,
                Ok(false) => "not_merged".to_string(),
                Err(e) => format!("lookup_failed: {e}"),
            }
        } else if blocker.state == "closed" {
            // Jira, Vantage: no merge to look for, only the tracker's own state.
            continue;
        } else {
            "not_merged".to_string()
        };
        waiting_on.push(WaitingOn {
            ticket_id: blocker.id.clone(),
            repo_slug: blocker_repo.slug.clone(),
            source_id: blocker.source_id.clone(),
            title: blocker.title.clone(),
            base_branch: base,
            reason,
        });
    }
    Ok(Readiness {
        ready: waiting_on.is_empty(),
        waiting_on,
    })
}

fn github_done(lookup: &dyn MergeLookup, repo: &Repo, source_id: &str, base: &str) -> Result<bool> {
    if lookup.merged_pr_into(repo, source_id, base)?.is_some() {
        return Ok(true);
    }
    lookup.closed_as_completed(repo, source_id)
}

/// Evaluate every item and return them in queue order. For an item that is `pending` or
/// `ready`, the stored state follows the result (`pending` <-> `ready`); every other state
/// belongs to the runner and is left alone, with no lookups made for it.
pub fn refresh(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
) -> Result<Vec<StatusEntry>> {
    let mut out = Vec::new();
    for mut item in list_items(conn)? {
        let mut waiting_on = Vec::new();
        if matches!(item.state, QueueState::Pending | QueueState::Ready) {
            let readiness = evaluate(conn, config, &item, lookup)?;
            let want = if readiness.ready {
                QueueState::Ready
            } else {
                QueueState::Pending
            };
            if want != item.state {
                set_state(conn, &item.id, want, None)?;
                item.state = want;
            }
            waiting_on = readiness.waiting_on;
        }
        out.push(StatusEntry { item, waiting_on });
    }
    Ok(out)
}
