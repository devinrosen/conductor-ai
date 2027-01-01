//! The device suites on a base branch (#4491): `[queue.branch_suites]` in a repo's
//! `pipeline.toml` runs verify's device stage on a base branch after every
//! `merges_between_runs` merges the queue makes into it, instead of for each ticket. With
//! `runs_only_at_release = true` (#4594) it never starts a run by itself: the repo's release runs
//! the suites, and `--run` still starts one.
//!
//! - **Counting.** [`record_merge`] keeps one row per queue merge into a matching base in
//!   `queue_branch_suite_merges`, so a restart keeps the count. The count is the rows: a pass
//!   deletes those its commit contains, and `--accept` deletes them all.
//! - **Running.** [`advance`] (the runner's pass, at each poll) settles the run on record and
//!   starts one when the count reaches the setting, read from the registered checkout each time;
//!   never by the count when the suites run only at the release ([`Cadence::AtRelease`]).
//!   The run is the base workflow [`WORKFLOW`], whose one script step [`STEP`] has verify's
//!   device step name, so it takes the repo's pool for device suites. It is a run outside the
//!   queue, in a worktree of its own ([`worktree_name`]), and it waits in its pool behind the
//!   steps already in line ([`BRANCH_SUITES_PRIORITY`]).
//! - **Failing.** A failure gets one more run on the same commit. A second failure holds the
//!   queue's merges into that base ([`hold_reason`]), until `conductor queue branch-suites --run`
//!   passes or a person accepts it (`--accept`). A run that never got to its checks (cancelled,
//!   or its place lost) holds nothing and starts again after [`NOT_RUN_RETRY_MINUTES`].
//!
//! All SQL on both tables is here.

use std::collections::HashSet;
use std::path::Path;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::Serialize;

use super::actor::{record_action, ActionRecord, Caller, QueueActionKind};
use super::runkon::launcher::{BranchSuitesRequest, QueueLauncher};
use super::watch::authorize::{authorize, AgentAction};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::pipeline::{BranchSuitesCadence as Cadence, BranchSuitesConfig};
use crate::repo::Repo;
use crate::waits::{ActionKind, PersonRequest, PersonRequestKind, RequestAction, Subject, Wait};

/// The base workflow a run of the suites is.
pub const WORKFLOW: &str = "branch-suites";

/// Its one step: verify's device step name, so `[step_pools] verify-device` gives it its pool.
pub const STEP: &str = "verify-device";

/// The `since` of a run when no good commit is known: a ref that doesn't exist, so verify finds no
/// merge base, warns, and plans every device check (the safe direction).
pub const NO_GOOD_COMMIT: &str = "branch-suites-no-good-commit";

/// The command that runs the suites of `base` again (`run`) or shows their state (#4491). One
/// copy for the hold text, `queue status`, the notification and `needs-you`.
pub fn retry_command(repo_slug: &str, base: &str, run: bool) -> String {
    let flag = if run { " --run" } else { "" };
    format!("conductor queue branch-suites {repo_slug} --base {base}{flag}")
}

/// `[queue.branch_suites]` of `repo`'s registered checkout, read now. The one read the merge
/// counter, the runner and `queue status` share; each keeps its own error policy.
pub fn read_setting(local_path: &str) -> Result<Option<BranchSuitesConfig>> {
    crate::pipeline::read_branch_suites(Path::new(local_path))
}

/// A base branch name that may reach git as an argument: not an option, and a valid ref name.
pub fn check_base_name(base: &str) -> Result<()> {
    let valid = !base.is_empty()
        && !base.starts_with('-')
        && crate::git::check_output(std::process::Command::new("git").args([
            "check-ref-format",
            "--branch",
            base,
        ]))
        .is_ok();
    if valid {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(format!(
            "`{base}` is not a valid base branch name"
        )))
    }
}

/// `--run` and `--accept` act on a base the repo's `[queue.branch_suites]` covers, by a valid
/// branch name.
pub fn check_base(repo: &Repo, base: &str) -> Result<()> {
    check_base_name(base)?;
    match read_setting(&repo.local_path)? {
        Some(setting) if setting.matches(base) => Ok(()),
        Some(_) => Err(ConductorError::InvalidInput(format!(
            "`[queue.branch_suites]` of {} doesn't cover {base}: its `base_branch` doesn't match",
            repo.slug
        ))),
        None => Err(ConductorError::InvalidInput(format!(
            "{} has no `[queue.branch_suites]` in .conductor/pipeline.toml",
            repo.slug
        ))),
    }
}

/// How long after a run that never got to its checks the next one starts.
pub const NOT_RUN_RETRY_MINUTES: i64 = 10;

/// Where a run of the suites stands in its pool's line: behind every step that waits, also
/// those that join later. runkon-pool ranks lower values first.
pub const BRANCH_SUITES_PRIORITY: i64 = i64::MAX;

/// How a run of the suites ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    /// It hasn't ended.
    Going,
    /// Its device stage passed, or had nothing to run.
    Passed,
    /// Its device stage failed: the failing checks and tests.
    Failed(Vec<String>),
    /// It never got to its checks: cancelled, failed before its step had a result, or gone.
    NotRun(String),
}

/// What is stored of one repo's base branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SuitesState {
    pub repo_id: String,
    pub base_branch: String,
    /// The commit of the last run that passed, or that a person accepted.
    pub last_good_sha: Option<String>,
    pub last_good_at: Option<String>,
    /// `passed` or `accepted`.
    pub last_good_kind: Option<String>,
    /// Set by `--accept`: the suites run again after the next merge (unless they run only at
    /// the release).
    pub run_after_next_merge: bool,
    /// The run going on, or ended and not yet settled.
    pub run_id: Option<String>,
    pub run_sha: Option<String>,
    /// The run's `FEATURE_BASE_BRANCH`: empty when no good commit was known.
    pub run_since_sha: Option<String>,
    #[serde(skip)]
    pub run_through_seq: Option<i64>,
    /// 1, or 2 for the rerun after a failure and for `--run`; 0 when no run is wanted.
    pub attempt: i64,
    /// `runner`, `person` or `agent`.
    pub requested_by: Option<String>,
    pub last_run_id: Option<String>,
    pub last_run_sha: Option<String>,
    /// `passed`, `failed` or `not_run`.
    pub last_result: Option<String>,
    pub last_run_at: Option<String>,
    pub last_failures: Vec<String>,
    /// A run that never got to its checks starts again only after this.
    pub retry_after: Option<String>,
    /// The hold: set when the suites failed twice.
    pub held_at: Option<String>,
    pub held_sha: Option<String>,
    pub held_failures: Vec<String>,
}

impl SuitesState {
    fn new(repo_id: &str, base: &str) -> Self {
        SuitesState {
            repo_id: repo_id.to_string(),
            base_branch: base.to_string(),
            ..SuitesState::default()
        }
    }

    /// Whether the queue's merges into the base are held.
    pub fn is_held(&self) -> bool {
        self.held_at.is_some()
    }

    /// Whether the base is current (#4782): an unfinished queue item has it as its base (its
    /// `(repo ID, base)` is in `unfinished`), a run of its suites is going on or starts again
    /// later, or its merges are held. `queue status` without `--all` lists only these.
    pub fn is_current(&self, unfinished: &HashSet<(String, String)>) -> bool {
        self.run_id.is_some()
            || self.retry_after.is_some()
            || self.is_held()
            || unfinished.contains(&(self.repo_id.clone(), self.base_branch.clone()))
    }
}

/// One of the queue's merges into a base since its last good commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MergedPr {
    #[serde(skip)]
    pub seq: i64,
    pub item_id: String,
    /// The item's ticket, as `<repo>#<n>`.
    pub ticket: Option<String>,
    pub pr_number: Option<i64>,
    pub merged_at: String,
}

impl MergedPr {
    /// `#<pr>`, else the ticket, else the item.
    pub fn label(&self) -> String {
        match (self.pr_number, &self.ticket) {
            (Some(n), _) => format!("#{n}"),
            (None, Some(ticket)) => ticket.clone(),
            (None, None) => self.item_id.clone(),
        }
    }
}

fn stored(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_list(text: Option<String>) -> Vec<String> {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn list_text(list: &[String]) -> Option<String> {
    (!list.is_empty()).then(|| serde_json::to_string(list).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------
// The tables
// ---------------------------------------------------------------------------------------

const COLUMNS: &str = "repo_id, base_branch, last_good_sha, last_good_at, last_good_kind, \
     run_after_next_merge, run_id, run_sha, run_since_sha, run_through_seq, attempt, requested_by, \
     last_run_id, last_run_sha, last_result, last_run_at, last_failures, retry_after, held_at, \
     held_sha, held_failures";

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<SuitesState> {
    Ok(SuitesState {
        repo_id: r.get(0)?,
        base_branch: r.get(1)?,
        last_good_sha: r.get(2)?,
        last_good_at: r.get(3)?,
        last_good_kind: r.get(4)?,
        run_after_next_merge: r.get::<_, i64>(5)? != 0,
        run_id: r.get(6)?,
        run_sha: r.get(7)?,
        run_since_sha: r.get(8)?,
        run_through_seq: r.get(9)?,
        attempt: r.get(10)?,
        requested_by: r.get(11)?,
        last_run_id: r.get(12)?,
        last_run_sha: r.get(13)?,
        last_result: r.get(14)?,
        last_run_at: r.get(15)?,
        last_failures: parse_list(r.get(16)?),
        retry_after: r.get(17)?,
        held_at: r.get(18)?,
        held_sha: r.get(19)?,
        held_failures: parse_list(r.get(20)?),
    })
}

/// The stored state of `repo_id`'s `base`, when there is one.
pub fn read_state(conn: &Connection, repo_id: &str, base: &str) -> Result<Option<SuitesState>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM queue_branch_suites \
                 WHERE repo_id = :repo AND base_branch = :base"
            ),
            named_params! { ":repo": repo_id, ":base": base },
            row_of,
        )
        .optional()?)
}

/// [`read_state`], or the state of a base with nothing on record yet.
fn state_or_new(conn: &Connection, repo_id: &str, base: &str) -> Result<SuitesState> {
    Ok(read_state(conn, repo_id, base)?.unwrap_or_else(|| SuitesState::new(repo_id, base)))
}

/// Every stored state, by repo and base.
pub fn all_states(conn: &Connection) -> Result<Vec<SuitesState>> {
    query_collect(
        conn,
        &format!("SELECT {COLUMNS} FROM queue_branch_suites ORDER BY repo_id, base_branch"),
        [],
        row_of,
    )
}

pub(crate) fn write_state(conn: &Connection, state: &SuitesState) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO queue_branch_suites ({COLUMNS}) VALUES (:repo, :base, :good, :good_at, \
             :good_kind, :after_next, :run, :run_sha, :since, :through, :attempt, :by, :last_run, \
             :last_sha, :last_result, :last_at, :last_failures, :retry_after, :held_at, \
             :held_sha, :held_failures) \
             ON CONFLICT (repo_id, base_branch) DO UPDATE SET \
             last_good_sha = excluded.last_good_sha, last_good_at = excluded.last_good_at, \
             last_good_kind = excluded.last_good_kind, \
             run_after_next_merge = excluded.run_after_next_merge, run_id = excluded.run_id, \
             run_sha = excluded.run_sha, run_since_sha = excluded.run_since_sha, \
             run_through_seq = excluded.run_through_seq, attempt = excluded.attempt, \
             requested_by = excluded.requested_by, last_run_id = excluded.last_run_id, \
             last_run_sha = excluded.last_run_sha, last_result = excluded.last_result, \
             last_run_at = excluded.last_run_at, last_failures = excluded.last_failures, \
             retry_after = excluded.retry_after, held_at = excluded.held_at, \
             held_sha = excluded.held_sha, held_failures = excluded.held_failures"
        ),
        named_params! {
            ":repo": state.repo_id,
            ":base": state.base_branch,
            ":good": state.last_good_sha,
            ":good_at": state.last_good_at,
            ":good_kind": state.last_good_kind,
            ":after_next": i64::from(state.run_after_next_merge),
            ":run": state.run_id,
            ":run_sha": state.run_sha,
            ":since": state.run_since_sha,
            ":through": state.run_through_seq,
            ":attempt": state.attempt,
            ":by": state.requested_by,
            ":last_run": state.last_run_id,
            ":last_sha": state.last_run_sha,
            ":last_result": state.last_result,
            ":last_at": state.last_run_at,
            ":last_failures": list_text(&state.last_failures),
            ":retry_after": state.retry_after,
            ":held_at": state.held_at,
            ":held_sha": state.held_sha,
            ":held_failures": list_text(&state.held_failures),
        },
    )?;
    Ok(())
}

/// The queue's merges into `repo_id`'s `base` since its last good commit, oldest first.
pub fn merges_since_good(conn: &Connection, repo_id: &str, base: &str) -> Result<Vec<MergedPr>> {
    query_collect(
        conn,
        "SELECT seq, item_id, ticket, pr_number, merged_at FROM queue_branch_suite_merges \
         WHERE repo_id = :repo AND base_branch = :base ORDER BY seq",
        named_params! { ":repo": repo_id, ":base": base },
        |r| {
            Ok(MergedPr {
                seq: r.get(0)?,
                item_id: r.get(1)?,
                ticket: r.get(2)?,
                pr_number: r.get(3)?,
                merged_at: r.get(4)?,
            })
        },
    )
}

fn delete_merges_through(conn: &Connection, repo_id: &str, base: &str, seq: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM queue_branch_suite_merges \
         WHERE repo_id = :repo AND base_branch = :base AND seq <= :seq",
        named_params! { ":repo": repo_id, ":base": base, ":seq": seq },
    )?;
    Ok(())
}

/// A merge of the queue's to count.
#[derive(Debug, Clone, Copy)]
pub struct Merge<'a> {
    pub repo_id: &'a str,
    pub base: &'a str,
    pub item_id: &'a str,
    /// `<repo>#<n>`.
    pub ticket: &'a str,
    pub pr_number: Option<i64>,
}

/// Count the queue's merge `merge` into its base, once per item, when `setting` (read now) is
/// there and covers the base. Returns whether it was counted.
pub fn record_merge(
    conn: &Connection,
    setting: Option<&BranchSuitesConfig>,
    merge: &Merge<'_>,
    now: DateTime<Utc>,
) -> Result<bool> {
    if !setting.is_some_and(|s| s.matches(merge.base)) {
        return Ok(false);
    }
    let tx = crate::db::immediate(conn)?;
    let added = tx.execute(
        "INSERT INTO queue_branch_suite_merges \
         (repo_id, base_branch, item_id, ticket, pr_number, merged_at) \
         SELECT :repo, :base, :item, :ticket, :pr, :at WHERE NOT EXISTS (\
           SELECT 1 FROM queue_branch_suite_merges \
           WHERE repo_id = :repo AND base_branch = :base AND item_id = :item)",
        named_params! {
            ":repo": merge.repo_id,
            ":base": merge.base,
            ":item": merge.item_id,
            ":ticket": merge.ticket,
            ":pr": merge.pr_number,
            ":at": stored(now),
        },
    )?;
    if read_state(&tx, merge.repo_id, merge.base)?.is_none() {
        write_state(&tx, &SuitesState::new(merge.repo_id, merge.base))?;
    }
    tx.commit()?;
    Ok(added > 0)
}

// ---------------------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------------------

/// `+status`: as `PREPARE_AGAIN_SQL`, the unary `+` keeps SQLite off the status index.
const STEP_OUTPUT_SQL: &str = "SELECT structured_output FROM workflow_run_steps \
     WHERE workflow_run_id = :run AND step_name = :step AND +status = 'completed' \
     ORDER BY position DESC, datetime(started_at) DESC, id DESC LIMIT 1";

/// How the run `run_id` of the suites ended, from its status and its [`STEP`]'s result.
pub fn classify_run(conn: &Connection, run_id: &str) -> Result<RunEnd> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    let Some(status) = status else {
        return Ok(RunEnd::NotRun("the run is gone".to_string()));
    };
    if !matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "stopped"
    ) {
        return Ok(RunEnd::Going);
    }
    let output: Option<Option<String>> = conn
        .query_row(
            STEP_OUTPUT_SQL,
            named_params! { ":run": run_id, ":step": STEP },
            |r| r.get(0),
        )
        .optional()?;
    let result = output
        .flatten()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let Some(result) = result else {
        return Ok(RunEnd::NotRun(format!(
            "the run ended {status} before its checks had a result"
        )));
    };
    match result.get("passed").and_then(serde_json::Value::as_bool) {
        Some(true) => Ok(RunEnd::Passed),
        Some(false) => {
            let mut failures: Vec<String> = result
                .get("failures")
                .and_then(serde_json::Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if failures.is_empty() {
                failures.push(STEP.to_string());
            }
            Ok(RunEnd::Failed(failures))
        }
        None => Ok(RunEnd::NotRun(format!(
            "the run ended {status} with a result that says neither passed nor failed"
        ))),
    }
}

/// The worktree a base's suites run in: `test-branch-suites-<base>`, with every character a
/// worktree name can't have as `-`.
pub fn worktree_name(base: &str) -> String {
    format!("test-branch-suites-{}", worktree_safe(base))
}

/// `base` with every character a worktree name can't have as `-`.
pub fn worktree_safe(base: &str) -> String {
    base.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '@') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Create or reuse the base's worktree ([`worktree_name`]) and bring it to `at`, else to the
/// newest commit of `origin/<base>`: fetched, reset hard and cleaned (`git clean -fd`, which keeps
/// ignored build caches). Returns the worktree and its commit. For the real launcher.
pub fn prepare_worktree(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    base: &str,
    at: Option<&str>,
) -> Result<(crate::worktree::Worktree, String)> {
    prepare_worktree_named(conn, config, repo, &worktree_name(base), base, at)
}

/// [`prepare_worktree`] with the worktree `name`, which must have one of the worktree prefixes
/// (`test-`, `chore-`, …) so that its slug is the name. The queue's build of a base branch uses
/// it too (#4752).
pub fn prepare_worktree_named(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    name: &str,
    base: &str,
    at: Option<&str>,
) -> Result<(crate::worktree::Worktree, String)> {
    use crate::worktree::{WorktreeCreateOptions, WorktreeManager, WorktreeStatus};
    let manager = WorktreeManager::new(conn, config);
    let existing = manager
        .get_by_slug(&repo.id, name)
        .ok()
        .filter(|wt| matches!(wt.status, WorktreeStatus::Active) && Path::new(&wt.path).exists());
    let worktree = match existing {
        Some(wt) => wt,
        None => {
            let (wt, warnings) = manager.create(
                &repo.slug,
                name,
                WorktreeCreateOptions {
                    from_branch: Some(base.to_string()),
                    from_remote_base: true,
                    ..Default::default()
                },
            )?;
            for w in warnings {
                tracing::warn!("queue: the worktree {name} of {base}: {w}");
            }
            wt
        }
    };
    let git = |args: &[&str]| -> Result<String> {
        let out = crate::git::check_output(crate::git::git_in(&worktree.path).args(args))?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    git(&["fetch", "origin", "--", base])?;
    let target = at.map_or_else(|| format!("origin/{base}"), str::to_string);
    git(&["reset", "--hard", &target])?;
    git(&["clean", "-fd"])?;
    let sha = git(&["rev-parse", "HEAD"])?;
    Ok((worktree, sha))
}

/// The commit before the merge of PR `pr`: `<merge commit>^1`, by `gh` and git from `repo`'s
/// checkout. `None` when either can't say, and verify then runs every device check.
pub fn commit_before_pr(repo: &Repo, pr: i64) -> Option<String> {
    let out = std::process::Command::new("gh")
        .current_dir(&repo.local_path)
        .args([
            "pr",
            "view",
            &pr.to_string(),
            "--json",
            "mergeCommit",
            "--jq",
            ".mergeCommit.oid",
        ])
        .output()
        .ok()?;
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || oid.is_empty() {
        return None;
    }
    let parent = format!("{oid}^1");
    let out = crate::git::check_output(
        crate::git::git_in(&repo.local_path).args(["rev-parse", parent.as_str()]),
    )
    .ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

// ---------------------------------------------------------------------------------------
// Deciding
// ---------------------------------------------------------------------------------------

/// What [`settle`] found of the run on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// No run was on record, or it goes on.
    Nothing,
    Passed,
    /// It failed on its first attempt: it runs once more on the same commit.
    FailedOnce,
    /// It failed again, or on a `--run`: the base is held now.
    Held,
    /// It never got to its checks.
    NotRun,
}

/// Settle the run on record of `state` at `now`: a pass sets the last good commit, forgets the
/// merges its commit contains and lifts the hold; a second failure (or one of a `--run`) holds
/// the base; a run that never got to its checks holds nothing and starts again later.
pub fn settle(conn: &Connection, state: &mut SuitesState, now: DateTime<Utc>) -> Result<Settled> {
    let Some(run_id) = state.run_id.clone() else {
        return Ok(Settled::Nothing);
    };
    let end = classify_run(conn, &run_id)?;
    if end == RunEnd::Going {
        return Ok(Settled::Nothing);
    }
    state.last_run_id = Some(run_id);
    state.last_run_sha = state.run_sha.clone();
    state.last_run_at = Some(stored(now));
    let through = state.run_through_seq;
    let settled = match end {
        RunEnd::Going => unreachable!("handled above"),
        RunEnd::Passed => {
            state.last_result = Some("passed".into());
            state.last_failures.clear();
            state.last_good_sha = state.run_sha.clone();
            state.last_good_at = Some(stored(now));
            state.last_good_kind = Some("passed".into());
            state.run_after_next_merge = false;
            state.attempt = 0;
            state.retry_after = None;
            state.held_at = None;
            state.held_sha = None;
            state.held_failures.clear();
            if let Some(seq) = through {
                delete_merges_through(conn, &state.repo_id, &state.base_branch, seq)?;
            }
            Settled::Passed
        }
        RunEnd::Failed(failures) => {
            state.last_result = Some("failed".into());
            state.last_failures = failures.clone();
            state.retry_after = None;
            if state.attempt <= 1 && !state.is_held() {
                Settled::FailedOnce
            } else {
                if state.held_at.is_none() {
                    state.held_at = Some(stored(now));
                }
                state.held_sha = state.run_sha.clone();
                state.held_failures = failures;
                state.attempt = 0;
                Settled::Held
            }
        }
        RunEnd::NotRun(why) => {
            tracing::info!(
                "queue: the device suites of {} didn't run: {why}",
                state.base_branch
            );
            state.last_result = Some("not_run".into());
            state.last_failures.clear();
            state.retry_after = Some(stored(now + Duration::minutes(NOT_RUN_RETRY_MINUTES)));
            Settled::NotRun
        }
    };
    if settled != Settled::FailedOnce {
        state.run_id = None;
        state.run_through_seq = None;
        if settled != Settled::NotRun {
            state.run_sha = None;
            state.run_since_sha = None;
            state.requested_by = None;
        }
    }
    write_state(conn, state)?;
    Ok(settled)
}

/// Whether a new run of the suites starts now, for `state` with `count` merges counted, under
/// `setting`. Never while one is on record, while the base is held or the queue paused, or
/// before `retry_after`. Otherwise when the count reaches `merges_between_runs`, after
/// `--accept` at the next merge, or again for a run that never got to its checks. When the
/// suites run only at the release ([`Cadence::AtRelease`], #4594) neither the count nor
/// `--accept` starts one: only a run that is wanted again (a `--run` that never got to its
/// checks).
pub fn should_start(
    setting: &BranchSuitesConfig,
    state: &SuitesState,
    count: usize,
    paused: bool,
    now: DateTime<Utc>,
) -> bool {
    if paused || state.run_id.is_some() || state.is_held() {
        return false;
    }
    let waiting = state
        .retry_after
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| t.with_timezone(&Utc) > now);
    if waiting {
        return false;
    }
    let wanted = state.attempt > 0;
    match setting.cadence() {
        Cadence::AtRelease => wanted,
        Cadence::EveryMerges(n) => {
            let n = usize::try_from(n).unwrap_or(usize::MAX);
            wanted || count >= n || (state.run_after_next_merge && count >= 1)
        }
    }
}

/// What [`advance`] did for one base.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advanced {
    /// The run it started.
    pub started: Option<String>,
    /// The base became held: announce it.
    pub newly_held: bool,
}

/// Start a run of the suites on `state`'s base: attempt `attempt`, on `at` (the same commit, for
/// the rerun), else on the base's newest commit. Records it before it returns.
#[allow(clippy::too_many_arguments)]
fn start(
    conn: &Connection,
    config: &Config,
    launcher: &dyn QueueLauncher,
    repo: &Repo,
    state: &mut SuitesState,
    attempt: i64,
    requested_by: &str,
    at: Option<&str>,
) -> Result<String> {
    let merges = merges_since_good(conn, &state.repo_id, &state.base_branch)?;
    let through = merges.last().map(|m| m.seq);
    let since = state
        .last_good_sha
        .clone()
        .or_else(|| state.run_since_sha.clone().filter(|s| !s.is_empty()));
    let first_pr = merges.first().and_then(|m| m.pr_number);
    let started = launcher.start_branch_suites(
        conn,
        config,
        &BranchSuitesRequest {
            repo,
            base: &state.base_branch,
            since: since.as_deref(),
            first_pr,
            at,
        },
    )?;
    tracing::info!(
        "queue: the device suites of {} {} run on {} (attempt {attempt}): run {}",
        repo.slug,
        state.base_branch,
        started.sha,
        started.run_id
    );
    state.run_id = Some(started.run_id.clone());
    state.run_sha = Some(started.sha);
    state.run_since_sha = Some(started.since);
    state.run_through_seq = through;
    state.attempt = attempt;
    state.requested_by = Some(requested_by.to_string());
    state.retry_after = None;
    write_state(conn, state)?;
    Ok(started.run_id)
}

/// The runner's step for `repo`'s `base` at `now`: settle the run on record, then start the rerun
/// of a first failure or a new run when [`should_start`] says so. `setting` is read from the
/// registered checkout by the caller, `None` when the base isn't covered (any more): then it
/// starts nothing, and a hold stays until a person lifts it.
#[allow(clippy::too_many_arguments)]
pub fn advance(
    conn: &Connection,
    config: &Config,
    launcher: &dyn QueueLauncher,
    repo: &Repo,
    base: &str,
    setting: Option<&BranchSuitesConfig>,
    paused: bool,
    now: DateTime<Utc>,
) -> Result<Advanced> {
    let mut state = state_or_new(conn, &repo.id, base)?;
    let mut done = Advanced::default();
    let was_held = state.is_held();
    let settled = settle(conn, &mut state, now)?;
    done.newly_held = settled == Settled::Held && !was_held;
    let Some(setting) = setting.filter(|s| s.matches(base)) else {
        if settled == Settled::FailedOnce {
            // Not covered any more: the failure counts as the last word.
            state.run_id = None;
            state.attempt = 0;
            write_state(conn, &state)?;
        }
        return Ok(done);
    };
    let start_as = |state: &mut SuitesState, attempt: i64, at: Option<String>| -> Result<String> {
        let by = state
            .requested_by
            .clone()
            .unwrap_or_else(|| "runner".into());
        state.attempt = attempt;
        let started = start(
            conn,
            config,
            launcher,
            repo,
            state,
            attempt,
            &by,
            at.as_deref(),
        );
        if started.is_err() {
            // Tried again later, on the base's newest commit, not at every poll.
            state.retry_after = Some(stored(now + Duration::minutes(NOT_RUN_RETRY_MINUTES)));
            write_state(conn, state)?;
        }
        started
    };
    if settled == Settled::FailedOnce {
        let at = state.run_sha.clone();
        state.run_id = None;
        done.started = Some(start_as(&mut state, 2, at)?);
        return Ok(done);
    }
    let count = merges_since_good(conn, &repo.id, base)?.len();
    if should_start(setting, &state, count, paused, now) {
        let attempt = state.attempt.max(1);
        done.started = Some(start_as(&mut state, attempt, None)?);
    }
    Ok(done)
}

// ---------------------------------------------------------------------------------------
// The hold
// ---------------------------------------------------------------------------------------

/// Why a merge into `repo_id`'s `base` waits: the device suites failed twice there. `None` when
/// the base isn't held.
pub fn hold_reason(
    conn: &Connection,
    repo_id: &str,
    repo_slug: &str,
    base: &str,
) -> Result<Option<String>> {
    let Some(state) = read_state(conn, repo_id, base)?.filter(SuitesState::is_held) else {
        return Ok(None);
    };
    let sha = short_sha(state.held_sha.as_deref().unwrap_or_default());
    Ok(Some(format!(
        "merges into {base} wait: the device suites failed twice on {sha}; \
         `{}`",
        retry_command(repo_slug, base, false)
    )))
}

// ---------------------------------------------------------------------------------------
// What is shown
// ---------------------------------------------------------------------------------------

/// The hold of a base, as `queue status --json` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SuitesHold {
    /// The commit the suites failed on.
    pub sha: String,
    pub failing_tests: Vec<String>,
    /// The PRs the queue merged into the base since its last good commit.
    pub merged_prs: Vec<MergedPr>,
    pub held_since: String,
}

/// One base branch, as `queue status` and `queue branch-suites` show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BranchSuitesStatus {
    pub repo: String,
    pub base_branch: String,
    /// `merges_between_runs` as the registered checkout says now; `None` when the setting is
    /// absent, doesn't cover the base or runs the suites only at the release.
    pub merges_between_runs: Option<u32>,
    /// The setting covers the base and says `runs_only_at_release = true` (#4594): the queue
    /// starts no run by itself.
    pub runs_only_at_release: bool,
    /// The `base_branch` glob of the setting, when it is there.
    pub base_glob: Option<String>,
    /// Why the setting couldn't be read, when it couldn't.
    pub setting_error: Option<String>,
    pub merges_counted: usize,
    pub last_good_sha: Option<String>,
    pub last_good_kind: Option<String>,
    /// The run going on.
    pub run_id: Option<String>,
    pub run_sha: Option<String>,
    pub attempt: i64,
    pub last_run_id: Option<String>,
    /// `passed`, `failed` or `not_run`.
    pub last_result: Option<String>,
    pub last_failures: Vec<String>,
    pub retry_after: Option<String>,
    pub run_after_next_merge: bool,
    /// The merges counted since the last good commit.
    pub merged_prs: Vec<MergedPr>,
    pub hold: Option<SuitesHold>,
}

/// `state` of the repo `slug`, as shown, with the setting `setting` read now.
fn status_of(
    conn: &Connection,
    slug: &str,
    state: &SuitesState,
    setting: std::result::Result<Option<BranchSuitesConfig>, String>,
) -> Result<BranchSuitesStatus> {
    let merged = merges_since_good(conn, &state.repo_id, &state.base_branch)?;
    let (cadence, glob, error) = match setting {
        Ok(Some(s)) => (
            s.matches(&state.base_branch).then(|| s.cadence()),
            Some(s.base_branch().to_string()),
            None,
        ),
        Ok(None) => (None, None, None),
        Err(e) => (None, None, Some(e)),
    };
    let (n, at_release) = cadence.map_or((None, false), Cadence::fields);
    Ok(BranchSuitesStatus {
        repo: slug.to_string(),
        base_branch: state.base_branch.clone(),
        merges_between_runs: n,
        runs_only_at_release: at_release,
        base_glob: glob,
        setting_error: error,
        merges_counted: merged.len(),
        last_good_sha: state.last_good_sha.clone(),
        last_good_kind: state.last_good_kind.clone(),
        run_id: state.run_id.clone(),
        run_sha: state.run_sha.clone(),
        attempt: state.attempt,
        last_run_id: state.last_run_id.clone(),
        last_result: state.last_result.clone(),
        last_failures: state.last_failures.clone(),
        retry_after: state.retry_after.clone(),
        run_after_next_merge: state.run_after_next_merge,
        hold: state.is_held().then(|| SuitesHold {
            sha: state.held_sha.clone().unwrap_or_default(),
            failing_tests: state.held_failures.clone(),
            merged_prs: merged.clone(),
            held_since: state.held_at.clone().unwrap_or_default(),
        }),
        merged_prs: merged,
    })
}

/// The slug and checkout path of repo `repo_id`; `None` when it isn't registered (any more).
/// A failed lookup is an error, not a missing repo.
pub(crate) fn repo_of(conn: &Connection, repo_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT slug, local_path FROM repos WHERE id = :id",
            named_params! { ":id": repo_id },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn setting_at(path: &str) -> std::result::Result<Option<BranchSuitesConfig>, String> {
    read_setting(path).map_err(|e| e.to_string())
}

/// Which bases on record a status form lists (#4782).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SuitesShown {
    /// Every base on record: `queue status --all`, the plain `--json`, and
    /// `conductor_queue_status` with `all: true`.
    #[default]
    All,
    /// Only the current bases ([`SuitesState::is_current`]): the text, `--open`, `--brief`, and
    /// `conductor_queue_status` without `all`.
    Current,
}

impl SuitesShown {
    /// The one place that picks what a status form lists: only the current bases when the form
    /// trims (the text without `--all`, `--open`, `--brief`), else every one.
    pub fn trimmed(trim: bool) -> Self {
        if trim {
            Self::Current
        } else {
            Self::All
        }
    }
}

/// The bases a status form lists, and how many bases in scope it left out because they aren't
/// current.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuitesRows {
    pub rows: Vec<BranchSuitesStatus>,
    pub left_out: usize,
}

/// The bases on record that `keep` keeps (by repo slug and base: `queue status --repo` and
/// `--base`), as shown; with [`SuitesShown::Current`] only the current ones, and the others in
/// scope counted in `left_out`. Worked out from the database at each call; every status form
/// reads its bases through it.
pub fn status_rows_shown(
    conn: &Connection,
    shown: SuitesShown,
    keep: impl Fn(&str, &str) -> bool,
) -> Result<SuitesRows> {
    let unfinished = match shown {
        SuitesShown::All => HashSet::new(),
        SuitesShown::Current => super::store::unfinished_bases(conn)?,
    };
    let mut out = SuitesRows::default();
    for state in all_states(conn)? {
        let Some((slug, path)) = repo_of(conn, &state.repo_id)? else {
            continue;
        };
        if !keep(&slug, &state.base_branch) {
            continue;
        }
        if shown == SuitesShown::Current && !state.is_current(&unfinished) {
            out.left_out += 1;
            continue;
        }
        out.rows
            .push(status_of(conn, &slug, &state, setting_at(&path))?);
    }
    Ok(out)
}

/// Every base on record, as shown: `queue status --all`'s block and the plain `--json`'s
/// `branch_suites` key.
pub fn status_rows(conn: &Connection) -> Result<Vec<BranchSuitesStatus>> {
    Ok(status_rows_shown(conn, SuitesShown::All, |_, _| true)?.rows)
}

/// The bases whose merges are held, as `queue wait` and `needs-you` list them.
pub fn held_rows(conn: &Connection) -> Result<Vec<BranchSuitesStatus>> {
    Ok(status_rows(conn)?
        .into_iter()
        .filter(|row| row.hold.is_some())
        .collect())
}

/// Add the bases on record to the JSON of `queue status --json` and `conductor_queue_status`, as
/// `branch_suites`, when there are some: what each counts, its last run and its hold, with the
/// PRs merged since the last good commit.
pub fn add_to_status_json(conn: &Connection, json: &mut serde_json::Value) -> Result<()> {
    add_to_status_json_where(conn, json, SuitesShown::All, |_, _| true)
}

/// [`add_to_status_json`] with only the bases that `shown` lists (#4782) and that `keep` keeps,
/// by repo slug and base (`queue status --repo` and `--base`, #4516).
pub fn add_to_status_json_where(
    conn: &Connection,
    json: &mut serde_json::Value,
    shown: SuitesShown,
    keep: impl Fn(&str, &str) -> bool,
) -> Result<()> {
    let rows = status_rows_shown(conn, shown, keep)?.rows;
    if !rows.is_empty() {
        json["branch_suites"] = serde_json::to_value(rows)
            .map_err(|e| ConductorError::InvalidInput(format!("branch suites as JSON: {e}")))?;
    }
    Ok(())
}

/// The first 7 characters of a commit, as messages show it.
pub fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// A held base, as `queue wait` prints it.
pub fn format_hold(row: &BranchSuitesStatus) -> String {
    let Some(hold) = &row.hold else {
        return String::new();
    };
    let mut out = format!(
        "branch suites failed: {} {}: the device suites failed twice on {}, so the queue \
         merges nothing more into it\n",
        row.repo,
        row.base_branch,
        short_sha(&hold.sha)
    );
    if !hold.failing_tests.is_empty() {
        out.push_str(&format!("  failing: {}\n", hold.failing_tests.join(", ")));
    }
    if !hold.merged_prs.is_empty() {
        let prs: Vec<String> = hold.merged_prs.iter().map(MergedPr::label).collect();
        out.push_str(&format!(
            "  merged since the last good commit: {}\n",
            prs.join(", ")
        ));
    }
    out.push_str(&format!(
        "  next: {} (after a fix), or --accept\n",
        retry_command(&row.repo, &row.base_branch, true)
    ));
    out
}

/// One base as `queue status` and `queue branch-suites` print it: the setting, the merges
/// counted, the run going on, the last run and its result, and the hold.
pub fn format_status(row: &BranchSuitesStatus) -> String {
    let setting = match (&row.merges_between_runs, &row.setting_error, &row.base_glob) {
        (_, None, Some(glob)) if row.runs_only_at_release => {
            format!("only at the release (base_branch = \"{glob}\")")
        }
        (Some(n), _, Some(glob)) => format!("every {n} merges (base_branch = \"{glob}\")"),
        (_, Some(e), _) => format!("unreadable: {e}"),
        (None, None, Some(glob)) => format!("doesn't cover it (base_branch = \"{glob}\")"),
        _ => "no [queue.branch_suites]".to_string(),
    };
    let mut out = format!("{} {}: {setting}\n", row.repo, row.base_branch);
    out.push_str(&format!("  merges counted: {}", row.merges_counted));
    if !row.merged_prs.is_empty() {
        let prs: Vec<String> = row.merged_prs.iter().map(MergedPr::label).collect();
        out.push_str(&format!(" ({})", prs.join(", ")));
    }
    out.push('\n');
    if let Some(good) = &row.last_good_sha {
        let kind = row.last_good_kind.as_deref().unwrap_or("passed");
        out.push_str(&format!(
            "  last good commit: {} ({kind})\n",
            short_sha(good)
        ));
    }
    if let Some(run) = &row.run_id {
        let sha = row.run_sha.as_deref().map(short_sha).unwrap_or_default();
        out.push_str(&format!(
            "  running: {run} on {sha} (attempt {})\n",
            row.attempt
        ));
    }
    if let Some(result) = &row.last_result {
        let run = row.last_run_id.as_deref().unwrap_or_default();
        out.push_str(&format!("  last run: {run}: {result}"));
        if !row.last_failures.is_empty() {
            out.push_str(&format!(" ({})", row.last_failures.join(", ")));
        }
        out.push('\n');
    }
    if let Some(after) = &row.retry_after {
        out.push_str(&format!("  starts again after {after}\n"));
    }
    if row.hold.is_some() {
        out.push_str(&format_hold(row));
    }
    out
}

/// `queue branch-suites <repo> --base <base>` without an action: settles the run on record, so
/// the state is current without a live runner, and shows it.
pub fn show(conn: &Connection, repo: &Repo, base: &str) -> Result<BranchSuitesStatus> {
    let mut state = state_or_new(conn, &repo.id, base)?;
    settle(conn, &mut state, Utc::now())?;
    status_of(conn, &repo.slug, &state, setting_at(&repo.local_path))
}

/// `--run`: run the suites again on the base's newest commit, as a second attempt, so a failure
/// holds the base (or keeps it held) without another rerun, and a pass lifts the hold. Refused
/// while a run goes on. Returns the run.
pub fn request_run(
    conn: &Connection,
    config: &Config,
    launcher: &dyn QueueLauncher,
    repo: &Repo,
    base: &str,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<String> {
    authorize(conn, caller, Some(&repo.id), &AgentAction::Retry, now)?;
    check_base(repo, base)?;
    let mut state = state_or_new(conn, &repo.id, base)?;
    // A first failure that the runner hasn't run again yet: this run is the second attempt.
    if settle(conn, &mut state, now)? == Settled::FailedOnce {
        state.run_id = None;
    }
    if let Some(run) = &state.run_id {
        return Err(ConductorError::InvalidInput(format!(
            "the device suites of {} {base} already run: run {run}",
            repo.slug
        )));
    }
    let run_id = start(
        conn,
        config,
        launcher,
        repo,
        &mut state,
        2,
        &caller.actor.name(),
        None,
    )?;
    record_action(
        conn,
        caller,
        QueueActionKind::BranchSuitesRun,
        ActionRecord {
            repo_id: Some(repo.id.clone()),
            run_id: Some(run_id.clone()),
            detail: Some(base.to_string()),
            ..ActionRecord::default()
        },
        now,
    );
    Ok(run_id)
}

/// `--accept`: a person lifts the base's hold without a pass. The base's newest commit becomes
/// the last good one, the counted merges are forgotten, and the suites run again after the next
/// merge, or at the next run when they run only at the release. `head` is that commit
/// (`origin/<base>`). Refused for an agent in every watch mode.
pub fn accept(
    conn: &Connection,
    repo: &Repo,
    base: &str,
    head: &str,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<()> {
    authorize(
        conn,
        caller,
        Some(&repo.id),
        &AgentAction::BranchSuitesAccept,
        now,
    )?;
    check_base_name(base)?;
    let tx = crate::db::immediate(conn)?;
    let mut state = state_or_new(&tx, &repo.id, base)?;
    state.last_good_sha = Some(head.to_string());
    state.last_good_at = Some(stored(now));
    state.last_good_kind = Some("accepted".into());
    state.run_after_next_merge = true;
    state.held_at = None;
    state.held_sha = None;
    state.held_failures.clear();
    state.retry_after = None;
    if state.run_id.is_none() {
        state.attempt = 0;
        state.requested_by = None;
    }
    write_state(&tx, &state)?;
    tx.execute(
        "DELETE FROM queue_branch_suite_merges WHERE repo_id = :repo AND base_branch = :base",
        named_params! { ":repo": repo.id, ":base": base },
    )?;
    tx.commit()?;
    record_action(
        conn,
        caller,
        QueueActionKind::BranchSuitesAccept,
        ActionRecord {
            repo_id: Some(repo.id.clone()),
            detail: Some(base.to_string()),
            ..ActionRecord::default()
        },
        now,
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------
// needs-you
// ---------------------------------------------------------------------------------------

/// The held bases, as person requests (#4491): a failed run on a base branch belongs to no queue
/// item, so it is always a person's.
pub struct HoldSource;

impl crate::waits::WaitSource for HoldSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let mut waits = Vec::new();
        for state in all_states(conn)?.into_iter().filter(SuitesState::is_held) {
            let subject = Subject::Branch {
                repo_id: state.repo_id.clone(),
                base: state.base_branch.clone(),
            };
            let actions = vec![
                RequestAction {
                    action: ActionKind::Retry {
                        options: vec!["run".to_string()],
                    },
                    does: "Run the device suites again on the newest commit; a pass lifts the hold"
                        .to_string(),
                },
                RequestAction {
                    action: ActionKind::Approve,
                    does: "Accept the failure and let merges into the branch go on".to_string(),
                },
            ];
            waits.push((
                subject.clone(),
                Wait::Person(PersonRequest::new(
                    PersonRequestKind::BranchSuitesFailed,
                    subject,
                    None,
                    state.held_at.clone().unwrap_or_default(),
                    actions,
                    None,
                )),
            ));
        }
        Ok(waits)
    }
}

#[cfg(test)]
mod tests;
