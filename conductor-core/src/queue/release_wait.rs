//! Waiting for a release to ship (#3819).
//!
//! `conductor queue add --after-release X.Y.Z` queues items against the next release's branch,
//! `release/<next>`, which needn't exist yet. Such an item stays `pending` until release `X.Y.Z`
//! has shipped: its PR from `release/X.Y.Z` into the default branch has merged, **and** its tag
//! (`vX.Y.Z`, or as `[release] tag` in the registered checkout's `.conductor/pipeline.toml` names
//! it, #4476) is on a commit of the default branch (not necessarily the `release:` commit, the rule
//! `finish.sh` uses). The runner then creates `release/<next>` from the updated default branch and
//! pushes it, or takes an existing one that contains the tag, and the items start as usual. An
//! existing branch without the tag parks them, as nothing is ever force-pushed.
//!
//! The same pass of the runner ([`QueueDriver`](super::runkon::passes::QueueDriver)) watches
//! releases for readiness: a GitHub milestone with no open issue left is ready to ship
//! (`queue.release_ready`), and a release that ships with issues still open warns with their
//! names (`queue.release_started`). For a repo without a GitHub milestone the queue's own items
//! count: ready once every item for the base merged or was closed.
//!
//! Which releases are watched (#4478): one that unfinished items wait for, and one that an
//! unfinished item targets. A release whose items are all done is watched only when its last item
//! finished while this runner was up, for at most three days, and only until it was announced as
//! ready, its milestone was found closed, or it shipped. So a long history of finished releases
//! costs no GitHub call, at a start or later, and `queue.release_ready` is never announced for a
//! release that finished before the runner started. A shipped release is remembered
//! ([`read_shipped_releases`]), so a restart doesn't check it again. The GitHub lookups run on a
//! thread of their own with a time budget, so that a slow GitHub never holds up the poll and the
//! runner's heartbeat.
//!
//! This module has the rules and the live `git` and `gh` calls; the launcher
//! ([`QueueLauncher`](super::runkon::launcher::QueueLauncher)) puts them behind a seam that tests
//! fake.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{ConductorError, Result, SubprocessFailure};
use crate::queue::{QueueItem, QueueState};
use crate::repo::Repo;

/// The prefix of a release branch.
pub const RELEASE_PREFIX: &str = "release/";

/// Whether `version` can name a release branch and its tag: alphanumerics, `.`, `-` and `_`.
pub fn version_is_safe(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// The version of the release branch `base` (`release/0.30.0` → `0.30.0`), or `None` when `base`
/// isn't one.
pub fn release_version(base: &str) -> Option<&str> {
    base.strip_prefix(RELEASE_PREFIX)
        .filter(|v| version_is_safe(v))
}

/// The name of the workflow that releases a version.
pub const RELEASE_WORKFLOW: &str = "release";

/// The version that `run` releases (#4716): `None` unless it is a `release` run that isn't a dry
/// run and that no other run started. Then its `version` input when it isn't empty, or else the
/// version of its base branch `release/<version>` ([`release_version`]).
pub fn run_release_version(run: &runkon_flow::types::WorkflowRun) -> Option<&str> {
    if run.workflow_name != RELEASE_WORKFLOW || run.dry_run || run.parent_workflow_run_id.is_some()
    {
        return None;
    }
    let input = |name: &str| {
        run.inputs
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    };
    input("version").or_else(|| release_version(input("feature_base_branch")?))
}

/// Whether `repo`'s checkout or its cached pipeline base has a `release` workflow. One that is
/// there but broken counts: its run reports it. Nothing is downloaded.
pub fn repo_has_release_workflow(repo: &Repo) -> bool {
    !matches!(
        crate::workflow::load_def_for_validation(
            &repo.local_path,
            &repo.local_path,
            RELEASE_WORKFLOW
        ),
        Err(runkon_flow::dsl::WorkflowLoadError::NotFound(_))
    )
}

/// The tag a release ships with when `[release] tag` doesn't name it.
pub const DEFAULT_TAG_TEMPLATE: &str = "v{version}";

/// The tag a release `version` ships with: `template` (`[release] tag`, by default
/// `v{version}`) with `{version}` replaced.
pub fn release_tag(template: &str, version: &str) -> String {
    template.replace("{version}", version)
}

/// The `[release] tag` template of the repo checked out at `repo_root`, or
/// [`DEFAULT_TAG_TEMPLATE`] when its `.conductor/pipeline.toml` doesn't exist or doesn't set one.
/// A malformed file, or a bad value, is an error that names the file.
pub fn release_tag_template(repo_root: &Path) -> Result<String> {
    Ok(crate::pipeline::read_pipeline_toml(repo_root)?
        .and_then(|p| p.release)
        .and_then(|r| r.tag)
        .unwrap_or_else(|| DEFAULT_TAG_TEMPLATE.to_string()))
}

/// The tag `repo`'s release `version` ships with, as its registered checkout's `[release] tag`
/// names it.
pub fn repo_release_tag(repo: &Repo, version: &str) -> Result<String> {
    let template = release_tag_template(Path::new(&repo.local_path))?;
    Ok(release_tag(&template, version))
}

/// The release's PR from `release/<version>` into the default branch, as GitHub has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleasePr {
    /// No such PR, or the repo has no GitHub remote.
    None,
    Open(i64),
    ClosedUnmerged(i64),
    Merged(i64),
}

/// What the runner found of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseState {
    pub pr: ReleasePr,
    /// The tag looked for: `v<version>`, or as `[release] tag` names it.
    pub tag: String,
    /// The commit `tag` points at, when it is on a commit of the default branch.
    pub tag_sha: Option<String>,
}

impl ReleaseState {
    /// The release has shipped: its PR merged and its tag is on the default branch.
    pub fn shipped(&self) -> bool {
        matches!(self.pr, ReleasePr::Merged(_)) && self.tag_sha.is_some()
    }

    /// The state in words, for `queue status`: `release PR #12 is open`, `release PR #12 merged,
    /// waiting for tag v0.30.0 on main` and so on.
    pub fn describe(&self, version: &str, default_branch: &str) -> String {
        let tag = &self.tag;
        match (self.pr, &self.tag_sha) {
            (ReleasePr::Merged(_), Some(_)) => "shipped".to_string(),
            (ReleasePr::Merged(n), None) => {
                format!("release PR #{n} merged, waiting for tag {tag} on {default_branch}")
            }
            (ReleasePr::Open(n), _) => format!("release PR #{n} is open"),
            (ReleasePr::ClosedUnmerged(n), _) => {
                format!("release PR #{n} was closed without merging; still waiting")
            }
            (ReleasePr::None, _) => {
                format!("no release PR from release/{version} into {default_branch} yet")
            }
        }
    }
}

/// What making sure of the next release's branch found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchOutcome {
    /// The branch didn't exist, and was pushed from the default branch.
    Created,
    /// The branch exists and contains the shipped release: it was created before, by `finish.sh`,
    /// another runner, or a person.
    Accepted,
    /// The branch exists and lacks the shipped release: its head.
    Lacks { head: String },
}

/// The reason an item parks when its base `branch` exists but lacks the shipped release, whose
/// tag is `tag`.
pub fn lacks_reason(branch: &str, tag: &str, head: &str, default_branch: &str) -> String {
    let head: String = head.chars().take(12).collect();
    format!(
        "{branch} exists but lacks the shipped release {tag} (its head is {head}); merge \
         origin/{default_branch} into it, or delete it so the runner cuts it again, then \
         `conductor queue retry`"
    )
}

/// One issue of a GitHub milestone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MilestoneIssue {
    /// The issue's number, as a ticket's source id.
    pub number: String,
    pub title: String,
    pub open: bool,
}

impl MilestoneIssue {
    /// `#12 title`.
    pub fn label(&self) -> String {
        format!("#{} {}", self.number, self.title)
    }
}

/// A GitHub milestone: whether it is closed, and its issues, open or closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Milestone {
    /// The milestone itself is closed: its release is done with, and no longer watched once all
    /// its items finished (#4478).
    pub closed: bool,
    pub issues: Vec<MilestoneIssue>,
}

/// A release the runner watches, as `queue status` shows it (`runner.releases`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueueRelease {
    /// The repo's slug.
    pub repo: String,
    /// The release (`0.30.0`): its branch is `release/<version>`, its tag `v<version>` (or as
    /// `[release] tag` names it).
    pub version: String,
    /// What the runner last found, in words: `release PR #12 is open`, `release PR #12 merged,
    /// waiting for tag v0.30.0 on main`, `shipped`, or why it couldn't be checked.
    pub state: String,
    /// Its PR merged and its tag is on the default branch.
    pub shipped: bool,
    /// Its milestone has no open issue left (for a repo without one, every queue item for its
    /// branch merged or was closed): it is ready to ship.
    pub ready: bool,
    /// The milestone's open issues, `#n title`. A release shouldn't ship with any.
    pub open_issues: Vec<String>,
    /// Those of `open_issues` that have no queue item: run `conductor queue add` again to queue
    /// them.
    pub not_queued: Vec<String>,
    /// The `<repo>#<n>` of the items added with `--after-release` that wait for it to ship.
    pub waiting: Vec<String>,
    /// The release as `queue add --release` queued it (#4454): the runner starts it once it is
    /// ready. `null` when it isn't queued, and once it shipped.
    #[serde(default)]
    pub queued: Option<super::release_queue::QueuedRelease>,
}

/// An item's pipeline base needs a newer conductor than the runner (#3819).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsConductor {
    pub repo_id: String,
    pub base_branch: String,
    /// The pipeline base the items on that branch run with.
    pub base_version: String,
    /// The conductor it needs.
    pub min_conductor: String,
    /// The runner's own build.
    pub build: String,
}

impl NeedsConductor {
    /// What a person does: `install conductor 0.31.0, then `conductor queue run``, and why.
    pub fn text(&self) -> String {
        format!(
            "install conductor {}, then `conductor queue run` (pipeline base {} on {} needs it; \
             the runner is {})",
            self.min_conductor, self.base_version, self.base_branch, self.build
        )
    }
}

/// The pipeline base a branch pins, and the conductor it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseNeeds {
    pub base_version: String,
    pub min_conductor: String,
}

/// Whether `needs` asks for a newer conductor than `build`.
pub fn needs_newer(needs: &BaseNeeds, build: &str) -> bool {
    crate::pipeline::compare_versions(&needs.min_conductor, build) == std::cmp::Ordering::Greater
}

/// What a `pending` item waiting for release `version` shows: `release/0.30.0 to ship`, with
/// what the runner last found of it.
pub fn waiting_text(version: &str, state: Option<&str>) -> String {
    match state {
        Some(state) => format!("{RELEASE_PREFIX}{version} to ship: {state}"),
        None => format!("{RELEASE_PREFIX}{version} to ship"),
    }
}

/// Whether an unfinished item of `repo_id` among `items` goes into release `version`: its base is
/// `release/<version>` (#4742). Parked and failed items count; merged, closed, handed-off and
/// cancelled ones don't. `queue add --after-release` takes such a release though origin doesn't
/// know it yet.
pub fn queue_goes_into<'a>(
    items: impl IntoIterator<Item = &'a QueueItem>,
    repo_id: &str,
    version: &str,
) -> bool {
    let branch = format!("{RELEASE_PREFIX}{version}");
    items
        .into_iter()
        .any(|i| i.repo_id == repo_id && !i.state.is_finished() && i.base_branch.trim() == branch)
}

/// The circle of releases that an add of items for release `target`, waiting for `after`, would
/// close (#4742): `[target, after, …, target]`, or `None` when there is none. The edges are those
/// of `repo_id`'s items among `items` that still wait: the release of the item's base waits for
/// its `after_release`.
pub fn release_circle(
    items: &[QueueItem],
    repo_id: &str,
    target: &str,
    after: &str,
) -> Option<Vec<String>> {
    let mut edges: Vec<(String, String)> = items
        .iter()
        .filter(|i| i.repo_id == repo_id)
        .filter_map(|i| {
            let wait = i.after_release.as_ref()?;
            if !wait.waiting(i.state.is_finished()) {
                return None;
            }
            let from = release_version(i.base_branch.trim())?;
            Some((from.to_string(), wait.version.clone()))
        })
        .collect();
    edges.push((target.to_string(), after.to_string()));
    edges.sort();
    edges.dedup();
    // A walk from `after`, each release with the path that reached it.
    let mut seen: HashSet<String> = HashSet::from([after.to_string()]);
    let mut paths: Vec<Vec<String>> = vec![vec![target.to_string(), after.to_string()]];
    while let Some(path) = paths.pop() {
        let last = path.last().expect("a path has a release").clone();
        for (_, to) in edges.iter().filter(|(from, _)| *from == last) {
            let mut next = path.clone();
            next.push(to.clone());
            if to == target {
                return Some(next);
            }
            if seen.insert(to.clone()) {
                paths.push(next);
            }
        }
    }
    None
}

/// What the release watch says of release `version` when nothing unfinished in the queue goes
/// into it any more and origin has neither its branch nor its tag `tag` (#4742): the items that
/// wait for it stay `pending` until a person removes them or the release appears.
pub fn orphaned_text(version: &str, tag: &str) -> String {
    format!(
        "nothing in the queue goes into {RELEASE_PREFIX}{version} any more, and origin has \
         neither {RELEASE_PREFIX}{version} nor tag {tag}"
    )
}

/// Whether a release is ready to ship. With its GitHub milestone's issues: none is open. Without
/// one (a Jira repo, or tickets queued with no milestone), by the queue's own items for its
/// branch: there is one, and every one merged or was closed. A `handed_off` item doesn't count as
/// merged: its PR is still a person's to merge.
pub fn is_ready(issues: Option<&[MilestoneIssue]>, item_states: &[QueueState]) -> bool {
    match issues {
        Some(issues) => !issues.iter().any(|i| i.open),
        None => {
            !item_states.is_empty()
                && item_states
                    .iter()
                    .all(|s| matches!(s, QueueState::Merged | QueueState::Closed))
        }
    }
}

/// The key the `queue.release_ready` alert is deduped on: the release and the issues of its
/// milestone in every state (else its items). An issue added after an alert changes it, so the
/// release is announced again once that issue closes too, and a restart doesn't announce it twice.
pub fn ready_key(repo_id: &str, version: &str, members: &[String]) -> String {
    let mut members = members.to_vec();
    members.sort();
    format!("release-ready:{repo_id}:{version}:{}", members.join(","))
}

// ---------------------------------------------------------------------------------------
// The live calls
// ---------------------------------------------------------------------------------------

fn git_failure(what: &str, output: &std::process::Output) -> ConductorError {
    ConductorError::Git(SubprocessFailure::from_message(
        "git",
        format!("{what}: {}", String::from_utf8_lossy(&output.stderr).trim()),
    ))
}

/// Whether commit `ancestor` is on `of`: `git merge-base --is-ancestor`.
pub(super) fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> Result<bool> {
    let output = crate::git::git_in(dir)
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .output()
        .map_err(|e| ConductorError::Git(SubprocessFailure::from_message("git", e.to_string())))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(
            &format!("merge-base --is-ancestor {ancestor} {of}"),
            &output,
        )),
    }
}

/// Whether `sha` is a commit the checkout has.
fn has_commit(dir: &Path, sha: &str) -> bool {
    crate::git::git_in(dir)
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Fetch `branch` from origin into `refs/remotes/origin/<branch>`.
fn fetch_branch(dir: &Path, branch: &str) -> Result<()> {
    let spec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    crate::git::check_output(crate::git::git_in(dir).args(["fetch", "--quiet", "origin", &spec]))?;
    Ok(())
}

/// The commit that tag `tag` points at on origin (the peeled one for an annotated tag), or `None`
/// when origin has no such tag.
fn remote_tag(dir: &Path, tag: &str) -> Result<Option<String>> {
    let reference = format!("refs/tags/{tag}");
    // `refs/tags/<tag>` alone doesn't match the peeled line of an annotated tag.
    let peeled = format!("{reference}^{{}}");
    let output = crate::git::check_output(crate::git::git_in(dir).args([
        "ls-remote",
        "--tags",
        "origin",
        &reference,
        &peeled,
    ]))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut plain = None;
    for line in text.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        let name = name.trim();
        if name == peeled {
            return Ok(Some(sha.trim().to_string()));
        }
        if name == reference {
            plain = Some(sha.trim().to_string());
        }
    }
    Ok(plain)
}

/// Whether `repo`'s origin knows release `version`: it has its branch `release/<version>`, or its
/// tag (`v<version>`, or as `[release] tag` in the registered checkout names it) once the branch
/// is gone. A malformed `pipeline.toml` in the checkout is an error. `queue add --after-release`
/// refuses a release that neither origin nor the queue knows, so a typo can't make items wait for
/// ever; the runner's release watch asks it of a release with no PR (#4742).
pub fn live_release_known(repo: &Repo, version: &str) -> Result<bool> {
    let dir = Path::new(&repo.local_path);
    let branch = format!("{RELEASE_PREFIX}{version}");
    if crate::worktree::remote_branch_exists(dir, &branch)? {
        return Ok(true);
    }
    Ok(remote_tag(dir, &repo_release_tag(repo, version)?)?.is_some())
}

/// The release's PR on GitHub: `gh pr list --head release/<version> --base <default>`. A PR from
/// a fork's branch of the same name doesn't count. `None` for a repo without a GitHub remote.
pub fn live_release_pr(repo: &Repo, version: &str) -> Result<ReleasePr> {
    let Some((owner, name)) = crate::github::parse_github_remote(&repo.remote_url) else {
        return Ok(ReleasePr::None);
    };
    let slug = format!("{owner}/{name}");
    let head = format!("{RELEASE_PREFIX}{version}");
    let output = crate::github::run_gh_with_token(
        &[
            "pr",
            "list",
            "--repo",
            &slug,
            "--head",
            &head,
            "--base",
            &repo.default_branch,
            "--state",
            "all",
            "--json",
            "number,state,isCrossRepository",
        ],
        None,
    )?;
    parse_release_prs(&String::from_utf8_lossy(&output.stdout))
}

/// The release PR in `gh pr list --json number,state,isCrossRepository` output: a merged one
/// first, then an open one, then one closed without merging.
pub fn parse_release_prs(json: &str) -> Result<ReleasePr> {
    let prs: Vec<serde_json::Value> = serde_json::from_str(json.trim()).map_err(|e| {
        ConductorError::TicketSync(format!("failed to parse gh pr list output: {e}"))
    })?;
    let mut found = ReleasePr::None;
    for pr in prs
        .iter()
        .filter(|pr| !pr["isCrossRepository"].as_bool().unwrap_or(false))
    {
        let Some(n) = pr["number"].as_i64() else {
            continue;
        };
        let this = match pr["state"].as_str().unwrap_or("") {
            "MERGED" => ReleasePr::Merged(n),
            "OPEN" => ReleasePr::Open(n),
            _ => ReleasePr::ClosedUnmerged(n),
        };
        let rank = |p: &ReleasePr| match p {
            ReleasePr::Merged(_) => 3,
            ReleasePr::Open(_) => 2,
            ReleasePr::ClosedUnmerged(_) => 1,
            ReleasePr::None => 0,
        };
        if rank(&this) > rank(&found) {
            found = this;
        }
    }
    Ok(found)
}

/// The commit of tag `tag` when it is on origin's default branch: on its head or on any commit
/// before it, so a tag put on a later commit than the `release:` one counts (the rule `finish.sh`
/// uses). Fetches the default branch first. `None` when origin has no such tag, or it is on
/// another branch only.
pub fn live_tag_on_default(repo: &Repo, tag: &str) -> Result<Option<String>> {
    let dir = Path::new(&repo.local_path);
    let Some(sha) = remote_tag(dir, tag)? else {
        return Ok(None);
    };
    let default = &repo.default_branch;
    fetch_branch(dir, default)?;
    // A commit the default branch has is in the checkout once that is fetched.
    if !has_commit(dir, &sha) {
        return Ok(None);
    }
    let on_default = is_ancestor(dir, &sha, &format!("refs/remotes/origin/{default}"))?;
    Ok(on_default.then_some(sha))
}

/// Make sure origin has the next release's `branch`, containing the shipped release's commit
/// `tag_sha`. A branch that exists is taken as it is when it contains that commit, and reported
/// when it doesn't; otherwise it is pushed from origin's default branch with a plain push. A push
/// that fails because the branch appeared meanwhile (`finish.sh`, another runner) takes the branch
/// by the same rule. Nothing is ever force-pushed.
pub fn live_ensure_branch(repo: &Repo, branch: &str, tag_sha: &str) -> Result<BranchOutcome> {
    let dir = Path::new(&repo.local_path);
    let default = &repo.default_branch;
    // The shipped release's commit is on the default branch.
    fetch_branch(dir, default)?;
    let take_existing = |head: String| -> Result<BranchOutcome> {
        fetch_branch(dir, branch)?;
        Ok(if is_ancestor(dir, tag_sha, &head)? {
            BranchOutcome::Accepted
        } else {
            BranchOutcome::Lacks { head }
        })
    };
    if let Some(head) = crate::queue::base_check::remote_head(dir, branch)? {
        return take_existing(head);
    }
    let spec = format!("refs/remotes/origin/{default}:refs/heads/{branch}");
    let pushed = crate::git::git_in(dir)
        .args(["push", "--quiet", "origin", &spec])
        .output()
        .map_err(|e| ConductorError::Git(SubprocessFailure::from_message("git", e.to_string())))?;
    if pushed.status.success() {
        fetch_branch(dir, branch)?;
        return Ok(BranchOutcome::Created);
    }
    match crate::queue::base_check::remote_head(dir, branch)? {
        Some(head) => take_existing(head),
        None => Err(git_failure(&format!("push origin {spec}"), &pushed)),
    }
}

/// `repo`'s GitHub milestone titled `title`, open or closed, with its issues (pull requests left
/// out). `None` when the repo has no GitHub remote or no milestone of that title, open or closed.
pub fn live_milestone_issues(repo: &Repo, title: &str) -> Result<Option<Milestone>> {
    let Some((owner, name)) = crate::github::parse_github_remote(&repo.remote_url) else {
        return Ok(None);
    };
    let endpoint = format!("/repos/{owner}/{name}/milestones?state=all&per_page=100");
    let output = crate::github::run_gh_with_token(&["api", "--paginate", &endpoint], None)?;
    let milestones = json_pages(&String::from_utf8_lossy(&output.stdout))?;
    let Some((number, closed)) = find_milestone(&milestones, title) else {
        return Ok(None);
    };
    let endpoint =
        format!("/repos/{owner}/{name}/issues?milestone={number}&state=all&per_page=100");
    let output = crate::github::run_gh_with_token(&["api", "--paginate", &endpoint], None)?;
    Ok(Some(Milestone {
        closed,
        issues: parse_milestone_issues(&String::from_utf8_lossy(&output.stdout))?,
    }))
}

/// The number of the milestone titled `title` in `gh api /repos/../milestones?state=all` output,
/// and whether it is closed.
pub fn find_milestone(milestones: &[serde_json::Value], title: &str) -> Option<(u64, bool)> {
    let want = title.trim();
    let m = milestones
        .iter()
        .find(|m| m["title"].as_str().map(str::trim) == Some(want))?;
    Some((m["number"].as_u64()?, m["state"].as_str() == Some("closed")))
}

/// Every JSON array page that `gh api --paginate` printed, concatenated.
fn json_pages(raw: &str) -> Result<Vec<serde_json::Value>> {
    let mut all = Vec::new();
    for page in serde_json::Deserializer::from_str(raw).into_iter::<Vec<serde_json::Value>>() {
        let page = page.map_err(|e| {
            ConductorError::TicketSync(format!("failed to parse gh api output: {e}"))
        })?;
        all.extend(page);
    }
    Ok(all)
}

/// The issues in `gh api --paginate /repos/../issues?milestone=N&state=all` output. The REST
/// endpoint returns pull requests too, which carry a `pull_request` key: they aren't issues.
pub fn parse_milestone_issues(raw: &str) -> Result<Vec<MilestoneIssue>> {
    Ok(json_pages(raw)?
        .into_iter()
        .filter(|issue| issue.get("pull_request").is_none())
        .filter_map(|issue| {
            Some(MilestoneIssue {
                number: issue["number"].as_u64()?.to_string(),
                title: issue["title"].as_str().unwrap_or("").to_string(),
                open: issue["state"].as_str() == Some("open"),
            })
        })
        .collect())
}

/// The pipeline base that `base` pins on origin, or in the checkout when origin's copy can't be
/// read, and the conductor it needs. `None` when it pins no base, or the base names no
/// `min_conductor`. Finding the base may download it into the cache.
pub fn live_min_conductor(repo: &Repo, base: &str) -> Result<Option<BaseNeeds>> {
    let dir = Path::new(&repo.local_path);
    let pin = match crate::pipeline::read_pin_at_ref(dir, &format!("origin/{base}")) {
        Ok(pin) => pin,
        Err(_) => crate::pipeline::read_pin(dir)?,
    };
    let Some(base_version) = pin else {
        return Ok(None);
    };
    let min = crate::pipeline::resolve::base_min_conductor(&base_version)?;
    Ok(min.map(|min_conductor| BaseNeeds {
        base_version,
        min_conductor,
    }))
}

/// The milestone of the synced ticket `ticket_id`, as its tracker last said: `none` when it has
/// none, `None` when the ticket can't be read.
pub fn ticket_milestone(conn: &rusqlite::Connection, ticket_id: &str) -> Option<String> {
    let raw: String = conn
        .query_row(
            "SELECT raw_json FROM tickets WHERE id = :id",
            rusqlite::named_params! { ":id": ticket_id },
            |r| r.get(0),
        )
        .ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let milestone = &value["milestone"];
    let title = milestone["title"]
        .as_str()
        .or_else(|| milestone.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty());
    Some(title.unwrap_or("none").to_string())
}

// ---------------------------------------------------------------------------------------
// The shipped releases, remembered across restarts (#4478)
// ---------------------------------------------------------------------------------------

/// The `_conductor_meta` key of the releases found shipped: a JSON list of `[repo_id, version]`.
const SHIPPED_KEY: &str = "queue_shipped_releases";

/// The releases found shipped, by repo id and version. A stored value that can't be read counts
/// as none: the watch rules keep a restart cheap without it.
pub fn read_shipped_releases(conn: &Connection) -> Result<HashSet<(String, String)>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": SHIPPED_KEY },
            |r| r.get(0),
        )
        .optional()?;
    let Some(json) = stored else {
        return Ok(HashSet::new());
    };
    match serde_json::from_str::<Vec<(String, String)>>(&json) {
        Ok(list) => Ok(list.into_iter().collect()),
        Err(e) => {
            tracing::warn!("queue: the stored shipped releases can't be read, starting empty: {e}");
            Ok(HashSet::new())
        }
    }
}

/// Store `shipped`, sorted so that the same set is always the same text.
pub fn write_shipped_releases(
    conn: &Connection,
    shipped: &HashSet<(String, String)>,
) -> Result<()> {
    let mut list: Vec<&(String, String)> = shipped.iter().collect();
    list.sort();
    let json = serde_json::to_string(&list)
        .map_err(|e| ConductorError::Workflow(format!("storing the shipped releases: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
        named_params! { ":key": SHIPPED_KEY, ":value": json },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
