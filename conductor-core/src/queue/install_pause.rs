//! The install pause (#4454): from the approval of a release of conductor itself until a runner
//! of that version starts, nothing new starts in any repo, and what runs or merges finishes.
//! Every run calls the installed `conductor`, and a migration locks out older builds.
//!
//! The queue runner looks at each poll for the `release` runs of the last
//! [`APPROVALS_WITHIN_DAYS`] days whose gate a person approved, also runs started by hand. For one
//! of conductor's own repo (its GitHub `owner/repo` is the repository address built into the
//! binary, `CARGO_PKG_REPOSITORY`) whose version is newer than the runner's build, it pauses the
//! queue with approved items still merging and `until_conductor` set
//! ([`pause_for_install`](super::pause_for_install)), unless a pause is in force already: a
//! person's pause is neither replaced nor ended. Each such run is handled once, and remembered in
//! `_conductor_meta`, so a `queue resume` isn't undone at the next poll.
//!
//! The pause ends when a runner of that version or later polls, and when every handled run of
//! that version failed, stopped or was cancelled after its approval. `queue resume` ends it as it
//! ends any pause.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::release_wait::{run_release_version, RELEASE_WORKFLOW};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;
use crate::workflow::WorkflowRunStatus;

/// How many days back an approved release run is looked at.
pub(crate) const APPROVALS_WITHIN_DAYS: i64 = 3;

/// The `_conductor_meta` key of the release runs the install pause handled: a JSON list of
/// `[run_id, version]`.
const HANDLED_KEY: &str = "queue_install_paused_runs";

/// Whether the GitHub repositories of the remotes `a` and `b` are the same `owner/repo`, in any
/// case. A remote that isn't GitHub's is none.
fn same_github_repo(a: &str, b: &str) -> bool {
    match (
        crate::github::parse_github_remote(a),
        crate::github::parse_github_remote(b),
    ) {
        (Some((owner_a, name_a)), Some((owner_b, name_b))) => {
            owner_a.eq_ignore_ascii_case(&owner_b) && name_a.eq_ignore_ascii_case(&name_b)
        }
        _ => false,
    }
}

/// Whether `repo` is conductor's own: its remote is the repository this binary was built from.
pub(crate) fn is_conductor_repo(repo: &Repo) -> bool {
    same_github_repo(env!("CARGO_PKG_REPOSITORY"), &repo.remote_url)
}

/// What [`watch_install_pause`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallPauseChange {
    /// The queue was paused until conductor `version` is installed.
    Paused { version: String },
    /// The install pause of conductor `version` ended: the runner is that version or later.
    Installed { version: String },
    /// The install pause of conductor `version` ended: its release failed after the approval.
    ReleaseFailed { version: String },
}

fn read_handled(conn: &Connection) -> Result<Vec<(String, String)>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": HANDLED_KEY },
            |r| r.get(0),
        )
        .optional()?;
    let Some(json) = stored else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&json).unwrap_or_else(|e| {
        tracing::warn!("queue: the stored install-paused runs can't be read, starting empty: {e}");
        Vec::new()
    }))
}

fn write_handled(conn: &Connection, handled: &[(String, String)]) -> Result<()> {
    let json = serde_json::to_string(handled)
        .map_err(|e| ConductorError::Workflow(format!("storing the install-paused runs: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": HANDLED_KEY, ":value": json },
    )?;
    Ok(())
}

fn newer(version: &str, than: &str) -> bool {
    crate::pipeline::compare_versions(version, than) == std::cmp::Ordering::Greater
}

/// Whether a run ended without finishing its work: failed, cancelled or stopped.
pub(crate) fn ended_badly(status: &WorkflowRunStatus) -> bool {
    matches!(
        status,
        WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled | WorkflowRunStatus::Stopped
    )
}

/// The repo of the run: its own, else its worktree's.
fn run_repo(
    conn: &Connection,
    config: &Config,
    run: &crate::workflow::ConductorWorkflowRun,
) -> Result<Option<Repo>> {
    let repo_id = match run.repo_id.clone() {
        Some(id) => Some(id),
        None => match run.worktree_id.as_deref() {
            Some(worktree) => conn
                .query_row(
                    "SELECT repo_id FROM worktrees WHERE id = :id",
                    named_params! { ":id": worktree },
                    |r| r.get(0),
                )
                .optional()?,
            None => None,
        },
    };
    match repo_id {
        // A repo removed meanwhile is none.
        Some(id) => match crate::repo::RepoManager::new(conn, config).get_by_id(&id) {
            Ok(repo) => Ok(Some(repo)),
            Err(ConductorError::RepoNotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        },
        None => Ok(None),
    }
}

/// The install pause's pass of the queue runner whose build is `build`, with `config`, at `now`: end the install
/// pause in force when `build` is at or past it, or when its release failed after the approval;
/// then pause for each newly approved release of conductor newer than `build`. `skip` holds the
/// runs found to be of no concern (another repo, no newer version), which aren't read again.
pub(crate) fn watch_install_pause(
    conn: &Connection,
    config: &Config,
    build: &str,
    now: DateTime<Utc>,
    skip: &mut HashSet<String>,
) -> Result<Vec<InstallPauseChange>> {
    let mut changes = Vec::new();
    let mut handled = read_handled(conn)?;
    let before = handled.clone();
    let until = super::read_pause_at(conn, now)?.and_then(|p| p.until_conductor);
    if let Some(version) = until {
        if !newer(&version, build) {
            super::end_install_pause(conn, now)?;
            changes.push(InstallPauseChange::Installed { version });
        } else {
            let runs: Vec<&str> = handled
                .iter()
                .filter(|(_, v)| *v == version)
                .map(|(run, _)| run.as_str())
                .collect();
            let mut all_failed = !runs.is_empty();
            for run in runs {
                let failed = crate::workflow::get_workflow_run(conn, run)?
                    .is_none_or(|r| ended_badly(&r.run.status));
                all_failed &= failed;
            }
            if all_failed {
                super::end_install_pause(conn, now)?;
                changes.push(InstallPauseChange::ReleaseFailed { version });
            }
        }
    }
    let since = (now - Duration::days(APPROVALS_WITHIN_DAYS)).to_rfc3339();
    for run_id in crate::workflow::approved_gate_root_runs(conn, RELEASE_WORKFLOW, &since)? {
        if skip.contains(&run_id) || handled.iter().any(|(run, _)| *run == run_id) {
            continue;
        }
        let Some(run) = crate::workflow::get_workflow_run(conn, &run_id)? else {
            continue;
        };
        let version = run_release_version(&run.run).map(str::to_string);
        let ours = match &version {
            Some(version) if newer(version, build) && !ended_badly(&run.run.status) => {
                run_repo(conn, config, &run)?.is_some_and(|repo| is_conductor_repo(&repo))
            }
            _ => false,
        };
        let (true, Some(version)) = (ours, version) else {
            skip.insert(run_id);
            continue;
        };
        handled.push((run_id, version.clone()));
        if super::pause_for_install(conn, &version, now)?.is_some() {
            tracing::info!("queue: paused until conductor {version} is installed");
            changes.push(InstallPauseChange::Paused { version });
        }
    }
    handled.retain(|(_, v)| newer(v, build));
    if handled != before {
        write_handled(conn, &handled)?;
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_stopped_or_cancelled_run_ended_badly() {
        for status in [
            WorkflowRunStatus::Failed,
            WorkflowRunStatus::Stopped,
            WorkflowRunStatus::Cancelled,
        ] {
            assert!(ended_badly(&status), "{status:?}");
        }
        assert!(!ended_badly(&WorkflowRunStatus::Completed));
        assert!(!ended_badly(&WorkflowRunStatus::Running));
    }

    #[test]
    fn the_same_github_repo_in_any_form_and_case_is_conductors() {
        let built = "https://github.com/devinrosen/conductor-ai";
        for remote in [
            "https://github.com/devinrosen/conductor-ai.git",
            "git@github.com:devinrosen/conductor-ai.git",
            "https://github.com/DevinRosen/Conductor-AI",
        ] {
            assert!(same_github_repo(built, remote), "{remote}");
        }
        for remote in [
            "https://github.com/devinrosen/conductor-ai-fork",
            "https://github.com/other/conductor-ai",
            "/tmp/local-checkout",
        ] {
            assert!(!same_github_repo(built, remote), "{remote}");
        }
    }
}
