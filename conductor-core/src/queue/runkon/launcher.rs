//! What the host on runkon-queue asks of the process it runs in: usage admission, worktrees, git
//! and the runs themselves. Tests fake it; `conductor-cli` has the real one.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub use runkon_queue::{PhaseLaunch, ResumeReason, RunResume, RunStart};
use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;
use crate::queue::base_check::{self, ThreadCheck};
use crate::queue::branch_build::{BaseHead, BuildRequest, PendingBuild};
use crate::queue::conflict_wait::{self, TrialMerge};
use crate::queue::follow_up::PendingCheck;
use crate::queue::release_wait::{BaseNeeds, BranchOutcome, Milestone, ReleasePr};
use crate::queue::{after, runner, QueueItem};
use crate::repo::Repo;
use crate::usage::admission::AdmissionDecision;
use crate::worktree::{MergedWorktreeCleanup, Worktree, WorktreeManager};

/// The run [`QueueLauncher::create_run`] creates.
#[derive(Debug, Clone, Copy)]
pub struct RunRequest<'a> {
    pub item: &'a QueueItem,
    pub repo: &'a Repo,
    /// `None` for the ready check, which runs from the repo's checkout.
    pub worktree: Option<&'a Worktree>,
    pub workflow: &'a str,
    /// Every input, `ticket_id` included.
    pub inputs: &'a HashMap<String, String>,
    /// The admission check the run passed. `None` when none was made, and the launcher then
    /// makes it.
    pub admitted: Option<&'a AdmissionDecision>,
}

/// The run of the device suites on a base branch that
/// [`QueueLauncher::start_branch_suites`] starts (#4491).
#[derive(Debug, Clone, Copy)]
pub struct BranchSuitesRequest<'a> {
    pub repo: &'a Repo,
    pub base: &'a str,
    /// The last good commit: the run's `FEATURE_BASE_BRANCH`. `None` when none is on record.
    pub since: Option<&'a str>,
    /// The PR of the first merge counted, whose merge commit's parent is `since` when none is on
    /// record.
    pub first_pr: Option<i64>,
    /// The commit to run on: the failed one, for the rerun. `None` for the base's newest.
    pub at: Option<&'a str>,
}

/// A run of the suites that started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchSuitesStart {
    pub run_id: String,
    /// The commit it runs on.
    pub sha: String,
    /// Its `FEATURE_BASE_BRANCH`: empty when no good commit was known, and verify then runs every
    /// device check.
    pub since: String,
}

/// The run of the `release` workflow for a queued release that
/// [`QueueLauncher::start_release`] starts (#4454).
#[derive(Debug, Clone, Copy)]
pub struct ReleaseStartRequest<'a> {
    pub repo: &'a Repo,
    pub version: &'a str,
}

/// What [`QueueLauncher::start_release`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseStart {
    /// The run started.
    Started { run_id: String },
    /// The worktree `chore-release-<version>` exists and can't be used, and was left as it is:
    /// why, naming it. The release fails; trying again would find the same.
    Refused { reason: String },
}

/// The side effects of [`ConductorQueueHost`](super::host::ConductorQueueHost) and
/// [`QueueDriver`](super::passes::QueueDriver).
pub trait QueueLauncher: Send + Sync {
    /// The usage admission check for starting `workflow` in `repo`. A refusal is
    /// `Err(ConductorError::UsageAdmissionRefused)`.
    fn admit(
        &self,
        conn: &Connection,
        config: &Config,
        workflow: &str,
        repo: &Repo,
    ) -> Result<AdmissionDecision>;

    /// [`Self::admit`] for resuming `run`. `None` when it has no agent step left to run.
    fn admit_resume(
        &self,
        conn: &Connection,
        config: &Config,
        run: &crate::workflow::ConductorWorkflowRun,
    ) -> Result<Option<AdmissionDecision>>;

    /// The worktree `item`'s run executes in, created from the item's base branch (or the one an
    /// earlier attempt created).
    fn create_worktree(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Result<Worktree> {
        runner::ensure_worktree(conn, config, item)
    }

    /// Create the run `pending`, with no engine, and return its id. An error means no run is left
    /// that could still start.
    fn create_run(
        &self,
        conn: &Connection,
        config: &Config,
        request: &RunRequest<'_>,
    ) -> Result<String>;

    /// Start the pending run `run_id` in its own process. Starting one twice does nothing the
    /// second time. `branch_build` is the queue's build of the item's base branch (#4752), which
    /// the run's script steps get as `CONDUCTOR_BRANCH_BUILD`.
    fn start_run(
        &self,
        conn: &Connection,
        run_id: &str,
        start: &RunStart,
        branch_build: Option<&Path>,
    ) -> Result<()>;

    /// Resume the run `run_id` in its own process, with `branch_build` as [`Self::start_run`].
    fn resume_run(
        &self,
        conn: &Connection,
        run_id: &str,
        resume: &RunResume,
        branch_build: Option<&Path>,
    ) -> Result<()>;

    /// The PR number for `branch`, when GitHub can say.
    fn pr_number(&self, repo: &Repo, branch: &str) -> Option<i64>;

    /// The fingerprint ([`crate::queue::check::fingerprint`]) of `item`'s ticket as its tracker
    /// has it now.
    fn ticket_fingerprint(&self, repo: &Repo, item: &QueueItem) -> Result<String>;

    /// Fetch `branch` from `origin` before a fingerprint is read (#4011). A warning when it
    /// failed.
    fn fetch_base(&self, repo: &Repo, branch: &str) -> Option<String> {
        crate::worktree::fetch_base_branch(&repo.local_path, branch)
    }

    /// Fast-forward `repo`'s checkout before a ready check runs from it (#3979). Warnings only.
    fn sync_checkout(&self, repo: &Repo) -> Vec<String> {
        match crate::worktree::sync_checkout_to_origin(&repo.local_path, &repo.default_branch) {
            Ok(warnings) => warnings,
            Err(e) => vec![format!("couldn't bring it up to date with origin: {e}")],
        }
    }

    /// Merge the new base into `item`'s worktree, before a run retry that waited for another item
    /// (#3877).
    fn merge_base(&self, item: &QueueItem, worktree: &Worktree) -> Result<()> {
        after::merge_remote_base(item, worktree)
    }

    /// Start the base check of the approved `item` after a merge into its base (#3934).
    fn start_base_check(
        &self,
        item: &QueueItem,
        worktree: &Worktree,
    ) -> Result<Box<dyn PendingCheck>> {
        Ok(Box::new(ThreadCheck::spawn(item, worktree)?))
    }

    /// The head of `base` on `repo`'s `origin`, by one `git ls-remote` from its checkout, so that
    /// a base change made outside the queue is noticed (#4218). `None` when `origin` has no such
    /// branch.
    fn remote_head(&self, repo: &Repo, base: &str) -> Result<Option<String>> {
        base_check::remote_head(Path::new(&repo.local_path), base)
    }

    /// The head of the PR branch `branch` (#4587): its commit in `repo`'s checkout, which the
    /// worktrees of the repo share. `None` when the checkout has no such branch.
    fn pr_head(&self, repo: &Repo, branch: &str) -> Result<Option<String>> {
        conflict_wait::branch_head(Path::new(&repo.local_path), branch)
    }

    /// The trial merge of the PR heads `a` and `b` in `repo`'s checkout (#4587), by
    /// `git merge-tree --write-tree`, which changes no worktree or branch.
    fn trial_merge(&self, repo: &Repo, a: &str, b: &str) -> Result<TrialMerge> {
        conflict_wait::merge_tree(Path::new(&repo.local_path), a, b)
    }

    /// Remove the worktree of an item whose PR merged, by the rules of `conductor worktree
    /// cleanup` (#4352). Called on a thread of its own, with that thread's connection.
    fn clean_merged(
        &self,
        conn: &Connection,
        config: &Config,
        worktree_id: &str,
    ) -> Result<MergedWorktreeCleanup> {
        WorktreeManager::new(conn, config).cleanup_merged_worktree(worktree_id)
    }

    // The release watch (#3819). A launcher that doesn't override these knows no GitHub and no
    // pipeline base: nothing it is asked about has shipped, has a milestone or needs a newer
    // conductor. `conductor-cli`'s launcher asks `gh` and `git` ([`release_wait`]'s live calls).

    /// The PR from `release/<version>` into `repo`'s default branch. Called from the release
    /// watch's own thread (#4478), as is [`Self::tag_on_default`].
    fn release_pr(&self, _repo: &Repo, _version: &str) -> Result<ReleasePr> {
        Ok(ReleasePr::None)
    }

    /// Whether `repo`'s origin has the branch `release/<version>` or the release's tag (#4742).
    /// The release watch asks it, on its own thread, of a release that has no PR, to tell one
    /// that nothing goes into any more. `true` by default, so that a launcher without it never
    /// calls a release unknown.
    fn release_known(&self, _repo: &Repo, _version: &str) -> Result<bool> {
        Ok(true)
    }

    /// The commit of tag `tag` when it is on a commit of `repo`'s default branch on origin.
    fn tag_on_default(&self, _repo: &Repo, _tag: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Make sure origin has `branch`, containing commit `tag_sha`: take an existing one that does,
    /// report one that doesn't, or push it from the default branch. Never a force-push.
    fn ensure_branch(&self, _repo: &Repo, branch: &str, _tag_sha: &str) -> Result<BranchOutcome> {
        Err(crate::error::ConductorError::InvalidInput(format!(
            "this runner can't create {branch}"
        )))
    }

    /// `repo`'s GitHub milestone titled `title`, whether it is closed and its issues, open or
    /// closed; `None` when the repo has no GitHub remote or no such milestone. Called from the
    /// release watch's own thread (#4478).
    fn milestone_issues(&self, _repo: &Repo, _title: &str) -> Result<Option<Milestone>> {
        Ok(None)
    }

    /// The pipeline base that `base` of `repo` pins and the conductor it needs; `None` when it pins
    /// none or names no `min_conductor`. May download the base.
    fn pipeline_min_conductor(&self, _repo: &Repo, _base: &str) -> Result<Option<BaseNeeds>> {
        Ok(None)
    }

    // The build of a base branch (#4752). A launcher that doesn't override these knows no
    // branch's head, so no lane gets a build. `conductor-cli`'s launcher does the git work and
    // the build with [`crate::queue::branch_build`].

    /// The head of `base` on `repo`'s origin and the build its `verify.toml` asks for. `None`
    /// when origin has no such branch.
    fn branch_build_head(&self, _repo: &Repo, _base: &str) -> Result<Option<BaseHead>> {
        Ok(None)
    }

    /// The files changed from commit `from` to commit `to` in `repo`.
    fn changed_files(&self, _repo: &Repo, from: &str, to: &str) -> Result<Vec<String>> {
        Err(crate::error::ConductorError::InvalidInput(format!(
            "this runner can't compare {from} with {to}"
        )))
    }

    /// Start the build `request` asks for, on a thread of its own with its own connection, and
    /// return it without waiting for it.
    fn start_branch_build(
        &self,
        _conn: &Connection,
        _config: &Config,
        request: &BuildRequest<'_>,
    ) -> Result<Box<dyn PendingBuild>> {
        Err(crate::error::ConductorError::InvalidInput(format!(
            "this runner can't build conductor from {}",
            request.base
        )))
    }

    /// The newest build of `base` kept on disk: its commit and its binary.
    fn find_branch_build(&self, _repo: &Repo, _base: &str) -> Option<(String, PathBuf)> {
        None
    }

    /// Remove the builds of `base` whose binary isn't in `keep`.
    fn prune_branch_builds(&self, _repo: &Repo, _base: &str, _keep: &HashSet<PathBuf>) {}

    /// Start the `branch-suites` workflow on `request.base` (#4491), in the base's worktree
    /// brought to its newest commit (or to `request.at`), as a run outside the queue, and return
    /// it without waiting for it. `conductor-cli`'s launcher does the git work with
    /// [`crate::queue::branch_suites::prepare_worktree`] and starts the run in its own process.
    fn start_branch_suites(
        &self,
        _conn: &Connection,
        _config: &Config,
        request: &BranchSuitesRequest<'_>,
    ) -> Result<BranchSuitesStart> {
        Err(crate::error::ConductorError::InvalidInput(format!(
            "this runner can't run the device suites of {}",
            request.base
        )))
    }

    /// Start the `release` workflow of the queued release `request` asks for (#4454), in the
    /// worktree `chore-release-<version>`, as a run outside the queue, and return it without
    /// waiting for it. A usage refusal is `Err(ConductorError::UsageAdmissionRefused)`, tried
    /// again later. `conductor-cli`'s launcher prepares the worktree with
    /// [`crate::queue::release_queue::prepare_release_worktree`] and starts the run in its own
    /// process.
    fn start_release(
        &self,
        _conn: &Connection,
        _config: &Config,
        request: &ReleaseStartRequest<'_>,
    ) -> Result<ReleaseStart> {
        Err(crate::error::ConductorError::InvalidInput(format!(
            "this runner can't start release {} of {}",
            request.version, request.repo.slug
        )))
    }
}
