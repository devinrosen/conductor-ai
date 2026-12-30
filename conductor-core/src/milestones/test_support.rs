//! Store milestone data as a sync would, for tests outside the milestone module (#4581).

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::store::{self, Contents, StoredBlocker, StoredMilestone, StoredTicket};
use super::MilestoneIssueState;

/// An open milestone to store.
#[derive(Debug, Clone)]
pub struct SeedMilestone {
    pub number: u64,
    pub title: String,
    pub description: Option<String>,
    pub url: String,
}

impl SeedMilestone {
    /// The milestone `number` of the GitHub repo `github_repo` (`owner/name`), with its address.
    pub fn new(github_repo: &str, number: u64, title: &str, description: Option<&str>) -> Self {
        SeedMilestone {
            number,
            title: title.to_string(),
            description: description.map(str::to_string),
            url: format!("https://github.com/{github_repo}/milestone/{number}"),
        }
    }
}

/// A ticket to store in a milestone.
#[derive(Debug, Clone)]
pub struct SeedTicket {
    pub number: u64,
    pub milestone: u64,
    pub state: MilestoneIssueState,
    pub umbrella: bool,
    pub blockers: Vec<SeedBlocker>,
}

impl SeedTicket {
    /// Ticket `number` of the milestone `milestone`, in `state`, no umbrella and with no blockers.
    pub fn new(number: u64, milestone: u64, state: MilestoneIssueState) -> Self {
        SeedTicket {
            number,
            milestone,
            state,
            umbrella: false,
            blockers: Vec::new(),
        }
    }

    pub fn umbrella(mut self) -> Self {
        self.umbrella = true;
        self
    }

    pub fn blocked_by(mut self, blocker: SeedBlocker) -> Self {
        self.blockers.push(blocker);
        self
    }
}

/// A blocker of a ticket to store.
#[derive(Debug, Clone)]
pub struct SeedBlocker {
    /// `owner/name` of its repo.
    pub github_repo: Option<String>,
    pub number: Option<u64>,
    pub state: MilestoneIssueState,
    pub reference: String,
}

impl SeedBlocker {
    /// Issue `number` of `github_repo` (`owner/name`) in `state`, named `owner/name#N` in
    /// lowercase.
    pub fn new(github_repo: &str, number: u64, state: MilestoneIssueState) -> Self {
        SeedBlocker {
            github_repo: Some(github_repo.to_string()),
            number: Some(number),
            state,
            reference: format!("{}#{number}", github_repo.to_lowercase()),
        }
    }
}

/// Give the repo `repo_id` the GitHub remote of `github_repo` (`owner/name`), from which its
/// tickets come when it has no issue source.
pub fn set_github(conn: &Connection, repo_id: &str, github_repo: &str) {
    let url = format!("https://github.com/{github_repo}.git");
    crate::repo::set_remote_url(conn, repo_id, &url).unwrap();
}

/// Store `milestones` and `tickets` as a sync of the repo `repo_id` (`github_repo` on GitHub) that
/// started at `at` and worked.
pub fn store_synced(
    conn: &Connection,
    repo_id: &str,
    github_repo: &str,
    milestones: &[SeedMilestone],
    tickets: &[SeedTicket],
    at: DateTime<Utc>,
) {
    let contents = Contents {
        milestones: milestones
            .iter()
            .map(|m| StoredMilestone {
                number: m.number,
                title: m.title.clone(),
                description: m.description.clone(),
                url: m.url.clone(),
            })
            .collect(),
        tickets: tickets
            .iter()
            .map(|t| StoredTicket {
                number: t.number,
                milestone_number: t.milestone,
                title: format!("Issue {}", t.number),
                body: String::new(),
                url: format!("https://github.com/{github_repo}/issues/{}", t.number),
                state: t.state,
                labels: Vec::new(),
                umbrella: t.umbrella,
                part_of: None,
            })
            .collect(),
        blockers: tickets
            .iter()
            .flat_map(|t| {
                t.blockers.iter().map(|b| StoredBlocker {
                    ticket_number: t.number,
                    reference: b.reference.clone(),
                    github_repo: b.github_repo.clone(),
                    number: b.number,
                    title: None,
                    state: b.state,
                    milestone: None,
                    error: None,
                })
            })
            .collect(),
    };
    store::start(conn, repo_id, at).unwrap();
    store::save(conn, repo_id, github_repo, &contents, at).unwrap();
}

/// Record a sync of the repo `repo_id` that started at `at` and failed with `error`. What is
/// stored stays.
pub fn store_failed(conn: &Connection, repo_id: &str, error: &str, at: DateTime<Utc>) {
    store::start(conn, repo_id, at).unwrap();
    store::fail(conn, repo_id, error).unwrap();
}
