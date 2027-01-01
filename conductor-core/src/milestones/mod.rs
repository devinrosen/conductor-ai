//! The open milestones of the registered GitHub repos, with their tickets and what blocks them
//! (#4323).
//!
//! [`sync_repo`] fetches those of one repo from GitHub and stores them. [`list_milestones`] and
//! [`milestone_ticket`] read what is stored and never ask GitHub. The API server decides with
//! [`repos_to_sync`] when to sync. The queue asks for a sync with [`request_sync`] when it merges
//! an item, and a person's or agent's full ticket sync (`conductor tickets sync` and the MCP tool
//! `conductor_sync_tickets`) asks with [`request_sync_if_github`].
//!
//! [`plan()`] orders the stored open milestones by the `After:` lines of their descriptions and
//! says what each waits for (#4581), for `conductor plan` and the MCP tool `conductor_plan`.
//!
//! This is only for display. What the queue holds and starts comes from `ticket_dependencies` and
//! the unresolved blockers, which the ticket sync writes ([`crate::tickets`]).

mod fetch;
mod plan;
mod store;
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_support;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::github::{parse_github_remote, run_gh_graphql_within};
use crate::github_app::{resolve_named_app_token, TokenResolution};
use crate::github_deps::RepoRef;
use crate::issue_source::{IssueSource, IssueSourceManager};
use crate::ticket_source::TicketSource;
pub use plan::{
    parse_after_lines, parse_milestone_address, plan, AfterLine, MilestoneRef, Plan, PlanState,
    PlanWarning, PlannedMilestone, RepoPlan, TicketCount, WaitsFor,
};
use store::{Contents, RepoRow, StoredBlocker, StoredTicket, SyncRow};

/// A repo's data is synced again when a request finds it older than this.
const MAX_AGE: TimeDelta = TimeDelta::minutes(5);

/// The least time between a failed sync and the next one that a request starts.
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(1);

/// The longest one `gh` call may take. A repo has one sync at a time, so a `gh` that hangs would
/// otherwise block all later ones.
const QUERY_LIMIT: Duration = Duration::from_secs(60);

/// The state of an issue in a milestone, or of one that blocks it.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneIssueState {
    Open,
    /// Closed as completed.
    Done,
    /// Closed for any other reason, such as not planned or duplicate.
    NotPlanned,
    /// Only of a blocker: it couldn't be read. The blocker's `error` says why.
    Unknown,
}

impl MilestoneIssueState {
    const ALL: [MilestoneIssueState; 4] = [
        MilestoneIssueState::Open,
        MilestoneIssueState::Done,
        MilestoneIssueState::NotPlanned,
        MilestoneIssueState::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MilestoneIssueState::Open => "open",
            MilestoneIssueState::Done => "done",
            MilestoneIssueState::NotPlanned => "not_planned",
            MilestoneIssueState::Unknown => "unknown",
        }
    }
}

impl fmt::Display for MilestoneIssueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MilestoneIssueState {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        MilestoneIssueState::ALL
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| format!("unknown state of a milestone's issue: {s}"))
    }
}

crate::impl_sql_enum!(MilestoneIssueState);

/// The open milestones of every GitHub repo.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneList {
    /// The registered repos whose tickets come from GitHub, by slug.
    pub repos: Vec<RepoMilestones>,
}

/// The open milestones of one repo, as of its last sync.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMilestones {
    /// The repo's slug.
    pub repo: String,
    /// When the last sync that worked started (ISO 8601). `null` before the first one.
    pub synced_at: Option<String>,
    /// Why the last sync failed. The milestones are then those of the sync at `synced_at`.
    pub error: Option<String>,
    /// By number.
    pub milestones: Vec<OpenMilestone>,
}

/// An open milestone.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenMilestone {
    pub number: u64,
    pub title: String,
    pub description: Option<String>,
    /// Its page on GitHub.
    pub url: String,
    /// True when this server's queue has merged a ticket of the milestone, or has an item for one
    /// that has started: it is `merged` or has a run recorded, in any state, failed and cancelled
    /// ones included. The ready check's run doesn't count. False when no item of its tickets has
    /// started here, and once those items are cleared.
    pub worked_here: bool,
    /// Its issues, open and closed, by number. Pull requests aren't listed.
    pub tickets: Vec<MilestoneTicket>,
}

/// The milestone that a `release` run releases (#4716).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedMilestone {
    /// The slug of the run's repo.
    pub repo: String,
    pub number: u64,
    /// The release's version.
    pub title: String,
}

/// An issue in an open milestone.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneTicket {
    /// Conductor's ID of the ticket, by which it is found in `/api/queue`. `null` when the ticket
    /// sync hasn't seen the issue.
    pub ticket_id: Option<String>,
    pub number: u64,
    pub title: String,
    /// Its page on GitHub.
    pub url: String,
    pub labels: Vec<MilestoneLabel>,
    /// `open`, `done` or `not_planned`, never `unknown`.
    pub state: MilestoneIssueState,
    /// Another issue names it in a `Part k/M of #U` header, or it has the `umbrella` label.
    pub umbrella: bool,
    /// What blocks it, open and closed: GitHub's "blocked by" list, then the issues that its body
    /// names after `Depends on` or `Blocked by`.
    pub blockers: Vec<MilestoneBlocker>,
}

/// A label of an issue.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneLabel {
    pub name: String,
    /// Six hex digits, without a `#`.
    pub color: Option<String>,
}

/// An issue that blocks another. One that couldn't be read is listed with what is known of it.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneBlocker {
    /// The slug of its repo, or `owner/name` when the repo isn't registered. `null` when nothing
    /// says which issue it is.
    pub repo: Option<String>,
    /// `null` when nothing says which issue it is.
    pub number: Option<u64>,
    /// What names it: `owner/name#N` in lowercase, `part k` (of the ticket's umbrella) when no
    /// issue is that part, or `unreadable link` for entries of GitHub's list that this account
    /// can't read. No two blockers of a ticket have the same one.
    pub reference: String,
    pub title: Option<String>,
    pub state: MilestoneIssueState,
    /// The title of its milestone, if it has one.
    pub milestone: Option<String>,
    /// Why the state is `unknown`.
    pub error: Option<String>,
}

/// One ticket of an open milestone, with its body.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneTicketDetail {
    /// The repo's slug.
    pub repo: String,
    /// The title of its milestone.
    pub milestone: String,
    /// The issue's text, in markdown.
    pub body: String,
    #[serde(flatten)]
    pub ticket: MilestoneTicket,
}

/// The stored open milestones of every GitHub repo. A repo that was never synced is listed without
/// any.
pub fn list_milestones(conn: &Connection) -> Result<MilestoneList> {
    // Before the read transaction: the queue's stores open transactions of their own.
    let in_milestones: HashSet<String> = store::all_ticket_ids(conn)?
        .into_values()
        .flat_map(|ids| ids.into_values())
        .collect();
    let started = crate::queue::store::started_tickets(conn, &in_milestones)?;
    // One read transaction, so that the answer doesn't mix the data of two syncs.
    let tx = conn.unchecked_transaction()?;
    let known = KnownRepos::read(&tx)?;
    let repos = read_milestones(&tx, &known, &started)?;
    let repos = repos
        .into_iter()
        .map(|(_, milestones)| milestones)
        .collect();
    Ok(MilestoneList { repos })
}

/// The stored open milestones of each repo of `known` whose tickets come from GitHub, by slug,
/// with the repo. `conn` is the read transaction that `known` was read in. `started` holds
/// `(repo ID, ticket number)` of the tickets whose queue item has started, for `worked_here`.
fn read_milestones<'k>(
    conn: &Connection,
    known: &'k KnownRepos,
    started: &HashSet<(String, u64)>,
) -> Result<Vec<(&'k KnownRepo, RepoMilestones)>> {
    // One query for each kind of row, for every repo (#4497).
    let mut contents = store::all_contents(conn)?;
    let mut ids = store::all_ticket_ids(conn)?;
    Ok(known
        .repos
        .iter()
        .filter(|repo| repo.source.is_some())
        .map(|repo| {
            let contents = contents.remove(&repo.row.id).unwrap_or_default();
            let ids = ids.remove(&repo.row.id).unwrap_or_default();
            (repo, known.milestones_of(repo, contents, &ids, started))
        })
        .collect())
}

/// The open milestone of each `(repo ID, title)` of `pairs` that has one, by that pair, for the
/// `releases_milestone` of runs (#4716). One query for any number of pairs, and none for none.
pub(crate) fn released_milestones(
    conn: &Connection,
    pairs: &[(&str, &str)],
) -> Result<HashMap<(String, String), ReleasedMilestone>> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    store::open_milestones_titled(conn, pairs)
}

/// The stored ticket `number` of the repo with the slug `repo`. An error when no repo has the slug,
/// or no open milestone of it has the ticket.
pub fn milestone_ticket(
    conn: &Connection,
    repo: &str,
    number: u64,
) -> Result<MilestoneTicketDetail> {
    let tx = conn.unchecked_transaction()?;
    let known = KnownRepos::read(&tx)?;
    let row = known
        .repos
        .iter()
        .find(|known| known.row.slug == repo)
        .ok_or_else(|| ConductorError::RepoNotFound {
            slug: repo.to_string(),
        })?;
    let not_found = || ConductorError::TicketNotFound {
        id: format!("{repo}#{number} in an open milestone"),
    };
    if row.source.is_none() {
        return Err(not_found());
    }
    let mut contents = store::contents(&tx, &row.row.id, Some(store::Bodies::Of(number)))?;
    let at = contents.tickets.iter().position(|t| t.number == number);
    let mut stored = contents.tickets.swap_remove(at.ok_or_else(not_found)?);
    let milestone = contents
        .milestones
        .into_iter()
        .find(|m| m.number == stored.milestone_number)
        .ok_or_else(not_found)?;
    contents.blockers.retain(|b| b.ticket_number == number);
    let body = std::mem::take(&mut stored.body);
    let ids = store::ticket_ids(&tx, &row.row.id)?;
    Ok(MilestoneTicketDetail {
        repo: repo.to_string(),
        milestone: milestone.title,
        body,
        ticket: known.ticket(row, stored, contents.blockers, &ids),
    })
}

/// A registered repo with what the milestones need of it.
struct KnownRepo {
    row: RepoRow,
    /// The GitHub repo its tickets come from. `None` when they don't come from GitHub, and an
    /// error when its issue source can't be read.
    source: Option<Result<RepoRef>>,
    sync: SyncRow,
}

impl KnownRepo {
    /// Every `owner/name` the repo is known by. The first is GitHub's own at the last sync.
    fn names(&self) -> impl Iterator<Item = String> + '_ {
        let source = self.source.as_ref().and_then(|source| source.as_ref().ok());
        let source = source.map(|(owner, name)| format!("{owner}/{name}"));
        let remote = parse_github_remote(&self.row.remote_url);
        let remote = remote.map(|(owner, name)| format!("{owner}/{name}"));
        let synced = self.sync.github_repo.clone();
        synced.into_iter().chain(source).chain(remote)
    }

    fn has_name(&self, name: &str) -> bool {
        self.names().any(|own| own.eq_ignore_ascii_case(name))
    }
}

/// Every registered repo, and which issues a stored ticket names as its umbrella.
struct KnownRepos {
    repos: Vec<KnownRepo>,
    /// `(repo ID, number)` of each umbrella that a stored ticket names.
    umbrellas: HashSet<(String, u64)>,
}

impl KnownRepos {
    /// The same number of queries for any number of repos.
    fn read(conn: &Connection) -> Result<Self> {
        let mut sources = IssueSourceManager::new(conn).list_all()?;
        let mut syncs = store::sync_rows(conn)?;
        let mut repos = Vec::new();
        for row in store::repos(conn)? {
            let own = sources.remove(&row.id).unwrap_or_default();
            repos.push(KnownRepo {
                source: github_source(&row, &own),
                sync: syncs.remove(&row.id).unwrap_or_default(),
                row,
            });
        }
        let mut known = KnownRepos {
            repos,
            umbrellas: HashSet::new(),
        };
        for (repo_id, number, part_of) in store::parts(conn)? {
            let Some((name, umbrella)) = part_of.rsplit_once('#') else {
                continue;
            };
            let part_repo = known.repos.iter().find(|repo| repo.row.id == repo_id);
            let (Some(part_repo), Ok(umbrella)) = (part_repo, umbrella.parse::<u64>()) else {
                continue;
            };
            let Some(repo) = known.find(part_repo, name) else {
                continue;
            };
            let id = repo.row.id.clone();
            if (id.as_str(), umbrella) != (repo_id.as_str(), number) {
                known.umbrellas.insert((id, umbrella));
            }
        }
        Ok(known)
    }

    /// The registered repo that `name` (`owner/name`) means in a ticket of `from`: `from` itself
    /// first, should two registered repos have the same name on GitHub.
    fn find<'a>(&'a self, from: &'a KnownRepo, name: &str) -> Option<&'a KnownRepo> {
        std::iter::once(from)
            .chain(&self.repos)
            .find(|repo| repo.has_name(name))
    }

    /// The milestones of `repo`, from its stored `contents` and the IDs of its tickets. `started`
    /// is as [`read_milestones`] has it.
    fn milestones_of(
        &self,
        repo: &KnownRepo,
        contents: Contents,
        ids: &HashMap<u64, String>,
        started: &HashSet<(String, u64)>,
    ) -> RepoMilestones {
        let Contents {
            milestones,
            tickets,
            blockers,
        } = contents;
        let mut blockers_of: HashMap<u64, Vec<StoredBlocker>> = HashMap::new();
        for blocker in blockers {
            blockers_of
                .entry(blocker.ticket_number)
                .or_default()
                .push(blocker);
        }
        let mut tickets_of: HashMap<u64, Vec<MilestoneTicket>> = HashMap::new();
        let mut worked: HashSet<u64> = HashSet::new();
        for ticket in tickets {
            if started.contains(&(repo.row.id.clone(), ticket.number)) {
                worked.insert(ticket.milestone_number);
            }
            let blockers = blockers_of.remove(&ticket.number).unwrap_or_default();
            tickets_of
                .entry(ticket.milestone_number)
                .or_default()
                .push(self.ticket(repo, ticket, blockers, ids));
        }
        RepoMilestones {
            repo: repo.row.slug.clone(),
            synced_at: repo.sync.synced_at.clone(),
            error: repo.sync.error.clone(),
            milestones: milestones
                .into_iter()
                .map(|m| OpenMilestone {
                    tickets: tickets_of.remove(&m.number).unwrap_or_default(),
                    worked_here: worked.contains(&m.number),
                    number: m.number,
                    title: m.title,
                    description: m.description,
                    url: m.url,
                })
                .collect(),
        }
    }

    fn ticket(
        &self,
        repo: &KnownRepo,
        ticket: StoredTicket,
        blockers: Vec<StoredBlocker>,
        ids: &HashMap<u64, String>,
    ) -> MilestoneTicket {
        let named = self
            .umbrellas
            .contains(&(repo.row.id.clone(), ticket.number));
        MilestoneTicket {
            ticket_id: ids.get(&ticket.number).cloned(),
            number: ticket.number,
            title: ticket.title,
            url: ticket.url,
            labels: ticket.labels,
            state: ticket.state,
            umbrella: ticket.umbrella || named,
            blockers: blockers
                .into_iter()
                .map(|blocker| MilestoneBlocker {
                    repo: blocker.github_repo.map(|name| {
                        let registered = self.find(repo, &name);
                        registered.map_or(name, |repo| repo.row.slug.clone())
                    }),
                    number: blocker.number,
                    reference: blocker.reference,
                    title: blocker.title,
                    state: blocker.state,
                    milestone: blocker.milestone,
                    error: blocker.error,
                })
                .collect(),
        }
    }
}

/// The GitHub repo that the tickets of `repo` come from, by the rule of the ticket sync: its
/// `github` issue source, or its remote when it has no issue source at all. `sources` are the
/// repo's issue sources.
fn github_source(repo: &RepoRow, sources: &[IssueSource]) -> Option<Result<RepoRef>> {
    if sources.is_empty() {
        return parse_github_remote(&repo.remote_url).map(Ok);
    }
    let source = sources.iter().find(|s| s.source_type == "github")?;
    match TicketSource::from_issue_source(source) {
        Ok(TicketSource::GitHub(config)) => Some(Ok((config.owner, config.repo))),
        Ok(TicketSource::Jira(_)) => None,
        Err(e) => Some(Err(e)),
    }
}

/// [`github_source`] of the one repo, read from the database.
fn github_source_of(conn: &Connection, repo: &RepoRow) -> Result<Option<Result<RepoRef>>> {
    let sources = IssueSourceManager::new(conn).list(&repo.id)?;
    Ok(github_source(repo, &sources))
}

/// Why a repo is to be synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncReason {
    /// Its data is older than 5 minutes. After a failure, the next sync waits a minute.
    Stale,
    /// [`request_sync`] asked for it after its last sync started.
    Requested,
}

/// The IDs of the GitHub repos to sync for `reason` at `now`.
pub fn repos_to_sync(
    conn: &Connection,
    reason: SyncReason,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let mut syncs = store::sync_rows(conn)?;
    let mut sources = IssueSourceManager::new(conn).list_all()?;
    let mut due = Vec::new();
    for repo in store::repos(conn)? {
        let sync = syncs.remove(&repo.id).unwrap_or_default();
        let own = sources.remove(&repo.id).unwrap_or_default();
        if sync.is_due(reason, now) && github_source(&repo, &own).is_some() {
            due.push(repo.id);
        }
    }
    Ok(due)
}

impl SyncRow {
    fn is_due(&self, reason: SyncReason, now: DateTime<Utc>) -> bool {
        let attempted = parse_time(&self.attempted_at);
        match reason {
            SyncReason::Stale => {
                let passed = |since: Option<DateTime<Utc>>, limit: TimeDelta| {
                    since.is_none_or(|since| now - since >= limit)
                };
                passed(parse_time(&self.synced_at), MAX_AGE) && passed(attempted, RETRY_AFTER)
            }
            // `None` is before any time.
            SyncReason::Requested => parse_time(&self.requested_at) > attempted,
        }
    }
}

fn parse_time(time: &Option<String>) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(time.as_deref()?).ok()?;
    Some(time.to_utc())
}

/// Ask the API server to sync the repo soon, although its data is fresh. It may be another
/// process, and one that starts later still does it.
pub fn request_sync(conn: &Connection, repo_id: &str) -> Result<()> {
    store::request(conn, repo_id, Utc::now())
}

/// [`request_sync`] when the repo's tickets come from GitHub, by the rule of [`repos_to_sync`]:
/// `true` when it asked. A repo that isn't registered, or whose tickets come from elsewhere, gets
/// no request.
///
/// A person's or agent's full ticket sync calls this, so that a milestone closed by a release
/// leaves the apps within seconds. The background ticket syncs of the API server, the TUI and the
/// queue don't: they run often, and would undo [`MAX_AGE`].
pub fn request_sync_if_github(conn: &Connection, repo_id: &str) -> Result<bool> {
    let repo = store::repos(conn)?.into_iter().find(|r| r.id == repo_id);
    let Some(repo) = repo else {
        return Ok(false);
    };
    if github_source_of(conn, &repo)?.is_none() {
        return Ok(false);
    }
    request_sync(conn, repo_id)?;
    Ok(true)
}

/// Fetch the open milestones of a repo from GitHub and store them. `true` when a client should
/// fetch them again: they, or the repo's error, changed, or this was its first sync that worked.
///
/// A sync that fails isn't an error here: it keeps the stored milestones and records why. One sync
/// of a repo may run at a time, which is the caller's to ensure.
pub fn sync_repo(conn: &Connection, config: &Config, repo_id: &str) -> Result<bool> {
    let mut token: Option<TokenResolution> = None;
    sync_repo_with(conn, repo_id, Utc::now(), &mut |owner, query| {
        let token = token.get_or_insert_with(|| {
            resolve_named_app_token(config, None, owner, "github-issues-sync")
        });
        run_gh_graphql_within(query, token.token(), QUERY_LIMIT)
    })
}

/// [`sync_repo`] at `now`, with `run` to ask GitHub: it gets the repo's owner and the query.
fn sync_repo_with(
    conn: &Connection,
    repo_id: &str,
    now: DateTime<Utc>,
    run: &mut dyn FnMut(&str, &str) -> Result<Value>,
) -> Result<bool> {
    let repo = store::repos(conn)?.into_iter().find(|r| r.id == repo_id);
    let Some(repo) = repo else {
        return Ok(false);
    };
    let Some(source) = github_source_of(conn, &repo)? else {
        return Ok(false);
    };
    store::start(conn, repo_id, now)?;
    let synced = source.and_then(|(owner, name)| {
        let mut run = |query: &str| run(&owner, query);
        let (github_repo, contents) = fetch::fetch(conn, repo_id, &owner, &name, &mut run)?;
        store::save(conn, repo_id, &github_repo, &contents, now)
    });
    synced.or_else(|e| {
        let message = e.into_lookup_message();
        tracing::warn!("repo {}: milestone sync failed: {message}", repo.slug);
        let line = message.lines().map(str::trim).find(|l| !l.is_empty());
        store::fail(conn, repo_id, line.unwrap_or("the sync failed"))
    })
}
