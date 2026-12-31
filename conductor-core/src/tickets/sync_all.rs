//! The ticket sync of every registered repo, which the API server's timer and the TUI both run.
//!
//! A round lists the repos and syncs each one's issue sources. For each source, the tickets are
//! fetched in full before anything is written, so `gh` or `acli` never runs while this
//! connection holds a write lock. A failing repo or source is reported in the round and the
//! others go on.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{TicketInput, TicketSyncer};
use crate::config::Config;
use crate::error::Result;
use crate::github;
use crate::issue_source::{GitHubConfig, IssueSourceManager};
use crate::repo::{Repo, RepoManager};
use crate::ticket_source::TicketSource;

/// What one source's sync did to the repo's tickets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceCounts {
    /// Tickets the source returned and that were upserted.
    pub synced: usize,
    /// Tickets new to the database.
    pub added: usize,
    /// Tickets marked closed because the source no longer returned them.
    pub closed: usize,
    /// Worktrees of closed tickets marked merged and removed.
    pub merged: usize,
    /// Non-fatal failures of the cleanup after the upsert (closing missing tickets, marking
    /// worktrees merged) and of a GitHub source's read of its closed issues, each a line the
    /// caller can show. The counts above are 0 for a step that failed.
    pub warnings: Vec<String>,
}

/// The step of a source's sync that its result is from, so a caller can tell a failure apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceStep {
    /// Listing the repo's issue sources, which failed: no source of the repo was synced.
    ListSources,
    /// Building the source from its stored config, which failed: it was not fetched.
    BuildSource,
    /// Fetching the source's tickets and writing them.
    Sync,
}

/// The sync of one source of one repo.
#[derive(Debug, Clone)]
pub struct SourceSync {
    pub repo_id: String,
    pub repo_slug: String,
    /// The source's type as stored (`github`, `jira`, …), also when it couldn't be built.
    pub source_type: String,
    /// The step `result` is from: [`SourceStep::Sync`] for every success.
    pub step: SourceStep,
    pub result: std::result::Result<SourceCounts, String>,
}

/// The sources a round synced, in order.
#[derive(Debug, Clone, Default)]
pub struct SyncRound {
    pub sources: Vec<SourceSync>,
}

impl SyncRound {
    /// Whether a ticket was added or closed: what `/api/milestones` would show differently.
    pub fn changed(&self) -> bool {
        self.sources
            .iter()
            .any(|s| matches!(&s.result, Ok(c) if c.added > 0 || c.closed > 0))
    }
}

/// The repo a sync is for.
#[derive(Debug, Clone, Copy)]
pub struct RepoTarget<'a> {
    pub id: &'a str,
    pub slug: &'a str,
    pub remote_url: &'a str,
}

impl<'a> From<&'a Repo> for RepoTarget<'a> {
    fn from(repo: &'a Repo) -> Self {
        Self {
            id: &repo.id,
            slug: &repo.slug,
            remote_url: &repo.remote_url,
        }
    }
}

/// The I/O of a round that is not the database, which tests stub.
pub trait TicketFetch {
    /// The GitHub token for the repos of `repo_owner`, or `None` for `gh`'s own.
    fn token(&self, config: &Config, repo_owner: &str) -> Option<String>;
    /// The repo's remote after healing a GitHub rename, or `remote_url` when it can't be checked.
    fn current_remote(
        &self,
        conn: &Connection,
        repo: RepoTarget<'_>,
        token: Option<&str>,
    ) -> String;
    /// All the tickets of `source`.
    fn fetch(&self, source: &TicketSource, token: Option<&str>) -> Result<Vec<TicketInput>>;
    /// The issues of the GitHub source `source` closed since `since`, every page of them, each
    /// with its dates (#4632). Any failed page fails the whole read. Only called for a GitHub
    /// source.
    fn fetch_closed(
        &self,
        source: &TicketSource,
        since: DateTime<Utc>,
        token: Option<&str>,
    ) -> Result<Vec<TicketInput>>;
}

/// The real [`TicketFetch`]: the GitHub App token, the rename check and the source's own sync.
pub struct LiveFetch;

impl TicketFetch for LiveFetch {
    fn token(&self, config: &Config, repo_owner: &str) -> Option<String> {
        crate::github_app::resolve_named_app_token(config, None, repo_owner, "github-issues-sync")
            .token()
            .map(str::to_string)
    }

    fn current_remote(
        &self,
        conn: &Connection,
        repo: RepoTarget<'_>,
        token: Option<&str>,
    ) -> String {
        super::heal_github_rename_or_keep(conn, repo.id, repo.slug, repo.remote_url, token)
    }

    fn fetch(&self, source: &TicketSource, token: Option<&str>) -> Result<Vec<TicketInput>> {
        source.sync(token)
    }

    fn fetch_closed(
        &self,
        source: &TicketSource,
        since: DateTime<Utc>,
        token: Option<&str>,
    ) -> Result<Vec<TicketInput>> {
        match source {
            TicketSource::GitHub(cfg) => {
                github::read_closed_issues_live(&cfg.owner, &cfg.repo, &rfc3339(since), token)
            }
            _ => Ok(Vec::new()),
        }
    }
}

/// Sync every registered repo from its issue sources with [`LiveFetch`].
///
/// `on_source` is called after each source; `ControlFlow::Break` ends the round there. Only a
/// failure to list the repos is an error: a failing repo or source is in the round.
pub fn sync_all_repos(
    conn: &Connection,
    config: &Config,
    on_source: impl FnMut(&SourceSync) -> ControlFlow<()>,
) -> Result<SyncRound> {
    sync_all_repos_with(conn, config, &LiveFetch, on_source)
}

/// [`sync_all_repos`] with the fetch given.
pub fn sync_all_repos_with(
    conn: &Connection,
    config: &Config,
    fetch: &(impl TicketFetch + ?Sized),
    mut on_source: impl FnMut(&SourceSync) -> ControlFlow<()>,
) -> Result<SyncRound> {
    let repos = RepoManager::new(conn, config).list()?;
    Ok(sync_repos(&repos, |repo| {
        let mut out = Vec::new();
        let flow = sync_repo_sources(
            conn,
            config,
            RepoTarget::from(repo),
            fetch,
            &mut on_source,
            &mut out,
        );
        (flow, out)
    }))
}

/// The round of `repos`, in order: each repo is synced by `sync_one`, which returns the syncs of
/// its sources and whether to go on. `ControlFlow::Break` ends the round after that repo.
///
/// The loop and the counting of a round, for the callers that sync a repo their own way, such as
/// the API server, which joins a sync already running.
pub fn sync_repos<'a>(
    repos: impl IntoIterator<Item = &'a Repo>,
    mut sync_one: impl FnMut(&'a Repo) -> (ControlFlow<()>, Vec<SourceSync>),
) -> SyncRound {
    let mut round = SyncRound::default();
    for repo in repos {
        let (flow, sources) = sync_one(repo);
        round.sources.extend(sources);
        if flow.is_break() {
            break;
        }
    }
    round
}

/// Sync one repo's sources, pushing each one's [`SourceSync`] onto `out` and passing it to
/// `on_source`.
///
/// First heals a GitHub rename, so that the sources and the no-sources fallback sync under the
/// repo's current name. A repo without sources is synced from the GitHub repo of its remote,
/// and not at all when its remote is not on GitHub.
pub fn sync_repo_sources(
    conn: &Connection,
    config: &Config,
    repo: RepoTarget<'_>,
    fetch: &(impl TicketFetch + ?Sized),
    on_source: &mut impl FnMut(&SourceSync) -> ControlFlow<()>,
    out: &mut Vec<SourceSync>,
) -> ControlFlow<()> {
    let owner = github::parse_github_remote(repo.remote_url)
        .map(|(o, _)| o)
        .unwrap_or_default();
    let token = fetch.token(config, &owner);
    let token = token.as_deref();
    let remote_url = fetch.current_remote(conn, repo, token);

    let stored = match IssueSourceManager::new(conn).list(repo.id) {
        Ok(stored) => stored,
        Err(e) => {
            let sync = SourceSync {
                repo_id: repo.id.to_string(),
                repo_slug: repo.slug.to_string(),
                source_type: "issue sources".to_string(),
                step: SourceStep::ListSources,
                result: Err(format!(
                    "listing issue sources of {} failed: {e}",
                    repo.slug
                )),
            };
            let flow = on_source(&sync);
            out.push(sync);
            return flow;
        }
    };
    let sources: Vec<(String, std::result::Result<TicketSource, String>)> = if stored.is_empty() {
        match github::parse_github_remote(&remote_url) {
            Some((owner, name)) => vec![(
                "github".to_string(),
                Ok(TicketSource::GitHub(GitHubConfig { owner, repo: name })),
            )],
            None => Vec::new(),
        }
    } else {
        stored
            .iter()
            .map(|s| {
                (
                    s.source_type.clone(),
                    TicketSource::from_issue_source(s).map_err(|e| e.to_string()),
                )
            })
            .collect()
    };

    let syncer = TicketSyncer::new(conn).with_hooks(config.notify_hooks());
    for (source_type, source) in sources {
        let (step, result) = match source {
            Ok(ts) => {
                let mut result = apply_source(
                    conn,
                    &syncer,
                    repo.id,
                    repo.slug,
                    ts.source_type_str(),
                    || fetch.fetch(&ts, token),
                );
                if let (Ok(counts), TicketSource::GitHub(_)) = (&mut result, &ts) {
                    if let Err(e) = read_closed(conn, &syncer, repo.id, |since| {
                        fetch.fetch_closed(&ts, since, token)
                    }) {
                        tracing::warn!("reading the closed issues of {} failed: {e}", repo.slug);
                        counts
                            .warnings
                            .push(format!("reading the closed issues failed: {e}"));
                    }
                }
                (SourceStep::Sync, result)
            }
            Err(e) => (SourceStep::BuildSource, Err(e)),
        };
        let sync = SourceSync {
            repo_id: repo.id.to_string(),
            repo_slug: repo.slug.to_string(),
            source_type,
            step,
            result,
        };
        let flow = on_source(&sync);
        out.push(sync);
        if flow.is_break() {
            return ControlFlow::Break(());
        }
    }
    ControlFlow::Continue(())
}

/// Sync one repo's sources, all of them: [`sync_repo_sources`] without a stop.
pub fn sync_repo(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    fetch: &(impl TicketFetch + ?Sized),
) -> Vec<SourceSync> {
    let mut out = Vec::new();
    let _ = sync_repo_sources(
        conn,
        config,
        RepoTarget::from(repo),
        fetch,
        &mut |_: &SourceSync| ControlFlow::Continue(()),
        &mut out,
    );
    out
}

/// What the sync of one repo did, for a person or a client: `POST /api/tickets/sync` answers one
/// per repo.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSyncSummary {
    /// The repo's slug.
    pub repo: String,
    pub repo_id: String,
    /// Tickets the sources that succeeded returned and that were upserted.
    pub synced: usize,
    /// Tickets new to the database.
    pub added: usize,
    /// Tickets marked closed because their source no longer returned them.
    pub closed: usize,
    /// Null, or the errors of the sources that failed, each after its source type (`github: …`),
    /// joined with `; `. The counts are those of the other sources.
    pub error: Option<String>,
}

impl RepoSyncSummary {
    /// The summary of the repo `repo_id` (slug `repo_slug`) from the syncs of its sources.
    pub fn from_sources(repo_id: &str, repo_slug: &str, sources: &[SourceSync]) -> Self {
        let mut summary = RepoSyncSummary {
            repo: repo_slug.to_string(),
            repo_id: repo_id.to_string(),
            synced: 0,
            added: 0,
            closed: 0,
            error: None,
        };
        let mut errors = Vec::new();
        for source in sources {
            match &source.result {
                Ok(counts) => {
                    summary.synced += counts.synced;
                    summary.added += counts.added;
                    summary.closed += counts.closed;
                }
                Err(e) => errors.push(format!("{}: {e}", source.source_type)),
            }
        }
        if !errors.is_empty() {
            summary.error = Some(errors.join("; "));
        }
        summary
    }

    /// Whether a ticket was added or closed.
    pub fn changed(&self) -> bool {
        self.added > 0 || self.closed > 0
    }
}

/// Fetch one source's tickets in full, then write them: upsert, close the missing ones, and
/// mark the worktrees of closed tickets. A failed close or mark is logged; the counts stand.
pub(crate) fn apply_source(
    conn: &Connection,
    syncer: &TicketSyncer<'_>,
    repo_id: &str,
    repo_slug: &str,
    source_type: &str,
    fetch: impl FnOnce() -> Result<Vec<TicketInput>>,
) -> std::result::Result<SourceCounts, String> {
    // Nothing is written before the fetch has returned.
    let tickets = fetch().map_err(|e| e.to_string())?;
    let write = || -> Result<SourceCounts> {
        let before = count_tickets(conn, repo_id)?;
        let synced = syncer.upsert_tickets(repo_id, &tickets)?;
        let after = count_tickets(conn, repo_id)?;
        let synced_ids: Vec<&str> = tickets.iter().map(|t| t.source_id.as_str()).collect();
        let mut warnings = Vec::new();
        let closed = match syncer.close_missing_tickets(repo_id, source_type, &synced_ids) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("close_missing_tickets failed for {repo_slug}: {e}");
                warnings.push(format!("close_missing_tickets failed: {e}"));
                0
            }
        };
        let merged = match syncer.mark_worktrees_for_closed_tickets(repo_id) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("mark_worktrees_for_closed_tickets failed for {repo_slug}: {e}");
                warnings.push(format!("mark_worktrees_for_closed_tickets failed: {e}"));
                0
            }
        };
        Ok(SourceCounts {
            synced,
            added: after.saturating_sub(before),
            closed,
            merged,
            warnings,
        })
    };
    write().map_err(|e| e.to_string())
}

/// How far back the first read of a repo's closed issues goes, and so where its counting starts.
pub(crate) const FIRST_CLOSED_READ_WEEKS: i64 = 26;

/// `at` as the RFC 3339 that `ticket_closed_reads` keeps.
fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Read the repo's closed GitHub issues with `fetch_closed`, since the last read that succeeded
/// or, the first time, since [`FIRST_CLOSED_READ_WEEKS`] weeks ago, and upsert them. Only when the
/// whole read succeeded is it recorded in `ticket_closed_reads`: the first one sets where counting
/// starts, which never moves, and each one sets `read_at` to the time it started, so an issue
/// closed during a read is in the next one. A failed read writes nothing.
///
/// The closed issues aren't the open set, so nothing is closed for missing from them.
pub(crate) fn read_closed(
    conn: &Connection,
    syncer: &TicketSyncer<'_>,
    repo_id: &str,
    fetch_closed: impl FnOnce(DateTime<Utc>) -> Result<Vec<TicketInput>>,
) -> Result<()> {
    let started = Utc::now();
    let last: Option<String> = conn
        .query_row(
            "SELECT read_at FROM ticket_closed_reads WHERE repo_id = :repo_id",
            named_params! { ":repo_id": repo_id },
            |row| row.get(0),
        )
        .optional()?;
    let first = started - chrono::Duration::weeks(FIRST_CLOSED_READ_WEEKS);
    let since = last
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or(first, |at| at.with_timezone(&Utc));
    // Nothing is written before every page has been read.
    let closed = fetch_closed(since)?;
    syncer.upsert_tickets(repo_id, &closed)?;
    conn.execute(
        "INSERT INTO ticket_closed_reads (repo_id, counting_from, read_at)
         VALUES (:repo_id, :counting_from, :read_at)
         ON CONFLICT(repo_id) DO UPDATE SET read_at = excluded.read_at",
        named_params! {
            ":repo_id": repo_id,
            ":counting_from": rfc3339(first),
            ":read_at": rfc3339(started),
        },
    )?;
    Ok(())
}

fn count_tickets(conn: &Connection, repo_id: &str) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tickets WHERE repo_id = :repo_id",
        named_params! { ":repo_id": repo_id },
        |row| row.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(0))
}

/// The errors of the last rounds, so that a repo that keeps failing the same way is logged at
/// WARN once, and again only when its error changes or after it has synced.
#[derive(Debug, Default, Clone)]
pub struct SyncErrorLog {
    /// The last error of each failing repo, by repo ID.
    last: HashMap<String, String>,
}

impl SyncErrorLog {
    /// Log the round's failures. A repo's error is that of its first failing source.
    pub fn record(&mut self, round: &SyncRound) {
        let mut failed: HashMap<&str, &SourceSync> = HashMap::new();
        let mut seen: Vec<&str> = Vec::new();
        for s in &round.sources {
            let repo_id = s.repo_id.as_str();
            if !seen.contains(&repo_id) {
                seen.push(repo_id);
            }
            if s.result.is_err() {
                failed.entry(repo_id).or_insert(s);
            }
        }
        for repo_id in seen {
            let Some(s) = failed.get(repo_id) else {
                self.last.remove(repo_id);
                continue;
            };
            let Err(err) = &s.result else { continue };
            let (slug, source_type) = (&s.repo_slug, &s.source_type);
            if self.last.get(repo_id) == Some(err) {
                tracing::debug!("ticket sync of {slug} ({source_type}) failed again: {err}");
            } else {
                tracing::warn!("ticket sync of {slug} ({source_type}) failed: {err}");
                self.last.insert(repo_id.to_string(), err.clone());
            }
        }
    }

    /// Whether `repo_id` failed in the last round it was in.
    pub fn is_failing(&self, repo_id: &str) -> bool {
        self.last.contains_key(repo_id)
    }
}

/// The period of a ticket-sync timer of `minutes`; `None` for 0, which turns the timer off.
pub fn sync_timer_period(minutes: u32) -> Option<Duration> {
    (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::PathBuf;

    use super::*;
    use crate::error::ConductorError;
    use crate::test_helpers::{create_test_conn, insert_test_repo, make_ticket, setup_db, TestDb};

    /// A fetch that fails for the repos in `fail` with `message` and returns one ticket for the
    /// others. `during_fetch` runs inside each fetch.
    struct StubFetch<'a> {
        fail_owner_repo: Vec<&'a str>,
        message: String,
        during_fetch: Box<dyn Fn() + 'a>,
        fetches: Cell<usize>,
    }

    impl<'a> StubFetch<'a> {
        fn new() -> Self {
            Self {
                fail_owner_repo: Vec::new(),
                message: String::new(),
                during_fetch: Box::new(|| {}),
                fetches: Cell::new(0),
            }
        }
    }

    impl TicketFetch for StubFetch<'_> {
        fn token(&self, _config: &Config, _repo_owner: &str) -> Option<String> {
            None
        }

        fn current_remote(
            &self,
            _conn: &Connection,
            repo: RepoTarget<'_>,
            _token: Option<&str>,
        ) -> String {
            repo.remote_url.to_string()
        }

        fn fetch(&self, source: &TicketSource, _token: Option<&str>) -> Result<Vec<TicketInput>> {
            self.fetches.set(self.fetches.get() + 1);
            (self.during_fetch)();
            if let TicketSource::GitHub(cfg) = source {
                if self.fail_owner_repo.contains(&cfg.repo.as_str()) {
                    return Err(ConductorError::TicketSync(self.message.clone()));
                }
            }
            let mut ticket = make_ticket("1", &format!("{} ticket", source.source_type_str()));
            ticket.source_type = source.source_type_str().to_string();
            Ok(vec![ticket])
        }

        fn fetch_closed(
            &self,
            _source: &TicketSource,
            _since: DateTime<Utc>,
            _token: Option<&str>,
        ) -> Result<Vec<TicketInput>> {
            Ok(Vec::new())
        }
    }

    fn insert_repo_with_remote(conn: &Connection, id: &str, slug: &str, remote: &str) {
        insert_test_repo(conn, id, slug, &format!("/tmp/{slug}"));
        conn.execute(
            "UPDATE repos SET remote_url = :remote WHERE id = :id",
            named_params! { ":remote": remote, ":id": id },
        )
        .unwrap();
    }

    fn two_repos(conn: &Connection) {
        insert_repo_with_remote(conn, "ra", "repo-a", "https://github.com/acme/a.git");
        insert_repo_with_remote(conn, "rb", "repo-b", "https://github.com/acme/b.git");
    }

    fn ticket_count(conn: &Connection, repo_id: &str) -> usize {
        count_tickets(conn, repo_id).unwrap()
    }

    fn warns_of(lines: &[&str], text: &str) -> usize {
        lines
            .iter()
            .filter(|l| l.contains("WARN") && l.contains(text))
            .count()
    }

    // ── apply_source (moved from the TUI's sync_repo) ─────────────────

    #[test]
    fn apply_source_returns_the_count_on_success() {
        let conn = setup_db();
        let syncer = TicketSyncer::new(&conn);
        let counts = apply_source(&conn, &syncer, "r1", "test-repo", "github", || {
            Ok(vec![make_ticket("42", "Test issue")])
        })
        .unwrap();
        assert_eq!(counts.synced, 1);
        assert_eq!(counts.added, 1);
        assert_eq!(counts.closed, 0);
    }

    #[test]
    fn apply_source_fails_on_a_fetch_error() {
        let conn = setup_db();
        let syncer = TicketSyncer::new(&conn);
        let err = apply_source(&conn, &syncer, "r1", "test-repo", "github", || {
            Err(ConductorError::TicketSync("fetch failed".into()))
        })
        .unwrap_err();
        assert!(err.contains("fetch failed"));
    }

    #[test]
    fn apply_source_fails_on_an_upsert_error() {
        // No repo registered: the foreign key fails.
        let conn = create_test_conn();
        let syncer = TicketSyncer::new(&conn);
        let result = apply_source(
            &conn,
            &syncer,
            "nonexistent-repo",
            "test-repo",
            "github",
            || Ok(vec![make_ticket("1", "Test")]),
        );
        assert!(result.is_err());
    }

    #[test]
    fn apply_source_counts_added_and_closed_tickets() {
        let conn = setup_db();
        let syncer = TicketSyncer::new(&conn);
        apply_source(&conn, &syncer, "r1", "test-repo", "github", || {
            Ok(vec![make_ticket("1", "a"), make_ticket("2", "b")])
        })
        .unwrap();
        let counts = apply_source(&conn, &syncer, "r1", "test-repo", "github", || {
            Ok(vec![make_ticket("1", "a edited")])
        })
        .unwrap();
        assert_eq!(
            counts,
            SourceCounts {
                synced: 1,
                added: 0,
                closed: 1,
                merged: 0,
                warnings: Vec::new(),
            }
        );
    }

    // ── sync_repo_sources (moved from the TUI's sync_sources_for_repo_with) ──

    #[test]
    fn sync_sources_reports_removed_vantage_source_and_syncs_the_rest() {
        let conn = create_test_conn();
        insert_test_repo(&conn, "ra", "repo-a", "/tmp/repo-a");
        insert_test_repo(&conn, "rb", "repo-b", "/tmp/repo-b");
        let source_mgr = IssueSourceManager::new(&conn);
        // A source stored before support was removed (#3856).
        source_mgr
            .add(
                "ra",
                "vantage",
                r#"{"project_id":"PROJ-001","sdlc_root":"/path/to/sdlc"}"#,
                "repo-a",
            )
            .unwrap();
        source_mgr
            .add("ra", "github", r#"{"owner":"acme","repo":"a"}"#, "repo-a")
            .unwrap();
        source_mgr
            .add(
                "rb",
                "jira",
                r#"{"jql":"project = B","url":"https://acme.atlassian.net"}"#,
                "repo-b",
            )
            .unwrap();

        let config = Config::default();
        let fetch = StubFetch::new();
        let mut syncs = Vec::new();
        for (id, slug) in [("ra", "repo-a"), ("rb", "repo-b")] {
            let flow = sync_repo_sources(
                &conn,
                &config,
                RepoTarget {
                    id,
                    slug,
                    remote_url: "https://github.com/acme/x.git",
                },
                &fetch,
                &mut |_: &SourceSync| ControlFlow::Continue(()),
                &mut syncs,
            );
            assert!(flow.is_continue());
        }

        let failed: Vec<(&str, &str)> = syncs
            .iter()
            .filter_map(|s| match &s.result {
                Err(error) => Some((s.repo_slug.as_str(), error.as_str())),
                Ok(_) => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "syncs: {syncs:?}");
        assert!(
            syncs
                .iter()
                .all(|s| (s.step == SourceStep::BuildSource) == s.result.is_err()),
            "syncs: {syncs:?}"
        );
        assert_eq!(failed[0].0, "repo-a");
        assert!(failed[0].1.contains("vantage"), "error: {}", failed[0].1);
        assert!(failed[0].1.contains("removed"), "error: {}", failed[0].1);
        assert!(
            failed[0].1.contains("repo sources remove"),
            "error: {}",
            failed[0].1
        );

        let completed: Vec<&str> = syncs
            .iter()
            .filter(|s| s.result.is_ok())
            .map(|s| s.repo_slug.as_str())
            .collect();
        assert_eq!(completed, vec!["repo-a", "repo-b"], "syncs: {syncs:?}");

        let syncer = TicketSyncer::new(&conn);
        let tickets_a = syncer.list(Some("ra")).unwrap();
        assert_eq!(tickets_a.len(), 1);
        assert_eq!(tickets_a[0].source_type, "github");
        let tickets_b = syncer.list(Some("rb")).unwrap();
        assert_eq!(tickets_b.len(), 1);
        assert_eq!(tickets_b[0].source_type, "jira");

        // The stored source can still be removed the usual way.
        assert!(source_mgr.remove_by_type("ra", "vantage").unwrap());
        let remaining: Vec<String> = source_mgr
            .list("ra")
            .unwrap()
            .into_iter()
            .map(|s| s.source_type)
            .collect();
        assert_eq!(remaining, vec!["github"]);
    }

    // ── sync_all_repos_with ───────────────────────────────────────────

    #[test]
    fn a_round_syncs_every_repo_from_its_remote() {
        let conn = create_test_conn();
        two_repos(&conn);
        let round = sync_all_repos_with(&conn, &Config::default(), &StubFetch::new(), |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(round.sources.len(), 2);
        assert!(round.changed());
        assert_eq!(ticket_count(&conn, "ra"), 1);
        assert_eq!(ticket_count(&conn, "rb"), 1);

        // The same tickets again: nothing added or closed.
        let again = sync_all_repos_with(&conn, &Config::default(), &StubFetch::new(), |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(!again.changed());
    }

    #[test]
    fn sync_repos_folds_each_repos_sources_in_order_and_stops_after_a_break() {
        let conn = create_test_conn();
        two_repos(&conn);
        let repos = RepoManager::new(&conn, &Config::default()).list().unwrap();
        let counts = |synced| {
            Ok(SourceCounts {
                synced,
                ..Default::default()
            })
        };
        let mut asked = Vec::new();
        let round = sync_repos(&repos, |repo| {
            asked.push(repo.slug.clone());
            let sync = SourceSync {
                repo_id: repo.id.clone(),
                repo_slug: repo.slug.clone(),
                source_type: "github".to_string(),
                step: SourceStep::Sync,
                result: counts(1),
            };
            (ControlFlow::Continue(()), vec![sync.clone(), sync])
        });
        assert_eq!(asked, ["repo-a", "repo-b"]);
        let slugs: Vec<&str> = round.sources.iter().map(|s| s.repo_slug.as_str()).collect();
        assert_eq!(slugs, ["repo-a", "repo-a", "repo-b", "repo-b"]);

        let stopped = sync_repos(&repos, |repo| {
            let sync = SourceSync {
                repo_id: repo.id.clone(),
                repo_slug: repo.slug.clone(),
                source_type: "github".to_string(),
                step: SourceStep::Sync,
                result: counts(1),
            };
            (ControlFlow::Break(()), vec![sync])
        });
        assert_eq!(
            stopped.sources.len(),
            1,
            "the break ends the round after the first repo"
        );
    }

    #[test]
    fn a_failed_issue_source_listing_is_reported_and_not_synced_from_the_remote() {
        let conn = create_test_conn();
        two_repos(&conn);
        conn.execute_batch("DROP TABLE repo_issue_sources;")
            .unwrap();
        let fetch = StubFetch::new();
        let round = sync_all_repos_with(&conn, &Config::default(), &fetch, |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(round.sources.len(), 2);
        for s in &round.sources {
            let e = s.result.as_ref().unwrap_err();
            assert!(e.contains("listing issue sources of"), "{e}");
            assert_eq!(s.step, SourceStep::ListSources);
        }
        assert_eq!(fetch.fetches.get(), 0);
        assert_eq!(ticket_count(&conn, "ra"), 0);
    }

    #[test]
    fn a_break_ends_the_round() {
        let conn = create_test_conn();
        two_repos(&conn);
        let fetch = StubFetch::new();
        let round =
            sync_all_repos_with(
                &conn,
                &Config::default(),
                &fetch,
                |_| ControlFlow::Break(()),
            )
            .unwrap();
        assert_eq!(round.sources.len(), 1);
        assert_eq!(fetch.fetches.get(), 1);
    }

    #[test]
    #[tracing_test::traced_test]
    fn a_failing_repo_stops_nothing_and_warns_once_per_error() {
        let conn = create_test_conn();
        two_repos(&conn);
        let config = Config::default();
        let mut log = SyncErrorLog::default();
        let mut fetch = StubFetch::new();
        fetch.fail_owner_repo = vec!["a"];
        fetch.message = "no access to acme/a".into();

        let round =
            sync_all_repos_with(&conn, &config, &fetch, |_| ControlFlow::Continue(())).unwrap();
        log.record(&round);
        assert_eq!(ticket_count(&conn, "ra"), 0);
        assert_eq!(ticket_count(&conn, "rb"), 1, "repo-b is synced");
        assert!(log.is_failing("ra"));
        assert!(!log.is_failing("rb"));

        // The same error again: no second WARN.
        let round =
            sync_all_repos_with(&conn, &config, &fetch, |_| ControlFlow::Continue(())).unwrap();
        log.record(&round);
        logs_assert(|lines: &[&str]| {
            match warns_of(lines, "ticket sync of repo-a (github) failed: ") {
                1 => Ok(()),
                n => Err(format!("{n} WARN lines for repo-a, not 1")),
            }
        });

        // Another error warns again.
        fetch.message = "rate limited".into();
        let round =
            sync_all_repos_with(&conn, &config, &fetch, |_| ControlFlow::Continue(())).unwrap();
        log.record(&round);
        logs_assert(|lines: &[&str]| {
            match warns_of(
                lines,
                "ticket sync of repo-a (github) failed: ticket sync error: rate limited",
            ) {
                1 => Ok(()),
                n => Err(format!("{n} WARN lines for the new error, not 1")),
            }
        });

        // A success clears it, so the old error warns again after it.
        fetch.fail_owner_repo.clear();
        let round =
            sync_all_repos_with(&conn, &config, &fetch, |_| ControlFlow::Continue(())).unwrap();
        log.record(&round);
        assert!(!log.is_failing("ra"));
        assert_eq!(ticket_count(&conn, "ra"), 1);

        fetch.fail_owner_repo = vec!["a"];
        fetch.message = "no access to acme/a".into();
        let round =
            sync_all_repos_with(&conn, &config, &fetch, |_| ControlFlow::Continue(())).unwrap();
        log.record(&round);
        logs_assert(|lines: &[&str]| {
            match warns_of(
                lines,
                "ticket sync of repo-a (github) failed: ticket sync error: no access to acme/a",
            ) {
                2 => Ok(()),
                n => Err(format!("{n} WARN lines for the first error, not 2")),
            }
        });
    }

    #[test]
    fn no_write_lock_is_held_during_a_fetch() {
        let (db, conn) = TestDb::open();
        two_repos(&conn);
        let path: PathBuf = db.path().to_path_buf();
        let writes = Cell::new(0);
        let mut fetch = StubFetch::new();
        fetch.during_fetch = Box::new(|| {
            let other = Connection::open(&path).unwrap();
            other.busy_timeout(Duration::ZERO).unwrap();
            other
                .execute_batch(
                    "BEGIN IMMEDIATE; \
                     UPDATE repos SET slug = slug WHERE id = 'ra'; \
                     COMMIT;",
                )
                .expect("another connection can take the write lock during a fetch");
            writes.set(writes.get() + 1);
        });
        let round = sync_all_repos_with(&conn, &Config::default(), &fetch, |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(round.sources.iter().all(|s| s.result.is_ok()), "{round:?}");
        assert_eq!(
            writes.get(),
            2,
            "both fetches wrote from the other connection"
        );
    }

    // ── sync_repo and RepoSyncSummary ─────────────────────────────────

    #[test]
    fn sync_repo_syncs_one_repo_only() {
        let conn = create_test_conn();
        two_repos(&conn);
        let repo = RepoManager::new(&conn, &Config::default())
            .get_by_slug("repo-b")
            .unwrap();
        let fetch = StubFetch::new();
        let sources = sync_repo(&conn, &Config::default(), &repo, &fetch);
        assert_eq!(sources.len(), 1, "{sources:?}");
        assert_eq!(fetch.fetches.get(), 1);
        assert_eq!(ticket_count(&conn, "ra"), 0);
        assert_eq!(ticket_count(&conn, "rb"), 1);
    }

    fn source(source_type: &str, result: std::result::Result<SourceCounts, &str>) -> SourceSync {
        SourceSync {
            repo_id: "ra".into(),
            repo_slug: "repo-a".into(),
            source_type: source_type.into(),
            step: SourceStep::Sync,
            result: result.map_err(str::to_string),
        }
    }

    #[test]
    fn a_summary_sums_the_sources_that_succeeded_and_joins_the_errors() {
        let counts = |synced, added, closed| SourceCounts {
            synced,
            added,
            closed,
            merged: 0,
            warnings: Vec::new(),
        };
        let summary = RepoSyncSummary::from_sources(
            "ra",
            "repo-a",
            &[
                source("github", Ok(counts(3, 1, 0))),
                source("jira", Err("no access")),
                source("github", Ok(counts(2, 0, 2))),
                source("vantage", Err("removed")),
            ],
        );
        assert_eq!(
            summary,
            RepoSyncSummary {
                repo: "repo-a".into(),
                repo_id: "ra".into(),
                synced: 5,
                added: 1,
                closed: 2,
                error: Some("jira: no access; vantage: removed".into()),
            }
        );
        assert!(summary.changed());

        let none = RepoSyncSummary::from_sources("ra", "repo-a", &[]);
        assert_eq!((none.synced, none.error), (0, None));
        assert!(!RepoSyncSummary::from_sources("ra", "repo-a", &[]).changed());
    }

    #[test]
    fn sync_interval_zero_is_no_timer() {
        assert_eq!(sync_timer_period(0), None);
        assert_eq!(sync_timer_period(15), Some(Duration::from_secs(900)));
    }
}
