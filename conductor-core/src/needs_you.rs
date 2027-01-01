//! What a person is asked to answer, across conductor (#3926, part 4 of #3922).
//!
//! [`needs_you`] gathers every person request [`collect_waits`] gives (run gates, script waits
//! and failed runs outside the queue, queue items, agent questions, held branches), oldest
//! first, and adds to each what a client needs to show it ([`RequestAbout`]): the repo, ticket,
//! workflow, run and PR, and why the run failed. `GET /api/needs-you` returns it as is,
//! and `conductor needs-you --json` prints the same JSON (#3927).
//!
//! It lives outside [`crate::waits`], which stays free of conductor types.

use std::cell::RefCell;
use std::collections::HashMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::agent::{AgentManager, AgentRun, FeedbackRequest};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::queue::store::Row;
use crate::queue::watch::{
    current_mode, handling_with_items, AgentHandling, KnownGateReasons, WatchModeStatus,
};
use crate::queue::{self, QueueItem, QueueItemSource};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{Ticket, TicketSyncer};
use crate::waits::{
    collect_waits, try_collect_waits, ActionKind, AgentQuestionSource, FailedRunSource, GateSource,
    PersonRequest, PersonRequestKind, ResourceWait, ScriptWaitSource, Subject, Wait, WaitSource,
};
use crate::workflow::ConductorWorkflowRun;
use crate::worktree::{Worktree, WorktreeManager};

/// Every open person request, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NeedsYou {
    /// Oldest `since` first; requests with the same `since` keep source order (run gates,
    /// queue items, agent questions, script waits, held branches, failed runs outside the queue).
    /// Claimed requests are included, with `request.claim` set.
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
    /// A queue item, a base branch or a failed run outside the queue (#4637): the command that
    /// answers it, when there is one to recommend.
    Queue { command: Option<String> },
    /// Nothing in conductor answers it: a script waits for the person to do what `asks` says
    /// (#4616), and goes on by itself.
    Nothing { asks: String },
    /// A Claude session's permission request (#4802): nothing in conductor answers it, only the
    /// program the session runs in. `message` says so, as
    /// [`crate::error::ANSWERED_IN_SESSION_MESSAGE`].
    InSession { message: String },
    /// The gate or question was answered since the request was listed.
    Gone,
}

/// What answers `request`: the agent run's pending question, the open gate of the run that
/// asks (else the subject run), or the recommended command of a queue item or a failed run. A
/// failed lookup is an `Err`, never `Gone`, so a caller can tell a database error from an
/// answered request.
pub fn answer_target(conn: &Connection, request: &PersonRequest) -> Result<AnswerTarget> {
    if request.kind == PersonRequestKind::ScriptWait {
        return Ok(AnswerTarget::Nothing {
            asks: request.asks.clone(),
        });
    }
    if request.kind == PersonRequestKind::Permission {
        return Ok(AnswerTarget::InSession {
            message: crate::error::ANSWERED_IN_SESSION_MESSAGE.to_string(),
        });
    }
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
    if let (PersonRequestKind::Failed, Subject::Run { id }) = (&request.kind, &request.subject) {
        return Ok(AnswerTarget::Queue {
            command: Some(failed_run_command(request, id)),
        });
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

/// The command that answers the failed run `run_id` (#4637): resume it, or take it off the list
/// when it can't be resumed.
fn failed_run_command(request: &PersonRequest, run_id: &str) -> String {
    let resume = queue::RetryAction::Resume.as_str();
    let resumes = request.actions.iter().any(|action| match &action.action {
        ActionKind::Retry { options } => options.iter().any(|option| option == resume),
        _ => false,
    });
    let verb = if resumes { "resume" } else { "dismiss" };
    format!("conductor workflow {verb} {run_id}")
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
    /// Why the run in `run_id` failed, in one line. `null` when that run didn't fail, or gave no
    /// reason.
    pub run_error: Option<String>,
}

/// Every person request [`collect_waits`] gives, claimed ones included, each with what it is
/// about. Reads the database only. A lookup for `about` that fails is logged and leaves its
/// fields `null`, so one stale row can't fail the list.
///
/// It reads what it needs in one query per kind of row, however many items, runs and requests
/// there are (#4494), and the queue's open items once for all its parts.
pub fn needs_you(conn: &Connection, config: &Config) -> Result<NeedsYou> {
    needs_you_at(
        conn,
        config,
        chrono::Utc::now(),
        &crate::process_utils::pid_is_alive,
    )
}

/// The kind of every request [`needs_you`] lists, in its order, without looking up what each is
/// about. Unlike [`needs_you`] it fails when any source fails, so a count is never too low.
pub fn open_request_kinds(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<PersonRequestKind>> {
    Ok(read_open(conn, config, now, try_collect_waits)?
        .waits
        .into_iter()
        .filter_map(|(_, wait)| match wait {
            Wait::Person(request) => Some(request.kind),
            Wait::Resource(_) => None,
        })
        .collect())
}

/// [`collect_waits`] or [`try_collect_waits`].
type Collect = fn(&Connection, &[&dyn WaitSource]) -> Result<Vec<(Subject, Wait)>>;

/// The waits of every source a person's list is made of, resource waits included: the whole
/// `queue status` read of the queue items.
fn gather(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    collect: Collect,
) -> Result<Vec<(Subject, Wait)>> {
    let item_source = QueueItemSource::new(config);
    // This order is the tie-break order for requests with the same `since`.
    collect(
        conn,
        &[
            &GateSource,
            &item_source,
            &AgentQuestionSource,
            &ScriptWaitSource,
            &queue::branch_suites::HoldSource,
            &FailedRunSource::new(now),
        ],
    )
}

/// [`gather`]'s person requests, without what only a resource wait needs: the queue items give
/// only their requests ([`QueueItemSource::requests_only`]). `rows` are the queue's open items,
/// which the sources that compare with them then don't read again.
fn gather_requests(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    collect: Collect,
    rows: Option<&[Row]>,
    reasons: &RefCell<KnownGateReasons>,
) -> Result<Vec<(Subject, Wait)>> {
    let gate_source = OpenGateSource { rows };
    let script_source = OpenScriptWaitSource { rows };
    let item_source = QueueItemSource::requests_only(config, rows, reasons);
    let failed_source = match rows {
        Some(rows) => {
            FailedRunSource::with_open_items(now, rows.iter().map(|row| &row.view).collect())
        }
        None => FailedRunSource::new(now),
    };
    // The same order as `gather`'s.
    collect(
        conn,
        &[
            &gate_source,
            &item_source,
            &AgentQuestionSource,
            &script_source,
            &queue::branch_suites::HoldSource,
            &failed_source,
        ],
    )
}

/// What a person's list is made of, and what its sources read on the way, so its readers don't
/// read it again.
#[derive(Default)]
struct Open {
    /// The waits of the sources, in their order.
    waits: Vec<(Subject, Wait)>,
    /// The queue's open items by ID, when they could be read.
    live: Option<HashMap<String, QueueItem>>,
    /// The reasons of the gates the queue items source read with them.
    reasons: KnownGateReasons,
}

/// The queue's open items, then [`gather_requests`] over them.
fn read_open(
    conn: &Connection,
    config: &Config,
    now: chrono::DateTime<chrono::Utc>,
    collect: Collect,
) -> Result<Open> {
    let rows = open_rows(conn);
    let reasons = RefCell::new(KnownGateReasons::new());
    let waits = gather_requests(conn, config, now, collect, rows.as_deref(), &reasons)?;
    Ok(Open {
        waits,
        live: items_of(rows),
        reasons: reasons.into_inner(),
    })
}

/// [`GateSource`], with the queue's open items read already when `rows` is given.
struct OpenGateSource<'a> {
    rows: Option<&'a [Row]>,
}

impl WaitSource for OpenGateSource<'_> {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        match self.rows {
            Some(rows) => crate::waits::gate_waits(conn, &live_runs_of(rows)),
            None => GateSource.waits(conn),
        }
    }
}

/// [`ScriptWaitSource`], with the queue's open items read already when `rows` is given.
struct OpenScriptWaitSource<'a> {
    rows: Option<&'a [Row]>,
}

impl WaitSource for OpenScriptWaitSource<'_> {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        match self.rows {
            Some(rows) => {
                // A wait in an item's preparation is the item's too.
                let mut live = live_runs_of(rows);
                live.extend(
                    rows.iter()
                        .filter_map(|row| row.view.prepare_run_id.clone()),
                );
                crate::waits::script_waits_outside(conn, &live)
            }
            None => ScriptWaitSource.waits(conn),
        }
    }
}

/// The ticket and merge runs of the queue's open items `rows`: their trees are the queue's.
fn live_runs_of(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .flat_map(|row| [&row.view.workflow_run_id, &row.view.merge_run_id])
        .flatten()
        .cloned()
        .collect()
}

/// The queue's open items, read once for every part of a person's list. `None` when they can't
/// be read: then each part reads them itself, and fails or is left out as it would alone.
fn open_rows(conn: &Connection) -> Option<Vec<Row>> {
    match queue::store::Stores::on(conn).and_then(|stores| stores.open_rows(conn)) {
        Ok(rows) => Some(rows),
        Err(e) => {
            tracing::debug!("reading the queue's open items for the list failed: {e}");
            None
        }
    }
}

/// `rows`' items by ID.
fn items_of(rows: Option<Vec<Row>>) -> Option<HashMap<String, QueueItem>> {
    rows.map(|rows| queue::store::items_by_id(rows.into_iter().map(|row| row.view)))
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
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    let open = read_open(conn, config, now, collect_waits)?;
    Ok(entries_of(conn, config, &mode, open, now, alive).0)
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
    let open = Open {
        waits: gather(conn, config, now, collect_waits)?,
        ..Open::default()
    };
    Ok(entries_of(conn, config, &mode, open, now, alive))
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
    let open = read_open(conn, config, now, try_collect_waits)?;
    Ok(entries_of(conn, config, mode, open, now, alive).0)
}

/// The person requests of `waits`, each with what it is about and its handling, and the resource
/// waits. A handling that can't be read is logged and gives the person's, so a request is never
/// hidden. `open` has what the caller read already: the queue's open items and the gates' reasons.
fn entries_of(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    mut open: Open,
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> (NeedsYou, Vec<ResourceWait>) {
    let (people, resources) = split_waits(std::mem::take(&mut open.waits));
    let handlings = handlings(conn, config, mode, &people, now, alive, &open);
    let abouts = abouts(conn, config, &people, open.live.as_ref());
    let requests = people
        .into_iter()
        .zip(handlings)
        .zip(abouts)
        .map(|((request, handling), about)| NeedsYouEntry {
            about,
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
    open: &Open,
) -> Result<Vec<AgentHandling>> {
    let refs: Vec<&PersonRequest> = requests.iter().collect();
    handling_with_items(
        conn,
        config,
        mode,
        &refs,
        now,
        alive,
        open.live.as_ref(),
        &open.reasons,
    )
}

/// The handling of each of `requests`, or the person's for each when it can't be read.
fn handlings(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    requests: &[PersonRequest],
    now: chrono::DateTime<chrono::Utc>,
    alive: &dyn Fn(u32) -> bool,
    open: &Open,
) -> Vec<AgentHandling> {
    match try_handlings(conn, config, mode, requests, now, alive, open) {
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
) -> Result<HashMap<String, AgentHandling>> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    let mut open = read_open(conn, config, now, try_collect_waits)?;
    let (requests, _) = split_waits(std::mem::take(&mut open.waits));
    let handlings = try_handlings(
        conn,
        config,
        &mode,
        &requests,
        now,
        &crate::process_utils::pid_is_alive,
        &open,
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
) -> HashMap<String, AgentHandling> {
    agent_handling_by_item(conn, config, now).unwrap_or_else(|e| {
        tracing::warn!("reading whether an agent handles each item failed: {e}");
        Default::default()
    })
}

/// What each of `requests` is about, in their order, from their subjects: each kind of row is
/// read in one query for all of them ([`AboutRows`]).
fn abouts(
    conn: &Connection,
    config: &Config,
    requests: &[PersonRequest],
    live: Option<&HashMap<String, QueueItem>>,
) -> Vec<RequestAbout> {
    let wants: Vec<(&Subject, Option<&Subject>)> = requests
        .iter()
        .map(|request| (&request.subject, request.asker.as_ref()))
        .collect();
    let rows = AboutRows::load(conn, config, &wants, live);
    requests.iter().map(|request| rows.about(request)).collect()
}

/// What `request` is about, from its subject.
#[cfg(test)]
fn about(conn: &Connection, config: &Config, request: &PersonRequest) -> RequestAbout {
    abouts(conn, config, std::slice::from_ref(request), None)
        .pop()
        .unwrap_or_default()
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

/// A batch lookup's rows by ID, or none when it failed (logged): a failed lookup leaves the
/// fields `null`, as [`found`] does for one row.
fn batch<T>(what: &str, result: Result<HashMap<String, T>>) -> HashMap<String, T> {
    result.unwrap_or_else(|e| {
        tracing::warn!("looking up the {what} of the requests failed: {e}");
        HashMap::new()
    })
}

/// `rows` by their IDs.
fn by_id<T>(rows: Vec<T>, id: impl Fn(&T) -> String) -> HashMap<String, T> {
    rows.into_iter().map(|row| (id(&row), row)).collect()
}

/// `s`, or `None` when it is empty.
fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// A queue item's request is about its ticket, and the run that asks: the gate's run (the
/// `asker`), else its merge run, else its ticket run.
pub(crate) fn queue_item_about(
    conn: &Connection,
    item_id: &str,
    asker: Option<&Subject>,
) -> RequestAbout {
    let subject = Subject::QueueItem {
        id: item_id.to_string(),
    };
    // A queue item's about reads no config.
    let config = Config::default();
    AboutRows::load(conn, &config, &[(&subject, asker)], None).queue_item(item_id, asker)
}

/// A run's request is about the run, its ticket (the run's, else its worktree's) and its repo.
pub(crate) fn run_about(conn: &Connection, config: &Config, run_id: &str) -> RequestAbout {
    let subject = Subject::Run {
        id: run_id.to_string(),
    };
    AboutRows::load(conn, config, &[(&subject, None)], None).run(run_id)
}

/// [`run_about`] for each of `run_ids`, read together: the rows of all of them in one query per
/// kind, by the same [`AboutRows`] as every other `about`, so there is one rule for the ticket
/// (the run's, else its worktree's) and the repo (the run's, else the worktree's, else the
/// ticket's). A query that fails is logged and leaves the fields `null`, as [`run_about`] does
/// for a run it can't read.
pub(crate) fn runs_about(
    conn: &Connection,
    config: &Config,
    run_ids: &[&str],
) -> HashMap<String, RequestAbout> {
    let subjects: Vec<Subject> = crate::db::unique_ids(run_ids.iter().copied())
        .into_iter()
        .map(|id| Subject::Run { id: id.to_string() })
        .collect();
    if subjects.is_empty() {
        return HashMap::new();
    }
    let wants: Vec<(&Subject, Option<&Subject>)> =
        subjects.iter().map(|subject| (subject, None)).collect();
    let rows = AboutRows::load(conn, config, &wants, None);
    run_ids
        .iter()
        .map(|id| (id.to_string(), rows.run(id)))
        .collect()
}

/// The worktree, ticket and repo a run or agent run names itself, any of them unknown.
type Place = (Option<String>, Option<String>, Option<String>);

/// What the `about` of a list of requests reads, each kind of row in one query for all of them:
/// item ID, run ID, … → row. A row that isn't there, or whose lookup failed (logged), is absent,
/// and leaves its fields `null`.
#[derive(Default)]
struct AboutRows {
    items: HashMap<String, QueueItem>,
    runs: HashMap<String, ConductorWorkflowRun>,
    /// Why each of `runs` that failed did.
    run_errors: HashMap<String, String>,
    agent_runs: HashMap<String, AgentRun>,
    worktrees: HashMap<String, Worktree>,
    tickets: HashMap<String, Ticket>,
    repos: HashMap<String, Repo>,
}

impl AboutRows {
    /// The rows the subjects of `wants`, each with its asker, are about. `live` are the queue's
    /// open items by ID, when the caller read them already.
    fn load(
        conn: &Connection,
        config: &Config,
        wants: &[(&Subject, Option<&Subject>)],
        live: Option<&HashMap<String, QueueItem>>,
    ) -> Self {
        let mut rows = AboutRows::default();

        // The queue items: the open ones in one read, any other (finished since) by itself.
        let item_ids =
            crate::db::unique_ids(wants.iter().filter_map(|(subject, _)| match subject {
                Subject::QueueItem { id } => Some(id.as_str()),
                _ => None,
            }));
        if !item_ids.is_empty() {
            let read;
            let live = match live {
                Some(live) => Some(live),
                None => match queue::store::live_items_by_id(conn) {
                    Ok(items) => {
                        read = items;
                        Some(&read)
                    }
                    Err(e) => {
                        tracing::warn!("looking up the queue items of the requests failed: {e}");
                        None
                    }
                },
            };
            for id in item_ids {
                let item = match live.and_then(|live| live.get(id)) {
                    Some(item) => Some(item.clone()),
                    None => found("queue item", id, queue::find_item(conn, id)),
                };
                if let Some(item) = item {
                    rows.items.insert(id.to_string(), item);
                }
            }
        }

        // The runs: the one a queue item's request is about, and each run's own.
        let run_ids: Vec<String> = wants
            .iter()
            .filter_map(|(subject, asker)| match subject {
                Subject::QueueItem { id } => rows.item_run(id, *asker).map(str::to_string),
                Subject::Run { id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let run_ids = crate::db::unique_ids(run_ids.iter().map(String::as_str));
        rows.runs = batch(
            "workflow runs",
            crate::workflow::get_workflow_runs_unenriched(conn, &run_ids),
        );
        let runs: Vec<&ConductorWorkflowRun> = rows.runs.values().collect();
        rows.run_errors = batch("run errors", crate::workflow::run_errors(conn, &runs));

        let agent_ids =
            crate::db::unique_ids(wants.iter().filter_map(|(subject, _)| match subject {
                Subject::AgentRun { id } => Some(id.as_str()),
                _ => None,
            }));
        rows.agent_runs = batch(
            "agent runs",
            AgentManager::new(conn).get_runs_by_ids(&agent_ids),
        );

        // The places of the runs and agent runs: their worktrees, then their tickets, then
        // their repos, by `fill_place`'s precedence.
        let places = rows.places(wants);
        let worktree_ids = crate::db::unique_ids(
            places
                .iter()
                .filter_map(|(worktree, _, _)| worktree.as_deref()),
        );
        rows.worktrees = batch(
            "worktrees",
            WorktreeManager::new(conn, config)
                .get_by_ids(&worktree_ids)
                .map(|found| by_id(found, |w| w.id.clone())),
        );
        let ticket_ids: Vec<String> = places
            .iter()
            .filter_map(|(worktree, ticket, _)| {
                rows.ticket_of(worktree.as_deref(), ticket.as_deref())
            })
            .collect();
        let ticket_ids = crate::db::unique_ids(ticket_ids.iter().map(String::as_str));
        rows.tickets = batch(
            "tickets",
            TicketSyncer::new(conn)
                .get_by_ids(&ticket_ids)
                .map(|found| by_id(found, |t| t.id.clone())),
        );
        let mut repo_ids: Vec<String> = places
            .iter()
            .filter_map(|(worktree, ticket, repo)| {
                rows.repo_of(worktree.as_deref(), ticket.as_deref(), repo.as_deref())
            })
            .collect();
        repo_ids.extend(wants.iter().filter_map(|(subject, _)| match subject {
            Subject::Branch { repo_id, .. } => Some(repo_id.clone()),
            _ => None,
        }));
        let repo_ids = crate::db::unique_ids(repo_ids.iter().map(String::as_str));
        rows.repos = batch(
            "repos",
            RepoManager::new(conn, config).get_by_ids(&repo_ids),
        );
        rows
    }

    /// The run a queue item's request is about: the gate's run (the `asker`), else its merge
    /// run, else its ticket run.
    fn item_run<'a>(&'a self, item_id: &str, asker: Option<&'a Subject>) -> Option<&'a str> {
        match asker {
            Some(Subject::Run { id }) => Some(id),
            _ => {
                let item = self.items.get(item_id)?;
                item.merge_run_id
                    .as_deref()
                    .or(item.workflow_run_id.as_deref())
            }
        }
    }

    /// The worktree, ticket and repo each run and agent run of `wants` names itself, any of
    /// them unknown.
    fn places(&self, wants: &[(&Subject, Option<&Subject>)]) -> Vec<Place> {
        wants
            .iter()
            .filter_map(|(subject, _)| match subject {
                Subject::Run { id } => self.runs.get(id).map(|run| {
                    (
                        run.worktree_id.clone(),
                        run.ticket_id.clone(),
                        run.repo_id.clone(),
                    )
                }),
                Subject::AgentRun { id } => self
                    .agent_runs
                    .get(id)
                    .map(|run| (run.worktree_id.clone(), None, run.repo_id.clone())),
                _ => None,
            })
            .collect()
    }

    /// The ticket of a place: `ticket_id`, else the worktree's.
    fn ticket_of(&self, worktree_id: Option<&str>, ticket_id: Option<&str>) -> Option<String> {
        let worktree = worktree_id.and_then(|id| self.worktrees.get(id));
        ticket_id
            .map(str::to_string)
            .or_else(|| worktree.and_then(|w| w.ticket_id.clone()))
    }

    /// The repo of a place: `repo_id`, else the worktree's, else the ticket's.
    fn repo_of(
        &self,
        worktree_id: Option<&str>,
        ticket_id: Option<&str>,
        repo_id: Option<&str>,
    ) -> Option<String> {
        let worktree = worktree_id.and_then(|id| self.worktrees.get(id));
        let ticket = self
            .ticket_of(worktree_id, ticket_id)
            .and_then(|id| self.tickets.get(&id));
        repo_id
            .map(str::to_string)
            .or_else(|| worktree.map(|w| w.repo_id.clone()))
            .or_else(|| ticket.map(|t| t.repo_id.clone()))
    }

    /// What `request` is about, from its subject.
    fn about(&self, request: &PersonRequest) -> RequestAbout {
        match &request.subject {
            Subject::QueueItem { id } => self.queue_item(id, request.asker.as_ref()),
            Subject::Run { id } => self.run(id),
            Subject::AgentRun { id } => self.agent_run(id),
            Subject::Branch { repo_id, .. } => self.branch(repo_id),
        }
    }

    /// A queue item's request is about its ticket, and the run that asks: the gate's run (the
    /// `asker`), else its merge run, else its ticket run.
    fn queue_item(&self, item_id: &str, asker: Option<&Subject>) -> RequestAbout {
        let Some(item) = self.items.get(item_id) else {
            return RequestAbout::default();
        };
        let run_id = self.item_run(item_id, asker).map(str::to_string);
        let workflow = run_id
            .as_deref()
            .and_then(|id| self.runs.get(id))
            .map(|run| run.workflow_name.clone())
            .or_else(|| non_empty(item.workflow.clone()));
        let run_error = run_id.as_deref().and_then(|id| self.run_error(id));
        RequestAbout {
            repo: non_empty(item.repo_slug.clone()),
            ticket: non_empty(item.ticket_source_id.clone()),
            title: non_empty(item.ticket_title.clone()),
            url: non_empty(item.ticket_url.clone()),
            workflow,
            run_id,
            pr_number: item.pr_number.and_then(|n| u64::try_from(n).ok()),
            run_error,
        }
    }

    /// Why the run `run_id` failed, when it did and gave a reason.
    fn run_error(&self, run_id: &str) -> Option<String> {
        self.run_errors.get(run_id).cloned()
    }

    /// A run's request is about the run, its ticket (the run's, else its worktree's) and its
    /// repo.
    fn run(&self, run_id: &str) -> RequestAbout {
        let mut about = RequestAbout {
            run_id: Some(run_id.to_string()),
            ..RequestAbout::default()
        };
        let Some(run) = self.runs.get(run_id) else {
            return about;
        };
        about.workflow = non_empty(run.workflow_name.clone());
        about.run_error = self.run_error(run_id);
        about.pr_number = run
            .inputs
            .get("pr_number")
            .and_then(|n| n.trim().parse::<u64>().ok());
        self.fill_place(
            &mut about,
            run.worktree_id.as_deref(),
            run.ticket_id.as_deref(),
            run.repo_id.as_deref(),
        );
        about
    }

    /// An agent run's request is about its worktree's ticket and its repo.
    fn agent_run(&self, agent_run_id: &str) -> RequestAbout {
        let mut about = RequestAbout::default();
        let Some(run) = self.agent_runs.get(agent_run_id) else {
            return about;
        };
        self.fill_place(
            &mut about,
            run.worktree_id.as_deref(),
            None,
            run.repo_id.as_deref(),
        );
        about
    }

    /// A base branch's request is about its repo, and the run that failed last (#4491).
    fn branch(&self, repo_id: &str) -> RequestAbout {
        RequestAbout {
            repo: self.repos.get(repo_id).map(|r| r.slug.clone()),
            workflow: Some(queue::branch_suites::WORKFLOW.to_string()),
            ..RequestAbout::default()
        }
    }

    /// Fill `repo`, `ticket`, `title` and `url` from a worktree, ticket and repo, any of them
    /// unknown. The ticket is `ticket_id`, else the worktree's; the repo is `repo_id`, else the
    /// worktree's, else the ticket's.
    fn fill_place(
        &self,
        about: &mut RequestAbout,
        worktree_id: Option<&str>,
        ticket_id: Option<&str>,
        repo_id: Option<&str>,
    ) {
        let ticket = self
            .ticket_of(worktree_id, ticket_id)
            .and_then(|id| self.tickets.get(&id));
        if let Some(id) = self.repo_of(worktree_id, ticket_id, repo_id) {
            about.repo = self.repos.get(&id).map(|r| r.slug.clone());
        }
        if let Some(t) = ticket {
            about.ticket = non_empty(t.source_id.clone());
            about.title = non_empty(t.title.clone());
            about.url = non_empty(t.url.clone());
        }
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
                run_error: None,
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
                run_error: None,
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
                run_error: None,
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
        let now = chrono::Utc::now();
        assert_eq!(open_request_kinds(&conn, &config, now).unwrap(), listed);
        // A source that can't be read is an error, not a shorter list.
        conn.execute_batch("DROP TABLE feedback_requests").unwrap();
        assert!(open_request_kinds(&conn, &config, now).is_err());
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
                "run_error",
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

    /// A database with `done` queue items that are merged and `people` items that need a
    /// person, spread over a gate in the item's run, a failed run with its failed step, an
    /// already fixed ticket and a merge sign-off. Beside them: one gate on a run outside the
    /// queue, one agent question and one running item.
    fn busy(done: usize, people: usize) -> (Connection, Config) {
        let conn = setup_db();
        let config = Config::default();
        for i in 0..done {
            let item = queue::insert_item(&conn, "r1", &format!("d{i}"));
            queue::set_state(&conn, &item, queue::QueueState::Merged, None).unwrap();
        }
        for i in 0..people {
            let item = queue::insert_item(&conn, "r1", &format!("p{i}"));
            let run_id = format!("run-p{i}");
            match i % 4 {
                0 => {
                    run(&conn, &run_id, "ticket-to-pr", "waiting", None);
                    gate(
                        &conn,
                        &format!("gate-p{i}"),
                        &run_id,
                        "human_review",
                        "waiting",
                    );
                    queue::edit_item(&conn, &item, |item| {
                        item.state = queue::QueueState::Gated;
                        item.workflow_run_id = Some(run_id.clone());
                    })
                    .unwrap();
                }
                1 => {
                    run(&conn, &run_id, "ticket-to-pr", "failed", None);
                    crate::test_helpers::insert_test_wf_step(
                        &conn,
                        &format!("step-p{i}"),
                        &run_id,
                        "implement",
                        "actor",
                        "failed",
                        1,
                        "2026-12-16T10:00:00Z",
                        None,
                        Some("boom"),
                    );
                    queue::park_item(&conn, &item, "boom", ParkedFrom::Run, None, None, None)
                        .unwrap();
                    queue::edit_item(&conn, &item, |item| {
                        item.workflow_run_id = Some(run_id.clone());
                    })
                    .unwrap();
                    queue::set_worktree(&conn, &item, "w1").unwrap();
                }
                2 => {
                    run(&conn, &run_id, "ticket-to-pr", "completed", None);
                    let fixed = queue::AlreadyFixed {
                        run_id: run_id.clone(),
                        base: "main".into(),
                        fixed_by: Some("abc123".into()),
                        comment_url: None,
                    };
                    let reason = "already fixed";
                    queue::park_item(
                        &conn,
                        &item,
                        reason,
                        ParkedFrom::Run,
                        None,
                        None,
                        Some(&fixed),
                    )
                    .unwrap();
                }
                _ => {
                    queue::park_item(
                        &conn,
                        &item,
                        "needs a sign-off",
                        ParkedFrom::Run,
                        None,
                        Some(queue::SignOff::Needed),
                        None,
                    )
                    .unwrap();
                }
            }
        }
        // A gate on a run outside the queue.
        run(&conn, "outside", "my-flow", "waiting", None);
        gate(
            &conn,
            "outside-gate",
            "outside",
            "human_approval",
            "waiting",
        );
        // An agent question, and an item whose run is running.
        question(&conn, "asker", "w1", "2026-12-16T12:00:00Z");
        let running = queue::insert_item(&conn, "r1", "running");
        run(&conn, "running-run", "ticket-to-pr", "running", None);
        queue::edit_item(&conn, &running, |item| {
            item.state = queue::QueueState::Running;
            item.workflow_run_id = Some("running-run".into());
        })
        .unwrap();
        (conn, config)
    }

    const SCRIPT_WAIT: &str = r#"{"kind":"person","message":"Allow access in the dialog on this Mac","since_at":"2026-12-31T18:02:11Z"}"#;

    /// A running queue item whose run `item-run` has the child run `verify-run`, whose script step
    /// `wait-step` waits for a person. Returns the item's id.
    fn item_with_a_script_wait(conn: &Connection) -> String {
        let item = queue::insert_item(conn, "r1", "waits");
        run(conn, "item-run", "ticket-to-pr", "running", None);
        run(conn, "verify-run", "verify", "running", Some("item-run"));
        queue::edit_item(conn, &item, |item| {
            item.state = queue::QueueState::Running;
            item.workflow_run_id = Some("item-run".into());
        })
        .unwrap();
        script_step(conn, "wait-step", "verify-run");
        item
    }

    /// A running script step `id` of `run_id` that waits for a person.
    fn script_step(conn: &Connection, id: &str, run_id: &str) {
        crate::test_helpers::insert_test_wf_step(
            conn,
            id,
            run_id,
            "verify",
            "script",
            "running",
            0,
            "2026-12-31T18:00:00Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = ?2 WHERE id = ?1",
            [id, SCRIPT_WAIT],
        )
        .unwrap();
    }

    /// The requests of `kind` in the list, as JSON.
    fn listed(
        conn: &Connection,
        config: &Config,
        kind: PersonRequestKind,
    ) -> Vec<serde_json::Value> {
        needs_you_at(conn, config, chrono::Utc::now(), &|_| true)
            .unwrap()
            .requests
            .into_iter()
            .filter(|e| e.request.kind == kind)
            .map(|e| serde_json::to_value(e.request).unwrap())
            .collect()
    }

    #[test]
    fn a_session_permission_request_is_listed_as_a_permission_with_no_actions() {
        let conn = setup_db();
        let config = Config::default();
        let (run_id, _) = crate::test_helpers::make_session_permission_request(
            &conn,
            "s1",
            "/tmp/ws/feat-test",
            "2027-01-01T18:02:11Z",
        );
        assert_eq!(
            listed(&conn, &config, PersonRequestKind::Permission),
            [serde_json::json!({
                "kind": "permission",
                "asks": "A Claude session waits for a permission: answer it where the session runs.",
                "who": "person",
                "subject": { "type": "agent_run", "id": run_id },
                "asker": { "type": "agent_run", "id": run_id },
                "since": "2027-01-01T18:02:11Z",
                "actions": [],
                "claim": null,
                "gate": null,
            })]
        );
        assert!(listed(&conn, &config, PersonRequestKind::Question).is_empty());
        assert_eq!(PersonRequestKind::Permission.label(), "Permission");
        assert_eq!(
            open_request_kinds(&conn, &config, chrono::Utc::now()).unwrap(),
            [PersonRequestKind::Permission]
        );

        let entry = needs_you_at(&conn, &config, chrono::Utc::now(), &|_| true)
            .unwrap()
            .requests
            .remove(0);
        let message = crate::error::ANSWERED_IN_SESSION_MESSAGE;
        assert!(matches!(
            answer_target(&conn, &entry.request).unwrap(),
            AnswerTarget::InSession { message: m } if m == message
        ));
    }

    #[test]
    fn a_session_permission_leaves_the_list_when_dismissed_or_once_the_tool_has_run() {
        use crate::session::hook::{apply_hook_event, HookEnv, HookEvent};
        let conn = setup_db();
        let config = Config::default();
        let (_, feedback_id) = crate::test_helpers::make_session_permission_request(
            &conn,
            "s1",
            "/tmp/ws/feat-test",
            "2027-01-01T18:02:11Z",
        );
        AgentManager::new(&conn)
            .dismiss_feedback(&feedback_id)
            .unwrap();
        assert!(listed(&conn, &config, PersonRequestKind::Permission).is_empty());

        // Another session asks, and the person allows the tool where the session runs.
        let (run_id, feedback_id) = crate::test_helpers::make_session_permission_request(
            &conn,
            "s2",
            "/tmp/ws/feat-test",
            "2027-01-01T18:03:00Z",
        );
        assert_eq!(
            listed(&conn, &config, PersonRequestKind::Permission).len(),
            1
        );
        let post = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s2",
            "cwd": "/tmp/ws/feat-test",
            "tool_name": "Bash",
            "tool_input": {"command": "rm -rf x"},
        });
        let env = HookEnv {
            attended: true,
            claude_pid: None,
            tmux_pane: None,
        };
        apply_hook_event(
            &conn,
            &HookEvent::from_payload(&post, env, "2027-01-01T18:03:05Z".into()),
        )
        .unwrap();
        assert!(listed(&conn, &config, PersonRequestKind::Permission).is_empty());
        let mgr = AgentManager::new(&conn);
        let fb = mgr.get_feedback(&feedback_id).unwrap().unwrap();
        assert_eq!(fb.status, crate::agent::FeedbackStatus::Responded);
        assert_eq!(
            mgr.get_run(&run_id).unwrap().unwrap().status,
            crate::agent::AgentRunStatus::Running
        );
    }

    #[test]
    fn a_question_of_a_run_that_isnt_interactive_stays_a_question_with_its_reply() {
        let conn = setup_db();
        let config = Config::default();
        insert_test_agent_run(&conn, "asker", "w1");
        let fb = AgentManager::new(&conn)
            .request_feedback("asker", "Which base?", None)
            .unwrap();
        let got = listed(&conn, &config, PersonRequestKind::Question);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0]["kind"], "question");
        assert_eq!(got[0]["asks"], "An agent asked a question: reply to it.");
        assert_eq!(got[0]["actions"][0]["action"], "reply");
        assert!(listed(&conn, &config, PersonRequestKind::Permission).is_empty());

        let entry = needs_you_at(&conn, &config, chrono::Utc::now(), &|_| true)
            .unwrap()
            .requests
            .remove(0);
        assert!(matches!(
            answer_target(&conn, &entry.request).unwrap(),
            AnswerTarget::Question(q) if q.id == fb.id
        ));
        let answered = AgentManager::new(&conn)
            .submit_feedback(&fb.id, "main")
            .unwrap();
        assert_eq!(answered.response.as_deref(), Some("main"));
        assert!(listed(&conn, &config, PersonRequestKind::Question).is_empty());
    }

    fn script_waits(conn: &Connection, config: &Config) -> Vec<serde_json::Value> {
        needs_you_at(conn, config, chrono::Utc::now(), &|_| true)
            .unwrap()
            .requests
            .into_iter()
            .filter(|e| e.request.kind == PersonRequestKind::ScriptWait)
            .map(|e| serde_json::to_value(e.request).unwrap())
            .collect()
    }

    #[test]
    fn a_queue_items_script_that_waits_for_a_person_is_a_request_of_the_item() {
        let conn = setup_db();
        let config = Config::default();
        let item = item_with_a_script_wait(&conn);
        assert_eq!(
            script_waits(&conn, &config),
            [serde_json::json!({
                "kind": "script_wait",
                "asks": "Allow access in the dialog on this Mac",
                "who": "person",
                "subject": {"type": "queue_item", "id": item},
                "asker": {"type": "run", "id": "verify-run"},
                "since": "2026-12-31T18:02:11Z",
                "actions": [],
                "claim": null,
                "gate": null,
            })]
        );
        // The item needs a person, and stays running.
        let entries = queue::snapshot(&conn, &config).unwrap();
        let entry = entries.iter().find(|e| e.item.id == item).unwrap();
        assert!(entry.needs_person());
        assert_eq!(
            entry.needs_person_reason(),
            Some(queue::NeedsPerson::ScriptWait)
        );
        assert_eq!(entry.shown_state(), "running");
        assert!(matches!(
            answer_target(&conn, entry.person_request.as_ref().unwrap()).unwrap(),
            AnswerTarget::Nothing { asks } if asks == "Allow access in the dialog on this Mac"
        ));

        // Gone once the script clears the wait.
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 'wait-step'",
            [],
        )
        .unwrap();
        assert!(script_waits(&conn, &config).is_empty());
        let entries = queue::snapshot(&conn, &config).unwrap();
        assert!(!entries
            .iter()
            .find(|e| e.item.id == item)
            .unwrap()
            .needs_person());
    }

    #[test]
    fn a_script_wait_is_gone_when_its_step_ends() {
        let conn = setup_db();
        let config = Config::default();
        item_with_a_script_wait(&conn);
        run(&conn, "outside", "my-flow", "running", None);
        script_step(&conn, "outside-step", "outside");
        assert_eq!(script_waits(&conn, &config).len(), 2);
        // runkon clears `script_wait` when the step ends; a step that ended counts as no wait
        // even before that.
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed', script_wait = NULL",
            [],
        )
        .unwrap();
        assert!(script_waits(&conn, &config).is_empty());
    }

    #[test]
    fn a_run_outside_the_queue_asks_for_its_script_wait() {
        let conn = setup_db();
        let config = Config::default();
        run(&conn, "outside", "my-flow", "running", None);
        run(&conn, "outside-child", "verify", "running", Some("outside"));
        script_step(&conn, "outside-step", "outside-child");
        let waits = script_waits(&conn, &config);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert_eq!(
            waits[0]["subject"],
            serde_json::json!({"type": "run", "id": "outside"})
        );
        assert_eq!(
            waits[0]["asker"],
            serde_json::json!({"type": "run", "id": "outside-child"})
        );
        assert_eq!(waits[0]["actions"], serde_json::json!([]));
        assert_eq!(waits[0]["asks"], "Allow access in the dialog on this Mac");
    }

    const FAILED_RUN: &str = "01JD0000000000000000000001";

    /// 2026-12-29 18:00, six hours after [`failed_release`]'s run ended.
    fn evening() -> chrono::DateTime<chrono::Utc> {
        "2026-12-29T18:00:00Z".parse().unwrap()
    }

    /// The `release` run [`FAILED_RUN`] of repo `r1`, which failed at its step
    /// `check-release-ready` and can be resumed, in `worktree` when given.
    fn failed_release(worktree: Option<&str>) -> (Connection, Config) {
        use crate::test_helpers::{
            insert_test_wf_run, insert_test_wf_step, make_test_wf_run_resumable, place_test_wf_run,
            set_test_wf_run_repo, set_test_wf_run_times,
        };
        let conn = setup_db();
        insert_test_wf_run(&conn, FAILED_RUN, "release", "failed", Some("step failed"));
        set_test_wf_run_times(
            &conn,
            FAILED_RUN,
            "2026-12-29T11:00:00Z",
            Some("2026-12-29T12:00:00Z"),
        );
        set_test_wf_run_repo(&conn, FAILED_RUN, "r1");
        make_test_wf_run_resumable(&conn, FAILED_RUN);
        if let Some(worktree) = worktree {
            place_test_wf_run(&conn, FAILED_RUN, None, worktree);
        }
        insert_test_wf_step(
            &conn,
            "check",
            FAILED_RUN,
            "check-release-ready",
            "script",
            "failed",
            1,
            "2026-12-29T11:30:00Z",
            None,
            Some("release not ready: a PR is open\nagainst release/1.2.0"),
        );
        (conn, Config::default())
    }

    fn listed_in_the_evening(conn: &Connection, config: &Config) -> Vec<NeedsYouEntry> {
        needs_you_at(conn, config, evening(), &|_| true)
            .unwrap()
            .requests
    }

    /// The example of #4637, field by field.
    #[test]
    fn a_failed_run_outside_the_queue_is_a_request_with_its_error() {
        for worktree in [None, Some("w1")] {
            let (conn, config) = failed_release(worktree);
            let mut want = serde_json::json!({
                "request": {
                    "kind": "failed",
                    "subject": {"type": "run", "id": FAILED_RUN},
                    "asker": null,
                    "asks": PersonRequestKind::Failed.asks(),
                    "who": "person",
                    "since": "2026-12-29T12:00:00Z",
                    "actions": [
                        {
                            "action": "retry",
                            "options": ["resume", "start_over"],
                            "does": "Resumes the run from check-release-ready.",
                        },
                        {
                            "action": "dismiss",
                            "does": "Takes the run off this list. It stays in the history.",
                        },
                    ],
                    "claim": null,
                    "gate": null,
                },
                "about": {
                    "repo": "test-repo",
                    "ticket": null,
                    "title": null,
                    "url": null,
                    "workflow": "release",
                    "run_id": FAILED_RUN,
                    "pr_number": null,
                    "run_error": "release not ready: a PR is open against release/1.2.0",
                },
                "handling": {
                    "in_agent_hands": false,
                    "until": null,
                    "left_by_agent": false,
                    "reason": "outside_queue",
                },
            });
            let got = listed_in_the_evening(&conn, &config);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(serde_json::to_value(&got[0]).unwrap(), want, "{worktree:?}");
            assert!(matches!(
                answer_target(&conn, &got[0].request).unwrap(),
                AnswerTarget::Queue { command: Some(command) }
                    if command == format!("conductor workflow resume {FAILED_RUN}")
            ));

            // Without a snapshot of its workflow the run can't be resumed.
            conn.execute("UPDATE workflow_runs SET definition_snapshot = NULL", [])
                .unwrap();
            want["request"]["actions"][0] = serde_json::json!({
                "action": "retry",
                "options": ["start_over"],
                "does": "Starts the workflow over with a new run.",
            });
            let got = listed_in_the_evening(&conn, &config);
            assert_eq!(serde_json::to_value(&got[0]).unwrap(), want, "{worktree:?}");
            assert!(matches!(
                answer_target(&conn, &got[0].request).unwrap(),
                AnswerTarget::Queue { command: Some(command) }
                    if command == format!("conductor workflow dismiss {FAILED_RUN}")
            ));
        }
    }

    #[test]
    fn run_error_is_null_unless_the_run_failed_with_a_reason() {
        let (conn, config) = seeded();
        // The failed item's run gave no reason.
        let errors = |conn: &Connection| -> Vec<(String, serde_json::Value)> {
            let got = serde_json::to_value(needs_you(conn, &config).unwrap()).unwrap();
            got["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| {
                    let kind = entry["request"]["kind"].as_str().unwrap();
                    (kind.to_string(), entry["about"]["run_error"].clone())
                })
                .collect()
        };
        let null = serde_json::Value::Null;
        let want = |failed: serde_json::Value| {
            vec![
                ("gate".to_string(), null.clone()),
                ("failed".to_string(), failed),
                ("question".to_string(), null.clone()),
            ]
        };
        assert_eq!(errors(&conn), want(null.clone()));

        // An item whose run didn't fail has none, whatever that run recorded.
        conn.execute(
            "UPDATE workflow_runs SET status = 'completed', error = 'old' WHERE id = 'qrun'",
            [],
        )
        .unwrap();
        assert_eq!(errors(&conn), want(null.clone()));

        conn.execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'boom' WHERE id = 'qrun'",
            [],
        )
        .unwrap();
        assert_eq!(errors(&conn), want("boom".into()));
    }

    #[test]
    fn dismissing_a_failed_run_takes_it_off_the_list_and_undo_brings_it_back() {
        let (conn, config) = failed_release(Some("w1"));
        let before = listed_in_the_evening(&conn, &config);
        assert_eq!(before.len(), 1);
        crate::workflow::dismiss_run(&conn, FAILED_RUN, true).unwrap();
        assert!(listed_in_the_evening(&conn, &config).is_empty());
        crate::workflow::dismiss_run(&conn, FAILED_RUN, false).unwrap();
        assert_eq!(listed_in_the_evening(&conn, &config), before);
    }

    /// `n` failed runs outside the queue, each with a child run whose step failed. Every other one
    /// stopped after a gate a person rejected, in the child.
    fn failed_trees(conn: &Connection, n: usize) {
        use crate::test_helpers::{
            insert_test_approval_gate, insert_test_wf_step, make_test_wf_run_resumable,
            set_test_wf_run_times,
        };
        let started = "2026-12-29T11:30:00Z";
        for i in 0..n {
            let (root, child) = (format!("failed-{i}"), format!("failed-{i}-child"));
            let status = if i % 2 == 0 { "failed" } else { "stopped" };
            run(conn, &root, "release", status, None);
            run(conn, &child, "check", status, Some(&root));
            set_test_wf_run_times(conn, &root, started, Some("2026-12-29T12:00:00Z"));
            make_test_wf_run_resumable(conn, &root);
            insert_test_wf_step(
                conn,
                &format!("{root}-call"),
                &root,
                "workflow:check",
                "workflow",
                status,
                1,
                started,
                Some(&child),
                Some("child failed"),
            );
            if status == "stopped" {
                insert_test_approval_gate(
                    conn,
                    &format!("{child}-gate"),
                    &child,
                    1,
                    started,
                    "completed",
                    Some("devin"),
                    None,
                    None,
                );
            }
            insert_test_wf_step(
                conn,
                &format!("{child}-step"),
                &child,
                "check",
                "script",
                status,
                2,
                started,
                None,
                Some("boom"),
            );
        }
    }

    #[test]
    fn needs_you_statements_dont_grow_with_failed_runs() {
        let counted_with = |n: usize| {
            let (conn, config) = busy(5, 4);
            failed_trees(&conn, n);
            let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (got, log) = crate::db::with_statement_log(|| {
                crate::db::with_statement_sink(&sink, || {
                    needs_you_at(&conn, &config, evening(), &|_| true)
                })
            });
            let count = sink.load(std::sync::atomic::Ordering::Relaxed);
            let failed = got
                .unwrap()
                .requests
                .iter()
                .filter(|e| match &e.request.subject {
                    Subject::Run { id } => id.starts_with("failed-"),
                    _ => false,
                })
                .count();
            (failed, count, crate::db::statement_report(&log))
        };
        let (few, few_count, few_report) = counted_with(2);
        let (many, many_count, many_report) = counted_with(50);
        // Those a person didn't reject.
        assert_eq!((few, many), (1, 25));
        assert_eq!(
            few_count, many_count,
            "with 2 failed runs:\n{few_report}\nwith 50:\n{many_report}"
        );
    }

    /// The list for `conn`, how many statements it ran, and those statements grouped.
    fn counted(conn: &Connection, config: &Config) -> (NeedsYou, u64, String) {
        let now = chrono::Utc::now();
        let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (got, log) = crate::db::with_statement_log(|| {
            crate::db::with_statement_sink(&sink, || needs_you_at(conn, config, now, &|_| true))
        });
        let count = sink.load(std::sync::atomic::Ordering::Relaxed);
        (got.unwrap(), count, crate::db::statement_report(&log))
    }

    #[test]
    fn needs_you_runs_at_most_34_statements() {
        let (conn, config) = busy(5, 8);
        let (got, count, report) = counted(&conn, &config);
        assert!(got.requests.len() >= 10, "{got:?}");
        assert!(count <= 34, "{report}");
    }

    #[test]
    fn needs_you_statements_dont_grow_with_done_items() {
        let (few, few_config) = busy(5, 4);
        let (many, many_config) = busy(50, 4);
        let (few_got, few_count, few_report) = counted(&few, &few_config);
        let (many_got, many_count, many_report) = counted(&many, &many_config);
        assert_eq!(few_got.requests.len(), many_got.requests.len());
        assert!(many_count <= 34, "{many_report}");
        assert_eq!(
            few_count, many_count,
            "with 5 done items:\n{few_report}\nwith 50:\n{many_report}"
        );
    }

    #[test]
    fn needs_you_statements_dont_grow_with_items_that_need_a_person() {
        let (few, few_config) = busy(5, 5);
        let (many, many_config) = busy(5, 50);
        let (few_got, few_count, few_report) = counted(&few, &few_config);
        let (many_got, many_count, many_report) = counted(&many, &many_config);
        // Each of them, the outside gate and the question.
        assert_eq!(few_got.requests.len(), 5 + 2, "{few_got:?}");
        assert_eq!(many_got.requests.len(), 50 + 2, "{many_got:?}");
        assert!(many_count <= 34, "{many_report}");
        assert_eq!(
            few_count, many_count,
            "with 5 items that need a person:\n{few_report}\nwith 50:\n{many_report}"
        );
    }

    /// A database with several items in each state, a gated item whose run is paused, a gate
    /// in a paused tree outside the queue, questions in and outside a workflow and a held
    /// branch: the list the request-only read gives is the one the whole read gave before
    /// (#4494), with each request's `about` and handling read one request at a time as before.
    #[test]
    fn needs_you_answer_is_unchanged() {
        let (conn, config) = busy(3, 12);
        // A gated item whose run is paused: it waits on the pause, not on a person.
        let paused = queue::insert_item(&conn, "r1", "paused");
        run(&conn, "paused-run", "ticket-to-pr", "waiting", None);
        gate(
            &conn,
            "paused-gate",
            "paused-run",
            "human_review",
            "waiting",
        );
        queue::edit_item(&conn, &paused, |item| {
            item.state = queue::QueueState::Gated;
            item.workflow_run_id = Some("paused-run".into());
        })
        .unwrap();
        // A gate in the child of a paused run outside the queue.
        run(&conn, "paused-root", "my-flow", "waiting", None);
        run(
            &conn,
            "paused-child",
            "iterate-pr",
            "waiting",
            Some("paused-root"),
        );
        gate(
            &conn,
            "paused-child-gate",
            "paused-child",
            "human_approval",
            "waiting",
        );
        for run_id in ["paused-run", "paused-root"] {
            let paused =
                crate::test_helpers::paused_by(run_id, "devin", "x", "2026-12-16T09:00:00Z");
            conn.execute(
                "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
                [run_id, paused.as_str()],
            )
            .unwrap();
        }
        // A question from an agent run of a workflow's step.
        insert_test_agent_run(&conn, "step-agent", "w1");
        conn.execute(
            "UPDATE workflow_run_steps SET child_run_id = 'step-agent' WHERE id = 'gate-p0'",
            [],
        )
        .unwrap();
        AgentManager::new(&conn)
            .request_feedback("step-agent", "Which way?", None)
            .unwrap();
        // Failed runs outside the queue (#4637).
        failed_trees(&conn, 4);

        let now = evening();
        let alive = |_: u32| true;
        let got = needs_you_at(&conn, &config, now, &alive).unwrap();

        // Before: every source read on its own, the queue items with the whole `queue status`
        // read, and each request's handling and `about` read one at a time.
        let mode = current_mode(&conn, &config.watch_modes(), now).unwrap();
        let waits = gather(&conn, &config, now, collect_waits).unwrap();
        let (people, _) = split_waits(waits);
        let requests = people
            .into_iter()
            .map(|request| {
                let handling = handling_with_items(
                    &conn,
                    &config,
                    &mode,
                    &[&request],
                    now,
                    &alive,
                    None,
                    &KnownGateReasons::new(),
                )
                .unwrap()
                .pop()
                .unwrap();
                NeedsYouEntry {
                    about: about(&conn, &config, &request),
                    request,
                    handling,
                }
            })
            .collect();
        let before = NeedsYou { requests };
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        let kinds: std::collections::BTreeSet<_> = got
            .requests
            .iter()
            .map(|e| e.request.kind.as_str())
            .collect();
        assert!(kinds.len() >= 4, "{kinds:?}");
        assert!(
            !got.requests
                .iter()
                .any(|e| e.request.subject == Subject::QueueItem { id: paused.clone() }),
            "{got:?}"
        );
    }
}
