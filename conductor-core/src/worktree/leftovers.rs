//! The active worktrees that look finished but aren't removed (#4352): `conductor worktree
//! leftovers`. It only lists them. What may be removed without asking is the cleanup's to say
//! ([`WorktreeManager::cleanup_merged_worktrees`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{named_params, OptionalExtension};
use serde::Serialize;

use crate::error::Result;
use crate::git::git_in;
use crate::github::{BranchPr, BranchPrState, MergedPr};
pub use crate::refusals::UnpushedCommit;
use crate::repo::RepoManager;

use super::git_helpers::{
    branch_exists, commit_time_secs, live_run_in_worktree, local_work_at_risk, lookup_pairs,
    merged_pr_of_worktree, non_default_base, parse_rfc3339, worktree_head,
};
use super::types::{Worktree, WorktreeWithRepo};
use super::WorktreeManager;

/// How long nothing changed in a worktree with no ticket and no PR before it is listed.
const IDLE_DAYS: i64 = 14;

/// The PRs of each branch that has any, newest first.
type BranchPrs = HashMap<String, Vec<BranchPr>>;

/// Why a worktree looks finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftoverReason {
    /// Its PR merged, but it has uncommitted changes or commits that aren't in the PR.
    MergedWithLocalWork,
    /// Its PR was closed without a merge.
    PrClosed,
    /// Its ticket is closed and it has no merged PR.
    TicketClosed,
    /// It has no ticket and no PR, and nothing changed in it for [`IDLE_DAYS`] days.
    Idle,
}

/// An active worktree that looks finished. A value that couldn't be read is `None`.
#[derive(Debug, Clone, Serialize)]
pub struct Leftover {
    pub repo: String,
    pub worktree: String,
    pub branch: String,
    pub path: String,
    /// The number or key of its ticket.
    pub ticket: Option<String>,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub reason: LeftoverReason,
    /// The work that keeps a merged worktree.
    pub detail: Option<String>,
    /// The disk space its folder takes.
    pub size_bytes: Option<u64>,
    pub uncommitted_files: Option<u64>,
    /// By the remote-tracking refs as they are: nothing is fetched. A squash-merged branch that
    /// was deleted on the remote shows its commits here.
    pub unpushed_commits: Option<Vec<UnpushedCommit>>,
    /// ISO 8601.
    pub last_changed: Option<String>,
}

/// A repo whose worktrees aren't listed, because its PRs couldn't be looked up.
#[derive(Debug, Clone, Serialize)]
pub struct RepoError {
    pub repo: String,
    pub error: String,
}

/// What [`WorktreeManager::leftovers`] found.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Leftovers {
    pub leftovers: Vec<Leftover>,
    pub errors: Vec<RepoError>,
}

impl WorktreeManager<'_> {
    /// List the active worktrees, of `repo_slug` only when it is given, that look finished but
    /// aren't removed. A worktree with a live run is in use and never listed, and neither is one
    /// that the merged-worktree cleanup will remove.
    ///
    /// GitHub is asked once per repo. When that fails the repo is in
    /// [`errors`](Leftovers::errors) and none of its worktrees are listed.
    pub fn leftovers(&self, repo_slug: Option<&str>) -> Result<Leftovers> {
        self.leftovers_with(repo_slug, crate::github::prs_for_branches, Utc::now())
    }

    /// [`Self::leftovers`] at `now`, with the PR lookup given: `(remote_url, branches)` to the PRs
    /// of each branch, newest first.
    fn leftovers_with(
        &self,
        repo_slug: Option<&str>,
        lookup: impl Fn(&str, &[String]) -> Result<BranchPrs>,
        now: DateTime<Utc>,
    ) -> Result<Leftovers> {
        if let Some(slug) = repo_slug {
            // An unknown repo is an error, not an empty list.
            RepoManager::new(self.conn, self.config).get_by_slug(slug)?;
        }
        let mut rows = Vec::new();
        for row in self.active_rows(repo_slug)? {
            if live_run_in_worktree(self.conn, &row.wt.id)?.is_none() {
                rows.push(row);
            }
        }
        rows.sort_by(|a, b| (&a.repo_slug, &a.wt.slug).cmp(&(&b.repo_slug, &b.wt.slug)));

        let default_branches = self.default_branches(&rows);
        let mut branches: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for row in &rows {
            for (remote, branch) in lookup_pairs(row, &default_branches[row.repo_slug.as_str()]) {
                let branches = branches.entry(remote).or_default();
                if !branches.iter().any(|b| b == branch) {
                    branches.push(branch.to_string());
                }
            }
        }
        let prs: HashMap<&str, Result<BranchPrs>> = branches
            .iter()
            .map(|(remote, branches)| (*remote, lookup(remote, branches)))
            .collect();

        let mut found = Leftovers::default();
        for row in &rows {
            match &prs[row.remote_url.as_str()] {
                Ok(prs) => {
                    let default_branch = &default_branches[row.repo_slug.as_str()];
                    let leftover = self.leftover(row, default_branch, prs, now)?;
                    found.leftovers.extend(leftover);
                }
                Err(e) if found.errors.last().is_none_or(|l| l.repo != row.repo_slug) => {
                    found.errors.push(RepoError {
                        repo: row.repo_slug.clone(),
                        error: e.to_string(),
                    });
                }
                Err(_) => {}
            }
        }
        Ok(found)
    }

    /// The entry of `row`, or `None` when it doesn't look finished.
    fn leftover(
        &self,
        row: &WorktreeWithRepo,
        default_branch: &str,
        prs: &BranchPrs,
        now: DateTime<Utc>,
    ) -> Result<Option<Leftover>> {
        let WorktreeWithRepo { wt, repo_path, .. } = row;
        let of_branch = |branch: &str| prs.get(branch).map(Vec::as_slice).unwrap_or_default();
        let own = of_branch(&wt.branch);
        let base = non_default_base(wt, default_branch)
            .map(of_branch)
            .unwrap_or_default();
        // One that ended before the worktree was made is of an earlier use of the branch name.
        let counted: Vec<&BranchPr> = own.iter().filter(|pr| !ended_before(pr, wt)).collect();
        let ticket = self.ticket_of(wt)?;

        let (own_merged, base_merged) = (newest_merged(own), newest_merged(base));
        let merged = merged_pr_of_worktree(
            repo_path,
            wt,
            default_branch,
            own_merged.as_ref(),
            base_merged.as_ref(),
        );
        let mut detail = None;
        let mut scan = None;
        let mut known_change = None;
        let (reason, pr) = if let Some(merged) = merged {
            detail = local_work_at_risk(repo_path, &wt.path, &wt.branch, &merged.head_oid);
            if detail.is_none() {
                // The cleanup removes it.
                return Ok(None);
            }
            let pr = own
                .iter()
                .chain(base)
                .find(|pr| Some(pr.number) == merged.number);
            (LeftoverReason::MergedWithLocalWork, pr)
        } else if counted
            .first()
            .is_some_and(|pr| pr.state == BranchPrState::Closed)
            && !counted.iter().any(|pr| pr.state == BranchPrState::Open)
        {
            (LeftoverReason::PrClosed, counted.first().copied())
        } else if ticket.as_ref().is_some_and(|t| t.closed) {
            (LeftoverReason::TicketClosed, counted.first().copied())
        } else if wt.ticket_id.is_none() && counted.is_empty() {
            let since = now - Duration::days(IDLE_DAYS);
            let idle = |last: Option<DateTime<Utc>>| last.is_some_and(|last| last <= since);
            // The files are looked at only when nothing else shows a change.
            let known = self.last_known_change(row)?;
            known_change = Some(known);
            if !idle(known) {
                return Ok(None);
            }
            let scanned = scan_folder(Path::new(&wt.path));
            if !idle(known.max(scanned.newest_file)) {
                return Ok(None);
            }
            scan = Some(scanned);
            (LeftoverReason::Idle, None)
        } else {
            return Ok(None);
        };

        let scan = scan.unwrap_or_else(|| scan_folder(Path::new(&wt.path)));
        let known_change = match known_change {
            Some(known) => known,
            None => self.last_known_change(row)?,
        };
        let last_changed = known_change.max(scan.newest_file);
        Ok(Some(Leftover {
            repo: row.repo_slug.clone(),
            worktree: wt.slug.clone(),
            branch: wt.branch.clone(),
            path: wt.path.clone(),
            ticket: ticket.map(|t| t.source_id),
            pr_number: pr.map(|pr| pr.number),
            pr_url: pr.map(|pr| pr.url.clone()),
            reason,
            detail,
            size_bytes: scan.size_bytes,
            uncommitted_files: uncommitted_files(&wt.path),
            unpushed_commits: unpushed_commits(repo_path, wt, None),
            last_changed: last_changed.map(|t| t.to_rfc3339()),
        }))
    }

    fn ticket_of(&self, wt: &Worktree) -> Result<Option<LinkedTicket>> {
        let Some(id) = &wt.ticket_id else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT source_id, state = 'closed' FROM tickets WHERE id = :id",
                named_params! { ":id": id },
                |r| {
                    Ok(LinkedTicket {
                        source_id: r.get(0)?,
                        closed: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// The last change to a worktree that is known without looking at its files: when it was made,
    /// its last commit, the last move of its HEAD, or its last run. Not git's index, which
    /// `git status` writes too.
    fn last_known_change(&self, row: &WorktreeWithRepo) -> Result<Option<DateTime<Utc>>> {
        let WorktreeWithRepo { wt, repo_path, .. } = row;
        let created = parse_rfc3339(&wt.created_at).map(|t| t.to_utc());
        let committed = worktree_head(repo_path, wt)
            .and_then(|head| commit_time_secs(repo_path, &head))
            .and_then(|secs| DateTime::from_timestamp(secs, 0));
        let mut last = created.max(committed).max(head_moved(&wt.path));
        for sql in [
            "SELECT MAX(COALESCE(ended_at, started_at)) FROM workflow_runs WHERE worktree_id = :id",
            "SELECT MAX(COALESCE(ended_at, started_at)) FROM agent_runs WHERE worktree_id = :id",
        ] {
            let run: Option<String> =
                self.conn
                    .query_row(sql, named_params! { ":id": wt.id }, |r| r.get(0))?;
            last = last.max(run.and_then(|t| Some(parse_rfc3339(&t)?.to_utc())));
        }
        Ok(last)
    }
}

struct LinkedTicket {
    source_id: String,
    closed: bool,
}

/// Whether `pr` was merged or closed before `wt` was created. Not when either time is unknown.
fn ended_before(pr: &BranchPr, wt: &Worktree) -> bool {
    let ended = pr.closed_at.as_deref().and_then(parse_rfc3339);
    match (ended, parse_rfc3339(&wt.created_at)) {
        (Some(ended), Some(created)) => pr.state != BranchPrState::Open && ended < created,
        _ => false,
    }
}

fn newest_merged(prs: &[BranchPr]) -> Option<MergedPr> {
    let pr = prs.iter().find(|pr| pr.state == BranchPrState::Merged)?;
    Some(MergedPr {
        merged_at: pr.merged_at.clone().unwrap_or_default(),
        head_oid: pr.head_ref_oid.clone(),
        number: Some(pr.number),
    })
}

/// When the HEAD of the worktree at `path` last moved: the time of its reflog.
fn head_moved(path: &str) -> Option<DateTime<Utc>> {
    if !Path::new(path).exists() {
        return None;
    }
    let reflog = git_stdout(path, &["rev-parse", "--git-path", "logs/HEAD"])?;
    let modified = std::fs::metadata(Path::new(path).join(reflog.trim()))
        .and_then(|m| m.modified())
        .ok()?;
    Some(modified.into())
}

/// What `git <args>` prints in `dir`, or `None` when it fails.
fn git_stdout(dir: &str, args: &[&str]) -> Option<String> {
    let out = git_in(dir).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// How many files `git status` shows in the worktree at `path`, each untracked one counted.
/// `None` when the folder is gone or git fails.
pub(super) fn uncommitted_files(path: &str) -> Option<u64> {
    if !Path::new(path).exists() {
        return None;
    }
    let status = git_stdout(
        path,
        &["--no-optional-locks", "status", "--porcelain", "-uall"],
    )?;
    Some(status.lines().count() as u64)
}

/// The commits of `wt`, on its HEAD or its branch, that no remote-tracking ref has, newest first.
/// With `exclude`, the commit a merged PR had as its head, the commits it reaches aren't listed
/// either, when git has it. `None` when git fails, or when both the folder and the branch are
/// gone.
pub(super) fn unpushed_commits(
    repo_path: &str,
    wt: &Worktree,
    exclude: Option<&str>,
) -> Option<Vec<UnpushedCommit>> {
    let branch = format!("refs/heads/{}", wt.branch);
    let has_folder = Path::new(&wt.path).exists();
    let dir = if has_folder {
        wt.path.as_str()
    } else {
        repo_path
    };
    let mut args = vec!["log", "--no-show-signature", "--format=%H%x09%s"];
    if has_folder {
        args.push("HEAD");
    }
    if branch_exists(repo_path, &wt.branch) {
        args.push(&branch);
    } else if !has_folder {
        return None;
    }
    // After `--not`, a commit named is one to leave out.
    args.extend(["--not", "--remotes"]);
    if let Some(oid) = exclude.filter(|oid| !oid.is_empty() && commit_exists(repo_path, oid)) {
        args.push(oid);
    }
    args.push("--");
    let log = git_stdout(dir, &args)?;
    Some(
        log.lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(sha, subject)| UnpushedCommit {
                sha: sha.to_string(),
                subject: subject.to_string(),
            })
            .collect(),
    )
}

/// Whether the repo at `repo_path` has the commit `oid`.
fn commit_exists(repo_path: &str, oid: &str) -> bool {
    git_stdout(repo_path, &["cat-file", "-e", &format!("{oid}^{{commit}}")]).is_some()
}

/// What a walk of a folder found.
struct FolderScan {
    /// `None` when a part of it couldn't be read.
    size_bytes: Option<u64>,
    /// When the newest file in it was written.
    newest_file: Option<DateTime<Utc>>,
}

/// Walk `root` without following symlinks. A file with several hard links in it counts once:
/// cargo's `target/` is full of them.
fn scan_folder(root: &Path) -> FolderScan {
    let mut size = 0u64;
    let mut complete = true;
    let mut newest: Option<SystemTime> = None;
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    let mut folders: Vec<PathBuf> = vec![root.to_path_buf()];
    // What disappears during the walk isn't missing from the size, except the folder itself.
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) => {
                complete &= gone(&e) && folder != root;
                continue;
            }
        };
        for entry in entries {
            // `DirEntry::metadata` is the link's own for a symlink.
            let read = entry.and_then(|entry| Ok((entry.metadata()?, entry.path())));
            let (meta, path) = match read {
                Ok(read) => read,
                Err(e) => {
                    complete &= gone(&e);
                    continue;
                }
            };
            if meta.is_dir() {
                folders.push(path);
            } else {
                newest = newest.max(meta.modified().ok());
            }
            if file_id(&meta).is_none_or(|id| linked.insert(id)) {
                size += disk_bytes(&meta);
            }
        }
    }
    FolderScan {
        size_bytes: complete.then_some(size),
        newest_file: newest.map(DateTime::from),
    }
}

/// The identity of a file that has more than one hard link.
#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    (!meta.is_dir() && meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// The disk space of one file: its blocks, which are always counted in 512 bytes.
#[cfg(unix)]
fn disk_bytes(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn disk_bytes(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use rusqlite::Connection;

    use super::*;
    use crate::config::Config;
    use crate::error::ConductorError;
    use crate::test_helpers::{
        create_test_conn, git_fixture, git_rev, insert_test_repo, make_ticket,
        seed_workflow_run_on_worktree,
    };
    use crate::tickets::TicketSyncer;
    use crate::workflow::WorkflowRunStatus;

    const CREATED: &str = "2026-01-01T00:00:00+00:00";
    const AFTER: &str = "2026-02-01T00:00:00Z";
    const BEFORE: &str = "2025-12-01T00:00:00Z";

    /// A repo `app` with an `origin`, and what GitHub says about its branches.
    struct Fixture {
        dir: tempfile::TempDir,
        conn: Connection,
        config: Config,
        prs: BranchPrs,
        /// The branches of each request.
        asked: RefCell<Vec<Vec<String>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (repo, origin) = (dir.path().join("repo"), dir.path().join("origin.git"));
            std::fs::create_dir(&repo).unwrap();
            std::fs::create_dir(&origin).unwrap();
            git_fixture(&origin, &["init", "-q", "--bare"]);
            git_fixture(&repo, &["init", "-q"]);
            git_fixture(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
            git_fixture(
                &repo,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            git_fixture(&repo, &["push", "-q", "origin", "main"]);
            let conn = create_test_conn();
            insert_test_repo(&conn, "r1", "app", repo.to_str().unwrap());
            Self {
                dir,
                conn,
                config: Config::default(),
                prs: HashMap::new(),
                asked: RefCell::default(),
            }
        }

        fn repo(&self) -> PathBuf {
            self.dir.path().join("repo")
        }

        fn folder(&self, slug: &str) -> PathBuf {
            self.dir.path().join(slug)
        }

        /// An active worktree on branch `slug` with one pushed commit.
        fn worktree(&self, slug: &str, ticket: Option<&str>) -> PathBuf {
            let folder = self.folder(slug);
            let path = folder.to_str().unwrap();
            git_fixture(
                &self.repo(),
                &["worktree", "add", "-q", "-b", slug, path, "main"],
            );
            git_fixture(&folder, &["commit", "-q", "--allow-empty", "-m", "work"]);
            git_fixture(&folder, &["push", "-q", "origin", slug]);
            self.conn
                .execute(
                    "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, ticket_id, \
                     created_at) VALUES (?1, 'r1', ?1, ?1, ?2, 'active', ?3, ?4)",
                    rusqlite::params![slug, path, ticket, CREATED],
                )
                .unwrap();
            folder
        }

        /// A ticket in `state`. Returns its id.
        fn ticket(&self, source: &str, state: &str) -> String {
            let mut ticket = make_ticket(source, "a ticket");
            ticket.state = state.into();
            let syncer = TicketSyncer::new(&self.conn);
            syncer.upsert_tickets("r1", &[ticket]).unwrap();
            syncer.get_by_source_id("r1", source).unwrap().id
        }

        /// Give `branch` a PR that ended at `ended`, with the branch's pushed head.
        fn pr(&mut self, branch: &str, state: BranchPrState, ended: Option<&str>) {
            let merged = state == BranchPrState::Merged;
            let pr = BranchPr {
                number: 7,
                url: "https://github.com/test/repo/pull/7".into(),
                state,
                merged_at: ended.filter(|_| merged).map(str::to_string),
                closed_at: ended.map(str::to_string),
                head_ref_oid: git_rev(&self.repo(), &format!("origin/{branch}")),
            };
            self.prs.entry(branch.into()).or_default().push(pr);
        }

        fn at(&self, now: DateTime<Utc>) -> Vec<Leftover> {
            let found = WorktreeManager::new(&self.conn, &self.config)
                .leftovers_with(
                    None,
                    |_, branches| {
                        self.asked.borrow_mut().push(branches.to_vec());
                        Ok(self.prs.clone())
                    },
                    now,
                )
                .unwrap();
            assert!(found.errors.is_empty(), "{:?}", found.errors);
            found.leftovers
        }

        fn list(&self) -> Vec<Leftover> {
            self.at(days(0))
        }

        /// The only leftover.
        fn only(&self) -> Leftover {
            let mut found = self.list();
            assert_eq!(found.len(), 1, "{found:?}");
            found.remove(0)
        }

        fn rows(&self) -> Vec<(String, String, Option<String>)> {
            crate::db::query_collect(
                &self.conn,
                "SELECT id, status, completed_at FROM worktrees ORDER BY id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        }
    }

    /// `n` days from the real clock. The one clock read of these tests (#4448): git stamps the
    /// fixture's commits and the file system its files at the real time, and the code under test
    /// reads those, so `now` has to be the real time too. Every comparison has a margin of a day
    /// or more, so a clock set back by seconds or minutes can't change a result.
    fn days(n: i64) -> DateTime<Utc> {
        Utc::now() + Duration::days(n)
    }

    #[test]
    fn a_closed_ticket_with_no_merged_pr_is_listed() {
        let f = Fixture::new();
        let ticket = f.ticket("42", "closed");
        let folder = f.worktree("feat-a", Some(&ticket));
        std::fs::create_dir(folder.join("new")).unwrap();
        std::fs::write(folder.join("new/one.txt"), "1").unwrap();
        std::fs::write(folder.join("new/two.txt"), "2").unwrap();
        git_fixture(
            &folder,
            &["commit", "-q", "--allow-empty", "-m", "not pushed"],
        );

        let found = f.only();

        assert_eq!(found.reason, LeftoverReason::TicketClosed);
        assert_eq!(
            (found.repo.as_str(), found.worktree.as_str()),
            ("app", "feat-a")
        );
        assert_eq!(found.ticket.as_deref(), Some("42"));
        assert_eq!(found.pr_number, None);
        assert!(found.size_bytes.unwrap() > 0);
        assert_eq!(
            found.uncommitted_files,
            Some(2),
            "each file in a new folder"
        );
        let commit = UnpushedCommit {
            sha: git_rev(&folder, "HEAD"),
            subject: "not pushed".into(),
        };
        assert_eq!(found.unpushed_commits, Some(vec![commit]));
        assert!(found.last_changed.is_some());
    }

    #[test]
    fn a_pr_closed_without_a_merge_is_listed() {
        let mut f = Fixture::new();
        let ticket = f.ticket("42", "open");
        f.worktree("feat-a", Some(&ticket));
        f.pr("feat-a", BranchPrState::Closed, Some(AFTER));

        let found = f.only();

        assert_eq!(found.reason, LeftoverReason::PrClosed);
        assert_eq!(found.pr_number, Some(7));
        assert_eq!(found.unpushed_commits, Some(Vec::new()));
    }

    #[test]
    fn a_closed_pr_isnt_a_reason_beside_an_open_one_or_from_before_the_worktree() {
        let mut f = Fixture::new();
        let ticket = f.ticket("42", "open");
        f.worktree("feat-a", Some(&ticket));
        f.worktree("feat-b", Some(&ticket));
        f.pr("feat-a", BranchPrState::Closed, Some(AFTER));
        f.pr("feat-a", BranchPrState::Open, None);
        f.pr("feat-b", BranchPrState::Closed, Some(BEFORE));

        assert!(f.list().is_empty());
    }

    #[test]
    fn a_merged_pr_with_uncommitted_changes_is_listed() {
        let mut f = Fixture::new();
        let folder = f.worktree("feat-a", None);
        f.pr("feat-a", BranchPrState::Merged, Some(AFTER));
        std::fs::write(folder.join("notes.txt"), "mine").unwrap();

        let found = f.only();

        assert_eq!(found.reason, LeftoverReason::MergedWithLocalWork);
        assert_eq!(found.pr_number, Some(7));
        assert_eq!(found.uncommitted_files, Some(1));
        assert!(found.detail.unwrap().contains("uncommitted changes"));
    }

    #[test]
    fn a_merged_pr_with_commits_that_arent_in_it_is_listed() {
        let mut f = Fixture::new();
        let folder = f.worktree("feat-a", None);
        f.pr("feat-a", BranchPrState::Merged, Some(AFTER));
        git_fixture(&folder, &["commit", "-q", "--allow-empty", "-m", "later"]);

        let found = f.only();

        assert_eq!(found.reason, LeftoverReason::MergedWithLocalWork);
        assert!(found.detail.unwrap().contains("1 commit(s)"));
        assert_eq!(found.unpushed_commits.unwrap()[0].subject, "later");
    }

    #[test]
    fn a_worktree_with_no_ticket_and_no_pr_is_listed_after_14_days() {
        let f = Fixture::new();
        f.worktree("trial", None);

        assert!(f.at(days(13)).is_empty());

        let found = f.at(days(15));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason, LeftoverReason::Idle);
    }

    #[test]
    fn a_changed_file_or_a_run_keeps_an_idle_worktree_off_the_list() {
        let f = Fixture::new();
        let folder = f.worktree("edited", None);
        f.worktree("ran", None);
        std::fs::create_dir(folder.join("src")).unwrap();
        std::fs::File::create(folder.join("src/new.rs"))
            .unwrap()
            .set_modified(days(10).into())
            .unwrap();
        f.conn
            .execute(
                "INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at) \
                 VALUES ('a1', 'ran', 'p', 'completed', ?1, ?1)",
                [days(10).to_rfc3339()],
            )
            .unwrap();

        assert!(f.at(days(20)).is_empty());
        assert_eq!(f.at(days(25)).len(), 2);
    }

    #[test]
    fn a_worktree_in_use_isnt_listed() {
        let mut f = Fixture::new();
        let open = f.ticket("1", "open");
        // An open ticket, with and without an open PR, and work in it.
        let folder = f.worktree("feat-a", Some(&open));
        std::fs::write(folder.join("wip.txt"), "wip").unwrap();
        f.worktree("feat-b", Some(&open));
        f.pr("feat-b", BranchPrState::Open, None);
        // No ticket, but a PR in review.
        f.worktree("feat-c", None);
        f.pr("feat-c", BranchPrState::Open, None);
        // Neither, and new.
        f.worktree("feat-d", None);

        assert!(f.list().is_empty());
        let later: Vec<String> = f.at(days(30)).into_iter().map(|l| l.worktree).collect();
        assert_eq!(later, ["feat-d"]);
    }

    #[test]
    fn a_worktree_with_a_live_run_isnt_listed() {
        let f = Fixture::new();
        let ticket = f.ticket("42", "closed");
        f.worktree("feat-a", Some(&ticket));
        seed_workflow_run_on_worktree(
            &f.conn,
            "feat-a",
            "ticket-to-pr",
            WorkflowRunStatus::Running,
            None,
            None,
        );
        assert!(f.list().is_empty());
    }

    #[test]
    fn github_is_asked_once_for_all_branches_of_a_repo() {
        let f = Fixture::new();
        for slug in ["feat-a", "feat-b", "feat-c"] {
            f.worktree(slug, None);
        }
        f.conn
            .execute(
                "UPDATE worktrees SET base_branch = 'release/1.0' WHERE id != 'feat-a'",
                [],
            )
            .unwrap();

        f.list();

        let asked = f.asked.borrow();
        assert_eq!(asked.len(), 1);
        let mut branches = asked[0].clone();
        branches.sort();
        assert_eq!(branches, ["feat-a", "feat-b", "feat-c", "release/1.0"]);
    }

    #[test]
    fn a_failed_lookup_lists_nothing_of_its_repo_and_the_others_still() {
        let f = Fixture::new();
        let ticket = f.ticket("42", "closed");
        f.worktree("feat-a", Some(&ticket));
        f.worktree("feat-b", Some(&ticket));
        insert_test_repo(&f.conn, "r2", "broken", "/nonexistent/broken");
        f.conn
            .execute_batch(
                "UPDATE repos SET remote_url = 'https://github.com/test/broken.git' WHERE id = 'r2';
                 INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) VALUES
                   ('b1', 'r2', 'b1', 'b1', '/nonexistent/b1', 'active', '2020-01-01T00:00:00Z'),
                   ('b2', 'r2', 'b2', 'b2', '/nonexistent/b2', 'active', '2020-01-01T00:00:00Z');",
            )
            .unwrap();

        let found = WorktreeManager::new(&f.conn, &f.config)
            .leftovers_with(
                None,
                |remote, _| {
                    if remote.contains("broken") {
                        return Err(ConductorError::TicketSync("gh: HTTP 502".into()));
                    }
                    Ok(HashMap::new())
                },
                days(0),
            )
            .unwrap();

        let listed: Vec<&str> = found.leftovers.iter().map(|l| l.repo.as_str()).collect();
        assert_eq!(listed, ["app", "app"]);
        assert_eq!(found.errors.len(), 1, "one error per repo");
        assert_eq!(found.errors[0].repo, "broken");
        assert!(found.errors[0].error.contains("HTTP 502"));
    }

    #[test]
    fn an_unknown_repo_is_an_error() {
        let f = Fixture::new();
        let found = WorktreeManager::new(&f.conn, &f.config).leftovers(Some("no-such-repo"));
        assert!(found.is_err());
    }

    #[test]
    fn listing_removes_nothing() {
        let mut f = Fixture::new();
        let ticket = f.ticket("42", "closed");
        let kept = f.worktree("feat-a", Some(&ticket));
        // This one the cleanup would remove, so it isn't a leftover.
        let merged = f.worktree("feat-b", Some(&ticket));
        f.pr("feat-b", BranchPrState::Merged, Some(AFTER));
        let rows = f.rows();

        assert_eq!(f.only().worktree, "feat-a");

        assert_eq!(f.rows(), rows);
        assert!(kept.exists() && merged.exists());
        for branch in ["feat-a", "feat-b"] {
            assert!(branch_exists(f.repo().to_str().unwrap(), branch));
        }
    }

    #[test]
    fn what_cant_be_read_is_unknown_and_not_zero() {
        let f = Fixture::new();
        let ticket = f.ticket("42", "closed");
        let folder = f.worktree("feat-a", Some(&ticket));
        std::fs::remove_dir_all(folder).unwrap();

        let found = f.only();

        assert_eq!(found.size_bytes, None);
        assert_eq!(found.uncommitted_files, None);
        assert_eq!(found.unpushed_commits, Some(Vec::new()), "from the branch");
    }

    #[cfg(unix)]
    #[test]
    fn the_size_counts_a_hard_linked_file_once_and_follows_no_symlink() {
        const BIG: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let (outside, folder) = (dir.path().join("outside"), dir.path().join("wt"));
        std::fs::create_dir_all(folder.join("target")).unwrap();
        std::fs::write(&outside, vec![1u8; BIG]).unwrap();
        std::fs::write(folder.join("lib"), vec![1u8; BIG]).unwrap();
        std::fs::hard_link(folder.join("lib"), folder.join("target/lib")).unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("link")).unwrap();

        let size = scan_folder(&folder).size_bytes.unwrap() as usize;

        assert!((BIG..BIG + BIG / 2).contains(&size), "{size}");
    }
}
