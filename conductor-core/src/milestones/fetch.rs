//! Fetches a repo's open milestones from GitHub, with their issues and what blocks those.
//!
//! One GraphQL query gets the first page of everything, and the next ones ask for all further
//! pages at once. Then the issues that only a body names as a blocker are looked up. A part of an
//! answer that is missing fails the sync, so that a gap never replaces what is stored. The one
//! exception is a blocker that GitHub doesn't let this account read.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::Connection;
use serde_json::Value;

use super::store::{Contents, StoredBlocker, StoredMilestone, StoredTicket};
use super::{MilestoneIssueState, MilestoneLabel};
use crate::error::{ConductorError, Result};
use crate::github_deps::{
    build_issues_query, dep_issue_key, issue_info_at, parse_body_in, split_too_big, DepRef,
    IssueInfo, IssueKey, IssueState, PartHeader, GRAPHQL_CHUNK,
};
use crate::tickets::{
    build_part_index, find_repo_by_remote, umbrella_numbers, BlockerRef, PartIndex,
};

/// Asks GitHub one GraphQL query.
type Run<'a> = dyn FnMut(&str) -> Result<Value> + 'a;

/// A part of an answer, or what is missing in it.
type Parsed<T> = std::result::Result<T, String>;

/// The label that makes an issue an umbrella.
const UMBRELLA_LABEL: &str = "umbrella";

const NOT_AN_ISSUE: &str = "GitHub has no such issue, or this account can't read it";

/// The open milestones of `owner/name`, the GitHub repo of `repo_id`, and the repo's name as GitHub
/// gives it.
pub(super) fn fetch(
    conn: &Connection,
    repo_id: &str,
    owner: &str,
    name: &str,
    run: &mut Run<'_>,
) -> Result<(String, Contents)> {
    let fetched = fetch_pages(owner, name, run)?;
    let contents = resolve(conn, repo_id, &fetched, run)?;
    Ok((fetched.github_repo, contents))
}

/// An issue that blocks another, as far as it is known.
#[derive(Debug, Clone)]
struct Issue {
    /// `owner/name`, as GitHub writes it if it could be read.
    repo: String,
    number: u64,
    title: Option<String>,
    state: MilestoneIssueState,
    milestone: Option<String>,
    error: Option<String>,
}

impl MilestoneIssueState {
    /// The state of an issue that is open, done or not planned. `None` for any other.
    fn of_issue(state: &IssueState) -> Option<Self> {
        match state {
            IssueState::Open => Some(Self::Open),
            IssueState::Completed => Some(Self::Done),
            IssueState::NotPlanned => Some(Self::NotPlanned),
            IssueState::NotAnIssue | IssueState::Unknown => None,
        }
    }
}

impl Issue {
    fn new(repo: String, number: u64, info: IssueInfo, milestone: Option<String>) -> Self {
        let (state, error) = match MilestoneIssueState::of_issue(&info.state) {
            Some(state) => (state, None),
            None if info.state == IssueState::NotAnIssue => {
                (MilestoneIssueState::Unknown, Some(NOT_AN_ISSUE.to_string()))
            }
            None => (MilestoneIssueState::Unknown, info.error),
        };
        Issue {
            repo,
            number,
            title: info.title,
            state,
            milestone,
            error,
        }
    }

    fn key(&self) -> IssueKey {
        let (owner, name) = self.repo.split_once('/').unwrap_or(("", &self.repo));
        IssueKey::new(owner, name, self.number)
    }

    fn blocks(&self, ticket_number: u64) -> StoredBlocker {
        StoredBlocker {
            ticket_number,
            reference: self.key().to_string(),
            github_repo: Some(self.repo.clone()),
            // A body can name any number, and SQLite holds none this big.
            number: Some(self.number).filter(|n| i64::try_from(*n).is_ok()),
            title: self.title.clone(),
            state: self.state,
            milestone: self.milestone.clone(),
            error: self.error.clone(),
        }
    }
}

/// A blocker of which nothing says which issue it is.
fn unnamed_blocker(ticket_number: u64, reference: BlockerRef, error: &str) -> StoredBlocker {
    StoredBlocker {
        ticket_number,
        reference: reference.to_string(),
        github_repo: None,
        number: None,
        title: None,
        state: MilestoneIssueState::Unknown,
        milestone: None,
        error: Some(error.to_string()),
    }
}

// ── The pages ───────────────────────────────────────────────────────────────

/// An issue of a milestone.
struct Ticket {
    milestone: u64,
    title: String,
    body: String,
    url: String,
    state: MilestoneIssueState,
    labels: Vec<MilestoneLabel>,
    /// GitHub's "blocked by" list.
    relation: Vec<Issue>,
    /// How many entries GitHub says the list has.
    relation_total: u64,
    /// The list has an entry without an issue.
    hidden_entry: bool,
}

impl Ticket {
    /// The "blocked by" list has entries that this account can't read.
    fn has_unreadable_link(&self) -> bool {
        // An entry can come twice when the list changed between two pages.
        let read: HashSet<IssueKey> = self.relation.iter().map(Issue::key).collect();
        self.hidden_entry || (read.len() as u64) < self.relation_total
    }
}

/// What the pages hold. An issue that moved while they were read can come twice: the last one wins.
#[derive(Default)]
struct Fetched {
    github_repo: String,
    milestones: BTreeMap<u64, StoredMilestone>,
    tickets: BTreeMap<u64, Ticket>,
}

/// A page to ask for: the first milestones, or what comes after a cursor.
enum Page {
    Milestones { after: Option<String> },
    Issues { milestone: u64, after: String },
    Blockers { issue: u64, after: String },
}

/// The most pages of each kind in one query. A page of milestones has up to 151,010 nodes and one
/// of issues up to 15,100, and GitHub allows 500,000 in a query.
const MAX_MILESTONE_PAGES: usize = 1;
const MAX_ISSUE_PAGES: usize = 20;
const MAX_BLOCKER_PAGES: usize = 100;

const BLOCKER_FIELDS: &str = "totalCount pageInfo { hasNextPage endCursor } \
    nodes { number title state stateReason milestone { title } repository { nameWithOwner } }";

/// ` after:"<cursor>",`, or nothing for the first page.
fn after_argument(after: Option<&str>) -> String {
    after.map_or(String::new(), |cursor| format!(" after:{cursor:?},"))
}

/// The `issues` field of a milestone. In the order they were created, so that a new one can only
/// come at the end.
fn issues_field(after: Option<&str>) -> String {
    format!(
        "issues(first:100,{} orderBy:{{field:CREATED_AT, direction:ASC}}) {{ \
         pageInfo {{ hasNextPage endCursor }} \
         nodes {{ number title url body state stateReason \
         labels(first:100) {{ nodes {{ name color }} }} \
         blockedBy(first:50) {{ {BLOCKER_FIELDS} }} }} }}",
        after_argument(after)
    )
}

impl Page {
    /// The field of the repository that has this page.
    fn field(&self) -> String {
        match self {
            Page::Milestones { after } => format!(
                "milestones(states: OPEN, first:10,{} \
                 orderBy:{{field:NUMBER, direction:ASC}}) {{ \
                 pageInfo {{ hasNextPage endCursor }} \
                 nodes {{ number title description url {} }} }}",
                after_argument(after.as_deref()),
                issues_field(None)
            ),
            Page::Issues { milestone, after } => {
                format!(
                    "milestone(number:{milestone}) {{ {} }}",
                    issues_field(Some(after))
                )
            }
            Page::Blockers { issue, after } => format!(
                "issue(number:{issue}) {{ blockedBy(first:50, after:{after:?}) {{ {BLOCKER_FIELDS} }} }}"
            ),
        }
    }
}

/// The query for `pages`, each as the field `p<i>` by its place.
fn pages_query(owner: &str, name: &str, pages: &[Page]) -> String {
    let fields: String = pages
        .iter()
        .enumerate()
        .map(|(i, page)| format!("p{i}: {} ", page.field()))
        .collect();
    format!("query {{ repository(owner:{owner:?}, name:{name:?}) {{ nameWithOwner {fields}}} }}")
}

/// Take from `open` as many pages as one query may have.
fn take_pages(open: &mut Vec<Page>) -> Vec<Page> {
    let mut room = [MAX_MILESTONE_PAGES, MAX_ISSUE_PAGES, MAX_BLOCKER_PAGES];
    let (taken, left) = std::mem::take(open).into_iter().partition(|page| {
        let room = match page {
            Page::Milestones { .. } => &mut room[0],
            Page::Issues { .. } => &mut room[1],
            Page::Blockers { .. } => &mut room[2],
        };
        let fits = *room > 0;
        *room = room.saturating_sub(1);
        fits
    });
    *open = left;
    taken
}

fn fetch_pages(owner: &str, name: &str, run: &mut Run<'_>) -> Result<Fetched> {
    let mut fetched = Fetched::default();
    let mut open = vec![Page::Milestones { after: None }];
    while !open.is_empty() {
        let pages = take_pages(&mut open);
        let answer = run(&pages_query(owner, name, &pages))?;
        let read = fetched.read(&answer["data"]["repository"], &pages, &mut open);
        read.map_err(|missing| {
            let why = answer["errors"][0]["message"].as_str();
            ConductorError::TicketSync(format!(
                "{}: GitHub's answer lacks {missing}",
                why.unwrap_or("incomplete answer")
            ))
        })?;
    }
    Ok(fetched)
}

fn text(node: &Value, field: &str, of: &str) -> Parsed<String> {
    let text = node[field].as_str().map(str::to_string);
    text.ok_or_else(|| format!("the {field} of {of}"))
}

fn nodes<'a>(connection: &'a Value, what: &str) -> Parsed<&'a Vec<Value>> {
    connection["nodes"]
        .as_array()
        .ok_or_else(|| what.to_string())
}

/// The cursor of the page after this one of `connection`, which came after `after`.
fn next_cursor(connection: &Value, what: &str, after: Option<&str>) -> Parsed<Option<String>> {
    let info = &connection["pageInfo"];
    match info["hasNextPage"].as_bool() {
        Some(false) => Ok(None),
        // The same cursor again would never end.
        Some(true) => match info["endCursor"].as_str() {
            Some(cursor) if Some(cursor) != after => Ok(Some(cursor.to_string())),
            _ => Err(format!("the next page of {what}")),
        },
        None => Err(format!("the page info of {what}")),
    }
}

impl Fetched {
    /// Read the answer to `pages`, and add the pages that follow to `open`.
    fn read(&mut self, repo: &Value, pages: &[Page], open: &mut Vec<Page>) -> Parsed<()> {
        self.github_repo = text(repo, "nameWithOwner", "the repository")?;
        for (i, page) in pages.iter().enumerate() {
            let field = &repo[format!("p{i}")];
            match page {
                Page::Milestones { after } => {
                    self.read_milestones(field, after.as_deref(), open)?;
                }
                Page::Issues { milestone, after } => {
                    self.read_issues(&field["issues"], *milestone, Some(after), open)?;
                }
                Page::Blockers { issue, after } => {
                    let blocked_by = &field["blockedBy"];
                    if let Some(ticket) = self.tickets.get_mut(issue) {
                        ticket.read_blockers(blocked_by, *issue, Some(after), open)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn read_milestones(
        &mut self,
        connection: &Value,
        after: Option<&str>,
        open: &mut Vec<Page>,
    ) -> Parsed<()> {
        let what = "the milestones";
        for node in nodes(connection, what)? {
            let number = node["number"].as_u64().ok_or("a milestone")?;
            let of = format!("milestone {number}");
            let milestone = StoredMilestone {
                number,
                title: text(node, "title", &of)?,
                description: node["description"].as_str().map(str::to_string),
                url: text(node, "url", &of)?,
            };
            self.milestones.insert(number, milestone);
            self.read_issues(&node["issues"], number, None, open)?;
        }
        if let Some(cursor) = next_cursor(connection, what, after)? {
            open.push(Page::Milestones {
                after: Some(cursor),
            });
        }
        Ok(())
    }

    fn read_issues(
        &mut self,
        connection: &Value,
        milestone: u64,
        after: Option<&str>,
        open: &mut Vec<Page>,
    ) -> Parsed<()> {
        let what = format!("the issues of milestone {milestone}");
        for node in nodes(connection, &what)? {
            let number = node["number"]
                .as_u64()
                .ok_or_else(|| format!("an issue of milestone {milestone}"))?;
            let of = format!("issue #{number}");
            let state = MilestoneIssueState::of_issue(&IssueInfo::from_node(node).state)
                .ok_or_else(|| format!("the state of {of}"))?;
            let mut labels = Vec::new();
            for label in nodes(&node["labels"], &format!("the labels of {of}"))? {
                labels.push(MilestoneLabel {
                    name: text(label, "name", &format!("a label of {of}"))?,
                    color: label["color"].as_str().map(str::to_string),
                });
            }
            let mut ticket = Ticket {
                milestone,
                title: text(node, "title", &of)?,
                body: text(node, "body", &of)?,
                url: text(node, "url", &of)?,
                state,
                labels,
                relation: Vec::new(),
                relation_total: 0,
                hidden_entry: false,
            };
            ticket.read_blockers(&node["blockedBy"], number, None, open)?;
            self.tickets.insert(number, ticket);
        }
        if let Some(after) = next_cursor(connection, &what, after)? {
            open.push(Page::Issues { milestone, after });
        }
        Ok(())
    }
}

impl Ticket {
    fn read_blockers(
        &mut self,
        connection: &Value,
        issue: u64,
        after: Option<&str>,
        open: &mut Vec<Page>,
    ) -> Parsed<()> {
        let what = format!("the blockers of issue #{issue}");
        for node in nodes(connection, &what)? {
            let repo = node["repository"]["nameWithOwner"].as_str();
            match (node["number"].as_u64(), repo) {
                (Some(number), Some(repo)) => self.relation.push(Issue::new(
                    repo.to_string(),
                    number,
                    IssueInfo::from_node(node),
                    node["milestone"]["title"].as_str().map(str::to_string),
                )),
                _ => self.hidden_entry = true,
            }
        }
        self.relation_total = connection["totalCount"].as_u64().unwrap_or(0);
        if let Some(after) = next_cursor(connection, &what, after)? {
            open.push(Page::Blockers { issue, after });
        }
        Ok(())
    }
}

// ── The blockers ────────────────────────────────────────────────────────────

/// What a body names as a blocker.
enum Named {
    Issue(IssueKey),
    /// No issue is that part of the umbrella.
    NoPart {
        part: u32,
        error: &'static str,
    },
}

/// Turn the pages into what is stored: find the issues that the bodies name, and which tickets are
/// umbrellas.
fn resolve(
    conn: &Connection,
    repo_id: &str,
    fetched: &Fetched,
    run: &mut Run<'_>,
) -> Result<Contents> {
    let own = fetched.github_repo.split_once('/').ok_or_else(|| {
        ConductorError::TicketSync(format!(
            "unexpected name of a repository: {:?}",
            fetched.github_repo
        ))
    })?;
    let bodies: BTreeMap<u64, (Option<PartHeader>, Vec<DepRef>)> = fetched
        .tickets
        .iter()
        .map(|(number, ticket)| (*number, parse_body_in(&ticket.body, Some(own))))
        .collect();

    let mut parts = Parts::new(conn, repo_id, own, &bodies);
    let mut named: HashMap<u64, Vec<Named>> = HashMap::new();
    for (number, (header, refs)) in &bodies {
        let mut found = Vec::with_capacity(refs.len());
        for dep in refs {
            found.push(match dep {
                DepRef::Part { part } => parts.find(header.as_ref(), *part)?,
                DepRef::Issue { .. } => match dep_issue_key(dep, own) {
                    Some(key) => Named::Issue(key),
                    None => continue,
                },
            });
        }
        named.insert(*number, found);
    }

    let known = known_issues(fetched, &named, run)?;
    let named_as_umbrella = umbrella_numbers(conn, repo_id)?;
    let mut contents = Contents {
        milestones: fetched.milestones.values().cloned().collect(),
        ..Contents::default()
    };
    for (&number, ticket) in &fetched.tickets {
        let relation = ticket.relation.iter().map(|issue| issue.blocks(number));
        let unreadable = ticket.has_unreadable_link().then(|| {
            unnamed_blocker(
                number,
                BlockerRef::UnreadableLink,
                "GitHub lists a blocker that this account can't read",
            )
        });
        let body = named[&number].iter().filter_map(|named| match named {
            Named::Issue(key) => known.get(key).map(|issue| issue.blocks(number)),
            Named::NoPart { part, error } => {
                Some(unnamed_blocker(number, BlockerRef::Part(*part), error))
            }
        });
        // The relation comes first and wins over a body line that names the same issue. A ticket
        // never blocks itself.
        let mut seen = HashSet::from([IssueKey::new(own.0, own.1, number).to_string()]);
        for blocker in relation.chain(unreadable).chain(body) {
            if seen.insert(blocker.reference.clone()) {
                contents.blockers.push(blocker);
            }
        }

        let has_label = |l: &MilestoneLabel| l.name.eq_ignore_ascii_case(UMBRELLA_LABEL);
        let header = bodies[&number].0.as_ref();
        contents.tickets.push(StoredTicket {
            number,
            milestone_number: ticket.milestone,
            title: ticket.title.clone(),
            body: ticket.body.clone(),
            url: ticket.url.clone(),
            state: ticket.state,
            labels: ticket.labels.clone(),
            umbrella: ticket.labels.iter().any(has_label) || named_as_umbrella.contains(&number),
            part_of: header.map(|header| umbrella_key(header, own).to_string()),
        });
    }
    Ok(contents)
}

/// The repo (`owner`, `name`) that `header` names the umbrella in: `own` when it writes `#U` short.
fn umbrella_repo<'a>(header: &'a PartHeader, own: (&'a str, &'a str)) -> (&'a str, &'a str) {
    header
        .umbrella_repo
        .as_ref()
        .map_or(own, |(owner, name)| (owner.as_str(), name.as_str()))
}

/// The issue that `header`, in a ticket of the repo `own`, names as the umbrella.
fn umbrella_key(header: &PartHeader, own: (&str, &str)) -> IssueKey {
    let (owner, name) = umbrella_repo(header, own);
    IssueKey::new(owner, name, header.umbrella)
}

/// Finds the issue that is `part k` of an umbrella.
struct Parts<'a> {
    conn: &'a Connection,
    repo_id: &'a str,
    own: (&'a str, &'a str),
    /// The fetched issue with the lowest number for each part.
    fetched: HashMap<(IssueKey, u32), u64>,
    /// The parts among the synced tickets, by repo ID. Read when first needed.
    synced: HashMap<String, PartIndex>,
}

impl<'a> Parts<'a> {
    fn new(
        conn: &'a Connection,
        repo_id: &'a str,
        own: (&'a str, &'a str),
        bodies: &BTreeMap<u64, (Option<PartHeader>, Vec<DepRef>)>,
    ) -> Self {
        let mut fetched = HashMap::new();
        for (number, (header, _)) in bodies {
            if let Some(header) = header {
                fetched
                    .entry((umbrella_key(header, own), header.part))
                    .or_insert(*number);
            }
        }
        Parts {
            conn,
            repo_id,
            own,
            fetched,
            synced: HashMap::new(),
        }
    }

    /// `part` of the umbrella in a ticket's `header`: among the fetched issues, else among the
    /// synced tickets, which also have those outside the open milestones.
    fn find(&mut self, header: Option<&PartHeader>, part: u32) -> Result<Named> {
        let Some(header) = header else {
            let error = "the ticket has no `Part k/M of #U` header that says of which umbrella";
            return Ok(Named::NoPart { part, error });
        };
        let (own_owner, own_name) = self.own;
        if let Some(number) = self.fetched.get(&(umbrella_key(header, self.own), part)) {
            return Ok(Named::Issue(IssueKey::new(own_owner, own_name, *number)));
        }
        let (owner, name) = umbrella_repo(header, self.own);
        let is_own = owner.eq_ignore_ascii_case(own_owner) && name.eq_ignore_ascii_case(own_name);
        let repo_id = if is_own {
            Some(self.repo_id.to_string())
        } else {
            find_repo_by_remote(self.conn, owner, name)?
        };
        if let Some(repo_id) = repo_id {
            if !self.synced.contains_key(&repo_id) {
                let index = build_part_index(self.conn, &repo_id)?;
                self.synced.insert(repo_id.clone(), index);
            }
            let index = &self.synced[&repo_id];
            // The index has the repo as each body writes it, and `#U` can be written in full.
            let as_written = index.get(&(header.umbrella, part, header.umbrella_repo.clone()));
            let in_short = || index.get(&(header.umbrella, part, None)).filter(|_| is_own);
            let ticket = as_written.or_else(in_short).and_then(|t| t.first());
            if let Some(number) = ticket.and_then(|(_, source_id)| source_id.parse().ok()) {
                return Ok(Named::Issue(IssueKey::new(owner, name, number)));
            }
        }
        let error = "no issue in an open milestone and no synced ticket is this part";
        Ok(Named::NoPart { part, error })
    }
}

/// What is known of each issue that a body names: from the pages, or else looked up.
fn known_issues(
    fetched: &Fetched,
    named: &HashMap<u64, Vec<Named>>,
    run: &mut Run<'_>,
) -> Result<HashMap<IssueKey, Issue>> {
    let mut known: HashMap<IssueKey, Issue> = HashMap::new();
    for issue in fetched.tickets.values().flat_map(|t| &t.relation) {
        known.insert(issue.key(), issue.clone());
    }
    for (number, ticket) in &fetched.tickets {
        let milestone = fetched.milestones.get(&ticket.milestone);
        let issue = Issue {
            repo: fetched.github_repo.clone(),
            number: *number,
            title: Some(ticket.title.clone()),
            state: ticket.state,
            milestone: milestone.map(|m| m.title.clone()),
            error: None,
        };
        known.insert(issue.key(), issue);
    }

    // Sorted, so that the same tickets give the same queries.
    let mut outside: Vec<IssueKey> = named
        .values()
        .flatten()
        .filter_map(|named| match named {
            Named::Issue(key) if !known.contains_key(key) => Some(key.clone()),
            _ => None,
        })
        .collect();
    outside.sort_by_key(IssueKey::to_string);
    outside.dedup();
    let (askable, too_big) = split_too_big(&outside);
    for key in too_big {
        let repo = format!("{}/{}", key.owner, key.name);
        let issue = Issue::new(repo, key.number, IssueInfo::not_an_issue(), None);
        known.insert(key, issue);
    }
    for keys in askable.chunks(GRAPHQL_CHUNK) {
        let query = build_issues_query(keys, " nameWithOwner", " milestone { title }");
        let answer = run(&query)?;
        for (i, key) in keys.iter().enumerate() {
            let repo = &answer["data"][format!("r{i}")];
            // GitHub follows a rename, so its own name for the repo can be another.
            let name = repo["nameWithOwner"].as_str().map(str::to_string);
            let name = name.unwrap_or_else(|| format!("{}/{}", key.owner, key.name));
            let milestone = repo["issue"]["milestone"]["title"].as_str();
            let milestone = milestone.map(str::to_string);
            let issue = Issue::new(name, key.number, issue_info_at(&answer, i), milestone);
            known.insert(key.clone(), issue);
        }
    }
    Ok(known)
}
