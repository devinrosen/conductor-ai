//! A queued release (#4454): `conductor queue add <repo> --release X.Y.Z`.
//!
//! The release is stored in `queue_releases` (migration 127), and the queue runner starts the
//! `release` workflow for it once it is due ([`start_due`]): its milestone has no open issue and
//! every queue item for `release/<version>` merged or was closed. The run starts outside the
//! queue, in the worktree `chore-release-<version>` ([`prepare_release_worktree`]), so items of
//! other repos and bases go on beside it. The runner then follows the run: `running`, `failed`
//! with a reason ([`reason_of_failed_run`]), `running` again when a person resumed it, and `done`
//! once the release watch finds it shipped. A `done` row is kept, so that a shipped release isn't
//! queued again; `queue status` shows it as no queued release (`queued: null`).
//!
//! This module has all the SQL on `queue_releases`, the rules, and the one function of each
//! action: [`queue_release`] and [`unqueue_release`].

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::release_wait::{
    live_milestone_issues, live_release_pr, live_tag_on_default, queue_goes_into,
    repo_has_release_workflow, repo_release_tag, version_is_safe, Milestone, QueueRelease,
    ReleasePr, RELEASE_PREFIX,
};
use super::{find_repo, QueueItem, QueueState};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;
use crate::worktree::Worktree;

/// A queued release as `queue status --json` and `GET /api/queue` show it, in `queued` of its
/// entry of `runner.releases`. A release that isn't queued, or that shipped, has `null` there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueuedRelease {
    /// Its id (a ULID), which a new `queue add --release` after a remove changes.
    pub id: String,
    /// When it was queued (RFC 3339).
    pub added_at: String,
    pub state: QueuedReleaseState,
}

/// Where a queued release is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueuedReleaseState {
    /// It waits for its milestone: the runner starts it once nothing is open.
    Waiting,
    /// Its `release` run goes on, or waits at its gate for a person.
    Running { run_id: String },
    /// It failed: its run failed or was rejected at its gate, or its worktree couldn't be used
    /// (then `run_id` is `null`). A person resumes the run, which the runner follows again, or
    /// removes the release and adds it again for a new run.
    Failed {
        run_id: Option<String>,
        reason: String,
    },
}

/// The stored state of a row, with the data each state has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowState {
    Waiting,
    Running {
        run_id: String,
    },
    Failed {
        run_id: Option<String>,
        reason: String,
    },
    /// It shipped: kept, never shown.
    Done,
}

impl RowState {
    fn name(&self) -> &'static str {
        match self {
            RowState::Waiting => "waiting",
            RowState::Running { .. } => "running",
            RowState::Failed { .. } => "failed",
            RowState::Done => "done",
        }
    }

    /// The state stored as `state`, `run_id` and `reason`. A state that lacks the data it needs
    /// is an error: the row is damaged.
    fn parse(
        id: &str,
        state: &str,
        run_id: Option<String>,
        reason: Option<String>,
    ) -> Result<Self> {
        let damaged = |what: &str| {
            ConductorError::Workflow(format!("queue_releases row {id} is {state} but has {what}"))
        };
        Ok(match state {
            "waiting" => RowState::Waiting,
            "running" => RowState::Running {
                run_id: run_id.ok_or_else(|| damaged("no run"))?,
            },
            "failed" => RowState::Failed {
                run_id,
                reason: reason.ok_or_else(|| damaged("no reason"))?,
            },
            "done" => RowState::Done,
            other => {
                return Err(ConductorError::Workflow(format!(
                    "queue_releases has an unknown state {other:?}"
                )))
            }
        })
    }
}

/// A row of `queue_releases`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueReleaseRow {
    pub id: String,
    pub repo_id: String,
    pub version: String,
    pub state: RowState,
    pub added_at: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

impl QueueReleaseRow {
    /// The release as `queue status` shows it: `None` once it is done.
    pub fn shown(&self) -> Option<QueuedRelease> {
        let state = match &self.state {
            RowState::Done => return None,
            RowState::Waiting => QueuedReleaseState::Waiting,
            RowState::Running { run_id } => QueuedReleaseState::Running {
                run_id: run_id.clone(),
            },
            RowState::Failed { run_id, reason } => QueuedReleaseState::Failed {
                run_id: run_id.clone(),
                reason: reason.clone(),
            },
        };
        Some(QueuedRelease {
            id: self.id.clone(),
            added_at: self.added_at.clone(),
            state,
        })
    }
}

const ROW_COLUMNS: &str =
    "id, repo_id, version, state, run_id, reason, added_at, started_at, ended_at";

/// The columns of a row as stored, before the state is checked.
type RawRow = (QueueReleaseRow, String, Option<String>, Option<String>);

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        QueueReleaseRow {
            id: r.get(0)?,
            repo_id: r.get(1)?,
            version: r.get(2)?,
            state: RowState::Waiting,
            added_at: r.get(6)?,
            started_at: r.get(7)?,
            ended_at: r.get(8)?,
        },
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

/// Check the stored state once, when the row is read.
fn with_state((row, state, run_id, reason): RawRow) -> Result<QueueReleaseRow> {
    Ok(QueueReleaseRow {
        state: RowState::parse(&row.id, &state, run_id, reason)?,
        ..row
    })
}

/// Every queued release, the done ones too, in the order they were queued.
pub fn list_queued(conn: &Connection) -> Result<Vec<QueueReleaseRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM queue_releases ORDER BY added_at, id"
    ))?;
    let rows = stmt
        .query_map([], read_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(with_state).collect()
}

/// The queued releases that aren't done: the ones the runner follows.
pub fn list_open(conn: &Connection) -> Result<Vec<QueueReleaseRow>> {
    Ok(list_queued(conn)?
        .into_iter()
        .filter(|r| r.state != RowState::Done)
        .collect())
}

/// The row of release `version` of the repo `repo_id`, done or not.
pub fn find_queued(
    conn: &Connection,
    repo_id: &str,
    version: &str,
) -> Result<Option<QueueReleaseRow>> {
    let row = conn
        .query_row(
            &format!(
                "SELECT {ROW_COLUMNS} FROM queue_releases \
                 WHERE repo_id = :repo_id AND version = :version"
            ),
            named_params! { ":repo_id": repo_id, ":version": version },
            read_row,
        )
        .optional()?;
    row.map(with_state).transpose()
}

/// The row `id` is running `run_id`, since `now` unless it had started before (a resume). Returns
/// whether the row was there: one removed meanwhile is left alone.
pub fn set_running(conn: &Connection, id: &str, run_id: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE queue_releases SET state = 'running', run_id = :run_id, reason = NULL, \
         started_at = COALESCE(started_at, :now), ended_at = NULL WHERE id = :id",
        named_params! { ":id": id, ":run_id": run_id, ":now": now.to_rfc3339() },
    )? > 0)
}

/// The row `id` failed at `now` for `reason`, with its run when it has one.
pub fn set_failed(
    conn: &Connection,
    id: &str,
    run_id: Option<&str>,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE queue_releases SET state = 'failed', run_id = :run_id, reason = :reason, \
         ended_at = :now WHERE id = :id",
        named_params! {
            ":id": id, ":run_id": run_id, ":reason": reason, ":now": now.to_rfc3339(),
        },
    )? > 0)
}

/// The row `id` shipped at `now`.
pub fn set_done(conn: &Connection, id: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE queue_releases SET state = 'done', reason = NULL, ended_at = :now WHERE id = :id",
        named_params! { ":id": id, ":now": now.to_rfc3339() },
    )? > 0)
}

// ---------------------------------------------------------------------------------------
// Queueing and unqueueing
// ---------------------------------------------------------------------------------------

/// What [`queue_release`] asks of GitHub and origin. Tests fake it; [`LiveReleaseLookup`] asks
/// `gh` and `git`.
pub trait ReleaseLookup {
    /// Whether release `version` of `repo` shipped: its PR into the default branch merged and its
    /// tag is on that branch.
    fn shipped(&self, repo: &Repo, version: &str) -> Result<bool>;
    /// Whether origin has the branch `release/<version>`.
    fn branch_on_origin(&self, repo: &Repo, version: &str) -> Result<bool>;
    /// The GitHub milestone titled `version`, with its issues.
    fn milestone(&self, repo: &Repo, version: &str) -> Result<Option<Milestone>>;
}

/// [`ReleaseLookup`] by `gh` and `git` from the repo's checkout.
pub struct LiveReleaseLookup;

impl ReleaseLookup for LiveReleaseLookup {
    fn shipped(&self, repo: &Repo, version: &str) -> Result<bool> {
        if !matches!(live_release_pr(repo, version)?, ReleasePr::Merged(_)) {
            return Ok(false);
        }
        let tag = repo_release_tag(repo, version)?;
        Ok(live_tag_on_default(repo, &tag)?.is_some())
    }

    fn branch_on_origin(&self, repo: &Repo, version: &str) -> Result<bool> {
        crate::worktree::remote_branch_exists(
            Path::new(&repo.local_path),
            &format!("{RELEASE_PREFIX}{version}"),
        )
    }

    fn milestone(&self, repo: &Repo, version: &str) -> Result<Option<Milestone>> {
        live_milestone_issues(repo, version)
    }
}

/// What [`queue_release`] queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseQueued {
    pub repo: String,
    pub version: String,
    pub queued: QueuedRelease,
    /// The milestone's open issues, `#n`; `None` when the milestone couldn't be read or the repo
    /// has none.
    pub open_issues: Option<Vec<String>>,
}

impl ReleaseQueued {
    /// `Release conductor-ai 0.55.0 is queued: it starts when its milestone is done (2 open
    /// issues: #41, #42).`
    pub fn text(&self) -> String {
        let head = format!(
            "Release {} {} is queued: it starts when its milestone is done",
            self.repo, self.version
        );
        match self.open_issues.as_deref() {
            Some([]) => format!("{head} (no open issue left)."),
            Some([one]) => format!("{head} (1 open issue: {one})."),
            Some(open) => format!("{head} ({} open issues: {}).", open.len(), open.join(", ")),
            None => format!("{head}."),
        }
    }
}

fn refused(message: String) -> ConductorError {
    ConductorError::InvalidInput(message)
}

/// Queue release `version` of the repo `repo_slug` at `now` (`conductor queue add <repo>
/// --release <version>`). Refused, adding nothing, with [`ConductorError::InvalidInput`] (exit
/// 27): a version that can't name a branch, a repo without a `release` workflow, a release queued
/// already, one that shipped, and one whose branch origin doesn't have and that no unfinished
/// queue item goes into.
pub fn queue_release(
    conn: &Connection,
    config: &Config,
    repo_slug: &str,
    version: &str,
    lookup: &dyn ReleaseLookup,
    now: DateTime<Utc>,
) -> Result<ReleaseQueued> {
    let version = version.trim();
    if !version_is_safe(version) {
        return Err(refused(format!(
            "{version:?} can't name a release: use letters, digits, `.`, `-` and `_`"
        )));
    }
    let repo = find_repo(conn, config, repo_slug)?;
    if !repo_has_release_workflow(&repo) {
        return Err(refused(format!(
            "{} has no `release` workflow, in its checkout or its pipeline base, so the runner \
             can't start its release",
            repo.slug
        )));
    }
    let queued = find_queued(conn, &repo.id, version)?;
    match queued.as_ref().map(|r| &r.state) {
        Some(RowState::Done) => {
            return Err(refused(format!(
                "release {} {version} has shipped already",
                repo.slug
            )))
        }
        Some(_) => {
            return Err(refused(format!(
                "release {} {version} is queued already; `conductor queue remove {} --release \
                 {version}` unqueues it",
                repo.slug, repo.slug
            )))
        }
        None => {}
    }
    if lookup.shipped(&repo, version)? {
        return Err(refused(format!(
            "release {} {version} has shipped already: its PR merged and its tag is on {}",
            repo.slug, repo.default_branch
        )));
    }
    let items = super::store::list_live_items(conn)?;
    if !queue_goes_into(&items, &repo.id, version) && !lookup.branch_on_origin(&repo, version)? {
        return Err(refused(format!(
            "origin of {} has no branch {RELEASE_PREFIX}{version}, and no queued item goes into \
             it",
            repo.slug
        )));
    }
    let open_issues = match lookup.milestone(&repo, version) {
        Ok(milestone) => milestone.map(|m| {
            m.issues
                .iter()
                .filter(|i| i.open)
                .map(|i| format!("#{}", i.number))
                .collect()
        }),
        Err(e) => {
            tracing::warn!(
                "queue add --release: reading milestone {version} of {}: {e}",
                repo.slug
            );
            None
        }
    };
    let id = crate::new_id();
    conn.execute(
        "INSERT INTO queue_releases (id, repo_id, version, state, added_at) \
         VALUES (:id, :repo_id, :version, :state, :now)",
        named_params! {
            ":id": id, ":repo_id": repo.id, ":version": version,
            ":state": RowState::Waiting.name(), ":now": now.to_rfc3339(),
        },
    )?;
    Ok(ReleaseQueued {
        repo: repo.slug,
        version: version.to_string(),
        queued: QueuedRelease {
            id,
            added_at: now.to_rfc3339(),
            state: QueuedReleaseState::Waiting,
        },
        open_issues,
    })
}

/// What [`unqueue_release`] removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseUnqueued {
    pub repo: String,
    pub version: String,
    /// The run it had going on, which goes on: removing the release doesn't stop it.
    pub running: Option<String>,
}

impl ReleaseUnqueued {
    /// `Release conductor-ai 0.55.0 is no longer queued.`
    pub fn text(&self) -> String {
        let head = format!(
            "Release {} {} is no longer queued.",
            self.repo, self.version
        );
        match &self.running {
            Some(run) => {
                format!("{head} Its run {run} goes on; `conductor workflow cancel {run}` stops it.")
            }
            None => head,
        }
    }
}

/// Unqueue release `version` of the repo `repo_slug` (`conductor queue remove <repo> --release
/// <version>`). One that isn't queued, or that shipped, is refused with
/// [`ConductorError::InvalidInput`] (exit 27). A run it started isn't touched.
pub fn unqueue_release(
    conn: &Connection,
    config: &Config,
    repo_slug: &str,
    version: &str,
) -> Result<ReleaseUnqueued> {
    let version = version.trim();
    let repo = find_repo(conn, config, repo_slug)?;
    let row = find_queued(conn, &repo.id, version)?.filter(|r| r.state != RowState::Done);
    let Some(row) = row else {
        return Err(refused(format!(
            "release {} {version} isn't queued",
            repo.slug
        )));
    };
    conn.execute(
        "DELETE FROM queue_releases WHERE id = :id",
        named_params! { ":id": row.id },
    )?;
    Ok(ReleaseUnqueued {
        repo: repo.slug,
        version: version.to_string(),
        running: match row.state {
            RowState::Running { run_id } => Some(run_id),
            _ => None,
        },
    })
}

// ---------------------------------------------------------------------------------------
// The rules
// ---------------------------------------------------------------------------------------

/// Whether the runner starts the queued release of `repo_id` `version` now, by what the release
/// watch last found of it (`release`) and the queue's `items`: it is ready and hasn't shipped,
/// and every item for `release/<version>` merged, was closed or was cancelled. A handed-off item
/// (a person's PR still to merge), a parked one and one under way hold it.
pub fn start_due<'a>(
    release: &QueueRelease,
    items: impl IntoIterator<Item = &'a QueueItem>,
    repo_id: &str,
    version: &str,
) -> bool {
    let branch = format!("{RELEASE_PREFIX}{version}");
    release.ready
        && !release.shipped
        && items
            .into_iter()
            .filter(|i| i.repo_id == repo_id && i.base_branch.trim() == branch)
            .all(|i| {
                matches!(
                    i.state,
                    QueueState::Merged | QueueState::Closed | QueueState::Cancelled
                )
            })
}

/// `#41`, `#41 and #42`, `#41, #42 and #43`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// The queued release in words, for the `Release` line of `queue status`: `queued, starts when #41
/// and #42 are closed`, `running (run …), waits at its gate for a person` or `failed, <reason>
/// (run …)`. `gate_waiting` says whether its run waits at a gate.
pub fn describe(release: &QueueRelease, queued: &QueuedRelease, gate_waiting: bool) -> String {
    match &queued.state {
        QueuedReleaseState::Waiting => {
            let open: Vec<String> = release
                .open_issues
                .iter()
                .map(|label| label.split_whitespace().next().unwrap_or(label).to_string())
                .collect();
            match open.as_slice() {
                [] if release.ready => "queued, starts at the runner's next check".to_string(),
                [] => format!(
                    "queued, starts when its milestone is done and its items for \
                     {RELEASE_PREFIX}{} have merged",
                    release.version
                ),
                [_] => format!("queued, starts when {} is closed", open[0]),
                _ => format!("queued, starts when {} are closed", and_list(&open)),
            }
        }
        QueuedReleaseState::Running { run_id } if gate_waiting => {
            format!("running (run {run_id}), waits at its gate for a person")
        }
        QueuedReleaseState::Running { run_id } => format!("running (run {run_id})"),
        QueuedReleaseState::Failed {
            run_id: Some(run_id),
            reason,
        } => format!("failed, {reason} (run {run_id})"),
        QueuedReleaseState::Failed {
            run_id: None,
            reason,
        } => format!("failed, {reason}"),
    }
}

/// Why the run `run_id` of a queued release failed: `rejected at the gate: <feedback>` when a
/// person rejected its gate, else the failure chain's stop reason or cause, else its own error.
pub fn reason_of_failed_run(conn: &Connection, run_id: &str) -> Result<String> {
    let rejected = crate::workflow::runs_stopped_by_a_rejection(conn, &[run_id.to_string()])?;
    if rejected.contains(run_id) {
        let feedback = crate::workflow::rejected_gate_feedback(conn, run_id)?;
        let feedback = feedback
            .map(|f| f.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|f| !f.is_empty());
        return Ok(match feedback {
            Some(f) => format!("rejected at the gate: {f}"),
            None => "rejected at the gate".to_string(),
        });
    }
    if let Some(reason) = crate::workflow::run_stop_reason(conn, run_id) {
        return Ok(reason);
    }
    if let Some(cause) = crate::workflow::run_failure_cause(conn, run_id) {
        return Ok(cause);
    }
    let run = crate::workflow::get_workflow_run(conn, run_id)?;
    Ok(match run {
        Some(run) => run
            .run
            .error
            .clone()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| format!("its run ended {}", run.run.status)),
        None => format!("its run {run_id} is gone"),
    })
}

// ---------------------------------------------------------------------------------------
// The worktree
// ---------------------------------------------------------------------------------------

/// The name of the worktree a queued release runs in: `chore-release-<version>`.
pub fn worktree_name(version: &str) -> String {
    format!("chore-release-{version}")
}

/// What [`check_worktree`] found of a worktree that exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCheck {
    /// Clean and at the branch's tip: used as it is.
    AtTip,
    /// Clean and behind the tip: fast-forwarded to it.
    FastForwarded,
    /// It has uncommitted changes or commits of its own, and is left as it is: why, naming it.
    Refused(String),
}

/// What [`prepare_release_worktree`] gives.
#[derive(Debug, Clone)]
pub enum ReleaseWorktree {
    Ready(Box<Worktree>),
    /// The worktree exists but can't be used; nothing in it was touched.
    Refused {
        reason: String,
    },
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String> {
    let out = crate::git::check_output(crate::git::git_in(dir).args(args))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// At most five lines of `text`, joined with `; `, and how many more there are.
fn few(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let shown = lines.iter().take(5).copied().collect::<Vec<_>>().join("; ");
    match lines.len() {
        n if n > 5 => format!("{shown} and {} more", n - 5),
        _ => shown,
    }
}

/// Check the worktree `name` at `dir` against `origin/<branch>`, fetched first, and bring it to
/// the tip when it is clean and behind, by a fast-forward only. Nothing is ever reset or cleaned:
/// uncommitted changes (ignored files aside) or commits that origin's branch doesn't have refuse
/// it, with a reason that names it and what is in it. A git failure is an error.
pub fn check_worktree(dir: &Path, name: &str, branch: &str) -> Result<WorktreeCheck> {
    let spec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    git_out(dir, &["fetch", "--quiet", "origin", &spec])?;
    let remote = format!("refs/remotes/origin/{branch}");
    let place = format!("the worktree {name} ({})", dir.display());
    let changed = git_out(dir, &["status", "--porcelain", "--untracked-files=all"])?;
    if !changed.is_empty() {
        return Ok(WorktreeCheck::Refused(format!(
            "{place} has uncommitted changes: {}; commit, move or remove them, then remove the \
             release and add it again",
            few(&changed)
        )));
    }
    let own = git_out(dir, &["log", "--format=%h %s", &format!("{remote}..HEAD")])?;
    if !own.is_empty() {
        return Ok(WorktreeCheck::Refused(format!(
            "{place} has commits that origin's {branch} doesn't have: {}; push or drop them, then \
             remove the release and add it again",
            few(&own)
        )));
    }
    let behind = git_out(dir, &["rev-list", &format!("HEAD..{remote}")])?;
    if behind.is_empty() {
        return Ok(WorktreeCheck::AtTip);
    }
    git_out(dir, &["merge", "--ff-only", "--quiet", &remote])?;
    Ok(WorktreeCheck::FastForwarded)
}

/// The worktree release `version` of `repo` runs in: `chore-release-<version>`, created from
/// origin's `release/<version>` when it doesn't exist, else checked by [`check_worktree`]. For
/// the real launcher.
pub fn prepare_release_worktree(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    version: &str,
) -> Result<ReleaseWorktree> {
    use crate::worktree::{WorktreeCreateOptions, WorktreeManager, WorktreeStatus};
    let name = worktree_name(version);
    let branch = format!("{RELEASE_PREFIX}{version}");
    let manager = WorktreeManager::new(conn, config);
    let existing = match manager.get_by_slug(&repo.id, &name) {
        Ok(wt) => Some(wt),
        Err(ConductorError::WorktreeNotFound { .. }) => None,
        Err(e) => {
            return Err(ConductorError::Workflow(format!(
                "looking up the worktree {name} of {}: {e}",
                repo.slug
            )))
        }
    }
    .filter(|wt| matches!(wt.status, WorktreeStatus::Active) && Path::new(&wt.path).exists());
    let worktree = match existing {
        Some(wt) => wt,
        None => {
            let (wt, warnings) = manager.create(
                &repo.slug,
                &name,
                WorktreeCreateOptions {
                    from_branch: Some(branch.clone()),
                    from_remote_base: true,
                    ..Default::default()
                },
            )?;
            for w in warnings {
                tracing::warn!("queue: the worktree {name} of {branch}: {w}");
            }
            wt
        }
    };
    match check_worktree(Path::new(&worktree.path), &name, &branch)? {
        WorktreeCheck::AtTip | WorktreeCheck::FastForwarded => {
            Ok(ReleaseWorktree::Ready(Box::new(worktree)))
        }
        WorktreeCheck::Refused(reason) => Ok(ReleaseWorktree::Refused { reason }),
    }
}

#[cfg(test)]
mod tests;
