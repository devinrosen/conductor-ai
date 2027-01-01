//! The open milestones in the owner's order, and what each waits for (#4581): `conductor plan` and
//! the MCP tool `conductor_plan`.
//!
//! The order comes from the `After: https://github.com/<owner>/<repo>/milestone/<number>` lines of
//! the milestones' descriptions. It reads only what the milestone sync stored, and never asks
//! GitHub: for data older than [`MAX_AGE`] it asks the API server for a sync ([`store::request`]).
//! "Blocked by" links stay what the queue reads; nothing here changes what the queue holds or
//! starts.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{
    parse_time, read_milestones, store, KnownRepo, KnownRepos, MilestoneIssueState, OpenMilestone,
    RepoMilestones, MAX_AGE,
};
use crate::config::Config;
use crate::error::Result;
use crate::queue;

/// The plan of the open milestones of the GitHub repos, as `conductor plan --json` prints it and
/// `conductor_plan` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// The registered repos whose tickets come from GitHub, by slug.
    pub repos: Vec<RepoPlan>,
    /// The `After:` lines that can't be followed. They never fail the plan.
    pub warnings: Vec<PlanWarning>,
}

/// The open milestones of one repo, in the plan's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPlan {
    /// The repo's slug.
    pub repo: String,
    /// As in `/api/milestones`: when the last sync that worked started. `null` before the first.
    pub synced_at: Option<String>,
    /// As in `/api/milestones`: why the last sync failed.
    pub error: Option<String>,
    /// The plan asked the API server for a sync, because the data was older than 5 minutes or
    /// the repo was never synced.
    pub sync_requested: bool,
    /// In the plan's order, the ones with no order given last by number. `None` when the repo was
    /// never synced.
    pub milestones: Option<Vec<PlannedMilestone>>,
}

/// An open milestone in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedMilestone {
    pub number: u64,
    pub title: String,
    /// Its page on GitHub.
    pub url: String,
    /// It has an `After:` line with an address, or another milestone's line names it. The others
    /// are listed last, under "no order given".
    pub order_given: bool,
    /// What its own `After:` lines name and is still open, by repo and number.
    pub after: Vec<MilestoneRef>,
    /// Its tickets, umbrellas not counted.
    pub tickets: TicketCount,
    pub state: PlanState,
}

/// A milestone named by the plan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MilestoneRef {
    /// The repo's slug.
    pub repo: String,
    pub number: u64,
    /// `None` when the repo was never synced, so the milestone isn't known yet.
    pub title: Option<String>,
}

/// How many tickets of a milestone are closed (done or not planned), out of all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketCount {
    pub closed: usize,
    pub total: usize,
}

/// The state of a milestone in the plan: the first that fits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanState {
    /// A ticket of it has a queue item on this machine that isn't finished.
    Running,
    /// It has tickets and all are closed: ready to release.
    Done,
    /// A milestone it comes after is still open, or an open ticket of it has an open blocker
    /// outside it.
    Waits { waits_for: Vec<WaitsFor> },
    /// None of these.
    Ready,
}

/// What a milestone waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitsFor {
    /// A milestone it comes after.
    Milestone(MilestoneRef),
    /// An open blocker outside the milestone of its open ticket `ticket`.
    Ticket {
        ticket: u64,
        /// The blocker's `reference`, as `/api/milestones` has it.
        blocker: String,
        /// The blocker as a person reads it: `<slug>#<number>`, with the repo's slug when it is
        /// registered. Only for the text of `conductor plan`.
        #[serde(skip)]
        shown_as: Option<String>,
    },
}

/// An `After:` line that can't be followed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanWarning {
    /// The line of the milestone `number` of `repo` has `text` where an address belongs.
    NotAnAddress {
        repo: String,
        number: u64,
        text: String,
    },
    /// These milestones come after each other. They are listed by number, and the lines between
    /// them aren't followed.
    Circle { milestones: Vec<MilestoneRef> },
    /// The line of the milestone `number` of `repo` names `url`, a milestone of a repo that isn't
    /// registered here with tickets from GitHub, so it can't be read.
    NotRegistered {
        repo: String,
        number: u64,
        url: String,
    },
    /// The data of `repo` is stale or was never synced, and asking for a sync failed with
    /// `error`, so the plan can't promise one is coming.
    SyncRequestFailed { repo: String, error: String },
}

/// One `After:` line of a description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterLine {
    /// The address of a milestone: `owner/name` of its repo, its number, and the address as
    /// written.
    Address {
        github_repo: String,
        number: u64,
        url: String,
    },
    /// Anything else after `After:`, trimmed.
    NotAnAddress(String),
}

/// The `After:` lines of a milestone's description, in order. A line counts when, trimmed, it
/// starts with `After` and a `:` (any case, spaces allowed before the `:`). Any other line is
/// ignored, also one that has "after:" inside a sentence or a list item.
pub fn parse_after_lines(description: &str) -> Vec<AfterLine> {
    description
        .lines()
        .filter_map(after_rest)
        .map(|rest| match parse_milestone_address(rest) {
            Some((github_repo, number)) => AfterLine::Address {
                github_repo,
                number,
                url: rest.to_string(),
            },
            None => AfterLine::NotAnAddress(rest.to_string()),
        })
        .collect()
}

/// What follows `After:` on `line`, trimmed, when the line is an `After:` line.
fn after_rest(line: &str) -> Option<&str> {
    let line = line.trim();
    let head = line.get(..5)?;
    if !head.eq_ignore_ascii_case("after") {
        return None;
    }
    let rest = line[5..].trim_start().strip_prefix(':')?;
    Some(rest.trim())
}

/// `owner/name` and the number of a milestone's address,
/// `http(s)://github.com/<owner>/<name>/milestone/<number>`, in any case and with or without a
/// `/` at the end. `None` for anything else.
pub fn parse_milestone_address(text: &str) -> Option<(String, u64)> {
    let (scheme, rest) = text.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let parts: Vec<&str> = rest.split('/').collect();
    let [host, owner, name, kind, number] = parts[..] else {
        return None;
    };
    let name_ok = |s: &str| !s.is_empty() && !s.chars().any(char::is_whitespace);
    if !host.eq_ignore_ascii_case("github.com")
        || !kind.eq_ignore_ascii_case("milestone")
        || !name_ok(owner)
        || !name_ok(name)
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((format!("{owner}/{name}"), number.parse().ok()?))
}

/// The plan of the repos `repos` (slugs; every GitHub repo when empty) at `now`. An unknown slug
/// is [`crate::error::ConductorError::RepoNotFound`], as `conductor queue status --repo` gives it.
///
/// The whole set of open milestones is ordered, so that a line to another repo orders a repo that
/// is shown alone. Each shown repo whose data is older than 5 minutes, or was never synced, gets
/// a sync request. It never runs `gh`.
pub fn plan(
    conn: &Connection,
    config: &Config,
    repos: &[String],
    now: DateTime<Utc>,
) -> Result<Plan> {
    let mut shown: Vec<String> = Vec::new();
    for slug in repos {
        let repo = queue::find_repo(conn, config, slug)?;
        if !shown.contains(&repo.slug) {
            shown.push(repo.slug);
        }
    }
    let unfinished = queue::store::unfinished_ticket_numbers(conn)?;
    let (mut plan, ids) = {
        // One read transaction, so that the plan doesn't mix the data of two syncs.
        let tx = conn.unchecked_transaction()?;
        let known = KnownRepos::read(&tx)?;
        // The plan doesn't show `worked_here`, so it reads no started items.
        let read = read_milestones(&tx, &known, &HashSet::new())?;
        let ids: HashMap<String, String> = read
            .iter()
            .map(|(repo, list)| (list.repo.clone(), repo.row.id.clone()))
            .collect();
        (build(&known, &read, &unfinished), ids)
    };
    if !shown.is_empty() {
        plan.repos.retain(|repo| shown.contains(&repo.repo));
        plan.warnings.retain(|warning| match warning {
            PlanWarning::NotAnAddress { repo, .. }
            | PlanWarning::NotRegistered { repo, .. }
            | PlanWarning::SyncRequestFailed { repo, .. } => shown.contains(repo),
            PlanWarning::Circle { milestones } => {
                milestones.iter().any(|m| shown.contains(&m.repo))
            }
        });
    }
    for repo in &mut plan.repos {
        let stale = parse_time(&repo.synced_at).is_none_or(|at| now - at >= MAX_AGE);
        let Some(id) = ids.get(&repo.repo).filter(|_| stale) else {
            continue;
        };
        match store::request(conn, id, now) {
            Ok(()) => repo.sync_requested = true,
            Err(e) => {
                tracing::warn!("repo {}: couldn't ask for a milestone sync: {e}", repo.repo);
                plan.warnings.push(PlanWarning::SyncRequestFailed {
                    repo: repo.repo.clone(),
                    error: e.to_string(),
                });
            }
        }
    }
    Ok(plan)
}

/// An open milestone of the repo at `repo` in the list read.
struct Node<'a> {
    repo: usize,
    milestone: &'a OpenMilestone,
}

/// The plan of every repo read, with no sync requested yet. `unfinished` is `(repo ID, ticket
/// number)` of the tickets with an unfinished queue item.
fn build(
    known: &KnownRepos,
    read: &[(&KnownRepo, RepoMilestones)],
    unfinished: &HashSet<(String, String)>,
) -> Plan {
    let mut nodes: Vec<Node<'_>> = Vec::new();
    let mut index: HashMap<(usize, u64), usize> = HashMap::new();
    for (r, (_, list)) in read.iter().enumerate() {
        for milestone in &list.milestones {
            index.insert((r, milestone.number), nodes.len());
            nodes.push(Node { repo: r, milestone });
        }
    }
    let n = nodes.len();
    let slug = |r: usize| read[r].1.repo.clone();
    let reference = |i: usize| MilestoneRef {
        repo: slug(nodes[i].repo),
        number: nodes[i].milestone.number,
        title: Some(nodes[i].milestone.title.clone()),
    };

    // The lines: `preds[i]` are the open milestones that `i` comes after, `unknown[i]` those of
    // repos never synced.
    let mut preds: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut unknown: Vec<BTreeSet<(String, u64)>> = vec![BTreeSet::new(); n];
    let mut order_given = vec![false; n];
    let mut warnings = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let (from, list) = &read[node.repo];
        let description = node.milestone.description.as_deref().unwrap_or("");
        for line in parse_after_lines(description) {
            let (github_repo, number, url) = match line {
                AfterLine::Address {
                    github_repo,
                    number,
                    url,
                } => (github_repo, number, url),
                AfterLine::NotAnAddress(text) => {
                    warnings.push(PlanWarning::NotAnAddress {
                        repo: list.repo.clone(),
                        number: node.milestone.number,
                        text,
                    });
                    continue;
                }
            };
            order_given[i] = true;
            let target = known
                .find(from, &github_repo)
                .and_then(|target| read.iter().position(|(r, _)| r.row.id == target.row.id));
            let Some(t) = target else {
                warnings.push(PlanWarning::NotRegistered {
                    repo: list.repo.clone(),
                    number: node.milestone.number,
                    url,
                });
                continue;
            };
            if read[t].0.sync.synced_at.is_none() {
                unknown[i].insert((slug(t), number));
            } else if let Some(&j) = index.get(&(t, number)) {
                preds[i].insert(j);
                order_given[j] = true;
            }
            // Otherwise it isn't open after a sync that worked: it is finished.
        }
    }

    // Circles: the lines inside one aren't followed.
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, own) in preds.iter().enumerate() {
        for &j in own {
            succs[j].push(i);
        }
    }
    let comp = components(&succs);
    let count = comp.iter().max().map_or(0, |c| c + 1);
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (i, &c) in comp.iter().enumerate() {
        members[c].push(i);
    }
    let key = |i: usize| (nodes[i].repo, nodes[i].milestone.number);
    for list in &mut members {
        list.sort_by_key(|&i| key(i));
    }
    for list in &members {
        let looped = list.len() == 1 && preds[list[0]].contains(&list[0]);
        if list.len() > 1 || looped {
            let milestones = list.iter().map(|&i| reference(i)).collect();
            warnings.push(PlanWarning::Circle { milestones });
        }
    }
    for (i, own) in preds.iter_mut().enumerate() {
        own.retain(|&j| comp[j] != comp[i]);
    }

    // The order: the earliest by (slug, number) of what has nothing before it, each time.
    let mut comp_succs: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
    let mut waiting = vec![0usize; count];
    for (i, own) in preds.iter().enumerate() {
        for &j in own {
            if comp_succs[comp[j]].insert(comp[i]) {
                waiting[comp[i]] += 1;
            }
        }
    }
    let comp_key = |c: usize| key(members[c][0]);
    let mut heap: BinaryHeap<Reverse<((usize, u64), usize)>> = (0..count)
        .filter(|&c| waiting[c] == 0)
        .map(|c| Reverse((comp_key(c), c)))
        .collect();
    let mut order: Vec<usize> = Vec::with_capacity(n);
    while let Some(Reverse((_, c))) = heap.pop() {
        order.extend(&members[c]);
        for &s in &comp_succs[c] {
            waiting[s] -= 1;
            if waiting[s] == 0 {
                heap.push(Reverse((comp_key(s), s)));
            }
        }
    }

    let planned = |i: usize| {
        let (repo, list) = &read[nodes[i].repo];
        let milestone = nodes[i].milestone;
        let mut after: Vec<MilestoneRef> = preds[i].iter().map(|&j| reference(j)).collect();
        after.extend(unknown[i].iter().map(|(repo, number)| MilestoneRef {
            repo: repo.clone(),
            number: *number,
            title: None,
        }));
        after.sort_by(|a, b| (&a.repo, a.number).cmp(&(&b.repo, b.number)));
        let running = |number: u64| unfinished.contains(&(repo.row.id.clone(), number.to_string()));
        let (tickets, state) = state_of(&list.repo, milestone, &after, &running);
        PlannedMilestone {
            number: milestone.number,
            title: milestone.title.clone(),
            url: milestone.url.clone(),
            order_given: order_given[i],
            after,
            tickets,
            state,
        }
    };
    let repos = read
        .iter()
        .enumerate()
        .map(|(r, (repo, list))| {
            let milestones = repo.sync.synced_at.as_ref().map(|_| {
                let ordered = order
                    .iter()
                    .copied()
                    .filter(|&i| nodes[i].repo == r && order_given[i]);
                let rest = (0..n).filter(|&i| nodes[i].repo == r && !order_given[i]);
                ordered.chain(rest).map(&planned).collect()
            });
            RepoPlan {
                repo: list.repo.clone(),
                synced_at: list.synced_at.clone(),
                error: list.error.clone(),
                sync_requested: false,
                milestones,
            }
        })
        .collect();
    Plan { repos, warnings }
}

/// The ticket count and the state of `milestone` of the repo `slug`, which comes after `after`.
/// `running` says whether a ticket number has an unfinished queue item.
fn state_of(
    slug: &str,
    milestone: &OpenMilestone,
    after: &[MilestoneRef],
    running: &dyn Fn(u64) -> bool,
) -> (TicketCount, PlanState) {
    let counted = milestone.tickets.iter().filter(|t| !t.umbrella);
    let total = counted.clone().count();
    let closed = counted
        .filter(|t| {
            matches!(
                t.state,
                MilestoneIssueState::Done | MilestoneIssueState::NotPlanned
            )
        })
        .count();
    let tickets = TicketCount { closed, total };
    if milestone.tickets.iter().any(|t| running(t.number)) {
        return (tickets, PlanState::Running);
    }
    if total > 0 && closed == total {
        return (tickets, PlanState::Done);
    }
    let inside: HashSet<u64> = milestone.tickets.iter().map(|t| t.number).collect();
    let mut waits_for: Vec<WaitsFor> = after.iter().cloned().map(WaitsFor::Milestone).collect();
    let open = milestone
        .tickets
        .iter()
        .filter(|t| !t.umbrella && t.state == MilestoneIssueState::Open);
    for ticket in open {
        for blocker in &ticket.blockers {
            let Some(number) = blocker.number else {
                continue;
            };
            let within = blocker.repo.as_deref() == Some(slug) && inside.contains(&number);
            if blocker.state != MilestoneIssueState::Open || within {
                continue;
            }
            let shown_as = blocker.repo.as_ref().map(|repo| format!("{repo}#{number}"));
            waits_for.push(WaitsFor::Ticket {
                ticket: ticket.number,
                blocker: blocker.reference.clone(),
                shown_as,
            });
        }
    }
    if waits_for.is_empty() {
        (tickets, PlanState::Ready)
    } else {
        (tickets, PlanState::Waits { waits_for })
    }
}

/// The strongly connected component of each node of the graph `succs` (Tarjan), numbered from 0.
fn components(succs: &[Vec<usize>]) -> Vec<usize> {
    struct Tarjan<'a> {
        succs: &'a [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        comp: Vec<usize>,
        comps: usize,
    }

    fn visit(t: &mut Tarjan<'_>, v: usize) {
        t.index[v] = Some(t.next);
        t.low[v] = t.next;
        t.next += 1;
        t.stack.push(v);
        t.on_stack[v] = true;
        for k in 0..t.succs[v].len() {
            let w = t.succs[v][k];
            match t.index[w] {
                None => {
                    visit(t, w);
                    t.low[v] = t.low[v].min(t.low[w]);
                }
                Some(at) if t.on_stack[w] => t.low[v] = t.low[v].min(at),
                Some(_) => {}
            }
        }
        if t.index[v] == Some(t.low[v]) {
            while let Some(w) = t.stack.pop() {
                t.on_stack[w] = false;
                t.comp[w] = t.comps;
                if w == v {
                    break;
                }
            }
            t.comps += 1;
        }
    }

    let n = succs.len();
    let mut t = Tarjan {
        succs,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        comp: vec![0; n],
        comps: 0,
    };
    for v in 0..n {
        if t.index[v].is_none() {
            visit(&mut t, v);
        }
    }
    t.comp
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
