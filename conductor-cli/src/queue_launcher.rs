//! The real [`QueueLauncher`] of the queue on runkon-queue (#4020): usage admission, and runs
//! created in this process and driven by the installed binary in their own. They go through the
//! same `workflow launch-detached` path `conductor_run_workflow` uses, so they keep going when
//! the runner stops.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::error::{ConductorError, Result as CoreResult};
use conductor_core::queue::branch_build::{
    self, BaseHead, BuildRequest, PendingBuild, ThreadBuild,
};
use conductor_core::queue::branch_suites;
use conductor_core::queue::release_queue::{self, ReleaseWorktree};
use conductor_core::queue::runkon::launcher::{
    BranchSuitesRequest, BranchSuitesStart, ReleaseStart, ReleaseStartRequest, ResumeReason,
    RunResume, RunStart,
};
use conductor_core::queue::runkon::{QueueLauncher, RunRequest};
use conductor_core::queue::{self, release_wait, QueueItem};
use conductor_core::repo::Repo;
use conductor_core::usage::admission::{admit_run_resume, AdmissionDecision};
use conductor_core::workflow::{
    create_pending_run, load_def_for_run, ConductorWorkflowRun, UsageAdmission,
    WorkflowExecStandalone,
};

use crate::background::LaunchSpec;

/// [`QueueLauncher`] over the real `gh`, git, usage probe and detached workflow launches.
#[derive(Debug, Default)]
pub struct CliQueueLauncher;

impl QueueLauncher for CliQueueLauncher {
    fn admit(
        &self,
        conn: &Connection,
        config: &Config,
        workflow: &str,
        repo: &Repo,
    ) -> CoreResult<AdmissionDecision> {
        crate::queue_host::admit_start(conn, config, workflow, repo)
    }

    fn admit_resume(
        &self,
        conn: &Connection,
        config: &Config,
        run: &ConductorWorkflowRun,
    ) -> CoreResult<Option<AdmissionDecision>> {
        admit_run_resume(conn, config, run, false)
    }

    fn create_run(
        &self,
        conn: &Connection,
        config: &Config,
        request: &RunRequest<'_>,
    ) -> CoreResult<String> {
        let repo = request.repo;
        // The ready check has no worktree: it runs from the repo's checkout.
        let working_dir = request
            .worktree
            .map_or(&repo.local_path, |worktree| &worktree.path);
        let workflow = load_def_for_run(working_dir, &repo.local_path, request.workflow)?;
        create_pending_run(&WorkflowExecStandalone {
            worktree_id: request.worktree.map(|worktree| worktree.id.clone()),
            ticket_id: Some(request.item.ticket_id.clone()),
            repo_id: Some(repo.id.clone()),
            inputs: request.inputs.clone(),
            target_label: Some(repo.slug.clone()),
            db_path: conductor_core::db::connection_db_path(conn),
            started_by: conductor_core::queue::assignments::Runs::Queue,
            usage_admission: match request.admitted {
                Some(decision) => UsageAdmission::Admitted(Box::new(decision.clone())),
                None => UsageAdmission::Check { force: false },
            },
            ..WorkflowExecStandalone::new(
                config.clone(),
                workflow,
                working_dir.clone(),
                repo.local_path.clone(),
                Default::default(),
            )
        })
    }

    fn start_run(
        &self,
        conn: &Connection,
        run_id: &str,
        start: &RunStart,
        branch_build: Option<&Path>,
    ) -> CoreResult<()> {
        launch(&LaunchSpec::Start {
            run_id: run_id.to_string(),
            start: start.clone(),
            db_path: conductor_core::db::connection_db_path(conn),
            branch_build: branch_build.map(Path::to_path_buf),
        })
    }

    fn resume_run(
        &self,
        conn: &Connection,
        run_id: &str,
        resume: &RunResume,
        branch_build: Option<&Path>,
    ) -> CoreResult<()> {
        launch(&resume_spec(conn, run_id, resume, branch_build))
    }

    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64> {
        conductor_core::github::detect_pr_number(&repo.remote_url, branch)
    }

    fn ticket_fingerprint(&self, repo: &Repo, item: &QueueItem) -> CoreResult<String> {
        queue::check::github_fingerprint(repo, &item.ticket_source_id, &item.base_branch)
    }

    // The release watch (#3819): `gh` and `git` from the repo's checkout.

    fn release_pr(&self, repo: &Repo, version: &str) -> CoreResult<release_wait::ReleasePr> {
        release_wait::live_release_pr(repo, version)
    }

    fn release_known(&self, repo: &Repo, version: &str) -> CoreResult<bool> {
        release_wait::live_release_known(repo, version)
    }

    fn tag_on_default(&self, repo: &Repo, tag: &str) -> CoreResult<Option<String>> {
        release_wait::live_tag_on_default(repo, tag)
    }

    fn ensure_branch(
        &self,
        repo: &Repo,
        branch: &str,
        tag_sha: &str,
    ) -> CoreResult<release_wait::BranchOutcome> {
        release_wait::live_ensure_branch(repo, branch, tag_sha)
    }

    fn milestone_issues(
        &self,
        repo: &Repo,
        title: &str,
    ) -> CoreResult<Option<release_wait::Milestone>> {
        release_wait::live_milestone_issues(repo, title)
    }

    fn pipeline_min_conductor(
        &self,
        repo: &Repo,
        base: &str,
    ) -> CoreResult<Option<release_wait::BaseNeeds>> {
        release_wait::live_min_conductor(repo, base)
    }

    // The build of conductor of a base branch (#4752): git from the repo's checkout, and the
    // build on a thread of its own.

    fn branch_build_head(&self, repo: &Repo, base: &str) -> CoreResult<Option<BaseHead>> {
        branch_build::read_head(repo, base)
    }

    fn changed_files(&self, repo: &Repo, from: &str, to: &str) -> CoreResult<Vec<String>> {
        branch_build::changed_files(repo, from, to)
    }

    fn start_branch_build(
        &self,
        conn: &Connection,
        config: &Config,
        request: &BuildRequest<'_>,
    ) -> CoreResult<Box<dyn PendingBuild>> {
        let db = conductor_core::db::connection_db_path(conn).ok_or_else(|| {
            ConductorError::InvalidInput("the build of a base branch needs a database file".into())
        })?;
        let build = ThreadBuild::spawn(db, config, request, branch_build::builds_root())?;
        Ok(Box::new(build))
    }

    fn find_branch_build(&self, repo: &Repo, base: &str) -> Option<(String, PathBuf)> {
        branch_build::find_build(&branch_build::builds_root(), &repo.slug, base)
    }

    fn prune_branch_builds(&self, repo: &Repo, base: &str, keep: &HashSet<PathBuf>) {
        branch_build::prune(&branch_build::builds_root(), &repo.slug, base, keep);
    }

    /// The device suites of a base branch (#4491): the base's worktree brought to its newest
    /// commit (or the failed one), then `branch-suites` started in its own process as a run
    /// outside the queue, as `conductor_run_workflow` starts one.
    fn start_branch_suites(
        &self,
        conn: &Connection,
        config: &Config,
        request: &BranchSuitesRequest<'_>,
    ) -> CoreResult<BranchSuitesStart> {
        let repo = request.repo;
        let (worktree, sha) =
            branch_suites::prepare_worktree(conn, config, repo, request.base, request.at)?;
        let since = request
            .since
            .map(str::to_string)
            .or_else(|| {
                request
                    .first_pr
                    .and_then(|pr| branch_suites::commit_before_pr(repo, pr))
            })
            .unwrap_or_else(|| branch_suites::NO_GOOD_COMMIT.to_string());
        let inputs = [("since".to_string(), since.clone())].into_iter().collect();
        let spec = LaunchSpec::Run {
            workflow_name: branch_suites::WORKFLOW.to_string(),
            worktree_id: Some(worktree.id.clone()),
            working_dir: worktree.path.clone(),
            repo_path: repo.local_path.clone(),
            ticket_id: None,
            repo_id: Some(repo.id.clone()),
            inputs,
            dry_run: false,
            target_label: Some(format!("{} {}", repo.slug, request.base)),
            db_path: conductor_core::db::connection_db_path(conn),
            usage_admission: None,
        };
        let launched = crate::background::launch::launch(&spec)
            .map_err(|e| ConductorError::Workflow(format!("{e:#}")))?;
        Ok(BranchSuitesStart {
            run_id: launched.run_id,
            sha,
            since,
        })
    }

    /// Start a queued release (#4454): usage admission first, then the worktree
    /// `chore-release-<version>` from the release branch, never reset, and the `release` run in
    /// its own process.
    fn start_release(
        &self,
        conn: &Connection,
        config: &Config,
        request: &ReleaseStartRequest<'_>,
    ) -> CoreResult<ReleaseStart> {
        let repo = request.repo;
        self.admit(conn, config, release_wait::RELEASE_WORKFLOW, repo)?;
        let worktree =
            match release_queue::prepare_release_worktree(conn, config, repo, request.version)? {
                ReleaseWorktree::Ready(worktree) => *worktree,
                ReleaseWorktree::Refused { reason } => return Ok(ReleaseStart::Refused { reason }),
            };
        let inputs = [("version".to_string(), request.version.to_string())]
            .into_iter()
            .collect();
        let spec = LaunchSpec::Run {
            workflow_name: release_wait::RELEASE_WORKFLOW.to_string(),
            worktree_id: Some(worktree.id.clone()),
            working_dir: worktree.path.clone(),
            repo_path: repo.local_path.clone(),
            ticket_id: None,
            repo_id: Some(repo.id.clone()),
            inputs,
            dry_run: false,
            target_label: Some(format!("{} release {}", repo.slug, request.version)),
            db_path: conductor_core::db::connection_db_path(conn),
            usage_admission: None,
        };
        let launched = crate::background::launch::launch(&spec)
            .map_err(|e| ConductorError::Workflow(format!("{e:#}")))?;
        Ok(ReleaseStart::Started {
            run_id: launched.run_id,
        })
    }
}

fn launch(spec: &LaunchSpec) -> CoreResult<()> {
    crate::background::launch::launch(spec)
        .map(|_| ())
        .map_err(|e| ConductorError::Workflow(format!("{e:#}")))
}

/// What the resumed run's process is told. Admission was checked by the runner, so none is made
/// there.
fn resume_spec(
    conn: &Connection,
    run_id: &str,
    resume: &RunResume,
    branch_build: Option<&Path>,
) -> LaunchSpec {
    let from_step = match &resume.reason {
        ResumeReason::Retried { step } => step.clone(),
        // A paused run goes on before the step it paused at, as a died one does.
        ResumeReason::Granted { .. } | ResumeReason::Died | ResumeReason::Unpaused => None,
    };
    LaunchSpec::Resume {
        run_id: run_id.to_string(),
        from_step,
        model: None,
        db_path: conductor_core::db::connection_db_path(conn),
        usage_admission: None,
        queue: Some(resume.clone()),
        branch_build: branch_build.map(Path::to_path_buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::test_helpers::open_test_db_file;

    fn resume(reason: ResumeReason) -> RunResume {
        RunResume {
            reason,
            pool_priority: 4,
            agent_pool: None,
            start_place: None,
            gate_place: None,
        }
    }

    #[test]
    fn a_resume_names_the_step_of_a_retry_and_the_callers_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("conductor.db");
        let conn = open_test_db_file(&db);
        let step = Some("implement".to_string());
        for (reason, want) in [
            (ResumeReason::Retried { step: step.clone() }, step),
            (ResumeReason::Retried { step: None }, None),
            (ResumeReason::Died, None),
        ] {
            let resume = resume(reason);
            let LaunchSpec::Resume {
                run_id,
                from_step,
                db_path,
                queue,
                ..
            } = resume_spec(&conn, "run-1", &resume, None)
            else {
                panic!("not a resume");
            };
            assert_eq!(run_id, "run-1");
            assert_eq!(from_step, want);
            assert_eq!(queue, Some(resume));
            let path = db_path.expect("the caller's database");
            assert_eq!(path.canonicalize().unwrap(), db.canonicalize().unwrap());
        }
    }

    /// Under test no `conductor` binary is started, so a launch that gets that far fails.
    #[test]
    fn a_process_that_does_not_start_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&dir.path().join("conductor.db"));
        let resume = resume(ResumeReason::Died);
        assert!(CliQueueLauncher
            .resume_run(&conn, "run-1", &resume, None)
            .is_err());
    }
}
