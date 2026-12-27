//! What a person is asked to answer, across conductor (#3926, part 4 of #3922).
//!
//! [`needs_you`] gathers every person request [`collect_waits`] gives (run gates outside the
//! queue, queue items, agent questions), oldest first, and adds to each what a client needs
//! to show it ([`RequestAbout`]): the repo, ticket, workflow, run and PR. `GET /api/needs-you`
//! returns it as is, and `conductor needs-you --json` prints the same JSON (#3927).
//!
//! It lives outside [`crate::waits`], which stays free of conductor types.

use std::collections::HashMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::agent::{AgentManager, FeedbackRequest};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::queue::watch::{current_mode, handling_in_mode, AgentHandling, WatchModeStatus};
use crate::queue::{self, QueueItemSource};
use crate::repo::RepoManager;
use crate::tickets::{Ticket, TicketSyncer};
use crate::waits::{
    collect_waits, try_collect_waits, AgentQuestionSource, GateSource, PersonRequest,
    PersonRequestKind, ResourceWait, Subject, Wait, WaitSource,
};
use crate::worktree::{Worktree, WorktreeManager};

/// Every open person request, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NeedsYou {
    /// Oldest `since` first; requests with the same `since` keep source order (run gates,
    /// queue items, agent questions). Claimed requests are included, with `request.claim` set.
    pub requests: Vec<NeedsYouEntry>,
}

/// One request, and what it is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NeedsYouEntry {
    /// The request, as the wait model gives it.
    pub request: PersonRequest,
    /// What the request is about, to show it without more lookups.
    pub about: RequestAbout,
    /// Whether an agent is handling it, and until when (#4473). A request in an agent's hands
    /// stays in the list; a person is told of it only once it is theirs.
    #[serde(default)]
    pub handling: AgentHandling,
}

impl NeedsYouEntry {
    /// `<repo>#<ticket>`, else the run that asks, else the subject's own id. The label the CLI
    /// and the TUI show for the request.
    pub fn subject_label(&self) -> String {
        if let (Some(repo), Some(ticket)) = (&self.about.repo, &self.about.ticket) {
            return format!("{repo}#{ticket}");
        }
        if let Some(run_id) = &self.about.run_id {
            return run_id.clone();
        }
        match &self.request.subject {
            Subject::QueueItem { id } | Subject::Run { id } | Subject::AgentRun { id } => {
                id.clone()
            }
            Subject::Branch { base, .. } => match &self.about.repo {
                Some(repo) => format!("{repo} {base}"),
                None => base.clone(),
            },
        }
    }
}

/// What answers a person request, for a client that acts on it.
#[derive(Debug, Clone)]
pub enum AnswerTarget {
    /// An open gate of a run: approve or reject it.
    Gate {
        run_id: String,
        step_id: String,
        gate_prompt: String,
        options: Vec<String>,
    },
    /// An agent run's pending question.
    Question(Box<FeedbackRequest>),
    /// A queue item: the command that answers it, when its plan recommends one.
    Queue { command: Option<String> },
    /// The gate or question was answered since the request was listed.
    Gone,
}

/// What answers `request`: the agent run's pending question, the open gate of the run that
/// asks (else the subject run), or a queue item's recommended command. A failed lookup is an
/// `Err`, never `Gone`, so a caller can tell a database error from an answered request.
pub fn answer_target(conn: &Connection, request: &PersonRequest) -> Result<AnswerTarget> {
    if request.kind == PersonRequestKind::Question {
        let agent_run = match (&request.asker, &request.subject) {
            (Some(Subject::AgentRun { id }), _) | (_, Subject::AgentRun { id }) => id,
            _ => return Ok(AnswerTarget::Gone),
        };
        return Ok(
            match AgentManager::new(conn).pending_feedback_for_run(agent_run)? {
                Some(fb) => AnswerTarget::Question(Box::new(fb)),
                None => AnswerTarget::Gone,
            },
        );
    }
    let gate_run = match (&request.asker, &request.subject) {
        (Some(Subject::Run { id }), _) | (None, Subject::Run { id }) => Some(id),
        _ => None,
    };
    if let Some(run_id) = gate_run {
        return Ok(match crate::workflow::find_waiting_gate(conn, run_id)? {
            Some(step) => AnswerTarget::Gate {
                run_id: run_id.clone(),
                options: step
                    .gate_options
                    .as_deref()
                    .map(crate::workflow::helpers::parse_gate_options)
                    .unwrap_or_default(),
                step_id: step.id,
                gate_prompt: step.gate_prompt.unwrap_or_default(),
            },
            None => AnswerTarget::Gone,
        });
    }
    match &request.subject {
        Subject::QueueItem { id } => Ok(AnswerTarget::Queue {
            command: queue::recommended_command(conn, id, &request.kind)?,
        }),
        Subject::Branch { repo_id, base } => Ok(AnswerTarget::Queue {
            command: branch_command(conn, repo_id, base),
        }),
        _ => Ok(AnswerTarget::Gone),
    }
}

/// What a request is about. `request.subject` holds only a type and an id, so this carries
/// what a client needs to show it. Every key is always present; one the server doesn't know
/// is `null`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RequestAbout {
    /// The repo's slug.
    pub repo: Option<String>,
    /// The ticket's number or key in its tracker.
    pub ticket: Option<String>,
    /// The ticket's title.
    pub title: Option<String>,
    /// The ticket's URL.
    pub url: Option<String>,
    /// The workflow of the run that asks: for a queue item at its merge gate,
    /// `verify-and-merge`.
    pub workflow: Option<String>,
    /// The run that asks: a queue item's gate run, else its merge run, else its ticket run; a
    /// run's root run. `null` for an agent run outside a workflow.
    pub run_id: Option<String>,
    /// The PR: a queue item's, or a run's `pr_number` input.
    pub pr_number: Option<u64>,
}

/// Every person request [`collect_waits`] gives, claimed ones included, each with what it is
/// about. Reads the database only. A lookup for `about` that fails is logged and leaves its
/// fields `null`, so one stale row can't fail the list.
pub fn needs_you(conn: &Connection, config: &Config) -> Result<NeedsYou> {
    needs_you_and_resources(conn, config).map(|(needs, _)| needs)
}

/// The kind of every request [`needs_you`] lists, in its order, without looking up what each is
/// about. Unlike [`needs_you`] it fails when any source fails, so a count is never too low.
pub fn open_request_kinds(conn: &Connection, config: &Config) -> Result<Vec<PersonRequestKind>> {
    Ok(gather(conn, config, try_collect_waits)?
        .into_iter()
        .filter_map(|(_, wait)| match wait {
            Wait::Person(request) => Some(request.kind),
            Wait::Resource(_) => None,
        })
        .collect())
}

/// [`collect_waits`] or [`try_collect_waits`].
type Collect = fn(&Connection, &[&dyn WaitSource]) -> Result<Vec<(Subject, Wait)>>;

/// The waits of every source a person's list is made of.
fn gather(conn: &Connection, config: &Config, collect: Collect) -> Result<Vec<(Subject, Wait)>> {
    let item_source = QueueItemSource::new(config);
    // This order is the tie-break order for requests with the same `since`.
    collect(
        conn,
        &[
            &GateSource,
            &item_source,
            &AgentQuestionSource,
            &queue::branch_suites::HoldSource,
        ],
    )
}

/// [`needs_you`], and the resource waits the same [`collect_waits`] gives, in its order. The
/// TUI's Needs you list shows them as one summary line (#3930).
pub fn needs_you_and_resources(
    conn: &Connection,
    config: &Config,
) -> Result<(NeedsYou, Vec<ResourceWait>)> {
    needs_you_and_resources_at(
        conn,
        config,
        chrono::Utc::now(),
        &crate::process_utils::pid_is_alive,
    )
}

/// [`needs_you`] with each request's handling at `now`, `alive` deciding whether a recorded
/// wait's process is alive.
pub fn needs_you_at(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<NeedsYou> {
    needs_you_and_resources_at(conn, config, now, alive).map(|(needs, _)| needs)
}

/// [`needs_you_and_resources`] at `now`, `alive` deciding whether a recorded wait's process is
/// alive.
pub fn needs_you_and_resources_at(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<(NeedsYou, Vec<ResourceWait>)> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    let waits = gather(conn, config, collect_waits)?;
    Ok(entries_of(conn, config, &mode, waits, now, alive))
}

/// [`needs_you_at`], but it fails when any source fails, so a request is never missing from it:
/// the `needs_you.done` notice reads a missing one as gone (#4473).
pub fn try_needs_you_at(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<NeedsYou> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    try_needs_you_in_mode(conn, config, &mode, now, alive)
}

/// [`try_needs_you_at`] with the watch mode `mode` in force at `now`, which the caller has read,
/// so the poll reads it once.
pub fn try_needs_you_in_mode(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<NeedsYou> {
    let waits = gather(conn, config, try_collect_waits)?;
    Ok(entries_of(conn, config, mode, waits, now, alive).0)
}

/// The person requests of `waits`, each with what it is about and its handling, and the resource
/// waits. A handling that can't be read is logged and gives the person's, so a request is never
/// hidden.
fn entries_of(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    waits: Vec<(Subject, Wait)>,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> (NeedsYou, Vec<ResourceWait>) {
    let (people, resources) = split_waits(waits);
    let handlings = handlings(conn, config, mode, &people, now, alive);
    let requests = people
        .into_iter()
        .zip(handlings)
        .map(|(request, handling)| NeedsYouEntry {
            about: about(conn, config, &request),
            request,
            handling,
        })
        .collect();
    (NeedsYou { requests }, resources)
}

/// The person requests and the resource waits of `waits`.
fn split_waits(waits: Vec<(Subject, Wait)>) -> (Vec<PersonRequest>, Vec<ResourceWait>) {
    let mut people = Vec::new();
    let mut resources = Vec::new();
    for (_, wait) in waits {
        match wait {
            Wait::Person(request) => people.push(request),
            Wait::Resource(resource) => resources.push(resource),
        }
    }
    (people, resources)
}

/// The handling of each of `requests`; fails when it can't be read.
fn try_handlings(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    requests: &[PersonRequest],
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Vec<AgentHandling>> {
    let refs: Vec<&PersonRequest> = requests.iter().collect();
    handling_in_mode(conn, config, mode, &refs, now, alive)
}

/// The handling of each of `requests`, or the person's for each when it can't be read.
fn handlings(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    requests: &[PersonRequest],
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Vec<AgentHandling> {
    match try_handlings(conn, config, mode, requests, now, alive) {
        Ok(handlings) => handlings,
        Err(e) => {
            tracing::warn!("reading whether an agent handles each request failed: {e}");
            vec![AgentHandling::default(); requests.len()]
        }
    }
}

/// The handling at `now` of each queue item that has a request, by the item's ID: what
/// `queue status --json` shows as `agent_handling` (#4473). Fails when a source fails.
pub fn agent_handling_by_item(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<std::collections::HashMap<String, AgentHandling>> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    let (requests, _) = split_waits(gather(conn, config, try_collect_waits)?);
    let handlings = try_handlings(
        conn,
        config,
        &mode,
        &requests,
        now,
        &crate::process_utils::pid_is_alive,
    )?;
    Ok(requests
        .iter()
        .zip(handlings)
        .filter_map(|(request, handling)| match &request.subject {
            Subject::QueueItem { id } => Some((id.clone(), handling)),
            _ => None,
        })
        .collect())
}

/// [`agent_handling_by_item`], or an empty map when a source fails (logged), so the items are
/// listed all the same.
pub fn agent_handling_by_item_or_empty(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
) -> std::collections::HashMap<String, AgentHandling> {
    agent_handling_by_item(conn, config, now).unwrap_or_else(|e| {
        tracing::warn!("reading whether an agent handles each item failed: {e}");
        Default::default()
    })
}

/// What `request` is about, from its subject.
fn about(conn: &Connection, config: &Config, request: &PersonRequest) -> RequestAbout {
    match &request.subject {
        Subject::QueueItem { id } => queue_item_about(conn, id, request.asker.as_ref()),
        Subject::Run { id } => run_about(conn, config, id),
        Subject::AgentRun { id } => agent_run_about(conn, config, id),
        Subject::Branch { repo_id, .. } => branch_about(conn, config, repo_id),
    }
}

/// A base branch's request is about its repo, and the run that failed last (#4491).
fn branch_about(conn: &Connection, config: &Config, repo_id: &str) -> RequestAbout {
    let repo = found(
        "repo",
        repo_id,
        RepoManager::new(conn, config).get_by_id(repo_id).map(Some),
    );
    RequestAbout {
        repo: repo.map(|r| r.slug),
        workflow: Some(queue::branch_suites::WORKFLOW.to_string()),
        ..RequestAbout::default()
    }
}

/// The command that answers a held base branch: run its suites again after a fix. `None` when
/// the repo isn't registered any more; a failed lookup is logged.
fn branch_command(conn: &Connection, repo_id: &str, base: &str) -> Option<String> {
    match queue::branch_suites::repo_of(conn, repo_id) {
        Ok(found) => found.map(|(slug, _)| queue::branch_suites::retry_command(&slug, base, true)),
        Err(e) => {
            tracing::warn!("looking up repo {repo_id} for its answer command failed: {e}");
            None
        }
    }
}

/// Whether `e` says only that the row isn't there.
fn is_not_found(e: &ConductorError) -> bool {
    matches!(
        e,
        ConductorError::RepoNotFound { .. }
            | ConductorError::WorktreeNotFound { .. }
            | ConductorError::TicketNotFound { .. }
            | ConductorError::AgentRunNotFound { .. }
            | ConductorError::WorkflowRunNotFound { .. }
    )
}

/// A lookup's row, or `None` when it isn't there or the lookup failed. A failure other than
/// not-found is logged.
fn found<T>(what: &str, id: &str, result: Result<Option<T>>) -> Option<T> {
    match result {
        Ok(row) => row,
        Err(e) if is_not_found(&e) => None,
        Err(e) => {
            tracing::warn!("looking up {what} {id} failed: {e}");
            None
        }
    }
}

/// `s`, or `None` when it is empty.
fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

fn workflow_name(conn: &Connection, run_id: &str) -> Option<String> {
    found(
        "workflow run",
        run_id,
        crate::workflow::get_workflow_run(conn, run_id),
    )
    .map(|run| run.workflow_name.clone())
}

/// A queue item's request is about its ticket, and the run that asks: the gate's run (the
/// `asker`), else its merge run, else its ticket run.
pub(crate) fn queue_item_about(
    conn: &Connection,
    item_id: &str,
    asker: Option<&Subject>,
) -> RequestAbout {
    let Some(item) = found("queue item", item_id, queue::find_item(conn, item_id)) else {
        return RequestAbout::default();
    };
    let run_id = match asker {
        Some(Subject::Run { id }) => Some(id.clone()),
        _ => item.merge_run_id.clone().or(item.workflow_run_id.clone()),
    };
    let workflow = run_id
        .as_deref()
        .and_then(|id| workflow_name(conn, id))
        .or_else(|| non_empty(item.workflow.clone()));
    RequestAbout {
        repo: non_empty(item.repo_slug),
        ticket: non_empty(item.ticket_source_id),
        title: non_empty(item.ticket_title),
        url: non_empty(item.ticket_url),
        workflow,
        run_id,
        pr_number: item.pr_number.and_then(|n| u64::try_from(n).ok()),
    }
}

/// A run's request is about the run, its ticket (the run's, else its worktree's) and its repo.
pub(crate) fn run_about(conn: &Connection, config: &Config, run_id: &str) -> RequestAbout {
    let run = found(
        "workflow run",
        run_id,
        crate::workflow::get_workflow_run(conn, run_id),
    );
    let mut about = RequestAbout {
        run_id: Some(run_id.to_string()),
        ..RequestAbout::default()
    };
    let Some(run) = run else {
        return about;
    };
    about.workflow = non_empty(run.workflow_name.clone());
    about.pr_number = run
        .inputs
        .get("pr_number")
        .and_then(|n| n.trim().parse::<u64>().ok());
    fill_place(
        conn,
        config,
        &mut about,
        run.worktree_id.as_deref(),
        run.ticket_id.as_deref(),
        run.repo_id.as_deref(),
    );
    about
}

/// [`run_about`] for each of `run_ids`, read in one query: the same ticket (the run's, else its
/// worktree's) and repo (the run's, else the worktree's, else the ticket's). `config` is
/// [`run_about`]'s, which reads no setting. A query that fails is logged and leaves the fields
/// `null`, as [`run_about`] does for a run it can't read.
pub(crate) fn runs_about(
    conn: &Connection,
    _config: &Config,
    run_ids: &[&str],
) -> HashMap<String, RequestAbout> {
    let mut found: HashMap<String, RequestAbout> = run_ids
        .iter()
        .map(|id| {
            let about = RequestAbout {
                run_id: Some(id.to_string()),
                ..RequestAbout::default()
            };
            (id.to_string(), about)
        })
        .collect();
    if found.is_empty() {
        return found;
    }
    if let Err(e) = read_runs_about(conn, &mut found) {
        tracing::warn!("looking up {} workflow runs failed: {e}", found.len());
        for (id, about) in found.iter_mut() {
            *about = RequestAbout {
                run_id: Some(id.clone()),
                ..RequestAbout::default()
            };
        }
    }
    found
}

/// Fill `found`, keyed by run id, from the runs, their worktrees, tickets and repos.
fn read_runs_about(
    conn: &Connection,
    found: &mut HashMap<String, RequestAbout>,
) -> rusqlite::Result<()> {
    let ids: Vec<&str> = found.keys().map(String::as_str).collect();
    let ids = serde_json::json!(ids).to_string();
    let mut stmt = conn.prepare_cached(
        "SELECT r.id, r.workflow_name, r.inputs, t.id, t.source_id, t.title, t.url, p.slug
         FROM json_each(:ids) j
         CROSS JOIN workflow_runs r ON r.id = j.value
         LEFT JOIN worktrees w ON w.id = r.worktree_id
         LEFT JOIN tickets t ON t.id = COALESCE(r.ticket_id, w.ticket_id)
         LEFT JOIN repos p ON p.id = COALESCE(r.repo_id, w.repo_id, t.repo_id)",
    )?;
    let rows = stmt.query_map(rusqlite::named_params! { ":ids": ids }, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
        ))
    })?;
    for row in rows {
        let (id, workflow, inputs, ticket_id, source_id, title, url, slug) = row?;
        let Some(about) = found.get_mut(&id) else {
            continue;
        };
        about.workflow = non_empty(workflow);
        let inputs: HashMap<String, String> = inputs
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        about.pr_number = inputs
            .get("pr_number")
            .and_then(|n| n.trim().parse::<u64>().ok());
        about.repo = slug;
        if ticket_id.is_some() {
            about.ticket = source_id.and_then(non_empty);
            about.title = title.and_then(non_empty);
            about.url = url.and_then(non_empty);
        }
    }
    Ok(())
}

/// An agent run's request is about its worktree's ticket and its repo.
fn agent_run_about(conn: &Connection, config: &Config, agent_run_id: &str) -> RequestAbout {
    let mut about = RequestAbout::default();
    let Some(run) = found(
        "agent run",
        agent_run_id,
        AgentManager::new(conn).get_run(agent_run_id),
    ) else {
        return about;
    };
    fill_place(
        conn,
        config,
        &mut about,
        run.worktree_id.as_deref(),
        None,
        run.repo_id.as_deref(),
    );
    about
}

/// Fill `repo`, `ticket`, `title` and `url` from a worktree, ticket and repo, any of them
/// unknown. The ticket is `ticket_id`, else the worktree's; the repo is `repo_id`, else the
/// worktree's, else the ticket's.
fn fill_place(
    conn: &Connection,
    config: &Config,
    about: &mut RequestAbout,
    worktree_id: Option<&str>,
    ticket_id: Option<&str>,
    repo_id: Option<&str>,
) {
    let worktree: Option<Worktree> = worktree_id.and_then(|id| {
        found(
            "worktree",
            id,
            WorktreeManager::new(conn, config).get_by_id(id).map(Some),
        )
    });
    let ticket_id = ticket_id
        .map(str::to_string)
        .or_else(|| worktree.as_ref().and_then(|w| w.ticket_id.clone()));
    let ticket: Option<Ticket> = ticket_id.as_deref().and_then(|id| {
        found(
            "ticket",
            id,
            TicketSyncer::new(conn).get_by_id(id).map(Some),
        )
    });
    let repo_id = repo_id
        .map(str::to_string)
        .or_else(|| worktree.as_ref().map(|w| w.repo_id.clone()))
        .or_else(|| ticket.as_ref().map(|t| t.repo_id.clone()));
    if let Some(id) = repo_id.as_deref() {
        about.repo = found(
            "repo",
            id,
            RepoManager::new(conn, config).get_by_id(id).map(Some),
        )
        .map(|r| r.slug);
    }
    if let Some(t) = ticket {
        about.ticket = non_empty(t.source_id);
        about.title = non_empty(t.title);
        about.url = non_empty(t.url);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::queue::ParkedFrom;
    use crate::test_helpers::{insert_test_agent_run, make_ticket, setup_db};
    use crate::waits::test_support::{gate, run};
    use crate::waits::{ActionKind, PersonRequestKind, RequestAction, RequestGate};

    /// Ticket `n` of repo `r1`, with a URL. Returns its id.
    fn ticket(conn: &Connection, n: &str) -> String {
        let syncer = TicketSyncer::new(conn);
        syncer
            .upsert_tickets("r1", &[make_ticket(n, &format!("ticket {n}"))])
            .unwrap();
        let t = syncer.get_by_source_id("r1", n).unwrap();
        conn.execute(
            "UPDATE tickets SET url = ?2 WHERE id = ?1",
            [&t.id, &format!("https://github.com/o/r/issues/{n}")],
        )
        .unwrap();
        t.id
    }

    /// Queue ticket `n` on repo `r1`; returns the item's id.
    fn queue(conn: &Connection, config: &Config, n: &str) -> String {
        let t = TicketSyncer::new(conn).get_by_source_id("r1", n).unwrap();
        let repo = queue::find_repo(conn, config, "test-repo").unwrap();
        queue::add_items(conn, &repo, &[t], "main", "ticket-to-pr").unwrap();
        queue::resolve_item(conn, &format!("test-repo#{n}"))
            .unwrap()
            .id
    }

    /// An agent run on `worktree` with a pending question asked at `at`.
    fn question(conn: &Connection, agent_run_id: &str, worktree: &str, at: &str) {
        insert_test_agent_run(conn, agent_run_id, worktree);
        let id = AgentManager::new(conn)
            .request_feedback(agent_run_id, "Which base?", None)
            .unwrap()
            .id;
        conn.execute(
            "UPDATE feedback_requests SET created_at = ?2 WHERE id = ?1",
            [&id, at],
        )
        .unwrap();
    }

    fn request(subject: Subject, asker: Option<Subject>) -> PersonRequest {
        PersonRequest::new(
            PersonRequestKind::Gate,
            subject,
            asker,
            "2026-12-16T10:00:00Z".into(),
            vec![RequestAction {
                action: ActionKind::Approve,
                does: "d".into(),
            }],
            None,
        )
    }

    /// A gate on a hand-started run (10:00), a failed queue item (11:00), an agent question
    /// (12:00), and a pending item that waits on the stopped runner (a resource wait).
    fn seeded() -> (Connection, Config) {
        let conn = setup_db();
        let config = Config::default();
        let t7 = ticket(&conn, "7");
        ticket(&conn, "8");
        ticket(&conn, "9");
        conn.execute("UPDATE worktrees SET ticket_id = ?1 WHERE id = 'w1'", [&t7])
            .unwrap();

        // The gate's run is on worktree w1, which has ticket 7; the run itself has no ticket
        // or repo.
        run(&conn, "g1", "my-flow", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET worktree_id = 'w1' WHERE id = 'g1'",
            [],
        )
        .unwrap();
        crate::workflow::set_workflow_run_inputs(
            &conn,
            "g1",
            &HashMap::from([("pr_number".to_string(), "42".to_string())]),
        )
        .unwrap();
        gate(&conn, "g1-gate", "g1", "human_approval", "waiting");

        let failed = queue(&conn, &config, "8");
        run(&conn, "qrun", "ticket-to-pr", "failed", None);
        queue::park_item(&conn, &failed, "boom", ParkedFrom::Run, None, None, None).unwrap();
        let at = "2026-12-16T11:00:00Z".parse().unwrap();
        queue::edit_item_at(&conn, &failed, at, |item| {
            item.workflow_run_id = Some("qrun".into());
            item.pr_number = Some(12);
        })
        .unwrap();
        queue(&conn, &config, "9");

        question(&conn, "a1", "w1", "2026-12-16T12:00:00Z");
        (conn, config)
    }

    /// What many runs are about, read in one query, is what each is about read on its own, for
    /// each way a run names its worktree, ticket and repo, or names one that is gone.
    #[test]
    fn what_many_runs_are_about_is_what_each_is_about() {
        let conn = setup_db();
        let config = Config::default();
        let t1 = ticket(&conn, "41");
        crate::test_helpers::insert_test_repo(&conn, "r2", "beta", "/tmp/beta");
        let syncer = TicketSyncer::new(&conn);
        syncer
            .upsert_tickets("r2", &[make_ticket("7", "beta ticket")])
            .unwrap();
        let t2 = syncer.get_by_source_id("r2", "7").unwrap().id;
        crate::test_helpers::insert_test_worktree(&conn, "w2", "r2", "feat-7", "/tmp/ws/feat-7");
        conn.execute("UPDATE worktrees SET ticket_id = ?1 WHERE id = 'w2'", [&t2])
            .unwrap();
        let t1 = t1.as_str();
        type Case<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);
        let cases: [Case; 10] = [
            ("bare", None, None, None),
            ("worktree", Some("w1"), None, None),
            ("worktree-ticket", Some("w2"), None, None),
            ("ticket", None, Some(t1), None),
            ("ticket-over-worktree", Some("w2"), Some(t1), None),
            ("repo", None, None, Some("r2")),
            ("repo-gone", Some("w1"), Some(t1), Some("gone")),
            ("ticket-gone", None, Some("no-ticket"), None),
            ("worktree-gone", Some("no-worktree"), None, None),
            ("repo-over-worktree", Some("w1"), None, Some("r2")),
        ];
        for (id, worktree, ticket, repo) in cases {
            run(&conn, id, "ticket-to-pr", "running", None);
            conn.execute(
                "UPDATE workflow_runs SET worktree_id = ?2, ticket_id = ?3, repo_id = ?4 \
                 WHERE id = ?1",
                rusqlite::params![id, worktree, ticket, repo],
            )
            .unwrap();
        }
        conn.execute_batch(
            "UPDATE workflow_runs SET inputs = '{\"pr_number\":\"12\"}' WHERE id = 'repo';
             UPDATE workflow_runs SET inputs = 'not json' WHERE id = 'ticket';
             UPDATE workflow_runs SET workflow_name = '' WHERE id = 'bare';",
        )
        .unwrap();
        let mut ids: Vec<&str> = cases.iter().map(|case| case.0).collect();
        ids.push("missing");
        let many = runs_about(&conn, &config, &ids);
        assert_eq!(many.len(), ids.len());
        for id in &ids {
            assert_eq!(many[*id], run_about(&conn, &config, id), "{id}");
        }
        assert_eq!(many["repo"].pr_number, Some(12));
        assert_eq!(many["worktree-ticket"].repo.as_deref(), Some("beta"));
        assert_eq!(many["worktree-ticket"].ticket.as_deref(), Some("7"));
        assert_eq!(many["ticket-over-worktree"].ticket.as_deref(), Some("41"));
        assert_eq!(many["repo-gone"].repo, None);
        assert_eq!(many["missing"].run_id.as_deref(), Some("missing"));
        assert!(runs_about(&conn, &config, &[]).is_empty());
    }

    #[test]
    fn lists_the_person_requests_collect_waits_gives_in_its_order() {
        let (conn, config) = seeded();
        let got = needs_you(&conn, &config).unwrap();

        let item_source = QueueItemSource::new(&config);
        let waits =
            collect_waits(&conn, &[&GateSource, &item_source, &AgentQuestionSource]).unwrap();
        assert!(
            waits.iter().any(|(_, w)| matches!(w, Wait::Resource(_))),
            "the fixture has a resource wait: {waits:?}"
        );
        let people: Vec<PersonRequest> = waits
            .into_iter()
            .filter_map(|(_, w)| match w {
                Wait::Person(r) => Some(r),
                Wait::Resource(_) => None,
            })
            .collect();
        let requests: Vec<PersonRequest> = got.requests.iter().map(|e| e.request.clone()).collect();
        assert_eq!(requests, people);
        let kinds: Vec<_> = requests.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, ["gate", "failed", "question"]);

        let gate = &got.requests[0].about;
        assert_eq!(
            *gate,
            RequestAbout {
                repo: Some("test-repo".into()),
                ticket: Some("7".into()),
                title: Some("ticket 7".into()),
                url: Some("https://github.com/o/r/issues/7".into()),
                workflow: Some("my-flow".into()),
                run_id: Some("g1".into()),
                pr_number: Some(42),
            }
        );
        let failed = &got.requests[1].about;
        assert_eq!(
            *failed,
            RequestAbout {
                repo: Some("test-repo".into()),
                ticket: Some("8".into()),
                title: Some("ticket 8".into()),
                url: Some("https://github.com/o/r/issues/8".into()),
                workflow: Some("ticket-to-pr".into()),
                run_id: Some("qrun".into()),
                pr_number: Some(12),
            }
        );
        let asked = &got.requests[2].about;
        assert_eq!(
            *asked,
            RequestAbout {
                repo: Some("test-repo".into()),
                ticket: Some("7".into()),
                title: Some("ticket 7".into()),
                url: Some("https://github.com/o/r/issues/7".into()),
                workflow: None,
                run_id: None,
                pr_number: None,
            }
        );
    }

    /// A gate in a child run, of a run outside the queue and of a queue item: the request gives
    /// the child's ID, although `about.run_id` can be the root's (#4002).
    #[test]
    fn a_gates_request_names_the_run_and_step_to_answer() {
        let conn = setup_db();
        let config = Config::default();
        for (root, child, step) in [("r1", "c1", "s1"), ("r2", "c2", "s2")] {
            run(&conn, root, "ticket-to-pr", "waiting", None);
            run(&conn, child, "iterate-pr", "waiting", Some(root));
            gate(&conn, step, child, "human_approval", "waiting");
        }
        ticket(&conn, "7");
        let item = queue(&conn, &config, "7");
        queue::edit_item(&conn, &item, |item| {
            item.state = queue::QueueState::Gated;
            item.workflow_run_id = Some("r2".into());
        })
        .unwrap();

        let got = needs_you(&conn, &config).unwrap().requests;
        let gates: Vec<_> = got
            .iter()
            .map(|e| (e.request.subject.clone(), e.request.gate.clone().unwrap()))
            .collect();
        let gate = |run_id: &str, step_id: &str| RequestGate {
            run_id: run_id.into(),
            step_id: step_id.into(),
        };
        assert_eq!(
            gates,
            [
                (Subject::Run { id: "r1".into() }, gate("c1", "s1")),
                (Subject::QueueItem { id: item }, gate("c2", "s2")),
            ]
        );
    }

    #[test]
    fn open_request_kinds_are_the_kinds_needs_you_lists() {
        let (conn, config) = seeded();
        let listed: Vec<_> = needs_you(&conn, &config)
            .unwrap()
            .requests
            .into_iter()
            .map(|e| e.request.kind)
            .collect();
        assert_eq!(listed.len(), 3);
        assert_eq!(open_request_kinds(&conn, &config).unwrap(), listed);
        // A source that can't be read is an error, not a shorter list.
        conn.execute_batch("DROP TABLE feedback_requests").unwrap();
        assert!(open_request_kinds(&conn, &config).is_err());
    }

    #[test]
    fn resource_waits_come_beside_the_requests() {
        let (conn, config) = seeded();
        let (needs, resources) = needs_you_and_resources(&conn, &config).unwrap();
        assert_eq!(needs, needs_you(&conn, &config).unwrap());
        // Ticket 9 is pending with no runner: it waits on a resource, not a person.
        assert!(!resources.is_empty(), "{resources:?}");
        let item = queue::resolve_item(&conn, "test-repo#9").unwrap().id;
        assert!(
            !needs
                .requests
                .iter()
                .any(|e| e.request.subject == Subject::QueueItem { id: item.clone() }),
            "{needs:?}"
        );
    }

    #[test]
    fn every_about_key_is_serialized() {
        let (conn, config) = seeded();
        let v = serde_json::to_value(needs_you(&conn, &config).unwrap()).unwrap();
        let about = v["requests"][2]["about"].as_object().unwrap();
        let mut keys: Vec<_> = about.keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "pr_number",
                "repo",
                "run_id",
                "ticket",
                "title",
                "url",
                "workflow"
            ]
        );
        assert_eq!(about["run_id"], serde_json::Value::Null);
        assert_eq!(v["requests"][0]["request"]["kind"], "gate");
    }

    #[test]
    fn a_refused_run_started_by_hand_needs_nobody() {
        // A verify recipe's refusal (#4077) stops the run; only a queue item asks a person.
        let conn = setup_db();
        crate::test_helpers::insert_test_wf_run(
            &conn,
            "r1",
            "verify-and-merge",
            "stopped",
            Some("refused: QA merges release PRs"),
        );
        let run = crate::workflow::get_workflow_run(&conn, "r1")
            .unwrap()
            .unwrap();
        assert!(run.refused.is_some());
        let got = needs_you(&conn, &Config::default()).unwrap();
        assert!(got.requests.is_empty(), "{got:?}");
    }

    #[test]
    fn an_empty_database_needs_nobody() {
        let conn = setup_db();
        let got = needs_you(&conn, &Config::default()).unwrap();
        assert!(got.requests.is_empty());
        assert_eq!(
            serde_json::to_value(got).unwrap(),
            serde_json::json!({"requests": []})
        );
    }

    #[test]
    fn a_queue_items_request_is_about_the_run_that_asks() {
        let (conn, config) = seeded();
        let item = queue::resolve_item(&conn, "test-repo#8").unwrap().id;
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        queue::set_merge_run(&conn, &item, Some("m1")).unwrap();
        let subject = || Subject::QueueItem { id: item.clone() };

        // The gate's run asks.
        let got = about(
            &conn,
            &config,
            &request(subject(), Some(Subject::Run { id: "qrun".into() })),
        );
        assert_eq!(got.run_id.as_deref(), Some("qrun"));
        assert_eq!(got.workflow.as_deref(), Some("ticket-to-pr"));

        // No gate: the merge run, before the ticket run.
        let got = about(&conn, &config, &request(subject(), None));
        assert_eq!(got.run_id.as_deref(), Some("m1"));
        assert_eq!(got.workflow.as_deref(), Some("verify-and-merge"));
        assert_eq!(got.ticket.as_deref(), Some("8"));

        // A run that isn't there falls back to the item's workflow.
        queue::set_merge_run(&conn, &item, Some("gone")).unwrap();
        let got = about(&conn, &config, &request(subject(), None));
        assert_eq!(got.run_id.as_deref(), Some("gone"));
        assert_eq!(got.workflow.as_deref(), Some("ticket-to-pr"));
    }

    #[test]
    fn subject_label_falls_back_to_the_run_then_the_subject_id() {
        let entry = |subject: Subject, about: RequestAbout| NeedsYouEntry {
            request: request(subject, None),
            about,
            handling: Default::default(),
        };
        let ticketed = entry(
            Subject::Run { id: "r1".into() },
            RequestAbout {
                repo: Some("conductor-ai".into()),
                ticket: Some("7".into()),
                run_id: Some("run-9".into()),
                ..RequestAbout::default()
            },
        );
        assert_eq!(ticketed.subject_label(), "conductor-ai#7");
        let run = entry(
            Subject::Run { id: "r1".into() },
            RequestAbout {
                run_id: Some("run-9".into()),
                ..RequestAbout::default()
            },
        );
        assert_eq!(run.subject_label(), "run-9");
        let bare = entry(
            Subject::AgentRun { id: "a1".into() },
            RequestAbout::default(),
        );
        assert_eq!(bare.subject_label(), "a1");
    }

    #[test]
    fn answer_target_is_gone_for_an_unknown_gate_and_an_err_for_a_failed_lookup() {
        let (conn, _config) = seeded();
        let missing = request(Subject::Run { id: "nope".into() }, None);
        assert!(matches!(
            answer_target(&conn, &missing).unwrap(),
            AnswerTarget::Gone
        ));
        let gate = request(Subject::Run { id: "g1".into() }, None);
        assert!(matches!(
            answer_target(&conn, &gate).unwrap(),
            AnswerTarget::Gate { .. }
        ));
        // A broken database is an error, not an answered request.
        conn.execute_batch("DROP TABLE workflow_run_steps").unwrap();
        assert!(answer_target(&conn, &gate).is_err());
    }

    #[test]
    fn missing_rows_leave_their_fields_null() {
        let conn = setup_db();
        let config = Config::default();
        // An unknown queue item, run and agent run.
        let item = Subject::QueueItem { id: "nope".into() };
        assert_eq!(
            about(&conn, &config, &request(item, None)),
            RequestAbout::default()
        );
        let run_subject = Subject::Run { id: "nope".into() };
        assert_eq!(
            about(&conn, &config, &request(run_subject, None)),
            RequestAbout {
                run_id: Some("nope".into()),
                ..RequestAbout::default()
            }
        );
        let agent = Subject::AgentRun { id: "nope".into() };
        assert_eq!(
            about(&conn, &config, &request(agent, None)),
            RequestAbout::default()
        );

        // A run whose worktree is gone and that has no ticket: only the run is known.
        run(&conn, "r-gone", "my-flow", "waiting", None);
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "UPDATE workflow_runs SET worktree_id = 'missing-wt', \
             inputs = '{\"pr_number\": \"not a number\"}' WHERE id = 'r-gone'",
            [],
        )
        .unwrap();
        let got = about(
            &conn,
            &config,
            &request(
                Subject::Run {
                    id: "r-gone".into(),
                },
                None,
            ),
        );
        assert_eq!(
            got,
            RequestAbout {
                workflow: Some("my-flow".into()),
                run_id: Some("r-gone".into()),
                ..RequestAbout::default()
            }
        );

        // An agent run on a worktree with no ticket: the worktree's repo only.
        insert_test_agent_run(&conn, "a-bare", "w1");
        let got = about(
            &conn,
            &config,
            &request(
                Subject::AgentRun {
                    id: "a-bare".into(),
                },
                None,
            ),
        );
        assert_eq!(
            got,
            RequestAbout {
                repo: Some("test-repo".into()),
                ..RequestAbout::default()
            }
        );
    }
}
